//! Command queues, command buffers, the three command-list encoders and counter sample buffers.
//!
//! A result the C wrote straight from a send (a command buffer, an encoder, a command buffer's
//! error and logs, a log container's items) goes to the guest at +0 through
//! [`ret_passthrough`], from the local re-declarations here returning `*mut AnyObject`; a queue
//! and a counter sample buffer are +1. An object argument a guest sends as 0 goes out as nil:
//! where the binding takes `&T`, the send is re-declared with `Option<&T>`.

use core::{
    cell::Cell,
    ffi::c_void,
    mem::MaybeUninit,
    ptr::{NonNull, null_mut},
};

use objc2::{
    extern_methods,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, ProtocolObject},
};
use objc2_foundation::{NSFastEnumeration, NSFastEnumerationState, NSRange};
use objc2_metal::{
    MTLBlitPassDescriptor, MTLBlitPassSampleBufferAttachmentDescriptor, MTLClearColor,
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCommonCounterSetTimestamp,
    MTLComputePassDescriptor, MTLComputePassSampleBufferAttachmentDescriptor, MTLCounterDontSample,
    MTLCounterSampleBuffer, MTLCounterSampleBufferDescriptor, MTLCounterSet, MTLDevice,
    MTLDispatchType, MTLDrawable, MTLEvent, MTLLoadAction, MTLOrigin,
    MTLRenderPassColorAttachmentDescriptor, MTLRenderPassDepthAttachmentDescriptor,
    MTLRenderPassDescriptor, MTLRenderPassSampleBufferAttachmentDescriptor,
    MTLRenderPassStencilAttachmentDescriptor, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLVisibilityResultType,
};
use winemetal_wire::{
    MemPtr, UnixcallEnumerate, UnixcallGenericObjNoret, UnixcallGenericObjObjDoubleNoret,
    UnixcallGenericObjObjNoret, UnixcallGenericObjObjRet, UnixcallGenericObjObjUint64Noret,
    UnixcallGenericObjUint64ObjRet, UnixcallGenericObjUint64Ret, UnixcallGenericObjUint64Uint64Ret,
    UnixcallMtlcommandbufferBlitcommandencoderwithsamplebuffers,
    UnixcallMtlcommandbufferComputecommandencoderwithsamplebuffers,
    UnixcallMtlcountersamplebufferNewtimestampbuffer,
    UnixcallMtlcountersamplebufferResolvecounterrange, WMT_COMMAND_BUFFER_PROPERTY_GPU_END_TIME,
    WMT_COMMAND_BUFFER_PROPERTY_GPU_START_TIME, WMT_COMMAND_BUFFER_PROPERTY_KERNEL_END_TIME,
    WMT_COMMAND_BUFFER_PROPERTY_KERNEL_START_TIME, WMT_LOAD_ACTION_CLEAR, WMTOrigin,
    WMTRenderPassInfo, WMTSampleBufferAttachmentInfo, WMTSize,
};

use crate::{
    ffi::{AbortOnPanic, STATUS_SUCCESS, mem_ref, mem_slice, params},
    float_cast::{f64_to_u64, u64_to_usize},
    handle::{obj, ret_owned, ret_passthrough},
    histogram,
};

pub mod blit;
pub mod compute;
mod imp;
pub mod render;

const GPU_PRIORITY_HIGH: usize = 0;

static HIGH_PRIORITY_QUEUE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var_os("DXMT_HIGH_PRIORITY_QUEUE").as_deref() != Some(std::ffi::OsStr::new("0"))
});

type CommandBuffer = ProtocolObject<dyn MTLCommandBuffer>;

/// The native host's present hook, run before each present: `WMTSetPresentHook`'s, null for none.
///
/// Process-wide (§State lives on an object): set by the host before it makes a device, as the C's
/// static was.
#[cfg(feature = "native")]
static PRESENT_HOOK: core::sync::atomic::AtomicPtr<c_void> =
    core::sync::atomic::AtomicPtr::new(null_mut());

/// A native host's present hook: the command buffer's and the drawable's handles, as passed.
#[cfg(feature = "native")]
pub type PresentHook = unsafe extern "C-unwind" fn(*mut c_void, *mut c_void);

/// Slot 9: a command queue of at most `arg` command buffers, +1.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLDevice_newCommandQueue")]
pub unsafe extern "C-unwind" fn device_new_command_queue(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjUint64ObjRet>(args) };
    // SAFETY: as above.
    let device = unsafe { obj::<ProtocolObject<dyn MTLDevice>>(p.handle) };
    let count = u64_to_usize(p.arg);
    let queue = device.and_then(|d| d.newCommandQueueWithMaxCommandBufferCount(count));
    if let Some(ref q) = queue {
        let raw = Retained::as_ptr(q).cast::<AnyObject>().cast_mut();
        // SAFETY: `q` is a live retained `MTLCommandQueue` created above.
        unsafe { promote_queue_priority_raw(raw, *HIGH_PRIORITY_QUEUE) };
    }
    p.ret = ret_owned(queue);
    STATUS_SUCCESS
}

/// Slot 11: a fresh command buffer, autoreleased (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandQueue_commandBuffer")]
pub unsafe extern "C-unwind" fn queue_command_buffer(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjRet>(args) };
    // SAFETY: as above.
    let queue = unsafe { obj::<ProtocolObject<dyn MTLCommandQueue>>(p.handle) };
    p.ret = ret_passthrough(queue.map_or(null_mut(), RawQueue::command_buffer));
    STATUS_SUCCESS
}

/// Slot 12: commits a command buffer.
///
/// With `DXMT_WMTCMD_HISTOGRAM` set, the records encoded since the last commit are written first
/// ([`histogram`]).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_commit")]
pub unsafe extern "C-unwind" fn command_buffer_commit(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjNoret>(args) };
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        histogram::commit();
        cb.commit();
    }
    STATUS_SUCCESS
}

/// Slot 13: blocks until a command buffer has completed.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_waitUntilCompleted")]
pub unsafe extern "C-unwind" fn command_buffer_wait_until_completed(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjNoret>(args) };
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        cb.waitUntilCompleted();
    }
    STATUS_SUCCESS
}

/// Slot 14: a command buffer's status.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_status")]
pub unsafe extern "C-unwind" fn command_buffer_status(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjUint64Ret>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    p.ret = cb.map_or(0, |cb| cb.status().0 as u64);
    STATUS_SUCCESS
}

/// Slot 17: encodes signalling an event with a value.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_encodeSignalEvent")]
pub unsafe extern "C-unwind" fn command_buffer_encode_signal_event(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjUint64Noret>(args) };
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        // SAFETY: as above.
        cb.encode_signal_event(unsafe { obj(p.arg0) }, p.arg1);
    }
    STATUS_SUCCESS
}

/// Slot 30: a blit command encoder, autoreleased (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_blitCommandEncoder")]
pub unsafe extern "C-unwind" fn command_buffer_blit_command_encoder(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjRet>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    p.ret = ret_passthrough(cb.map_or(null_mut(), RawCommandBuffer::blit_command_encoder));
    STATUS_SUCCESS
}

/// Slot 31: a compute command encoder, serial for an `arg` of 0, else concurrent (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_computeCommandEncoder")]
pub unsafe extern "C-unwind" fn command_buffer_compute_command_encoder(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjUint64ObjRet>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    let dispatch = if p.arg == 0 {
        MTLDispatchType::Serial
    } else {
        MTLDispatchType::Concurrent
    };
    p.ret = ret_passthrough(cb.map_or(null_mut(), |cb| cb.compute_command_encoder(dispatch)));
    STATUS_SUCCESS
}

/// Slot 32: a render command encoder for the `WMTRenderPassInfo` at `arg` (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// `arg` is the address of a `WMTRenderPassInfo` whose handles are too.
#[unsafe(export_name = "_MTLCommandBuffer_renderCommandEncoder")]
pub unsafe extern "C-unwind" fn command_buffer_render_command_encoder(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjUint64ObjRet>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    // SAFETY: as above. A null `arg`, where the C read through null, writes nothing.
    let Some(info) = (unsafe { mem_ref::<WMTRenderPassInfo>(MemPtr { ptr: p.arg }) }) else {
        return STATUS_SUCCESS;
    };
    // SAFETY: as above.
    let raw_enc = unsafe { render_with_tls_descriptor(cb, info) };
    p.ret = ret_passthrough(raw_enc);
    STATUS_SUCCESS
}

