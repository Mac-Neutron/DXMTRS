//! DXIL Initialize: the module parsed, its entry, resources and signature handlers read.
//!
//! Ported from `A/dxil/dxil_initialize.cpp` (`InitializeDXIL`). The bitcode is parsed into its
//! own context with typed pointers (through the fork's `parseBitcodeFile`, so a bad module
//! answers the C++'s `DXIL: can't read the bitcode: …`), read, and dropped; the shader keeps the
//! bitcode, which every compile parses again in its own context. The refusals come in the C++'s
//! order.

use core::ffi::c_ulonglong;
use std::collections::{BTreeMap, BTreeSet};

use airconv_ir::{
    dxil_part::DxilPart,
    estimators::{self, HullCounts},
    reflection::{Reflection, StageReflection},
    shader_info::{
        ConstantBufferInfo, Declarations, ResourceRange, ResourceType, SamplerInfo, ScalerDataType,
        ShaderFlags, ShaderInfo, ShaderResourceViewInfo, UavFlags, UnorderedAccessViewInfo,
    },
};

/// Largest object payload a tessellation threadgroup may allocate (Metal limit).
const MAX_PAYLOAD: u64 = 16384;
/// Largest mesh a domain shader may output (Metal limit).
const MAX_MESH: u64 = 32768;

use crate::{
    api::Error,
    dxil::{
        metadata::{
            arg, call_users, called_ops, const_u32, dx_op_functions, heap_handle, op_code,
            read_entry, resolve_handle, walk,
        },
        signature::Io,
        types::{
            EntryInfo, HEAP_RANGE_BASE, HEAP_SPACE, MALFORMED_WAVE_SIZE, Resource, ResourceFlags,
            component_type, op, resource_class, resource_kind, semantic_kind, shader_kind,
        },
    },
    llvm::{Context, Module, sys},
    module,
};

/// An initialized DXIL shader (`SM50ShaderInternal` with its `DXILShader`).
#[cfg_attr(
    test,
    expect(
        clippy::struct_excessive_bools,
        reason = "four independent shader flags when test-only quads_2d is active"
    )
)]
pub struct DxilShader {
    /// `D3D10_SB_TOKENIZED_PROGRAM_TYPE`: vertex, pixel, geometry or compute.
    pub program_type: u32,
    /// The resource maps (by range ID) and the helpers and lock table the module needs.
    pub info: ShaderInfo,
    /// The thread group size and the geometry shader's scalars; the rest at their initial values.
    pub decls: Declarations,
    /// The function signature, the handlers, the register counts and the unpacked inputs.
    pub io: Io,
    /// The DXIL part's bitcode, parsed again by every compile in its own context.
    pub bitcode: Vec<u8>,
    pub entry: EntryInfo,
    /// The simdgroup lane index and size arguments, `u32::MAX` each without wave operations.
    pub lane_index_arg: u32,
    pub lane_count_arg: u32,
    /// The entry has `[WaveOpsIncludeHelperLanes]`.
    ///
    /// A pixel shader's wave operations then count its helper lanes, which D3D otherwise leaves
    /// out.
    pub include_helper_lanes: bool,
    /// A compute shader with 2D `numthreads` (X and Y even) that reads quads.
    ///
    /// Its thread IDs are remapped so that Metal's lane quads run D3D's 2x2 quads.
    #[cfg(test)]
    pub quads_2d: bool,
    /// The 64-bit groupshared atomics' threadgroup lock array size, 0 without them.
    pub gs_locks: u32,
    /// FNV-1a of the whole container, as capture mode names the shader.
    pub capture_hash: u64,
    /// Whether the shader writes a UAV (D3D12's render passes list only attachments as writes).
    pub writes_uav: bool,
    /// Whether the shader writes or atomically modifies an `addrspace(1)` buffer UAV.
    pub writes_buffer_uav: bool,
    /// Bit 1 (`2`) when a pre-raster shader reads or queries a non-buffer texture, `0` otherwise.
    pub vs_reads_texture_bit: u32,
    /// Bit 2 (`4`) when a pixel shader discards or writes depth, coverage, or stencil.
    pub ps_non_target_effect_bit: u32,
    /// Per-row target/non-target dependency bitmask packed as `(row * 9)` + validity bit 127.
    pub ps_row_effect_deps: u128,
}

/// `llvm-c/Target.h`'s `LLVMTargetDataRef`.
#[repr(C)]
struct TargetData {
    _data: [u8; 0],
    _marker: core::marker::PhantomData<(*mut u8, core::marker::PhantomPinned)>,
}

// `llvm-c/Target.h`'s two functions `getTypeAllocSize` takes, which `llvm::sys` does not declare
// yet: declared here until lane l moves them there (the ledger's request, X1).
unsafe extern "C" {
    #[link_name = "LLVMGetModuleDataLayout"]
    fn get_module_data_layout(m: sys::ModuleRef) -> *mut TargetData;
    #[link_name = "LLVMABISizeOfType"]
    fn abi_size_of_type(td: *mut TargetData, ty: sys::TypeRef) -> c_ulonglong;
}

