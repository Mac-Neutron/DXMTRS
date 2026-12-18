use core::{
    ffi::c_void,
    mem::zeroed,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};
use std::sync::{Arc, Mutex, OnceLock};

use airconv_ir::container::{self, fourcc};
use dxmt_core::library::render_pipeline_info;
use dxmt_util::{com::ComObject, private_data::PrivateData};
use winemetal_sys::Obj;
use winemetal_wire::{
    WMT_COLOR_WRITE_MASK_ALL, WMT_COLOR_WRITE_MASK_ALPHA, WMT_COLOR_WRITE_MASK_NONE,
    WMT_PIXEL_FORMAT_INVALID, WMT_PIXEL_FORMAT_RGBA8_UNORM, WMTComputePipelineInfo,
    WMTMeshRenderPipelineInfo, WMTRenderPipelineInfo, WMTSize,
};

use super::{
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH, E_INVALIDARG, E_NOTIMPL, Graphics, GraphicsIcbRecipe,
    MtlShaderReflection, PsoCommonTarget, compute_color_writes_mask, compute_live_vs_outputs,
    compute_max_tess_factor, compute_patch_per_group, depth_stencil_access,
    embedded_root_signature, geometry_object_tgsize_is_multiple_of_sgwidth, has_bytecode,
    initialize_pso_fields, prune_ps_inputs_by_row_deps, validate_shader_stages,
};
use crate::{
    abi::pipeline::{
        COMPARISON_FUNC_ALWAYS, COMPARISON_FUNC_LESS, CULL_MODE_BACK, DEPTH_WRITE_MASK_ALL,
        DepthStencilDesc, DepthStencilOpDesc, GraphicsPipelineStateDesc, STENCIL_OP_KEEP,
        ShaderBytecode,
    },
    device::Device,
    pipeline::compute::{Compute, ComputeIcbRecipe, compute_pipeline_info},
    shader_cache::RecipeFunction,
};

const fn fake_ptr(val: usize) -> *const c_void {
    ptr::without_provenance(val)
}

#[test]
fn has_bytecode_requires_non_null_and_non_zero_length() {
    assert!(!has_bytecode(&ShaderBytecode {
        shader_bytecode: core::ptr::null(),
        bytecode_length: 0,
    }));
    assert!(!has_bytecode(&ShaderBytecode {
        shader_bytecode: core::ptr::null(),
        bytecode_length: 16,
    }));
    assert!(!has_bytecode(&ShaderBytecode {
        shader_bytecode: fake_ptr(0x1000),
        bytecode_length: 0,
    }));
    assert!(has_bytecode(&ShaderBytecode {
        shader_bytecode: fake_ptr(0x1000),
        bytecode_length: 4,
    }));
}

#[test]
fn validate_shader_stages_rejects_partial_topology_and_gs_ts_combos() {
    // SAFETY: `GraphicsPipelineStateDesc` is an all-zero-valid POD C struct.
    let mut desc = unsafe { zeroed::<GraphicsPipelineStateDesc>() };
    assert_eq!(validate_shader_stages(&desc), Ok(false));

    // Zero-length HS pointer is treated as absent, so non-patch PSO succeeds.
    desc.hs.shader_bytecode = fake_ptr(0x1000);
    desc.hs.bytecode_length = 0;
    assert_eq!(validate_shader_stages(&desc), Ok(false));

    // Patch topology type without HS/DS is rejected.
    desc.primitive_topology_type = D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH;
    assert_eq!(validate_shader_stages(&desc), Err(E_INVALIDARG));

    desc.primitive_topology_type = 3; // D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
    desc.hs.bytecode_length = 4;
    assert_eq!(validate_shader_stages(&desc), Err(E_INVALIDARG));

    desc.hs.shader_bytecode = core::ptr::null();
    desc.hs.bytecode_length = 0;
    desc.ds.shader_bytecode = fake_ptr(0x2000);
    desc.ds.bytecode_length = 4;
    assert_eq!(validate_shader_stages(&desc), Err(E_INVALIDARG));

    // Valid HS+DS with non-patch topology (triangle or undefined) must fail.
    desc.hs.shader_bytecode = fake_ptr(0x1000);
    desc.hs.bytecode_length = 4;
    assert_eq!(validate_shader_stages(&desc), Err(E_INVALIDARG));
    desc.primitive_topology_type = 0;
    assert_eq!(validate_shader_stages(&desc), Err(E_INVALIDARG));

    // Valid HS+DS with D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH passes.
    desc.primitive_topology_type = D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH;
    assert_eq!(validate_shader_stages(&desc), Ok(true));

    desc.gs.shader_bytecode = fake_ptr(0x3000);
    desc.gs.bytecode_length = 4;
    assert_eq!(validate_shader_stages(&desc), Err(E_NOTIMPL));

    desc.gs.shader_bytecode = core::ptr::null();
    desc.gs.bytecode_length = 0;
    desc.stream_output.num_entries = 1;
    assert_eq!(validate_shader_stages(&desc), Err(E_NOTIMPL));
}

#[test]
fn tess_factor_and_patch_per_group_helpers() {
    // Domain max alone governs max_potential_tess_factor (`hull_max` does not clamp it).
    assert_eq!(compute_max_tess_factor(0, true), 64);
    assert_eq!(compute_max_tess_factor(12, true), 12);
    assert_eq!(compute_max_tess_factor(16, true), 16);
    assert_eq!(compute_max_tess_factor(100, true), 64);
    assert_eq!(compute_max_tess_factor(64, false), 8);
    assert_eq!(compute_max_tess_factor(0, false), 8);
    assert_eq!(compute_max_tess_factor(4, false), 4);

    assert_eq!(compute_patch_per_group(0), 32);
    assert_eq!(compute_patch_per_group(1), 32);
    assert_eq!(compute_patch_per_group(4), 8);
    assert_eq!(compute_patch_per_group(16), 2);
    assert_eq!(compute_patch_per_group(32), 1);
    assert_eq!(compute_patch_per_group(64), 1);
}

#[test]
fn embedded_root_signature_picks_first_rts0_container() {
    let vs = container::build(&[(fourcc::SHDR, b"vs")]).expect("vs container");
    let hs = container::build(&[(fourcc::SHEX, b"hs")]).expect("hs container");
    let ds =
        container::build(&[(fourcc::RTS0, b"rs"), (fourcc::SHEX, b"ds")]).expect("ds container");
    let ps = container::build(&[(fourcc::RTS0, b"psrs")]).expect("ps container");

    let picked = embedded_root_signature(&[&vs, &hs, &ds, &ps]);
    assert_eq!(picked, Some(ds.as_slice()));

    assert_eq!(embedded_root_signature(&[&vs, &hs]), None);
}

