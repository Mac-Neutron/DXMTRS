//! `MTLD3D12GraphicsPipelineState` (`d3d12_pipeline_graphics.cpp`, `d3d12_device.hpp:251-274`).

use core::{
    ffi::c_void,
    fmt::Write,
    hash::{Hash, Hasher},
    mem::zeroed,
    ptr,
};
use std::sync::{Arc, Mutex, OnceLock};

use airconv_ir::{
    container::{Code, Container, Error as IrError, fourcc},
    signature::{self, Signature},
};
use dxmt_core::{
    library::{self, render_pipeline_info},
    state_map,
};
use dxmt_util::{
    com::ComObject,
    float_cast::i32_to_f32,
    private_data::{self, HasPrivateData, PrivateData},
    sync::lock,
};
use rustc_hash::FxHasher;
use winemetal_sys::{
    MTLDevice_supportsFamily, Obj,
    sm50::{
        MTL_TESSELLATOR_OUTPUT_TRIANGLE_CW, MTL_TESSELLATOR_TRIANGLE_CCW, MtlShaderReflection,
        SM50_BINDING_INDEX_DRAW_ARGUMENTS, SM50_BINDING_INDEX_ROOT_ARGUMENTS,
        SM50_BINDING_INDEX_STATIC_SAMPLERS, SM50_BINDING_INDEX_VERTEX_BUFFER,
        SM50_INDEX_BUFFER_FORMAT_NONE, SM50_SHADER_COMMON, SM50_SHADER_IA_INPUT_LAYOUT,
        SM50_SHADER_PSO_GEOMETRY_SHADER, SM50_SHADER_PSO_PIXEL_SHADER, SM50_SHADER_PSO_TESSELLATOR,
        SM50_SHADER_PSO_VERTEX_SHADER, SM50_SHADER_ROOT_SIGNATURE, SM50_SHADER_ROOT_SIGNATURE2,
        Sm50IaInputElement, Sm50ShaderCommonData, Sm50ShaderCompilationArgumentData,
        Sm50ShaderIaInputLayoutData, Sm50ShaderPsoGeometryShaderData, Sm50ShaderPsoPixelShaderData,
        Sm50ShaderPsoTessellatorData, Sm50ShaderPsoVertexShaderData, Sm50ShaderRootSignatureData,
    },
};
use winemetal_wire::{
    MemPtr, WMT_BLEND_FACTOR_ONE, WMT_BLEND_FACTOR_ZERO, WMT_BLEND_OPERATION_ADD,
    WMT_COLOR_WRITE_MASK_ALL, WMT_COLOR_WRITE_MASK_ALPHA, WMT_COLOR_WRITE_MASK_NONE,
    WMT_CULL_MODE_BACK, WMT_CULL_MODE_FRONT, WMT_CULL_MODE_NONE, WMT_DEPTH_CLIP_MODE_CLAMP,
    WMT_DEPTH_CLIP_MODE_CLIP, WMT_LOGIC_OPERATION_CLEAR, WMT_PIXEL_FORMAT_INVALID,
    WMT_PIXEL_FORMAT_RGB9E5_FLOAT, WMT_PRIMITIVE_TOPOLOGY_CLASS_LINE,
    WMT_PRIMITIVE_TOPOLOGY_CLASS_POINT, WMT_PRIMITIVE_TOPOLOGY_CLASS_TRIANGLE,
    WMT_STENCIL_OPERATION_KEEP, WMT_STENCIL_OPERATION_ZERO, WMT_TRIANGLE_FILL_MODE_FILL,
    WMT_TRIANGLE_FILL_MODE_LINES, WMT_WINDING_CLOCKWISE, WMT_WINDING_COUNTER_CLOCKWISE,
    WMTColorAttachmentBlendInfo, WMTDepthStencilInfo, WMTGPU_FAMILY_APPLE7, WMTGPU_FAMILY_APPLE9,
    WMTMeshRenderPipelineInfo, WMTRenderPipelineInfo, original_format,
};

use crate::{
    abi::{
        pipeline::{
            BlendDesc, COMPARISON_FUNC_ALWAYS, DEPTH_WRITE_MASK_ALL, DepthStencilDesc,
            DepthStencilOpDesc, E_NOTIMPL, FILL_MODE_SOLID, GraphicsPipelineStateDesc,
            InputElementDesc, InputLayoutDesc, RasterizerDesc, STENCIL_OP_KEEP, ShaderBytecode,
            StreamOutputDesc,
        },
        vtbl::{ID3D12PipelineStateVtbl, IUnknownVtbl},
    },
    blob::create_blob,
    capture::{
        captured_root_signature, captured_shader, dump_dxil, dxil_capture_mode, log_pipeline,
        name_pipeline,
    },
    com::{
        ComRefCounted, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, Hresult,
        IID_ID3D12_DEVICE_CHILD, IID_ID3D12_OBJECT, IID_ID3D12_PAGEABLE, IID_ID3D12_PIPELINE_STATE,
        IID_IUNKNOWN, S_OK, add_ref_com, init_out_ptr, release_com, vtbl,
    },
    device::Device,
    pipeline::{
        record::{record_graphics, recording_on},
        root_blob, shader_blob,
    },
    root_signature::object::cast_root_signature,
    shader_cache::{
        CachedShader, CompileTarget, FunctionKind, RecipeFunction, Sha1Digest, compile_function,
        compile_recipe_function, digest_seed,
    },
};

static TS_GLOBAL_MUTEX: Mutex<()> = Mutex::new(());

const D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH: u32 = 4;
const REFL_WRITES_UAV: u32 = 1;
const REFL_VS_READS_TEXTURE: u32 = 2;
const REFL_PS_NON_TARGET_EFFECT: u32 = 4;
const REFL_USES_UAV: u32 = 8;

struct GeometryState {
    vertex_shader: Arc<CachedShader>,
    geometry_shader: Arc<CachedShader>,
    elements: Vec<Sm50IaInputElement>,
    rootsig_blob: Vec<u8>,
    _ps_func: Option<Obj>,
    geometry_info: WMTMeshRenderPipelineInfo,
    primitive_topology_type: u32,
    gs_input_primitive: u32,
    capture_line: String,
    failed: [bool; 6],
}

struct TessellationState {
    vertex_shader: Arc<CachedShader>,
    hull_shader: Arc<CachedShader>,
    domain_shader: Arc<CachedShader>,
    elements: Vec<Sm50IaInputElement>,
    rootsig_blob: Vec<u8>,
    _ps_func: Option<Obj>,
    tess_info: WMTMeshRenderPipelineInfo,
    max_potential_tess_factor: u32,
    capture_line: String,
    failed: [bool; 3],
}

/// Attachment signature key for compiling superset-merged render pipeline variants.
#[derive(Debug, PartialEq, Eq)]
pub struct SupersetPipelineKey {
    pub colors: [u32; 8],
    pub depth: u32,
    pub stencil: u32,
    pub disabled_color_mask: u8,
    pub support_indirect_command_buffers: bool,
}

impl Copy for SupersetPipelineKey {}

#[expect(
    clippy::expl_impl_clone_on_copy,
    reason = "manual Copy/Clone avoids derive inventory drift for SupersetPipelineKey"
)]
impl Clone for SupersetPipelineKey {
    fn clone(&self) -> Self {
        *self
    }
}

/// Adapts `base` for superset render-pass merging, preserving compiled non-invalid RTV formats
///
/// on active slots while patching disabled or previously invalid slots from `key`.
#[must_use]
pub fn apply_superset_key_to_info(
    base: &WMTRenderPipelineInfo,
    key: SupersetPipelineKey,
) -> WMTRenderPipelineInfo {
    let mut info = *base;
    for (idx, &fmt) in key.colors.iter().enumerate() {
        if fmt != 0 {
            let disabled = (key.disabled_color_mask & (1_u8 << idx)) != 0;
            if disabled || info.colors[idx].pixel_format == WMT_PIXEL_FORMAT_INVALID {
                info.colors[idx].pixel_format = fmt;
            }
            if disabled {
                info.colors[idx].write_mask = WMT_COLOR_WRITE_MASK_NONE;
                info.colors[idx].blending_enabled = 0;
            }
        }
    }
    if key.depth != 0 {
        info.depth_pixel_format = key.depth;
    }
    if key.stencil != 0 {
        info.stencil_pixel_format = key.stencil;
    }
    info.support_indirect_command_buffers = u8::from(key.support_indirect_command_buffers);
    info
}

/// Retained Metal pipeline descriptor and functions for lazy ICB / superset PSO compilation.
pub struct GraphicsIcbRecipe {
    pub info: WMTRenderPipelineInfo,
    pub vs_func: RecipeFunction,
    pub ps_func: Option<RecipeFunction>,
    pub dual_source_blending: bool,
    pub capture_line: String,
    pub shard_seed: u64,
    pub icb_pso: OnceLock<Option<Obj>>,
    pub superset_variants: Mutex<Vec<(SupersetPipelineKey, Option<Obj>)>>,
}

impl GraphicsIcbRecipe {
    /// Returns (compiling on first use) a `MTLRenderPipelineState` adapted to the superset `key`.
    ///
    /// Color attachments marked in `key.disabled_color_mask` receive `write_mask = 0` and
    /// `blending_enabled = 0` so subset draws leave superset-only render targets untouched.
    #[must_use]
    pub fn superset_pso_handle(&self, device: Option<&Device>, key: SupersetPipelineKey) -> u64 {
        {
            let cache = lock(&self.superset_variants);
            if let Some((_, pso_opt)) = cache.iter().find(|(k, _)| *k == key) {
                return pso_opt.as_ref().map_or(0, Obj::handle);
            }
        }
        let Some(dev) = device else {
            return 0;
        };
        let Some(metal) = dev.mtl.as_ref() else {
            return 0;
        };
        let Some(vs_obj) = self.vs_func.resolve(metal) else {
            return 0;
        };
        let ps_obj = match self.ps_func.as_ref() {
            Some(pf) => match pf.resolve(metal) {
                Some(o) => Some(o),
                None => return 0,
            },
            None => None,
        };
        let mut info = apply_superset_key_to_info(&self.info, key);
        info.vertex_function = vs_obj.handle();
        info.fragment_function = ps_obj.as_ref().map_or(0, Obj::handle);
        let mut err_handle = 0u64;
        let pso_handle = dev.create_render_pso_unarchived(metal.handle(), &info, &mut err_handle);
        drop(ps_obj);
        drop(vs_obj);
        // SAFETY: `err_handle` is 0 or a newly retained `NSError` handle.
        let err_obj = unsafe { Obj::adopt(err_handle) };
        // SAFETY: `pso_handle` is 0 or a newly retained `MTLRenderPipelineState` handle.
        let pso = unsafe { Obj::adopt(pso_handle) };
        if let Some(ref p) = pso {
            if !self.capture_line.is_empty() {
                name_pipeline(
                    p.handle(),
                    format!(
                        "{} superset={:#x}",
                        self.capture_line, key.disabled_color_mask
                    ),
                );
            }
        } else {
            let msg = err_obj
                .as_ref()
                .map_or_else(String::new, library::description);
            crate::err!("Failed to create superset graphics PSO: {msg}");
        }
        let out = pso.as_ref().map_or(0, Obj::handle);
        let mut cache = lock(&self.superset_variants);
        if !cache.iter().any(|(k, _)| *k == key) {
            cache.push((key, pso));
        }
        out
    }
}

/// `MTLD3D12GraphicsPipelineState` (`d3d12_device.hpp:251-274`).
#[repr(C)]
pub struct Graphics {
    pub vtbl: &'static ID3D12PipelineStateVtbl,
    pub com: ComObject,
    pub private_data: PrivateData,
    pub device: *mut Device,
    pub is_compute: bool,
    pub desc_hash: u64,
    pub cached_metal_hash: Option<u64>,
    pub pso: Option<Obj>,
    pub slot_mask: u32,
    pub fill_mode: u32,
    pub cull_mode: u32,
    pub depth_clip_mode: u32,
    pub winding: u32,
    pub depth_bias: f32,
    pub slope_scale: f32,
    pub depth_bias_clamp: f32,
    pub forced_sample_count: u32,
    pub geometry: bool,
    pub tessellation: bool,
    pub has_ps: bool,
    pub color_writes_mask: u8,
    pub writes_uav: bool,
    pub pre_raster_reads_uav: bool,
    pub ps_reads_uav: bool,
    pub vs_reads_texture: bool,
    pub depth_reads: bool,
    pub depth_writes: bool,
    pub stencil_reads: bool,
    pub stencil_writes: bool,
    pub threads_per_patch: u32,
    pub patch_per_group: u32,
    pub depth_stencil_states: [Option<Obj>; 6],
    pub geometry_variants: Mutex<[Option<Obj>; 6]>,
    geometry_state: Option<Mutex<GeometryState>>,
    pub tessellation_variants: Mutex<[Option<Obj>; 3]>,
    tessellation_state: Option<Mutex<TessellationState>>,
    pub icb_recipe: Option<Arc<GraphicsIcbRecipe>>,
}

impl ComRefCounted for Graphics {
    fn com(&self) -> &ComObject {
        &self.com
    }
}

