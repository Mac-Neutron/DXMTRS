//! `PreDraw`, `PreDispatch`, draw/dispatch commands, and raytracing/mesh stubs
//!
//! (`d3d12_command_list.cpp`).

use core::{
    ffi::c_void,
    mem::{align_of, size_of},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};
use std::sync::Arc;

use dxmt_core::{
    settings::{Flags, settings},
    topology,
};
use winemetal_sys::{
    Obj,
    sm50::{
        SM50_INDEX_BUFFER_FORMAT_NONE, SM50_INDEX_BUFFER_FORMAT_UINT16,
        SM50_INDEX_BUFFER_FORMAT_UINT32,
    },
};
use winemetal_wire::{
    MemPtr, SM50_BINDING_INDEX_DRAW_ARGUMENTS, SM50_BINDING_INDEX_ROOT_ARGUMENTS,
    SM50_BINDING_INDEX_STATIC_SAMPLERS, SM50_BINDING_INDEX_VERTEX_BUFFER,
    WMT_COMPUTE_COMMAND_DISPATCH, WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT,
    WMT_COMPUTE_COMMAND_DISPATCH_THREADS, WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
    WMT_COMPUTE_COMMAND_NOP, WMT_COMPUTE_COMMAND_SET_BUFFER, WMT_COMPUTE_COMMAND_SET_PSO,
    WMT_INDEX_TYPE_U_INT32, WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD,
    WMT_RENDER_COMMAND_DRAW, WMT_RENDER_COMMAND_DRAW_INDEXED,
    WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW, WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED,
    WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW,
    WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED, WMT_RENDER_COMMAND_NOP,
    WMT_RENDER_COMMAND_SET_BLEND_FACTOR, WMT_RENDER_COMMAND_SET_DEPTH_STENCIL_STATE,
    WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER, WMT_RENDER_COMMAND_SET_MESH_BUFFER,
    WMT_RENDER_COMMAND_SET_OBJECT_BUFFER, WMT_RENDER_COMMAND_SET_PSO,
    WMT_RENDER_COMMAND_SET_RASTERIZER_STATE, WMT_RENDER_COMMAND_SET_SCISSOR_RECTS,
    WMT_RENDER_COMMAND_SET_STENCIL_REF, WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
    WMT_RENDER_COMMAND_SET_VIEWPORTS, WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
    WMT_VISIBILITY_RESULT_MODE_BOOLEAN, WMT_VISIBILITY_RESULT_MODE_COUNTING,
    WMT_VISIBILITY_RESULT_MODE_DISABLED, WMTScissorRect, WMTSize, WMTViewport, WmtcmdBase,
    WmtcmdComputeDispatch, WmtcmdComputeNop, WmtcmdComputeSetbuffer, WmtcmdComputeSetpso,
    WmtcmdRenderDraw, WmtcmdRenderDrawIndexed, WmtcmdRenderDxmtGeometryDraw,
    WmtcmdRenderDxmtGeometryDrawIndexed, WmtcmdRenderDxmtTessellationMeshDraw,
    WmtcmdRenderDxmtTessellationMeshDrawIndexed, WmtcmdRenderNop, WmtcmdRenderSetblendcolor,
    WmtcmdRenderSetbuffer, WmtcmdRenderSetdepthstencilstate, WmtcmdRenderSetpso,
    WmtcmdRenderSetrasterizerstate, WmtcmdRenderSetscissorrects, WmtcmdRenderSetstencilref,
    WmtcmdRenderSetviewports, WmtcmdRenderSetvisibilitymode,
};

use crate::{
    abi::list_state::{D3d12DrawArguments, D3d12DrawIndexedArguments},
    allocator::{Allocator, CPU_HEAP_SIZE, GPU_HEAP_SIZE},
    device::null,
    encoder::{ComputeEncoderData, EncoderData, EncoderType, RenderEncoderData, TextureViewRef},
    list::{DirtyFlags, DiscardedSubresource, DrawCallStatus, List},
    root_signature::object::RootSignature,
};

const MAX_SCISSOR_DIM: u64 = 16384;

/// Returns true when every slice of `att` at `(mip_offset, slice_offset, plane)` is discarded.
#[must_use]
pub fn discard_covers_attachment(
    discarded: &[DiscardedSubresource],
    att: &TextureViewRef,
    mip_offset: u16,
    slice_offset: u16,
    plane: u32,
) -> bool {
    let tex_ptr = att.descriptor_ptr();
    let mip = att.key.first_mip().saturating_add(u32::from(mip_offset));
    let slice = att
        .key
        .first_slice()
        .saturating_add(u32::from(slice_offset));
    let array_size = att.key.array_size().max(1);
    (0..array_size).all(|off| {
        let target = slice.saturating_add(off);
        discarded.iter().any(|entry| {
            entry.tex_ptr == tex_ptr
                && (entry.all
                    || (entry.mip == mip && entry.slice == target && entry.plane == plane))
        })
    })
}

fn match_and_mark_discarded(
    discarded: &[DiscardedSubresource],
    consumed: &mut [bool],
    att: &TextureViewRef,
    mip_offset: u16,
    slice_offset: u16,
    plane: u32,
) -> bool {
    if !discard_covers_attachment(discarded, att, mip_offset, slice_offset, plane) {
        return false;
    }
    let tex_ptr = att.descriptor_ptr();
    let mip = att.key.first_mip().saturating_add(u32::from(mip_offset));
    let slice = att
        .key
        .first_slice()
        .saturating_add(u32::from(slice_offset));
    let slice_end = slice.saturating_add(att.key.array_size().max(1));
    for (idx, entry) in discarded.iter().enumerate() {
        if entry.tex_ptr == tex_ptr
            && (entry.all
                || (entry.mip == mip
                    && entry.slice >= slice
                    && entry.slice < slice_end
                    && entry.plane == plane))
        {
            consumed[idx] = true;
        }
    }
    true
}

fn purge_uav_discarded_resources(list: &mut List, alloc: &mut Allocator) {
    list.discarded_resources.retain(|d| !d.allow_uav);
    alloc.discard_tracking = !list.discarded_resources.is_empty();
    alloc.discard_purges.clear();
}

/// Applies `discarded` entries to `pass`'s `LOAD` attachments, consuming matched entries.
pub fn apply_discarded_to_render_slots(
    discarded: &mut Vec<DiscardedSubresource>,
    pass: &mut RenderEncoderData,
) {
    if discarded.is_empty() {
        return;
    }

    let mut consumed = vec![false; discarded.len()];
    for color in &mut pass.colors {
        if color.load_action == WMT_LOAD_ACTION_LOAD
            && let Some(att) = color.attachment.as_ref()
            && match_and_mark_discarded(discarded, &mut consumed, att, color.level, color.slice, 0)
        {
            color.load_action = WMT_LOAD_ACTION_DONT_CARE;
        }
    }
    if pass.depth.load_action == WMT_LOAD_ACTION_LOAD
        && let Some(att) = pass.depth.attachment.as_ref()
        && match_and_mark_discarded(
            discarded,
            &mut consumed,
            att,
            pass.depth.level,
            pass.depth.slice,
            0,
        )
    {
        pass.depth.load_action = WMT_LOAD_ACTION_DONT_CARE;
    }
    let stencil_plane = u32::from((pass.dsv_planar_flags & 1) != 0);
    if pass.stencil.load_action == WMT_LOAD_ACTION_LOAD
        && let Some(att) = pass.stencil.attachment.as_ref()
        && match_and_mark_discarded(
            discarded,
            &mut consumed,
            att,
            pass.stencil.level,
            pass.stencil.slice,
            stencil_plane,
        )
    {
        pass.stencil.load_action = WMT_LOAD_ACTION_DONT_CARE;
    }

    let mut idx = 0_usize;
    discarded.retain(|_| {
        let keep = !consumed[idx];
        idx += 1;
        keep
    });
}

fn apply_discarded_resources(list: &mut List, alloc: &mut Allocator, pass: &mut RenderEncoderData) {
    if !alloc.discard_purges.is_empty() {
        list.discarded_resources
            .retain(|entry| !alloc.discard_purges.contains(&entry.tex_ptr));
        alloc.discard_purges.clear();
    }
    apply_discarded_to_render_slots(&mut list.discarded_resources, pass);
    alloc.discard_tracking = !list.discarded_resources.is_empty();
}

/// Entry in the vertex buffer binding table uploaded to the GPU heap (`VERTEX_BUFFER_ENTRY`,
///
/// `d3d12_command_list.cpp:379-383`).
#[repr(C)]
struct VertexBufferEntry {
    buffer_handle: u64,
    stride: u32,
    length: u32,
}