static RENDER_PSO_CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_RENDER_ICB: AtomicUsize = AtomicUsize::new(usize::MAX);
static MESH_PSO_CALLS: AtomicUsize = AtomicUsize::new(0);
static MESH_PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
static MESH_COMPILE_WITH_ARCHIVE_CALLS: AtomicUsize = AtomicUsize::new(0);
static COMPUTE_PSO_CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_COMPUTE_ICB: AtomicUsize = AtomicUsize::new(usize::MAX);
static LAST_COMPUTE_MAX_THREADS: AtomicUsize = AtomicUsize::new(usize::MAX);
use crate::tests::ARCHIVE_TEST_LOCK;

#[unsafe(export_name = "MTLDevice_newRenderPipelineState")]
extern "C-unwind" fn fake_new_render_pso(
    _device: u64,
    info: *const WMTRenderPipelineInfo,
    err: *mut u64,
) -> u64 {
    RENDER_PSO_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `info` is a valid `WMTRenderPipelineInfo` from the caller.
    let info_val = unsafe { *info };
    let icb = info_val.support_indirect_command_buffers;
    LAST_RENDER_ICB.store(usize::from(icb), Ordering::Relaxed);
    if !err.is_null() {
        // SAFETY: `err` is writable when non-null.
        unsafe { *err = 0 };
    }
    if info_val.fail_on_binary_archive_miss != 0 {
        crate::tests::RENDER_PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
        if crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.load(Ordering::Relaxed) {
            return 0;
        }
    } else if info_val.binary_archive_for_serialization != 0 {
        crate::tests::RENDER_COMPILE_CALLS.fetch_add(1, Ordering::Relaxed);
        crate::tests::LAST_RENDER_COMPILE_ARCHIVE
            .store(info_val.binary_archive_for_serialization, Ordering::Relaxed);
    }
    0xA100 + u64::from(icb)
}