impl Drop for Graphics {
    fn drop(&mut self) {
        if let Some(hash) = self.cached_metal_hash
            && !self.device.is_null()
        {
            // SAFETY: `self.device` was `add_ref_com`'d when `self` was constructed and is live.
            let dev = unsafe { &*self.device };
            let evicted = {
                let mut cache = lock(&dev.graphics_psos);
                if let Some(entry) = cache.get_mut(&hash) {
                    entry.live_refs = entry.live_refs.saturating_sub(1);
                    if entry.live_refs == 0 {
                        cache.remove(&hash)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            drop(evicted);
        }
        if !self.device.is_null() {
            // SAFETY: `self.device` was `add_ref_com`'d when `self` was constructed.
            unsafe { release_com(self.device) };
        }
    }
}

impl Graphics {
    /// Returns (compiling on first use) the mesh-emulation PSO handle for `(strip, index_format)`
    ///
    /// (`GeometryPipeline`, `d3d12_pipeline_graphics.cpp:604`).
    #[must_use]
    pub fn geometry_pipeline(&self, strip: bool, index_format: u32) -> u64 {
        let idx = (usize::from(strip) * 3) + (index_format as usize).min(2);
        let mut variants = lock(&self.geometry_variants);
        if let Some(obj) = variants[idx].as_ref() {
            return obj.handle();
        }
        let Some(state_mu) = self.geometry_state.as_ref() else {
            return 0;
        };
        let mut state = lock(state_mu);
        if state.failed[idx] || self.device.is_null() {
            return 0;
        }
        // SAFETY: `self.device` is non-null and kept alive by `self`.
        let dev = unsafe { &*self.device };
        let Some(metal) = dev.mtl.as_ref() else {
            state.failed[idx] = true;
            return 0;
        };
        // SAFETY: `state` holds valid shader/layout buffers for the duration of the compile.
        if let Ok(pso) = unsafe {
            compile_geometry_variant(dev, metal, self.slot_mask, &mut state, strip, index_format)
        } {
            let handle = pso.handle();
            variants[idx] = Some(pso);
            drop(state);
            drop(variants);
            handle
        } else {
            state.failed[idx] = true;
            drop(state);
            drop(variants);
            0
        }
    }

    /// Returns (compiling on first use) the tessellation mesh PSO handle for `index_format`
    ///
    /// (`0` = non-indexed, `1` = 16-bit index, `2` = 32-bit index).
    #[must_use]
    pub fn tessellation_pipeline(&self, index_format: u32) -> u64 {
        let idx = (index_format as usize).min(2);
        let mut variants = lock(&self.tessellation_variants);
        if let Some(obj) = variants[idx].as_ref() {
            return obj.handle();
        }
        let Some(state_mu) = self.tessellation_state.as_ref() else {
            return 0;
        };
        let mut state = lock(state_mu);
        if state.failed[idx] || self.device.is_null() {
            return 0;
        }
        // SAFETY: `self.device` is non-null and kept alive by `self`.
        let dev = unsafe { &*self.device };
        let Some(metal) = dev.mtl.as_ref() else {
            state.failed[idx] = true;
            return 0;
        };
        let fmt = u32::try_from(idx).unwrap_or(0);
        // SAFETY: `state` holds valid shader/layout buffers for the duration of the compile.
        let compiled =
            unsafe { compile_tessellation_variant(dev, metal, self.slot_mask, &mut state, fmt) };
        if let Ok(pso) = compiled {
            let handle = pso.handle();
            variants[idx] = Some(pso);
            drop(state);
            drop(variants);
            handle
        } else {
            state.failed[idx] = true;
            drop(state);
            drop(variants);
            0
        }
    }

    /// Returns the `MTLDepthStencilState` handle for `(dsv_planar, dsv_readonly_flags)`
    ///
    /// (`GetDepthStencilState`, `d3d12_pipeline_graphics.cpp:788`).
    #[must_use]
    pub fn depth_stencil_state(&self, dsv_planar: u32, dsv_readonly_flags: u32) -> u64 {
        if dsv_planar == 0 {
            if self.device.is_null() {
                return 0;
            }
            // SAFETY: `self.device` is non-null and kept alive by `self`.
            let dev = unsafe { &*self.device };
            return dev
                .default_depth_stencil_state
                .as_ref()
                .map_or(0, Obj::handle);
        }
        if dsv_planar == 1 {
            let idx = if (dsv_readonly_flags & 1) != 0 { 5 } else { 4 };
            return self.depth_stencil_states[idx]
                .as_ref()
                .map_or(0, Obj::handle);
        }
        let idx = match dsv_readonly_flags {
            3 => 3,
            2 => 2,
            1 => 1,
            _ => 0,
        };
        self.depth_stencil_states[idx]
            .as_ref()
            .map_or(0, Obj::handle)
    }

    /// Returns (compiling on first use) a `MTLRenderPipelineState` with
    ///
    /// `support_indirect_command_buffers = 1`, falling back to `self.pso` if compilation fails
    /// or no Metal device is attached.
    #[must_use]
    pub fn icb_pso_handle(&self) -> u64 {
        let fallback = self.pso.as_ref().map_or(0, Obj::handle);
        let Some(recipe) = self.icb_recipe.as_ref() else {
            return fallback;
        };
        if self.device.is_null() {
            return fallback;
        }
        // SAFETY: `self.device` is non-null and kept alive by `self`.
        let dev = unsafe { &*self.device };
        let Some(metal) = dev.mtl.as_ref() else {
            return fallback;
        };
        let compiled = recipe.icb_pso.get_or_init(|| {
            let vs_obj = recipe.vs_func.resolve(metal)?;
            let ps_obj = match recipe.ps_func.as_ref() {
                Some(pf) => Some(pf.resolve(metal)?),
                None => None,
            };
            let mut info = recipe.info;
            info.vertex_function = vs_obj.handle();
            info.fragment_function = ps_obj.as_ref().map_or(0, Obj::handle);
            info.support_indirect_command_buffers = 1;
            let mut err_handle = 0u64;
            let pso_handle =
                dev.create_render_pso(metal.handle(), &info, recipe.shard_seed, &mut err_handle);
            drop(ps_obj);
            drop(vs_obj);
            // SAFETY: `err_handle` is 0 or a newly retained `NSError` handle.
            let err_obj = unsafe { Obj::adopt(err_handle) };
            // SAFETY: `pso_handle` is 0 or a newly retained `MTLRenderPipelineState` handle.
            let pso = unsafe { Obj::adopt(pso_handle) };
            if let Some(ref p) = pso {
                if !recipe.capture_line.is_empty() {
                    name_pipeline(p.handle(), format!("{} icb", recipe.capture_line));
                }
            } else {
                let msg = err_obj
                    .as_ref()
                    .map_or_else(String::new, library::description);
                crate::err!("Failed to create ICB graphics PSO: {msg}");
            }
            pso
        });
        compiled.as_ref().map_or(fallback, Obj::handle)
    }

    #[cfg(test)]
    #[must_use]
    pub fn dummy_for_test(
        vtbl: &'static ID3D12PipelineStateVtbl,
        (depth_reads, depth_writes): (bool, bool),
        (stencil_reads, stencil_writes): (bool, bool),
    ) -> Self {
        Self {
            vtbl,
            com: ComObject::with_initial_ref(),
            private_data: PrivateData::default(),
            device: ptr::null_mut(),
            is_compute: false,
            desc_hash: 0,
            cached_metal_hash: None,
            pso: None,
            slot_mask: 0,
            fill_mode: 0,
            cull_mode: 0,
            depth_clip_mode: 0,
            winding: 0,
            depth_bias: 0.0,
            slope_scale: 0.0,
            depth_bias_clamp: 0.0,
            forced_sample_count: 1,
            geometry: false,
            tessellation: false,
            has_ps: false,
            color_writes_mask: 0,
            writes_uav: false,
            pre_raster_reads_uav: false,
            ps_reads_uav: false,
            vs_reads_texture: false,
            depth_reads,
            depth_writes,
            stencil_reads,
            stencil_writes,
            threads_per_patch: 0,
            patch_per_group: 0,
            depth_stencil_states: [const { None }; 6],
            geometry_variants: Mutex::new([const { None }; 6]),
            geometry_state: None,
            tessellation_variants: Mutex::new([const { None }; 3]),
            tessellation_state: None,
            icb_recipe: None,
        }
    }
}

impl HasPrivateData for Graphics {
    unsafe fn private_data<'a>(this: *mut c_void) -> &'a PrivateData {
        // SAFETY: `this` is a live `Graphics`.
        &unsafe { &*this.cast::<Self>() }.private_data
    }
}

pub(super) static VTBL: ID3D12PipelineStateVtbl = ID3D12PipelineStateVtbl {
    query_interface: crate::slot!(
        "gfxpso.QueryInterface",
        (this: *mut c_void, riid: *const c_void, object: *mut *mut c_void) -> Hresult => {
            let qi = crate::com::Qi {
                null_riid: E_INVALIDARG,
                silent: &[],
                log: &crate::LOG,
                miss: crate::com::QiMiss::Every("D3D12GraphicsPipelineState"),
            };
            let add_ref = || {
                // SAFETY: `this` is a live `Graphics`.
                unsafe { add_ref_com(this.cast::<Graphics>()) };
            };
            // SAFETY: the application's `riid` and `object`, null or valid; `this` is a live `Graphics`.
            unsafe {
                crate::com::qi_table(
                    riid,
                    object,
                    &[(
                        &[
                            IID_IUNKNOWN,
                            IID_ID3D12_OBJECT,
                            IID_ID3D12_DEVICE_CHILD,
                            IID_ID3D12_PAGEABLE,
                            IID_ID3D12_PIPELINE_STATE,
                        ],
                        this,
                    )],
                    add_ref,
                    &qi,
                )
            }
        }
    ),
    add_ref: crate::slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `Graphics`.
        unsafe { add_ref_com(this.cast::<Graphics>()) }
    }),
    release: crate::slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `Graphics`.
        unsafe { release_com(this.cast::<Graphics>()) }
    }),
    get_private_data: private_data::get_private_data::<Graphics>,
    set_private_data: private_data::set_private_data::<Graphics>,
    set_private_data_interface: private_data::set_private_data_interface::<Graphics>,
    set_name: private_data::set_name::<Graphics>,
    get_device: crate::slot!(
        (this: *mut c_void, riid: *const c_void, pp_device: *mut *mut c_void) -> Hresult => {
            // SAFETY: `this` is a live `Graphics`.
            let pso = unsafe { &*this.cast::<Graphics>() };
            if pso.device.is_null() {
                // SAFETY: `pp_device` is a caller out-pointer.
                unsafe { init_out_ptr(pp_device) };
                return E_NOINTERFACE;
            }
            let dev_ptr = pso.device.cast::<c_void>();
            // SAFETY: `dev_ptr` is a live `Device` COM object.
            let unk = unsafe { vtbl::<IUnknownVtbl>(dev_ptr) };
            // SAFETY: Forwarded to `Device::QueryInterface`.
            unsafe { (unk.query_interface)(dev_ptr, riid, pp_device) }
        }
    ),
    get_cached_blob: crate::slot!(
        "gfxpso.GetCachedBlob",
        (_this: *mut c_void, pp_blob: *mut *mut c_void) -> Hresult => {
            if pp_blob.is_null() {
                return E_POINTER;
            }
            // SAFETY: `pp_blob` is non-null.
            unsafe { create_blob(Vec::new(), pp_blob) }
        }
    ),
};

/// One past `D3D12_BLEND`'s last value, `INV_ALPHA_FACTOR` (21).
const D3D12_BLEND_END: u32 = 22;

const IMMUTABLE_ROOT_BUFFERS: u32 =
    (1 << SM50_BINDING_INDEX_ROOT_ARGUMENTS) | (1 << SM50_BINDING_INDEX_STATIC_SAMPLERS);
const IMMUTABLE_VERTEX_BUFFERS: u32 =
    IMMUTABLE_ROOT_BUFFERS | (1 << SM50_BINDING_INDEX_VERTEX_BUFFER);
const IMMUTABLE_GS_OBJECT_BUFFERS: u32 =
    IMMUTABLE_VERTEX_BUFFERS | (1 << SM50_BINDING_INDEX_DRAW_ARGUMENTS);

const fn mesh_render_pipeline_info() -> WMTMeshRenderPipelineInfo {
    let color = WMTColorAttachmentBlendInfo {
        pixel_format: WMT_PIXEL_FORMAT_INVALID,
        rgb_blend_operation: WMT_BLEND_OPERATION_ADD,
        alpha_blend_operation: WMT_BLEND_OPERATION_ADD,
        src_rgb_blend_factor: WMT_BLEND_FACTOR_ONE,
        dst_rgb_blend_factor: WMT_BLEND_FACTOR_ZERO,
        src_alpha_blend_factor: WMT_BLEND_FACTOR_ONE,
        dst_alpha_blend_factor: WMT_BLEND_FACTOR_ZERO,
        write_mask: WMT_COLOR_WRITE_MASK_ALL,
        blending_enabled: 0,
    };
    WMTMeshRenderPipelineInfo {
        colors: [color; 8],
        alpha_to_coverage_enabled: 0,
        logic_operation_enabled: 0,
        logic_operation: WMT_LOGIC_OPERATION_CLEAR,
        rasterization_enabled: 1,
        raster_sample_count: 1,
        depth_pixel_format: WMT_PIXEL_FORMAT_INVALID,
        stencil_pixel_format: WMT_PIXEL_FORMAT_INVALID,
        object_function: 0,
        mesh_function: 0,
        fragment_function: 0,
        immutable_object_buffers: IMMUTABLE_GS_OBJECT_BUFFERS,
        immutable_mesh_buffers: IMMUTABLE_ROOT_BUFFERS,
        immutable_fragment_buffers: IMMUTABLE_ROOT_BUFFERS,
        payload_memory_length: 0,
        mesh_tgsize_is_multiple_of_sgwidth: 0,
        object_tgsize_is_multiple_of_sgwidth: 0,
        binary_archive_for_serialization: 0,
        binary_archives_for_lookup: MemPtr::NULL,
        num_binary_archives_for_lookup: 0,
        fail_on_binary_archive_miss: 0,
        support_indirect_command_buffers: 0,
        padding: [0; 5],
    }
}

const fn ir_err_to_hr(err: &IrError) -> Hresult {
    match err.code {
        Code::Fail => E_FAIL,
        Code::InvalidArg => E_INVALIDARG,
        Code::OutOfMemory => E_OUTOFMEMORY,
    }
}

