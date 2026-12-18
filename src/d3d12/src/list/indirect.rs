//! `ExecuteIndirect` (`d3d12_command_list.cpp:1992`): fast direct path and ICB resolver path.

use core::{ffi::c_void, mem::size_of, ptr};
use std::sync::Arc;

use dxmt_core::{
    settings::{Flags, settings},
    topology,
};
use dxmt_util::dxgi_consts::{DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT};
use winemetal_wire::{
    MemPtr, WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT, WMT_INDEX_TYPE_U_INT32,
    WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT, WMT_RENDER_COMMAND_DRAW_INDIRECT, WmtcmdBase,
    WmtcmdComputeDispatchIndirect, WmtcmdRenderDrawIndexedIndirect, WmtcmdRenderDrawIndirect,
};

use crate::{
    abi::list_ops::{
        D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
    },
    allocator::Allocator,
    command_signature::CommandSignature,
    device,
    encoder::{BarrierOpacity, EncoderType, RenderEncoderData},
    list::{DrawCallStatus, List},
    resource::Resource,
    root_signature::object::RootSignature,
};

const DISPATCH_ARGUMENTS_SIZE: u64 = 12;

fn can_use_native_compute_dispatch(
    indirect_without_icb: bool,
    sig: &CommandSignature,
    max_command_count: u32,
    argument_buffer_offset: u64,
    count_buffer_is_null: bool,
    arg_buf_len: u64,
    arg_buf_handle: u64,
) -> bool {
    if !indirect_without_icb
        || sig.update_root_arguments
        || sig.update_vertex_buffers
        || sig.update_index_buffer
        || !count_buffer_is_null
        || max_command_count == 0
        || (max_command_count > 1 && u64::from(sig.byte_stride) < DISPATCH_ARGUMENTS_SIZE)
        || arg_buf_handle == 0
        || (argument_buffer_offset & 3) != 0
        || (sig.byte_stride & 3) != 0
    {
        return false;
    }
    let span = u64::from(max_command_count - 1) * u64::from(sig.byte_stride);
    let Some(last_off) = argument_buffer_offset.checked_add(span) else {
        return false;
    };
    let Some(last_end) = last_off.checked_add(DISPATCH_ARGUMENTS_SIZE) else {
        return false;
    };
    last_end <= arg_buf_len
}

#[repr(C)]
struct VertexBufferEntry {
    buffer_handle: u64,
    stride: u32,
    length: u32,
}

fn encode_render_cmd<T>(alloc: &mut Allocator, mut cmd: T) {
    if alloc.encoder_current.is_null() {
        return;
    }
    // SAFETY: `alloc.encoder_current` is a `RenderEncoderData` ensured by `pre_draw`.
    let enc = unsafe { &mut *alloc.encoder_current.cast::<RenderEncoderData>() };
    let storage = alloc
        .allocate_cpu_heap(size_of::<T>(), 16)
        .cast::<c_void>()
        .cast::<T>();
    if storage.is_null() {
        return;
    }
    // SAFETY: `cmd` starts with `WmtcmdBase` at offset 0.
    let base = unsafe { &mut *(&raw mut cmd).cast::<WmtcmdBase>() };
    base.next = MemPtr::NULL;
    // SAFETY: `storage` points to freshly allocated aligned CPU heap storage for `T`.
    unsafe { ptr::write(storage, cmd) };
    let storage_base = storage.cast::<WmtcmdBase>();
    // SAFETY: `enc.cmd_tail` points to a valid command node in the CPU heap.
    unsafe { (*enc.cmd_tail).next = MemPtr::from_ptr(storage_base) };
    enc.cmd_tail = storage_base;
    enc.base.barriers_last = alloc.barriers;
}