#[unsafe(export_name = "MTLDevice_newMeshRenderPipelineState")]
extern "C-unwind" fn fake_new_mesh_pso(
    _device: u64,
    info: *const WMTMeshRenderPipelineInfo,
    err: *mut u64,
) -> u64 {
    MESH_PSO_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `info` is a valid `WMTMeshRenderPipelineInfo` from the caller.
    let info_val = unsafe { *info };
    if !err.is_null() {
        // SAFETY: `err` is writable when non-null.
        unsafe { *err = 0 };
    }
    if info_val.fail_on_binary_archive_miss != 0 || info_val.num_binary_archives_for_lookup != 0 {
        MESH_PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    if info_val.binary_archive_for_serialization != 0 {
        MESH_COMPILE_WITH_ARCHIVE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    0xA200
}

#[unsafe(export_name = "MTLDevice_newComputePipelineState")]
extern "C-unwind" fn fake_new_compute_pso(
    _device: u64,
    info: *const WMTComputePipelineInfo,
    _err: *mut u64,
) -> u64 {
    COMPUTE_PSO_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `info` is a valid `WMTComputePipelineInfo` from the caller.
    let icb = unsafe { (*info).support_indirect_command_buffers };
    LAST_COMPUTE_ICB.store(usize::from(icb), Ordering::Relaxed);
    LAST_COMPUTE_MAX_THREADS.store(0, Ordering::Relaxed);
    0xB100 + u64::from(icb)
}

#[unsafe(export_name = "wmt_native_new_compute_pipeline_state")]
extern "C-unwind" fn fake_native_new_compute_pso(
    _device: u64,
    info: *const WMTComputePipelineInfo,
    max_threads: u32,
    _err: *mut u64,
) -> u64 {
    COMPUTE_PSO_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `info` is a valid `WMTComputePipelineInfo` from the caller.
    let icb = unsafe { (*info).support_indirect_command_buffers };
    LAST_COMPUTE_ICB.store(usize::from(icb), Ordering::Relaxed);
    LAST_COMPUTE_MAX_THREADS.store(
        usize::try_from(max_threads).unwrap_or(usize::MAX),
        Ordering::Relaxed,
    );
    0xB100 + u64::from(icb)
}

#[test]
fn normal_psos_disable_icb_and_lazy_icb_pso_compiles_on_demand() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle (`NSObject_release` is a no-op in tests).
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    // SAFETY: `GraphicsPipelineStateDesc` is an all-zero-valid POD C struct.
    let desc = unsafe { zeroed::<GraphicsPipelineStateDesc>() };
    let mut info = render_pipeline_info();
    let mut dual_source = false;
    let hr = initialize_pso_fields(
        &dev,
        &desc,
        false,
        0,
        &mut PsoCommonTarget {
            colors: &mut info.colors,
            depth_pixel_format: &mut info.depth_pixel_format,
            stencil_pixel_format: &mut info.stencil_pixel_format,
            input_primitive_topology: Some(&mut info.input_primitive_topology),
            raster_sample_count: &mut info.raster_sample_count,
            support_icb: &mut info.support_indirect_command_buffers,
            alpha_to_coverage_enabled: &mut info.alpha_to_coverage_enabled,
            dual_source_blending: &mut dual_source,
        },
    );
    assert_eq!(hr, crate::com::S_OK);
    assert_eq!(info.support_indirect_command_buffers, 0);

    let comp_info = compute_pipeline_info(
        0x2001,
        WMTSize {
            width: 8,
            height: 1,
            depth: 1,
        },
    );
    assert_eq!(comp_info.support_indirect_command_buffers, 0);

    let dev_ptr = Box::into_raw(dev);
    // SAFETY: fake non-zero Metal object handles for unit test.
    let vs_func = unsafe { Obj::adopt(0x3001) }.expect("non-zero");
    // SAFETY: fake non-zero Metal object handles for unit test.
    let cs_func = unsafe { Obj::adopt(0x3002) }.expect("non-zero");
    // SAFETY: fake non-zero Metal object handles for unit test.
    let normal_gfx_pso = unsafe { Obj::adopt(0xA100) };
    // SAFETY: fake non-zero Metal object handles for unit test.
    let normal_comp_pso = unsafe { Obj::adopt(0xB100) };

    RENDER_PSO_CALLS.store(0, Ordering::Relaxed);
    COMPUTE_PSO_CALLS.store(0, Ordering::Relaxed);
    let gfx = Graphics {
        vtbl: &super::VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: dev_ptr,
        is_compute: false,
        desc_hash: 0,
        cached_metal_hash: None,
        pso: normal_gfx_pso,
        slot_mask: 0,
        fill_mode: 0,
        cull_mode: 0,
        depth_clip_mode: 0,
        winding: 0,
        depth_bias: 0.0,
        slope_scale: 0.0,
        depth_bias_clamp: 0.0,
        forced_sample_count: 0,
        geometry: false,
        tessellation: false,
        has_ps: false,
        color_writes_mask: 0,
        writes_uav: false,
        pre_raster_reads_uav: false,
        ps_reads_uav: false,
        vs_reads_texture: false,
        depth_reads: false,
        depth_writes: false,
        stencil_reads: false,
        stencil_writes: false,
        threads_per_patch: 0,
        patch_per_group: 0,
        depth_stencil_states: [const { None }; 6],
        geometry_variants: Mutex::new([const { None }; 6]),
        geometry_state: None,
        tessellation_variants: Mutex::new([const { None }; 3]),
        tessellation_state: None,
        icb_recipe: Some(Arc::new(GraphicsIcbRecipe {
            info,
            vs_func: RecipeFunction::Retained(vs_func),
            ps_func: None,
            dual_source_blending: false,
            capture_line: String::new(),
            shard_seed: 0,
            icb_pso: OnceLock::new(),
            superset_variants: Mutex::new(Vec::new()),
        })),
    };
    // SAFETY: `dev_ptr` retained for `gfx` (`Graphics::drop` releases one ref).
    unsafe { crate::com::add_ref_com(dev_ptr) };
    let comp = Compute {
        vtbl: &crate::pipeline::compute::VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: dev_ptr,
        is_compute: true,
        desc_hash: 0,
        cached_desc_hash: None,
        pso: normal_comp_pso,
        threadgroup_size: WMTSize {
            width: 8,
            height: 1,
            depth: 1,
        },
        icb_recipe: Some(Arc::new(ComputeIcbRecipe {
            info: comp_info,
            cs_func: RecipeFunction::Retained(cs_func),
            icb_pso: OnceLock::new(),
        })),
    };
    // SAFETY: `dev_ptr` retained for `comp` (`Compute::drop` releases one ref).
    unsafe { crate::com::add_ref_com(dev_ptr) };

    assert_eq!(RENDER_PSO_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(COMPUTE_PSO_CALLS.load(Ordering::Relaxed), 0);

    assert_eq!(gfx.icb_pso_handle(), 0xA101);
    assert_eq!(LAST_RENDER_ICB.load(Ordering::Relaxed), 1);
    assert_eq!(RENDER_PSO_CALLS.load(Ordering::Relaxed), 1);
    // Cached on second call: no second compile.
    assert_eq!(gfx.icb_pso_handle(), 0xA101);
    assert_eq!(RENDER_PSO_CALLS.load(Ordering::Relaxed), 1);

    assert_eq!(comp.icb_pso_handle(), 0xB101);
    assert_eq!(LAST_COMPUTE_ICB.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_COMPUTE_MAX_THREADS.load(Ordering::Relaxed), 8);
    assert_eq!(COMPUTE_PSO_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(comp.icb_pso_handle(), 0xB101);
    assert_eq!(COMPUTE_PSO_CALLS.load(Ordering::Relaxed), 1);

    drop(gfx);
    drop(comp);
    // SAFETY: release initial `Device::new_dummy` ref.
    unsafe { crate::com::release_com(dev_ptr) };
}

#[test]
fn geometry_object_tgsize_is_multiple_of_sgwidth_matches_warp_dispatch() {
    // (primitive_topology_type, gs_input_primitive, strip, expected)
    // D3D12_PRIMITIVE_TOPOLOGY_TYPE: 0=UNDEFINED, 1=POINT, 2=LINE, 3=TRIANGLE
    // GS input primitive: 1=POINT, 2=LINE, 3=TRIANGLE, 6=LINE_ADJ, 7=TRIANGLE_ADJ
    let cases = [
        (1, 1, false, true),  // point
        (2, 2, false, true),  // line
        (2, 6, false, true),  // line-adj
        (3, 3, true, true),   // triangle-strip
        (3, 3, false, false), // triangle-list
        (3, 7, false, false), // triangle-adj list
        (0, 1, false, true),  // undefined topo -> GS point
        (0, 2, false, true),  // undefined topo -> GS line
        (0, 6, false, true),  // undefined topo -> GS line-adj
        (0, 3, true, true),   // undefined topo -> GS triangle-strip
        (0, 3, false, false), // undefined topo -> GS triangle-list
    ];
    for (topo, gs_prim, strip, expected) in cases {
        assert_eq!(
            geometry_object_tgsize_is_multiple_of_sgwidth(topo, gs_prim, strip),
            expected,
            "topo={topo}, gs_prim={gs_prim}, strip={strip}"
        );
    }
}

#[test]
fn superset_pso_handle_preserves_enabled_rtv_format_and_adapts_disabled_or_invalid() {
    use winemetal_wire::{WMT_COLOR_WRITE_MASK_ALL, WMT_COLOR_WRITE_MASK_NONE};

    use super::{SupersetPipelineKey, apply_superset_key_to_info};

    // SAFETY: `WMTRenderPipelineInfo` is a `#[repr(C)]` plain-old-data wire struct valid when zeroed.
    let mut base: WMTRenderPipelineInfo = unsafe { zeroed() };
    base.colors[0].pixel_format = 70; // RGBA8Unorm (distinct from sRGB view fmt 71)
    base.colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;
    base.colors[0].blending_enabled = 1;
    base.colors[1].pixel_format = 0; // INVALID
    base.colors[1].write_mask = WMT_COLOR_WRITE_MASK_ALL;
    base.colors[2].pixel_format = 80;
    base.colors[2].write_mask = WMT_COLOR_WRITE_MASK_ALL;
    base.colors[2].blending_enabled = 1;

    let key = SupersetPipelineKey {
        colors: [71, 115, 81, 0, 0, 0, 0, 0],
        depth: 252,
        stencil: 0,
        disabled_color_mask: 1 << 2,
        support_indirect_command_buffers: false,
    };
    let adapted = apply_superset_key_to_info(&base, key);
    assert_eq!(adapted.support_indirect_command_buffers, 0);
    let icb_adapted = apply_superset_key_to_info(
        &base,
        SupersetPipelineKey {
            support_indirect_command_buffers: true,
            ..key
        },
    );
    assert_eq!(icb_adapted.support_indirect_command_buffers, 1);
    assert_eq!(
        adapted.colors[0].pixel_format, 70,
        "enabled RTV slot with compiled format must preserve its UNORM vs sRGB format"
    );
    assert_eq!(adapted.colors[0].write_mask, WMT_COLOR_WRITE_MASK_ALL);
    assert_eq!(
        adapted.colors[1].pixel_format, 115,
        "INVALID RTV slot must adopt superset pixel format"
    );
    assert_eq!(
        adapted.colors[2].pixel_format, 81,
        "disabled RTV slot must adopt superset pixel format and disable writes/blend"
    );
    assert_eq!(adapted.colors[2].write_mask, WMT_COLOR_WRITE_MASK_NONE);
    assert_eq!(adapted.colors[2].blending_enabled, 0);
    assert_eq!(adapted.depth_pixel_format, 252);
}

#[test]
fn initialize_pso_fields_skips_rtvs_not_in_valid_render_targets() {
    use dxmt_util::dxgi_consts::DXGI_FORMAT_R8G8B8A8_UNORM;
    use winemetal_wire::{WMT_PIXEL_FORMAT_INVALID, WMT_PIXEL_FORMAT_RGBA8_UNORM};

    let dev = Device::new_dummy();
    // SAFETY: `GraphicsPipelineStateDesc` is an all-zero-valid POD C struct.
    let mut desc = unsafe { zeroed::<GraphicsPipelineStateDesc>() };
    desc.num_render_targets = 3;
    desc.rtv_formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.rtv_formats[1] = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.rtv_formats[2] = DXGI_FORMAT_R8G8B8A8_UNORM;

    // Null PS -> valid_render_targets == 0 skips every RTV slot.
    let mut no_ps_info = render_pipeline_info();
    let mut dual_source = false;
    let hr = initialize_pso_fields(
        &dev,
        &desc,
        false,
        0,
        &mut PsoCommonTarget {
            colors: &mut no_ps_info.colors,
            depth_pixel_format: &mut no_ps_info.depth_pixel_format,
            stencil_pixel_format: &mut no_ps_info.stencil_pixel_format,
            input_primitive_topology: Some(&mut no_ps_info.input_primitive_topology),
            raster_sample_count: &mut no_ps_info.raster_sample_count,
            support_icb: &mut no_ps_info.support_indirect_command_buffers,
            alpha_to_coverage_enabled: &mut no_ps_info.alpha_to_coverage_enabled,
            dual_source_blending: &mut dual_source,
        },
    );
    assert_eq!(hr, crate::com::S_OK);
    for c in &no_ps_info.colors {
        assert_eq!(c.pixel_format, WMT_PIXEL_FORMAT_INVALID);
    }

    // Only bits 0 and 2 set -> slot 1 stays WMT_PIXEL_FORMAT_INVALID.
    let mut masked_info = render_pipeline_info();
    let hr = initialize_pso_fields(
        &dev,
        &desc,
        false,
        0b101,
        &mut PsoCommonTarget {
            colors: &mut masked_info.colors,
            depth_pixel_format: &mut masked_info.depth_pixel_format,
            stencil_pixel_format: &mut masked_info.stencil_pixel_format,
            input_primitive_topology: Some(&mut masked_info.input_primitive_topology),
            raster_sample_count: &mut masked_info.raster_sample_count,
            support_icb: &mut masked_info.support_indirect_command_buffers,
            alpha_to_coverage_enabled: &mut masked_info.alpha_to_coverage_enabled,
            dual_source_blending: &mut dual_source,
        },
    );
    assert_eq!(hr, crate::com::S_OK);
    assert_eq!(
        masked_info.colors[0].pixel_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
    assert_eq!(masked_info.colors[1].pixel_format, WMT_PIXEL_FORMAT_INVALID);
    assert_eq!(
        masked_info.colors[2].pixel_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
}

#[test]
fn compute_color_writes_mask_tracks_formats_write_masks_and_rasterization() {
    let base_colors = render_pipeline_info().colors;

    // 1. Valid formats with non-NONE write masks set bits; NONE and INVALID are skipped.
    let mut colors = base_colors;
    colors[0].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;
    colors[1].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    colors[1].write_mask = WMT_COLOR_WRITE_MASK_NONE;
    colors[2].pixel_format = WMT_PIXEL_FORMAT_INVALID;
    colors[2].write_mask = WMT_COLOR_WRITE_MASK_ALL;
    colors[5].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    colors[5].write_mask = WMT_COLOR_WRITE_MASK_ALPHA;
    assert_eq!(compute_color_writes_mask(&colors, 1), (1 << 0) | (1 << 5));

    // 2. Rasterization disabled forces mask == 0 even when targets have write masks.
    assert_eq!(compute_color_writes_mask(&colors, 0), 0);

    // 3. All slots invalid/NONE yields 0.
    assert_eq!(compute_color_writes_mask(&base_colors, 1), 0);
}

#[test]
fn depth_stencil_access_prunes_noop_depth_stencil_and_culled_faces() {
    const CULL_NONE: u32 = 1;
    const CULL_FRONT: u32 = 2;
    const TOPO_LINE: u32 = 2;
    const TOPO_TRIANGLE: u32 = 3;
    const STENCIL_OP_REPLACE: u32 = 3;

    let keep_always = DepthStencilOpDesc {
        stencil_fail_op: STENCIL_OP_KEEP,
        stencil_depth_fail_op: STENCIL_OP_KEEP,
        stencil_pass_op: STENCIL_OP_KEEP,
        stencil_func: COMPARISON_FUNC_ALWAYS,
    };
    let make_noop_ds = || DepthStencilDesc {
        depth_enable: 1,
        depth_write_mask: 0,
        depth_func: COMPARISON_FUNC_ALWAYS,
        stencil_enable: 1,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        front_face: keep_always,
        back_face: keep_always,
    };

    // 1. depth_enable=1, depth_write_mask=0, depth_func=ALWAYS + KEEP/ALWAYS stencil -> all false.
    let mut ds = make_noop_ds();
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_NONE, &ds),
        (false, false, false, false)
    );

    // 2. Depth read-only test (depth_func != ALWAYS) vs depth write with ALWAYS.
    ds.depth_func = COMPARISON_FUNC_LESS;
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_NONE, &ds),
        (true, false, false, false)
    );
    ds.depth_func = COMPARISON_FUNC_ALWAYS;
    ds.depth_write_mask = DEPTH_WRITE_MASK_ALL;
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_NONE, &ds),
        (true, true, false, false)
    );

    // 3. `stencil_read_mask == 0` disables stencil test read when no face writes stencil.
    let mut ds_read = DepthStencilDesc {
        depth_enable: 0,
        depth_write_mask: 0,
        stencil_read_mask: 0,
        front_face: DepthStencilOpDesc {
            stencil_func: COMPARISON_FUNC_LESS,
            ..keep_always
        },
        back_face: keep_always,
        ..make_noop_ds()
    };
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_NONE, &ds_read),
        (false, false, false, false)
    );
    ds_read.stencil_read_mask = 0x1;
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_NONE, &ds_read),
        (false, false, true, false)
    );

    // 4. Culled front/back faces are ignored for triangles, but kept for points/lines (< 3).
    let front_write_face = DepthStencilOpDesc {
        stencil_pass_op: STENCIL_OP_REPLACE,
        stencil_func: COMPARISON_FUNC_ALWAYS,
        ..keep_always
    };
    let ds_front_write = DepthStencilDesc {
        depth_enable: 0,
        depth_write_mask: 0,
        front_face: front_write_face,
        back_face: keep_always,
        ..make_noop_ds()
    };
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_FRONT, &ds_front_write),
        (false, false, false, false)
    );
    assert_eq!(
        depth_stencil_access(TOPO_LINE, CULL_FRONT, &ds_front_write),
        (false, false, true, true)
    );

    let ds_back_test = DepthStencilDesc {
        depth_enable: 0,
        depth_write_mask: 0,
        front_face: keep_always,
        back_face: DepthStencilOpDesc {
            stencil_func: COMPARISON_FUNC_LESS,
            ..keep_always
        },
        ..make_noop_ds()
    };
    assert_eq!(
        depth_stencil_access(TOPO_TRIANGLE, CULL_MODE_BACK, &ds_back_test),
        (false, false, false, false)
    );
    assert_eq!(
        depth_stencil_access(TOPO_LINE, CULL_MODE_BACK, &ds_back_test),
        (false, false, true, false)
    );
}