const unsafe fn read_cstr_bytes<'a>(ptr: *const u8) -> &'a [u8] {
    if ptr.is_null() {
        return &[];
    }
    let mut len = 0usize;
    loop {
        // SAFETY: `ptr` is non-null and NUL-terminated.
        let byte_ptr = unsafe { ptr.add(len) };
        // SAFETY: `byte_ptr` points within the caller's NUL-terminated string.
        if unsafe { *byte_ptr } == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: `ptr` is valid for `len` bytes.
    unsafe { core::slice::from_raw_parts(ptr, len) }
}

/// Parses the DXBC input signature (`ISG1`/`ISGN`) from `vs_bytes` using `airconv_ir`.
pub(super) fn parse_input_signature(vs_bytes: &[u8]) -> Result<Signature, Hresult> {
    let container = Container::parse(vs_bytes).map_err(|e| ir_err_to_hr(&e))?;
    signature::input(&container).map_err(|e| ir_err_to_hr(&e))
}

/// Extracts `SM50_IA_INPUT_ELEMENT` records and `slot_mask` (`ExtractMTLInputLayoutElements`,
///
/// `d3d12_pipeline_graphics.cpp:160-236`).
pub(super) unsafe fn extract_input_layout(
    vs_bytes: &[u8],
    elements: &[InputElementDesc],
) -> Result<(Vec<Sm50IaInputElement>, u32), Hresult> {
    let sig = parse_input_signature(vs_bytes)?;
    let mut append_offset = [0u16; 32];
    let mut register_mask = 0u32;
    let mut out = Vec::with_capacity(elements.len());

    for desc in elements {
        let (hr, metal_format) = dxmt_core::format::query_dxgi(desc.format);
        if hr < 0 {
            crate::err!(
                "CreateInputLayout: Unsupported vertex format: {}",
                desc.format
            );
            return Err(E_FAIL);
        }
        if metal_format.attribute_format == 0 {
            crate::err!(
                "CreateInputLayout: Unsupported vertex format: {}",
                desc.format
            );
            return Err(E_INVALIDARG);
        }
        if metal_format.bytes_per_texel == 0 {
            crate::err!(
                "CreateInputLayout: not an ordinary or packed format: {}",
                desc.format
            );
            return Err(E_INVALIDARG);
        }
        let slot_idx = desc.input_slot as usize;
        if slot_idx >= 32 {
            return Err(E_INVALIDARG);
        }
        let align_to = metal_format.bytes_per_texel.min(4);
        let aligned_byte_offset = if desc.aligned_byte_offset == 0xffff_ffff {
            (u32::from(append_offset[slot_idx]) + (align_to - 1)) & !(align_to - 1)
        } else {
            desc.aligned_byte_offset
        };
        append_offset[slot_idx] =
            u16::try_from(aligned_byte_offset.wrapping_add(metal_format.bytes_per_texel) & 0xffff)
                .unwrap_or(0);

        // SAFETY: `desc.semantic_name` is null or a NUL-terminated C string.
        let sem_bytes = unsafe { read_cstr_bytes(desc.semantic_name) };
        let Some(input_sig) = sig.parameters.iter().find(|p| {
            desc.semantic_index == p.semantic_index
                && sem_bytes.eq_ignore_ascii_case(&p.semantic_name)
        }) else {
            continue;
        };
        let step_rate = if desc.input_slot_class == 1 {
            desc.instance_data_step_rate
        } else {
            1
        };
        out.push(Sm50IaInputElement::new(
            input_sig.register,
            desc.input_slot,
            aligned_byte_offset,
            metal_format.attribute_format,
            desc.input_slot_class,
            step_rate,
        ));
        register_mask |= 1u32.wrapping_shl(input_sig.register);
    }

    for input_sig in &sig.parameters {
        if input_sig.system_value != 0 {
            continue;
        }
        if (register_mask & 1u32.wrapping_shl(input_sig.register)) == 0 {
            crate::warn!(
                "CreateInputLayout: Vertex shader expects {}_{} but it's not in input layout element descriptors",
                String::from_utf8_lossy(&input_sig.semantic_name),
                input_sig.semantic_index
            );
            return Err(E_INVALIDARG);
        }
    }

    let mut slot_mask = 0u32;
    for el in &out {
        slot_mask |= 1u32.wrapping_shl(el.slot);
    }
    Ok((out, slot_mask))
}

unsafe fn hash_stream_output(so: &StreamOutputDesc, hasher: &mut FxHasher) {
    so.num_entries.hash(hasher);
    so.num_strides.hash(hasher);
    so.rasterized_stream.hash(hasher);
    if !so.so_declaration.is_null() && so.num_entries > 0 {
        // SAFETY: `so_declaration` is non-null for `num_entries` elements.
        let entries =
            unsafe { core::slice::from_raw_parts(so.so_declaration, so.num_entries as usize) };
        for e in entries {
            // SAFETY: `e.semantic_name` is null or NUL-terminated.
            let name = unsafe { read_cstr_bytes(e.semantic_name) };
            name.hash(hasher);
            e.stream.hash(hasher);
            e.semantic_index.hash(hasher);
            e.start_component.hash(hasher);
            e.component_count.hash(hasher);
            e.output_slot.hash(hasher);
        }
    }
    if !so.buffer_strides.is_null() && so.num_strides > 0 {
        // SAFETY: `buffer_strides` is non-null for `num_strides` elements.
        let strides =
            unsafe { core::slice::from_raw_parts(so.buffer_strides, so.num_strides as usize) };
        strides.hash(hasher);
    }
}

unsafe fn hash_input_layout(il: &InputLayoutDesc, hasher: &mut FxHasher) {
    il.num_elements.hash(hasher);
    if !il.input_element_descs.is_null() && il.num_elements > 0 {
        // SAFETY: `input_element_descs` is non-null for `num_elements` elements.
        let elems = unsafe {
            core::slice::from_raw_parts(il.input_element_descs, il.num_elements as usize)
        };
        for e in elems {
            // SAFETY: `e.semantic_name` is null or NUL-terminated.
            let name = unsafe { read_cstr_bytes(e.semantic_name) };
            name.hash(hasher);
            e.semantic_index.hash(hasher);
            e.format.hash(hasher);
            e.input_slot.hash(hasher);
            e.aligned_byte_offset.hash(hasher);
            e.input_slot_class.hash(hasher);
            e.instance_data_step_rate.hash(hasher);
        }
    }
}

/// The blend description, field by field: each target's write mask is followed by 3 padding bytes.
fn hash_blend(b: &BlendDesc, hasher: &mut FxHasher) {
    b.alpha_to_coverage_enable.hash(hasher);
    b.independent_blend_enable.hash(hasher);
    for rt in &b.render_target {
        rt.blend_enable.hash(hasher);
        rt.logic_op_enable.hash(hasher);
        rt.src_blend.hash(hasher);
        rt.dest_blend.hash(hasher);
        rt.blend_op.hash(hasher);
        rt.src_blend_alpha.hash(hasher);
        rt.dest_blend_alpha.hash(hasher);
        rt.blend_op_alpha.hash(hasher);
        rt.logic_op.hash(hasher);
        rt.render_target_write_mask.hash(hasher);
    }
}

/// The rasterizer description, field by field, its floats by their bits.
fn hash_rasterizer(r: &RasterizerDesc, hasher: &mut FxHasher) {
    r.fill_mode.hash(hasher);
    r.cull_mode.hash(hasher);
    r.front_counter_clockwise.hash(hasher);
    r.depth_bias.hash(hasher);
    r.depth_bias_clamp.to_bits().hash(hasher);
    r.slope_scaled_depth_bias.to_bits().hash(hasher);
    r.depth_clip_enable.hash(hasher);
    r.multisample_enable.hash(hasher);
    r.antialiased_line_enable.hash(hasher);
    r.forced_sample_count.hash(hasher);
    r.conservative_raster.hash(hasher);
}

/// The depth-stencil description, field by field: 2 padding bytes follow the stencil masks.
fn hash_depth_stencil(ds: &DepthStencilDesc, hasher: &mut FxHasher) {
    ds.depth_enable.hash(hasher);
    ds.depth_write_mask.hash(hasher);
    ds.depth_func.hash(hasher);
    ds.stencil_enable.hash(hasher);
    ds.stencil_read_mask.hash(hasher);
    ds.stencil_write_mask.hash(hasher);
    for face in [&ds.front_face, &ds.back_face] {
        face.stencil_fail_op.hash(hasher);
        face.stencil_depth_fail_op.hash(hasher);
        face.stencil_pass_op.hash(hasher);
        face.stencil_func.hash(hasher);
    }
}

unsafe fn hash_graphics_desc_with(desc: *const c_void, include_dynamic_state: bool) -> u64 {
    // SAFETY: Caller guarantees `desc` points to a valid `GraphicsPipelineStateDesc`.
    let d = unsafe { &*desc.cast::<GraphicsPipelineStateDesc>() };
    let mut hasher = FxHasher::default();
    if !d.root_signature.is_null() {
        // SAFETY: `d.root_signature` is non-null.
        if let Some(rs) = unsafe { cast_root_signature(d.root_signature) } {
            (rs.blob.len() as u64).hash(&mut hasher);
            rs.blob.hash(&mut hasher);
        }
    }
    for bc in [&d.vs, &d.ps, &d.ds, &d.hs, &d.gs] {
        (bc.bytecode_length as u64).hash(&mut hasher);
        if !bc.shader_bytecode.is_null() && bc.bytecode_length > 0 {
            // SAFETY: `bc.shader_bytecode` is non-null and valid for `bc.bytecode_length` bytes.
            let bytes = unsafe {
                core::slice::from_raw_parts(bc.shader_bytecode.cast::<u8>(), bc.bytecode_length)
            };
            bytes.hash(&mut hasher);
        }
    }
    // SAFETY: `d.stream_output` pointers are valid per caller contract.
    unsafe { hash_stream_output(&d.stream_output, &mut hasher) };
    hash_blend(&d.blend_state, &mut hasher);
    d.sample_mask.hash(&mut hasher);
    if include_dynamic_state {
        hash_rasterizer(&d.rasterizer_state, &mut hasher);
        hash_depth_stencil(&d.depth_stencil_state, &mut hasher);
    }
    // SAFETY: `d.input_layout` pointers are valid per caller contract.
    unsafe { hash_input_layout(&d.input_layout, &mut hasher) };
    d.ib_strip_cut_value.hash(&mut hasher);
    d.primitive_topology_type.hash(&mut hasher);
    d.num_render_targets.hash(&mut hasher);
    d.rtv_formats.hash(&mut hasher);
    d.dsv_format.hash(&mut hasher);
    d.sample_desc.count.hash(&mut hasher);
    d.sample_desc.quality.hash(&mut hasher);
    if include_dynamic_state {
        d.node_mask.hash(&mut hasher);
    }
    d.flags.hash(&mut hasher);
    hasher.finish() & !1
}

/// Computes the build-local description hash for a `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
///
/// (`HashGraphicsDesc`, `d3d12_pipeline_library.cpp:36`).
///
/// The fixed-function descriptions are hashed field by field, never their padding, which an
/// application leaves uninitialised. Pipeline libraries store this hash, so a change here bumps
/// `library::VERSION`.
///
/// # Safety
///
/// `desc` must point to a valid `D3D12_GRAPHICS_PIPELINE_STATE_DESC`.
#[must_use]
pub unsafe fn hash_graphics_desc(desc: *const c_void) -> u64 {
    // SAFETY: Caller guarantees `desc` points to a valid `GraphicsPipelineStateDesc`.
    unsafe { hash_graphics_desc_with(desc, true) }
}

/// Computes the Metal PSO cache key for a `D3D12_GRAPHICS_PIPELINE_STATE_DESC`.
///
/// Omits `rasterizer_state`, `depth_stencil_state`, and `node_mask`, which do not affect the
/// compiled `MTLRenderPipelineState`.
///
/// # Safety
///
/// `desc` must point to a valid `D3D12_GRAPHICS_PIPELINE_STATE_DESC`.
#[must_use]
pub unsafe fn hash_graphics_metal_pso_desc(desc: *const c_void) -> u64 {
    // SAFETY: Caller guarantees `desc` points to a valid `GraphicsPipelineStateDesc`.
    unsafe { hash_graphics_desc_with(desc, false) }
}

struct PsoCommonTarget<'a> {
    colors: &'a mut [WMTColorAttachmentBlendInfo; 8],
    depth_pixel_format: &'a mut u32,
    stencil_pixel_format: &'a mut u32,
    input_primitive_topology: Option<&'a mut u32>,
    raster_sample_count: &'a mut u8,
    support_icb: &'a mut u8,
    alpha_to_coverage_enabled: &'a mut u8,
    dual_source_blending: &'a mut bool,
}

fn initialize_color_targets(
    dev: &Device,
    desc: &GraphicsPipelineStateDesc,
    valid_render_targets: u32,
    colors: &mut [WMTColorAttachmentBlendInfo; 8],
    dual_source_blending: &mut bool,
) -> Hresult {
    let mut effective_dual_source_rtvs = 0u32;
    let num_rt = (desc.num_render_targets as usize).min(8);
    for (i, rt) in colors.iter_mut().enumerate().take(num_rt) {
        if desc.rtv_formats[i] == 0 {
            continue;
        }
        if (valid_render_targets & (1 << i)) == 0 {
            continue;
        }
        if i >= 2 && *dual_source_blending {
            break;
        }
        let (hr, format_desc) = dxmt_core::format::query_dxgi(desc.rtv_formats[i]);
        if hr < 0 {
            return hr;
        }
        rt.pixel_format = format_desc.pixel_format;

        let rt_idx = if desc.blend_state.independent_blend_enable != 0 {
            i
        } else {
            0
        };
        let render_target = &desc.blend_state.render_target[rt_idx];
        if render_target.blend_enable != 0 && render_target.logic_op_enable != 0 {
            return E_INVALIDARG;
        }
        if desc.blend_state.independent_blend_enable != 0 && render_target.logic_op_enable != 0 {
            return E_INVALIDARG;
        }
        rt.write_mask =
            state_map::color_write_mask(u32::from(render_target.render_target_write_mask & 0xf))
                .unwrap_or(WMT_COLOR_WRITE_MASK_NONE);
        if rt.pixel_format == WMT_PIXEL_FORMAT_RGB9E5_FLOAT {
            rt.write_mask = if (rt.write_mask & !WMT_COLOR_WRITE_MASK_ALPHA) != 0 {
                WMT_COLOR_WRITE_MASK_ALL
            } else {
                0
            };
        }
        if render_target.blend_enable != 0 {
            let cap = dev.format_capability(original_format(rt.pixel_format));
            if (cap & dxmt_core::format::CAP_BLEND) == 0 {
                crate::warn!(
                    "CreateGraphicsPipelineState: pixel format {} is not blendable",
                    rt.pixel_format
                );
                return E_INVALIDARG;
            }
            if state_map::blend_factor_is_dual_source(render_target.src_blend_alpha)
                || state_map::blend_factor_is_dual_source(render_target.src_blend)
                || state_map::blend_factor_is_dual_source(render_target.dest_blend_alpha)
                || state_map::blend_factor_is_dual_source(render_target.dest_blend)
            {
                *dual_source_blending = true;
            }
            rt.blending_enabled = u8::try_from(render_target.blend_enable).unwrap_or(1);
            let blend = state_map::RtBlend {
                src: render_target.src_blend,
                dest: render_target.dest_blend,
                op: render_target.blend_op,
                src_alpha: render_target.src_blend_alpha,
                dest_alpha: render_target.dest_blend_alpha,
                op_alpha: render_target.blend_op_alpha,
            };
            state_map::fill_blend(rt, &blend, D3D12_BLEND_END);
        }
        if i < 2 {
            effective_dual_source_rtvs += 1;
        }
    }
    if *dual_source_blending && effective_dual_source_rtvs > 1 {
        return E_INVALIDARG;
    }
    S_OK
}