fn build_root_arg_staging(list: &List, root_sig: &RootSignature, args: &[u64; 64]) -> [u64; 67] {
    let mut staging = [0u64; 67];
    staging[..64].copy_from_slice(args);
    let heap_off = root_sig.heap_qword_offset();
    if heap_off != u32::MAX {
        let h = heap_off as usize;
        if h + 1 < staging.len() {
            if !list.bound_cbv_heap.is_null() {
                // SAFETY: `list.bound_cbv_heap` is a valid `Heap` pointer when non-null.
                staging[h] = unsafe { (*list.bound_cbv_heap).gpu_address() };
            }
            if !list.bound_sampler_heap.is_null() {
                // SAFETY: `list.bound_sampler_heap` is a valid `Heap` pointer when non-null.
                staging[h + 1] = unsafe { (*list.bound_sampler_heap).gpu_address() };
            }
        }
    }
    let lock_off = root_sig.lock_qword_offset() as usize;
    if lock_off < staging.len() && !list.device.is_null() {
        // SAFETY: `list.device` is a valid `Device` pointer when non-null.
        staging[lock_off] = unsafe { (*list.device).lock_table() };
    }
    staging
}

fn encode_root_argument_template(
    alloc: &mut Allocator,
    root_sig: &RootSignature,
    staging: &[u64; 67],
) -> u64 {
    let qwords = (root_sig.upload_qwords() as usize).min(staging.len());
    let byte_len = qwords * size_of::<u64>();
    let (ptr, offset) = alloc.allocate_gpu_heap(byte_len, 64);
    if !ptr.is_null() && byte_len > 0 {
        // SAFETY: `ptr` has `byte_len` writable bytes and `staging` has at least `byte_len` readable bytes.
        unsafe {
            ptr::copy_nonoverlapping(staging.as_ptr().cast::<u8>(), ptr, byte_len);
        }
    }
    offset as u64
}

fn allocate_root_argument_output(
    alloc: &mut Allocator,
    root_sig: &RootSignature,
    count: u32,
) -> u64 {
    let qwords = root_sig.upload_qwords() as usize;
    let total_bytes = qwords
        .saturating_mul(size_of::<u64>())
        .saturating_mul(count as usize);
    let (_, offset) = alloc.allocate_gpu_heap(total_bytes, 64);
    offset as u64
}

fn encode_static_samplers(list: &mut List, alloc: &mut Allocator, root_sig: &RootSignature) -> u64 {
    super::draw::encode_static_samplers_cached(list, alloc, root_sig) as u64
}

fn populate_vertex_buffer_table(
    list: &List,
    alloc: &mut Allocator,
    count: u32,
    mut null_vb: u64,
) -> (u64, u32) {
    let slot_mask = if list.pso_graphics.is_null() {
        0
    } else {
        // SAFETY: `list.pso_graphics` is a valid `Graphics` pointer when non-null.
        unsafe { (*list.pso_graphics).slot_mask }
    };
    if slot_mask == 0 {
        return (0, 0);
    }
    let max_slot = (32 - slot_mask.leading_zeros()) as usize;
    let stride = (size_of::<VertexBufferEntry>() * max_slot + 15) & !15;
    let total_bytes = stride.saturating_mul(count as usize);
    let (mapped, offset) = alloc.allocate_gpu_heap(total_bytes, 16);
    if !mapped.is_null() {
        for i in 0..(count as usize) {
            // SAFETY: `mapped` has `total_bytes` writable bytes in the GPU heap.
            let entries = unsafe {
                mapped
                    .add(i * stride)
                    .cast::<c_void>()
                    .cast::<VertexBufferEntry>()
            };
            let mut index = 0usize;
            for slot in 0..max_slot {
                if (slot_mask & (1u32 << slot)) == 0 {
                    continue;
                }
                let (buffer_location, vb_stride, vb_length) = list.vertex_buffers[slot];
                let entry = if buffer_location == 0 {
                    if null_vb == 0 && !list.device.is_null() {
                        // SAFETY: `list.device` is a valid `Device` pointer when non-null.
                        null_vb = device::null::null_vertex_buffer(unsafe { &*list.device });
                    }
                    VertexBufferEntry {
                        buffer_handle: null_vb,
                        stride: 0,
                        length: 0,
                    }
                } else {
                    VertexBufferEntry {
                        buffer_handle: buffer_location,
                        stride: vb_stride,
                        length: vb_length,
                    }
                };
                // SAFETY: `index < max_slot` so `entries.add(index)` is in-bounds.
                let dst = unsafe { entries.add(index) };
                // SAFETY: `dst` is aligned and writable in the GPU heap.
                unsafe { ptr::write(dst, entry) };
                index += 1;
            }
        }
    }
    (offset as u64, u32::try_from(stride).unwrap_or(0))
}

