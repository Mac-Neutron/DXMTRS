//! The DXIL converter: a module's blocks moved into the AIR function.
//!
//! Ported from `A/dxil/dxil_converter.cpp`. [`convert`] (`ConvertDXIL`) parses the shader's
//! bitcode into the compile's context, builds the AIR entry function as the DXBC compute,
//! vertex and pixel compiles do (signature handlers, bindings, IO registers, prologue), moves
//! the DXIL entry's blocks into it, lowers every `dx.op` call (`lower.rs`), and leaves the module
//! without what only DXIL tools read. [`convert_geometry_pipeline`]
//! (`ConvertDXILGeometryPipeline`) gives the DXBC geometry pipeline's two functions a DXIL body.
//! [`strip_fast_math`] applies DXIL's float policy after the Metal helpers are linked.

use std::collections::BTreeMap;

use airconv_ir::binding::{FunctionInput, FunctionOutput};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    initialize::DxilShader,
    lower::{Lowering, erase_terminator, has_uses, lift, match_semantic_element, walk_blocks},
    lower_resources::compute_uav_fences,
    metadata::{arg as raw_arg, const_u32, is_call, op_code, value_name},
    probe,
    types::{EntryInfo, ResourceFlags, op, resource_class, semantic_kind, shader_kind},
};
use crate::{
    abi::{
        ArgChain, SM50_BINDING_INDEX_ROOT_ARGUMENTS, SM50_BINDING_INDEX_STATIC_SAMPLERS,
        SM50_SHADER_METAL_310, Sm50ShaderRootSignatureData,
    },
    air::{
        builder::{AirBuilder, MemFlags},
        metadata::{add_entry, set_metal_version},
        signature::{Handles, create_function},
        ty::AirTypes,
    },
    api::Error,
    dxbc::{
        binding_rootsig::{root_signature_bytes, root_signature_flags, setup_binding_rootsig},
        binding_sm50::Sm50Bindings,
        converter::{BindingMap, Converter, invalid, req},
        gs::{self, Stage},
        replay::{Options, input_layout, zero_return},
        resources::{Resources, setup_io_registers},
        ts,
    },
    llvm::{self, Block, Builder, Context, FastMath, Module, Val, sys},
    module,
    shader::Shader,
};

/// The function's attribute index (`~0U`).
const FN: sys::AttributeIndex = sys::ATTRIBUTE_FUNCTION_INDEX;
/// The constant address space, where `static const` arrays move.
const CONSTANT: u32 = 2;
/// The threadgroup address space.
const THREADGROUP: u32 = 3;
/// `CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED` and `SAMPLER_HEAP_DIRECTLY_INDEXED`.
const VIEW_HEAP_INDEXED: u32 = 0x400;
const SAMPLER_HEAP_INDEXED: u32 = 0x800;
/// The function-level fast math Metal's compiler gives the helpers.
const FAST_MATH_ATTRIBUTES: [&[u8]; 5] = [
    b"unsafe-fp-math",
    b"no-nans-fp-math",
    b"no-infs-fp-math",
    b"no-signed-zeros-fp-math",
    b"approx-func-fp-math",
];

/// `SM50Compile`'s DXIL branch: the shader's AIR module, ready for airconv's passes.
///
/// `ConvertDXIL`: from the parsed module on, as the DXBC compute shader's compile, except that
/// the body comes from DXIL.
///
/// # Errors
///
/// The C++'s `DXIL: …` refusals (a geometry shader alone, heap flags, the entry function, the
/// lowering's, the module's verification), the reader's, and what the handlers and bindings
/// refuse.
pub fn convert<'cx>(
    shader: &DxilShader,
    name: &[u8],
    cx: &'cx Context,
    args: &ArgChain<'_>,
) -> Result<Module<'cx>, Error> {
    let entry = &shader.entry;
    if matches!(
        entry.kind,
        shader_kind::GEOMETRY | shader_kind::HULL | shader_kind::DOMAIN
    ) {
        return Err(Error::new(
            b"DXIL: geometry, hull and domain shaders compile only with their linked stage",
        ));
    }
    check_heap_flags(entry, args.root_signature)?;
    let (m, dxil_main) = load(shader, cx)?;

    let tcx = cx.tcx();
    let (metal_version, shader_flags) = args
        .common
        .map_or((SM50_SHADER_METAL_310, 0), |c| (c.metal_version, c.flags));
    // SAFETY: the chain's layout (`SM50Compile`'s contract).
    let ia_layout = args.ia_layout.map(|ia| unsafe { input_layout(ia) });
    let pso_sample_mask = args.pixel.map_or(u32::MAX, |p| p.sample_mask);
    let vertex = entry.kind == shader_kind::VERTEX;
    let pixel = entry.kind == shader_kind::PIXEL;

    let live_vertex_outputs = args.vertex.map_or([u32::MAX; 4], |v| v.live_output_scalars);
    let dead_ps_targets = args.pixel.map_or(0, |p| {
        if p.dual_source_blending != 0 {
            return 0;
        }
        let mut mask = 0u8;
        for (i, &fmt) in p.pixel_formats.iter().enumerate() {
            if fmt == u32::MAX {
                mask |= 1u8 << i;
            }
        }
        mask
    });

    let pixel_pruned_io = if pixel && dead_ps_targets != 0 && crate::module::wave3_opt_enabled() {
        if let (Some(full_used), Some(target_live)) = (
            super::initialize::used_pixel_input_components(entry, &m),
            live_pixel_input_components_for_fn(entry, dxil_main, dead_ps_targets),
        ) {
            let mut filtered_used = BTreeMap::new();
            for ((id, r), &full_mask) in &full_used {
                if target_live.get(&(*id, *r)).copied().unwrap_or(0) != 0 {
                    filtered_used.insert((*id, *r), full_mask);
                }
            }
            let ops = super::metadata::called_ops(&m);
            let pull_mode = super::initialize::pull_mode_elements(&m)?;
            let mut local_io = super::signature::Io::default();
            local_io.add_signature_handlers_with_used_components(
                entry,
                &ops,
                &pull_mode,
                Some(&filtered_used),
                false,
                shader.gs_locks != 0,
            )?;
            let (lane_idx, lane_cnt) = local_io.add_wave_inputs(&ops, shader.program_type);
            Some((local_io, lane_idx, lane_cnt))
        } else {
            None
        }
    } else {
        None
    };
    let (active_io, lane_index_arg, lane_count_arg) = pixel_pruned_io.as_ref().map_or(
        (&shader.io, shader.lane_index_arg, shader.lane_count_arg),
        |(local_io, lane_idx, lane_cnt)| (local_io, *lane_idx, *lane_cnt),
    );
    let mut desc = active_io.func_signature.clone();

    let replay = active_io.record(
        &mut desc,
        &Options {
            ia_layout,
            pixel: args.pixel,
            pull_mode_reg_mask: 0,
            skip_vertex_output: false,
            live_vertex_outputs,
        },
    )?;
    // As the DXBC pixel shader's compile.
    let sample_mask_out = (pixel && pso_sample_mask != u32::MAX)
        .then(|| desc.define_output(FunctionOutput::CoverageMask));
    // Vertex shaders: the IDs as the DXBC vertex shader's compile defines them.
    let ids = vertex.then(|| {
        (
            desc.define_input(FunctionInput::VertexId),
            desc.define_input(FunctionInput::BaseVertex),
            desc.define_input(FunctionInput::InstanceId),
            desc.define_input(FunctionInput::BaseInstance),
        )
    });
    let mut handles = Handles::default();
    let binding = setup_bindings(shader, &mut desc, &m, &mut handles, args)?;

    let (function, function_entry) = create_function(&m, &desc, name, false, &handles)?;
    let no_block = || invalid("a block of no function");
    let entry_bb = function.append_block(cx, c"entry").ok_or_else(no_block)?;
    let epilogue_bb = function
        .append_block(cx, c"epilogue")
        .ok_or_else(no_block)?;
    let b = Builder::new(cx);
    b.position_at_end(entry_bb);
    let types = AirTypes::new(tcx);
    let air = AirBuilder::new(&b, &m, &types, shader_flags).with_fragment(pixel);
    set_metal_version(&m, metal_version);

    let mut res = Resources::default();
    if let Some((vertex_idx, base_vertex_idx, instance_idx, base_instance_idx)) = ids {
        let param = |index| {
            function
                .param(tcx, index)
                .ok_or_else(|| invalid("a vertex input of no argument"))
        };
        let vertex_id_with_base = param(vertex_idx)?;
        let base_vertex_id = param(base_vertex_idx)?;
        let instance_id_with_base = param(instance_idx)?;
        let base_instance_id = param(base_instance_idx)?;
        res.vertex_id_with_base = Some(vertex_id_with_base);
        res.base_vertex_id = Some(base_vertex_id);
        res.instance_id_with_base = Some(instance_id_with_base);
        res.base_instance_id = Some(base_instance_id);
        res.vertex_id = Some(b.sub(vertex_id_with_base, base_vertex_id));
        res.instance_id = Some(b.sub(instance_id_with_base, base_instance_id));
    }
    if vertex || pixel {
        // The register files `loadInput`/`storeOutput` address (element row, column).
        let (inputs, outputs) = (active_io.max_input_register, active_io.max_output_register);
        setup_io_registers(&mut res, &types, &b, inputs.max(1), outputs.max(1));
        res.input_element_count = inputs;
        res.output_element_count = outputs;
    }
    replay.prologue(&air, function, &mut res)?;
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: binding.as_ref(),
        res: &res,
        types: &types,
        pso_sample_mask,
        shader_type: shader.program_type,
        metal_version,
        geometry: None,
    };
    let body = lower_body(
        (shader, None),
        &conv,
        &m,
        dxil_main,
        epilogue_bb,
        (Some(live_vertex_outputs), dead_ps_targets),
        (active_io, lane_index_arg, lane_count_arg),
    )?;
    b.br(body);

    b.position_at_end(epilogue_bb);
    let mut value = replay.epilogue(&air, &res, zero_return(cx, function), pso_sample_mask)?;
    if let Some(index) = sample_mask_out
        && res.coverage_mask_reg.is_none()
    {
        let v = value.ok_or_else(|| invalid("an output of a function that returns void"))?;
        value = Some(b.insert_value(v, air.get_int(pso_sample_mask), index));
    }
    value.map_or_else(|| b.ret_void(), |v| b.ret(v));

    let stage = if vertex {
        c"air.vertex"
    } else if pixel {
        c"air.fragment"
    } else {
        c"air.kernel"
    };
    add_entry(&m, stage, function_entry);
    finish(&m, &[dxil_main])?;
    Ok(m)
}