fn initialize_pso_fields(
    dev: &Device,
    desc: &GraphicsPipelineStateDesc,
    has_coverage_output: bool,
    valid_render_targets: u32,
    target: &mut PsoCommonTarget<'_>,
) -> Hresult {
    let hr = initialize_color_targets(
        dev,
        desc,
        valid_render_targets,
        target.colors,
        target.dual_source_blending,
    );
    if hr < 0 {
        return hr;
    }
    if desc.dsv_format != 0 {
        let (hr, format_desc) = dxmt_core::format::query_dxgi(desc.dsv_format);
        if hr < 0 {
            return hr;
        }
        let dsv_flags = dxmt_core::format::depth_stencil_planar_flags(format_desc.pixel_format);
        if (dsv_flags & 1) != 0 {
            *target.depth_pixel_format = format_desc.pixel_format;
        }
        if (dsv_flags & 2) != 0 {
            *target.stencil_pixel_format = format_desc.pixel_format;
        }
    }
    if let Some(topo) = target.input_primitive_topology.as_deref_mut() {
        match desc.primitive_topology_type {
            1 => *topo = WMT_PRIMITIVE_TOPOLOGY_CLASS_POINT,
            2 => *topo = WMT_PRIMITIVE_TOPOLOGY_CLASS_LINE,
            3 | 4 => *topo = WMT_PRIMITIVE_TOPOLOGY_CLASS_TRIANGLE,
            _ => {}
        }
    }
    *target.raster_sample_count = u8::try_from(desc.sample_desc.count.max(1)).unwrap_or(1);
    *target.support_icb = 0;
    *target.alpha_to_coverage_enabled =
        u8::from(desc.blend_state.alpha_to_coverage_enable != 0 && !has_coverage_output);
    S_OK
}

fn initialize_dsso(
    dev: &Device,
    metal: &Obj,
    desc: &GraphicsPipelineStateDesc,
) -> [Option<Obj>; 6] {
    let ds = &desc.depth_stencil_state;
    let face = |f: &crate::abi::pipeline::DepthStencilOpDesc| state_map::StencilFace {
        fail_op: f.stencil_fail_op,
        depth_fail_op: f.stencil_depth_fail_op,
        pass_op: f.stencil_pass_op,
        func: f.stencil_func,
    };
    let info = state_map::depth_stencil_info(
        &state_map::DepthStencilDesc {
            depth_enable: ds.depth_enable != 0,
            depth_write: ds.depth_write_mask == DEPTH_WRITE_MASK_ALL,
            depth_func: ds.depth_func,
            stencil_enable: ds.stencil_enable != 0,
            read_mask: ds.stencil_read_mask,
            write_mask: ds.stencil_write_mask,
            front: face(&ds.front_face),
            back: face(&ds.back_face),
        },
        WMT_STENCIL_OPERATION_ZERO,
    );
    let make = |d: &WMTDepthStencilInfo| dev.depth_stencil_states.get(metal, d);

    let dsso = make(&info);

    let mut info_depth_readonly = info;
    info_depth_readonly.depth_write_enabled = 0;
    let dsso_depth_readonly = make(&info_depth_readonly);

    let mut info_stencil_readonly = info;
    info_stencil_readonly.back_stencil.stencil_fail_op = WMT_STENCIL_OPERATION_KEEP;
    info_stencil_readonly.back_stencil.depth_stencil_pass_op = WMT_STENCIL_OPERATION_KEEP;
    info_stencil_readonly.back_stencil.depth_fail_op = WMT_STENCIL_OPERATION_KEEP;
    info_stencil_readonly.front_stencil.stencil_fail_op = WMT_STENCIL_OPERATION_KEEP;
    info_stencil_readonly.front_stencil.depth_stencil_pass_op = WMT_STENCIL_OPERATION_KEEP;
    info_stencil_readonly.front_stencil.depth_fail_op = WMT_STENCIL_OPERATION_KEEP;
    let dsso_stencil_readonly = make(&info_stencil_readonly);

    let mut info_readonly = info_stencil_readonly;
    info_readonly.depth_write_enabled = 0;
    let dsso_readonly = make(&info_readonly);

    let mut info_nostencil = info;
    info_nostencil.back_stencil.enabled = 0;
    info_nostencil.front_stencil.enabled = 0;
    let dsso_no_stencil = make(&info_nostencil);

    let mut info_readonly_nostencil = info_nostencil;
    info_readonly_nostencil.depth_write_enabled = 0;
    let dsso_readonly_no_stencil = make(&info_readonly_nostencil);

    [
        dsso,
        dsso_depth_readonly,
        dsso_stencil_readonly,
        dsso_readonly,
        dsso_no_stencil,
        dsso_readonly_no_stencil,
    ]
}

unsafe fn compile_pixel_shader_with<R>(
    dev: &Device,
    desc: &GraphicsPipelineStateDesc,
    shader_ps: &mut CachedShader,
    colors: &[WMTColorAttachmentBlendInfo; 8],
    dual_source_blending: bool,
    compile: impl FnOnce(
        &mut CachedShader,
        *mut Sm50ShaderCompilationArgumentData,
        &CompileTarget<'_>,
    ) -> Result<R, Hresult>,
) -> Result<R, Hresult> {
    let mut common = Sm50ShaderCommonData {
        next: ptr::null_mut(),
        r#type: SM50_SHADER_COMMON,
        metal_version: dev.metal_version,
        flags: 0,
    };
    let mut pixel_formats = if dual_source_blending {
        [0u32; 8]
    } else {
        [u32::MAX; 8]
    };
    let num_rt = (desc.num_render_targets as usize).min(8);
    for (dst, color) in pixel_formats.iter_mut().zip(colors).take(num_rt) {
        if dual_source_blending
            || (color.pixel_format != WMT_PIXEL_FORMAT_INVALID
                && color.write_mask != WMT_COLOR_WRITE_MASK_NONE)
        {
            *dst = original_format(color.pixel_format);
        }
    }
    let samples = desc.sample_desc.count.max(1);
    let full_mask = if samples >= 32 {
        u32::MAX
    } else {
        (1_u32 << samples) - 1
    };
    let pso_sample_mask = if (desc.sample_mask & full_mask) == full_mask {
        u32::MAX
    } else {
        desc.sample_mask
    };
    let mut data_ps = Sm50ShaderPsoPixelShaderData {
        next: (&raw mut common).cast(),
        r#type: SM50_SHADER_PSO_PIXEL_SHADER,
        sample_mask: pso_sample_mask,
        dual_source_blending: u8::from(dual_source_blending),
        disable_depth_output: u8::from(desc.dsv_format == 0),
        unorm_output_reg_mask: 0,
        pixel_formats,
    };
    let (rs_ptr, rs_len) = if desc.root_signature.is_null() {
        (desc.ps.shader_bytecode, desc.ps.bytecode_length)
    } else {
        // SAFETY: `desc.root_signature` is non-null.
        unsafe { cast_root_signature(desc.root_signature) }.map_or((ptr::null(), 0), |rs| {
            (rs.blob.as_ptr().cast::<c_void>(), rs.blob.len())
        })
    };
    let mut rootsig = Sm50ShaderRootSignatureData {
        next: (&raw mut data_ps).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: rs_ptr,
        bytecode_length: rs_len,
    };
    let d = shader_ps.digest();
    let ps_name = format!("ps_main{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3]);
    let target = CompileTarget {
        name: &ps_name,
        stage: "ps",
        metal_version: dev.metal_version,
    };
    compile(shader_ps, (&raw mut rootsig).cast(), &target)
}

unsafe fn compile_pixel_shader(
    dev: &Device,
    metal: &Obj,
    desc: &GraphicsPipelineStateDesc,
    shader_ps: &mut CachedShader,
    colors: &[WMTColorAttachmentBlendInfo; 8],
    dual_source_blending: bool,
) -> Result<Obj, Hresult> {
    let compile = |ps: &mut CachedShader, args, target: &CompileTarget<'_>| {
        // SAFETY: `args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain
        // built by `compile_pixel_shader_with`.
        unsafe {
            compile_function(
                metal,
                &dev.shader_functions,
                FunctionKind::Shader,
                ps,
                None,
                args,
                target,
            )
        }
    };
    // SAFETY: `desc`, `shader_ps`, and `colors` are valid per caller contract; `compile_pixel_shader_with`
    // builds a valid `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    unsafe {
        compile_pixel_shader_with(dev, desc, shader_ps, colors, dual_source_blending, compile)
    }
}

unsafe fn compile_pixel_shader_recipe(
    dev: &Device,
    metal: &Obj,
    desc: &GraphicsPipelineStateDesc,
    shader_ps: &mut CachedShader,
    colors: &[WMTColorAttachmentBlendInfo; 8],
    dual_source_blending: bool,
) -> Result<(Obj, RecipeFunction), Hresult> {
    let compile = |ps: &mut CachedShader, args, target: &CompileTarget<'_>| {
        // SAFETY: `args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain
        // built by `compile_pixel_shader_with`.
        unsafe {
            compile_recipe_function(
                metal,
                &dev.shader_functions,
                FunctionKind::Shader,
                ps,
                None,
                args,
                target,
            )
        }
    };
    // SAFETY: `desc`, `shader_ps`, and `colors` are valid per caller contract; `compile_pixel_shader_with`
    // builds a valid `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    unsafe {
        compile_pixel_shader_with(dev, desc, shader_ps, colors, dual_source_blending, compile)
    }
}

unsafe fn compile_geometry_variant(
    dev: &Device,
    metal: &Obj,
    slot_mask: u32,
    state: &mut GeometryState,
    strip: bool,
    index_format: u32,
) -> Result<Obj, Hresult> {
    let mut common = Sm50ShaderCommonData {
        next: ptr::null_mut(),
        r#type: SM50_SHADER_COMMON,
        metal_version: dev.metal_version,
        flags: 0,
    };
    let mut gs_data = Sm50ShaderPsoGeometryShaderData {
        next: (&raw mut common).cast(),
        r#type: SM50_SHADER_PSO_GEOMETRY_SHADER,
        strip_topology: u8::from(strip),
    };
    let mut ia = Sm50ShaderIaInputLayoutData {
        next: (&raw mut gs_data).cast(),
        r#type: SM50_SHADER_IA_INPUT_LAYOUT,
        index_buffer_format: index_format,
        slot_mask,
        num_elements: u32::try_from(state.elements.len()).unwrap_or(0),
        elements: state.elements.as_mut_ptr(),
    };
    let mut object_args = Sm50ShaderRootSignatureData {
        next: (&raw mut ia).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: state.rootsig_blob.as_ptr().cast::<c_void>(),
        bytecode_length: state.rootsig_blob.len(),
    };
    let mut mesh_args = Sm50ShaderRootSignatureData {
        next: (&raw mut gs_data).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: state.rootsig_blob.as_ptr().cast::<c_void>(),
        bytecode_length: state.rootsig_blob.len(),
    };

    let Some(vs_mut) = Arc::get_mut(&mut state.vertex_shader) else {
        return Err(E_FAIL);
    };
    let Some(gs_mut) = Arc::get_mut(&mut state.geometry_shader) else {
        return Err(E_FAIL);
    };
    // SAFETY: `object_args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    let object_function = unsafe {
        compile_function(
            metal,
            &dev.shader_functions,
            FunctionKind::GeometryVertex,
            vs_mut,
            Some(gs_mut),
            (&raw mut object_args).cast(),
            &CompileTarget {
                name: "vsgs_main",
                stage: "vs (geometry pipeline)",
                metal_version: dev.metal_version,
            },
        )
    }?;
    // SAFETY: `mesh_args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    let mesh_function = unsafe {
        compile_function(
            metal,
            &dev.shader_functions,
            FunctionKind::GeometryMesh,
            vs_mut,
            Some(gs_mut),
            (&raw mut mesh_args).cast(),
            &CompileTarget {
                name: "gs_main",
                stage: "gs",
                metal_version: dev.metal_version,
            },
        )
    }?;

    let mut info = state.geometry_info;
    info.object_function = object_function.handle();
    info.mesh_function = mesh_function.handle();
    info.object_tgsize_is_multiple_of_sgwidth =
        u8::from(geometry_object_tgsize_is_multiple_of_sgwidth(
            state.primitive_topology_type,
            state.gs_input_primitive,
            strip,
        ));
    let mut err_handle = 0u64;
    let pso_handle = dev.create_mesh_pso(
        metal.handle(),
        &info,
        digest_seed(state.vertex_shader.digest()),
        &mut err_handle,
    );
    // SAFETY: `err_handle` is 0 or a newly retained `NSError` handle.
    let err_obj = unsafe { Obj::adopt(err_handle) };
    // SAFETY: `pso_handle` is 0 or a newly retained `MTLRenderPipelineState` handle.
    let Some(pso) = (unsafe { Obj::adopt(pso_handle) }) else {
        let msg = err_obj
            .as_ref()
            .map_or_else(String::new, library::description);
        crate::err!("Failed to create geometry PSO: {msg}");
        return Err(E_FAIL);
    };
    name_pipeline(
        pso.handle(),
        format!(
            "{} geometry={},{}",
            state.capture_line,
            u8::from(strip),
            index_format
        ),
    );
    Ok(pso)
}