/// Slot 33: ends an encoder's encoding.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandEncoder_endEncoding")]
pub unsafe extern "C-unwind" fn command_encoder_end_encoding(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjNoret>(args) };
    // SAFETY: as above.
    if let Some(encoder) = unsafe { obj::<ProtocolObject<dyn MTLCommandEncoder>>(p.handle) } {
        encoder.endEncoding();
    }
    STATUS_SUCCESS
}

/// Slot 47: presents a drawable, after the native host's present hook.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_presentDrawable")]
pub unsafe extern "C-unwind" fn command_buffer_present_drawable(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjNoret>(args) };
    present_hook(p.handle, p.arg);
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        // SAFETY: as above.
        cb.present_drawable(unsafe { obj(p.arg) });
    }
    STATUS_SUCCESS
}

/// Slot 48: presents a drawable no sooner than a duration after the last, after the hook.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_presentDrawableAfterMinimumDuration")]
pub unsafe extern "C-unwind" fn command_buffer_present_drawable_after_minimum_duration(
    args: *mut c_void,
) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjDoubleNoret>(args) };
    present_hook(p.handle, p.arg0);
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        // SAFETY: as above.
        cb.present_drawable_after_minimum_duration(unsafe { obj(p.arg0) }, p.arg1);
    }
    STATUS_SUCCESS
}

/// Slot 89: a command buffer's error, as Metal holds it (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_error")]
pub unsafe extern "C-unwind" fn command_buffer_error(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjRet>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    p.ret = ret_passthrough(cb.map_or(null_mut(), RawCommandBuffer::raw_error));
    STATUS_SUCCESS
}

/// Slot 90: a command buffer's log container, as Metal holds it (+0).
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_logs")]
pub unsafe extern "C-unwind" fn command_buffer_logs(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjRet>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    p.ret = ret_passthrough(cb.map_or(null_mut(), RawCommandBuffer::raw_logs));
    STATUS_SUCCESS
}

/// Slot 91: the items `start` on of a log container, up to `buffer_size` of them (+0 each).
///
/// The container is walked with fast enumeration, as the C's `for … in` did, and the walk stops
/// at the first item past the window. A null buffer, where the C wrote through null, gets nothing
/// written; the count read is still the window's.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// a non-null `buffer` holds `buffer_size` handles.
#[unsafe(export_name = "_MTLLogContainer_enumerate")]
pub unsafe extern "C-unwind" fn log_container_enumerate(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallEnumerate>(args) };
    // SAFETY: as above.
    let container = unsafe { obj::<ProtocolObject<dyn NSFastEnumeration>>(p.enumerable) };
    let buffer = raw::<u64>(p.buffer);
    let start = p.start;
    // The C's `start + buffer_size`, wrapping as it did.
    let end = start.wrapping_add(p.buffer_size);
    let mut read = 0;
    if let Some(container) = container {
        let mut state = NSFastEnumerationState {
            state: 0,
            itemsPtr: null_mut(),
            mutationsPtr: null_mut(),
            extra: [0; 5],
        };
        let mut batch = [null_mut::<AnyObject>(); 16];
        let mut count: u64 = 0;
        'walk: loop {
            // SAFETY: the state and the batch are this walk's, the batch holds `batch.len()`.
            let n = unsafe {
                container.countByEnumeratingWithState_objects_count(
                    NonNull::from(&mut state),
                    NonNull::from(&mut batch).cast(),
                    batch.len(),
                )
            };
            if n == 0 {
                break;
            }
            // SAFETY: the container's batch: `n` items at `itemsPtr`, alive while it is.
            let items = unsafe { core::slice::from_raw_parts(state.itemsPtr, n) };
            for &item in items {
                if count >= start {
                    if count >= end {
                        break 'walk;
                    }
                    if !buffer.is_null() {
                        let at = buffer.wrapping_add(u64_to_usize(count - start));
                        // SAFETY: `count - start` is below `buffer_size`, the guest's length.
                        unsafe { at.write(ret_passthrough(item)) };
                    }
                    read += 1;
                }
                count += 1;
            }
        }
    }
    p.ret_read = read;
    STATUS_SUCCESS
}

/// Slot 102: encodes waiting for an event to reach a value.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_encodeWaitForEvent")]
pub unsafe extern "C-unwind" fn command_buffer_encode_wait_for_event(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjObjUint64Noret>(args) };
    // SAFETY: as above.
    if let Some(cb) = unsafe { obj::<CommandBuffer>(p.handle) } {
        // SAFETY: as above.
        cb.encode_wait_for_event(unsafe { obj(p.arg0) }, p.arg1);
    }
    STATUS_SUCCESS
}

/// Slot 127: a timestamp counter sample buffer of `sample_count` samples, +1.
///
/// The device's first counter set named `MTLCommonCounterSetTimestamp`, nil when it has none;
/// shared storage for a non-zero `shared`, else private. The error Metal reports is dropped.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCounterSampleBuffer_newTimestampBuffer")]
pub unsafe extern "C-unwind" fn counter_sample_buffer_new_timestamp_buffer(
    args: *mut c_void,
) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallMtlcountersamplebufferNewtimestampbuffer>(args) };
    // SAFETY: as above.
    let device = unsafe { obj::<ProtocolObject<dyn MTLDevice>>(p.device) };
    let descriptor = MTLCounterSampleBufferDescriptor::new();
    // SAFETY: Metal's constant string, alive for the process.
    let timestamp = unsafe { MTLCommonCounterSetTimestamp };
    let set = device
        .and_then(MTLDevice::counterSets)
        .and_then(|sets| sets.iter().find(|s| s.name().isEqualToString(timestamp)));
    descriptor.setCounterSet(set.as_deref());
    // SAFETY: the C's send of the guest's count: Metal checks it when it makes the buffer.
    unsafe { descriptor.setSampleCount(p.sample_count as usize) };
    descriptor.setStorageMode(if p.shared == 0 {
        MTLStorageMode::Private
    } else {
        MTLStorageMode::Shared
    });
    p.ret = ret_owned(device.and_then(|d| {
        d.newCounterSampleBufferWithDescriptor_error(&descriptor)
            .ok()
    }));
    STATUS_SUCCESS
}

/// Slot 128: `len` samples from `start` into `data_out`, at most `data_length` bytes of them.
///
/// In a pool of its own: the resolved data is autoreleased, and a queue's completion thread,
/// which calls this, has no pool.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// a non-null `data_out` holds `data_length` bytes.
#[unsafe(export_name = "_MTLCounterSampleBuffer_resolveCounterRange")]
pub unsafe extern "C-unwind" fn counter_sample_buffer_resolve_counter_range(
    args: *mut c_void,
) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallMtlcountersamplebufferResolvecounterrange>(args) };
    // SAFETY: as above.
    let samples = unsafe { obj::<ProtocolObject<dyn MTLCounterSampleBuffer>>(p.sample_buffer) };
    let range = NSRange::new(p.start as usize, p.len as usize);
    autoreleasepool(|_| {
        // SAFETY: the C's send of the guest's range: Metal checks it.
        let data = samples.and_then(|s| unsafe { s.resolveCounterRange(range) });
        if let (Some(data), Some(out)) = (data, NonNull::new(raw::<c_void>(p.data_out))) {
            // SAFETY: the guest's buffer holds `data_length` bytes.
            unsafe { data.getBytes_length(out, u64_to_usize(p.data_length)) };
        }
    });
    STATUS_SUCCESS
}