fn build_v4_sig_blob(entries: &[(&[u8], u32, u32, u32, u8)]) -> Vec<u8> {
    let count = u32::try_from(entries.len()).expect("count fits u32");
    let records_start = 8usize;
    let names_start = records_start + entries.len() * 24;
    let mut blob = vec![0u8; names_start];
    blob[0..4].copy_from_slice(&count.to_le_bytes());
    blob[4..8].copy_from_slice(&(8u32).to_le_bytes());
    for (idx, &(name, sem_idx, sys_val, reg, mask)) in entries.iter().enumerate() {
        let name_off = u32::try_from(blob.len()).expect("offset fits u32");
        blob.extend_from_slice(name);
        blob.push(0);
        let rec = records_start + idx * 24;
        blob[rec..rec + 4].copy_from_slice(&name_off.to_le_bytes());
        blob[rec + 4..rec + 8].copy_from_slice(&sem_idx.to_le_bytes());
        blob[rec + 8..rec + 12].copy_from_slice(&sys_val.to_le_bytes());
        blob[rec + 12..rec + 16].copy_from_slice(&3u32.to_le_bytes()); // float32
        blob[rec + 16..rec + 20].copy_from_slice(&reg.to_le_bytes());
        blob[rec + 20] = mask;
        blob[rec + 21] = mask;
    }
    blob
}