/// `InitializeDXIL`: the shader of a container's DXIL part.
///
/// # Errors
///
/// The reader's `DXIL: can't read the bitcode: …` (or P15's `LLVM error: …`), and the C++'s
/// `DXIL: …` refusals in its order: the entry's metadata, the 64-bit groupshared atomics, the
/// wave size, the stage, the signature elements.
pub fn initialize(part: &DxilPart<'_>, capture_hash: u64) -> Result<DxilShader, Error> {
    let cx = Context::new();
    let m = module::parse(
        &cx,
        part.bitcode,
        b"dxil",
        b"DXIL: can't read the bitcode: ",
        module::Layout::Dxil,
    )?;
    let mut entry = read_entry(&m)?;
    let gs_locks = group_shared_locks(&m)?;
    add_heap_ranges(&m, &mut entry);
    if entry.wave_size_min == MALFORMED_WAVE_SIZE {
        return Err(Error::new(b"DXIL: malformed WaveSize metadata"));
    }
    // Apple GPUs run 32-lane SIMD groups (d3d12_device.cpp's WaveLaneCountMin/Max); the preferred
    // size is a hint.
    if entry.wave_size_min != 0 && !(entry.wave_size_min <= 32 && 32 <= entry.wave_size_max) {
        let text = format!(
            "DXIL: [WaveSize({}, {})] excludes this device's 32-lane waves",
            entry.wave_size_min, entry.wave_size_max
        );
        return Err(Error::new(text.as_bytes()));
    }
    let mut decls = Declarations::default();
    let program_type = match entry.kind {
        shader_kind::VERTEX | shader_kind::PIXEL | shader_kind::COMPUTE => entry.kind,
        shader_kind::GEOMETRY => {
            // Streams other than 0 only feed stream output, which DXMT lacks.
            if entry.gs_stream_mask != 1 {
                return Err(Error::new(
                    b"DXIL: geometry shader streams other than 0 not supported",
                ));
            }
            decls.gs_input_primitive = entry.gs_input_primitive;
            decls.gs_output_topology = entry.gs_output_topology;
            decls.gs_max_vertex_output = entry.gs_max_vertex_count;
            decls.gs_instance_count = entry.gs_instances;
            entry.kind
        }
        shader_kind::HULL => {
            if entry.hs_patch_constant_name.is_empty() {
                return Err(Error::new(
                    b"DXIL: hull shader missing patch constant function",
                ));
            }
            if entry.hs_input_control_point_count == 0 || entry.hs_input_control_point_count > 32 {
                return Err(Error::new(
                    b"DXIL: hull input control point count out of range",
                ));
            }
            if entry.hs_output_control_point_count > 32 {
                return Err(Error::new(
                    b"DXIL: hull output control point count out of range",
                ));
            }
            if !(1..=4).contains(&entry.hs_partitioning) {
                return Err(Error::new(b"DXIL: hull partitioning mode not supported"));
            }
            if !entry.hs_max_tess_factor.is_finite() {
                return Err(Error::new(
                    b"DXIL: hull max tessellation factor is not finite",
                ));
            }
            decls.tessellation_domain = entry.tess_domain;
            decls.max_tessellation_factor = entry.hs_max_tess_factor.clamp(1.0, 64.0);
            decls.input_control_point_count = entry.hs_input_control_point_count;
            decls.output_control_point_count = entry.hs_output_control_point_count;
            decls.hull_maximum_threads_per_patch = entry
                .hs_input_control_point_count
                .max(entry.hs_output_control_point_count)
                .max(1);
            decls.tessellation_partition = entry.hs_partitioning;
            decls.tessellator_output_primitive = entry.hs_output_primitive;
            entry.kind
        }
        shader_kind::DOMAIN => {
            decls.tessellation_domain = entry.tess_domain;
            entry.kind
        }
        _ => {
            return Err(Error::new(
                b"DXIL: only vertex, pixel, geometry, hull, domain and compute shaders are supported",
            ));
        }
    };
    let ops = called_ops(&m);
    let mut info = ShaderInfo::default();
    fill_resource_maps(&entry, &m, &mut info);
    // B6: D3D12 render passes list their attachments as their writes; whatever this writes, they
    // cannot.
    let writes_uav = [
        op::TEXTURE_STORE,
        op::BUFFER_STORE,
        op::RAW_BUFFER_STORE,
        op::BUFFER_UPDATE_COUNTER,
        op::ATOMIC_BIN_OP,
        op::ATOMIC_COMPARE_EXCHANGE,
    ]
    .iter()
    .any(|o| ops.contains(o));
    let writes_buffer_uav = writes_uav && scan_writes_buffer_uav(&entry, &m);
    let vs_reads_texture_bit = if matches!(
        entry.kind,
        shader_kind::VERTEX | shader_kind::HULL | shader_kind::DOMAIN | shader_kind::GEOMETRY
    ) && pre_raster_reads_texture(&entry, &m)
    {
        2
    } else {
        0
    };
    let ps_non_target_effect_bit = if entry.kind == shader_kind::PIXEL
        && (ops.contains(&op::DISCARD)
            || entry
                .outputs
                .iter()
                .any(|e| e.kind != semantic_kind::TARGET))
    {
        4
    } else {
        0
    };
    // The compile links airconv's msad and sample position helpers for these.
    if ops.contains(&op::MSAD) {
        info.flags.insert(ShaderFlags::USE_MSAD);
    }
    if ops.contains(&op::TEXTURE_2D_MS_GET_SAMPLE_POSITION)
        || ops.contains(&op::RENDER_TARGET_GET_SAMPLE_POSITION)
    {
        info.flags.insert(ShaderFlags::USE_SAMPLEPOS);
    }
    // Ops 78 and 79 with the i64 overload take the device's lock table from the root arguments.
    // Each stage of a geometry pipeline binds with its own ShaderInfo, so its function declares
    // the field only for its own atomics.
    if uses_atomic64_locks(&m) {
        info.flags.insert(ShaderFlags::USE_ATOMIC64_LOCKS);
    }
    if entry.kind == shader_kind::HULL {
        // Always allocate HS outputs separately so pass-through HS can semantically relink VS->HS.
        info.flags
            .insert(ShaderFlags::NO_CONTROL_POINT_PHASE_PASSTHROUGH);
        if ops.contains(&op::LOAD_OUTPUT_CONTROL_POINT) {
            info.flags.insert(ShaderFlags::OUTPUT_CONTROL_POINT_READ);
        }
    }
    // 2D compute quads (HLSL_SM_6_6_Derivatives.md): numthreads X and Y even (Y = 1 is the 1D
    // layout, Metal's own), in a shader that takes derivatives, samples with an implicit LOD,
    // calculates a LOD or reads its quad.
    let quad_ops = [
        op::SAMPLE,
        op::SAMPLE_BIAS,
        op::SAMPLE_CMP,
        op::CALCULATE_LOD,
        op::DERIV_COARSE_X,
        op::DERIV_COARSE_Y,
        op::DERIV_FINE_X,
        op::DERIV_FINE_Y,
        op::QUAD_READ_LANE_AT,
        op::QUAD_OP,
        op::QUAD_VOTE,
        op::SAMPLE_CMP_BIAS,
    ];
    let [x, y, z] = entry.numthreads;
    let quads_2d = entry.kind == shader_kind::COMPUTE
        && x % 2 == 0
        && y % 2 == 0
        && quad_ops.iter().any(|o| ops.contains(o));
    let pull_mode = pull_mode_elements(&m)?;
    let used_inputs = (entry.kind == shader_kind::PIXEL)
        .then(|| used_pixel_input_components(&entry, &m))
        .flatten();
    let mut io = Io::default();
    io.add_signature_handlers_with_used_components(
        &entry,
        &ops,
        &pull_mode,
        used_inputs.as_ref(),
        quads_2d,
        gs_locks != 0,
    )?;
    if entry.kind == shader_kind::HULL {
        fit_hull(&mut decls, &io)?;
    }
    let (lane_index_arg, lane_count_arg) = io.add_wave_inputs(&ops, program_type);
    if entry.kind == shader_kind::COMPUTE {
        decls.threadgroup_size = entry.numthreads;
        io.func_signature
            .use_max_work_group_size(x.wrapping_mul(y).wrapping_mul(z));
    }
    let include_helper_lanes =
        entry.kind == shader_kind::PIXEL && helper_lanes_included(&m, &entry.name);
    let ps_row_effect_deps = if entry.kind == shader_kind::PIXEL {
        compute_ps_row_effect_deps(&entry, &m, io.pso_valid_output_reg_mask)
    } else {
        0
    };
    Ok(DxilShader {
        program_type,
        info,
        decls,
        io,
        bitcode: part.bitcode.to_vec(),
        entry,
        lane_index_arg,
        lane_count_arg,
        include_helper_lanes,
        #[cfg(test)]
        quads_2d,
        gs_locks,
        capture_hash,
        writes_uav,
        writes_buffer_uav,
        vs_reads_texture_bit,
        ps_non_target_effect_bit,
        ps_row_effect_deps,
    })
}