/// A geometry pipeline function with a DXIL body (`ConvertDXILGeometryPipeline`).
///
/// `object`: the vertex shader as the object function (`SM50CompileGeometryPipelineVertex`),
/// else the geometry shader as the mesh function (`…Geometry`), whose inputs are relinked to
/// the vertex shader's outputs by semantic (as the varyings between stages).
///
/// # Errors
///
/// `DXIL: a geometry pipeline needs a DXIL vertex and geometry shader`, then as [`convert`].
pub fn convert_geometry_pipeline<'cx>(
    object: bool,
    vertex: &Shader,
    geometry: &Shader,
    name: &[u8],
    cx: &'cx Context,
    args: &ArgChain<'_>,
) -> Result<Module<'cx>, Error> {
    let (Shader::Dxil(vs), Shader::Dxil(gs)) = (vertex, geometry) else {
        return Err(Error::new(
            b"DXIL: a geometry pipeline needs a DXIL vertex and geometry shader",
        ));
    };
    let (vs, gs) = (&vs.ir, &gs.ir);
    if vs.entry.kind != shader_kind::VERTEX || gs.entry.kind != shader_kind::GEOMETRY {
        return Err(Error::new(
            b"DXIL: a geometry pipeline needs a DXIL vertex and geometry shader",
        ));
    }
    let stage = if object { vs } else { gs };
    check_heap_flags(&stage.entry, args.root_signature)?;
    let (m, dxil_main) = load(stage, cx)?;
    let vertex_outputs = (!object).then_some(&vs.entry);
    let body = |conv: &Converter<'_, 'cx>, epilogue: Block<'cx>| {
        lower_body(
            (stage, vertex_outputs),
            conv,
            &m,
            dxil_main,
            epilogue,
            (None, 0),
            (&stage.io, stage.lane_index_arg, stage.lane_count_arg),
        )
    };
    if object {
        gs::convert_vertex(Stage::Dxil(vs), Stage::Dxil(gs), name, &m, args, body)?;
    } else {
        gs::convert_geometry(Stage::Dxil(gs), Stage::Dxil(vs), name, &m, args, body)?;
    }
    finish(&m, &[dxil_main])?;
    Ok(m)
}

/// Link DXIL vertex and hull shaders into a single AIR object function module.
///
/// # Errors
///
/// Returns stage-mismatch, bitcode parse/link, heap-flag, lowering, or verification errors.
pub fn convert_tessellation_hull<'cx>(
    vertex: &Shader,
    hull: &Shader,
    name: &[u8],
    cx: &'cx Context,
    args: &ArgChain<'_>,
) -> Result<Module<'cx>, Error> {
    let (Shader::Dxil(vs), Shader::Dxil(hs)) = (vertex, hull) else {
        return Err(Error::new(
            b"DXIL: a tessellation hull pipeline needs a DXIL vertex and hull shader",
        ));
    };
    let (vs, hs) = (&vs.ir, &hs.ir);
    if vs.entry.kind != shader_kind::VERTEX || hs.entry.kind != shader_kind::HULL {
        return Err(Error::new(
            b"DXIL: a tessellation hull pipeline needs a DXIL vertex and hull shader",
        ));
    }
    check_heap_flags(&vs.entry, args.root_signature2.or(args.root_signature))?;
    check_heap_flags(&hs.entry, args.root_signature)?;
    let (m, vs_entry) = load_as(vs, cx, b"dxil.vs.entry")?;

    let m_hs = module::parse(
        cx,
        &hs.bitcode,
        b"dxil_hs",
        b"DXIL: can't read the bitcode: ",
        module::Layout::Dxil,
    )?;
    let has_cp = !hs.entry.name.is_empty();
    if has_cp {
        rename_function(&m_hs, &hs.entry.name, b"dxil.hs.entry")?;
    }
    rename_function(&m_hs, &hs.entry.hs_patch_constant_name, b"dxil.hs.pcf")?;
    module::set_target_and_layout(&m_hs);
    erase_named_metadata(&m_hs, true);
    // SAFETY: both modules are live and of `cx`; linking takes ownership of `m_hs`.
    let link_failed = unsafe { sys::air_link_modules(m.raw(), m_hs.into_raw(), 0) } != 0;
    if let Some(error) = cx.take_error() {
        return Err(error);
    }
    if link_failed {
        return Err(Error::new(b"DXIL: failed to link hull shader module"));
    }

    let hs_cp_entry = if has_cp {
        // SAFETY: a live module; a NUL-terminated static name.
        let f = unsafe { sys::get_named_function(m.raw(), c"dxil.hs.entry".as_ptr()) };
        if f.is_null() {
            return Err(Error::new(b"DXIL: linked hull entry function missing"));
        }
        Some(f)
    } else {
        None
    };
    // SAFETY: a live module; a NUL-terminated static name.
    let hs_pcf_entry = unsafe { sys::get_named_function(m.raw(), c"dxil.hs.pcf".as_ptr()) };
    if hs_pcf_entry.is_null() {
        return Err(Error::new(
            b"DXIL: linked hull patch constant function missing",
        ));
    }

    let vertex_body = |conv: &Converter<'_, 'cx>, epilogue: Block<'cx>| {
        lower_body(
            (vs, None),
            conv,
            &m,
            vs_entry,
            epilogue,
            (None, 0),
            (&vs.io, vs.lane_index_arg, vs.lane_count_arg),
        )
    };
    let hull_body = |conv: &Converter<'_, 'cx>, epilogue: Block<'cx>| {
        lower_hull_body(vs, hs, conv, &m, (hs_cp_entry, hs_pcf_entry), epilogue)
    };
    ts::convert_hull(
        Stage::Dxil(vs),
        Stage::Dxil(hs),
        vertex_body,
        hull_body,
        name,
        &m,
        args,
    )?;
    if let Some(cp) = hs_cp_entry {
        finish(&m, &[vs_entry, cp, hs_pcf_entry])?;
    } else {
        finish(&m, &[vs_entry, hs_pcf_entry])?;
    }
    Ok(m)
}

/// Convert a DXIL domain shader fed by a DXIL hull shader into an AIR mesh function module.
///
/// # Errors
///
/// Returns stage-mismatch, bitcode parse, heap-flag, lowering, or verification errors.
pub fn convert_tessellation_domain<'cx>(
    domain: &Shader,
    hull: &Shader,
    name: &[u8],
    cx: &'cx Context,
    args: &ArgChain<'_>,
) -> Result<Module<'cx>, Error> {
    let (Shader::Dxil(ds), Shader::Dxil(hs)) = (domain, hull) else {
        return Err(Error::new(
            b"DXIL: a tessellation domain pipeline needs a DXIL domain and hull shader",
        ));
    };
    let (ds, hs) = (&ds.ir, &hs.ir);
    if ds.entry.kind != shader_kind::DOMAIN || hs.entry.kind != shader_kind::HULL {
        return Err(Error::new(
            b"DXIL: a tessellation domain pipeline needs a DXIL domain and hull shader",
        ));
    }
    check_heap_flags(&ds.entry, args.root_signature)?;
    let (m, dxil_main) = load(ds, cx)?;
    let body = |conv: &Converter<'_, 'cx>, epilogue: Block<'cx>| {
        lower_body(
            (ds, Some(&hs.entry)),
            conv,
            &m,
            dxil_main,
            epilogue,
            (None, 0),
            (&ds.io, ds.lane_index_arg, ds.lane_count_arg),
        )
    };
    ts::convert_domain(Stage::Dxil(ds), Stage::Dxil(hs), name, &m, args, body)?;
    finish(&m, &[dxil_main])?;
    Ok(m)
}

/// Lower optional hull control-point phase and patch-constant phase with guards and barriers.
fn lower_hull_body<'cx>(
    vs: &DxilShader,
    hs: &DxilShader,
    conv: &Converter<'_, 'cx>,
    m: &Module<'cx>,
    (cp_fn, pcf_fn): (Option<sys::ValueRef>, sys::ValueRef),
    epilogue: Block<'cx>,
) -> Result<Block<'cx>, Error> {
    let cx = m.cx();
    let caller_ip = conv
        .ir
        .insert_block()
        .ok_or_else(|| invalid("an unpositioned builder"))?;
    let no_block = || invalid("a block of no function");
    let thread_id = req(conv.res.thread_id_in_patch, "no thread id in patch")?;

    let pcf_start = conv
        .function
        .append_block(cx, c"hs_pcf_start")
        .ok_or_else(no_block)?;
    let pcf_end = conv
        .function
        .append_block(cx, c"hs_pcf_end")
        .ok_or_else(no_block)?;
    let pcf_entry = lower_body(
        (hs, Some(&vs.entry)),
        conv,
        m,
        pcf_fn,
        pcf_end,
        (None, 0),
        (&hs.io, hs.lane_index_arg, hs.lane_count_arg),
    )?;

    let cp_start = conv
        .function
        .append_block(cx, c"hs_cp_start")
        .ok_or_else(no_block)?;
    let cp_end = conv
        .function
        .append_block(cx, c"hs_cp_end")
        .ok_or_else(no_block)?;
    let cp_entry = if let Some(cp_fn) = cp_fn {
        lower_body(
            (hs, Some(&vs.entry)),
            conv,
            m,
            cp_fn,
            cp_end,
            (None, 0),
            (&hs.io, hs.lane_index_arg, hs.lane_count_arg),
        )?
    } else {
        let cp_copy = conv
            .function
            .append_block(cx, c"hs_cp_copy")
            .ok_or_else(no_block)?;
        conv.ir.position_at_end(cp_copy);
        copy_passthrough_control_points(vs, hs, conv, m, thread_id)?;
        conv.ir.br(cp_end);
        cp_copy
    };

    conv.ir.position_at_end(cp_start);
    let out_cp = conv.air.get_int(hs.decls.output_control_point_count);
    let active_cp = conv.ir.icmp(sys::INT_ULT, thread_id, out_cp);
    conv.ir.cond_br(active_cp, cp_entry, cp_end);

    conv.ir.position_at_end(cp_end);
    conv.air.create_barrier(MemFlags::THREADGROUP, false)?;
    conv.ir.br(pcf_start);

    conv.ir.position_at_end(pcf_start);
    let is_first = conv.ir.icmp(sys::INT_EQ, thread_id, conv.air.get_int(0));
    conv.ir.cond_br(is_first, pcf_entry, pcf_end);

    conv.ir.position_at_end(pcf_end);
    conv.air.create_barrier(MemFlags::THREADGROUP, false)?;
    conv.ir.br(epilogue);

    conv.ir.position_at_end(caller_ip);
    Ok(cp_start)
}