/// Slot 129: a blit command encoder sampling into the given counter sample buffers (+0).
///
/// The attachments go to the descriptor's array unclamped, as the C's did. A null attachment
/// array with a count, where the C read through null, writes nothing.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// a non-null `attachments` holds `num_attachments` of them, whose handles are too.
#[unsafe(export_name = "_MTLCommandBuffer_blitCommandEncoderWithSampleBuffers")]
pub unsafe extern "C-unwind" fn command_buffer_blit_command_encoder_with_sample_buffers(
    args: *mut c_void,
) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallMtlcommandbufferBlitcommandencoderwithsamplebuffers>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.cmdbuf) };
    // SAFETY: as above.
    let attachments =
        unsafe { mem_slice::<WMTSampleBufferAttachmentInfo>(p.attachments, p.num_attachments) };
    let Some(attachments) = attachments else {
        return STATUS_SUCCESS;
    };
    // SAFETY: `cb` and `attachments` handles satisfy the slot contract.
    let raw_enc = unsafe { blit_with_tls_descriptor(cb, attachments) };
    p.ret = ret_passthrough(raw_enc);
    STATUS_SUCCESS
}

/// Slot 130: a command buffer's time `arg` (`WMTCommandBufferProperty`) in nanoseconds.
///
/// 0 for any other `arg`.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds.
#[unsafe(export_name = "_MTLCommandBuffer_property")]
pub unsafe extern "C-unwind" fn command_buffer_property(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjUint64Uint64Ret>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.handle) };
    let seconds = match u32::try_from(p.arg) {
        Ok(WMT_COMMAND_BUFFER_PROPERTY_KERNEL_START_TIME) => {
            cb.map_or(0.0, MTLCommandBuffer::kernelStartTime)
        }
        Ok(WMT_COMMAND_BUFFER_PROPERTY_KERNEL_END_TIME) => {
            cb.map_or(0.0, MTLCommandBuffer::kernelEndTime)
        }
        Ok(WMT_COMMAND_BUFFER_PROPERTY_GPU_START_TIME) => {
            cb.map_or(0.0, MTLCommandBuffer::GPUStartTime)
        }
        Ok(WMT_COMMAND_BUFFER_PROPERTY_GPU_END_TIME) => {
            cb.map_or(0.0, MTLCommandBuffer::GPUEndTime)
        }
        _ => 0.0,
    };
    p.ret = f64_to_u64(seconds * 1e9);
    STATUS_SUCCESS
}

/// Slot 147: a compute command encoder sampling into the given counter sample buffers (+0).
///
/// Concurrent for a non-zero `concurrent`, else serial; the attachments as slot 129's.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// a non-null `attachments` holds `num_attachments` of them, whose handles are too.
#[unsafe(export_name = "_MTLCommandBuffer_computeCommandEncoderWithSampleBuffers")]
pub unsafe extern "C-unwind" fn command_buffer_compute_command_encoder_with_sample_buffers(
    args: *mut c_void,
) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p =
        unsafe { params::<UnixcallMtlcommandbufferComputecommandencoderwithsamplebuffers>(args) };
    // SAFETY: as above.
    let cb = unsafe { obj::<CommandBuffer>(p.cmdbuf) };
    // SAFETY: as above.
    let attachments =
        unsafe { mem_slice::<WMTSampleBufferAttachmentInfo>(p.attachments, p.num_attachments) };
    let Some(attachments) = attachments else {
        return STATUS_SUCCESS;
    };
    // SAFETY: `cb` and `attachments` handles satisfy the slot contract.
    let raw_enc = unsafe { compute_with_tls_descriptor(cb, p.concurrent != 0, attachments) };
    p.ret = ret_passthrough(raw_enc);
    STATUS_SUCCESS
}

/// `WMTSetPresentHook`: the hook slots 47 and 48 run before they present, `None` for none.
#[cfg(feature = "native")]
#[unsafe(export_name = "WMTSetPresentHook")]
pub extern "C-unwind" fn set_present_hook(hook: Option<PresentHook>) {
    let _guard = AbortOnPanic;
    let hook = hook.map_or(null_mut(), |hook| hook as *mut c_void);
    PRESENT_HOOK.store(hook, core::sync::atomic::Ordering::Relaxed);
}

/// Promotes an `MTLCommandQueue` to high GPU priority (`0`) when `enabled` is true.
///
/// # Safety
///
/// `obj` must be null or point to a live Objective-C object.
pub(super) unsafe fn promote_queue_priority_raw(obj: *mut AnyObject, enabled: bool) -> bool {
    type SetGpuPriorityFn = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        objc2::runtime::Sel,
        usize,
    ) -> objc2::runtime::Bool;
    if !enabled || obj.is_null() {
        return false;
    }
    if core::mem::size_of::<SetGpuPriorityFn>() != core::mem::size_of::<objc2::runtime::Imp>() {
        return false;
    }
    // SAFETY: caller guarantees `obj` is non-null and points to a live Objective-C object.
    let any = unsafe { &*obj };
    let sel = objc2::runtime::Sel::register(c"setGPUPriority:");
    let Some(method) = any.class().instance_method(sel) else {
        return false;
    };
    let imp = method.implementation();
    // SAFETY: `SetGpuPriorityFn` has `Imp`'s size and matches `-[MTLCommandQueue setGPUPriority:]`.
    let func = unsafe { core::mem::transmute_copy::<objc2::runtime::Imp, SetGpuPriorityFn>(&imp) };
    // SAFETY: `obj` responds to `setGPUPriority:` with `NSUInteger` priority and `BOOL` return.
    unsafe { func(obj, sel, GPU_PRIORITY_HIGH) }.as_bool()
}

/// `MTLCommandQueue`'s send whose result the C wrote at +0.
trait RawQueue {
    fn command_buffer(&self) -> *mut AnyObject;
}

impl RawQueue for ProtocolObject<dyn MTLCommandQueue> {
    extern_methods!(
        /// `-commandBuffer`, autoreleased.
        #[unsafe(method(commandBuffer))]
        #[unsafe(method_family = none)]
        fn command_buffer(&self) -> *mut AnyObject;
    );
}

/// `MTLCommandBuffer`'s sends whose result the C wrote at +0, or whose object may be nil.
trait RawCommandBuffer {
    fn blit_command_encoder(&self) -> *mut AnyObject;
    fn compute_command_encoder(&self, dispatch_type: MTLDispatchType) -> *mut AnyObject;
    fn render_command_encoder(&self, descriptor: &MTLRenderPassDescriptor) -> *mut AnyObject;
    fn blit_command_encoder_with(&self, descriptor: &MTLBlitPassDescriptor) -> *mut AnyObject;
    fn compute_command_encoder_with(&self, descriptor: &MTLComputePassDescriptor)
    -> *mut AnyObject;
    fn raw_error(&self) -> *mut AnyObject;
    fn raw_logs(&self) -> *mut AnyObject;
    fn encode_signal_event(&self, event: Option<&ProtocolObject<dyn MTLEvent>>, value: u64);
    fn encode_wait_for_event(&self, event: Option<&ProtocolObject<dyn MTLEvent>>, value: u64);
    fn present_drawable(&self, drawable: Option<&ProtocolObject<dyn MTLDrawable>>);
    fn present_drawable_after_minimum_duration(
        &self,
        drawable: Option<&ProtocolObject<dyn MTLDrawable>>,
        duration: f64,
    );
}