impl DxilShader {
    /// What `InitializeDXIL` writes into the reflection, which it zeroes first.
    ///
    /// No argument tables: the stage's part, the output count and the UAV writes.
    #[must_use]
    pub fn reflection(&self) -> Reflection {
        let stage = match self.program_type {
            shader_kind::COMPUTE => StageReflection::Compute {
                threadgroup_size: self.decls.threadgroup_size,
            },
            // Never a pass-through: always the mesh pipeline.
            shader_kind::GEOMETRY => StageReflection::Geometry {
                pass_through: [0xff; 4],
                primitive: self.decls.gs_input_primitive,
            },
            shader_kind::PIXEL => StageReflection::Pixel {
                valid_render_targets: self.io.pso_valid_output_reg_mask,
                has_coverage_output: self.io.ps_has_coverage_output,
                used_input_mask: self.io.ps_used_input_mask,
            },
            shader_kind::HULL => StageReflection::Hull {
                threads_per_patch: self.decls.hull_maximum_threads_per_patch,
                partition: self.decls.tessellation_partition,
                max_factor: self.decls.max_tessellation_factor,
                output_primitive: self.decls.tessellator_output_primitive,
            },
            shader_kind::DOMAIN => {
                let max_output_register = self.io.max_output_register;
                let max_potential_tess_factor = (1..=64)
                    .take_while(|&f| estimators::mesh_size(max_output_register, f) <= MAX_MESH)
                    .last()
                    .unwrap_or(1);
                StageReflection::Domain {
                    max_potential_tess_factor,
                }
            }
            _ => StageReflection::None,
        };
        let (srv_slot_mask_lo, srv_slot_mask_hi) = if self.program_type == shader_kind::PIXEL {
            let [s0, s1, s2, s3] = self.io.ps_used_input_scalars;
            (
                u64::from(s0) | (u64::from(s1) << 32),
                u64::from(s2) | (u64::from(s3) << 32),
            )
        } else {
            (0, 0)
        };
        let (uav_slot_mask, argument_table_qwords, constant_buffer_slot_mask, sampler_slot_mask) =
            if self.program_type == shader_kind::PIXEL && self.ps_row_effect_deps != 0 {
                (
                    u64::try_from(self.ps_row_effect_deps & u128::from(u64::MAX)).unwrap_or(0),
                    u32::try_from((self.ps_row_effect_deps >> 64) & u128::from(u32::MAX))
                        .unwrap_or(0),
                    u16::try_from((self.ps_row_effect_deps >> 96) & u128::from(u16::MAX))
                        .unwrap_or(0),
                    u16::try_from((self.ps_row_effect_deps >> 112) & u128::from(u16::MAX))
                        .unwrap_or(0),
                )
            } else {
                (0, 0, 0, 0)
            };
        Reflection {
            constant_buffer_table_bind_index: u32::MAX,
            argument_buffer_bind_index: u32::MAX,
            num_constant_buffers: 0,
            num_arguments: 0,
            stage,
            constant_buffer_slot_mask,
            sampler_slot_mask,
            uav_slot_mask,
            srv_slot_mask_hi,
            srv_slot_mask_lo,
            num_output_element: self.io.max_output_register,
            argument_table_qwords,
            writes_uav: u32::from(self.writes_uav)
                | self.vs_reads_texture_bit
                | self.ps_non_target_effect_bit
                | if self.writes_uav || !self.info.uav_map.is_empty() {
                    8
                } else {
                    0
                },
        }
    }
}