unsafe fn compile_tessellation_variant(
    dev: &Device,
    metal: &Obj,
    slot_mask: u32,
    state: &mut TessellationState,
    index_format: u32,
) -> Result<Obj, Hresult> {
    let mut common = Sm50ShaderCommonData {
        next: ptr::null_mut(),
        r#type: SM50_SHADER_COMMON,
        metal_version: dev.metal_version,
        flags: 0,
    };
    let mut tess_data = Sm50ShaderPsoTessellatorData {
        next: (&raw mut common).cast(),
        r#type: SM50_SHADER_PSO_TESSELLATOR,
        max_potential_tess_factor: state.max_potential_tess_factor,
    };
    let mut ia = Sm50ShaderIaInputLayoutData {
        next: (&raw mut tess_data).cast(),
        r#type: SM50_SHADER_IA_INPUT_LAYOUT,
        index_buffer_format: index_format,
        slot_mask,
        num_elements: u32::try_from(state.elements.len()).unwrap_or(0),
        elements: state.elements.as_mut_ptr(),
    };
    let mut rootsig2 = Sm50ShaderRootSignatureData {
        next: (&raw mut ia).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE2,
        bytecode: state.rootsig_blob.as_ptr().cast::<c_void>(),
        bytecode_length: state.rootsig_blob.len(),
    };
    let mut object_args = Sm50ShaderRootSignatureData {
        next: (&raw mut rootsig2).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: state.rootsig_blob.as_ptr().cast::<c_void>(),
        bytecode_length: state.rootsig_blob.len(),
    };
    let mut mesh_args = Sm50ShaderRootSignatureData {
        next: (&raw mut tess_data).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: state.rootsig_blob.as_ptr().cast::<c_void>(),
        bytecode_length: state.rootsig_blob.len(),
    };

    let Some(vs_mut) = Arc::get_mut(&mut state.vertex_shader) else {
        return Err(E_FAIL);
    };
    let Some(hs_mut) = Arc::get_mut(&mut state.hull_shader) else {
        return Err(E_FAIL);
    };
    let Some(ds_mut) = Arc::get_mut(&mut state.domain_shader) else {
        return Err(E_FAIL);
    };
    // SAFETY: `object_args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    let object_function = unsafe {
        compile_function(
            metal,
            &dev.shader_functions,
            FunctionKind::TessellationHull,
            vs_mut,
            Some(hs_mut),
            (&raw mut object_args).cast(),
            &CompileTarget {
                name: "vshs_main",
                stage: "vs/hs (tessellation pipeline)",
                metal_version: dev.metal_version,
            },
        )
    }?;
    // SAFETY: `mesh_args` is a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain.
    let mesh_function = unsafe {
        compile_function(
            metal,
            &dev.shader_functions,
            FunctionKind::TessellationDomain,
            hs_mut,
            Some(ds_mut),
            (&raw mut mesh_args).cast(),
            &CompileTarget {
                name: "ds_main",
                stage: "ds (tessellation pipeline)",
                metal_version: dev.metal_version,
            },
        )
    }?;

    let mut info = state.tess_info;
    info.object_function = object_function.handle();
    info.mesh_function = mesh_function.handle();
    let mut err_handle = 0u64;
    let pso_handle = {
        let _guard = lock(&TS_GLOBAL_MUTEX);
        dev.create_mesh_pso(
            metal.handle(),
            &info,
            digest_seed(state.vertex_shader.digest()),
            &mut err_handle,
        )
    };
    // SAFETY: `err_handle` is 0 or a newly retained `NSError` handle.
    let err_obj = unsafe { Obj::adopt(err_handle) };
    // SAFETY: `pso_handle` is 0 or a newly retained `MTLRenderPipelineState` handle.
    let Some(pso) = (unsafe { Obj::adopt(pso_handle) }) else {
        let msg = err_obj
            .as_ref()
            .map_or_else(String::new, library::description);
        crate::err!("Failed to create tessellation PSO: {msg}");
        return Err(E_FAIL);
    };
    name_pipeline(
        pso.handle(),
        format!("{} tessellation={index_format}", state.capture_line),
    );
    Ok(pso)
}

#[must_use]
pub(super) const fn has_bytecode(bc: &ShaderBytecode) -> bool {
    !bc.shader_bytecode.is_null() && bc.bytecode_length != 0
}

#[must_use]
pub(super) fn embedded_root_signature<'a>(candidates: &[&'a [u8]]) -> Option<&'a [u8]> {
    for bytes in candidates {
        if !bytes.is_empty()
            && let Ok(container) = Container::parse(bytes)
            && container.find(fourcc::RTS0).is_some()
        {
            return Some(bytes);
        }
    }
    None
}

#[must_use]
pub(super) const fn compute_max_tess_factor(domain_max: u32, supports_apple9: bool) -> u32 {
    let factor = if domain_max == 0 || domain_max > 64 {
        64
    } else {
        domain_max
    };
    if supports_apple9 || factor <= 8 {
        factor
    } else {
        8
    }
}

/// Whether emulated GS object threadgroup size (`vertex_per_warp`) is a multiple of 32.
///
/// `geometry_warp` dispatches 32 threads for point, line, line-adj, and strip triangles, vs. 30
/// for triangle lists (`!strip`). The mesh stage always runs `(1, 1, 1)`, so
/// `mesh_tgsize_is_multiple_of_sgwidth` must remain `0`.
#[must_use]
pub(super) const fn geometry_object_tgsize_is_multiple_of_sgwidth(
    primitive_topology_type: u32,
    gs_input_primitive: u32,
    strip: bool,
) -> bool {
    match primitive_topology_type {
        // D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT (1) / LINE (2): always 32 unless GS expects tri.
        1 | 2 => !matches!(gs_input_primitive, 3 | 7),
        // D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE (3): strips use 32, lists use 30.
        3 => strip,
        // UNDEFINED (0) or other: fall back to GS input primitive reflection.
        0 => {
            matches!(gs_input_primitive, 1 | 2 | 6)
                || (strip && matches!(gs_input_primitive, 3 | 7))
        }
        _ => false,
    }
}

#[must_use]
pub(super) const fn compute_patch_per_group(threads_per_patch: u32) -> u32 {
    let tpp = if threads_per_patch == 0 {
        1
    } else {
        threads_per_patch
    };
    let ppg = 32 / tpp;
    if ppg == 0 { 1 } else { ppg }
}

pub(super) fn validate_shader_stages(d: &GraphicsPipelineStateDesc) -> Result<bool, Hresult> {
    if d.stream_output.num_entries != 0 {
        crate::err!("CreatePipelineState: SO not supported");
        return Err(E_NOTIMPL);
    }
    let has_hull = has_bytecode(&d.hs);
    let has_domain = has_bytecode(&d.ds);
    let has_geom = has_bytecode(&d.gs);
    if has_hull != has_domain {
        crate::err!(
            "CreatePipelineState: partial tessellation shaders not supported (need both HS and DS)"
        );
        return Err(E_INVALIDARG);
    }
    if has_geom && has_hull {
        crate::err!("CreatePipelineState: GS + tessellation combination not supported");
        return Err(E_NOTIMPL);
    }
    if has_hull != (d.primitive_topology_type == D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH) {
        crate::err!(
            "CreatePipelineState: patch primitive topology type must match hull/domain shaders"
        );
        return Err(E_INVALIDARG);
    }
    Ok(has_hull)
}

fn build_capture_line(
    desc: &GraphicsPipelineStateDesc,
    vertex_bytes: &[u8],
    pixel_bytes: &[u8],
    geometry_bytes: &[u8],
    hull_bytes: &[u8],
    domain_bytes: &[u8],
    rs_blob: Option<&[u8]>,
) -> String {
    let mut line = format!(
        "gfx{}{}{}{}{}{}",
        captured_shader("vs", vertex_bytes),
        captured_shader("ps", pixel_bytes),
        captured_shader("gs", geometry_bytes),
        captured_shader("hs", hull_bytes),
        captured_shader("ds", domain_bytes),
        captured_root_signature(rs_blob)
    );
    line.push_str(" rtv=");
    let num_rt = (desc.num_render_targets as usize).min(8);
    for (i, fmt) in desc.rtv_formats[..num_rt].iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        let _ = write!(line, "{fmt}");
    }
    let _ = write!(
        line,
        " dsv={} topology={} samples={}",
        desc.dsv_format, desc.primitive_topology_type, desc.sample_desc.count
    );
    let rt0 = &desc.blend_state.render_target[0];
    if rt0.blend_enable != 0 {
        let _ = write!(
            line,
            " blend0={},{},{},{},{},{}",
            rt0.src_blend,
            rt0.dest_blend,
            rt0.blend_op,
            rt0.src_blend_alpha,
            rt0.dest_blend_alpha,
            rt0.blend_op_alpha
        );
    } else {
        line.push_str(" blend0=off");
    }
    let _ = write!(line, " mask0={}", rt0.render_target_write_mask);
    line
}

fn reflect_optional_ps(
    metal_version: u32,
    has_ps: bool,
    pixel_bytes: &[u8],
) -> Result<(Option<Arc<CachedShader>>, MtlShaderReflection), Hresult> {
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut pixel_refl = unsafe { zeroed::<MtlShaderReflection>() };
    if !has_ps {
        return Ok((None, pixel_refl));
    }
    let mut pixel_shader = CachedShader::new(pixel_bytes)?;
    let Some(ps_mut) = Arc::get_mut(&mut pixel_shader) else {
        return Err(E_FAIL);
    };
    let hr = ps_mut.reflection(metal_version, &mut pixel_refl);
    if hr < 0 {
        return Err(hr);
    }
    Ok((Some(pixel_shader), pixel_refl))
}

/// Bitmask of color attachments (`0..8`) enabled with a non-zero write mask during rasterization.
#[must_use]
pub const fn compute_color_writes_mask(
    colors: &[WMTColorAttachmentBlendInfo; 8],
    rasterization_enabled: u8,
) -> u8 {
    if rasterization_enabled == 0 {
        return 0;
    }
    let mut mask = 0u8;
    let mut i = 0usize;
    while i < 8 {
        if colors[i].pixel_format != WMT_PIXEL_FORMAT_INVALID
            && colors[i].write_mask != WMT_COLOR_WRITE_MASK_NONE
        {
            mask |= 1u8 << i;
        }
        i += 1;
    }
    mask
}

/// A Metal graphics pipeline shared by PSOs with the same descriptor.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent per-stage shader hazard flags are cached per Metal PSO."
)]
pub struct CachedGraphicsPso {
    pub pso: Obj,
    pub slot_mask: u32,
    pub color_writes_mask: u8,
    pub writes_uav: bool,
    pub pre_raster_reads_uav: bool,
    pub ps_reads_uav: bool,
    pub vs_reads_texture: bool,
    pub has_ps: bool,
    pub vertex_digest: Sha1Digest,
    pub pixel_digest: Sha1Digest,
    pub icb_recipe: Option<Arc<GraphicsIcbRecipe>>,
    pub live_refs: usize,
}

enum CompiledPipelineStage {
    Standard,
    Geometry,
    Tessellation,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent per-stage shader hazard flags are transferred into `Graphics`."
)]
struct CompiledPipeline {
    slot_mask: u32,
    color_writes_mask: u8,
    writes_uav: bool,
    pre_raster_reads_uav: bool,
    ps_reads_uav: bool,
    vs_reads_texture: bool,
    has_ps: bool,
    stage: CompiledPipelineStage,
    threads_per_patch: u32,
    patch_per_group: u32,
    mtl_pso: Option<Obj>,
    geometry_variants: [Option<Obj>; 6],
    geometry_state: Option<Mutex<GeometryState>>,
    tessellation_variants: [Option<Obj>; 3],
    tessellation_state: Option<Mutex<TessellationState>>,
    vertex_digest: Sha1Digest,
    pixel_digest: Sha1Digest,
    geometry_digest: Sha1Digest,
    icb_recipe: Option<Arc<GraphicsIcbRecipe>>,
}