/// Copy VS control-point outputs into HS output layout by semantic for pass-through hull shaders.
fn copy_passthrough_control_points<'cx>(
    vs: &DxilShader,
    hs: &DxilShader,
    conv: &Converter<'_, 'cx>,
    m: &Module<'cx>,
    thread_id: Val<'cx>,
) -> Result<(), Error> {
    if hs.entry.outputs.is_empty() {
        return Ok(());
    }
    let tcx = m.cx().tcx();
    let in_file = req(conv.res.input.ptr_int4, "no hull input register file")?;
    let out_file = req(conv.res.output.ptr_int4, "no hull output register file")?;
    let in_ty = tcx
        .pointee(in_file.ty())
        .ok_or_else(|| invalid("a register file is not a pointer"))?;
    let out_ty = tcx
        .pointee(out_file.ty())
        .ok_or_else(|| invalid("a register file is not a pointer"))?;
    let zero = conv.air.get_int(0);
    for e in &hs.entry.outputs {
        if e.start_row < 0 || e.start_col < 0 {
            return Err(Error::new(
                &[
                    &b"DXIL: hull shader output "[..],
                    &e.name,
                    b" is not mapped",
                ]
                .concat(),
            ));
        }
        let (f, base_row) = match_semantic_element(e, &vs.entry.outputs).ok_or_else(|| {
            Error::new(
                &[
                    &b"DXIL: hull shader output "[..],
                    &e.name,
                    b" isn't a vertex shader output",
                ]
                .concat(),
            )
        })?;
        for r in 0..e.rows {
            let src_reg = conv.air.get_int(
                f.start_row
                    .cast_unsigned()
                    .wrapping_add(base_row)
                    .wrapping_add(r),
            );
            let dst_reg = conv
                .air
                .get_int(e.start_row.cast_unsigned().wrapping_add(r));
            for c in 0..e.cols {
                let src_col = conv
                    .air
                    .get_int(f.start_col.cast_unsigned().wrapping_add(c));
                let dst_col = conv
                    .air
                    .get_int(e.start_col.cast_unsigned().wrapping_add(c));
                let src_ptr = conv
                    .ir
                    .gep(in_ty, in_file, &[zero, thread_id, src_reg, src_col]);
                let dst_ptr = conv
                    .ir
                    .gep(out_ty, out_file, &[zero, thread_id, dst_reg, dst_col]);
                let word = conv.ir.load(conv.types.int, src_ptr);
                conv.ir.store(word, dst_ptr);
            }
        }
    }
    Ok(())
}

/// A DXIL stage's bindings: the chain's root signature's when it has one, else D3D11's tables.
///
/// `setup_binding_rootsig` or `setup_binding_table2` at their default slots; a DXIL shader has
/// no D3D11 argument table, so the latter defines nothing.
///
/// # Errors
///
/// An unreadable root signature and what the binding setup refuses.
pub fn setup_bindings<'s, 'cx>(
    shader: &'s DxilShader,
    desc: &mut airconv_ir::binding::FunctionSignatureDesc,
    m: &Module<'_>,
    handles: &mut Handles,
    args: &ArgChain<'_>,
) -> Result<Box<dyn BindingMap<'cx> + 's>, Error> {
    let info = &shader.info;
    Ok(match args.root_signature {
        Some(rootsig) => {
            // SAFETY: the chain's root signature (`SM50Compile`'s contract).
            let bytecode = unsafe { root_signature_bytes(rootsig) };
            Box::new(setup_binding_rootsig(
                info,
                desc,
                m,
                handles,
                shader.program_type,
                bytecode,
                (
                    SM50_BINDING_INDEX_ROOT_ARGUMENTS,
                    SM50_BINDING_INDEX_STATIC_SAMPLERS,
                ),
            )?)
        }
        None => Box::new(Sm50Bindings {
            constant_buffer_table_index: u32::MAX,
            binding_table_index: u32::MAX,
            constant_buffers: &info.cbuffer_map,
            samplers: &info.sampler_map,
            srvs: &info.srv_map,
            uavs: &info.uav_map,
        }),
    })
}

/// DXIL's float policy on every function `m` defines, their fast-math attributes dropped.
///
/// `StripFastMath`: run after airconv's Metal helpers (msad, sample positions) are linked,
/// which Metal compiled with fast math. `kind` is the DXIL stage.
pub fn strip_fast_math(m: &Module<'_>, kind: u32) {
    // SAFETY: a live module.
    let first = unsafe { sys::get_first_function(m.raw()) };
    for function in super::metadata::walk(first, |f| {
        // SAFETY: a function of the module.
        unsafe { sys::get_next_function(f) }
    }) {
        // SAFETY: a function of the module.
        if unsafe { sys::is_declaration(function) } != 0 {
            continue;
        }
        for attribute in FAST_MATH_ATTRIBUTES {
            // SAFETY: a function; the name holds its length.
            unsafe {
                sys::remove_string_attribute_at_index(
                    function,
                    FN,
                    attribute.as_ptr().cast(),
                    u32::try_from(attribute.len()).unwrap_or(0),
                );
            }
        }
        let strip_pre_raster = pre_raster(kind)
            && !(kind == shader_kind::VERTEX && crate::module::wave3_opt_enabled());
        // SAFETY: a defined function.
        let first_bb = unsafe { sys::get_first_basic_block(function) };
        for bb in walk_blocks(first_bb) {
            for_each_instruction(bb, |inst| strip_fast_math_of(inst, strip_pre_raster));
        }
    }
}

/// `MoveConstantsToConstantSpace`: DXIL's `static const` arrays into constant space.
///
/// DXIL keeps dynamically indexed `static const` arrays as address space 0 globals, which Metal
/// cannot link ("Undefined symbols"); they belong in constant space, as airconv's immediate
/// constant buffers. Mutable statics are not supported.
///
/// # Errors
///
/// `DXIL: static (non-const) global <name> not supported` (the name's bytes as they are, P15),
/// and the uses the move cannot follow.
fn move_constants_to_constant_space(m: &Module<'_>) -> Result<(), Error> {
    let cx = m.cx();
    // SAFETY: a live module.
    let mut global = unsafe { sys::get_first_global(m.raw()) };
    while !global.is_null() {
        let gv = global;
        // SAFETY: a global of the module.
        global = unsafe { sys::get_next_global(gv) };
        let space = addrspace_of(gv);
        let name = value_name(gv);
        if space != 0 || name.starts_with(b"llvm.") {
            continue;
        }
        // SAFETY: a global variable.
        let initializer = unsafe { sys::get_initializer(gv) };
        // SAFETY: as above.
        if unsafe { sys::is_global_constant(gv) } == 0 || initializer.is_null() {
            return Err(Error::new(
                &[
                    &b"DXIL: static (non-const) global "[..],
                    &name,
                    b" not supported",
                ]
                .concat(),
            ));
        }
        // SAFETY: a global variable of the module.
        let value_ty = unsafe { sys::global_get_value_type(gv) };
        // SAFETY: a type of this context.
        let ty = unsafe { cx.tcx().lift(value_ty) }
            .ok_or_else(|| Error::new(b"DXIL: a global of a type the translator does not make"))?;
        // `takeName`: the old global gives its name up first, so the new one has it exactly.
        // SAFETY: a global of the module; the empty name holds its length.
        unsafe { sys::set_value_name2(gv, c"".as_ptr(), 0) };
        let moved = m.add_global(&name, ty, CONSTANT)?.raw();
        // SAFETY: the global just made, and the old one's linkage and initializer, of one module.
        unsafe {
            sys::set_global_constant(moved, 1);
        }
        // SAFETY: a global of the module.
        let linkage = unsafe { sys::get_linkage(gv) };
        // SAFETY: the global just made.
        unsafe { sys::set_linkage(moved, linkage) };
        // SAFETY: as above.
        unsafe { sys::set_initializer(moved, initializer) };
        // SAFETY: a global of the module.
        let align = unsafe { sys::get_alignment(gv) };
        // SAFETY: the global just made; an alignment of 0 is none, as `MaybeAlign` takes it.
        unsafe { sys::set_alignment(moved, align) };
        retarget(cx, gv, moved)?;
        // SAFETY: a global nothing uses now.
        unsafe { sys::delete_global(gv) };
    }
    Ok(())
}

/// Find function `old_name` in `m`, rename it to `new_name`, and return its LLVM value ref.
fn rename_function(
    m: &Module<'_>,
    old_name: &[u8],
    new_name: &[u8],
) -> Result<sys::ValueRef, Error> {
    let entry_name = llvm::name(old_name)?;
    // SAFETY: a live module; a NUL-terminated name.
    let function = unsafe { sys::get_named_function(m.raw(), entry_name.as_ptr()) };
    if function.is_null() {
        return Err(Error::new(b"DXIL: entry function missing"));
    }
    // SAFETY: a function of the module; the name holds its length.
    unsafe { sys::set_value_name2(function, new_name.as_ptr().cast(), new_name.len()) };
    Ok(function)
}

/// The shader's module, set up for AIR, and its DXIL entry function, renamed to `renamed`.
fn load_as<'cx>(
    shader: &DxilShader,
    cx: &'cx Context,
    renamed: &[u8],
) -> Result<(Module<'cx>, sys::ValueRef), Error> {
    let m = module::parse(
        cx,
        &shader.bitcode,
        b"dxil",
        b"DXIL: can't read the bitcode: ",
        module::Layout::Dxil,
    )?;
    let dxil_main = rename_function(&m, &shader.entry.name, renamed)?;
    // Drop any pre-existing module flags before `module::set_up` adds AIR's flags once.
    // SAFETY: a live module; the name holds its length.
    unsafe {
        sys::air_erase_named_metadata(
            m.raw(),
            c"llvm.module.flags".as_ptr(),
            b"llvm.module.flags".len(),
        );
    }
    // The AIR triple, data layout, SDK version and module flags.
    module::set_up(&m);
    Ok((m, dxil_main))
}

/// The shader's module, set up for AIR, and its DXIL entry function, renamed (`Load`).
///
/// The caller may ask for the entry's own name (`main`), so it becomes `dxil.entry`.
fn load<'cx>(shader: &DxilShader, cx: &'cx Context) -> Result<(Module<'cx>, sys::ValueRef), Error> {
    load_as(shader, cx, b"dxil.entry")
}

/// A shader that indexes a descriptor heap needs its root signature to say so (`CheckHeapFlags`).
///
/// Only then do the heap bases follow its parameters in the root arguments (spec 3.4). The
/// view heap's flag is checked first.
fn check_heap_flags(
    entry: &EntryInfo,
    rootsig: Option<&Sm50ShaderRootSignatureData>,
) -> Result<(), Error> {
    let (mut views, mut samplers) = (false, false);
    for r in &entry.resources {
        if r.flags.contains(ResourceFlags::HEAP) {
            if r.cls == resource_class::SAMPLER {
                samplers = true;
            } else {
                views = true;
            }
        }
    }
    if !views && !samplers {
        return Ok(());
    }
    let Some(rootsig) = rootsig else {
        return Err(Error::new(
            b"DXIL: ResourceDescriptorHeap needs a root signature",
        ));
    };
    // SAFETY: the chain's root signature (`SM50Compile`'s contract).
    let flags = root_signature_flags(unsafe { root_signature_bytes(rootsig) });
    if views && flags & VIEW_HEAP_INDEXED == 0 {
        return Err(Error::new(
            b"DXIL: ResourceDescriptorHeap needs root signature flag CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED (0x400)",
        ));
    }
    if samplers && flags & SAMPLER_HEAP_INDEXED == 0 {
        return Err(Error::new(
            b"DXIL: SamplerDescriptorHeap needs root signature flag SAMPLER_HEAP_DIRECTLY_INDEXED (0x800)",
        ));
    }
    Ok(())
}