/// Inline bump allocation from `alloc`'s CPU command arena (`AllocateCPUHeap`,
///
/// `d3d12_command_allocator.hpp:273`).
pub fn alloc_cpu_heap(alloc: &mut Allocator, length: usize, alignment: usize) -> *mut u8 {
    let align = alignment.max(1);
    if !alloc.cpu_heap.is_null() {
        let aligned = alloc.cpu_heap_offset.next_multiple_of(align);
        let end = aligned.saturating_add(length);
        if end < CPU_HEAP_SIZE {
            alloc.cpu_heap_offset = end;
            // SAFETY: `end < CPU_HEAP_SIZE`, within the live `alloc.cpu_heap` block.
            return unsafe { alloc.cpu_heap.add(aligned) };
        }
    }
    alloc.allocate_cpu_heap(length, alignment)
}

/// Inline bump allocation from `alloc`'s GPU argument/constant arena (`AllocateGPUHeap`,
///
/// `d3d12_command_allocator.hpp:461`).
pub fn alloc_gpu_heap(alloc: &mut Allocator, length: usize, alignment: usize) -> (*mut u8, usize) {
    if length == 0 {
        return (ptr::null_mut(), 0);
    }
    let align = alignment.max(1);
    if !alloc.gpu_heap.is_null() {
        let aligned = alloc.gpu_heap_offset.next_multiple_of(align);
        let end = aligned.saturating_add(length);
        if end < GPU_HEAP_SIZE {
            alloc.gpu_heap_offset = end;
            // SAFETY: `end < GPU_HEAP_SIZE`, within the live `alloc.gpu_heap` block.
            let ptr = unsafe { alloc.gpu_heap.add(aligned) };
            return (ptr, aligned);
        }
    }
    alloc.allocate_gpu_heap(length, alignment)
}

fn alloc_writes(alloc: &mut Allocator, resource: *const c_void) {
    if alloc.encoder_current.is_null() {
        return;
    }
    // SAFETY: `alloc.encoder_current` is a live `EncoderData` node.
    let enc = unsafe { &mut *alloc.encoder_current };
    let count = usize::from(enc.write_count);
    if resource.is_null() || count == enc.writes.len() {
        enc.writes_unknown = true;
        return;
    }
    if enc.writes[..count].contains(&resource) {
        return;
    }
    enc.writes[count] = resource;
    enc.write_count += 1;
}

/// Appends `cmd` to the active [`RenderEncoderData`]'s command chain (`EncodeRenderCommand`,
///
/// `d3d12_command_allocator.hpp:418`).
pub fn encode_render_cmd<T>(alloc: &mut Allocator, cmd: T) -> *mut T {
    let ptr = alloc_cpu_heap(alloc, size_of::<T>(), align_of::<T>())
        .cast::<c_void>()
        .cast::<T>();
    // SAFETY: `ptr` points to freshly allocated aligned CPU heap storage for `T`.
    unsafe { ptr::write(ptr, cmd) };
    let base_ptr = ptr.cast::<WmtcmdBase>();
    // SAFETY: `T` is a `WmtcmdRender*` struct with `WmtcmdBase` at offset 0.
    unsafe { (*base_ptr).next = MemPtr::NULL };
    // SAFETY: `alloc.encoder_current` is a live `RenderEncoderData`.
    let render = unsafe { &mut *alloc.encoder_current.cast::<RenderEncoderData>() };
    // SAFETY: `render.cmd_tail` points to the last command in `render`'s chain.
    unsafe { (*render.cmd_tail).next = MemPtr::from_ptr(base_ptr.cast::<u8>()) };
    render.cmd_tail = base_ptr;
    render.base.barriers_last = alloc.barriers;
    ptr
}