/// Fit hull threadgroup size and maximum tessellation factor to Metal's 16 KiB payload limit.
///
/// Matches `airconv_ir::initialize::DxbcShader::fit_hull`.
///
/// # Errors
///
/// Too many threads per patch (`> 32`) or payload exceeds 16 KiB even at tessellation factor 1.
fn fit_hull(decls: &mut Declarations, io: &Io) -> Result<(), Error> {
    let threads_per_patch = estimators::next_pow2(decls.hull_maximum_threads_per_patch);
    if threads_per_patch > 32 {
        return Err(Error::new(
            b"Threadgroup size of tessellation pipeline is too large.",
        ));
    }
    let counts = HullCounts {
        partition: decls.tessellation_partition,
        domain: decls.tessellation_domain,
        max_output_register: io.max_output_register,
        output_control_point_count: decls.output_control_point_count,
        patch_constant_scalars: io.patch_constant_scalars.len(),
    };
    let mut patch_per_group = 32 / threads_per_patch;
    let mut factor = decls.max_tessellation_factor;
    while estimators::payload_size(&counts, factor, patch_per_group) > MAX_PAYLOAD {
        if patch_per_group != 1 {
            patch_per_group >>= 1;
        } else if factor > 1.0 {
            let lowered = factor - 2.0;
            if lowered >= factor {
                return Err(Error::new(
                    b"Payload size of tessellation pipeline is too large.",
                ));
            }
            factor = if lowered < 1.0 { 1.0 } else { lowered };
        } else {
            return Err(Error::new(
                b"Payload size of tessellation pipeline is too large.",
            ));
        }
    }
    decls.hull_maximum_threads_per_patch = 32 / patch_per_group;
    decls.max_tessellation_factor = factor;
    Ok(())
}

/// `GroupSharedLocks`: the threadgroup lock array of 64-bit groupshared atomics.
///
/// They are `atomicrmw` or `cmpxchg` of i64 in address space 3, which no `dx.op` carries and
/// Metal has not. 256 u32 locks, or the largest power of two that fits beside the shader's own
/// groupshared memory in D3D's 32768 bytes; 0 for a shader without such atomics.
///
/// # Errors
///
/// An `atomicrmw` operation DXC never emits, or no room for one lock.
fn group_shared_locks(m: &Module<'_>) -> Result<u32, Error> {
    let mut any = false;
    for inst in instructions(m) {
        // SAFETY: an instruction of the module.
        if !unsafe { sys::is_a_atomic_rmw_inst(inst) }.is_null()
            && in_threadgroup(operand(inst, 0))
            && is_i64(operand(inst, 1))
        {
            // SAFETY: an `atomicrmw`.
            let operation = unsafe { sys::get_atomic_rmw_bin_op(inst) };
            if !matches!(
                operation,
                sys::ATOMIC_RMW_BIN_OP_XCHG
                    | sys::ATOMIC_RMW_BIN_OP_ADD
                    | sys::ATOMIC_RMW_BIN_OP_AND
                    | sys::ATOMIC_RMW_BIN_OP_OR
                    | sys::ATOMIC_RMW_BIN_OP_XOR
                    | sys::ATOMIC_RMW_BIN_OP_MAX
                    | sys::ATOMIC_RMW_BIN_OP_MIN
                    | sys::ATOMIC_RMW_BIN_OP_U_MAX
                    | sys::ATOMIC_RMW_BIN_OP_U_MIN
            ) {
                let text = format!(
                    "DXIL: 64-bit groupshared atomicrmw {} not supported",
                    rmw_name(operation)
                );
                return Err(Error::new(text.as_bytes()));
            }
            any = true;
        }
        // SAFETY: an instruction of the module.
        if !unsafe { sys::is_a_atomic_cmp_xchg_inst(inst) }.is_null()
            && in_threadgroup(operand(inst, 0))
            && is_i64(operand(inst, 2))
        {
            any = true;
        }
    }
    if !any {
        return Ok(0);
    }
    // SAFETY: a live module; its data layout lives as long as it.
    let layout = unsafe { get_module_data_layout(m.raw()) };
    let mut used: u64 = 0;
    // SAFETY: a live module.
    let first = unsafe { sys::get_first_global(m.raw()) };
    // SAFETY: a global of the module.
    for global in walk(first, |g| unsafe { sys::get_next_global(g) }) {
        if in_threadgroup(global) {
            // SAFETY: a global of the module.
            let ty = unsafe { sys::global_get_value_type(global) };
            // SAFETY: the module's data layout and a type of the module.
            let size = unsafe { abi_size_of_type(layout, ty) };
            used = used.wrapping_add(size);
        }
    }
    let room = 32768u64.saturating_sub(used);
    if room < 4 {
        let text = format!(
            "DXIL: 64-bit groupshared atomics need 4 bytes of threadgroup memory for a lock; the \
             shader uses {used} of 32768"
        );
        return Err(Error::new(text.as_bytes()));
    }
    let mut n: u32 = 256;
    while u64::from(n) * 4 > room {
        n /= 2;
    }
    Ok(n)
}

/// `AddHeapRanges`: dynamic resources as heap ranges.
///
/// One range for each distinct `ResourceProperties` that `annotateHandle` gives a
/// `createHandleFromHeap` handle, in the use list's order, with range IDs from
/// [`HEAP_RANGE_BASE`].
fn add_heap_ranges(m: &Module<'_>, entry: &mut EntryInfo) {
    // SAFETY: a live module; a NUL-terminated name.
    let annotate = unsafe { sys::get_named_function(m.raw(), c"dx.op.annotateHandle".as_ptr()) };
    if annotate.is_null() {
        return;
    }
    let mut next = HEAP_RANGE_BASE;
    for call in call_users(annotate) {
        let Some((_, props)) = heap_handle(call) else {
            continue;
        };
        if entry
            .resources
            .iter()
            .any(|r| r.flags.contains(ResourceFlags::HEAP) && r.heap_props == props)
        {
            continue;
        }
        let mut r = heap_resource(props);
        r.id = next;
        next = next.wrapping_add(1);
        entry.resources.push(r);
    }
}