/// Computes `(ordered_blocks_rpo, idom)` over `blocks` rooted at `entry`.
///
/// Unreachable blocks are appended after the RPO sequence so every block in `blocks` is lowered.
fn compute_rpo_and_idom(
    blocks: &[sys::BasicBlockRef],
    entry: sys::BasicBlockRef,
) -> (
    Vec<sys::BasicBlockRef>,
    FxHashMap<sys::BasicBlockRef, sys::BasicBlockRef>,
) {
    let bb_to_idx: FxHashMap<sys::BasicBlockRef, usize> =
        blocks.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    let Some(&root_idx) = bb_to_idx.get(&entry) else {
        return (blocks.to_vec(), FxHashMap::default());
    };
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    for (u, &bb) in blocks.iter().enumerate() {
        // SAFETY: `bb` is a live basic block of the function.
        let term = unsafe { sys::get_basic_block_terminator(bb) };
        if term.is_null() {
            continue;
        }
        // SAFETY: `term` is a valid terminator instruction.
        let count = unsafe { sys::get_num_successors(term) };
        for s_i in 0..count {
            // SAFETY: `s_i < count`, the terminator's successor count.
            let succ_bb = unsafe { sys::get_successor(term, s_i) };
            if let Some(&v) = bb_to_idx.get(&succ_bb) {
                if let Some(list) = succs.get_mut(u) {
                    list.push(v);
                }
                if let Some(list) = preds.get_mut(v) {
                    list.push(u);
                }
            }
        }
    }

    let mut visited = vec![false; blocks.len()];
    if let Some(slot) = visited.get_mut(root_idx) {
        *slot = true;
    }
    let mut postorder = Vec::with_capacity(blocks.len());
    let mut stack = vec![(root_idx, 0usize)];
    while let Some((u, edge_idx)) = stack.last_mut() {
        let next_succ = succs.get(*u).and_then(|list| list.get(*edge_idx)).copied();
        if let Some(v) = next_succ {
            *edge_idx += 1;
            if visited.get(v).copied() == Some(false) {
                if let Some(slot) = visited.get_mut(v) {
                    *slot = true;
                }
                stack.push((v, 0));
            }
        } else {
            postorder.push(*u);
            stack.pop();
        }
    }
    postorder.reverse();
    let rpo_blocks = postorder;
    let rpo_len = rpo_blocks.len();
    let mut rpo_num = vec![usize::MAX; blocks.len()];
    for (rpo_i, &blk_idx) in rpo_blocks.iter().enumerate() {
        if let Some(slot) = rpo_num.get_mut(blk_idx) {
            *slot = rpo_i;
        }
    }

    let intersect = |doms: &[usize], mut b1: usize, mut b2: usize| -> usize {
        while b1 != b2 {
            while b1 > b2 {
                b1 = doms.get(b1).copied().unwrap_or(0);
            }
            while b2 > b1 {
                b2 = doms.get(b2).copied().unwrap_or(0);
            }
        }
        b1
    };

    let mut doms = vec![usize::MAX; rpo_len];
    if let Some(root_dom) = doms.get_mut(0) {
        *root_dom = 0;
    }
    let mut changed = true;
    while changed {
        changed = false;
        for rpo_i in 1..rpo_len {
            let Some(&blk_idx) = rpo_blocks.get(rpo_i) else {
                continue;
            };
            let Some(pred_list) = preds.get(blk_idx) else {
                continue;
            };
            let mut new_idom = usize::MAX;
            for &p_blk in pred_list {
                let p_rpo = rpo_num.get(p_blk).copied().unwrap_or(usize::MAX);
                if p_rpo < rpo_len && doms.get(p_rpo).copied() != Some(usize::MAX) {
                    new_idom = if new_idom == usize::MAX {
                        p_rpo
                    } else {
                        intersect(&doms, p_rpo, new_idom)
                    };
                }
            }
            if new_idom != usize::MAX && doms.get(rpo_i).copied() != Some(new_idom) {
                if let Some(slot) = doms.get_mut(rpo_i) {
                    *slot = new_idom;
                }
                changed = true;
            }
        }
    }

    let mut idom = FxHashMap::default();
    for rpo_i in 1..rpo_len {
        let parent_rpo = doms.get(rpo_i).copied().unwrap_or(usize::MAX);
        if parent_rpo < rpo_len
            && let Some(&child_blk) = rpo_blocks.get(rpo_i)
            && let Some(&parent_blk) = rpo_blocks.get(parent_rpo)
            && let Some(&child_bb) = blocks.get(child_blk)
            && let Some(&parent_bb) = blocks.get(parent_blk)
        {
            idom.insert(child_bb, parent_bb);
        }
    }

    let mut ordered = Vec::with_capacity(blocks.len());
    for &blk_idx in &rpo_blocks {
        if let Some(&bb) = blocks.get(blk_idx) {
            ordered.push(bb);
        }
    }
    for (blk_idx, &bb) in blocks.iter().enumerate() {
        if visited.get(blk_idx).copied() == Some(false) {
            ordered.push(bb);
        }
    }
    (ordered, idom)
}

/// The DXIL entry's blocks moved into the function being built, lowered (`LowerBody`).
///
/// They go to the end of the function, its returns become branches to `epilogue`, and every
/// `dx.op` call is lowered. Answers the block that enters the body. The builder's position is
/// kept (the caller branches to the body from where its prologue ended; the prologue may have
/// added blocks, e.g. vertex pulls).
fn lower_body<'cx>(
    (dxil, vertex_outputs): (&DxilShader, Option<&EntryInfo>),
    conv: &Converter<'_, 'cx>,
    m: &Module<'cx>,
    dxil_main: sys::ValueRef,
    epilogue: Block<'cx>,
    output_mask: (Option<[u32; 4]>, u8),
    io: (&super::signature::Io, u32, u32),
) -> Result<Block<'cx>, Error> {
    let (standalone_live_outputs, dead_ps_targets) = output_mask;
    let standalone_vertex = standalone_live_outputs.is_some();
    let live_vertex_outputs = standalone_live_outputs.unwrap_or([u32::MAX; 4]);
    let cx = m.cx();
    probe::apply(dxil, cx, dxil_main)?;
    let ip = conv
        .ir
        .insert_block()
        .ok_or_else(|| invalid("an unpositioned builder"))?;
    // SAFETY: the DXIL entry function, defined.
    let body = unsafe { sys::get_entry_basic_block(dxil_main) };
    // SAFETY: a block of this context.
    let body = unsafe { Block::new(body) };
    // SAFETY: as above.
    let blocks: Vec<_> = walk_blocks(unsafe { sys::get_first_basic_block(dxil_main) }).collect();
    let function = conv.function.val().raw();
    for &bb in &blocks {
        // SAFETY: the function being built has blocks (its entry at least).
        let last = unsafe { sys::get_last_basic_block(function) };
        // SAFETY: `bb` a block of the DXIL entry, moved after the function's last (`splice` of
        // the whole list, in order).
        unsafe { sys::move_basic_block_after(bb, last) };
    }
    let (ordered_blocks, idom) = compute_rpo_and_idom(&blocks, body.raw());
    // Collected first: lowering erases them.
    let mut calls = Vec::new();
    // 64-bit groupshared atomics (Task 14c).
    let mut gs64 = Vec::new();
    let wave3 = crate::module::wave3_opt_enabled();
    let position_slice = if wave3 && standalone_vertex && dxil.entry.kind == shader_kind::VERTEX {
        let pos_ids: FxHashSet<u32> = dxil
            .entry
            .outputs
            .iter()
            .filter(|e| e.kind == semantic_kind::POSITION)
            .map(|e| e.id)
            .collect();
        (!pos_ids.is_empty()).then(|| position_fast_math_slice(&blocks, &pos_ids))
    } else {
        None
    };
    let uav_fences = wave3.then(|| compute_uav_fences(&dxil.entry, &blocks));
    let pre_raster = pre_raster(dxil.entry.kind);
    let md_name = b"dx.precise";
    // SAFETY: `cx` is live; `md_name` holds its exact byte length.
    let precise_md_kind = unsafe {
        sys::get_md_kind_id_in_context(
            cx.raw(),
            md_name.as_ptr().cast(),
            u32::try_from(md_name.len()).unwrap_or(0),
        )
    };
    let allow_refactoring = (dxil.entry.shader_flags & SHADER_FLAG_DISABLE_MATH_REFACTORING) == 0;
    let lift = |raw| lift(cx, raw);
    for &bb in &ordered_blocks {
        // SAFETY: a block of the function being built.
        let ret = unsafe { sys::get_basic_block_terminator(bb) };
        // SAFETY: null checked first; else an instruction.
        if !ret.is_null() && !unsafe { sys::is_a_return_inst(ret) }.is_null() {
            // `BranchInst::Create(epilogue, ret)`: before the return, which then goes.
            let to_epilogue = Builder::new(cx);
            to_epilogue.position_before(lift(ret)?);
            to_epilogue.br(epilogue);
            // SAFETY: the block's return, replaced by the branch before it.
            unsafe { sys::instruction_erase_from_parent(ret) };
        }
        let mut scan = Ok(());
        for_each_instruction(bb, |inst| {
            let strip_pre_raster = position_slice
                .as_ref()
                .map_or(pre_raster, |slice| slice.contains(&inst));
            if wave3 {
                apply_dxil_fast_math_of(inst, strip_pre_raster, precise_md_kind, allow_refactoring);
            } else {
                strip_fast_math_of(inst, strip_pre_raster);
            }
            if scan.is_err() {
                return;
            }
            if super::metadata::is_call(inst) && op_code(inst) != u32::MAX {
                match lift(inst) {
                    Ok(call) => calls.push(call),
                    Err(e) => scan = Err(e),
                }
            }
            if is_groupshared64(inst) {
                match lift(inst) {
                    Ok(atomic) => gs64.push(atomic),
                    Err(e) => scan = Err(e),
                }
            }
        });
        scan?;
    }
    let caches = super::lower::LowerCaches {
        idom: core::cell::RefCell::new(idom),
        ..super::lower::LowerCaches::default()
    };
    let lowering = Lowering {
        conv,
        dxil,
        io: io.0,
        lane_index_arg: io.1,
        lane_count_arg: io.2,
        entry: &dxil.entry,
        vertex_outputs,
        uav_fences,
        position_slice,
        live_vertex_outputs,
        dead_ps_targets,
        caches,
    };
    for &call in &calls {
        // SAFETY: each call once; `calls` is not read after this loop.
        unsafe { lowering.lower(call) }?;
    }
    if dxil.gs_locks != 0 {
        let [x, y, z] = dxil.entry.numthreads;
        let group = x.wrapping_mul(y).wrapping_mul(z);
        let locks = zero_group_shared_locks(conv, m, body, dxil.gs_locks, group)?;
        for &inst in &gs64 {
            // SAFETY: each atomic once; `gs64` is not read after this loop.
            unsafe { lowering.group_shared64(inst, locks) }?;
        }
    }
    // SAFETY: the function being built; `calls`, which holds its handle-producing calls, is not
    // read again.
    unsafe { Lowering::cleanup(function) };
    conv.ir.position_at_end(ip);
    Ok(body)
}