/// Appends `cmd` to the active [`ComputeEncoderData`]'s command chain (`EncodeComputeCommand`,
///
/// `d3d12_command_allocator.hpp:391`).
pub fn encode_compute_cmd<T>(alloc: &mut Allocator, cmd: T) -> *mut T {
    let ptr = alloc_cpu_heap(alloc, size_of::<T>(), align_of::<T>())
        .cast::<c_void>()
        .cast::<T>();
    // SAFETY: `ptr` points to freshly allocated aligned CPU heap storage for `T`.
    unsafe { ptr::write(ptr, cmd) };
    let base_ptr = ptr.cast::<WmtcmdBase>();
    // SAFETY: `T` is a `WmtcmdCompute*` struct with `WmtcmdBase` at offset 0.
    unsafe { (*base_ptr).next = MemPtr::NULL };
    // SAFETY: `T` is a `WmtcmdCompute*` struct with `WmtcmdBase` at offset 0.
    let cmd_type = unsafe { (*base_ptr).r#type };
    // SAFETY: `alloc.encoder_current` is a live `ComputeEncoderData`.
    let compute = unsafe { &mut *alloc.encoder_current.cast::<ComputeEncoderData>() };
    // SAFETY: `compute.cmd_tail` points to the last command in `compute`'s chain.
    unsafe { (*compute.cmd_tail).next = MemPtr::from_ptr(base_ptr.cast::<u8>()) };
    compute.cmd_tail = base_ptr;
    compute.base.barriers_last = alloc.barriers;
    if matches!(
        cmd_type,
        WMT_COMPUTE_COMMAND_DISPATCH
            | WMT_COMPUTE_COMMAND_DISPATCH_THREADS
            | WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT
            | WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER
    ) {
        compute.emitted_barrier_scopes = 0;
        compute.last_barrier_cmd = ptr::null_mut();
    }
    ptr
}

/// Object threadgroup size and vertex step for geometry shader draws (`geometry_warp`,
///
/// `d3d12_command_list.cpp:49`): the fixed 32-wide table, `(0, 0)` where no geometry form exists.
const fn geometry_warp(topo: u32) -> (u32, u32) {
    if topology::is_geometry_topology(topo) {
        topology::geometry_warp(topo, 0)
    } else {
        (0, 0)
    }
}

/// Control-point count (`1..=32`) for `D3D_PRIMITIVE_TOPOLOGY_{1..32}_CONTROL_POINT_PATCHLIST`.
#[must_use]
pub const fn patch_control_point_count(topo: u32) -> Option<u32> {
    match topo {
        topology::PATCHLIST_1..=topology::PATCHLIST_32 => Some(topo - topology::PATCHLIST_1 + 1),
        _ => None,
    }
}

/// Uploads `count` copies of `staging` (`root_sig.upload_qwords()` qwords each) to the GPU heap
///
/// (`EncodeRootArgument`, `d3d12_command_list.cpp:738`).
pub fn encode_root_argument(
    alloc: &mut Allocator,
    root_sig: &RootSignature,
    staging: &[u64; 64],
    count: usize,
) -> usize {
    let qwords = (root_sig.upload_qwords() as usize).min(staging.len());
    let byte_per_copy = qwords * size_of::<u64>();
    let total_bytes = byte_per_copy.saturating_mul(count);
    let (ptr, offset) = alloc_gpu_heap(alloc, total_bytes, 64);
    if !ptr.is_null() && qwords > 0 {
        let dst_u64 = ptr.cast::<c_void>().cast::<u64>();
        for i in 0..count {
            // SAFETY: `dst_u64` has space for `count * qwords` `u64` elements in `gpu_heap`.
            let dst = unsafe { dst_u64.add(i * qwords) };
            // SAFETY: `staging` has at least `qwords` elements and does not overlap `gpu_heap`.
            unsafe { ptr::copy_nonoverlapping(staging.as_ptr(), dst, qwords) };
        }
    }
    offset
}

/// Uploads `staging` or returns a matching cached `gpu_heap` offset from the 4-entry ring.
pub fn encode_root_argument_cached(
    cache: &mut [(*const RootSignature, u32, u16); 4],
    next: &mut u8,
    alloc: &mut Allocator,
    root_sig: &RootSignature,
    staging: &[u64; 64],
) -> u64 {
    let rs_ptr = ptr::from_ref(root_sig);
    let qwords = (root_sig.upload_qwords() as usize).min(staging.len());
    let byte_len = qwords * size_of::<u64>();
    if !alloc.gpu_heap.is_null() && qwords > 0 {
        // SAFETY: `staging` holds at least `qwords` `u64` entries (`byte_len` bytes).
        let src_bytes =
            unsafe { core::slice::from_raw_parts(staging.as_ptr().cast::<u8>(), byte_len) };
        let matches = |entry: (*const RootSignature, u32, u16)| -> Option<u64> {
            if !ptr::eq(entry.0, rs_ptr) || usize::from(entry.2) != qwords {
                return None;
            }
            let entry_off = entry.1 as usize;
            if entry_off
                .checked_add(byte_len)
                .is_none_or(|end| end > alloc.gpu_heap_offset)
            {
                return None;
            }
            // SAFETY: `entry_off + byte_len <= alloc.gpu_heap_offset` lies inside `alloc.gpu_heap`.
            let entry_ptr = unsafe { alloc.gpu_heap.add(entry_off) };
            // SAFETY: `entry_ptr` points to `byte_len` bytes inside `alloc.gpu_heap`.
            let dst_bytes = unsafe { core::slice::from_raw_parts(entry_ptr, byte_len) };
            (dst_bytes == src_bytes).then_some(u64::from(entry.1))
        };
        let last_slot = usize::from(next.wrapping_sub(1)) & 3;
        if let Some(hit) = matches(cache[last_slot]) {
            return hit;
        }
        for (i, &entry) in cache.iter().enumerate() {
            if i != last_slot
                && let Some(hit) = matches(entry)
            {
                return hit;
            }
        }
    }
    let off = encode_root_argument(alloc, root_sig, staging, 1);
    if !alloc.gpu_heap.is_null()
        && qwords > 0
        && off
            .checked_add(byte_len)
            .is_some_and(|end| end == alloc.gpu_heap_offset)
        && let Ok(off_u32) = u32::try_from(off)
        && let Ok(qwords_u16) = u16::try_from(qwords)
    {
        let slot = usize::from(*next) & 3;
        cache[slot] = (rs_ptr, off_u32, qwords_u16);
        *next = next.wrapping_add(1);
    }
    off as u64
}

/// Uploads `root_sig`'s encoded static samplers to the GPU heap (`EncodeStaticSamplers`,
///
/// `d3d12_command_list.cpp:749`).
pub fn encode_static_samplers(alloc: &mut Allocator, root_sig: &RootSignature) -> usize {
    let samplers = root_sig.encoded_static_samplers();
    let byte_len = core::mem::size_of_val(samplers);
    let (ptr, offset) = alloc_gpu_heap(alloc, byte_len, 64);
    if !ptr.is_null() && !samplers.is_empty() {
        // SAFETY: `ptr` has `byte_len` writable bytes in `gpu_heap`.
        unsafe {
            ptr::copy_nonoverlapping(samplers.as_ptr().cast::<u8>(), ptr, byte_len);
        }
    }
    offset
}

/// Returns the cached GPU-heap offset of `root_sig`'s encoded static samplers.
pub fn encode_static_samplers_cached(
    list: &mut List,
    alloc: &mut Allocator,
    root_sig: &RootSignature,
) -> usize {
    let rs_ptr = ptr::from_ref(root_sig);
    for &(cached_rs, cached_off) in &list.static_sampler_cache {
        if !cached_rs.is_null() && ptr::eq(cached_rs, rs_ptr) {
            return usize::try_from(cached_off).unwrap_or(0);
        }
    }
    let offset = encode_static_samplers(alloc, root_sig);
    let slot = usize::from(list.static_sampler_cache_next) & 3;
    list.static_sampler_cache[slot] = (rs_ptr, offset as u64);
    list.static_sampler_cache_next = list.static_sampler_cache_next.wrapping_add(1);
    offset
}

/// Builds `count` vertex buffer binding tables in the GPU heap (`PopulateVertexBufferTable`,
///
/// `d3d12_command_list.cpp:374`).
pub fn populate_vertex_buffer_table(
    list: &mut List,
    count: usize,
    mut null_vb: u64,
) -> (usize, u32) {
    if list.pso_graphics.is_null() || list.allocator.is_null() {
        return (0, 0);
    }
    // SAFETY: `list.pso_graphics` is a valid `Graphics`.
    let slot_mask = unsafe { (*list.pso_graphics).slot_mask };
    if slot_mask == 0 {
        return (0, 0);
    }
    if count == 1
        && let Some((cached_mask, cached_off, cached_stride)) = list.gpu_vb_table_cache
        && cached_mask == slot_mask
    {
        return (usize::try_from(cached_off).unwrap_or(0), cached_stride);
    }
    let max_slot = (32 - slot_mask.leading_zeros()) as usize;
    let stride = (size_of::<VertexBufferEntry>() * max_slot).next_multiple_of(16);
    let total_bytes = stride.saturating_mul(count);
    // SAFETY: `list.allocator` is valid while recording.
    let alloc = unsafe { &mut *list.allocator };
    let (mapped, offset) = alloc_gpu_heap(alloc, total_bytes, 16);
    if mapped.is_null() {
        return (0, 0);
    }
    for i in 0..count {
        // SAFETY: `i * stride` is within the `total_bytes` slice allocated from `gpu_heap`.
        let entries = unsafe { mapped.add(i * stride) }
            .cast::<c_void>()
            .cast::<VertexBufferEntry>();
        let mut index = 0usize;
        for slot in 0..max_slot {
            if (slot_mask & (1u32 << slot)) == 0 {
                continue;
            }
            let (loc, vb_stride, size) = list.vertex_buffers[slot];
            let entry = if loc == 0 {
                if null_vb == 0 && !list.device.is_null() {
                    // SAFETY: `list.device` is a valid `Device`.
                    null_vb = unsafe { null::null_vertex_buffer(&*list.device) };
                }
                VertexBufferEntry {
                    buffer_handle: null_vb,
                    stride: 0,
                    length: 0,
                }
            } else {
                VertexBufferEntry {
                    buffer_handle: loc,
                    stride: vb_stride,
                    length: size,
                }
            };
            // SAFETY: `index < max_slot`, within the `i`-th table of `entries`.
            let dst = unsafe { entries.add(index) };
            // SAFETY: `dst` points to valid aligned `VertexBufferEntry` storage in `gpu_heap`.
            unsafe { ptr::write(dst, entry) };
            index += 1;
        }
    }
    let stride_u32 = u32::try_from(stride).unwrap_or(0);
    if count == 1 {
        list.gpu_vb_table_cache = Some((slot_mask, offset as u64, stride_u32));
    }
    (offset, stride_u32)
}

fn bind_render_fragment_heap_buffer(alloc: &mut Allocator, index: u8, offset: u64) {
    let buffer = alloc.gpu_heap_buffer.as_ref().map_or(0, Obj::handle);
    encode_render_cmd(
        alloc,
        WmtcmdRenderSetbuffer {
            r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer,
            offset,
            index,
        },
    );
}

fn bind_render_heap_buffer(
    alloc: &mut Allocator,
    geometry: bool,
    index: u8,
    offset: u64,
    vertex_input: bool,
    fragment: bool,
) {
    let buffer = alloc.gpu_heap_buffer.as_ref().map_or(0, Obj::handle);
    let first_stage = if geometry {
        WMT_RENDER_COMMAND_SET_OBJECT_BUFFER
    } else {
        WMT_RENDER_COMMAND_SET_VERTEX_BUFFER
    };
    encode_render_cmd(
        alloc,
        WmtcmdRenderSetbuffer {
            r#type: first_stage,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer,
            offset,
            index,
        },
    );
    if vertex_input {
        return;
    }
    if geometry {
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetbuffer {
                r#type: WMT_RENDER_COMMAND_SET_MESH_BUFFER,
                reserved: [0; 3],
                next: MemPtr::NULL,
                buffer,
                offset,
                index,
            },
        );
    }
    if fragment {
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetbuffer {
                r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER,
                reserved: [0; 3],
                next: MemPtr::NULL,
                buffer,
                offset,
                index,
            },
        );
    }
}