#[test]
fn compute_live_vs_outputs_prunes_unconsumed_and_handles_no_ps_and_case() {
    let vs_sig = build_v4_sig_blob(&[
        (b"SV_Position", 0, 1, 0, 0b1111), // sys_val != 0 -> register 0, bits 0..3
        (b"TEXCOORD", 0, 0, 1, 0b0011),    // reg 1 xy -> bits 4..5
        (b"NORMAL", 0, 0, 2, 0b0111),      // reg 2 xyz -> bits 8..10 (unused in PS)
        (b"COLOR", 1, 0, 3, 0b1111),       // reg 3 xyzw -> bits 12..15 (case match)
    ]);
    let vs_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::OSGN, &vs_sig)])
        .expect("vs dxil container");
    let vs_dxbc = container::build(&[(fourcc::SHDR, b"shdr"), (fourcc::OSGN, &vs_sig)])
        .expect("vs dxbc container");

    // 1. Non-DXIL falls back to all-live sentinel.
    assert_eq!(
        compute_live_vs_outputs(&vs_dxbc, false, &[], 0, [u32::MAX; 4]),
        [u32::MAX; 4]
    );

    // 2. Depth-only (`has_ps == false`) on DXIL prunes all varyings -> `[0; 4]`.
    assert_eq!(
        compute_live_vs_outputs(&vs_dxil, false, &[], 0, [u32::MAX; 4]),
        [0; 4]
    );

    // 3. Paired PS consumes `tExCoOrD0` (reg 0, used bit 0) and `cOlOr1` (reg 2, used bit 2),
    //    while `NORMAL0` (reg 1) is masked out by `ps_used_input_mask` (`!(1 << 1)`).
    let ps_sig = build_v4_sig_blob(&[
        (b"tExCoOrD", 0, 0, 0, 0b0011),
        (b"NORMAL", 0, 0, 1, 0b0111),
        (b"cOlOr", 1, 0, 2, 0b1111),
    ]);
    let ps_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::ISGN, &ps_sig)])
        .expect("ps dxil container");

    let live =
        compute_live_vs_outputs(&vs_dxil, true, &ps_dxil, (1 << 0) | (1 << 2), [u32::MAX; 4]);
    // Expected bits:
    // - SV_Position (reg 0, mask 0b1111): bits 0..=3 -> 0x000f
    // - TEXCOORD0 (reg 1, mask 0b0011): bits 4..=5 -> 0x0030
    // - NORMAL0 (reg 2): pruned
    // - COLOR1 (reg 3, mask 0b1111): bits 12..=15 -> 0xf000
    assert_eq!(live, [0xf03f, 0, 0, 0]);
}