/// The 64-bit groupshared atomics' lock array, zeroed at the body's start (Task 14c).
///
/// `ZeroGroupSharedLocks`: an `[n x i32] addrspace(3)` global, as TGSM is; thread i (its
/// flattened index in the group) clears slots i, i + group, ..., then one threadgroup barrier,
/// before any user code (the entry block is uniform).
fn zero_group_shared_locks<'cx>(
    conv: &Converter<'_, 'cx>,
    m: &Module<'cx>,
    body: Block<'cx>,
    n: u32,
    group: u32,
) -> Result<Val<'cx>, Error> {
    let cx = m.cx();
    let tcx = cx.tcx();
    let b = conv.ir;
    let i32_ty = tcx.int(32);
    let ty = tcx.array(i32_ty, n);
    let locks = m.add_global(b"gs_locks", ty, THREADGROUP)?;
    let raw = locks.raw();
    // SAFETY: the global just made.
    unsafe { sys::set_linkage(raw, sys::INTERNAL_LINKAGE) };
    // SAFETY: the global and an undef of its value type.
    unsafe { sys::set_initializer(raw, cx.undef(ty).raw()) };
    // SAFETY: the global just made.
    unsafe { sys::set_alignment(raw, 4) };
    // The body's code moves on; `body` stays the entry.
    // SAFETY: the body's entry block, which holds instructions.
    let first = unsafe { sys::get_first_instruction(body.raw()) };
    // SAFETY: as above; `first` is its first instruction.
    let rest = unsafe { sys::air_split_basic_block(body.raw(), first) };
    // SAFETY: the block the split made, of this context.
    let rest = unsafe { Block::new(rest) };
    // SAFETY: `body`'s terminator is the branch the split just made, held by nothing.
    unsafe { erase_terminator(body) };
    let looped = rest.insert_before(cx, c"");
    let after = rest.insert_before(cx, c"");
    let first = req(
        conv.res.thread_id_in_group_flat_arg,
        "no flattened thread id",
    )?;
    b.position_at_end(body);
    let int = |v| cx.const_int(i32_ty, v, false);
    b.cond_br(b.icmp(sys::INT_ULT, first, int(n.into())), looped, after);
    b.position_at_end(looped);
    let i = b.phi(i32_ty);
    b.add_incoming(i, first, body);
    let slot = b.inbounds_gep(ty, locks, &[int(0), i]);
    b.aligned_store(int(0), slot, 4);
    let next = b.add(i, int(group.into()));
    b.add_incoming(i, next, looped);
    b.cond_br(b.icmp(sys::INT_ULT, next, int(n.into())), looped, after);
    b.position_at_end(after);
    conv.air.create_barrier(MemFlags::THREADGROUP, false)?;
    b.br(rest);
    Ok(locks)
}

/// What is left of DXIL removed once the AIR function is built, and the module checked.
///
/// `Finish`: the emptied entries and the unused `dx.op` declarations go, `static const` arrays
/// move to constant space, DXIL's metadata and type names go, then the verifier.
fn finish(m: &Module<'_>, dxil_entries: &[sys::ValueRef]) -> Result<(), Error> {
    for &dxil_main in dxil_entries {
        if !dxil_main.is_null() {
            // SAFETY: the DXIL entry function, emptied of its blocks.
            unsafe { sys::delete_function(dxil_main) };
        }
    }
    // SAFETY: a live module.
    let mut function = unsafe { sys::get_first_function(m.raw()) };
    while !function.is_null() {
        let this = function;
        // SAFETY: a function of the module.
        function = unsafe { sys::get_next_function(this) };
        if value_name(this).starts_with(b"dx.op.") && !has_uses(this) {
            // SAFETY: a function nothing uses.
            unsafe { sys::delete_function(this) };
        }
    }
    move_constants_to_constant_space(m)?;
    strip_dxil(m);
    let mut message = core::ptr::null_mut();
    // SAFETY: a live module; the message is written once and disposed of below.
    let broken =
        unsafe { sys::verify_module(m.raw(), sys::RETURN_STATUS_ACTION, &raw mut message) } != 0;
    let text = if message.is_null() {
        Vec::new()
    } else {
        // SAFETY: the verifier's NUL-terminated message.
        let bytes = unsafe { core::ffi::CStr::from_ptr(message) }
            .to_bytes()
            .to_vec();
        // SAFETY: the verifier's message, freed once.
        unsafe { sys::dispose_message(message) };
        bytes
    };
    if let Some(error) = m.cx().take_error() {
        return Err(error);
    }
    if broken {
        return Err(Error::new(
            &[&b"DXIL: invalid module after lowering: "[..], &text].concat(),
        ));
    }
    Ok(())
}

/// Erase DXIL and identity named metadata from `m`.
///
/// When `erase_module_flags` is true (before linking a secondary DXIL module), `air.*` and
/// `llvm.module.flags` are also removed.
fn erase_named_metadata(m: &Module<'_>, erase_module_flags: bool) {
    let mut named = Vec::new();
    // SAFETY: a live module.
    let mut node = unsafe { sys::get_first_named_metadata(m.raw()) };
    while !node.is_null() {
        let mut len = 0;
        // SAFETY: a named metadata node of the module; `len` is writable.
        let name = unsafe { sys::get_named_metadata_name(node, &raw mut len) };
        let name = if name.is_null() {
            Vec::new()
        } else {
            // SAFETY: LLVM answers `len` bytes at `name`.
            unsafe { core::slice::from_raw_parts(name.cast::<u8>(), len) }.to_vec()
        };
        if name.starts_with(b"dx.")
            || name == b"llvm.ident"
            || (erase_module_flags && (name.starts_with(b"air.") || name == b"llvm.module.flags"))
        {
            named.push(name);
        }
        // SAFETY: as above.
        node = unsafe { sys::get_next_named_metadata(node) };
    }
    for name in named {
        // SAFETY: a live module; the name holds its length.
        unsafe {
            sys::air_erase_named_metadata(m.raw(), name.as_ptr().cast(), name.len());
        };
    }
}

/// What only DXIL tools read removed: named metadata, instruction metadata, DXIL's type names.
///
/// `StripDXIL`: the `dx.*` and `llvm.ident` named metadata, every attachment but the debug
/// location, and `dx.types.*` struct names, which become `dxil.*`.
fn strip_dxil(m: &Module<'_>) {
    erase_named_metadata(m, false);
    // SAFETY: a live module.
    let cx = unsafe { sys::get_module_context(m.raw()) };
    let name = b"invariant.load";
    // SAFETY: `cx` is live; `name` holds its length.
    let invariant_kind = unsafe {
        sys::get_md_kind_id_in_context(
            cx,
            name.as_ptr().cast(),
            u32::try_from(name.len()).unwrap_or(0),
        )
    };
    // SAFETY: a live module.
    let first = unsafe { sys::get_first_function(m.raw()) };
    for function in super::metadata::walk(first, |f| {
        // SAFETY: a function of the module.
        unsafe { sys::get_next_function(f) }
    }) {
        // SAFETY: a function of the module (none for a declaration).
        for bb in walk_blocks(unsafe { sys::get_first_basic_block(function) }) {
            for_each_instruction(bb, |inst| drop_metadata(inst, invariant_kind));
        }
    }
    rename_structs(m, b"dx.types.", b"dxil.");
}

/// Renames the identified structs of `m` named `from…` to `to…`: the rest of each name follows.
fn rename_structs(m: &Module<'_>, from: &[u8], to: &[u8]) {
    // SAFETY: a live module; with no capacity nothing is written.
    let count = unsafe { sys::air_get_identified_struct_types(m.raw(), core::ptr::null_mut(), 0) };
    let mut structs = vec![core::ptr::null_mut(); count];
    // SAFETY: a live module; `structs` holds `count` writable entries.
    unsafe { sys::air_get_identified_struct_types(m.raw(), structs.as_mut_ptr(), count) };
    for ty in structs {
        let mut len = 0;
        // SAFETY: an identified struct of the module; `len` is writable.
        let name = unsafe { sys::air_get_struct_name(ty, &raw mut len) };
        if name.is_null() {
            continue;
        }
        // SAFETY: the struct's name, `len` bytes (it may hold a NUL, as the reader allows).
        let name = unsafe { core::slice::from_raw_parts(name.cast::<u8>(), len) };
        if let Some(rest) = name.strip_prefix(from) {
            let renamed = [to, rest].concat();
            // SAFETY: the struct listed above; the name holds its length.
            unsafe { sys::air_struct_set_name(ty, renamed.as_ptr().cast(), renamed.len()) };
        }
    }
}