/// Core `PreDraw` implementation (`d3d12_command_list.cpp:410`).
pub fn pre_draw_with_options(
    list: &mut List,
    skip_resource_binding: bool,
    indexed: bool,
) -> DrawCallStatus {
    if list.allocator.is_null() {
        return DrawCallStatus::Invalid;
    }
    if !list.pso_graphics.is_null() {
        // SAFETY: `list.pso_graphics` is a valid `Graphics`.
        let pso_gfx = unsafe { &*list.pso_graphics };
        if pso_gfx.tessellation != patch_control_point_count(list.primitive_topology).is_some() {
            return DrawCallStatus::Invalid;
        }
    }
    // SAFETY: `list.allocator` is valid while recording.
    let alloc = unsafe { &mut *list.allocator };
    let current = alloc.encoder_current;
    let other_query_heap = list.active_visibility_offset != u64::MAX
        && list.render_pass_visibility_buffer != 0
        && !current.is_null()
        // SAFETY: `current` is non-null.
        && unsafe { (*current).kind == EncoderType::Render }
        // SAFETY: `current` is a `RenderEncoderData`.
        && unsafe { (*current.cast::<RenderEncoderData>()).visibility_buffer } != 0
        // SAFETY: `current` is a `RenderEncoderData`.
        && unsafe { (*current.cast::<RenderEncoderData>()).visibility_buffer }
            != list.render_pass_visibility_buffer;

    let need_new_pass = if current.is_null() || other_query_heap {
        true
    } else {
        // SAFETY: `current` is non-null.
        unsafe { (*current).kind != EncoderType::Render }
    };

    if need_new_pass {
        if !alloc.encoder_current.is_null() {
            alloc.invalidate_current_pass();
        }
        let render_ptr = alloc_cpu_heap(
            alloc,
            size_of::<RenderEncoderData>(),
            align_of::<RenderEncoderData>(),
        )
        .cast::<c_void>()
        .cast::<RenderEncoderData>();
        if render_ptr.is_null() {
            return DrawCallStatus::Invalid;
        }
        let mut pass = RenderEncoderData {
            base: EncoderData::new(EncoderType::Render, 0),
            colors: list.render_pass.colors.clone(),
            depth: list.render_pass.depth.clone(),
            stencil: list.render_pass.stencil.clone(),
            default_raster_sample_count: 0,
            render_target_array_length: list.render_pass.render_target_array_length,
            render_target_height: list.render_pass.render_target_height,
            render_target_width: list.render_pass.render_target_width,
            cmd_head: WmtcmdRenderNop {
                r#type: WMT_RENDER_COMMAND_NOP,
                reserved: [0; 3],
                next: MemPtr::NULL,
            },
            cmd_tail: ptr::null_mut(),
            dsv_planar_flags: list.render_pass.dsv_planar_flags,
            dsv_readonly_flags: list.render_pass.dsv_readonly_flags,
            dsv_explicit_discard: 0,
            render_target_count: list.render_pass.render_target_count,
            use_visibility_result: false,
            visibility_active: false,
            visibility_buffer: 0,
            visibility_buffer_key: ptr::null(),
            use_tessellation: false,
            use_geometry: false,
            has_non_adaptable_pso: false,
            has_ps: false,
            color_written_mask: 0,
            simultaneous_color_mask: list.render_pass.simultaneous_color_mask,
            simultaneous_dsv: list.render_pass.simultaneous_dsv,
            uav_writes: false,
            pre_raster_reads_uav: false,
            ps_reads_uav: false,
            vs_reads_texture: false,
            depth_read: false,
            depth_written: false,
            stencil_read: false,
            stencil_written: false,
            suspending_or_resuming: list.render_pass.suspending_or_resuming,
            dsv_read: list.render_pass.dsv_read,
            pso_sets: Vec::new(),
            pre_head: WmtcmdComputeNop {
                r#type: WMT_COMPUTE_COMMAND_NOP,
                reserved: [0; 3],
                next: MemPtr::NULL,
            },
            pre_tail: ptr::null_mut(),
        };
        pass.base.barriers = alloc.barriers;
        pass.base.barriers_last = alloc.barriers;
        pass.base.writes_unknown = list.render_pass.base.writes_unknown;
        pass.base.writes = list.render_pass.base.writes;
        pass.base.write_count = list.render_pass.base.write_count;

        if list.render_pass_state.active {
            for (slot, color) in pass.colors.iter_mut().enumerate() {
                if color.attachment.is_some()
                    && list.render_pass_state.color_load_override[slot] != WMT_LOAD_ACTION_LOAD
                {
                    color.load_action = list.render_pass_state.color_load_override[slot];
                }
            }
            if pass.depth.attachment.is_some()
                && list.render_pass_state.depth_load_override != WMT_LOAD_ACTION_LOAD
            {
                pass.depth.load_action = list.render_pass_state.depth_load_override;
            }
            if pass.stencil.attachment.is_some()
                && list.render_pass_state.stencil_load_override != WMT_LOAD_ACTION_LOAD
            {
                pass.stencil.load_action = list.render_pass_state.stencil_load_override;
            }
            list.render_pass_state.color_load_override = [WMT_LOAD_ACTION_LOAD; 8];
            list.render_pass_state.depth_load_override = WMT_LOAD_ACTION_LOAD;
            list.render_pass_state.stencil_load_override = WMT_LOAD_ACTION_LOAD;
        }
        if !list.discarded_resources.is_empty() {
            apply_discarded_resources(list, alloc, &mut pass);
        }

        // SAFETY: `render_ptr` points to freshly allocated aligned CPU heap storage.
        unsafe { ptr::write(render_ptr, pass) };
        // SAFETY: `render_ptr` was just initialized.
        let render = unsafe { &mut *render_ptr };
        render.cmd_tail = (&raw mut render.cmd_head).cast::<WmtcmdBase>();
        alloc.encoder_current = render_ptr.cast::<EncoderData>();
        list.inside_render_pass = true;
        list.bound_pso = 0;
        list.bound_dss = u64::MAX;
        list.bound_rasterizer = [u32::MAX; 7];
        list.bound_vb_slot_mask = u32::MAX;
        list.bound_geometry = false;
        list.bound_tessellation = false;

        if !alloc.encoder_last.is_null() {
            let folded = alloc.fold_clears(render);
            if folded > 0 {
                crate::count!("#clears folded", u64::from(folded));
            }
        }
        if render.base.write_count == 0 && render.dsv_planar_flags == 0 {
            let forced = if list.pso_graphics.is_null() {
                1
            } else {
                // SAFETY: `list.pso_graphics` is a valid `Graphics`.
                unsafe { (*list.pso_graphics).forced_sample_count }.max(1)
            };
            render.default_raster_sample_count = u8::try_from(forced).unwrap_or(1);
        }
        list.dirty_state.insert(
            DirtyFlags::VERTEX_BUFFERS
                | DirtyFlags::ROOT_ARGS
                | DirtyFlags::STATIC_SAMPLERS
                | DirtyFlags::VIEWPORT
                | DirtyFlags::SCISSOR
                | DirtyFlags::BLEND_FACTOR
                | DirtyFlags::STENCIL_REF
                | DirtyFlags::PSO
                | DirtyFlags::RASTERIZER,
        );
        list.dirty_state
            .remove(DirtyFlags::FRAGMENT_ROOT_ARGS | DirtyFlags::FRAGMENT_STATIC_SAMPLERS);
        if list.active_visibility_offset != u64::MAX {
            list.dirty_state.insert(DirtyFlags::VISIBILITY_BUFFER);
        }
    }

    if list.dirty_state.contains(DirtyFlags::VISIBILITY_BUFFER) {
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        let render = unsafe { &mut *alloc.encoder_current.cast::<RenderEncoderData>() };
        if list.active_visibility_offset != u64::MAX
            && list.render_pass_visibility_buffer != 0
            && render.visibility_buffer == 0
        {
            render.visibility_buffer = list.render_pass_visibility_buffer;
            let vis_key = ptr::with_exposed_provenance(
                usize::try_from(render.visibility_buffer).unwrap_or(0),
            );
            render.visibility_buffer_key = vis_key;
            render.use_visibility_result = true;
            alloc_writes(alloc, vis_key);
        }
        if render.visibility_buffer != 0 {
            let (mode, offset) = if list.active_visibility_offset == u64::MAX {
                render.visibility_active = false;
                (WMT_VISIBILITY_RESULT_MODE_DISABLED, 0)
            } else {
                render.visibility_active = true;
                let is_boolean = (list.active_visibility_offset & 1) != 0;
                let mode = if is_boolean {
                    WMT_VISIBILITY_RESULT_MODE_BOOLEAN
                } else {
                    WMT_VISIBILITY_RESULT_MODE_COUNTING
                };
                (mode, list.active_visibility_offset & !1u64)
            };
            encode_render_cmd(
                alloc,
                WmtcmdRenderSetvisibilitymode {
                    r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    offset,
                    mode,
                },
            );
        }
        list.dirty_state.remove(DirtyFlags::VISIBILITY_BUFFER);
    }

    if list.pso_graphics.is_null() {
        return DrawCallStatus::Invalid;
    }
    // SAFETY: `list.pso_graphics` is a valid `Graphics`.
    let pso_gfx = unsafe { &*list.pso_graphics };
    let geometry = pso_gfx.geometry;
    let tessellation = pso_gfx.tessellation;
    let mesh_pipeline = geometry || tessellation;
    let format = if !indexed {
        SM50_INDEX_BUFFER_FORMAT_NONE
    } else if list.index_buffer_format == u32::from(WMT_INDEX_TYPE_U_INT32) {
        SM50_INDEX_BUFFER_FORMAT_UINT32
    } else {
        SM50_INDEX_BUFFER_FORMAT_UINT16
    };
    let pso_handle = if geometry {
        let handle = pso_gfx.geometry_pipeline(topology::is_strip(list.primitive_topology), format);
        if handle == 0 {
            return DrawCallStatus::Invalid;
        }
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe { (*alloc.encoder_current.cast::<RenderEncoderData>()).use_geometry = true };
        handle
    } else if tessellation {
        let handle = pso_gfx.tessellation_pipeline(format);
        if handle == 0 {
            return DrawCallStatus::Invalid;
        }
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe { (*alloc.encoder_current.cast::<RenderEncoderData>()).use_tessellation = true };
        handle
    } else {
        pso_gfx.pso.as_ref().map_or(0, Obj::handle)
    };
    // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
    let dsv_write_ptr = unsafe {
        let render = &mut *alloc.encoder_current.cast::<RenderEncoderData>();
        render.has_ps |= pso_gfx.has_ps;
        render.color_written_mask |= pso_gfx.color_writes_mask;
        render.depth_read |= pso_gfx.depth_reads;
        render.depth_written |= pso_gfx.depth_writes;
        render.stencil_read |= pso_gfx.stencil_reads;
        render.stencil_written |= pso_gfx.stencil_writes;
        let writes_active_plane = (pso_gfx.depth_writes && (render.dsv_readonly_flags & 1) == 0)
            || (pso_gfx.stencil_writes && (render.dsv_readonly_flags & 2) == 0);
        if writes_active_plane {
            render
                .depth
                .attachment
                .as_ref()
                .or(render.stencil.attachment.as_ref())
                .map(TextureViewRef::descriptor_ptr)
        } else {
            None
        }
    };
    if let Some(dsv_ptr) = dsv_write_ptr {
        alloc.writes(dsv_ptr);
    }
    if pso_gfx.writes_uav {
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe { (*alloc.encoder_current.cast::<RenderEncoderData>()).uav_writes = true };
        purge_uav_discarded_resources(list, alloc);
    }
    if pso_gfx.pre_raster_reads_uav {
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe {
            (*alloc.encoder_current.cast::<RenderEncoderData>()).pre_raster_reads_uav = true;
        }
    }
    if pso_gfx.ps_reads_uav {
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe { (*alloc.encoder_current.cast::<RenderEncoderData>()).ps_reads_uav = true };
    }
    if pso_gfx.vs_reads_texture {
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        unsafe { (*alloc.encoder_current.cast::<RenderEncoderData>()).vs_reads_texture = true };
    }
    if geometry != list.bound_geometry || tessellation != list.bound_tessellation {
        list.bound_vb_slot_mask = u32::MAX;
        list.dirty_state.insert(
            DirtyFlags::VERTEX_BUFFERS | DirtyFlags::ROOT_ARGS | DirtyFlags::STATIC_SAMPLERS,
        );
        list.bound_geometry = geometry;
        list.bound_tessellation = tessellation;
    }
    if pso_handle != list.bound_pso {
        list.dirty_state.insert(DirtyFlags::PSO);
    }

    if list.dirty_state.contains(DirtyFlags::PSO) {
        alloc.keep_pso(pso_handle);
        let cmd_ptr = encode_render_cmd(
            alloc,
            WmtcmdRenderSetpso {
                r#type: WMT_RENDER_COMMAND_SET_PSO,
                reserved: [0; 3],
                next: MemPtr::NULL,
                pso: pso_handle,
            },
        );
        if settings().enabled(Flags::MERGE_SUPERSET) {
            // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
            let render = unsafe { &mut *alloc.encoder_current.cast::<RenderEncoderData>() };
            if geometry
                || tessellation
                || pso_handle == 0
                || pso_gfx
                    .icb_recipe
                    .as_ref()
                    .is_none_or(|r| r.dual_source_blending)
            {
                render.has_non_adaptable_pso = true;
            } else if let Some(recipe) = pso_gfx.icb_recipe.as_ref() {
                render.pso_sets.push((cmd_ptr, Arc::clone(recipe)));
            }
        }
        list.bound_pso = pso_handle;
        if mesh_pipeline {
            let buffer = alloc.gpu_heap_buffer.as_ref().map_or(0, Obj::handle);
            encode_render_cmd(
                alloc,
                WmtcmdRenderSetbuffer {
                    r#type: WMT_RENDER_COMMAND_SET_OBJECT_BUFFER,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    buffer,
                    offset: 0,
                    index: u8::try_from(SM50_BINDING_INDEX_DRAW_ARGUMENTS).unwrap_or(0),
                },
            );
        }
        // SAFETY: `alloc.encoder_current` is the active `RenderEncoderData`.
        let (dsv_planar, dsv_ro) = unsafe {
            let r = &*alloc.encoder_current.cast::<RenderEncoderData>();
            (
                u32::from(r.dsv_planar_flags),
                u32::from(r.dsv_readonly_flags),
            )
        };
        let dss_handle = pso_gfx.depth_stencil_state(dsv_planar, dsv_ro);
        if dss_handle != list.bound_dss {
            encode_render_cmd(
                alloc,
                WmtcmdRenderSetdepthstencilstate {
                    r#type: WMT_RENDER_COMMAND_SET_DEPTH_STENCIL_STATE,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    depth_stencil_state: dss_handle,
                },
            );
            list.bound_dss = dss_handle;
        }
    }
    if list
        .dirty_state
        .intersects(DirtyFlags::PSO | DirtyFlags::RASTERIZER)
    {
        let (depth_bias, depth_bias_clamp, slope_scale) = list.dynamic_depth_bias.unwrap_or((
            pso_gfx.depth_bias,
            pso_gfx.depth_bias_clamp,
            pso_gfx.slope_scale,
        ));
        let rast_key = [
            pso_gfx.fill_mode,
            pso_gfx.cull_mode,
            pso_gfx.depth_clip_mode,
            pso_gfx.winding,
            depth_bias.to_bits(),
            slope_scale.to_bits(),
            depth_bias_clamp.to_bits(),
        ];
        if rast_key != list.bound_rasterizer {
            encode_render_cmd(
                alloc,
                WmtcmdRenderSetrasterizerstate {
                    r#type: WMT_RENDER_COMMAND_SET_RASTERIZER_STATE,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    fill_mode: u8::try_from(pso_gfx.fill_mode).unwrap_or(0),
                    cull_mode: u8::try_from(pso_gfx.cull_mode).unwrap_or(0),
                    depth_clip_mode: u8::try_from(pso_gfx.depth_clip_mode).unwrap_or(0),
                    winding: u8::try_from(pso_gfx.winding).unwrap_or(0),
                    depth_bias,
                    scole_scale: slope_scale,
                    depth_bias_clamp,
                },
            );
            list.bound_rasterizer = rast_key;
        }
        list.dirty_state.remove(DirtyFlags::RASTERIZER);
    }
    list.dirty_state.remove(DirtyFlags::PSO);

    if list.dirty_state.contains(DirtyFlags::VERTEX_BUFFERS) {
        let slot_mask = pso_gfx.slot_mask;
        let (offset, stride) = populate_vertex_buffer_table(list, 1, 0);
        if stride != 0 {
            bind_render_heap_buffer(
                alloc,
                mesh_pipeline,
                u8::try_from(SM50_BINDING_INDEX_VERTEX_BUFFER).unwrap_or(0),
                offset as u64,
                true,
                false,
            );
        }
        list.bound_vb_slot_mask = slot_mask;
        list.dirty_state.remove(DirtyFlags::VERTEX_BUFFERS);
    }

    if list.dirty_state.contains(DirtyFlags::ROOT_ARGS) && !skip_resource_binding {
        if list.root_sig_graphics.is_null() {
            list.dirty_state.remove(DirtyFlags::FRAGMENT_ROOT_ARGS);
        } else {
            // SAFETY: `list.root_sig_graphics` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_graphics };
            let offset = if let Some((cached_rs, cached_off)) = list.gpu_graphics_root_args_offset
                && ptr::eq(cached_rs, rs)
            {
                cached_off
            } else {
                let off = encode_root_argument_cached(
                    &mut list.gpu_graphics_root_cache,
                    &mut list.gpu_graphics_root_cache_next,
                    alloc,
                    rs,
                    &list.root_args_graphics,
                );
                list.gpu_graphics_root_args_offset = Some((ptr::from_ref(rs), off));
                off
            };
            bind_render_heap_buffer(
                alloc,
                mesh_pipeline,
                u8::try_from(SM50_BINDING_INDEX_ROOT_ARGUMENTS).unwrap_or(0),
                offset,
                false,
                pso_gfx.has_ps,
            );
            list.dirty_state
                .set(DirtyFlags::FRAGMENT_ROOT_ARGS, !pso_gfx.has_ps);
        }
        list.dirty_state.remove(DirtyFlags::ROOT_ARGS);
    } else if pso_gfx.has_ps
        && list.dirty_state.contains(DirtyFlags::FRAGMENT_ROOT_ARGS)
        && !skip_resource_binding
    {
        if !list.root_sig_graphics.is_null() {
            // SAFETY: `list.root_sig_graphics` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_graphics };
            let offset = if let Some((cached_rs, cached_off)) = list.gpu_graphics_root_args_offset
                && ptr::eq(cached_rs, rs)
            {
                cached_off
            } else {
                let off = encode_root_argument_cached(
                    &mut list.gpu_graphics_root_cache,
                    &mut list.gpu_graphics_root_cache_next,
                    alloc,
                    rs,
                    &list.root_args_graphics,
                );
                list.gpu_graphics_root_args_offset = Some((ptr::from_ref(rs), off));
                off
            };
            bind_render_fragment_heap_buffer(
                alloc,
                u8::try_from(SM50_BINDING_INDEX_ROOT_ARGUMENTS).unwrap_or(0),
                offset,
            );
        }
        list.dirty_state.remove(DirtyFlags::FRAGMENT_ROOT_ARGS);
    }

    if list.dirty_state.contains(DirtyFlags::STATIC_SAMPLERS) && !skip_resource_binding {
        if list.root_sig_graphics.is_null() {
            list.dirty_state
                .remove(DirtyFlags::FRAGMENT_STATIC_SAMPLERS);
        } else {
            // SAFETY: `list.root_sig_graphics` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_graphics };
            if rs.encoded_static_samplers().is_empty() {
                list.dirty_state
                    .remove(DirtyFlags::FRAGMENT_STATIC_SAMPLERS);
            } else {
                let offset = encode_static_samplers_cached(list, alloc, rs);
                bind_render_heap_buffer(
                    alloc,
                    mesh_pipeline,
                    u8::try_from(SM50_BINDING_INDEX_STATIC_SAMPLERS).unwrap_or(0),
                    offset as u64,
                    false,
                    pso_gfx.has_ps,
                );
                list.dirty_state
                    .set(DirtyFlags::FRAGMENT_STATIC_SAMPLERS, !pso_gfx.has_ps);
            }
        }
        list.dirty_state.remove(DirtyFlags::STATIC_SAMPLERS);
    } else if pso_gfx.has_ps
        && list
            .dirty_state
            .contains(DirtyFlags::FRAGMENT_STATIC_SAMPLERS)
        && !skip_resource_binding
    {
        if !list.root_sig_graphics.is_null() {
            // SAFETY: `list.root_sig_graphics` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_graphics };
            if !rs.encoded_static_samplers().is_empty() {
                let offset = encode_static_samplers_cached(list, alloc, rs);
                bind_render_fragment_heap_buffer(
                    alloc,
                    u8::try_from(SM50_BINDING_INDEX_STATIC_SAMPLERS).unwrap_or(0),
                    offset as u64,
                );
            }
        }
        list.dirty_state
            .remove(DirtyFlags::FRAGMENT_STATIC_SAMPLERS);
    }

    if list.dirty_state.contains(DirtyFlags::VIEWPORT) {
        let vp_count = usize::from(list.viewport_count);
        let vp_bytes = vp_count * size_of::<WMTViewport>();
        let vp_ptr = if vp_count > 0 {
            let p = alloc_cpu_heap(alloc, vp_bytes, align_of::<WMTViewport>())
                .cast::<c_void>()
                .cast::<WMTViewport>();
            if !p.is_null() {
                // SAFETY: `p` has space for `vp_count` `WMTViewport` elements in `cpu_heap`.
                unsafe { ptr::copy_nonoverlapping(list.viewports.as_ptr(), p, vp_count) };
            }
            p.cast::<u8>()
        } else {
            ptr::null_mut()
        };
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetviewports {
                r#type: WMT_RENDER_COMMAND_SET_VIEWPORTS,
                reserved: [0; 3],
                next: MemPtr::NULL,
                viewports: MemPtr::from_ptr(vp_ptr),
                viewport_count: list.viewport_count,
            },
        );
        list.dirty_state.remove(DirtyFlags::VIEWPORT);
    }

    if list.dirty_state.contains(DirtyFlags::SCISSOR) {
        let vp_count = usize::from(list.viewport_count);
        let sc_count = usize::from(list.scissor_rect_count);
        let sc_bytes = vp_count * size_of::<WMTScissorRect>();
        let sc_ptr = if vp_count > 0 {
            let p = alloc_cpu_heap(alloc, sc_bytes, align_of::<WMTScissorRect>())
                .cast::<c_void>()
                .cast::<WMTScissorRect>();
            if !p.is_null() {
                for (i, &sc) in list.scissor_rects[..vp_count].iter().enumerate() {
                    let rect = if i < sc_count {
                        sc
                    } else {
                        WMTScissorRect {
                            x: 0,
                            y: 0,
                            width: MAX_SCISSOR_DIM,
                            height: MAX_SCISSOR_DIM,
                        }
                    };
                    // SAFETY: `i < vp_count` within `p`.
                    let dst = unsafe { p.add(i) };
                    // SAFETY: `dst` points to valid aligned `WMTScissorRect` storage in `cpu_heap`.
                    unsafe { ptr::write(dst, rect) };
                }
            }
            p.cast::<u8>()
        } else {
            ptr::null_mut()
        };
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetscissorrects {
                r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECTS,
                reserved: [0; 3],
                next: MemPtr::NULL,
                scissor_rects: MemPtr::from_ptr(sc_ptr),
                rect_count: list.viewport_count,
            },
        );
        list.dirty_state.remove(DirtyFlags::SCISSOR);
    }

    if list.dirty_state.contains(DirtyFlags::BLEND_FACTOR) {
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetblendcolor {
                r#type: WMT_RENDER_COMMAND_SET_BLEND_FACTOR,
                reserved: [0; 3],
                next: MemPtr::NULL,
                red: list.blend_factor[0],
                green: list.blend_factor[1],
                blue: list.blend_factor[2],
                alpha: list.blend_factor[3],
                stencil_ref: 0,
            },
        );
        list.dirty_state.remove(DirtyFlags::BLEND_FACTOR);
    }

    if list.dirty_state.contains(DirtyFlags::STENCIL_REF) {
        encode_render_cmd(
            alloc,
            WmtcmdRenderSetstencilref {
                r#type: WMT_RENDER_COMMAND_SET_STENCIL_REF,
                reserved: [0; 3],
                next: MemPtr::NULL,
                stencil_ref: u8::try_from(list.stencil_ref & 0xff).unwrap_or(0),
            },
        );
        list.dirty_state.remove(DirtyFlags::STENCIL_REF);
    }

    if geometry {
        DrawCallStatus::Geometry
    } else if tessellation {
        DrawCallStatus::Tessellation
    } else {
        DrawCallStatus::Valid
    }
}