impl RawCommandBuffer for CommandBuffer {
    extern_methods!(
        /// `-blitCommandEncoder`, autoreleased.
        #[unsafe(method(blitCommandEncoder))]
        #[unsafe(method_family = none)]
        fn blit_command_encoder(&self) -> *mut AnyObject;

        /// `-computeCommandEncoderWithDispatchType:`, autoreleased.
        #[unsafe(method(computeCommandEncoderWithDispatchType:))]
        #[unsafe(method_family = none)]
        fn compute_command_encoder(&self, dispatch_type: MTLDispatchType) -> *mut AnyObject;

        /// `-renderCommandEncoderWithDescriptor:`, autoreleased.
        #[unsafe(method(renderCommandEncoderWithDescriptor:))]
        #[unsafe(method_family = none)]
        fn render_command_encoder(&self, descriptor: &MTLRenderPassDescriptor) -> *mut AnyObject;

        /// `-blitCommandEncoderWithDescriptor:`, autoreleased.
        #[unsafe(method(blitCommandEncoderWithDescriptor:))]
        #[unsafe(method_family = none)]
        fn blit_command_encoder_with(&self, descriptor: &MTLBlitPassDescriptor) -> *mut AnyObject;

        /// `-computeCommandEncoderWithDescriptor:`, autoreleased.
        #[unsafe(method(computeCommandEncoderWithDescriptor:))]
        #[unsafe(method_family = none)]
        fn compute_command_encoder_with(
            &self,
            descriptor: &MTLComputePassDescriptor,
        ) -> *mut AnyObject;

        /// `-error`, the command buffer's.
        #[unsafe(method(error))]
        #[unsafe(method_family = none)]
        fn raw_error(&self) -> *mut AnyObject;

        /// `-logs`, the command buffer's.
        #[unsafe(method(logs))]
        #[unsafe(method_family = none)]
        fn raw_logs(&self) -> *mut AnyObject;

        /// `-encodeSignalEvent:value:`.
        #[unsafe(method(encodeSignalEvent:value:))]
        #[unsafe(method_family = none)]
        fn encode_signal_event(&self, event: Option<&ProtocolObject<dyn MTLEvent>>, value: u64);

        /// `-encodeWaitForEvent:value:`.
        #[unsafe(method(encodeWaitForEvent:value:))]
        #[unsafe(method_family = none)]
        fn encode_wait_for_event(&self, event: Option<&ProtocolObject<dyn MTLEvent>>, value: u64);

        /// `-presentDrawable:`.
        #[unsafe(method(presentDrawable:))]
        #[unsafe(method_family = none)]
        fn present_drawable(&self, drawable: Option<&ProtocolObject<dyn MTLDrawable>>);

        /// `-presentDrawable:afterMinimumDuration:`.
        #[unsafe(method(presentDrawable:afterMinimumDuration:))]
        #[unsafe(method_family = none)]
        fn present_drawable_after_minimum_duration(
            &self,
            drawable: Option<&ProtocolObject<dyn MTLDrawable>>,
            duration: f64,
        );
    );
}

/// The render pass descriptor slot 32 makes from a `WMTRenderPassInfo`, the C's sends in order.
///
/// # Safety
///
/// `info`'s handles are 0 or live objects of their kinds.
unsafe fn render_pass_descriptor(info: &WMTRenderPassInfo) -> Retained<MTLRenderPassDescriptor> {
    let descriptor = MTLRenderPassDescriptor::new();
    let colors = descriptor.colorAttachments();
    for (i, c) in info.colors.iter().enumerate() {
        if c.texture == 0 && c.resolve_texture == 0 && c.load_action == 0 && c.store_action == 0 {
            continue;
        }
        // SAFETY: one of the descriptor's 8 colour attachments.
        let a = unsafe { colors.objectAtIndexedSubscript(i) };
        if c.load_action == WMT_LOAD_ACTION_CLEAR {
            a.setClearColor(MTLClearColor {
                red: c.clear_color.r,
                green: c.clear_color.g,
                blue: c.clear_color.b,
                alpha: c.clear_color.a,
            });
        }
        if c.level != 0 {
            a.setLevel(usize::from(c.level));
        }
        if c.slice != 0 {
            a.setSlice(usize::from(c.slice));
        }
        if c.depth_plane != 0 {
            a.setDepthPlane(c.depth_plane as usize);
        }
        // SAFETY: the caller's contract.
        a.setTexture(unsafe { obj(c.texture) });
        a.setLoadAction(MTLLoadAction(c.load_action as usize));
        a.setStoreAction(MTLStoreAction(c.store_action as usize));
        if c.resolve_texture != 0 {
            // SAFETY: as above.
            a.setResolveTexture(unsafe { obj(c.resolve_texture) });
            if c.resolve_level != 0 {
                a.setResolveLevel(usize::from(c.resolve_level));
            }
            if c.resolve_slice != 0 {
                a.setResolveSlice(usize::from(c.resolve_slice));
            }
            if c.resolve_depth_plane != 0 {
                a.setResolveDepthPlane(c.resolve_depth_plane as usize);
            }
        }
    }
    let depth = &info.depth;
    if depth.texture != 0 {
        let a = descriptor.depthAttachment();
        if depth.load_action == WMT_LOAD_ACTION_CLEAR {
            a.setClearDepth(f64::from(depth.clear_depth));
        }
        if depth.depth_plane != 0 {
            a.setDepthPlane(depth.depth_plane as usize);
        }
        if depth.level != 0 {
            a.setLevel(usize::from(depth.level));
        }
        if depth.slice != 0 {
            a.setSlice(usize::from(depth.slice));
        }
        // SAFETY: as above.
        a.setTexture(unsafe { obj(depth.texture) });
        a.setLoadAction(MTLLoadAction(depth.load_action as usize));
        a.setStoreAction(MTLStoreAction(depth.store_action as usize));
    }
    let stencil = &info.stencil;
    if stencil.texture != 0 {
        let a = descriptor.stencilAttachment();
        if stencil.load_action == WMT_LOAD_ACTION_CLEAR {
            a.setClearStencil(u32::from(stencil.clear_stencil));
        }
        if stencil.depth_plane != 0 {
            a.setDepthPlane(stencil.depth_plane as usize);
        }
        if stencil.level != 0 {
            a.setLevel(usize::from(stencil.level));
        }
        if stencil.slice != 0 {
            a.setSlice(usize::from(stencil.slice));
        }
        // SAFETY: as above.
        a.setTexture(unsafe { obj(stencil.texture) });
        a.setLoadAction(MTLLoadAction(stencil.load_action as usize));
        a.setStoreAction(MTLStoreAction(stencil.store_action as usize));
    }
    if info.default_raster_sample_count != 0 {
        descriptor.setDefaultRasterSampleCount(usize::from(info.default_raster_sample_count));
    }
    if info.render_target_array_length != 0 {
        descriptor.setRenderTargetArrayLength(usize::from(info.render_target_array_length));
    }
    descriptor.setRenderTargetHeight(info.render_target_height as usize);
    descriptor.setRenderTargetWidth(info.render_target_width as usize);
    if info.visibility_buffer != 0 {
        // SAFETY: as above.
        descriptor.setVisibilityResultBuffer(unsafe { obj(info.visibility_buffer) });
    }
    // Timestamps at the pass's end.
    if info.sample_buffers.iter().any(|s| s.sample_buffer != 0) {
        let samples = descriptor.sampleBufferAttachments();
        for (i, s) in info.sample_buffers.iter().enumerate() {
            if s.sample_buffer == 0 {
                continue;
            }
            // SAFETY: one of the descriptor's 4 sample buffer attachments.
            let a = unsafe { samples.objectAtIndexedSubscript(i) };
            // SAFETY: the caller's contract.
            a.setSampleBuffer(unsafe { obj(s.sample_buffer) });
            // SAFETY: the C's send of the guest's index: Metal checks it when it makes the encoder.
            unsafe { a.setStartOfVertexSampleIndex(u64_to_usize(s.start_of_vertex_sample_index)) };
            // SAFETY: Metal's value for no sample.
            unsafe { a.setEndOfVertexSampleIndex(MTLCounterDontSample) };
            // SAFETY: as above.
            unsafe { a.setStartOfFragmentSampleIndex(MTLCounterDontSample) };
            // SAFETY: the C's send of the guest's index, as above.
            unsafe { a.setEndOfFragmentSampleIndex(u64_to_usize(s.end_of_fragment_sample_index)) };
        }
    }
    if info.visibility_accumulate != 0 {
        descriptor.setVisibilityResultType(MTLVisibilityResultType::Accumulate);
    }
    if info.tile_height != 0 && info.tile_width != 0 {
        descriptor.setTileWidth(usize::from(info.tile_width));
        descriptor.setTileHeight(usize::from(info.tile_height));
    }
    descriptor
}

/// Resets an `in_use` re-entrancy flag on drop.
struct InUseGuard<'a>(&'a Cell<bool>);