/// Every use of the pointer `from` pointed at `to`, the same object in another address space.
///
/// `Retarget`: GEPs, bitcasts and loads are rebuilt or repointed; constant expressions become
/// instructions first. The new GEPs and bitcasts are instructions, as the C++'s constructors
/// made them, never folded into constants (a builder would fold one of a global).
fn retarget(cx: &Context, from: sys::ValueRef, to: sys::ValueRef) -> Result<(), Error> {
    for_each_user(from, |user| {
        // SAFETY: a user of a value of the module.
        if unsafe { sys::is_a_constant_expr(user) }.is_null() {
            return Ok(());
        }
        for_each_user(user, |ce_user| {
            // SAFETY: as above.
            if unsafe { sys::is_a_instruction(ce_user) }.is_null() {
                return Err(Error::new(
                    b"DXIL: a static const array in a constant initializer",
                ));
            }
            // SAFETY: a constant expression and the instruction it is expanded before.
            let expanded = unsafe { sys::air_constant_expr_as_instruction(user, ce_user) };
            replace_uses_of_with(ce_user, user, expanded);
            Ok(())
        })?;
        // SAFETY: a constant expression nothing uses now.
        unsafe { sys::air_destroy_constant(user) };
        Ok(())
    })?;
    for_each_user(from, |user| {
        // SAFETY: a user of a value of the module (each check below likewise).
        let gep = !unsafe { sys::is_a_get_element_ptr_inst(user) }.is_null();
        // SAFETY: as above.
        let cast = !unsafe { sys::is_a_bit_cast_inst(user) }.is_null();
        // SAFETY: as above.
        let load = !unsafe { sys::is_a_load_inst(user) }.is_null();
        if gep {
            let moved = rebuilt(cx, user, to, |b, placeholder| {
                // SAFETY: a GEP instruction.
                let source = unsafe { sys::get_gep_source_element_type(user) };
                // SAFETY: as above: its operands after the pointer are its indices.
                let count = unsafe { sys::get_num_operands(user) };
                let mut indices: Vec<sys::ValueRef> = (1..u32::try_from(count).unwrap_or(0))
                    // SAFETY: as above.
                    .map(|i| unsafe { sys::get_operand(user, i) })
                    .collect();
                // SAFETY: a GEP; the builder is positioned before it.
                let inbounds = unsafe { sys::is_in_bounds(user) } != 0;
                let build = if inbounds {
                    sys::build_in_bounds_gep2
                } else {
                    sys::build_gep2
                };
                // SAFETY: the builder, the pointer and the indices are of one context;
                // `indices` holds its length.
                unsafe {
                    build(
                        b,
                        source,
                        placeholder,
                        indices.as_mut_ptr(),
                        u32::try_from(indices.len()).unwrap_or(0),
                        c"".as_ptr(),
                    )
                }
            })?;
            retarget(cx, user, moved)?;
            // SAFETY: a GEP nothing uses now.
            unsafe { sys::instruction_erase_from_parent(user) };
        } else if cast {
            // LLVM 23's BitcodeReader strips lifetime markers (`AutoUpgrade.cpp`), leaving any
            // `bitcast [N x T]* @gv.hca to i8*` that fed them as a dead `bitcast ptr @gv.hca to
            // ptr` instruction; any remaining pointer-to-pointer bitcast is a no-op on opaque
            // pointers.
            retarget(cx, user, to)?;
            // SAFETY: a bitcast nothing uses now.
            unsafe { sys::instruction_erase_from_parent(user) };
        } else if load {
            // SAFETY: a load, whose pointer is operand 0.
            unsafe { sys::set_operand(user, 0, to) };
        } else {
            return Err(Error::new(
                b"DXIL: a static const array used other than by loads",
            ));
        }
        Ok(())
    })
}

/// An instruction rebuilt before `old` over `to`, named as `old` (an instruction).
///
/// `build` makes it over a `freeze` of `to`, which no non-trivial instruction folds across, and
/// the operand is then set to `to` itself: the C++'s constructors never fold.
///
/// # Errors
///
/// If `build` folded to `placeholder` (for instance, a no-op bitcast on opaque pointers).
fn rebuilt(
    cx: &Context,
    old: sys::ValueRef,
    to: sys::ValueRef,
    build: impl FnOnce(sys::BuilderRef, sys::ValueRef) -> sys::ValueRef,
) -> Result<sys::ValueRef, Error> {
    let b = Builder::new(cx);
    // SAFETY: `old` is an instruction of the module, in a block.
    unsafe { sys::position_builder_before(b.raw(), old) };
    // SAFETY: the builder and `to` are of one context.
    let placeholder = unsafe { sys::build_freeze(b.raw(), to, c"".as_ptr()) };
    let moved = build(b.raw(), placeholder);
    if moved == placeholder {
        return Err(invalid("a rebuilt instruction folded to its placeholder"));
    }
    // SAFETY: the instruction just made, whose operand 0 is the placeholder, of `to`'s type.
    unsafe { sys::set_operand(moved, 0, to) };
    // SAFETY: the placeholder, unused now.
    unsafe { sys::instruction_erase_from_parent(placeholder) };
    let name = value_name(old);
    // SAFETY: an instruction; the name holds its length.
    unsafe { sys::set_value_name2(moved, name.as_ptr().cast(), name.len()) };
    Ok(moved)
}

/// `user.replaceUsesOfWith(from, to)`: every operand of `user` that is `from` becomes `to`.
fn replace_uses_of_with(user: sys::ValueRef, from: sys::ValueRef, to: sys::ValueRef) {
    // SAFETY: an instruction of the module.
    let count = unsafe { sys::get_num_operands(user) };
    for i in 0..u32::try_from(count).unwrap_or(0) {
        // SAFETY: as above, with more than `i` operands.
        if unsafe { sys::get_operand(user, i) } == from {
            // SAFETY: as above; `to` has `from`'s type.
            unsafe { sys::set_operand(user, i, to) };
        }
    }
}

/// Calls `f` with each user of `value`, the next use taken before (`make_early_inc_range`).
fn for_each_user(
    value: sys::ValueRef,
    mut f: impl FnMut(sys::ValueRef) -> Result<(), Error>,
) -> Result<(), Error> {
    // SAFETY: a live value.
    let mut next_use = unsafe { sys::get_first_use(value) };
    while !next_use.is_null() {
        // SAFETY: a use of the value.
        let user = unsafe { sys::get_user(next_use) };
        // SAFETY: as above.
        next_use = unsafe { sys::get_next_use(next_use) };
        f(user)?;
    }
    Ok(())
}

/// Calls `f` with each instruction of `bb`, in order.
fn for_each_instruction(bb: sys::BasicBlockRef, mut f: impl FnMut(sys::ValueRef)) {
    // SAFETY: a live block.
    let mut inst = unsafe { sys::get_first_instruction(bb) };
    while !inst.is_null() {
        f(inst);
        // SAFETY: an instruction of the block.
        inst = unsafe { sys::get_next_instruction(inst) };
    }
}

/// Every metadata attachment of `inst` but its debug location dropped.
///
/// `dropUnknownNonDebugMetadata`.
fn drop_metadata(inst: sys::ValueRef, invariant_kind: u32) {
    let mut count = 0;
    // SAFETY: an instruction; `count` is writable.
    let entries =
        unsafe { sys::instruction_get_all_metadata_other_than_debug_loc(inst, &raw mut count) };
    if entries.is_null() {
        return;
    }
    // Preserve `!invariant.load` on `addrspace(2)` loads (and bounded Wave 3 `addrspace(1)`
    // SRV loads) emitted by lowering/bindings.
    // SAFETY: `inst` is a live instruction in the module.
    let is_load = !unsafe { sys::is_a_load_inst(inst) }.is_null();
    let keep_invariant = if is_load {
        // SAFETY: `inst` is a load instruction whose operand 0 is its pointer.
        let ptr = unsafe { sys::get_operand(inst, 0) };
        // SAFETY: `ptr` is a live value of this context.
        let ptr_ty = unsafe { sys::type_of(ptr) };
        // SAFETY: `ptr_ty` is a pointer type of this context.
        let space = unsafe { sys::get_pointer_address_space(ptr_ty) };
        space == 2 || (crate::module::wave3_opt_enabled() && space == 1)
    } else {
        false
    };
    let kinds: Vec<u32> = (0..u32::try_from(count).unwrap_or(0))
        // SAFETY: `count` entries.
        .map(|i| unsafe { sys::value_metadata_entries_get_kind(entries, i) })
        .collect();
    // SAFETY: the entries, freed once.
    unsafe { sys::dispose_value_metadata_entries(entries) };
    for kind in kinds {
        if keep_invariant && kind == invariant_kind {
            continue;
        }
        // SAFETY: an instruction and one of its attachment kinds; null removes it.
        unsafe { sys::set_metadata(inst, kind, core::ptr::null_mut()) };
    }
}

/// A 64-bit `atomicrmw` or `cmpxchg` on threadgroup memory.
fn is_groupshared64(inst: sys::ValueRef) -> bool {
    // SAFETY: an instruction of the module.
    let rmw = !unsafe { sys::is_a_atomic_rmw_inst(inst) }.is_null();
    // SAFETY: as above.
    let cx = !unsafe { sys::is_a_atomic_cmp_xchg_inst(inst) }.is_null();
    if !rmw && !cx {
        return false;
    }
    // The value is operand 1 of an atomicrmw, the new value operand 2 of a cmpxchg.
    let value = if rmw { 1 } else { 2 };
    // SAFETY: an atomic's pointer operand.
    let ptr = unsafe { sys::get_operand(inst, 0) };
    // SAFETY: an atomic's value operand.
    let operand = unsafe { sys::get_operand(inst, value) };
    // SAFETY: a value of the module.
    let ty = unsafe { sys::type_of(operand) };
    // SAFETY: a type of the module's context.
    let integer = unsafe { sys::get_type_kind(ty) } == sys::INTEGER_TYPE_KIND;
    // SAFETY: an integer type.
    addrspace_of(ptr) == THREADGROUP && integer && unsafe { sys::get_int_type_width(ty) } == 64
}

/// Whether a stage runs before the rasterizer (`PreRaster`).
///
/// DXC marks most float math `fast`. D3D keeps NaN and infinity, so no stage assumes them
/// away, and compares keep no fast flag at all (Metal's compiler treats any as leave to ignore
/// NaN). As airconv's DXBC path, pre-raster stages neither reassociate, fuse nor use
/// reciprocals, so a depth prepass and a base pass compute the same positions. A non-precise
/// `FMad` still becomes `air.fma` there: an explicit fma is the same in every shader the same
/// DXIL is lowered into.
pub(super) const fn pre_raster(kind: u32) -> bool {
    matches!(
        kind,
        shader_kind::VERTEX | shader_kind::GEOMETRY | shader_kind::HULL | shader_kind::DOMAIN
    )
}

/// DXIL `ShaderFlags` bit 1 (`DisableMathRefactoring`).
const SHADER_FLAG_DISABLE_MATH_REFACTORING: u64 = 0x2;