/// Flushes dirty graphics state into the active [`RenderEncoderData`] (`PreDraw`,
///
/// `d3d12_command_list.cpp:410`).
pub fn pre_draw(list: &mut List) -> DrawCallStatus {
    pre_draw_with_options(list, false, false)
}

/// Core `PreDispatch` implementation (`d3d12_command_list.cpp:757`).
pub fn pre_dispatch_with_options(list: &mut List, skip_resource_binding: bool) -> DrawCallStatus {
    if list.allocator.is_null() {
        return DrawCallStatus::Invalid;
    }
    // SAFETY: `list.allocator` is valid while recording.
    let alloc = unsafe { &mut *list.allocator };
    purge_uav_discarded_resources(list, alloc);
    let need_new_pass = if alloc.encoder_current.is_null() {
        true
    } else {
        // SAFETY: `alloc.encoder_current` is non-null.
        unsafe { (*alloc.encoder_current).kind != EncoderType::Compute }
    };
    if need_new_pass {
        if !alloc.encoder_current.is_null() {
            alloc.invalidate_current_pass();
        }
        list.inside_render_pass = false;
        let compute_ptr = alloc_cpu_heap(
            alloc,
            size_of::<ComputeEncoderData>(),
            align_of::<ComputeEncoderData>(),
        )
        .cast::<c_void>()
        .cast::<ComputeEncoderData>();
        if compute_ptr.is_null() {
            return DrawCallStatus::Invalid;
        }
        let mut base = EncoderData::new(EncoderType::Compute, 0);
        base.barriers = alloc.barriers;
        base.barriers_last = alloc.barriers;
        base.writes_unknown = false;
        let pass = ComputeEncoderData {
            base,
            cmd_head: WmtcmdComputeNop {
                r#type: WMT_COMPUTE_COMMAND_NOP,
                reserved: [0; 3],
                next: MemPtr::NULL,
            },
            cmd_tail: ptr::null_mut(),
            emitted_barrier_scopes: 0xFF,
            last_barrier_cmd: ptr::null_mut(),
        };
        // SAFETY: `compute_ptr` points to freshly allocated aligned CPU heap storage.
        unsafe { ptr::write(compute_ptr, pass) };
        // SAFETY: `compute_ptr` was just initialized.
        let compute = unsafe { &mut *compute_ptr };
        compute.cmd_tail = (&raw mut compute.cmd_head).cast::<WmtcmdBase>();
        alloc.encoder_current = compute_ptr.cast::<EncoderData>();
        list.dirty_state.insert(
            DirtyFlags::COMPUTE_ROOT_ARGS | DirtyFlags::COMPUTE_STATIC_SAMPLERS | DirtyFlags::PSO,
        );
    }

    if list.pso_compute.is_null() {
        return DrawCallStatus::Invalid;
    }
    // SAFETY: `list.pso_compute` is a valid `Compute`.
    let pso_comp = unsafe { &*list.pso_compute };

    if list.dirty_state.contains(DirtyFlags::PSO) {
        let pso_handle = pso_comp.pso.as_ref().map_or(0, Obj::handle);
        alloc.keep_pso(pso_handle);
        encode_compute_cmd(
            alloc,
            WmtcmdComputeSetpso {
                r#type: WMT_COMPUTE_COMMAND_SET_PSO,
                reserved: [0; 3],
                next: MemPtr::NULL,
                pso: pso_handle,
                threadgroup_size: pso_comp.threadgroup_size,
            },
        );
        list.dirty_state.remove(DirtyFlags::PSO);
    }

    let gpu_buf = alloc.gpu_heap_buffer.as_ref().map_or(0, Obj::handle);

    if list.dirty_state.contains(DirtyFlags::COMPUTE_ROOT_ARGS) && !skip_resource_binding {
        if !list.root_sig_compute.is_null() {
            // SAFETY: `list.root_sig_compute` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_compute };
            let offset = if let Some((cached_rs, cached_off)) = list.gpu_compute_root_args_offset
                && ptr::eq(cached_rs, rs)
            {
                cached_off
            } else {
                let off = encode_root_argument_cached(
                    &mut list.gpu_compute_root_cache,
                    &mut list.gpu_compute_root_cache_next,
                    alloc,
                    rs,
                    &list.root_args_compute,
                );
                list.gpu_compute_root_args_offset = Some((ptr::from_ref(rs), off));
                off
            };
            encode_compute_cmd(
                alloc,
                WmtcmdComputeSetbuffer {
                    r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    buffer: gpu_buf,
                    offset,
                    index: u8::try_from(SM50_BINDING_INDEX_ROOT_ARGUMENTS).unwrap_or(0),
                },
            );
        }
        list.dirty_state.remove(DirtyFlags::COMPUTE_ROOT_ARGS);
    }

    if list
        .dirty_state
        .contains(DirtyFlags::COMPUTE_STATIC_SAMPLERS)
        && !skip_resource_binding
    {
        if !list.root_sig_compute.is_null() {
            // SAFETY: `list.root_sig_compute` is a valid `RootSignature`.
            let rs = unsafe { &*list.root_sig_compute };
            if !rs.encoded_static_samplers().is_empty() {
                let offset = encode_static_samplers_cached(list, alloc, rs);
                encode_compute_cmd(
                    alloc,
                    WmtcmdComputeSetbuffer {
                        r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        buffer: gpu_buf,
                        offset: offset as u64,
                        index: u8::try_from(SM50_BINDING_INDEX_STATIC_SAMPLERS).unwrap_or(0),
                    },
                );
            }
        }
        list.dirty_state.remove(DirtyFlags::COMPUTE_STATIC_SAMPLERS);
    }

    DrawCallStatus::Valid
}