/// `HeapResource`: the heap range `annotateHandle`'s `ResourceProperties` `{p0, p1}` describe.
///
/// `DxilResourceProperties.h`: p0 bits 0-7 the kind, 12 UAV, 13 ROV, 14 globally coherent, 15
/// a comparison sampler or a UAV counter; p1 a texture's or typed buffer's component type (bits
/// 0-7), a structured buffer's stride or a constant buffer's size. As a heap range.
const fn heap_resource([p0, p1]: [u32; 2]) -> Resource {
    let kind = p0 & 0xff;
    let (uav, bit15) = (p0 & (1 << 12) != 0, p0 & (1 << 15) != 0);
    let cls = match kind {
        resource_kind::CBUFFER => resource_class::CBUFFER,
        resource_kind::SAMPLER => resource_class::SAMPLER,
        _ if uav => resource_class::UAV,
        _ => resource_class::SRV,
    };
    let mut r = Resource {
        id: 0,
        cls,
        kind,
        space: HEAP_SPACE,
        lower_bound: 0,
        size: u32::MAX,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::HEAP,
        heap_props: [p0, p1],
    };
    r.flags
        .set(ResourceFlags::RASTERIZER_ORDERED, p0 & (1 << 13) != 0);
    r.flags
        .set(ResourceFlags::GLOBALLY_COHERENT, p0 & (1 << 14) != 0);
    r.flags.set(
        ResourceFlags::COMPARISON_SAMPLER,
        cls == resource_class::SAMPLER && bit15,
    );
    r.flags.set(
        ResourceFlags::HAS_COUNTER,
        cls == resource_class::UAV && bit15,
    );
    match kind {
        resource_kind::STRUCTURED_BUFFER => r.stride = p1,
        resource_kind::CBUFFER => r.cbuffer_size = p1,
        resource_kind::RAW_BUFFER | resource_kind::SAMPLER => {}
        _ => r.element_type = p1 & 0xff,
    }
    r
}

/// What a resource is used for, one bit each.
///
/// The binding maps pick Metal access modes and depth textures from it.
mod usage {
    pub const READ: u8 = 1;
    pub const WRITTEN: u8 = 1 << 1;
    pub const SAMPLED: u8 = 1 << 2;
    pub const COMPARED: u8 = 1 << 3;
    pub const ATOMIC: u8 = 1 << 4;
    pub const ATOMIC64: u8 = 1 << 5;
}

/// `ScanUsage`: each resource's uses by `(class, range ID)`.
///
/// They are read from every `dx.op` call whose second argument is a handle that resolves.
fn scan_usage(entry: &EntryInfo, m: &Module<'_>) -> BTreeMap<(u32, u32), u8> {
    let mut uses = BTreeMap::new();
    for call in dx_op_functions(m).into_iter().flat_map(call_users) {
        let Ok(handle) = resolve_handle(entry, arg(call, 1)) else {
            continue;
        };
        let bits = match op_code(call) {
            op::SAMPLE
            | op::SAMPLE_BIAS
            | op::SAMPLE_LEVEL
            | op::SAMPLE_GRAD
            | op::TEXTURE_GATHER
            | op::CALCULATE_LOD => usage::SAMPLED,
            op::SAMPLE_CMP
            | op::SAMPLE_CMP_LEVEL_ZERO
            | op::TEXTURE_GATHER_CMP
            | op::SAMPLE_CMP_GRAD
            | op::SAMPLE_CMP_BIAS => usage::SAMPLED | usage::COMPARED,
            op::TEXTURE_LOAD
            | op::BUFFER_LOAD
            | op::RAW_BUFFER_LOAD
            | op::C_BUFFER_LOAD
            | op::C_BUFFER_LOAD_LEGACY => usage::READ,
            op::TEXTURE_STORE | op::BUFFER_STORE | op::RAW_BUFFER_STORE => usage::WRITTEN,
            op::ATOMIC_BIN_OP | op::ATOMIC_COMPARE_EXCHANGE => {
                let wide = if is_i64(call) { usage::ATOMIC64 } else { 0 };
                usage::READ | usage::WRITTEN | usage::ATOMIC | wide
            }
            _ => 0,
        };
        *uses.entry((handle.cls, handle.range)).or_insert(0) |= bits;
    }
    uses
}

/// Whether any DXIL UAV store, atomic, or counter op targets an `addrspace(1)` buffer UAV.
///
/// Texture (`RWTexture*`) and non-64-bit `TYPED_BUFFER` UAV writes lower through Metal texture
/// intrinsics rather than `addrspace(1)` device pointers, so SRV `addrspace(1)` loads stay
/// invariant across the shader.
fn scan_writes_buffer_uav(entry: &EntryInfo, m: &Module<'_>) -> bool {
    for call in dx_op_functions(m).into_iter().flat_map(call_users) {
        let code = op_code(call);
        if !matches!(
            code,
            op::TEXTURE_STORE
                | op::BUFFER_STORE
                | op::RAW_BUFFER_STORE
                | op::BUFFER_UPDATE_COUNTER
                | op::ATOMIC_BIN_OP
                | op::ATOMIC_COMPARE_EXCHANGE
        ) {
            continue;
        }
        let Ok(handle) = resolve_handle(entry, arg(call, 1)) else {
            return true;
        };
        let Some(res) = entry
            .resources
            .iter()
            .find(|r| (r.cls, r.id) == (handle.cls, handle.range))
        else {
            return true;
        };
        let writes_addrspace1 = match res.kind {
            resource_kind::TEXTURE_1D..=resource_kind::TEXTURE_CUBE_ARRAY => false,
            resource_kind::TYPED_BUFFER => {
                code == op::BUFFER_UPDATE_COUNTER
                    || (matches!(code, op::ATOMIC_BIN_OP | op::ATOMIC_COMPARE_EXCHANGE)
                        && is_i64(call))
            }
            _ => true,
        };
        if writes_addrspace1 {
            return true;
        }
    }
    false
}