unsafe fn build_geometry_pso(
    dev: &Device,
    metal: &Obj,
    d: &GraphicsPipelineStateDesc,
    input_elems_slice: &[InputElementDesc],
    rs_blob: Option<&[u8]>,
    capture_line: String,
) -> Result<CompiledPipeline, Hresult> {
    if !has_bytecode(&d.vs) || !has_bytecode(&d.gs) {
        return Err(E_INVALIDARG);
    }
    // SAFETY: `d.vs` and `d.gs` are non-null and valid for their lengths.
    let vertex_bytes = unsafe {
        core::slice::from_raw_parts(d.vs.shader_bytecode.cast::<u8>(), d.vs.bytecode_length)
    };
    // SAFETY: `d.gs.shader_bytecode` was checked non-null by caller.
    let geometry_bytes = unsafe {
        core::slice::from_raw_parts(d.gs.shader_bytecode.cast::<u8>(), d.gs.bytecode_length)
    };
    let pixel_bytes = if has_bytecode(&d.ps) {
        // SAFETY: `d.ps` is non-null for `bytecode_length` bytes.
        unsafe {
            core::slice::from_raw_parts(d.ps.shader_bytecode.cast::<u8>(), d.ps.bytecode_length)
        }
    } else {
        &[][..]
    };
    let mut vertex_shader = CachedShader::new(vertex_bytes)?;
    let mut geometry_shader = CachedShader::new(geometry_bytes)?;
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut vertex_refl = unsafe { zeroed::<MtlShaderReflection>() };
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut geometry_refl = unsafe { zeroed::<MtlShaderReflection>() };
    let vertex_hr = Arc::get_mut(&mut vertex_shader)
        .ok_or(E_FAIL)?
        .reflection(dev.metal_version, &mut vertex_refl);
    if vertex_hr < 0 {
        return Err(vertex_hr);
    }
    let geometry_hr = Arc::get_mut(&mut geometry_shader)
        .ok_or(E_FAIL)?
        .reflection(dev.metal_version, &mut geometry_refl);
    if geometry_hr < 0 {
        return Err(geometry_hr);
    }
    // SAFETY: `vertex_bytes` and `input_elems_slice` are valid.
    let (elements, slot_mask) = unsafe { extract_input_layout(vertex_bytes, input_elems_slice) }?;
    let rootsig_blob = rs_blob.map_or_else(|| vertex_bytes.to_vec(), <[u8]>::to_vec);
    let (mut pixel_shader_opt, pixel_refl) =
        reflect_optional_ps(dev.metal_version, has_bytecode(&d.ps), pixel_bytes)?;
    let writes_uav = ((vertex_refl.writes_uav | geometry_refl.writes_uav | pixel_refl.writes_uav)
        & REFL_WRITES_UAV)
        != 0;
    let pre_raster_reads_uav = ((vertex_refl.writes_uav | geometry_refl.writes_uav)
        & (REFL_WRITES_UAV | REFL_USES_UAV))
        != 0;
    let ps_reads_uav = (pixel_refl.writes_uav & (REFL_WRITES_UAV | REFL_USES_UAV)) != 0;
    // SAFETY: Pixel shader reflection populates the `pixel_shader` union arm.
    let ps_refl = unsafe { &pixel_refl.u.pixel_shader };
    let (has_cov, valid_rt) = (
        ps_refl.has_coverage_output != 0,
        ps_refl.valid_render_targets,
    );

    let mut geo_info = mesh_render_pipeline_info();
    let mut dual_source = false;
    let hr = initialize_pso_fields(
        dev,
        d,
        has_cov,
        valid_rt,
        &mut PsoCommonTarget {
            colors: &mut geo_info.colors,
            depth_pixel_format: &mut geo_info.depth_pixel_format,
            stencil_pixel_format: &mut geo_info.stencil_pixel_format,
            input_primitive_topology: None,
            raster_sample_count: &mut geo_info.raster_sample_count,
            support_icb: &mut geo_info.support_indirect_command_buffers,
            alpha_to_coverage_enabled: &mut geo_info.alpha_to_coverage_enabled,
            dual_source_blending: &mut dual_source,
        },
    );
    if hr < 0 {
        return Err(hr);
    }
    let mut pixel_digest = [0u8; 20];
    let ps_func = if let Some(pixel_shader) = pixel_shader_opt.as_mut() {
        let ps_mut = Arc::get_mut(pixel_shader).ok_or(E_FAIL)?;
        // SAFETY: `metal`, `d`, `ps_mut`, and `geo_info.colors` are valid.
        let f =
            unsafe { compile_pixel_shader(dev, metal, d, ps_mut, &geo_info.colors, dual_source) }?;
        pixel_digest = *ps_mut.digest();
        Some(f)
    } else {
        None
    };
    let vertex_digest = *vertex_shader.digest();
    let geometry_digest = *geometry_shader.digest();
    // SAFETY: Geometry shader reflection populates the `geometry_shader` union arm.
    let gs_input_primitive = unsafe { geometry_refl.u.geometry_shader.primitive };
    geo_info.fragment_function = ps_func.as_ref().map_or(0, Obj::handle);
    // `airconv` hardcodes `FunctionInput::Payload { size: 16256 }` on both GS stages.
    geo_info.payload_memory_length = 16256;
    geo_info.mesh_tgsize_is_multiple_of_sgwidth = 0;
    geo_info.object_tgsize_is_multiple_of_sgwidth =
        u8::from(geometry_object_tgsize_is_multiple_of_sgwidth(
            d.primitive_topology_type,
            gs_input_primitive,
            false,
        ));
    geo_info.rasterization_enabled = u8::from(has_bytecode(&d.ps) || d.dsv_format != 0);
    geo_info.support_indirect_command_buffers = 0;
    let color_writes_mask =
        compute_color_writes_mask(&geo_info.colors, geo_info.rasterization_enabled);

    let mut state = GeometryState {
        vertex_shader,
        geometry_shader,
        elements,
        rootsig_blob,
        _ps_func: ps_func,
        geometry_info: geo_info,
        primitive_topology_type: d.primitive_topology_type,
        gs_input_primitive,
        capture_line,
        failed: [false; 6],
    };
    // SAFETY: `metal` and `state` are valid.
    let default_variant = unsafe {
        compile_geometry_variant(
            dev,
            metal,
            slot_mask,
            &mut state,
            false,
            SM50_INDEX_BUFFER_FORMAT_NONE,
        )
    }?;
    let mut geometry_variants: [Option<Obj>; 6] = [const { None }; 6];
    geometry_variants[0] = Some(default_variant);
    Ok(CompiledPipeline {
        slot_mask,
        color_writes_mask,
        writes_uav,
        pre_raster_reads_uav,
        ps_reads_uav,
        vs_reads_texture: true,
        has_ps: !pixel_bytes.is_empty(),
        stage: CompiledPipelineStage::Geometry,
        threads_per_patch: 0,
        patch_per_group: 0,
        mtl_pso: None,
        geometry_variants,
        geometry_state: Some(Mutex::new(state)),
        tessellation_variants: [const { None }; 3],
        tessellation_state: None,
        vertex_digest,
        pixel_digest,
        geometry_digest,
        icb_recipe: None,
    })
}

unsafe fn build_tessellation_pso(
    dev: &Device,
    metal: &Obj,
    d: &GraphicsPipelineStateDesc,
    input_elems_slice: &[InputElementDesc],
    rs_blob: Option<&[u8]>,
    capture_line: String,
) -> Result<CompiledPipeline, Hresult> {
    if !has_bytecode(&d.vs) || !has_bytecode(&d.hs) || !has_bytecode(&d.ds) {
        return Err(E_INVALIDARG);
    }
    // SAFETY: `d.vs`, `d.hs`, and `d.ds` are non-null and valid for their declared lengths.
    let vertex_bytes = unsafe {
        core::slice::from_raw_parts(d.vs.shader_bytecode.cast::<u8>(), d.vs.bytecode_length)
    };
    // SAFETY: `d.hs.shader_bytecode` was checked non-null above.
    let hull_bytes = unsafe {
        core::slice::from_raw_parts(d.hs.shader_bytecode.cast::<u8>(), d.hs.bytecode_length)
    };
    // SAFETY: `d.ds.shader_bytecode` was checked non-null above.
    let domain_bytes = unsafe {
        core::slice::from_raw_parts(d.ds.shader_bytecode.cast::<u8>(), d.ds.bytecode_length)
    };
    let pixel_bytes = if has_bytecode(&d.ps) {
        // SAFETY: `d.ps` is non-null for `bytecode_length` bytes.
        unsafe {
            core::slice::from_raw_parts(d.ps.shader_bytecode.cast::<u8>(), d.ps.bytecode_length)
        }
    } else {
        &[][..]
    };

    let mut vertex_shader = CachedShader::new(vertex_bytes)?;
    let mut hull_shader = CachedShader::new(hull_bytes)?;
    let mut domain_shader = CachedShader::new(domain_bytes)?;
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut vertex_refl = unsafe { zeroed::<MtlShaderReflection>() };
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut hull_refl = unsafe { zeroed::<MtlShaderReflection>() };
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut domain_refl = unsafe { zeroed::<MtlShaderReflection>() };

    let vertex_hr = Arc::get_mut(&mut vertex_shader)
        .ok_or(E_FAIL)?
        .reflection(dev.metal_version, &mut vertex_refl);
    if vertex_hr < 0 {
        return Err(vertex_hr);
    }
    let hull_hr = Arc::get_mut(&mut hull_shader)
        .ok_or(E_FAIL)?
        .reflection(dev.metal_version, &mut hull_refl);
    if hull_hr < 0 {
        return Err(hull_hr);
    }
    let domain_hr = Arc::get_mut(&mut domain_shader)
        .ok_or(E_FAIL)?
        .reflection(dev.metal_version, &mut domain_refl);
    if domain_hr < 0 {
        return Err(domain_hr);
    }

    // SAFETY: Hull shader reflection populates the `tessellator` union arm.
    let tess_refl = unsafe { hull_refl.u.tessellator };
    if tess_refl.output_primitive != MTL_TESSELLATOR_OUTPUT_TRIANGLE_CW
        && tess_refl.output_primitive != MTL_TESSELLATOR_TRIANGLE_CCW
    {
        crate::err!(
            "CreatePipelineState: unsupported tessellator output primitive {}",
            tess_refl.output_primitive
        );
        return Err(E_NOTIMPL);
    }

    // SAFETY: `vertex_bytes` and `input_elems_slice` are valid.
    let (elements, slot_mask) = unsafe { extract_input_layout(vertex_bytes, input_elems_slice) }?;
    let rootsig_blob = rs_blob
        .or_else(|| embedded_root_signature(&[vertex_bytes, hull_bytes, domain_bytes, pixel_bytes]))
        .unwrap_or(vertex_bytes)
        .to_vec();
    let (mut pixel_shader_opt, pixel_refl) =
        reflect_optional_ps(dev.metal_version, has_bytecode(&d.ps), pixel_bytes)?;
    let writes_uav = ((vertex_refl.writes_uav
        | hull_refl.writes_uav
        | domain_refl.writes_uav
        | pixel_refl.writes_uav)
        & REFL_WRITES_UAV)
        != 0;
    let pre_raster_reads_uav =
        ((vertex_refl.writes_uav | hull_refl.writes_uav | domain_refl.writes_uav)
            & (REFL_WRITES_UAV | REFL_USES_UAV))
            != 0;
    let ps_reads_uav = (pixel_refl.writes_uav & (REFL_WRITES_UAV | REFL_USES_UAV)) != 0;
    // SAFETY: Pixel shader reflection populates the `pixel_shader` union arm.
    let ps_refl = unsafe { &pixel_refl.u.pixel_shader };
    let (has_cov, valid_rt) = (
        ps_refl.has_coverage_output != 0,
        ps_refl.valid_render_targets,
    );

    // SAFETY: Domain shader reflection populates the `post_tessellator` union arm.
    let ds_max_factor = unsafe { domain_refl.u.post_tessellator.max_potential_tess_factor };
    let threads_per_patch = hull_refl.threads_per_patch.max(1);
    let patch_per_group = compute_patch_per_group(threads_per_patch);

    // SAFETY: `metal` is a live `MTLDevice` handle.
    let supports_apple7 = unsafe { MTLDevice_supportsFamily(metal.handle(), WMTGPU_FAMILY_APPLE7) };
    // SAFETY: `metal` is a live `MTLDevice` handle.
    let supports_apple9 = unsafe { MTLDevice_supportsFamily(metal.handle(), WMTGPU_FAMILY_APPLE9) };
    let max_potential_tess_factor = compute_max_tess_factor(ds_max_factor, supports_apple9);

    let mut tess_info = mesh_render_pipeline_info();
    let mut dual_source = false;
    let hr = initialize_pso_fields(
        dev,
        d,
        has_cov,
        valid_rt,
        &mut PsoCommonTarget {
            colors: &mut tess_info.colors,
            depth_pixel_format: &mut tess_info.depth_pixel_format,
            stencil_pixel_format: &mut tess_info.stencil_pixel_format,
            input_primitive_topology: None,
            raster_sample_count: &mut tess_info.raster_sample_count,
            support_icb: &mut tess_info.support_indirect_command_buffers,
            alpha_to_coverage_enabled: &mut tess_info.alpha_to_coverage_enabled,
            dual_source_blending: &mut dual_source,
        },
    );
    if hr < 0 {
        return Err(hr);
    }

    let mut pixel_digest = [0u8; 20];
    let ps_func = if let Some(pixel_shader) = pixel_shader_opt.as_mut() {
        let ps_mut = Arc::get_mut(pixel_shader).ok_or(E_FAIL)?;
        // SAFETY: `metal`, `d`, `ps_mut`, and `tess_info.colors` are valid.
        let f =
            unsafe { compile_pixel_shader(dev, metal, d, ps_mut, &tess_info.colors, dual_source) }?;
        pixel_digest = *ps_mut.digest();
        Some(f)
    } else {
        None
    };

    let vertex_digest = *vertex_shader.digest();
    tess_info.fragment_function = ps_func.as_ref().map_or(0, Obj::handle);
    tess_info.payload_memory_length = if supports_apple7 { 0 } else { 16_384 };
    tess_info.mesh_tgsize_is_multiple_of_sgwidth = 1;
    tess_info.object_tgsize_is_multiple_of_sgwidth = 1;
    tess_info.rasterization_enabled = u8::from(has_bytecode(&d.ps) || d.dsv_format != 0);
    tess_info.support_indirect_command_buffers = 0;
    let color_writes_mask =
        compute_color_writes_mask(&tess_info.colors, tess_info.rasterization_enabled);

    let mut state = TessellationState {
        vertex_shader,
        hull_shader,
        domain_shader,
        elements,
        rootsig_blob,
        _ps_func: ps_func,
        tess_info,
        max_potential_tess_factor,
        capture_line,
        failed: [false; 3],
    };
    // SAFETY: `metal` and `state` are valid.
    let default_variant = unsafe {
        compile_tessellation_variant(
            dev,
            metal,
            slot_mask,
            &mut state,
            SM50_INDEX_BUFFER_FORMAT_NONE,
        )
    }?;
    let mut tessellation_variants: [Option<Obj>; 3] = [const { None }; 3];
    tessellation_variants[0] = Some(default_variant);
    Ok(CompiledPipeline {
        slot_mask,
        color_writes_mask,
        writes_uav,
        pre_raster_reads_uav,
        ps_reads_uav,
        vs_reads_texture: true,
        has_ps: !pixel_bytes.is_empty(),
        stage: CompiledPipelineStage::Tessellation,
        threads_per_patch,
        patch_per_group,
        mtl_pso: None,
        geometry_variants: [const { None }; 6],
        geometry_state: None,
        tessellation_variants,
        tessellation_state: Some(Mutex::new(state)),
        vertex_digest,
        pixel_digest,
        geometry_digest: [0; 20],
        icb_recipe: None,
    })
}