/// Flushes dirty compute state into the active [`ComputeEncoderData`] (`PreDispatch`,
///
/// `d3d12_command_list.cpp:757`).
pub fn pre_dispatch(list: &mut List) -> DrawCallStatus {
    pre_dispatch_with_options(list, false)
}

/// `ID3D12GraphicsCommandList::DrawInstanced` (`d3d12_command_list.cpp:661`).
///
/// # Safety
///
/// `this` is a valid `List` pointer.
pub unsafe fn draw_instanced(
    this: *mut c_void,
    vertex_count_per_instance: u32,
    instance_count: u32,
    start_vertex_location: u32,
    start_instance_location: u32,
) {
    crate::scope!("list.DrawInstanced");
    if this.is_null() || vertex_count_per_instance == 0 || instance_count == 0 {
        return;
    }
    // SAFETY: `this` is a live `List`.
    let list = unsafe { &mut *this.cast::<List>() };
    let Some((primitive_type, _cp_count)) = topology::draw_primitive(list.primitive_topology)
    else {
        return;
    };
    let status = pre_draw_with_options(list, false, false);
    if status == DrawCallStatus::Invalid {
        return;
    }
    // SAFETY: `list.allocator` is valid after `pre_draw_with_options` succeeded.
    let alloc = unsafe { &mut *list.allocator };
    if status == DrawCallStatus::Geometry {
        let (vertex_per_warp, increment) = geometry_warp(list.primitive_topology);
        if increment == 0 {
            return;
        }
        let (args_ptr, offset) = alloc_gpu_heap(alloc, size_of::<D3d12DrawArguments>(), 32);
        if args_ptr.is_null() {
            return;
        }
        let dst = args_ptr.cast::<c_void>().cast::<D3d12DrawArguments>();
        // SAFETY: `dst` points to 32-byte aligned storage for `D3d12DrawArguments` in `gpu_heap`.
        unsafe {
            ptr::write(
                dst,
                D3d12DrawArguments {
                    vertex_count_per_instance,
                    instance_count,
                    start_vertex_location,
                    start_instance_location,
                },
            );
        }
        encode_render_cmd(
            alloc,
            WmtcmdRenderDxmtGeometryDraw {
                r#type: WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW,
                reserved: [0; 3],
                next: MemPtr::NULL,
                draw_arguments_offset: offset as u64,
                warp_count: (vertex_count_per_instance - 1) / increment + 1,
                instance_count,
                vertex_per_warp,
            },
        );
        return;
    }
    if status == DrawCallStatus::Tessellation {
        let Some(control_point_count) = patch_control_point_count(list.primitive_topology) else {
            return;
        };
        let patch_count = vertex_count_per_instance / control_point_count;
        if patch_count == 0 {
            return;
        }
        // SAFETY: `list.pso_graphics` is non-null and live after `pre_draw_with_options`.
        let (threads_per_patch, patch_per_group) = unsafe {
            let pso = &*list.pso_graphics;
            (pso.threads_per_patch.max(1), pso.patch_per_group.max(1))
        };
        let (args_ptr, offset) = alloc_gpu_heap(alloc, size_of::<D3d12DrawArguments>(), 32);
        if args_ptr.is_null() {
            return;
        }
        let dst = args_ptr.cast::<c_void>().cast::<D3d12DrawArguments>();
        // SAFETY: `dst` points to 32-byte aligned storage for `D3d12DrawArguments` in `gpu_heap`.
        unsafe {
            ptr::write(
                dst,
                D3d12DrawArguments {
                    vertex_count_per_instance,
                    instance_count,
                    start_vertex_location,
                    start_instance_location,
                },
            );
        }
        encode_render_cmd(
            alloc,
            WmtcmdRenderDxmtTessellationMeshDraw {
                r#type: WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW,
                reserved: [0; 3],
                next: MemPtr::NULL,
                draw_arguments_offset: offset as u64,
                instance_count,
                threads_per_patch,
                patch_per_group,
                patch_per_mesh_instance: patch_count.div_ceil(patch_per_group),
            },
        );
        return;
    }

    encode_render_cmd(
        alloc,
        WmtcmdRenderDraw {
            r#type: WMT_RENDER_COMMAND_DRAW,
            reserved: [0; 3],
            next: MemPtr::NULL,
            primitive_type,
            vertex_start: u64::from(start_vertex_location),
            vertex_count: u64::from(vertex_count_per_instance),
            instance_count,
            base_instance: start_instance_location,
        },
    );
}