const fn resolve_index_buffer_va(list: &List) -> u64 {
    if list.index_buffer == 0 {
        0
    } else {
        list.index_buffer_va
    }
}

fn compute_indirect_needs_split(
    barriers_last: u32,
    current_barriers: u32,
    joins: &[u32],
    barrier_opaque: &[(u32, BarrierOpacity)],
    barrier_names: &[(u32, *const c_void)],
    arg_key: *const c_void,
    count_key: *const c_void,
) -> bool {
    if current_barriers <= barriers_last {
        return false;
    }
    if barrier_opaque.iter().any(|&(call, _)| call > barriers_last) {
        return true;
    }
    if barrier_names.iter().any(|&(call, key)| {
        call > barriers_last
            && (key.is_null()
                || ptr::eq(key, arg_key)
                || (!count_key.is_null() && ptr::eq(key, count_key)))
    }) {
        return true;
    }
    // Synthetic `alloc.barrier(true, &[])` calls (e.g. unit tests) have no `barrier_names`
    // entries; keep splitting when a join barrier occurred directly on the allocator.
    ((barriers_last + 1)..=current_barriers).any(|call| {
        let idx = call as usize;
        let joined = idx > 0
            && joins.get(idx).copied().unwrap_or(0) > joins.get(idx - 1).copied().unwrap_or(0);
        joined && !barrier_names.iter().any(|&(c, _)| c == call)
    })
}