/// `FillResourceMaps`: airconv's resource maps, keyed by range ID.
///
/// As the DXBC `dcl_*` declarations fill them; a later resource of a range ID replaces an
/// earlier one.
fn fill_resource_maps(entry: &EntryInfo, m: &Module<'_>, info: &mut ShaderInfo) {
    let scanned = scan_usage(entry, m);
    for r in &entry.resources {
        let bits = scanned.get(&(r.cls, r.id)).copied().unwrap_or(0);
        let has = |bit: u8| bits & bit != 0;
        let range = || ResourceRange {
            range_id: r.id,
            lower_bound: r.lower_bound,
            size: r.size,
            space: r.space,
        };
        match r.cls {
            resource_class::SRV => {
                let srv = ShaderResourceViewInfo {
                    range: range(),
                    scaler_type: scaler_type(r.element_type),
                    resource_type: resource_type(r.kind),
                    read: has(usage::READ),
                    sampled: has(usage::SAMPLED),
                    compared: has(usage::COMPARED),
                    structure_stride: r.stride,
                    arg_index: u32::MAX,
                    arg_metadata_index: u32::MAX,
                };
                info.srv_map.insert(r.id, srv);
            }
            resource_class::UAV => {
                let resource_type = resource_type(r.kind);
                let mut flags = UavFlags::default();
                for (on, flag) in [
                    (has(usage::READ), UavFlags::READ),
                    (has(usage::WRITTEN), UavFlags::WRITTEN),
                    (
                        r.flags.contains(ResourceFlags::GLOBALLY_COHERENT),
                        UavFlags::GLOBAL_COHERENT,
                    ),
                    (
                        r.flags.contains(ResourceFlags::RASTERIZER_ORDERED),
                        UavFlags::RASTERIZER_ORDER,
                    ),
                    (
                        r.flags.contains(ResourceFlags::HAS_COUNTER),
                        UavFlags::WITH_COUNTER,
                    ),
                ] {
                    if on {
                        flags.insert(flag);
                    }
                }
                // Float atomics on a typed R32_FLOAT UAV (SM 6.6) go through an R32Uint view of
                // it: its loads and stores bitcast, its atomics take the integer path.
                let atomic_view = has(usage::ATOMIC)
                    && r.element_type == component_type::F32
                    && resource_type != ResourceType::NonApplicable;
                // 64-bit atomics on a typed buffer go through its buffer's address, the lock a raw
                // view takes. By use: DXC 1.9 declares a RWBuffer<uint64_t> or <int64_t> U32, with
                // an Atomic64Use tag that heap handles lack.
                if has(usage::ATOMIC64) && r.kind == resource_kind::TYPED_BUFFER {
                    flags.insert(UavFlags::ADDRESS64);
                }
                let scaler_type = if atomic_view {
                    flags.insert(UavFlags::ATOMIC_VIEW);
                    ScalerDataType::Uint
                } else {
                    scaler_type(r.element_type)
                };
                let uav = UnorderedAccessViewInfo {
                    range: range(),
                    scaler_type,
                    resource_type,
                    flags,
                    structure_stride: r.stride,
                    arg_index: u32::MAX,
                    arg_metadata_index: u32::MAX,
                    arg_counter_index: u32::MAX,
                };
                info.uav_map.insert(r.id, uav);
            }
            resource_class::CBUFFER => {
                let cb = ConstantBufferInfo {
                    range: range(),
                    size_in_vec4: r.cbuffer_size.wrapping_add(15) / 16,
                    arg_index: u32::MAX,
                };
                info.cbuffer_map.insert(r.id, cb);
            }
            resource_class::SAMPLER => {
                let sampler = SamplerInfo {
                    range: range(),
                    arg_index: u32::MAX,
                    arg_cube_index: u32::MAX,
                    arg_metadata_index: u32::MAX,
                };
                info.sampler_map.insert(r.id, sampler);
            }
            _ => {}
        }
    }
}

/// Whether a pre-raster stage accesses or queries a non-buffer texture resource.
fn pre_raster_reads_texture(entry: &EntryInfo, m: &Module<'_>) -> bool {
    for call in dx_op_functions(m).into_iter().flat_map(call_users) {
        if !matches!(
            op_code(call),
            op::SAMPLE
                | op::SAMPLE_BIAS
                | op::SAMPLE_LEVEL
                | op::SAMPLE_GRAD
                | op::SAMPLE_CMP
                | op::SAMPLE_CMP_LEVEL_ZERO
                | op::TEXTURE_LOAD
                | op::TEXTURE_STORE
                | op::GET_DIMENSIONS
                | op::TEXTURE_GATHER
                | op::TEXTURE_GATHER_CMP
                | op::TEXTURE_2D_MS_GET_SAMPLE_POSITION
                | op::ATOMIC_BIN_OP
                | op::ATOMIC_COMPARE_EXCHANGE
                | op::CALCULATE_LOD
                | op::SAMPLE_CMP_GRAD
                | op::SAMPLE_CMP_BIAS
        ) {
            continue;
        }
        let Ok(handle) = resolve_handle(entry, arg(call, 1)) else {
            return true;
        };
        let Some(res) = entry.resources.get(handle.resource) else {
            return true;
        };
        if !matches!(
            res.kind,
            resource_kind::RAW_BUFFER
                | resource_kind::STRUCTURED_BUFFER
                | resource_kind::TYPED_BUFFER
                | resource_kind::CBUFFER
                | resource_kind::SAMPLER
        ) {
            return true;
        }
    }
    false
}