/// `ID3D12GraphicsCommandList::DrawIndexedInstanced` (`d3d12_command_list.cpp:696`).
///
/// # Safety
///
/// `this` is a valid `List` pointer.
pub unsafe fn draw_indexed_instanced(
    this: *mut c_void,
    index_count_per_instance: u32,
    instance_count: u32,
    start_index_location: u32,
    base_vertex_location: i32,
    start_instance_location: u32,
) {
    crate::scope!("list.DrawIndexedInstanced");
    if this.is_null() || index_count_per_instance == 0 || instance_count == 0 {
        return;
    }
    // SAFETY: `this` is a live `List`.
    let list = unsafe { &mut *this.cast::<List>() };
    if list.index_buffer == 0 {
        return;
    }
    let Some((primitive_type, _cp_count)) = topology::draw_primitive(list.primitive_topology)
    else {
        return;
    };
    let status = pre_draw_with_options(list, false, true);
    if status == DrawCallStatus::Invalid {
        return;
    }
    // SAFETY: `list.allocator` is valid after `pre_draw_with_options` succeeded.
    let alloc = unsafe { &mut *list.allocator };
    if status == DrawCallStatus::Geometry {
        let (vertex_per_warp, increment) = geometry_warp(list.primitive_topology);
        if increment == 0 {
            return;
        }
        let (args_ptr, offset) = alloc_gpu_heap(alloc, size_of::<D3d12DrawIndexedArguments>(), 32);
        if args_ptr.is_null() {
            return;
        }
        let dst = args_ptr
            .cast::<c_void>()
            .cast::<D3d12DrawIndexedArguments>();
        // SAFETY: `dst` points to 32-byte aligned storage for `D3d12DrawIndexedArguments`.
        unsafe {
            ptr::write(
                dst,
                D3d12DrawIndexedArguments {
                    index_count_per_instance,
                    instance_count,
                    start_index_location,
                    base_vertex_location,
                    start_instance_location,
                },
            );
        }
        encode_render_cmd(
            alloc,
            WmtcmdRenderDxmtGeometryDrawIndexed {
                r#type: WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED,
                reserved: [0; 3],
                next: MemPtr::NULL,
                draw_arguments_offset: offset as u64,
                index_buffer: list.index_buffer,
                index_buffer_offset: list.index_buffer_offset,
                warp_count: (index_count_per_instance - 1) / increment + 1,
                instance_count,
                vertex_per_warp,
            },
        );
        return;
    }
    if status == DrawCallStatus::Tessellation {
        let Some(control_point_count) = patch_control_point_count(list.primitive_topology) else {
            return;
        };
        let patch_count = index_count_per_instance / control_point_count;
        if patch_count == 0 {
            return;
        }
        // SAFETY: `list.pso_graphics` is non-null and live after `pre_draw_with_options`.
        let (threads_per_patch, patch_per_group) = unsafe {
            let pso = &*list.pso_graphics;
            (pso.threads_per_patch.max(1), pso.patch_per_group.max(1))
        };
        let (args_ptr, offset) = alloc_gpu_heap(alloc, size_of::<D3d12DrawIndexedArguments>(), 32);
        if args_ptr.is_null() {
            return;
        }
        let dst = args_ptr
            .cast::<c_void>()
            .cast::<D3d12DrawIndexedArguments>();
        // SAFETY: `dst` points to 32-byte aligned storage for `D3d12DrawIndexedArguments`.
        unsafe {
            ptr::write(
                dst,
                D3d12DrawIndexedArguments {
                    index_count_per_instance,
                    instance_count,
                    start_index_location,
                    base_vertex_location,
                    start_instance_location,
                },
            );
        }
        encode_render_cmd(
            alloc,
            WmtcmdRenderDxmtTessellationMeshDrawIndexed {
                r#type: WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED,
                reserved: [0; 3],
                next: MemPtr::NULL,
                draw_arguments_offset: offset as u64,
                index_buffer: list.index_buffer,
                index_buffer_offset: list.index_buffer_offset,
                instance_count,
                threads_per_patch,
                patch_per_group,
                patch_per_mesh_instance: patch_count.div_ceil(patch_per_group),
            },
        );
        return;
    }

    let index_stride: u64 = if list.index_buffer_format == u32::from(WMT_INDEX_TYPE_U_INT32) {
        4
    } else {
        2
    };
    encode_render_cmd(
        alloc,
        WmtcmdRenderDrawIndexed {
            r#type: WMT_RENDER_COMMAND_DRAW_INDEXED,
            reserved: [0; 3],
            next: MemPtr::NULL,
            primitive_type,
            index_type: u8::try_from(list.index_buffer_format).unwrap_or(0),
            index_count: u64::from(index_count_per_instance),
            index_buffer: list.index_buffer,
            index_buffer_offset: list
                .index_buffer_offset
                .saturating_add(u64::from(start_index_location) * index_stride),
            instance_count,
            base_vertex: base_vertex_location,
            base_instance: start_instance_location,
        },
    );
}