/// `ID3D12GraphicsCommandList::ExecuteIndirect` (`d3d12_command_list.cpp:1992`).
///
/// # Safety
///
/// `this`, `command_signature`, `argument_buffer`, and `count_buffer` are caller-supplied pointers.
pub unsafe fn execute_indirect(
    this: *mut c_void,
    command_signature: *mut c_void,
    max_command_count: u32,
    argument_buffer: *mut c_void,
    argument_buffer_offset: u64,
    count_buffer: *mut c_void,
    count_buffer_offset: u64,
) {
    crate::scope!("list.ExecuteIndirect");
    if this.is_null()
        || command_signature.is_null()
        || argument_buffer.is_null()
        || max_command_count == 0
    {
        return;
    }
    // SAFETY: `this` is a valid `List` pointer.
    let list = unsafe { &mut *this.cast::<List>() };
    if list.allocator.is_null() {
        return;
    }
    // SAFETY: `command_signature` was checked non-null above.
    let sig = unsafe { &*command_signature.cast::<CommandSignature>() };
    // SAFETY: `argument_buffer` was checked non-null above.
    let arg_res = unsafe { &*argument_buffer.cast::<Resource>() };
    let Some(arg_buf) = arg_res.buffer.as_ref() else {
        return;
    };
    let Some(arg_alloc) = arg_buf.current() else {
        return;
    };
    let arg_buffer_address = arg_alloc.gpu_address().wrapping_add(argument_buffer_offset);

    let (count_buf, count_buffer_address) = if count_buffer.is_null() {
        (None, 0u64)
    } else {
        // SAFETY: `count_buffer` was checked non-null above.
        let count_res = unsafe { &*count_buffer.cast::<Resource>() };
        let Some(cnt_buf) = count_res.buffer.as_ref() else {
            return;
        };
        let Some(cnt_alloc) = cnt_buf.current() else {
            return;
        };
        (
            Some(cnt_buf),
            cnt_alloc.gpu_address().wrapping_add(count_buffer_offset),
        )
    };

    if sig.command_type != D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH && !list.pso_graphics.is_null() {
        // SAFETY: `list.pso_graphics` is a valid `Graphics` pointer when non-null.
        let pso = unsafe { &*list.pso_graphics };
        if pso.geometry {
            crate::err!("ExecuteIndirect: draws with a geometry shader not supported");
            return;
        }
        if pso.tessellation {
            crate::err!("ExecuteIndirect: draws with a tessellation shader not supported");
            return;
        }
    }

    if sig.command_type == D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH {
        if max_command_count == 0 {
            return;
        }
        // SAFETY: `list.allocator` was checked non-null above.
        let alloc = unsafe { &mut *list.allocator };
        if !alloc.encoder_current.is_null() {
            // SAFETY: `alloc.encoder_current` points to the active encoder node.
            let enc = unsafe { &*alloc.encoder_current };
            if enc.kind == EncoderType::Compute
                && compute_indirect_needs_split(
                    enc.barriers_last,
                    alloc.barriers,
                    &alloc.joins,
                    &list.submission.barrier_opaque,
                    &list.submission.barrier_names,
                    Arc::as_ptr(arg_buf).cast::<c_void>(),
                    count_buf.map_or(ptr::null(), |b| Arc::as_ptr(b).cast::<c_void>()),
                )
            {
                alloc.invalidate_current_pass();
            }
        }
        if super::draw::pre_dispatch_with_options(list, sig.update_root_arguments)
            == DrawCallStatus::Invalid
            || list.pso_compute.is_null()
        {
            return;
        }
        if can_use_native_compute_dispatch(
            settings().enabled(Flags::INDIRECT_WITHOUT_ICB),
            sig,
            max_command_count,
            argument_buffer_offset,
            count_buffer.is_null(),
            arg_buf.length(),
            arg_alloc.buffer(),
        ) {
            crate::count!("#ExecuteIndirect native", 1);
            let args = arg_alloc.buffer();
            // SAFETY: `list.allocator` was checked non-null above.
            let alloc = unsafe { &mut *list.allocator };
            let stride = u64::from(sig.byte_stride);
            for i in 0..max_command_count {
                let offset = argument_buffer_offset.wrapping_add(u64::from(i).wrapping_mul(stride));
                super::draw::encode_compute_cmd(
                    alloc,
                    WmtcmdComputeDispatchIndirect {
                        r#type: WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        indirect_args_buffer: args,
                        indirect_args_offset: offset,
                    },
                );
            }
            return;
        }
        // SAFETY: `list.pso_compute` was checked non-null above.
        let pso_compute = unsafe { &*list.pso_compute };
        // SAFETY: `list.allocator` was checked non-null above.
        let alloc = unsafe { &mut *list.allocator };
        let cmd_ptr =
            alloc.encode_indirect_compute_command(sig, pso_compute, max_command_count as usize);
        if cmd_ptr.is_null() {
            return;
        }
        // SAFETY: `cmd_ptr` points to a valid `IndirectComputeCommandData` in the GPU heap.
        let cmd = unsafe { &mut *cmd_ptr };
        cmd.max_count_buffer = count_buffer_address;
        cmd.argument_buffer = arg_buffer_address;

        if sig.update_root_arguments && !list.root_sig_compute.is_null() {
            // SAFETY: `list.root_sig_compute` is a valid `RootSignature` pointer when non-null.
            let root_sig = unsafe { &*list.root_sig_compute };
            let staging = build_root_arg_staging(list, root_sig, &list.root_args_compute);
            let tmpl_off = encode_root_argument_template(alloc, root_sig, &staging);
            let out_off = allocate_root_argument_output(alloc, root_sig, max_command_count);
            cmd.rootsig_template = alloc.gpu_heap_buffer_address.wrapping_add(tmpl_off);
            cmd.rootsig_qwords = alloc.gpu_heap_buffer_address.wrapping_add(out_off);
            cmd.rootsig_qwords_stride = root_sig.upload_qwords();
            let samplers_off = encode_static_samplers(list, alloc, root_sig);
            cmd.static_samplers = alloc.gpu_heap_buffer_address.wrapping_add(samplers_off);
        }
        return;
    }

    let Some((primitive_type, _)) = topology::draw_primitive(list.primitive_topology) else {
        return;
    };
    let encode_binding =
        sig.update_root_arguments || sig.update_index_buffer || sig.update_vertex_buffers;
    let status = super::draw::pre_draw_with_options(list, encode_binding, false);
    if status == DrawCallStatus::Invalid {
        return;
    }
    if status != DrawCallStatus::Valid {
        crate::err!("ExecuteIndirect: draws with a geometry shader not supported");
        return;
    }

    if settings().enabled(Flags::INDIRECT_WITHOUT_ICB) && !encode_binding && count_buffer.is_null()
    {
        let indexed = sig.command_type == D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED;
        if indexed && list.index_buffer == 0 {
            return;
        }
        crate::count!("#ExecuteIndirect native", 1);
        let args = arg_alloc.buffer();
        // SAFETY: `list.allocator` was checked non-null above.
        let alloc = unsafe { &mut *list.allocator };
        for i in 0..max_command_count {
            let offset = argument_buffer_offset
                .wrapping_add(u64::from(i).wrapping_mul(u64::from(sig.byte_stride)));
            if indexed {
                encode_render_cmd(
                    alloc,
                    WmtcmdRenderDrawIndexedIndirect {
                        r#type: WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        primitive_type,
                        index_type: u8::try_from(list.index_buffer_format).unwrap_or(0),
                        index_buffer: list.index_buffer,
                        index_buffer_offset: list.index_buffer_offset,
                        indirect_args_buffer: args,
                        indirect_args_offset: offset,
                    },
                );
            } else {
                encode_render_cmd(
                    alloc,
                    WmtcmdRenderDrawIndirect {
                        r#type: WMT_RENDER_COMMAND_DRAW_INDIRECT,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        primitive_type,
                        indirect_args_buffer: args,
                        indirect_args_offset: offset,
                    },
                );
            }
        }
        return;
    }

    if list.pso_graphics.is_null() {
        return;
    }
    // SAFETY: `list.pso_graphics` was checked non-null above.
    let pso_graphics = unsafe { &*list.pso_graphics };
    let index_va = resolve_index_buffer_va(list);
    // SAFETY: `list.allocator` was checked non-null above.
    let alloc = unsafe { &mut *list.allocator };
    let cmd_ptr =
        alloc.encode_indirect_render_command(sig, pso_graphics, max_command_count as usize);
    if cmd_ptr.is_null() {
        return;
    }
    // SAFETY: `cmd_ptr` points to a valid `IndirectRenderCommandData` in the GPU heap.
    let cmd = unsafe { &mut *cmd_ptr };
    cmd.max_count_buffer = count_buffer_address;
    cmd.argument_buffer = arg_buffer_address;
    cmd.primitive_type = u32::from(primitive_type);
    cmd.index_buffer = index_va;
    cmd.index_buffer_format = if list.index_buffer_format == u32::from(WMT_INDEX_TYPE_U_INT32) {
        DXGI_FORMAT_R32_UINT
    } else {
        DXGI_FORMAT_R16_UINT
    };
    if !encode_binding {
        return;
    }
    if !list.root_sig_graphics.is_null() {
        // SAFETY: `list.root_sig_graphics` is a valid `RootSignature` pointer when non-null.
        let root_sig = unsafe { &*list.root_sig_graphics };
        let staging = build_root_arg_staging(list, root_sig, &list.root_args_graphics);
        let tmpl_off = encode_root_argument_template(alloc, root_sig, &staging);
        let tmpl_addr = alloc.gpu_heap_buffer_address.wrapping_add(tmpl_off);
        cmd.rootsig_template = tmpl_addr;
        if sig.update_root_arguments {
            let out_off = allocate_root_argument_output(alloc, root_sig, max_command_count);
            cmd.rootsig_qwords = alloc.gpu_heap_buffer_address.wrapping_add(out_off);
            cmd.rootsig_qwords_stride = root_sig.upload_qwords();
        } else {
            cmd.rootsig_qwords = tmpl_addr;
            cmd.rootsig_qwords_stride = 0;
        }
        let samplers_off = encode_static_samplers(list, alloc, root_sig);
        cmd.static_samplers = alloc.gpu_heap_buffer_address.wrapping_add(samplers_off);
    }
    cmd.null_vertex_buffer = if list.device.is_null() {
        0
    } else {
        // SAFETY: `list.device` is a valid `Device` pointer when non-null.
        device::null::null_vertex_buffer(unsafe { &*list.device })
    };
    let vb_count = if sig.update_vertex_buffers {
        max_command_count
    } else {
        1
    };
    let (vb_offset, vb_stride) =
        populate_vertex_buffer_table(list, alloc, vb_count, cmd.null_vertex_buffer);
    cmd.vertex_buffer = alloc.gpu_heap_buffer_address.wrapping_add(vb_offset);
    cmd.vertex_argbuf_stride = if sig.update_vertex_buffers {
        vb_stride
    } else {
        0
    };
    cmd.vertex_slot_mask = pso_graphics.slot_mask;
}

#[cfg(test)]
mod tests;