fn prune_ps_inputs_by_row_deps(
    pixel_refl: &MtlShaderReflection,
    dead_ps_targets: u8,
    effective_ps_used_input_mask: &mut u32,
    ps_used_input_scalars: &mut [u32; 4],
) {
    let packed_deps = u128::from(pixel_refl.uav_slot_mask)
        | (u128::from(pixel_refl.argument_table_qwords) << 64)
        | (u128::from(pixel_refl.constant_buffer_slot_mask) << 96)
        | (u128::from(pixel_refl.sampler_slot_mask) << 112);
    if dead_ps_targets == 0 || (packed_deps >> 127) == 0 {
        return;
    }
    let live_mask = u16::from(!dead_ps_targets) | (1_u16 << 8);
    for r in 0..14_usize {
        let row_deps = u16::try_from((packed_deps >> (r * 9)) & 0x1ff).unwrap_or(0);
        if (row_deps & live_mask) == 0 {
            *effective_ps_used_input_mask &= !(1_u32 << r);
            if let Some(word) = ps_used_input_scalars.get_mut(r / 8) {
                *word &= !(0xf_u32 << ((r % 8) * 4));
            }
        }
    }
}

unsafe fn build_vertex_pso(
    dev: &Device,
    metal: &Obj,
    d: &GraphicsPipelineStateDesc,
    input_elems_slice: &[InputElementDesc],
    rs_blob: Option<&[u8]>,
    capture_line: String,
) -> Result<CompiledPipeline, Hresult> {
    if !has_bytecode(&d.vs) {
        crate::err!("no vertex shader");
        return Err(E_INVALIDARG);
    }
    // SAFETY: `d.vs` is non-null for `bytecode_length` bytes.
    let vertex_bytes = unsafe {
        core::slice::from_raw_parts(d.vs.shader_bytecode.cast::<u8>(), d.vs.bytecode_length)
    };
    let pixel_bytes = if has_bytecode(&d.ps) {
        // SAFETY: `d.ps` is non-null for `bytecode_length` bytes.
        unsafe {
            core::slice::from_raw_parts(d.ps.shader_bytecode.cast::<u8>(), d.ps.bytecode_length)
        }
    } else {
        &[][..]
    };
    let mut vertex_shader = CachedShader::new(vertex_bytes)?;
    // SAFETY: `MtlShaderReflection` is an all-zero-valid POD C struct.
    let mut vertex_refl = unsafe { zeroed::<MtlShaderReflection>() };
    let vs_mut = Arc::get_mut(&mut vertex_shader).ok_or(E_FAIL)?;
    let hr = vs_mut.reflection(dev.metal_version, &mut vertex_refl);
    if hr < 0 {
        return Err(hr);
    }
    // SAFETY: `vertex_bytes` and `input_elems_slice` are valid.
    let (mut elements, slot_mask) =
        unsafe { extract_input_layout(vertex_bytes, input_elems_slice) }?;

    let mut common = Sm50ShaderCommonData {
        next: ptr::null_mut(),
        r#type: SM50_SHADER_COMMON,
        metal_version: dev.metal_version,
        flags: 0,
    };
    let mut data_ia = Sm50ShaderIaInputLayoutData {
        next: (&raw mut common).cast(),
        r#type: SM50_SHADER_IA_INPUT_LAYOUT,
        index_buffer_format: SM50_INDEX_BUFFER_FORMAT_NONE,
        slot_mask,
        num_elements: u32::try_from(elements.len()).unwrap_or(0),
        elements: elements.as_mut_ptr(),
    };
    let (rs_ptr, rs_len) = rs_blob.map_or((d.vs.shader_bytecode, d.vs.bytecode_length), |b| {
        (b.as_ptr().cast::<c_void>(), b.len())
    });
    let mut rootsig = Sm50ShaderRootSignatureData {
        next: (&raw mut data_ia).cast(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: rs_ptr,
        bytecode_length: rs_len,
    };
    let (mut pixel_shader_opt, pixel_refl) =
        reflect_optional_ps(dev.metal_version, has_bytecode(&d.ps), pixel_bytes)?;
    // SAFETY: Pixel shader reflection populates the `pixel_shader` union arm.
    let ps_refl = unsafe { &pixel_refl.u.pixel_shader };
    let (has_cov, valid_rt) = (
        ps_refl.has_coverage_output != 0,
        ps_refl.valid_render_targets,
    );

    let mut info = render_pipeline_info();
    let mut dual_source = false;
    let hr = initialize_pso_fields(
        dev,
        d,
        has_cov,
        valid_rt,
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
    if hr < 0 {
        return Err(hr);
    }
    let color_writes_mask = compute_color_writes_mask(&info.colors, info.rasterization_enabled);
    let samples = d.sample_desc.count.max(1);
    let full_mask = if samples >= 32 {
        u32::MAX
    } else {
        (1u32 << samples) - 1
    };
    let full_sample_mask = (d.sample_mask & full_mask) == full_mask;
    let effective_has_ps = has_bytecode(&d.ps)
        && !(d.dsv_format != 0
            && color_writes_mask == 0
            && (pixel_refl.writes_uav & (REFL_WRITES_UAV | REFL_PS_NON_TARGET_EFFECT)) == 0
            && full_sample_mask);

    let mut ps_used_input_scalars = if ps_refl.used_input_mask != 0
        && pixel_refl.srv_slot_mask_lo == 0
        && pixel_refl.srv_slot_mask_hi == 0
    {
        [u32::MAX; 4]
    } else {
        [
            u32::try_from(pixel_refl.srv_slot_mask_lo & u64::from(u32::MAX)).unwrap_or(0),
            u32::try_from(pixel_refl.srv_slot_mask_lo >> 32).unwrap_or(0),
            u32::try_from(pixel_refl.srv_slot_mask_hi & u64::from(u32::MAX)).unwrap_or(0),
            u32::try_from(pixel_refl.srv_slot_mask_hi >> 32).unwrap_or(0),
        ]
    };
    let dead_ps_targets = if dual_source {
        0_u8
    } else {
        let mut mask = u8::MAX;
        let num_rt = (d.num_render_targets as usize).min(8);
        for (i, color) in info.colors.iter().take(num_rt).enumerate() {
            if color.pixel_format != WMT_PIXEL_FORMAT_INVALID
                && color.write_mask != WMT_COLOR_WRITE_MASK_NONE
            {
                mask &= !(1_u8 << i);
            }
        }
        mask
    };
    let mut effective_ps_used_input_mask = ps_refl.used_input_mask;
    if effective_has_ps && !dual_source && dead_ps_targets != 0 {
        prune_ps_inputs_by_row_deps(
            &pixel_refl,
            dead_ps_targets,
            &mut effective_ps_used_input_mask,
            &mut ps_used_input_scalars,
        );
    }
    let live_vs_outputs = compute_live_vs_outputs(
        vertex_bytes,
        effective_has_ps,
        pixel_bytes,
        effective_ps_used_input_mask,
        ps_used_input_scalars,
    );
    let mut vs_pso = Sm50ShaderPsoVertexShaderData {
        next: (&raw mut rootsig).cast(),
        r#type: SM50_SHADER_PSO_VERTEX_SHADER,
        live_output_scalars: live_vs_outputs,
    };
    let vs_args: *mut Sm50ShaderCompilationArgumentData = if live_vs_outputs == [u32::MAX; 4] {
        (&raw mut rootsig).cast()
    } else {
        (&raw mut vs_pso).cast()
    };
    // SAFETY: `vs_args` heads a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA`
    // chain.
    let (vs_obj, vs_func) = unsafe {
        compile_recipe_function(
            metal,
            &dev.shader_functions,
            FunctionKind::Shader,
            vs_mut,
            None,
            vs_args,
            &CompileTarget {
                name: "vs_main",
                stage: "vs",
                metal_version: dev.metal_version,
            },
        )
    }?;
    let vertex_digest = *vs_mut.digest();

    let writes_uav = ((vertex_refl.writes_uav | pixel_refl.writes_uav) & REFL_WRITES_UAV) != 0;
    let pre_raster_reads_uav = (vertex_refl.writes_uav & (REFL_WRITES_UAV | REFL_USES_UAV)) != 0;
    let ps_reads_uav = (pixel_refl.writes_uav & (REFL_WRITES_UAV | REFL_USES_UAV)) != 0;
    let vs_reads_texture = (vertex_refl.writes_uav & REFL_VS_READS_TEXTURE) != 0;

    let pixel_digest = pixel_shader_opt
        .as_ref()
        .map_or([0u8; 20], |ps| *ps.digest());
    let (ps_obj, ps_func) =
        if effective_has_ps && let Some(pixel_shader) = pixel_shader_opt.as_mut() {
            let ps_mut = Arc::get_mut(pixel_shader).ok_or(E_FAIL)?;
            // SAFETY: `metal`, `d`, `ps_mut`, and `info.colors` are valid.
            let (f, rf) = unsafe {
                compile_pixel_shader_recipe(dev, metal, d, ps_mut, &info.colors, dual_source)
            }?;
            (Some(f), Some(rf))
        } else {
            (None, None)
        };

    info.vertex_function = vs_obj.handle();
    info.fragment_function = ps_obj.as_ref().map_or(0, Obj::handle);
    info.immutable_vertex_buffers = IMMUTABLE_VERTEX_BUFFERS;
    info.immutable_fragment_buffers = IMMUTABLE_ROOT_BUFFERS;
    let shard_seed = digest_seed(&vertex_digest) ^ digest_seed(&pixel_digest).rotate_left(13);
    let mut err_handle = 0u64;
    let pso_handle = dev.create_render_pso(metal.handle(), &info, shard_seed, &mut err_handle);
    drop(ps_obj);
    drop(vs_obj);
    // SAFETY: `err_handle` is 0 or a newly retained `NSError` handle.
    let err_obj = unsafe { Obj::adopt(err_handle) };
    // SAFETY: `pso_handle` is 0 or a newly retained `MTLRenderPipelineState` handle.
    let Some(p) = (unsafe { Obj::adopt(pso_handle) }) else {
        let msg = err_obj
            .as_ref()
            .map_or_else(String::new, library::description);
        crate::err!("Failed to create PSO: {msg}");
        return Err(E_FAIL);
    };
    name_pipeline(p.handle(), capture_line.clone());
    let mut recipe_info = info;
    recipe_info.vertex_function = 0;
    recipe_info.fragment_function = 0;
    let icb_recipe = Arc::new(GraphicsIcbRecipe {
        info: recipe_info,
        vs_func,
        ps_func,
        dual_source_blending: dual_source,
        capture_line,
        shard_seed,
        icb_pso: OnceLock::new(),
        superset_variants: Mutex::new(Vec::new()),
    });
    Ok(CompiledPipeline {
        slot_mask,
        color_writes_mask,
        writes_uav,
        pre_raster_reads_uav,
        ps_reads_uav,
        vs_reads_texture,
        has_ps: effective_has_ps,
        stage: CompiledPipelineStage::Standard,
        threads_per_patch: 0,
        patch_per_group: 0,
        mtl_pso: Some(p),
        geometry_variants: [const { None }; 6],
        geometry_state: None,
        tessellation_variants: [const { None }; 3],
        tessellation_state: None,
        vertex_digest,
        pixel_digest,
        geometry_digest: [0; 20],
        icb_recipe: Some(icb_recipe),
    })
}

/// `ID3D12Device::CreateGraphicsPipelineState` (`d3d12_device.cpp:632`,
///
/// `d3d12_pipeline_graphics.cpp:815`).
///
/// # Safety
///
/// `this`, `desc`, `riid`, and `pso` are caller-supplied COM pointers.
pub unsafe fn create_graphics_pipeline_state(
    this: *mut c_void,
    desc: *const c_void,
    riid: *const c_void,
    pso: *mut *mut c_void,
) -> Hresult {
    crate::scope!("device.CreateGraphicsPipelineState");
    // SAFETY: `pso` is a caller-supplied out-pointer or null.
    unsafe { init_out_ptr(pso) };
    if this.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    let device_ptr = this.cast::<Device>();
    // SAFETY: `device_ptr` is non-null and points to a live `Device`.
    let dev = unsafe { &*device_ptr };
    // SAFETY: `desc` is non-null and points to a `GraphicsPipelineStateDesc`.
    let d = unsafe { &*desc.cast::<GraphicsPipelineStateDesc>() };

    let slice_of = |ptr: *const c_void, len: usize| -> &[u8] {
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            // SAFETY: Caller guarantees non-null `ptr` is valid for `len` bytes.
            unsafe { core::slice::from_raw_parts(ptr.cast::<u8>(), len) }
        }
    };
    let vertex_bytes = slice_of(d.vs.shader_bytecode, d.vs.bytecode_length);
    let pixel_bytes = slice_of(d.ps.shader_bytecode, d.ps.bytecode_length);
    let geometry_bytes = slice_of(d.gs.shader_bytecode, d.gs.bytecode_length);
    let hull_bytes = slice_of(d.hs.shader_bytecode, d.hs.bytecode_length);
    let domain_bytes = slice_of(d.ds.shader_bytecode, d.ds.bytecode_length);

    for s in [
        vertex_bytes,
        pixel_bytes,
        geometry_bytes,
        hull_bytes,
        domain_bytes,
    ] {
        if !s.is_empty() {
            dump_dxil(s);
        }
    }

    let rs_blob: Option<&[u8]> = if d.root_signature.is_null() {
        None
    } else {
        // SAFETY: `d.root_signature` is non-null.
        unsafe { cast_root_signature(d.root_signature) }.map(|rs| &*rs.blob)
    };
    let capture_line = if dxil_capture_mode() {
        let line = build_capture_line(
            d,
            vertex_bytes,
            pixel_bytes,
            geometry_bytes,
            hull_bytes,
            domain_bytes,
            rs_blob,
        );
        log_pipeline(&line);
        line
    } else {
        String::new()
    };

    let tessellation = match validate_shader_stages(d) {
        Ok(t) => t,
        Err(hr) => return hr,
    };

    let Some(metal) = dev.mtl.as_ref() else {
        return E_FAIL;
    };

    let input_elems_slice: &[InputElementDesc] =
        if d.input_layout.input_element_descs.is_null() || d.input_layout.num_elements == 0 {
            &[]
        } else {
            // SAFETY: `input_element_descs` is non-null for `num_elements` elements.
            unsafe {
                core::slice::from_raw_parts(
                    d.input_layout.input_element_descs,
                    d.input_layout.num_elements as usize,
                )
            }
        };

    // SAFETY: `desc` is valid.
    let desc_hash = unsafe { hash_graphics_desc(desc) };
    // SAFETY: `desc` is valid.
    let metal_pso_hash = unsafe { hash_graphics_metal_pso_desc(desc) };
    let standard = !has_bytecode(&d.gs) && !tessellation;
    let cached = if standard {
        let mut cache = lock(&dev.graphics_psos);
        cache.get_mut(&metal_pso_hash).map(|cached| {
            // SAFETY: the cached `Obj` holds a live Metal pipeline.
            let pso = unsafe { Obj::retain(cached.pso.handle()) };
            if pso.is_some() {
                cached.live_refs += 1;
            }
            (
                pso,
                cached.slot_mask,
                cached.color_writes_mask,
                cached.writes_uav,
                cached.pre_raster_reads_uav,
                cached.ps_reads_uav,
                cached.vs_reads_texture,
                cached.has_ps,
                cached.vertex_digest,
                cached.pixel_digest,
                cached.icb_recipe.clone(),
            )
        })
    } else {
        None
    };

    let mut cached_metal_hash = None;
    let compiled = if let Some((
        Some(pso),
        slot_mask,
        color_writes_mask,
        writes_uav,
        pre_raster_reads_uav,
        ps_reads_uav,
        vs_reads_texture,
        has_ps,
        vertex_digest,
        pixel_digest,
        icb_recipe,
    )) = cached
    {
        cached_metal_hash = Some(metal_pso_hash);
        CompiledPipeline {
            slot_mask,
            color_writes_mask,
            writes_uav,
            pre_raster_reads_uav,
            ps_reads_uav,
            vs_reads_texture,
            has_ps,
            stage: CompiledPipelineStage::Standard,
            threads_per_patch: 0,
            patch_per_group: 0,
            mtl_pso: Some(pso),
            geometry_variants: [const { None }; 6],
            geometry_state: None,
            tessellation_variants: [const { None }; 3],
            tessellation_state: None,
            vertex_digest,
            pixel_digest,
            geometry_digest: [0; 20],
            icb_recipe,
        }
    } else {
        let compiled = if standard {
            // SAFETY: `dev`, `metal`, `d`, and `input_elems_slice` are valid.
            unsafe { build_vertex_pso(dev, metal, d, input_elems_slice, rs_blob, capture_line) }
        } else if tessellation {
            // SAFETY: `dev`, `metal`, `d`, and `input_elems_slice` are valid.
            unsafe {
                build_tessellation_pso(dev, metal, d, input_elems_slice, rs_blob, capture_line)
            }
        } else {
            // SAFETY: `dev`, `metal`, `d`, and `input_elems_slice` are valid.
            unsafe { build_geometry_pso(dev, metal, d, input_elems_slice, rs_blob, capture_line) }
        };
        let compiled = match compiled {
            Ok(c) => c,
            Err(hr) => return hr,
        };
        if standard && let Some(pso) = compiled.mtl_pso.as_ref() {
            let mut cache = lock(&dev.graphics_psos);
            match cache.entry(metal_pso_hash) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().live_refs += 1;
                    cached_metal_hash = Some(metal_pso_hash);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    // SAFETY: `pso` is live; the cache takes a reference of its own.
                    if let Some(cached_pso) = unsafe { Obj::retain(pso.handle()) } {
                        entry.insert(CachedGraphicsPso {
                            pso: cached_pso,
                            slot_mask: compiled.slot_mask,
                            color_writes_mask: compiled.color_writes_mask,
                            writes_uav: compiled.writes_uav,
                            pre_raster_reads_uav: compiled.pre_raster_reads_uav,
                            ps_reads_uav: compiled.ps_reads_uav,
                            vs_reads_texture: compiled.vs_reads_texture,
                            has_ps: compiled.has_ps,
                            vertex_digest: compiled.vertex_digest,
                            pixel_digest: compiled.pixel_digest,
                            icb_recipe: compiled.icb_recipe.clone(),
                            live_refs: 1,
                        });
                        cached_metal_hash = Some(metal_pso_hash);
                    }
                }
            }
        }
        compiled
    };

    let depth_stencil_states = initialize_dsso(dev, metal, d);
    if recording_on() {
        // SAFETY: `d.root_signature` is null or a valid `ID3D12RootSignature`.
        let root_rec = unsafe { root_blob(d.root_signature) };
        // SAFETY: `d.vs` is valid.
        let vertex_rec = unsafe { shader_blob(compiled.vertex_digest, &d.vs) };
        // SAFETY: `d.ps` is valid.
        let pixel_rec = unsafe { shader_blob(compiled.pixel_digest, &d.ps) };
        // SAFETY: `d.gs` is valid.
        let geometry_rec = unsafe { shader_blob(compiled.geometry_digest, &d.gs) };
        // SAFETY: `desc` is valid.
        unsafe { record_graphics(desc, root_rec, vertex_rec, pixel_rec, geometry_rec) };
    }

    let fill_mode = if d.rasterizer_state.fill_mode == FILL_MODE_SOLID {
        u32::from(WMT_TRIANGLE_FILL_MODE_FILL)
    } else {
        u32::from(WMT_TRIANGLE_FILL_MODE_LINES)
    };
    let cull_mode = match d.rasterizer_state.cull_mode {
        2 => u32::from(WMT_CULL_MODE_FRONT),
        3 => u32::from(WMT_CULL_MODE_BACK),
        _ => u32::from(WMT_CULL_MODE_NONE),
    };
    let depth_clip_mode = if d.rasterizer_state.depth_clip_enable != 0 {
        u32::from(WMT_DEPTH_CLIP_MODE_CLIP)
    } else {
        u32::from(WMT_DEPTH_CLIP_MODE_CLAMP)
    };
    let winding = if d.rasterizer_state.front_counter_clockwise != 0 {
        u32::from(WMT_WINDING_COUNTER_CLOCKWISE)
    } else {
        u32::from(WMT_WINDING_CLOCKWISE)
    };

    let (depth_reads, depth_writes, stencil_reads, stencil_writes) = depth_stencil_access(
        d.primitive_topology_type,
        d.rasterizer_state.cull_mode,
        &d.depth_stencil_state,
    );

    // SAFETY: `device_ptr` is a live `Device`.
    unsafe { add_ref_com(device_ptr) };
    let (geometry, tessellation) = match compiled.stage {
        CompiledPipelineStage::Standard => (false, false),
        CompiledPipelineStage::Geometry => (true, false),
        CompiledPipelineStage::Tessellation => (false, true),
    };
    let raw = Box::into_raw(Box::new(Graphics {
        vtbl: &VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: device_ptr,
        is_compute: false,
        desc_hash,
        cached_metal_hash,
        pso: compiled.mtl_pso,
        slot_mask: compiled.slot_mask,
        fill_mode,
        cull_mode,
        depth_clip_mode,
        winding,
        depth_bias: i32_to_f32(d.rasterizer_state.depth_bias),
        slope_scale: d.rasterizer_state.slope_scaled_depth_bias,
        depth_bias_clamp: d.rasterizer_state.depth_bias_clamp,
        forced_sample_count: d.rasterizer_state.forced_sample_count,
        geometry,
        tessellation,
        has_ps: compiled.has_ps,
        color_writes_mask: compiled.color_writes_mask,
        writes_uav: compiled.writes_uav,
        pre_raster_reads_uav: compiled.pre_raster_reads_uav,
        ps_reads_uav: compiled.ps_reads_uav,
        vs_reads_texture: compiled.vs_reads_texture,
        depth_reads,
        depth_writes,
        stencil_reads,
        stencil_writes,
        threads_per_patch: compiled.threads_per_patch,
        patch_per_group: compiled.patch_per_group,
        depth_stencil_states,
        geometry_variants: Mutex::new(compiled.geometry_variants),
        geometry_state: compiled.geometry_state,
        tessellation_variants: Mutex::new(compiled.tessellation_variants),
        tessellation_state: compiled.tessellation_state,
        icb_recipe: compiled.icb_recipe,
    }));
    // SAFETY: `raw` is a freshly allocated `Graphics` with 1 initial public ref.
    let hr = unsafe { (VTBL.query_interface)(raw.cast::<c_void>(), riid, pso) };
    // SAFETY: Release the initial ref from `ComObject::new()`.
    unsafe { release_com(raw) };
    hr
}