impl Drop for InUseGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Thread-local reusable `MTLRenderPassDescriptor` and pre-fetched attachment handles.
struct RenderPassTls {
    descriptor: Retained<MTLRenderPassDescriptor>,
    colors: [Retained<MTLRenderPassColorAttachmentDescriptor>; 8],
    depth: Retained<MTLRenderPassDepthAttachmentDescriptor>,
    stencil: Retained<MTLRenderPassStencilAttachmentDescriptor>,
    samples: [Retained<MTLRenderPassSampleBufferAttachmentDescriptor>; 4],
    in_use: Cell<bool>,
    color_active: Cell<u8>,
    color_geom_dirty: Cell<u8>,
    color_resolve_dirty: Cell<u8>,
    depth_dirty: Cell<u8>,
    stencil_dirty: Cell<u8>,
    sample_mask: Cell<u8>,
    desc_dirty: Cell<u8>,
}

const DESC_DIRTY_RASTER_SAMPLES: u8 = 1 << 0;
const DESC_DIRTY_ARRAY_LEN: u8 = 1 << 1;
const DESC_DIRTY_VIS_ACCUM: u8 = 1 << 2;
const DESC_DIRTY_TILE: u8 = 1 << 3;

impl RenderPassTls {
    fn new() -> Self {
        let descriptor = MTLRenderPassDescriptor::new();
        let color_arr = descriptor.colorAttachments();
        let colors = core::array::from_fn(|i| {
            // SAFETY: indices `0..8` are valid color attachment descriptor entries.
            unsafe { color_arr.objectAtIndexedSubscript(i) }
        });
        let depth = descriptor.depthAttachment();
        let stencil = descriptor.stencilAttachment();
        let sample_arr = descriptor.sampleBufferAttachments();
        let samples = core::array::from_fn(|i| {
            // SAFETY: indices `0..4` are valid render sample-buffer attachment entries.
            unsafe { sample_arr.objectAtIndexedSubscript(i) }
        });
        Self {
            descriptor,
            colors,
            depth,
            stencil,
            samples,
            in_use: Cell::new(false),
            color_active: Cell::new(0),
            color_geom_dirty: Cell::new(0),
            color_resolve_dirty: Cell::new(0),
            depth_dirty: Cell::new(0),
            stencil_dirty: Cell::new(0),
            sample_mask: Cell::new(0),
            desc_dirty: Cell::new(0),
        }
    }

    /// Populates the TLS render pass descriptor from `info` and clears object pointers.
    ///
    /// Clears all Objective-C object pointers after creating the encoder so TLS never retains
    /// textures or buffers across passes.
    ///
    /// # Safety
    ///
    /// `info`'s handles are 0 or live objects of their kinds.
    unsafe fn encode(
        &self,
        cb: Option<&CommandBuffer>,
        info: &WMTRenderPassInfo,
    ) -> *mut AnyObject {
        self.in_use.set(true);
        let _guard = InUseGuard(&self.in_use);

        let prev_active = self.color_active.get();
        let prev_geom = self.color_geom_dirty.get();
        let prev_resolve = self.color_resolve_dirty.get();
        let mut next_active = 0_u8;
        let mut next_geom = 0_u8;
        let mut next_resolve = 0_u8;
        let mut tex_mask = 0_u8;
        let mut res_tex_mask = 0_u8;

        for (i, c) in info.colors.iter().enumerate() {
            let bit = 1_u8 << i;
            let a = &self.colors[i];
            if c.texture == 0 && c.resolve_texture == 0 && c.load_action == 0 && c.store_action == 0
            {
                if (prev_active & bit) != 0 {
                    a.setLoadAction(MTLLoadAction::DontCare);
                    a.setStoreAction(MTLStoreAction::DontCare);
                }
                if (prev_geom & bit) != 0 {
                    a.setLevel(0);
                    a.setSlice(0);
                    a.setDepthPlane(0);
                }
                if (prev_resolve & bit) != 0 {
                    a.setResolveLevel(0);
                    a.setResolveSlice(0);
                    a.setResolveDepthPlane(0);
                }
                continue;
            }
            next_active |= bit;
            if c.load_action == WMT_LOAD_ACTION_CLEAR {
                a.setClearColor(MTLClearColor {
                    red: c.clear_color.r,
                    green: c.clear_color.g,
                    blue: c.clear_color.b,
                    alpha: c.clear_color.a,
                });
            }
            let has_geom = c.level != 0 || c.slice != 0 || c.depth_plane != 0;
            if has_geom || (prev_geom & bit) != 0 {
                a.setLevel(usize::from(c.level));
                a.setSlice(usize::from(c.slice));
                a.setDepthPlane(c.depth_plane as usize);
                if has_geom {
                    next_geom |= bit;
                }
            }
            if c.texture != 0 {
                // SAFETY: the caller's contract.
                a.setTexture(unsafe { obj(c.texture) });
                tex_mask |= bit;
            }
            a.setLoadAction(MTLLoadAction(c.load_action as usize));
            a.setStoreAction(MTLStoreAction(c.store_action as usize));
            if c.resolve_texture != 0 {
                // SAFETY: as above.
                a.setResolveTexture(unsafe { obj(c.resolve_texture) });
                res_tex_mask |= bit;
                let has_resolve_geom =
                    c.resolve_level != 0 || c.resolve_slice != 0 || c.resolve_depth_plane != 0;
                if has_resolve_geom || (prev_resolve & bit) != 0 {
                    a.setResolveLevel(usize::from(c.resolve_level));
                    a.setResolveSlice(usize::from(c.resolve_slice));
                    a.setResolveDepthPlane(c.resolve_depth_plane as usize);
                    if has_resolve_geom {
                        next_resolve |= bit;
                    }
                }
            } else if (prev_resolve & bit) != 0 {
                a.setResolveLevel(0);
                a.setResolveSlice(0);
                a.setResolveDepthPlane(0);
            }
        }
        self.color_active.set(next_active);
        self.color_geom_dirty.set(next_geom);
        self.color_resolve_dirty.set(next_resolve);

        let depth = &info.depth;
        let prev_d = self.depth_dirty.get();
        let mut next_d = 0_u8;
        if depth.texture != 0 {
            next_d |= 1;
            if depth.load_action == WMT_LOAD_ACTION_CLEAR {
                self.depth.setClearDepth(f64::from(depth.clear_depth));
            }
            let has_geom = depth.level != 0 || depth.slice != 0 || depth.depth_plane != 0;
            if has_geom || (prev_d & 2) != 0 {
                self.depth.setDepthPlane(depth.depth_plane as usize);
                self.depth.setLevel(usize::from(depth.level));
                self.depth.setSlice(usize::from(depth.slice));
                if has_geom {
                    next_d |= 2;
                }
            }
            // SAFETY: as above.
            self.depth.setTexture(unsafe { obj(depth.texture) });
            self.depth
                .setLoadAction(MTLLoadAction(depth.load_action as usize));
            self.depth
                .setStoreAction(MTLStoreAction(depth.store_action as usize));
        } else {
            if (prev_d & 1) != 0 {
                self.depth.setLoadAction(MTLLoadAction::DontCare);
                self.depth.setStoreAction(MTLStoreAction::DontCare);
            }
            if (prev_d & 2) != 0 {
                self.depth.setDepthPlane(0);
                self.depth.setLevel(0);
                self.depth.setSlice(0);
            }
        }
        self.depth_dirty.set(next_d);

        let stencil = &info.stencil;
        let prev_s = self.stencil_dirty.get();
        let mut next_s = 0_u8;
        if stencil.texture != 0 {
            next_s |= 1;
            if stencil.load_action == WMT_LOAD_ACTION_CLEAR {
                self.stencil
                    .setClearStencil(u32::from(stencil.clear_stencil));
            }
            let has_geom = stencil.level != 0 || stencil.slice != 0 || stencil.depth_plane != 0;
            if has_geom || (prev_s & 2) != 0 {
                self.stencil.setDepthPlane(stencil.depth_plane as usize);
                self.stencil.setLevel(usize::from(stencil.level));
                self.stencil.setSlice(usize::from(stencil.slice));
                if has_geom {
                    next_s |= 2;
                }
            }
            // SAFETY: as above.
            self.stencil.setTexture(unsafe { obj(stencil.texture) });
            self.stencil
                .setLoadAction(MTLLoadAction(stencil.load_action as usize));
            self.stencil
                .setStoreAction(MTLStoreAction(stencil.store_action as usize));
        } else {
            if (prev_s & 1) != 0 {
                self.stencil.setLoadAction(MTLLoadAction::DontCare);
                self.stencil.setStoreAction(MTLStoreAction::DontCare);
            }
            if (prev_s & 2) != 0 {
                self.stencil.setDepthPlane(0);
                self.stencil.setLevel(0);
                self.stencil.setSlice(0);
            }
        }
        self.stencil_dirty.set(next_s);

        let prev_desc = self.desc_dirty.get();
        let mut next_desc = 0_u8;
        if info.default_raster_sample_count != 0 {
            self.descriptor
                .setDefaultRasterSampleCount(usize::from(info.default_raster_sample_count));
            next_desc |= DESC_DIRTY_RASTER_SAMPLES;
        } else if (prev_desc & DESC_DIRTY_RASTER_SAMPLES) != 0 {
            self.descriptor.setDefaultRasterSampleCount(0);
        }
        if info.render_target_array_length != 0 {
            self.descriptor
                .setRenderTargetArrayLength(usize::from(info.render_target_array_length));
            next_desc |= DESC_DIRTY_ARRAY_LEN;
        } else if (prev_desc & DESC_DIRTY_ARRAY_LEN) != 0 {
            self.descriptor.setRenderTargetArrayLength(0);
        }
        self.descriptor
            .setRenderTargetHeight(info.render_target_height as usize);
        self.descriptor
            .setRenderTargetWidth(info.render_target_width as usize);
        if info.visibility_buffer != 0 {
            // SAFETY: as above.
            self.descriptor
                .setVisibilityResultBuffer(unsafe { obj(info.visibility_buffer) });
        }
        if info.visibility_accumulate != 0 {
            self.descriptor
                .setVisibilityResultType(MTLVisibilityResultType::Accumulate);
            next_desc |= DESC_DIRTY_VIS_ACCUM;
        } else if (prev_desc & DESC_DIRTY_VIS_ACCUM) != 0 {
            self.descriptor
                .setVisibilityResultType(MTLVisibilityResultType::Reset);
        }
        if info.tile_height != 0 && info.tile_width != 0 {
            self.descriptor.setTileWidth(usize::from(info.tile_width));
            self.descriptor.setTileHeight(usize::from(info.tile_height));
            next_desc |= DESC_DIRTY_TILE;
        } else if (prev_desc & DESC_DIRTY_TILE) != 0 {
            self.descriptor.setTileWidth(0);
            self.descriptor.setTileHeight(0);
        }
        self.desc_dirty.set(next_desc);

        let prev_samples = self.sample_mask.get();
        let mut next_samples = 0_u8;
        for (i, s) in info.sample_buffers.iter().enumerate() {
            let bit = 1_u8 << i;
            let a = &self.samples[i];
            if s.sample_buffer != 0 {
                next_samples |= bit;
                // SAFETY: the caller's contract.
                a.setSampleBuffer(unsafe { obj(s.sample_buffer) });
                // SAFETY: the C's send of the guest's index: Metal checks it.
                unsafe {
                    a.setStartOfVertexSampleIndex(u64_to_usize(s.start_of_vertex_sample_index));
                };
                // SAFETY: Metal's value for no sample.
                unsafe { a.setEndOfVertexSampleIndex(MTLCounterDontSample) };
                // SAFETY: as above.
                unsafe { a.setStartOfFragmentSampleIndex(MTLCounterDontSample) };
                // SAFETY: the C's send of the guest's index, as above.
                unsafe {
                    a.setEndOfFragmentSampleIndex(u64_to_usize(s.end_of_fragment_sample_index));
                };
            } else if (prev_samples & bit) != 0 {
                // SAFETY: Metal's value for no sample.
                unsafe { a.setStartOfVertexSampleIndex(MTLCounterDontSample) };
                // SAFETY: Metal's value for no sample.
                unsafe { a.setEndOfVertexSampleIndex(MTLCounterDontSample) };
                // SAFETY: Metal's value for no sample.
                unsafe { a.setStartOfFragmentSampleIndex(MTLCounterDontSample) };
                // SAFETY: Metal's value for no sample.
                unsafe { a.setEndOfFragmentSampleIndex(MTLCounterDontSample) };
            }
        }
        self.sample_mask.set(next_samples);

        let enc = cb.map_or(null_mut(), |cb| cb.render_command_encoder(&self.descriptor));

        // Clear every Objective-C object pointer immediately so TLS retains nothing across passes.
        for (i, color) in self.colors.iter().enumerate() {
            let bit = 1_u8 << i;
            if (tex_mask & bit) != 0 {
                color.setTexture(None);
            }
            if (res_tex_mask & bit) != 0 {
                color.setResolveTexture(None);
            }
        }
        if depth.texture != 0 {
            self.depth.setTexture(None);
        }
        if stencil.texture != 0 {
            self.stencil.setTexture(None);
        }
        if info.visibility_buffer != 0 {
            self.descriptor.setVisibilityResultBuffer(None);
        }
        for (i, sample) in self.samples.iter().enumerate() {
            if (next_samples & (1_u8 << i)) != 0 {
                sample.setSampleBuffer(None);
            }
        }

        enc
    }
}