#[test]
fn compute_live_vs_outputs_prunes_per_component_with_shifted_start_col() {
    // VS outputs:
    // - SV_Position @ reg 0 mask 0b1111 -> bits 0..=3
    // - TEXCOORD0   @ reg 1 mask 0b1100 (start_col=2, cols=2: z,w -> bits 6,7)
    // - COLOR0      @ reg 2 mask 0b1111 (start_col=0, cols=4 -> bits 8..=11)
    let vs_sig = build_v4_sig_blob(&[
        (b"SV_Position", 0, 1, 0, 0b1111),
        (b"TEXCOORD", 0, 0, 1, 0b1100),
        (b"COLOR", 0, 0, 2, 0b1111),
    ]);
    let vs_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::OSGN, &vs_sig)])
        .expect("vs dxil container");

    // PS inputs:
    // - TEXCOORD0 @ reg 0 mask 0b0110 (start_col=1, cols=2; only relative col 1 => p_col=2)
    // - COLOR0    @ reg 1 mask 0b1111 (only col 1 and col 2 live in PS -> bits 5,6 of reg 1)
    let ps_sig = build_v4_sig_blob(&[(b"TEXCOORD", 0, 0, 0, 0b0110), (b"COLOR", 0, 0, 1, 0b1111)]);
    let ps_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::ISGN, &ps_sig)])
        .expect("ps dxil container");

    // `ps_used_input_scalars[0]`:
    // - reg 0 col 2 => bit 2
    // - reg 1 col 1,2 => bits 5,6
    let ps_scalars = [(1u32 << 2) | (1u32 << 5) | (1u32 << 6), 0, 0, 0];
    let live = compute_live_vs_outputs(&vs_dxil, true, &ps_dxil, 0b11, ps_scalars);
    // Expected VS live bits:
    // - SV_Position (reg 0): 0b1111 -> 0x000f
    // - TEXCOORD0 (reg 1): relative c=1 => q_col = 2 + 1 = 3 -> bit 7 (0x0080)
    // - COLOR0 (reg 2): cols 1,2 -> bits 9,10 (0x0600)
    assert_eq!(live, [0x068f, 0, 0, 0]);
}