const fn stencil_face_writes(face: &DepthStencilOpDesc) -> bool {
    face.stencil_fail_op != STENCIL_OP_KEEP
        || face.stencil_depth_fail_op != STENCIL_OP_KEEP
        || face.stencil_pass_op != STENCIL_OP_KEEP
}

const fn stencil_face_tests(face: &DepthStencilOpDesc, stencil_read_mask: u8) -> bool {
    face.stencil_func != COMPARISON_FUNC_ALWAYS && stencil_read_mask != 0
}

/// Computes `(depth_reads, depth_writes, stencil_reads, stencil_writes)` for `DSV_PRUNE`.
#[must_use]
pub const fn depth_stencil_access(
    primitive_topology_type: u32,
    cull_mode: u32,
    ds: &DepthStencilDesc,
) -> (bool, bool, bool, bool) {
    let front_active = primitive_topology_type < 3 || cull_mode != 2;
    let back_active = primitive_topology_type < 3 || cull_mode != 3;
    let depth_writes = ds.depth_enable != 0 && ds.depth_write_mask != 0;
    let depth_reads =
        ds.depth_enable != 0 && (depth_writes || ds.depth_func != COMPARISON_FUNC_ALWAYS);
    let stencil_writes = ds.stencil_enable != 0
        && ds.stencil_write_mask != 0
        && ((front_active && stencil_face_writes(&ds.front_face))
            || (back_active && stencil_face_writes(&ds.back_face)));
    let stencil_reads = ds.stencil_enable != 0
        && (stencil_writes
            || (front_active && stencil_face_tests(&ds.front_face, ds.stencil_read_mask))
            || (back_active && stencil_face_tests(&ds.back_face, ds.stencil_read_mask)));
    (depth_reads, depth_writes, stencil_reads, stencil_writes)
}

/// Computes the 128-bit scalar mask of VS outputs consumed by the paired PS.
#[must_use]
pub(super) fn compute_live_vs_outputs(
    vs_bytes: &[u8],
    has_ps: bool,
    ps_bytes: &[u8],
    ps_used_input_mask: u32,
    ps_used_input_scalars: [u32; 4],
) -> [u32; 4] {
    let Ok(vs_container) = Container::parse(vs_bytes) else {
        return [u32::MAX; 4];
    };
    if vs_container.find(fourcc::DXIL).is_none() {
        return [u32::MAX; 4];
    }
    if !has_ps {
        return [0; 4];
    }
    let Ok(ps_container) = Container::parse(ps_bytes) else {
        return [u32::MAX; 4];
    };
    if ps_container.find(fourcc::DXIL).is_none() {
        return [u32::MAX; 4];
    }
    let (Ok(vs_out), Ok(ps_in)) = (
        signature::output_v4(&vs_container),
        signature::input(&ps_container),
    ) else {
        return [u32::MAX; 4];
    };
    if vs_out
        .parameters
        .iter()
        .any(|q| q.system_value == 0 && q.register >= 32)
    {
        return [u32::MAX; 4];
    }
    let mut live = [0u32; 4];
    for q in &vs_out.parameters {
        if q.system_value != 0 {
            if q.register < 32 {
                for col in 0..4u32 {
                    if (q.mask & (1u8 << col)) != 0 {
                        let bit = q.register * 4 + col;
                        live[(bit / 32) as usize] |= 1u32 << (bit % 32);
                    }
                }
            }
            continue;
        }
        if q.register >= 32 {
            continue;
        }
        for p in ps_in.parameters.iter().filter(|p| {
            (p.register >= 32 || (ps_used_input_mask & (1u32 << p.register)) != 0)
                && p.semantic_index == q.semantic_index
                && p.semantic_name.eq_ignore_ascii_case(&q.semantic_name)
        }) {
            let q_start = q.mask.trailing_zeros();
            let p_start = p.mask.trailing_zeros();
            for c in 0..4u32 {
                let q_col = q_start + c;
                if q_col >= 4 || (q.mask & (1u8 << q_col)) == 0 {
                    break;
                }
                let p_col = p_start + c;
                if p_col >= 4 || (p.mask & (1u8 << p_col)) == 0 {
                    continue;
                }
                let p_live = if p.register >= 32 {
                    true
                } else {
                    let p_bit = p.register * 4 + p_col;
                    (ps_used_input_scalars[(p_bit / 32) as usize] & (1u32 << (p_bit % 32))) != 0
                };
                if p_live {
                    let q_bit = q.register * 4 + q_col;
                    live[(q_bit / 32) as usize] |= 1u32 << (q_bit % 32);
                }
            }
        }
    }
    live
}

#[cfg(test)]
impl Graphics {
    /// Allocates a dummy graphics pipeline state for unit tests.
    #[must_use]
    pub fn new_dummy(vtbl: &'static ID3D12PipelineStateVtbl, pso: Option<Obj>) -> Box<Self> {
        Box::new(Self {
            vtbl,
            com: ComObject::with_initial_ref(),
            private_data: PrivateData::default(),
            device: ptr::null_mut(),
            is_compute: false,
            desc_hash: 0,
            cached_metal_hash: None,
            pso,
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
            icb_recipe: None,
        })
    }
}

#[cfg(test)]
mod tests;