/// Thread-local reusable `MTLBlitPassDescriptor` and pre-fetched sample-buffer descriptors.
struct BlitPassTls {
    descriptor: Retained<MTLBlitPassDescriptor>,
    samples: [Retained<MTLBlitPassSampleBufferAttachmentDescriptor>; 4],
    in_use: Cell<bool>,
    prev_sample_mask: Cell<u8>,
}

impl BlitPassTls {
    fn new() -> Self {
        let descriptor = MTLBlitPassDescriptor::new();
        let array = descriptor.sampleBufferAttachments();
        let samples = core::array::from_fn(|i| {
            // SAFETY: indices `0..4` are valid blit sample-buffer attachment entries.
            unsafe { array.objectAtIndexedSubscript(i) }
        });
        Self {
            descriptor,
            samples,
            in_use: Cell::new(false),
            prev_sample_mask: Cell::new(0),
        }
    }

    /// Populates the TLS blit pass descriptor for `attachments` (`<= 4`).
    ///
    /// Creates the blit encoder and clears `sampleBuffer` pointers immediately afterwards.
    ///
    /// # Safety
    ///
    /// `attachments` handles are 0 or live `MTLCounterSampleBuffer` objects.
    unsafe fn encode(
        &self,
        cb: Option<&CommandBuffer>,
        attachments: &[WMTSampleBufferAttachmentInfo],
    ) -> *mut AnyObject {
        self.in_use.set(true);
        let _guard = InUseGuard(&self.in_use);

        let prev = self.prev_sample_mask.get();
        let mut next = 0_u8;
        for (i, d) in self.samples.iter().enumerate() {
            let bit = 1_u8 << i;
            if let Some(a) = attachments.get(i)
                && a.sample_buffer != 0
            {
                next |= bit;
                // SAFETY: caller contract.
                d.setSampleBuffer(unsafe { obj(a.sample_buffer) });
                // SAFETY: Metal validates the sample index when encoding.
                unsafe {
                    d.setStartOfEncoderSampleIndex(u64_to_usize(a.start_of_encoder_sample_index));
                }
                // SAFETY: Metal validates the sample index when encoding.
                unsafe {
                    d.setEndOfEncoderSampleIndex(u64_to_usize(a.end_of_encoder_sample_index));
                }
            } else if (prev & bit) != 0 {
                // SAFETY: `MTLCounterDontSample` resets previously active sample-buffer slots.
                unsafe { d.setStartOfEncoderSampleIndex(MTLCounterDontSample) };
                // SAFETY: `MTLCounterDontSample` resets previously active sample-buffer slots.
                unsafe { d.setEndOfEncoderSampleIndex(MTLCounterDontSample) };
            }
        }
        self.prev_sample_mask.set(next);

        let enc = cb.map_or(null_mut(), |cb| {
            cb.blit_command_encoder_with(&self.descriptor)
        });
        for (i, sample) in self.samples.iter().enumerate() {
            if (next & (1_u8 << i)) != 0 {
                sample.setSampleBuffer(None);
            }
        }
        enc
    }
}