#[test]
fn binary_archive_two_step_hit_and_miss_flush() {
    let _guard = dxmt_util::sync::lock(&ARCHIVE_TEST_LOCK);

    let dir = std::env::temp_dir().join(format!("dxmt-ba-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    let archive_base = dir.join("pipelines_test.bin");
    let archive_str = archive_base.to_str().expect("utf8 path").to_owned();

    let ba = crate::shader_cache::BinaryArchiveCache::open_at_path(0xD001, &archive_str)
        .expect("BinaryArchiveCache opens cleanly");
    let mut dev = Device::new_dummy();
    dev.binary_archive = Some(Arc::clone(&ba));

    let seed = crate::shader_cache::digest_seed(&[0x42; 20]);
    let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let shard_idx = usize::try_from(mixed % (crate::shader_cache::ARCHIVE_SHARDS as u64)).unwrap();
    let shard_path = dir.join(format!("pipelines_test_s{shard_idx:02}.bin"));
    let delta1_path = dir.join(format!("pipelines_test_s{shard_idx:02}_d1.bin"));

    // SAFETY: `WMTRenderPipelineInfo` is a POD C struct of plain integers/pointers.
    let mut info: WMTRenderPipelineInfo = unsafe { core::mem::zeroed() };
    info.vertex_function = 0x1001;
    info.fragment_function = 0x1002;
    info.rasterization_enabled = 1;
    info.colors[0].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    info.colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;

    crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_PROBE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_COMPILE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::LAST_RENDER_COMPILE_ARCHIVE.store(0, Ordering::Relaxed);

    // 0. Empty shard has `lookup_len == 0`: skips Step 1/2 probes, compiles into staging, and
    //    `flush_all(true)` atomically writes the `_sXX.bin` shard file.
    crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.store(true, Ordering::Relaxed);
    let mut err = 123_u64;
    let pso_cold = dev.create_render_pso(0xD001, &info, seed, &mut err);
    assert_eq!(pso_cold, 0xA100);
    assert_eq!(err, 0);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        crate::tests::LAST_RENDER_COMPILE_ARCHIVE.load(Ordering::Relaxed),
        ba.shard(seed).staging_handle()
    );
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert!(shard_path.exists());
    assert_eq!(std::fs::read(&shard_path).unwrap(), b"ARCHIVE");

    // Reopen cache with `sXX.bin` on disk for warm lookup tests.
    let ba = crate::shader_cache::BinaryArchiveCache::open_at_path(0xD001, &archive_str)
        .expect("BinaryArchiveCache reopens cleanly");
    dev.binary_archive = Some(Arc::clone(&ba));

    // 1. Archive probe hit: Step 1 returns PSO directly; no serialize, no dirty entries.
    crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.store(false, Ordering::Relaxed);
    let mut err = 123_u64;
    let pso_hit = dev.create_render_pso(0xD001, &info, seed, &mut err);
    assert_eq!(pso_hit, 0xA100);
    assert_eq!(err, 0);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert!(!delta1_path.exists());

    // 2. Depth-only (`fragment_function == 0`) bypasses archive lookup and serialization.
    let mut depth_only = info;
    depth_only.fragment_function = 0;
    let mut err = 0_u64;
    let pso_depth = dev.create_render_pso(0xD001, &depth_only, seed, &mut err);
    assert_eq!(pso_depth, 0xA100);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );

    // 2b. Zero-color-write (`color_writes_mask == 0`) bypasses archive lookup and serialization.
    let mut zero_color = info;
    zero_color.colors[0].write_mask = WMT_COLOR_WRITE_MASK_NONE;
    let mut err = 0_u64;
    let pso_zero_color = dev.create_render_pso(0xD001, &zero_color, seed, &mut err);
    assert_eq!(pso_zero_color, 0xA100);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );

    // 3. Archive probe miss on warm shard: Step 1 + Step 2 re-probe fail, compile serializes
    //    into fresh staging, marks dirty, and `flush_all(true)` atomically writes `_d1.bin`.
    crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.store(true, Ordering::Relaxed);
    let mut err = 0_u64;
    let pso_miss = dev.create_render_pso(0xD001, &info, seed, &mut err);
    assert_eq!(pso_miss, 0xA100);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 3);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        2
    );
    assert_eq!(
        crate::tests::LAST_RENDER_COMPILE_ARCHIVE.load(Ordering::Relaxed),
        ba.shard(seed).archive_handle()
    );
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        2
    );
    assert!(delta1_path.exists());
    assert_eq!(std::fs::read(&delta1_path).unwrap(), b"ARCHIVE");

    // Clean up test temp folder.
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_mesh_pso_bypasses_binary_archive() {
    let _guard = dxmt_util::sync::lock(&ARCHIVE_TEST_LOCK);

    let dir = std::env::temp_dir().join(format!("dxmt-mesh-ba-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    let archive_base = dir.join("mesh_pipelines_test.bin");
    let archive_str = archive_base.to_str().expect("utf8 path").to_owned();

    let ba = crate::shader_cache::BinaryArchiveCache::open_at_path(0xD002, &archive_str)
        .expect("BinaryArchiveCache opens cleanly");
    let mut dev = Device::new_dummy();
    dev.binary_archive = Some(Arc::clone(&ba));

    let seed = crate::shader_cache::digest_seed(&[0x55; 20]);
    let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let shard_idx = usize::try_from(mixed % (crate::shader_cache::ARCHIVE_SHARDS as u64)).unwrap();
    let shard_path = dir.join(format!("mesh_pipelines_test_s{shard_idx:02}.bin"));

    // SAFETY: `WMTMeshRenderPipelineInfo` is a POD C struct of plain integers/pointers.
    let mut info: WMTMeshRenderPipelineInfo = unsafe { core::mem::zeroed() };
    info.object_function = 0x1000;
    info.mesh_function = 0x1001;
    info.fragment_function = 0x1002;
    info.rasterization_enabled = 1;
    info.colors[0].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    info.colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;

    MESH_PSO_CALLS.store(0, Ordering::Relaxed);
    MESH_PROBE_CALLS.store(0, Ordering::Relaxed);
    MESH_COMPILE_WITH_ARCHIVE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.store(0, Ordering::Relaxed);

    let mut err = 123_u64;
    let pso = dev.create_mesh_pso(0xD002, &info, seed, &mut err);
    assert_eq!(pso, 0xA200);
    assert_eq!(err, 0);
    assert_eq!(MESH_PSO_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(MESH_PROBE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(MESH_COMPILE_WITH_ARCHIVE_CALLS.load(Ordering::Relaxed), 0);

    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        0
    );
    assert!(!shard_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binary_archive_serialize_error_poisons_shard_without_requeue() {
    let _guard = dxmt_util::sync::lock(&ARCHIVE_TEST_LOCK);

    let dir = std::env::temp_dir().join(format!("dxmt-ba-poison-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    let archive_base = dir.join("poison_test.bin");
    let archive_str = archive_base.to_str().expect("utf8 path").to_owned();

    let ba = crate::shader_cache::BinaryArchiveCache::open_at_path(0xD008, &archive_str)
        .expect("BinaryArchiveCache opens cleanly");
    let mut dev = Device::new_dummy();
    dev.binary_archive = Some(Arc::clone(&ba));

    let seed = crate::shader_cache::digest_seed(&[0x66; 20]);
    let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let shard_idx = usize::try_from(mixed % (crate::shader_cache::ARCHIVE_SHARDS as u64)).unwrap();
    let shard_path = dir.join(format!("poison_test_s{shard_idx:02}.bin"));

    // SAFETY: `WMTRenderPipelineInfo` is a POD C struct of plain integers/pointers.
    let mut info: WMTRenderPipelineInfo = unsafe { core::mem::zeroed() };
    info.vertex_function = 0x1001;
    info.fragment_function = 0x1002;
    info.rasterization_enabled = 1;
    info.colors[0].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    info.colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;

    crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_PROBE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_COMPILE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::LAST_RENDER_COMPILE_ARCHIVE.store(0, Ordering::Relaxed);
    RENDER_PSO_CALLS.store(0, Ordering::Relaxed);
    crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.store(true, Ordering::Relaxed);
    crate::tests::SIMULATE_ARCHIVE_SERIALIZE_ERROR.store(true, Ordering::Relaxed);

    let mut err = 0_u64;
    let pso = dev.create_render_pso(0xD008, &info, seed, &mut err);
    assert_eq!(pso, 0xA100);
    assert_eq!(err, 0);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );

    // First flush hits serialize error, marks the shard poisoned, and drops dirty count.
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert!(ba.shard(seed).is_poisoned());
    assert!(!shard_path.exists());

    // Second flush makes 0 additional serialize calls because the error did not re-queue dirty entries.
    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );

    // Subsequent PSO creation on the poisoned shard bypasses archive probe/serialization cleanly.
    let mut err2 = 0_u64;
    let pso2 = dev.create_render_pso(0xD008, &info, seed, &mut err2);
    assert_eq!(pso2, 0xA100);
    assert_eq!(err2, 0);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert_eq!(RENDER_PSO_CALLS.load(Ordering::Relaxed), 2);

    crate::tests::SIMULATE_ARCHIVE_SERIALIZE_ERROR.store(false, Ordering::Relaxed);
    crate::tests::SIMULATE_ARCHIVE_PROBE_MISS.store(false, Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binary_archive_open_shared_deduplicates_and_release_device_flushes_last() {
    let _guard = dxmt_util::sync::lock(&ARCHIVE_TEST_LOCK);

    let dir = std::env::temp_dir().join(format!("dxmt-ba-shared-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    let archive_base = dir.join("shared_test.bin");
    let archive_str = archive_base.to_str().expect("utf8 path").to_owned();

    let ba1 = crate::shader_cache::BinaryArchiveCache::open_shared_at_path(0xD009, &archive_str)
        .expect("first open_shared_at_path succeeds");
    let ba2 = crate::shader_cache::BinaryArchiveCache::open_shared_at_path(0xD009, &archive_str)
        .expect("second open_shared_at_path succeeds");
    assert!(Arc::ptr_eq(&ba1, &ba2));

    let seed = crate::shader_cache::digest_seed(&[0x77; 20]);
    let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let shard_idx = usize::try_from(mixed % (crate::shader_cache::ARCHIVE_SHARDS as u64)).unwrap();
    let shard_path = dir.join(format!("shared_test_s{shard_idx:02}.bin"));

    ba1.shard(seed).note_added_unlocked();
    crate::tests::SIMULATE_ARCHIVE_SERIALIZE_ERROR.store(false, Ordering::Relaxed);
    crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.store(0, Ordering::Relaxed);

    // Releasing the first device while `ba2` is still active does not flush.
    ba1.release_device();
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        0
    );
    assert!(!shard_path.exists());

    // Releasing the last active device flushes dirty shards once and removes the registry entry.
    ba2.release_device();
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        1
    );
    assert!(shard_path.exists());

    let ba3 = crate::shader_cache::BinaryArchiveCache::open_shared_at_path(0xD009, &archive_str)
        .expect("re-open after release_device succeeds");
    assert!(!Arc::ptr_eq(&ba2, &ba3));
    ba3.release_device();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_render_pso_unarchived_bypasses_binary_archive() {
    let _guard = dxmt_util::sync::lock(&ARCHIVE_TEST_LOCK);

    let dir = std::env::temp_dir().join(format!("dxmt-ba-unarchived-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    let archive_base = dir.join("unarchived_test.bin");
    let archive_str = archive_base.to_str().expect("utf8 path").to_owned();

    let ba = crate::shader_cache::BinaryArchiveCache::open_at_path(0xD00A, &archive_str)
        .expect("BinaryArchiveCache opens cleanly");
    let mut dev = Device::new_dummy();
    dev.binary_archive = Some(Arc::clone(&ba));

    // SAFETY: `WMTRenderPipelineInfo` is a POD C struct of plain integers/pointers.
    let mut info: WMTRenderPipelineInfo = unsafe { core::mem::zeroed() };
    info.vertex_function = 0x1001;
    info.fragment_function = 0x1002;
    info.rasterization_enabled = 1;
    info.colors[0].pixel_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    info.colors[0].write_mask = WMT_COLOR_WRITE_MASK_ALL;

    RENDER_PSO_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_PROBE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::RENDER_COMPILE_CALLS.store(0, Ordering::Relaxed);
    crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.store(0, Ordering::Relaxed);

    let mut err = 123_u64;
    let pso = dev.create_render_pso_unarchived(0xD00A, &info, &mut err);
    assert_eq!(pso, 0xA100);
    assert_eq!(err, 0);
    assert_eq!(RENDER_PSO_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(crate::tests::RENDER_PROBE_CALLS.load(Ordering::Relaxed), 0);
    assert_eq!(
        crate::tests::RENDER_COMPILE_CALLS.load(Ordering::Relaxed),
        0
    );

    ba.flush_all(true);
    assert_eq!(
        crate::tests::BINARY_ARCHIVE_SERIALIZE_CALLS.load(Ordering::Relaxed),
        0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_vertex_pso_row_effect_deps_prunes_varyings_for_dead_targets() {
    let vs_sig = build_v4_sig_blob(&[
        (b"SV_Position", 0, 1, 0, 0b1111), // reg 0 -> bits 0..=3
        (b"TEXCOORD", 0, 0, 1, 0b1111),    // reg 1 -> bits 4..=7
        (b"NORMAL", 0, 0, 2, 0b1111),      // reg 2 -> bits 8..=11
        (b"COLOR", 0, 0, 3, 0b1111),       // reg 3 -> bits 12..=15
    ]);
    let vs_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::OSGN, &vs_sig)])
        .expect("vs dxil container");
    let ps_sig = build_v4_sig_blob(&[
        (b"TEXCOORD", 0, 0, 0, 0b1111), // row 0: target 0 + discard (bit 0 | bit 8)
        (b"NORMAL", 0, 0, 1, 0b1111),   // row 1: target 1 only (bit 1)
        (b"COLOR", 0, 0, 2, 0b1111),    // row 2: target 0 only (bit 0)
    ]);
    let ps_dxil = container::build(&[(fourcc::DXIL, b"dxil"), (fourcc::ISGN, &ps_sig)])
        .expect("ps dxil container");

    let packed_deps: u128 = (1_u128 << 127)
        | u128::from((1_u16 << 0) | (1_u16 << 8))
        | (u128::from(1_u16 << 1) << 9)
        | (u128::from(1_u16 << 0) << 18);

    // SAFETY: `MtlShaderReflection` is a POD struct of integer fields.
    let mut refl: MtlShaderReflection = unsafe { core::mem::zeroed() };
    refl.uav_slot_mask = u64::try_from(packed_deps & u128::from(u64::MAX)).unwrap();
    refl.argument_table_qwords = u32::try_from((packed_deps >> 64) & u128::from(u32::MAX)).unwrap();
    refl.constant_buffer_slot_mask =
        u16::try_from((packed_deps >> 96) & u128::from(u16::MAX)).unwrap();
    refl.sampler_slot_mask = u16::try_from((packed_deps >> 112) & u128::from(u16::MAX)).unwrap();

    // 1. Partial MRT (`pixel_formats[1] == u32::MAX` -> dead_ps_targets = 0b10): NORMAL pruned.
    let mut mask_mrt = 0b111_u32;
    let mut scalars_mrt = [0x0fff_u32, 0, 0, 0];
    prune_ps_inputs_by_row_deps(&refl, 0b10, &mut mask_mrt, &mut scalars_mrt);
    assert_eq!(mask_mrt, 0b101);
    assert_eq!(scalars_mrt, [0x0f0f, 0, 0, 0]);
    assert_eq!(
        compute_live_vs_outputs(&vs_dxil, true, &ps_dxil, mask_mrt, scalars_mrt),
        [0xf0ff, 0, 0, 0]
    );

    // 2. Alpha-masked (`dead_ps_targets == 0xFF`): only TEXCOORD0 (discard) stays live.
    let mut mask_alpha = 0b111_u32;
    let mut scalars_alpha = [0x0fff_u32, 0, 0, 0];
    prune_ps_inputs_by_row_deps(&refl, u8::MAX, &mut mask_alpha, &mut scalars_alpha);
    assert_eq!(mask_alpha, 0b001);
    assert_eq!(scalars_alpha, [0x000f, 0, 0, 0]);
    assert_eq!(
        compute_live_vs_outputs(&vs_dxil, true, &ps_dxil, mask_alpha, scalars_alpha),
        [0x00ff, 0, 0, 0]
    );
}