/// One instruction's fast-math flags under Wave 3 DXIL's float policy.
fn apply_dxil_fast_math_of(
    inst: sys::ValueRef,
    pre_raster: bool,
    precise_md_kind: u32,
    allow_refactoring: bool,
) {
    // SAFETY: an instruction of the module.
    if !unsafe { sys::is_af_cmp_inst(inst) }.is_null() {
        // SAFETY: a compare, which carries fast-math flags.
        unsafe { sys::air_copy_fast_math_flags(inst, FastMath::NONE.bits()) };
        return;
    }
    // SAFETY: an instruction of the module.
    if unsafe { sys::can_value_use_fast_math_flags(inst) } == 0 {
        return;
    }
    // SAFETY: `inst` is a live instruction of the module.
    let has_md = unsafe { sys::has_metadata(inst) } != 0;
    let is_precise = has_md && {
        // SAFETY: `inst` is a live instruction and `precise_md_kind` is from its context.
        !unsafe { sys::get_metadata(inst, precise_md_kind) }.is_null()
    };
    if !allow_refactoring || is_precise {
        // SAFETY: `inst` supports fast-math flags.
        unsafe { sys::air_copy_fast_math_flags(inst, FastMath::NONE.bits()) };
        return;
    }
    // SAFETY: `inst` is a live instruction of the module.
    let opcode = unsafe { sys::get_instruction_opcode(inst) };
    if matches!(
        opcode,
        sys::F_ADD | sys::F_SUB | sys::F_MUL | sys::F_DIV | sys::F_REM | sys::F_NEG
    ) {
        // SAFETY: `inst` is a live instruction of the module.
        let ty = unsafe { sys::type_of(inst) };
        // SAFETY: `ty` is a live type in the module's context.
        let kind = unsafe { sys::get_type_kind(ty) };
        let elem_kind = if kind == sys::VECTOR_TYPE_KIND {
            // SAFETY: `ty` is a vector type.
            let elem_ty = unsafe { sys::get_element_type(ty) };
            // SAFETY: `elem_ty` is a live type in the module's context.
            unsafe { sys::get_type_kind(elem_ty) }
        } else {
            kind
        };
        if elem_kind == sys::FLOAT_TYPE_KIND || elem_kind == sys::HALF_TYPE_KIND {
            let mut flags = FastMath::NO_SIGNED_ZEROS.with(FastMath::APPROX_FUNC);
            if !pre_raster {
                flags = flags
                    .with(FastMath::ALLOW_REASSOC)
                    .with(FastMath::ALLOW_RECIPROCAL)
                    .with(FastMath::ALLOW_CONTRACT);
            }
            // SAFETY: `inst` supports fast-math flags.
            unsafe { sys::air_copy_fast_math_flags(inst, flags.bits()) };
            return;
        }
    }
    strip_fast_math_of(inst, pre_raster);
}

/// One instruction's fast-math flags under DXIL's float policy (`StripFastMath`).
fn strip_fast_math_of(inst: sys::ValueRef, pre_raster: bool) {
    // SAFETY: an instruction of the module.
    if !unsafe { sys::is_af_cmp_inst(inst) }.is_null() {
        // SAFETY: a compare, which carries fast-math flags.
        unsafe { sys::air_copy_fast_math_flags(inst, FastMath::NONE.bits()) };
        return;
    }
    // SAFETY: an instruction of the module.
    if unsafe { sys::can_value_use_fast_math_flags(inst) } == 0 {
        return;
    }
    // SAFETY: a floating-point operation.
    let flags = unsafe { sys::get_fast_math_flags(inst) };
    let mut dropped = FastMath::NO_NANS.with(FastMath::NO_INFS);
    if pre_raster {
        dropped = dropped
            .with(FastMath::ALLOW_REASSOC)
            .with(FastMath::ALLOW_CONTRACT)
            .with(FastMath::ALLOW_RECIPROCAL);
    }
    let kept = flags & !dropped.bits();
    // SAFETY: as above.
    unsafe { sys::air_copy_fast_math_flags(inst, kept) };
}

fn strip_pointer_casts(mut ptr: sys::ValueRef) -> sys::ValueRef {
    for _ in 0..32 {
        // SAFETY: `ptr` is a live LLVM value of the module.
        let is_gep = !unsafe { sys::is_a_get_element_ptr_inst(ptr) }.is_null();
        // SAFETY: `ptr` is a live LLVM value of the module.
        let is_bc = !unsafe { sys::is_a_bit_cast_inst(ptr) }.is_null();
        if is_gep || is_bc {
            // SAFETY: GEP and BitCast both hold their base pointer in operand 0.
            ptr = unsafe { sys::get_operand(ptr, 0) };
        } else {
            break;
        }
    }
    ptr
}

fn bit_set(row: &mut [u64], bit: usize) {
    if let Some(word) = row.get_mut(bit / 64) {
        *word |= 1_u64 << (bit % 64);
    }
}

fn bit_has(row: &[u64], bit: usize) -> bool {
    row.get(bit / 64)
        .is_some_and(|w| (*w & (1_u64 << (bit % 64))) != 0)
}

fn compute_control_dependence(
    blocks: &[sys::BasicBlockRef],
    block_idx: &FxHashMap<sys::BasicBlockRef, usize>,
) -> (Vec<Vec<usize>>, Vec<Vec<usize>>) {
    let n = blocks.len();
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut exit_blocks = Vec::new();
    for (i, &bb) in blocks.iter().enumerate() {
        // SAFETY: `bb` is a live basic block of the function.
        let term = unsafe { sys::get_basic_block_terminator(bb) };
        if term.is_null() {
            exit_blocks.push(i);
            continue;
        }
        // SAFETY: `term` is a terminator instruction.
        let count = unsafe { sys::get_num_successors(term) };
        if count == 0 {
            exit_blocks.push(i);
            continue;
        }
        for k in 0..count {
            // SAFETY: `k < count`.
            let s_bb = unsafe { sys::get_successor(term, k) };
            if let Some(&s_idx) = block_idx.get(&s_bb) {
                if let Some(row) = succs.get_mut(i)
                    && !row.contains(&s_idx)
                {
                    row.push(s_idx);
                }
                if let Some(row) = preds.get_mut(s_idx)
                    && !row.contains(&i)
                {
                    row.push(i);
                }
            }
        }
    }

    let mut can_reach_exit = vec![false; n];
    let mut exit_queue = std::collections::VecDeque::new();
    for &eb in &exit_blocks {
        if let Some(flag) = can_reach_exit.get_mut(eb) {
            *flag = true;
            exit_queue.push_back(eb);
        }
    }
    while let Some(cur) = exit_queue.pop_front() {
        if let Some(cur_preds) = preds.get(cur) {
            for &p in cur_preds {
                if let Some(flag) = can_reach_exit.get_mut(p)
                    && !*flag
                {
                    *flag = true;
                    exit_queue.push_back(p);
                }
            }
        }
    }

    // Post-dominator bitsets over 0..=n where bit `n` is the virtual EXIT node.
    let words = (n + 1).div_ceil(64);
    let mut postdom: Vec<Vec<u64>> = vec![vec![0_u64; words]; n + 1];
    if let Some(exit_row) = postdom.get_mut(n) {
        bit_set(exit_row, n);
    }
    for (b, &reaches) in can_reach_exit.iter().enumerate() {
        if let Some(row) = postdom.get_mut(b) {
            if reaches {
                row.fill(u64::MAX);
                let rem = (n + 1) % 64;
                if rem != 0
                    && let Some(last) = row.last_mut()
                {
                    *last &= (1_u64 << rem) - 1;
                }
            } else {
                bit_set(row, b);
            }
        }
    }
    let mut tmp = vec![0_u64; words];
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..n).rev() {
            if !can_reach_exit.get(b).copied().unwrap_or(false) {
                continue;
            }
            let exit_succs: Vec<usize> = succs.get(b).map_or_default(|s_list| {
                s_list
                    .iter()
                    .copied()
                    .filter(|&s| can_reach_exit.get(s).copied().unwrap_or(false))
                    .collect()
            });
            if let Some(&first) = exit_succs.first() {
                if let Some(first_row) = postdom.get(first) {
                    tmp.copy_from_slice(first_row);
                }
                for &s in exit_succs.iter().skip(1) {
                    if let Some(s_row) = postdom.get(s) {
                        for (t, &w) in tmp.iter_mut().zip(s_row) {
                            *t &= w;
                        }
                    }
                }
            } else if let Some(exit_row) = postdom.get(n) {
                tmp.copy_from_slice(exit_row);
            }
            bit_set(&mut tmp, b);
            if let Some(dst) = postdom.get_mut(b)
                && *dst != tmp
            {
                dst.copy_from_slice(&tmp);
                changed = true;
            }
        }
    }

    let pdom_size: Vec<u32> = (0..n)
        .map(|b| {
            postdom
                .get(b)
                .map_or(0, |row| row.iter().map(|w| w.count_ones()).sum())
        })
        .collect();
    let ipdom: Vec<Option<usize>> = (0..n)
        .map(|b| {
            if !can_reach_exit.get(b).copied().unwrap_or(false) {
                return None;
            }
            let row = postdom.get(b)?;
            (0..n)
                .filter(|&d| d != b && bit_has(row, d))
                .max_by_key(|&d| pdom_size.get(d).copied().unwrap_or(0))
        })
        .collect();

    let mut cd_parents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (x, x_succs) in succs.iter().enumerate() {
        if x_succs.len() <= 1 {
            continue;
        }
        let x_ipdom = ipdom.get(x).copied().flatten();
        for &s in x_succs {
            if !can_reach_exit.get(s).copied().unwrap_or(false) {
                let mut seen = FxHashSet::default();
                let mut queue = std::collections::VecDeque::new();
                if seen.insert(s) {
                    queue.push_back(s);
                }
                while let Some(cur) = queue.pop_front() {
                    if let Some(parents) = cd_parents.get_mut(cur)
                        && !parents.contains(&x)
                    {
                        parents.push(x);
                    }
                    if let Some(cur_succs) = succs.get(cur) {
                        for &next in cur_succs {
                            if !can_reach_exit.get(next).copied().unwrap_or(false)
                                && seen.insert(next)
                            {
                                queue.push_back(next);
                            }
                        }
                    }
                }
                continue;
            }
            let mut visited = FxHashSet::default();
            let mut runner = Some(s);
            while let Some(r) = runner {
                if Some(r) == x_ipdom || !visited.insert(r) {
                    break;
                }
                if let Some(parents) = cd_parents.get_mut(r)
                    && !parents.contains(&x)
                {
                    parents.push(x);
                }
                runner = ipdom.get(r).copied().flatten();
            }
        }
    }

    (succs, cd_parents)
}