/// Whether a `dx.op` function returning i64 is called as op 78 or 79.
///
/// Those are `AtomicBinOp` and `AtomicCompareExchange`.
fn uses_atomic64_locks(m: &Module<'_>) -> bool {
    dx_op_functions(m)
        .into_iter()
        .filter(|&f| {
            // SAFETY: a function of the module.
            let ty = unsafe { sys::global_get_value_type(f) };
            // SAFETY: a function type.
            is_i64_type(unsafe { sys::get_return_type(ty) })
        })
        .flat_map(call_users)
        .any(|call| {
            matches!(
                op_code(call),
                op::ATOMIC_BIN_OP | op::ATOMIC_COMPARE_EXCHANGE
            )
        })
}

/// Signature element IDs read by pull-mode evaluation ops.
///
/// Scans `dx.op.*` calls for `EvalSnapped`, `EvalSampleIndex`, and `EvalCentroid`.
///
/// # Errors
///
/// `DXIL: non-constant eval index` if an eval op's input element ID is not a constant integer.
pub(super) fn pull_mode_elements(m: &Module<'_>) -> Result<BTreeSet<u32>, Error> {
    let mut elements = BTreeSet::new();
    for call in dx_op_functions(m).into_iter().flat_map(call_users) {
        if matches!(
            op_code(call),
            op::EVAL_SNAPPED | op::EVAL_SAMPLE_INDEX | op::EVAL_CENTROID
        ) {
            let id = const_u32(arg(call, 1), u32::MAX);
            if id == u32::MAX {
                return Err(Error::new(b"DXIL: non-constant eval index"));
            }
            elements.insert(id);
        }
    }
    Ok(elements)
}

/// Signature element IDs read by pixel shader input ops, or `None` if any sigId is non-constant.
#[cfg(test)]
pub fn used_pixel_inputs(m: &Module<'_>) -> Option<BTreeSet<u32>> {
    let mut used = BTreeSet::new();
    for call in dx_op_functions(m).into_iter().flat_map(call_users) {
        if matches!(
            op_code(call),
            op::LOAD_INPUT | op::EVAL_SNAPPED | op::EVAL_SAMPLE_INDEX | op::EVAL_CENTROID | 137
        ) {
            let id = const_u32(arg(call, 1), u32::MAX);
            if id == u32::MAX {
                return None;
            }
            used.insert(id);
        }
    }
    Some(used)
}

/// Per-`(element_id, row)` component mask of pixel input elements read by `m`.
///
/// `None` if any input load/eval reads a non-constant element ID or an undeclared element.
#[must_use]
pub fn used_pixel_input_components(
    entry: &EntryInfo,
    m: &Module<'_>,
) -> Option<BTreeMap<(u32, u32), u8>> {
    let mut used: BTreeMap<(u32, u32), u8> = BTreeMap::new();
    for call in instructions(m) {
        if !crate::dxil::metadata::is_call(call) {
            continue;
        }
        if matches!(
            op_code(call),
            op::LOAD_INPUT | op::EVAL_SNAPPED | op::EVAL_SAMPLE_INDEX | op::EVAL_CENTROID | 137
        ) {
            let id = const_u32(arg(call, 1), u32::MAX);
            if id == u32::MAX {
                return None;
            }
            let e = entry.inputs.iter().find(|e| e.id == id)?;
            let row_arg = const_u32(arg(call, 2), u32::MAX);
            let col_arg = const_u32(arg(call, 3), u32::MAX);
            let full_cols = if e.cols >= 4 {
                0xf
            } else {
                (1u8 << e.cols) - 1
            };
            let comp_bit = if col_arg < e.cols {
                1u8 << col_arg
            } else {
                full_cols
            };
            if row_arg < e.rows {
                *used.entry((id, row_arg)).or_insert(0) |= comp_bit;
            } else {
                for r in 0..e.rows {
                    *used.entry((id, r)).or_insert(0) |= comp_bit;
                }
            }
        }
    }
    Some(used)
}

/// Packs per-row target (bits 0..8) and non-target (bit 8) dependencies into 128 bits.
pub(super) fn compute_ps_row_effect_deps(
    entry: &EntryInfo,
    m: &Module<'_>,
    valid_targets: u32,
) -> u128 {
    let all_nonneg = entry
        .inputs
        .iter()
        .all(|e| e.kind != semantic_kind::ARBITRARY || e.start_row >= 0);
    if !all_nonneg {
        return 0;
    }
    let mut deps = [0_u16; 14];
    let mut record = |map: BTreeMap<(u32, u32), u8>, bit: u32| {
        for ((id, r), mask) in map {
            if mask == 0 {
                continue;
            }
            if let Some(e) = entry.inputs.iter().find(|e| e.id == id) {
                let row = e.start_row.cast_unsigned().wrapping_add(r);
                if let Some(slot) = deps.get_mut(row as usize) {
                    *slot |= 1_u16 << bit;
                }
            }
        }
    };
    let Some(non_target) =
        super::converter::live_pixel_input_components_for_targets(entry, m, 0xff)
    else {
        return 0;
    };
    record(non_target, 8);
    for t in 0..8_u32 {
        if (valid_targets & (1_u32 << t)) != 0 {
            let Some(live) =
                super::converter::live_pixel_input_components_for_targets(entry, m, !(1_u8 << t))
            else {
                return 0;
            };
            record(live, t);
        }
    }
    let mut packed = 1_u128 << 127;
    for (row, &d) in deps.iter().enumerate() {
        packed |= u128::from(d & 0x1ff) << (row * 9);
    }
    packed
}