/// `ID3D12GraphicsCommandList::Dispatch` (`d3d12_command_list.cpp:809`).
///
/// # Safety
///
/// `this` is a valid `List` pointer.
pub unsafe fn dispatch(this: *mut c_void, x: u32, y: u32, z: u32) {
    crate::scope!("list.Dispatch");
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is a live `List`.
    let list = unsafe { &mut *this.cast::<List>() };
    if pre_dispatch_with_options(list, false) == DrawCallStatus::Invalid {
        return;
    }
    // SAFETY: `list.allocator` is valid after `pre_dispatch_with_options` succeeded.
    let alloc = unsafe { &mut *list.allocator };
    encode_compute_cmd(
        alloc,
        WmtcmdComputeDispatch {
            r#type: WMT_COMPUTE_COMMAND_DISPATCH,
            reserved: [0; 3],
            next: MemPtr::NULL,
            size: WMTSize {
                width: u64::from(x),
                height: u64::from(y),
                depth: u64::from(z),
            },
        },
    );
}

/// `ID3D12GraphicsCommandList4::InitializeMetaCommand` (`d3d12_command_list.cpp:2292`).
///
/// # Safety
///
/// `this`, `meta_command`, and `initialization_parameters_data` are caller-supplied pointers.
pub unsafe fn initialize_meta_command(
    _this: *mut c_void,
    _meta_command: *mut c_void,
    _initialization_parameters_data: *const c_void,
    _initialization_parameters_data_size_in_bytes: usize,
) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.InitializeMetaCommand");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!(
            "InitializeMetaCommand: meta commands not supported (EnumerateMetaCommands reports none)"
        );
    }
}

/// `ID3D12GraphicsCommandList4::ExecuteMetaCommand` (`d3d12_command_list.cpp:2298`).
///
/// # Safety
///
/// `this`, `meta_command`, and `execution_parameters_data` are caller-supplied pointers.
pub unsafe fn execute_meta_command(
    _this: *mut c_void,
    _meta_command: *mut c_void,
    _execution_parameters_data: *const c_void,
    _execution_parameters_data_size_in_bytes: usize,
) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.ExecuteMetaCommand");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!(
            "ExecuteMetaCommand: meta commands not supported (EnumerateMetaCommands reports none)"
        );
    }
}

/// `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure`
///
/// (`d3d12_command_list.cpp:2304`).
///
/// # Safety
///
/// `this`, `desc`, and `postbuild_info_descs` are caller-supplied pointers.
pub unsafe fn build_raytracing_acceleration_structure(
    _this: *mut c_void,
    _desc: *const c_void,
    _num_postbuild_info_descs: u32,
    _postbuild_info_descs: *const c_void,
) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.BuildRaytracingAccelerationStructure");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!(
            "BuildRaytracingAccelerationStructure: ray tracing not supported (RaytracingTier NOT_SUPPORTED)"
        );
    }
}

/// `ID3D12GraphicsCommandList4::EmitRaytracingAccelerationStructurePostbuildInfo`
///
/// (`d3d12_command_list.cpp:2313`).
///
/// # Safety
///
/// `this`, `desc`, and `source_acceleration_structure_data` are caller-supplied pointers.
pub unsafe fn emit_raytracing_acceleration_structure_postbuild_info(
    _this: *mut c_void,
    _desc: *const c_void,
    _num_source_acceleration_structures: u32,
    _source_acceleration_structure_data: *const u64,
) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.EmitRaytracingAccelerationStructurePostbuildInfo");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!(
            "EmitRaytracingAccelerationStructurePostbuildInfo: ray tracing not supported (RaytracingTier NOT_SUPPORTED)"
        );
    }
}

/// `ID3D12GraphicsCommandList4::CopyRaytracingAccelerationStructure`
///
/// (`d3d12_command_list.cpp:2322`).
///
/// # Safety
///
/// `this` is a valid `List` pointer.
pub unsafe fn copy_raytracing_acceleration_structure(
    _this: *mut c_void,
    _dest_acceleration_structure_data: u64,
    _source_acceleration_structure_data: u64,
    _mode: u32,
) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.CopyRaytracingAccelerationStructure");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!(
            "CopyRaytracingAccelerationStructure: ray tracing not supported (RaytracingTier NOT_SUPPORTED)"
        );
    }
}

/// `ID3D12GraphicsCommandList4::DispatchRays` (`d3d12_command_list.cpp:2337`).
///
/// # Safety
///
/// `this` and `desc` are caller-supplied pointers.
pub unsafe fn dispatch_rays(_this: *mut c_void, _desc: *const c_void) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.DispatchRays");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!("DispatchRays: ray tracing not supported (RaytracingTier NOT_SUPPORTED)");
    }
}

/// `ID3D12GraphicsCommandList6::DispatchMesh` (`d3d12_command_list.cpp:2357`).
///
/// # Safety
///
/// `this` is a valid `List` pointer.
pub unsafe fn dispatch_mesh(_this: *mut c_void, _x: u32, _y: u32, _z: u32) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    crate::scope!("list.DispatchMesh");
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::warn!("DispatchMesh: mesh shaders not supported (MeshShaderTier NOT_SUPPORTED)");
    }
}

#[cfg(test)]
mod tests;