/// Generic backward dependency slice over `blocks` seeded by `seed_inst`.
///
/// Traces value operands, `phi` incoming values and control-dependent branch terminators, and
/// `store`s feeding local `alloca`s. Returns `None` if `seed_inst` aborts conservatively.
fn backward_slice(
    blocks: &[sys::BasicBlockRef],
    mut seed_inst: impl FnMut(sys::ValueRef) -> Option<bool>,
) -> Option<FxHashSet<sys::ValueRef>> {
    let mut slice = FxHashSet::default();
    if blocks.is_empty() {
        return Some(slice);
    }

    let n = blocks.len();
    let mut block_idx = FxHashMap::default();
    for (i, &bb) in blocks.iter().enumerate() {
        block_idx.insert(bb, i);
    }

    let (succs, cd_parents) = compute_control_dependence(blocks, &block_idx);

    let mut alloca_stores: FxHashMap<sys::ValueRef, Vec<sys::ValueRef>> = FxHashMap::default();
    let mut worklist: Vec<sys::ValueRef> = Vec::new();
    let mut seeded_blocks = vec![false; n];
    let push_inst =
        |inst: sys::ValueRef, slice: &mut FxHashSet<sys::ValueRef>, wl: &mut Vec<sys::ValueRef>| {
            if inst.is_null() {
                return;
            }
            // SAFETY: `inst` is a live LLVM value of the module.
            let is_inst = !unsafe { sys::is_a_instruction(inst) }.is_null();
            if is_inst && slice.insert(inst) {
                wl.push(inst);
            }
        };
    let push_block_cd = |bb_i: usize,
                         seeded: &mut [bool],
                         slice: &mut FxHashSet<sys::ValueRef>,
                         wl: &mut Vec<sys::ValueRef>| {
        let Some(flag) = seeded.get_mut(bb_i) else {
            return;
        };
        if *flag {
            return;
        }
        *flag = true;
        let mut stack = vec![bb_i];
        while let Some(cur) = stack.pop() {
            let Some(parents) = cd_parents.get(cur) else {
                continue;
            };
            for &parent in parents {
                if let Some(&parent_bb) = blocks.get(parent) {
                    // SAFETY: `parent_bb` is a live basic block.
                    let term = unsafe { sys::get_basic_block_terminator(parent_bb) };
                    push_inst(term, slice, wl);
                }
                if let Some(parent_seeded) = seeded.get_mut(parent)
                    && !*parent_seeded
                {
                    *parent_seeded = true;
                    stack.push(parent);
                }
            }
        }
    };

    let mut aborted = false;
    for (bb_i, &bb) in blocks.iter().enumerate() {
        for_each_instruction(bb, |inst| {
            if aborted {
                return;
            }
            // SAFETY: `inst` is a live instruction of `bb`.
            if !unsafe { sys::is_a_store_inst(inst) }.is_null() {
                // SAFETY: StoreInst operand 1 is the destination pointer.
                let ptr = unsafe { sys::get_operand(inst, 1) };
                let base = strip_pointer_casts(ptr);
                // SAFETY: `base` is a live value of the module.
                if !unsafe { sys::is_a_alloca_inst(base) }.is_null() {
                    alloca_stores.entry(base).or_default().push(inst);
                }
            }
            match seed_inst(inst) {
                Some(true) => {
                    push_inst(inst, &mut slice, &mut worklist);
                    push_block_cd(bb_i, &mut seeded_blocks, &mut slice, &mut worklist);
                }
                Some(false) => {}
                None => aborted = true,
            }
        });
        if aborted {
            return None;
        }
    }

    while let Some(inst) = worklist.pop() {
        // SAFETY: `inst` is a live instruction of the module.
        if !unsafe { sys::is_a_load_inst(inst) }.is_null() {
            // SAFETY: LoadInst operand 0 is the source pointer.
            let base = strip_pointer_casts(unsafe { sys::get_operand(inst, 0) });
            if let Some(stores) = alloca_stores.get(&base) {
                for &st in stores {
                    push_inst(st, &mut slice, &mut worklist);
                    // SAFETY: `st` is an instruction inside one of `blocks`.
                    let st_bb = unsafe { sys::get_instruction_parent(st) };
                    if let Some(&st_idx) = block_idx.get(&st_bb) {
                        push_block_cd(st_idx, &mut seeded_blocks, &mut slice, &mut worklist);
                    }
                }
            }
        }
        // SAFETY: `inst` is a live instruction of the module.
        if !unsafe { sys::is_aphi_node(inst) }.is_null() {
            // SAFETY: `inst` is a PHINode.
            let incoming = unsafe { sys::count_incoming(inst) };
            for i in 0..incoming {
                // SAFETY: `i < incoming`.
                let val = unsafe { sys::get_incoming_value(inst, i) };
                push_inst(val, &mut slice, &mut worklist);
                // SAFETY: `i < incoming`.
                let inc_bb = unsafe { sys::get_incoming_block(inst, i) };
                if let Some(&inc_idx) = block_idx.get(&inc_bb) {
                    if succs.get(inc_idx).is_some_and(|s| s.len() > 1) {
                        // SAFETY: `inc_bb` is a live basic block.
                        let term = unsafe { sys::get_basic_block_terminator(inc_bb) };
                        push_inst(term, &mut slice, &mut worklist);
                    }
                    push_block_cd(inc_idx, &mut seeded_blocks, &mut slice, &mut worklist);
                }
            }
        }
        // SAFETY: `inst` is an instruction of the module.
        let num_ops = unsafe { sys::get_num_operands(inst) };
        for i in 0..u32::try_from(num_ops).unwrap_or(0) {
            // SAFETY: `i < num_ops`.
            let op = unsafe { sys::get_operand(inst, i) };
            push_inst(op, &mut slice, &mut worklist);
        }
    }

    Some(slice)
}

/// Backward dependency slice of `SV_Position` `dx.op.storeOutput` calls in `blocks`.
///
/// Includes value operands, `phi` incoming values and control-dependent branch terminators, and
/// `store`s feeding local `alloca`s.
#[must_use]
fn position_fast_math_slice(
    blocks: &[sys::BasicBlockRef],
    pos_output_ids: &FxHashSet<u32>,
) -> FxHashSet<sys::ValueRef> {
    if blocks.is_empty() || pos_output_ids.is_empty() {
        return FxHashSet::default();
    }
    backward_slice(blocks, |inst| {
        Some(
            is_call(inst)
                && op_code(inst) == op::STORE_OUTPUT
                && pos_output_ids.contains(&const_u32(raw_arg(inst, 1), u32::MAX)),
        )
    })
    .unwrap_or_default()
}

/// Live pixel input components `(id, row) -> component_mask` required by surviving effects.
///
/// Returns `None` if an unresolvable `dx.op` call forces conservative all-live retention.
pub(super) fn live_pixel_input_components_for_targets(
    entry: &EntryInfo,
    m: &Module<'_>,
    dead_ps_targets: u8,
) -> Option<BTreeMap<(u32, u32), u8>> {
    let entry_fn = llvm::name(&entry.name).ok().and_then(|name| {
        // SAFETY: `m` is a live module; `name` is NUL-terminated.
        let f = unsafe { sys::get_named_function(m.raw(), name.as_ptr()) };
        (!f.is_null()).then_some(f)
    })?;
    live_pixel_input_components_for_fn(entry, entry_fn, dead_ps_targets)
}

/// Live pixel input components for `entry_fn`, ignoring stores to targets in `dead_ps_targets`.
fn live_pixel_input_components_for_fn(
    entry: &EntryInfo,
    entry_fn: sys::ValueRef,
    dead_ps_targets: u8,
) -> Option<BTreeMap<(u32, u32), u8>> {
    // SAFETY: `entry_fn` is a live function value in the module.
    let first_bb = unsafe { sys::get_first_basic_block(entry_fn) };
    if first_bb.is_null() {
        return None;
    }
    let blocks: Vec<_> = walk_blocks(first_bb).collect();
    let is_live_target = |t: u32| t >= 8 || (dead_ps_targets & (1u8 << t)) == 0;
    let slice = backward_slice(&blocks, |inst| {
        if is_call(inst) {
            return match op_code(inst) {
                op::STORE_OUTPUT => {
                    let id = const_u32(raw_arg(inst, 1), u32::MAX);
                    let e = entry.outputs.iter().find(|e| e.id == id)?;
                    if e.kind != semantic_kind::TARGET {
                        return Some(true);
                    }
                    let row = const_u32(raw_arg(inst, 2), u32::MAX);
                    let target_for = |r: u32| {
                        e.semantic_indices
                            .get(r as usize)
                            .copied()
                            .unwrap_or_else(|| e.start_row.cast_unsigned().wrapping_add(r))
                    };
                    let live = if row < e.rows {
                        is_live_target(target_for(row))
                    } else {
                        (0..e.rows).any(|r| is_live_target(target_for(r)))
                    };
                    Some(live)
                }
                op::DISCARD => Some(const_u32(raw_arg(inst, 1), u32::MAX) != 0),
                op::TEXTURE_STORE
                | op::BUFFER_STORE
                | op::RAW_BUFFER_STORE
                | op::BUFFER_UPDATE_COUNTER
                | op::ATOMIC_BIN_OP
                | op::ATOMIC_COMPARE_EXCHANGE
                | op::BARRIER
                | op::BARRIER_BY_MEMORY_TYPE
                | op::BARRIER_BY_MEMORY_HANDLE
                | op::BARRIER_BY_NODE_RECORD_HANDLE => Some(true),
                _ => Some(false),
            };
        }
        // SAFETY: `inst` is a live instruction of `entry_fn`.
        if !unsafe { sys::is_a_store_inst(inst) }.is_null() {
            // SAFETY: StoreInst operand 1 is the destination pointer.
            let ptr = unsafe { sys::get_operand(inst, 1) };
            return Some(addrspace_of(ptr) != 0);
        }
        // SAFETY: `inst` is a live instruction of `entry_fn`.
        let is_rmw = !unsafe { sys::is_a_atomic_rmw_inst(inst) }.is_null();
        // SAFETY: `inst` is a live instruction of `entry_fn`.
        let is_cx = !unsafe { sys::is_a_atomic_cmp_xchg_inst(inst) }.is_null();
        if is_rmw || is_cx {
            // SAFETY: AtomicRMWInst and AtomicCmpXchgInst hold the pointer in operand 0.
            let ptr = unsafe { sys::get_operand(inst, 0) };
            return Some(addrspace_of(ptr) != 0);
        }
        Some(false)
    })?;

    let mut used: BTreeMap<(u32, u32), u8> = BTreeMap::new();
    for &inst in &slice {
        if !is_call(inst) {
            continue;
        }
        if !matches!(
            op_code(inst),
            op::LOAD_INPUT | op::EVAL_SNAPPED | op::EVAL_SAMPLE_INDEX | op::EVAL_CENTROID | 137
        ) {
            continue;
        }
        let id = const_u32(raw_arg(inst, 1), u32::MAX);
        if id == u32::MAX {
            return None;
        }
        let e = entry.inputs.iter().find(|e| e.id == id)?;
        let row_arg = const_u32(raw_arg(inst, 2), u32::MAX);
        let col_arg = const_u32(raw_arg(inst, 3), u32::MAX);
        let full_cols = if e.cols >= 4 {
            0xf_u8
        } else {
            (1_u8 << e.cols).wrapping_sub(1)
        };
        let comp_bit = if col_arg < e.cols {
            1_u8 << col_arg
        } else {
            full_cols
        };
        if row_arg < e.rows {
            *used.entry((id, row_arg)).or_default() |= comp_bit;
        } else {
            for r in 0..e.rows {
                *used.entry((id, r)).or_default() |= comp_bit;
            }
        }
    }
    Some(used)
}

/// The address space of the pointer value `v`.
fn addrspace_of(v: sys::ValueRef) -> u32 {
    // SAFETY: a value of the module.
    let ty = unsafe { sys::type_of(v) };
    // SAFETY: a pointer type.
    unsafe { sys::get_pointer_address_space(ty) }
}

#[cfg(test)]
mod tests;