/// Whether the entry function `name` has `"waveops-include-helper-lanes"`.
fn helper_lanes_included(m: &Module<'_>, name: &[u8]) -> bool {
    let Ok(name) = crate::llvm::name(name) else {
        return false;
    };
    // SAFETY: a live module; a NUL-terminated name.
    let function = unsafe { sys::get_named_function(m.raw(), name.as_ptr()) };
    if function.is_null() {
        return false;
    }
    let attribute = b"waveops-include-helper-lanes";
    // SAFETY: a function of the module; the key holds its length.
    let found = unsafe {
        sys::get_string_attribute_at_index(
            function,
            sys::ATTRIBUTE_FUNCTION_INDEX,
            attribute.as_ptr().cast(),
            attribute.len().try_into().unwrap_or(u32::MAX),
        )
    };
    !found.is_null()
}

/// Every instruction of every function, in the module's order.
fn instructions(m: &Module<'_>) -> Vec<sys::ValueRef> {
    let mut all = Vec::new();
    // SAFETY: a live module.
    let first = unsafe { sys::get_first_function(m.raw()) };
    // SAFETY: a function of the module.
    for function in walk(first, |f| unsafe { sys::get_next_function(f) }) {
        // SAFETY: as above.
        let mut block = unsafe { sys::get_first_basic_block(function) };
        while !block.is_null() {
            // SAFETY: a block of the function.
            let first = unsafe { sys::get_first_instruction(block) };
            // SAFETY: an instruction of the block.
            all.extend(walk(first, |i| unsafe { sys::get_next_instruction(i) }));
            // SAFETY: as above.
            block = unsafe { sys::get_next_basic_block(block) };
        }
    }
    all
}

/// Operand `i` of an instruction, null past its operands.
fn operand(inst: sys::ValueRef, i: u32) -> sys::ValueRef {
    // SAFETY: an instruction of the module.
    let count = unsafe { sys::get_num_operands(inst) };
    if i64::from(i) >= i64::from(count) {
        return core::ptr::null_mut();
    }
    // SAFETY: an instruction with more than `i` operands.
    unsafe { sys::get_operand(inst, i) }
}

/// Whether `v` is a pointer into address space 3 (threadgroup memory).
fn in_threadgroup(v: sys::ValueRef) -> bool {
    if v.is_null() {
        return false;
    }
    // SAFETY: a value of the module.
    let ty = unsafe { sys::type_of(v) };
    // SAFETY: a type of the module.
    if unsafe { sys::get_type_kind(ty) } != sys::POINTER_TYPE_KIND {
        return false;
    }
    // SAFETY: a pointer type.
    unsafe { sys::get_pointer_address_space(ty) == 3 }
}

/// Whether `v`'s type is i64.
fn is_i64(v: sys::ValueRef) -> bool {
    // SAFETY: null checked first; else a value of the module.
    !v.is_null() && is_i64_type(unsafe { sys::type_of(v) })
}

fn is_i64_type(ty: sys::TypeRef) -> bool {
    // SAFETY: a type of the module.
    let kind = unsafe { sys::get_type_kind(ty) };
    // SAFETY: an integer type.
    kind == sys::INTEGER_TYPE_KIND && unsafe { sys::get_int_type_width(ty) } == 64
}

/// `AtomicRMWInst::getOperationName`.
const fn rmw_name(operation: sys::AtomicRMWBinOp) -> &'static str {
    match operation {
        sys::ATOMIC_RMW_BIN_OP_XCHG => "xchg",
        sys::ATOMIC_RMW_BIN_OP_ADD => "add",
        sys::ATOMIC_RMW_BIN_OP_SUB => "sub",
        sys::ATOMIC_RMW_BIN_OP_AND => "and",
        sys::ATOMIC_RMW_BIN_OP_NAND => "nand",
        sys::ATOMIC_RMW_BIN_OP_OR => "or",
        sys::ATOMIC_RMW_BIN_OP_XOR => "xor",
        sys::ATOMIC_RMW_BIN_OP_MAX => "max",
        sys::ATOMIC_RMW_BIN_OP_MIN => "min",
        sys::ATOMIC_RMW_BIN_OP_U_MAX => "umax",
        sys::ATOMIC_RMW_BIN_OP_U_MIN => "umin",
        sys::ATOMIC_RMW_BIN_OP_F_ADD => "fadd",
        sys::ATOMIC_RMW_BIN_OP_F_SUB => "fsub",
        sys::ATOMIC_RMW_BIN_OP_F_MAX => "fmax",
        sys::ATOMIC_RMW_BIN_OP_F_MIN => "fmin",
        _ => "<invalid operation>",
    }
}

/// `ToResourceType`: raw and structured buffers are `NonApplicable`.
const fn resource_type(kind: u32) -> ResourceType {
    match kind {
        resource_kind::TEXTURE_1D => ResourceType::Texture1D,
        resource_kind::TEXTURE_1D_ARRAY => ResourceType::Texture1DArray,
        resource_kind::TEXTURE_2D => ResourceType::Texture2D,
        resource_kind::TEXTURE_2D_ARRAY => ResourceType::Texture2DArray,
        resource_kind::TEXTURE_2D_MS => ResourceType::Texture2DMultisampled,
        resource_kind::TEXTURE_2D_MS_ARRAY => ResourceType::Texture2DMultisampledArray,
        resource_kind::TEXTURE_3D => ResourceType::Texture3D,
        resource_kind::TEXTURE_CUBE => ResourceType::TextureCube,
        resource_kind::TEXTURE_CUBE_ARRAY => ResourceType::TextureCubeArray,
        resource_kind::TYPED_BUFFER => ResourceType::TextureBuffer,
        _ => ResourceType::NonApplicable,
    }
}

/// `ToScalerType`.
const fn scaler_type(ty: u32) -> ScalerDataType {
    match ty {
        component_type::I16 | component_type::I32 | component_type::I64 => ScalerDataType::Int,
        component_type::U16 | component_type::U32 | component_type::U64 => ScalerDataType::Uint,
        _ => ScalerDataType::Float,
    }
}

#[cfg(test)]
mod tests;