/// Thread-local reusable `MTLComputePassDescriptor` and pre-fetched sample-buffer descriptors.
struct ComputePassTls {
    descriptor: Retained<MTLComputePassDescriptor>,
    samples: [Retained<MTLComputePassSampleBufferAttachmentDescriptor>; 4],
    in_use: Cell<bool>,
    prev_sample_mask: Cell<u8>,
}

impl ComputePassTls {
    fn new() -> Self {
        let descriptor = MTLComputePassDescriptor::new();
        let array = descriptor.sampleBufferAttachments();
        let samples = core::array::from_fn(|i| {
            // SAFETY: indices `0..4` are valid compute sample-buffer attachment entries.
            unsafe { array.objectAtIndexedSubscript(i) }
        });
        Self {
            descriptor,
            samples,
            in_use: Cell::new(false),
            prev_sample_mask: Cell::new(0),
        }
    }

    /// Populates the TLS compute pass descriptor for `attachments` (`<= 4`).
    ///
    /// Creates the compute encoder and clears `sampleBuffer` pointers immediately afterwards.
    ///
    /// # Safety
    ///
    /// `attachments` handles are 0 or live `MTLCounterSampleBuffer` objects.
    unsafe fn encode(
        &self,
        cb: Option<&CommandBuffer>,
        concurrent: bool,
        attachments: &[WMTSampleBufferAttachmentInfo],
    ) -> *mut AnyObject {
        self.in_use.set(true);
        let _guard = InUseGuard(&self.in_use);

        self.descriptor.setDispatchType(if concurrent {
            MTLDispatchType::Concurrent
        } else {
            MTLDispatchType::Serial
        });
        let prev = self.prev_sample_mask.get();
        let mut next = 0_u8;
        for (i, d) in self.samples.iter().enumerate() {
            let bit = 1_u8 << i;
            if let Some(a) = attachments.get(i)
                && a.sample_buffer != 0
            {
                next |= bit;
                // SAFETY: caller contract.
                d.setSampleBuffer(unsafe { obj(a.sample_buffer) });
                // SAFETY: Metal validates the sample index when encoding.
                unsafe {
                    d.setStartOfEncoderSampleIndex(u64_to_usize(a.start_of_encoder_sample_index));
                }
                // SAFETY: Metal validates the sample index when encoding.
                unsafe {
                    d.setEndOfEncoderSampleIndex(u64_to_usize(a.end_of_encoder_sample_index));
                }
            } else if (prev & bit) != 0 {
                // SAFETY: `MTLCounterDontSample` resets previously active sample-buffer slots.
                unsafe { d.setStartOfEncoderSampleIndex(MTLCounterDontSample) };
                // SAFETY: `MTLCounterDontSample` resets previously active sample-buffer slots.
                unsafe { d.setEndOfEncoderSampleIndex(MTLCounterDontSample) };
            }
        }
        self.prev_sample_mask.set(next);

        let enc = cb.map_or(null_mut(), |cb| {
            cb.compute_command_encoder_with(&self.descriptor)
        });
        for (i, sample) in self.samples.iter().enumerate() {
            if (next & (1_u8 << i)) != 0 {
                sample.setSampleBuffer(None);
            }
        }
        enc
    }
}

thread_local! {
    static RENDER_PASS_TLS: RenderPassTls = RenderPassTls::new();
    static BLIT_PASS_TLS: BlitPassTls = BlitPassTls::new();
    static COMPUTE_PASS_TLS: ComputePassTls = ComputePassTls::new();
}

/// Encodes a render command encoder via TLS descriptor reuse, falling back on re-entrancy.
///
/// # Safety
///
/// `info` handles are 0 or live objects of their kinds.
unsafe fn render_with_tls_descriptor(
    cb: Option<&CommandBuffer>,
    info: &WMTRenderPassInfo,
) -> *mut AnyObject {
    RENDER_PASS_TLS.with(|tls| {
        if !tls.in_use.get() {
            // SAFETY: caller contract.
            return unsafe { tls.encode(cb, info) };
        }
        // SAFETY: caller contract (re-entrant fallback).
        let descriptor = unsafe { render_pass_descriptor(info) };
        cb.map_or(null_mut(), |cb| cb.render_command_encoder(&descriptor))
    })
}

/// Encodes a blit command encoder via TLS descriptor reuse when `attachments.len() <= 4`.
///
/// # Safety
///
/// `attachments` handles are 0 or live `MTLCounterSampleBuffer` objects.
unsafe fn blit_with_tls_descriptor(
    cb: Option<&CommandBuffer>,
    attachments: &[WMTSampleBufferAttachmentInfo],
) -> *mut AnyObject {
    if attachments.len() <= 4 {
        let res = BLIT_PASS_TLS.with(|tls| {
            if tls.in_use.get() {
                None
            } else {
                // SAFETY: caller contract.
                Some(unsafe { tls.encode(cb, attachments) })
            }
        });
        if let Some(enc) = res {
            return enc;
        }
    }
    let descriptor = MTLBlitPassDescriptor::new();
    if attachments.iter().any(|a| a.sample_buffer != 0) {
        let array = descriptor.sampleBufferAttachments();
        for (i, a) in attachments.iter().enumerate() {
            if a.sample_buffer == 0 {
                continue;
            }
            // SAFETY: the C's index, unclamped: Metal checks it.
            let d = unsafe { array.objectAtIndexedSubscript(i) };
            // SAFETY: as above.
            d.setSampleBuffer(unsafe { obj(a.sample_buffer) });
            // SAFETY: Metal checks the index when creating the encoder.
            unsafe {
                d.setStartOfEncoderSampleIndex(u64_to_usize(a.start_of_encoder_sample_index));
            }
            // SAFETY: Metal checks the index when creating the encoder.
            unsafe { d.setEndOfEncoderSampleIndex(u64_to_usize(a.end_of_encoder_sample_index)) };
        }
    }
    cb.map_or(null_mut(), |cb| cb.blit_command_encoder_with(&descriptor))
}

/// Encodes a compute command encoder via TLS descriptor reuse when `attachments.len() <= 4`.
///
/// # Safety
///
/// `attachments` handles are 0 or live `MTLCounterSampleBuffer` objects.
unsafe fn compute_with_tls_descriptor(
    cb: Option<&CommandBuffer>,
    concurrent: bool,
    attachments: &[WMTSampleBufferAttachmentInfo],
) -> *mut AnyObject {
    if attachments.len() <= 4 {
        let res = COMPUTE_PASS_TLS.with(|tls| {
            if tls.in_use.get() {
                None
            } else {
                // SAFETY: caller contract.
                Some(unsafe { tls.encode(cb, concurrent, attachments) })
            }
        });
        if let Some(enc) = res {
            return enc;
        }
    }
    let descriptor = MTLComputePassDescriptor::new();
    descriptor.setDispatchType(if concurrent {
        MTLDispatchType::Concurrent
    } else {
        MTLDispatchType::Serial
    });
    if attachments.iter().any(|a| a.sample_buffer != 0) {
        let array = descriptor.sampleBufferAttachments();
        for (i, a) in attachments.iter().enumerate() {
            if a.sample_buffer == 0 {
                continue;
            }
            // SAFETY: the C's index, unclamped: Metal checks it.
            let d = unsafe { array.objectAtIndexedSubscript(i) };
            // SAFETY: as above.
            d.setSampleBuffer(unsafe { obj(a.sample_buffer) });
            // SAFETY: Metal checks the index when creating the encoder.
            unsafe {
                d.setStartOfEncoderSampleIndex(u64_to_usize(a.start_of_encoder_sample_index));
            }
            // SAFETY: Metal checks the index when creating the encoder.
            unsafe { d.setEndOfEncoderSampleIndex(u64_to_usize(a.end_of_encoder_sample_index)) };
        }
    }
    cb.map_or(null_mut(), |cb| {
        cb.compute_command_encoder_with(&descriptor)
    })
}

/// Runs the native host's present hook, when it set one, with the two handles.
#[cfg(feature = "native")]
fn present_hook(cmdbuf: u64, drawable: u64) {
    let hook = PRESENT_HOOK.load(core::sync::atomic::Ordering::Relaxed);
    if hook.is_null() {
        return;
    }
    // SAFETY: a `PresentHook` that `set_present_hook` stored.
    let hook = unsafe { core::mem::transmute::<*mut c_void, PresentHook>(hook) };
    let cmdbuf = core::ptr::with_exposed_provenance_mut(u64_to_usize(cmdbuf));
    let drawable = core::ptr::with_exposed_provenance_mut(u64_to_usize(drawable));
    // SAFETY: the host's hook, which takes the two handles as the C passed them.
    unsafe { hook(cmdbuf, drawable) };
}

/// No present hook outside the native build.
#[cfg(not(feature = "native"))]
const fn present_hook(_cmdbuf: u64, _drawable: u64) {}

/// Action returned by [`BufferCache::set_buffer`].
pub(super) enum BufferAction {
    Skip,
    SetOffset,
    SetBuffer,
}

/// Zero-`_memset` per-stage 32-slot `(buffer, offset)` cache using a `u32` validity bitmask.
pub(super) struct BufferCache {
    valid_mask: u32,
    slots: [MaybeUninit<(u64, usize)>; 32],
}

impl BufferCache {
    pub(super) const fn new() -> Self {
        Self {
            valid_mask: 0,
            slots: [const { MaybeUninit::uninit() }; 32],
        }
    }

    pub(super) fn set_buffer(&mut self, index: usize, buffer: u64, offset: usize) -> BufferAction {
        if index >= 32 {
            return BufferAction::SetBuffer;
        }
        let bit = 1_u32 << index;
        if (self.valid_mask & bit) != 0 {
            // SAFETY: `self.valid_mask` bit `index` guarantees `self.slots[index]` is initialized.
            let slot = unsafe { self.slots[index].assume_init_mut() };
            if *slot == (buffer, offset) {
                return BufferAction::Skip;
            }
            if slot.0 == buffer && buffer != 0 {
                slot.1 = offset;
                return BufferAction::SetOffset;
            }
            *slot = (buffer, offset);
        } else {
            self.slots[index].write((buffer, offset));
            self.valid_mask |= bit;
        }
        BufferAction::SetBuffer
    }

    pub(super) const fn set_offset(&mut self, index: usize, offset: usize) -> bool {
        if index < 32 {
            let bit = 1_u32 << index;
            if (self.valid_mask & bit) != 0 {
                // SAFETY: `self.valid_mask` bit `index` guarantees `self.slots[index]` is initialized.
                let slot = unsafe { self.slots[index].assume_init_mut() };
                if slot.1 == offset {
                    return false;
                }
                slot.1 = offset;
            }
        }
        true
    }

    pub(super) const fn invalidate(&mut self, index: usize) {
        if index < 32 {
            self.valid_mask &= !(1_u32 << index);
        }
    }

    pub(super) const fn clear(&mut self) {
        self.valid_mask = 0;
    }
}

/// Zero-`memset` 128-slot texture handle cache using a `u128` validity bitmask.
pub(super) struct TextureCache {
    valid: u128,
    slots: [MaybeUninit<u64>; 128],
}

impl TextureCache {
    pub(super) const fn new() -> Self {
        Self {
            valid: 0,
            slots: [const { MaybeUninit::uninit() }; 128],
        }
    }

    pub(super) const fn bind(&mut self, index: usize, handle: u64) -> bool {
        if index >= 128 {
            return true;
        }
        let bit = 1_u128 << index;
        if (self.valid & bit) != 0 {
            // SAFETY: `self.valid` bit `index` guarantees `self.slots[index]` is initialized.
            let slot = unsafe { self.slots[index].assume_init_mut() };
            if *slot == handle {
                return false;
            }
            *slot = handle;
        } else {
            self.slots[index].write(handle);
            self.valid |= bit;
        }
        true
    }
}

/// Zero-`memset` 16-slot sampler state handle cache using a `u16` validity bitmask.
pub(super) struct SamplerCache {
    valid: u16,
    slots: [MaybeUninit<u64>; 16],
}

impl SamplerCache {
    pub(super) const fn new() -> Self {
        Self {
            valid: 0,
            slots: [const { MaybeUninit::uninit() }; 16],
        }
    }

    pub(super) const fn bind(&mut self, index: usize, handle: u64) -> bool {
        if index >= 16 {
            return true;
        }
        let bit = 1_u16 << index;
        if (self.valid & bit) != 0 {
            // SAFETY: `self.valid` bit `index` guarantees `self.slots[index]` is initialized.
            let slot = unsafe { self.slots[index].assume_init_mut() };
            if *slot == handle {
                return false;
            }
            *slot = handle;
        } else {
            self.slots[index].write(handle);
            self.valid |= bit;
        }
        true
    }
}

/// Zero-`memset` 64-slot direct-mapped `useResource:usage:stages:` deduplication cache.
pub(super) struct UseResourceCache {
    valid_mask: u64,
    slots: [MaybeUninit<(u64, [u8; 4])>; 64],
}

impl UseResourceCache {
    pub(super) const fn new() -> Self {
        Self {
            valid_mask: 0,
            slots: [const { MaybeUninit::uninit() }; 64],
        }
    }

    pub(super) fn should_send(&mut self, resource: u64, usage: usize, stages: usize) -> bool {
        if resource == 0 || (usage & !0x7) != 0 || stages == 0 || (stages & !0xFF) != 0 {
            return true;
        }
        let Ok(st) = u8::try_from(stages) else {
            return true;
        };
        let idx = usize::try_from(((resource >> 4) ^ (resource >> 12)) & 63).unwrap_or(0);
        let bit = 1_u64 << idx;
        if (self.valid_mask & bit) != 0 {
            // SAFETY: `self.valid_mask` bit `idx` guarantees `self.slots[idx]` is initialized.
            let slot = unsafe { self.slots[idx].assume_init_mut() };
            if slot.0 == resource {
                let masks = &mut slot.1;
                let covered = (usage != 0 || (masks[0] & st) == st)
                    && ((usage & 1) == 0 || (masks[1] & st) == st)
                    && ((usage & 2) == 0 || (masks[2] & st) == st)
                    && ((usage & 4) == 0 || (masks[3] & st) == st);
                if covered {
                    return false;
                }
                if usage == 0 {
                    masks[0] |= st;
                }
                if (usage & 1) != 0 {
                    masks[1] |= st;
                }
                if (usage & 2) != 0 {
                    masks[2] |= st;
                }
                if (usage & 4) != 0 {
                    masks[3] |= st;
                }
                return true;
            }
        }
        let mut masks = [0_u8; 4];
        if usage == 0 {
            masks[0] = st;
        }
        if (usage & 1) != 0 {
            masks[1] = st;
        }
        if (usage & 2) != 0 {
            masks[2] = st;
        }
        if (usage & 4) != 0 {
            masks[3] = st;
        }
        self.slots[idx].write((resource, masks));
        self.valid_mask |= bit;
        true
    }
}

/// The command at `at`, as its type's structure.
///
/// # Safety
///
/// `at` points to a live, aligned `T` that nothing writes during `'a`.
const unsafe fn body<'a, T>(at: MemPtr) -> &'a T {
    // SAFETY: the caller's contract.
    unsafe { &*raw::<T>(at) }
}

/// The address a `WMTMemoryPointer` holds, as a pointer.
const fn raw<T>(p: MemPtr) -> *mut T {
    core::ptr::with_exposed_provenance_mut(u64_to_usize(p.ptr))
}

/// A `WMTSize` as an `MTLSize`.
const fn size(s: &WMTSize) -> MTLSize {
    MTLSize {
        width: u64_to_usize(s.width),
        height: u64_to_usize(s.height),
        depth: u64_to_usize(s.depth),
    }
}

/// A `WMTOrigin` as an `MTLOrigin`.
const fn origin(o: &WMTOrigin) -> MTLOrigin {
    MTLOrigin {
        x: u64_to_usize(o.x),
        y: u64_to_usize(o.y),
        z: u64_to_usize(o.z),
    }
}

/// A command's `location` and `length` as an `NSRange`.
const fn range(location: usize, length: usize) -> NSRange {
    NSRange { location, length }
}

#[cfg(test)]
mod tests;
