//! Unit tests for `queue`: `order_as_cpp`, `plan_merge_as_cpp`, `serial_unless_overlap`,
//!
//! `timestamp_folding_as_cpp`, `cmdbuf_slots_clamped`, `execute_allocates_as_cpp`, and
//! `framegen_order_joins`.

use core::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr,
};

use dxmt_core::presenter::framegen::Order as FrameGenOrderTrait;
use winemetal_sys::{
    Obj,
    wire::{
        MemPtr, WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER, WMT_BLIT_COMMAND_FILL_BUFFER,
        WMT_BLIT_COMMAND_RESOLVE_COUNTERS, WMT_BLIT_COMMAND_UPDATE_FENCE,
        WMT_BLIT_COMMAND_WAIT_FOR_FENCE, WMT_COMPUTE_COMMAND_SET_BUFFER,
        WMT_COMPUTE_COMMAND_SET_BYTES, WMT_COMPUTE_COMMAND_UPDATE_FENCE,
        WMT_COMPUTE_COMMAND_USE_RESOURCE, WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE,
        WMT_LOAD_ACTION_CLEAR, WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD,
        WMT_RENDER_COMMAND_DRAW, WMT_RENDER_COMMAND_SET_PSO, WMT_RENDER_COMMAND_UPDATE_FENCE,
        WMT_RENDER_COMMAND_WAIT_FOR_FENCE, WMT_RENDER_STAGE_FRAGMENT, WMT_RENDER_STAGE_PRE_RASTER,
        WMT_RENDER_STAGE_VERTEX, WMT_STORE_ACTION_DONT_CARE, WMT_STORE_ACTION_STORE,
        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE, WMTBufferInfo, WMTClearColor,
        WMTColorAttachmentInfo, WMTDepthAttachmentInfo, WMTRenderPassInfo,
        WMTRenderPassSampleBufferInfo, WMTSampleBufferAttachmentInfo, WMTStencilAttachmentInfo,
        WmtcmdBase, WmtcmdBlitCopyFromBufferToBuffer, WmtcmdBlitFenceOp, WmtcmdBlitFillbuffer,
        WmtcmdBlitNop, WmtcmdBlitResolvecounters, WmtcmdComputeFenceOp, WmtcmdComputeNop,
        WmtcmdComputeSetbuffer, WmtcmdComputeSetbytes, WmtcmdRenderDraw, WmtcmdRenderFenceOp,
        WmtcmdRenderNop, WmtcmdRenderSetpso,
    },
};

use super::{
    Queue,
    merge::{MergePlan, apply_clear, clear_target, same_target},
    order::{FrameGenOrder, NO_FENCE, OrderState, draws, serial_from_env},
    render_join_stage, slots_from_env,
    timestamp::{DONT_SAMPLE, LoneReason, RingSampling, TimestampState},
};
use crate::{
    device::Device,
    encoder::{
        BLIT_READS_CAP, BarrierOpacity, BlitEncoderData, ClearEncoderData, EncoderData,
        EncoderSample, EncoderType, RenderEncoderColorAttachmentData, RenderEncoderData,
        RenderEncoderDepthAttachmentData, RenderEncoderStencilAttachmentData, Submission,
    },
    list::List,
    tests::count_allocs,
};

thread_local! {
    static RECORD_BLIT: Cell<bool> = const { Cell::new(false) };
    static BLIT_OPS: RefCell<Vec<(u64, u16, u64)>> = const { RefCell::new(Vec::new()) };
    static COMPUTE_CONCURRENT_FLAGS: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
    static SIGNAL_EVENT_CALLS: RefCell<Vec<(u64, u64, u64)>> = const { RefCell::new(Vec::new()) };
    static RECORD_FENCES: Cell<bool> = const { Cell::new(false) };
    static RENDER_FENCE_OPS: RefCell<Vec<Vec<(u16, u64)>>> = const { RefCell::new(Vec::new()) };
    static RENDER_FENCE_STAGES: RefCell<Vec<Vec<(u16, u64, u8)>>> =
        const { RefCell::new(Vec::new()) };
    static COMPUTE_FENCE_OPS: RefCell<Vec<Vec<(u16, u64)>>> = const { RefCell::new(Vec::new()) };
    static BLIT_ENCODER_COUNT: Cell<usize> = const { Cell::new(0) };
    static BLIT_SAMPLE_ATTACHED: Cell<bool> = const { Cell::new(false) };
    static TEMPORAL_SCALE_FENCES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static LAST_RENDER_PASS_INFO: RefCell<Option<WMTRenderPassInfo>> = const { RefCell::new(None) };
    static RECORD_SCATTER: Cell<bool> = const { Cell::new(false) };
    static COMPUTE_SCATTER_OPS: RefCell<Vec<(u16, u64, u64)>> = const { RefCell::new(Vec::new()) };
    static RECORD_COMMITS: Cell<bool> = const { Cell::new(false) };
    static COMMIT_COUNT: Cell<usize> = const { Cell::new(0) };
    static RECORD_WAIT_EVENTS: Cell<bool> = const { Cell::new(false) };
    static WAIT_EVENT_CALLS: RefCell<Vec<(u64, u64, u64)>> = const { RefCell::new(Vec::new()) };
    static CUSTOM_RING_HANDLE: Cell<u64> = const { Cell::new(0) };
    static NEXT_SHARED_EVENT_HANDLE: Cell<u64> = const { Cell::new(0) };
    static SHARED_EVENT_TRACKING: Cell<bool> = const { Cell::new(false) };
    static SHARED_SIGNALED_VALUES: RefCell<rustc_hash::FxHashMap<u64, u64>> =
        RefCell::new(rustc_hash::FxHashMap::default());
    static DEFER_NOTIFY: Cell<bool> = const { Cell::new(false) };
    static DEFERRED_NOTIFIES: RefCell<Vec<(u64, u64, extern "C" fn(*mut c_void), usize)>> =
        const { RefCell::new(Vec::new()) };
    static NEW_BUFFER_LOG: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    static RECORD_NEW_BUFFER: Cell<bool> = const { Cell::new(false) };
}

static GPU_TS_RESOLVE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
const NO_CPU_RESOLVE_SENTINEL_CSB: u64 = 0xF100_9999;
const BOUNDED_FALLBACK_CSB: u64 = 0xF199;
const ZERO_LEAD_FALLBACK_CSB: u64 = 0xF19A;
const SAMPLE_TS_DEVICE_SENTINEL: u64 = 0x1099;
static BLOCKED_WAIT_SHARED_EVENT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static BLOCKED_WAIT_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(true), std::sync::Condvar::new());
static BLOCKED_WAIT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static FIX_A_TRACKED_SHARED_HANDLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FIX_A_TRACKED_SHARED_VALUE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FIX_A_TRANS_SHARED_HANDLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FIX_A_TRANS_SHARED_VALUE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[unsafe(export_name = "MTLDevice_newBuffer")]
extern "C-unwind" fn fake_new_buffer(_device: u64, info: *mut WMTBufferInfo) -> u64 {
    if !info.is_null() && RECORD_NEW_BUFFER.try_with(Cell::get).unwrap_or(false) {
        // SAFETY: `info` is valid during `MTLDevice_newBuffer`.
        let len = unsafe { (*info).length };
        // SAFETY: `info` is valid during `MTLDevice_newBuffer`.
        let mem = unsafe { (*info).memory.ptr };
        NEW_BUFFER_LOG.with(|log| log.borrow_mut().push((len, mem)));
    }
    0x9000
}

static CMDBUF_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const GATED_QUEUE_SENTINEL: u64 = 0x7001_BEEF;
static CUSTOM_CMDBUF_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const CUSTOM_GATED_QUEUE_SENTINEL: u64 = 0x7002_BEEF;
static DEFER_SIGNAL_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const DEFER_SIGNAL_QUEUE_SENTINEL: u64 = 0x7003_BEEF;
static WAIT_PENDING_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const WAIT_PENDING_QUEUE_SENTINEL: u64 = 0x7004_BEEF;
static PIGGYBACK_SIGNAL_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const PIGGYBACK_SIGNAL_QUEUE_SENTINEL: u64 = 0x7005_BEEF;
static FIX_A_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const FIX_A_QUEUE_SENTINEL: u64 = 0x7006_BEEF;
static RESOLVE_SEQ_GATE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());
const RESOLVE_SEQ_QUEUE_SENTINEL: u64 = 0x7007_BEEF;
static PIGGYBACK_TRACKED_SHARED_HANDLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static PIGGYBACK_TRACKED_SHARED_VALUE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static RESOLVE_SEQ_TRACKED_SHARED_HANDLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static RESOLVE_SEQ_TRACKED_SHARED_VALUE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[unsafe(export_name = "MTLCommandQueue_commandBuffer")]
extern "C-unwind" fn fake_command_buffer(queue: u64) -> u64 {
    if queue == GATED_QUEUE_SENTINEL {
        GATED_QUEUE_SENTINEL
    } else if queue == CUSTOM_GATED_QUEUE_SENTINEL {
        CUSTOM_GATED_QUEUE_SENTINEL
    } else if queue == DEFER_SIGNAL_QUEUE_SENTINEL {
        DEFER_SIGNAL_QUEUE_SENTINEL
    } else if queue == WAIT_PENDING_QUEUE_SENTINEL {
        WAIT_PENDING_QUEUE_SENTINEL
    } else if queue == PIGGYBACK_SIGNAL_QUEUE_SENTINEL {
        PIGGYBACK_SIGNAL_QUEUE_SENTINEL
    } else if queue == FIX_A_QUEUE_SENTINEL {
        FIX_A_QUEUE_SENTINEL
    } else if queue == RESOLVE_SEQ_QUEUE_SENTINEL {
        RESOLVE_SEQ_QUEUE_SENTINEL
    } else {
        0x7000
    }
}

#[unsafe(export_name = "MTLCommandBuffer_blitCommandEncoder")]
extern "C-unwind" fn fake_blit_encoder(_cmdbuf: u64) -> u64 {
    BLIT_ENCODER_COUNT.with(|c| c.set(c.get() + 1));
    0x8000
}

#[unsafe(export_name = "MTLCommandBuffer_blitCommandEncoderWithSampleBuffers")]
extern "C-unwind" fn fake_blit_encoder_samples(
    _cmdbuf: u64,
    _attachments: *mut WMTSampleBufferAttachmentInfo,
    _count: u64,
) -> u64 {
    BLIT_ENCODER_COUNT.with(|c| c.set(c.get() + 1));
    BLIT_SAMPLE_ATTACHED.with(|b| b.set(true));
    0x8001
}

#[unsafe(export_name = "MTLCommandBuffer_encodeTemporalScale")]
extern "C-unwind" fn fake_encode_temporal_scale(
    _cmdbuf: u64,
    _scaler: u64,
    _color: u64,
    _output: u64,
    _depth: u64,
    _motion: u64,
    _exposure: u64,
    fence: u64,
    _props: *const winemetal_sys::wire::WMTFXTemporalScalerProps,
    _reactive: u64,
) {
    TEMPORAL_SCALE_FENCES.with(|v| v.borrow_mut().push(fence));
}

#[unsafe(export_name = "MTLCommandBuffer_computeCommandEncoder")]
extern "C-unwind" fn fake_compute_encoder(_cmdbuf: u64, concurrent: bool) -> u64 {
    COMPUTE_CONCURRENT_FLAGS.with(|flags| flags.borrow_mut().push(concurrent));
    0x8100
}

#[unsafe(export_name = "MTLCommandBuffer_computeCommandEncoderWithSampleBuffers")]
extern "C-unwind" fn fake_compute_encoder_samples(
    _cmdbuf: u64,
    concurrent: bool,
    _attachments: *mut WMTSampleBufferAttachmentInfo,
    _count: u64,
) -> u64 {
    COMPUTE_CONCURRENT_FLAGS.with(|flags| flags.borrow_mut().push(concurrent));
    0x8101
}

#[unsafe(export_name = "MTLComputeCommandEncoder_encodeCommands")]
extern "C-unwind" fn fake_compute_encode_commands(_encoder: u64, cmd_head: *const WmtcmdBase) {
    let rec_fences = RECORD_FENCES.try_with(Cell::get).unwrap_or(false);
    let rec_scatter = RECORD_SCATTER.try_with(Cell::get).unwrap_or(false);
    if !rec_fences && !rec_scatter {
        return;
    }
    let mut ops = Vec::new();
    let mut cur = cmd_head;
    while !cur.is_null() {
        // SAFETY: `cur` points to a valid `WmtcmdBase` node in the test command chain.
        let base = unsafe { *cur };
        if rec_fences
            && (base.r#type == WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE
                || base.r#type == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        {
            // SAFETY: `r#type` selects `WmtcmdComputeFenceOp`.
            let fence = unsafe { (*cur.cast::<WmtcmdComputeFenceOp>()).fence };
            ops.push((base.r#type, fence));
        }
        if rec_scatter {
            let (a, b) = match base.r#type {
                WMT_COMPUTE_COMMAND_SET_BUFFER => {
                    // SAFETY: `r#type` selects `WmtcmdComputeSetbuffer`.
                    let c = unsafe { &*cur.cast::<WmtcmdComputeSetbuffer>() };
                    (u64::from(c.index), c.buffer)
                }
                WMT_COMPUTE_COMMAND_SET_BYTES => {
                    // SAFETY: `r#type` selects `WmtcmdComputeSetbytes`.
                    let c = unsafe { &*cur.cast::<WmtcmdComputeSetbytes>() };
                    (u64::from(c.index), c.length)
                }
                _ => (0, 0),
            };
            COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().push((base.r#type, a, b)));
        }
        cur = base.next.ptr as *const WmtcmdBase;
    }
    if rec_fences {
        COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().push(ops));
    }
}

#[unsafe(export_name = "MTLCommandBuffer_renderCommandEncoder")]
extern "C-unwind" fn fake_render_command_encoder(
    _cmdbuf: u64,
    info: *mut WMTRenderPassInfo,
) -> u64 {
    if !info.is_null() {
        // SAFETY: `info` is valid for the duration of `renderCommandEncoder`.
        let copy = unsafe { ptr::read(info) };
        LAST_RENDER_PASS_INFO.with(|cell| *cell.borrow_mut() = Some(copy));
    }
    0x8200
}

#[unsafe(export_name = "MTLRenderCommandEncoder_encodeCommands")]
extern "C-unwind" fn fake_render_encode_commands(_encoder: u64, cmd_head: *const WmtcmdBase) {
    if !RECORD_FENCES.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let mut ops = Vec::new();
    let mut staged = Vec::new();
    let mut cur = cmd_head;
    while !cur.is_null() {
        // SAFETY: `cur` points to a valid `WmtcmdBase` node in the test command chain.
        let base = unsafe { *cur };
        if base.r#type == WMT_RENDER_COMMAND_WAIT_FOR_FENCE
            || base.r#type == WMT_RENDER_COMMAND_UPDATE_FENCE
        {
            // SAFETY: `r#type` selects `WmtcmdRenderFenceOp`.
            let op = unsafe { *cur.cast::<WmtcmdRenderFenceOp>() };
            ops.push((base.r#type, op.fence));
            staged.push((base.r#type, op.fence, op.stages));
        }
        cur = base.next.ptr as *const WmtcmdBase;
    }
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().push(ops));
    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().push(staged));
}

#[unsafe(export_name = "MTLDevice_newEvent")]
extern "C-unwind" fn fake_new_event(_device: u64) -> u64 {
    0xE100
}

#[unsafe(export_name = "MTLDevice_newSharedEvent")]
extern "C-unwind" fn fake_new_shared_event(_device: u64) -> u64 {
    let next = NEXT_SHARED_EVENT_HANDLE.try_with(Cell::get).unwrap_or(0);
    if next != 0 {
        NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(next + 1));
        next
    } else {
        0xE200
    }
}

#[unsafe(export_name = "MTLSharedEvent_signaledValue")]
extern "C-unwind" fn fake_shared_event_signaled_value(event: u64) -> u64 {
    if event != 0
        && event == PIGGYBACK_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        return PIGGYBACK_TRACKED_SHARED_VALUE.load(std::sync::atomic::Ordering::Acquire);
    }
    if event != 0
        && event == RESOLVE_SEQ_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        return RESOLVE_SEQ_TRACKED_SHARED_VALUE.load(std::sync::atomic::Ordering::Acquire);
    }
    if event != 0 && event == FIX_A_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        return FIX_A_TRACKED_SHARED_VALUE.load(std::sync::atomic::Ordering::Acquire);
    }
    if event != 0 && event == FIX_A_TRANS_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire) {
        return FIX_A_TRANS_SHARED_VALUE.load(std::sync::atomic::Ordering::Acquire);
    }
    if SHARED_EVENT_TRACKING.try_with(Cell::get).unwrap_or(false) {
        return SHARED_SIGNALED_VALUES.with(|m| m.borrow().get(&event).copied().unwrap_or(0));
    }
    0
}

#[unsafe(export_name = "MTLSharedEvent_signalValue")]
extern "C-unwind" fn fake_shared_event_signal_value(event: u64, value: u64) {
    if event != 0
        && event == PIGGYBACK_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        PIGGYBACK_TRACKED_SHARED_VALUE.store(value, std::sync::atomic::Ordering::Release);
    }
    if event != 0
        && event == RESOLVE_SEQ_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        RESOLVE_SEQ_TRACKED_SHARED_VALUE.store(value, std::sync::atomic::Ordering::Release);
    }
    if event != 0 && event == FIX_A_TRACKED_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire)
    {
        FIX_A_TRACKED_SHARED_VALUE.store(value, std::sync::atomic::Ordering::Release);
    }
    if event != 0 && event == FIX_A_TRANS_SHARED_HANDLE.load(std::sync::atomic::Ordering::Acquire) {
        FIX_A_TRANS_SHARED_VALUE.store(value, std::sync::atomic::Ordering::Release);
    }
    if SHARED_EVENT_TRACKING.try_with(Cell::get).unwrap_or(false) {
        SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().insert(event, value));
    }
}

#[unsafe(export_name = "wmt_native_notify_shared_event")]
extern "C" fn fake_native_notify_shared_event(
    shared: u64,
    value: u64,
    cb: extern "C" fn(*mut c_void),
    ctx: *mut c_void,
) {
    if DEFER_NOTIFY.try_with(Cell::get).unwrap_or(false) {
        DEFERRED_NOTIFIES.with(|v| {
            v.borrow_mut()
                .push((shared, value, cb, ctx.expose_provenance()));
        });
        return;
    }
    cb(ctx);
}

#[unsafe(export_name = "MTLSharedEvent_waitUntilSignaledValue")]
extern "C-unwind" fn fake_shared_event_wait_until_signaled_value(
    event: u64,
    _value: u64,
    _timeout_ms: u64,
) -> bool {
    if event != 0 && event == BLOCKED_WAIT_SHARED_EVENT.load(std::sync::atomic::Ordering::Acquire) {
        let mut guard = BLOCKED_WAIT_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*guard {
            guard = BLOCKED_WAIT_GATE
                .1
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(guard);
    }
    true
}

#[unsafe(export_name = "MTLDevice_sampleTimestamps")]
extern "C-unwind" fn fake_device_sample_timestamps(
    device: u64,
    cpu_timestamp: *mut u64,
    gpu_timestamp: *mut u64,
) {
    let ts = if device == SAMPLE_TS_DEVICE_SENTINEL {
        777_000
    } else {
        1
    };
    if !cpu_timestamp.is_null() {
        // SAFETY: `cpu_timestamp` is caller-owned writable memory.
        unsafe { cpu_timestamp.write(ts) };
    }
    if !gpu_timestamp.is_null() {
        // SAFETY: `gpu_timestamp` is caller-owned writable memory.
        unsafe { gpu_timestamp.write(ts) };
    }
}

#[unsafe(export_name = "MTLCommandBuffer_encodeSignalEvent")]
extern "C-unwind" fn fake_encode_signal_event(cmdbuf: u64, event: u64, value: u64) {
    SIGNAL_EVENT_CALLS.with(|calls| calls.borrow_mut().push((cmdbuf, event, value)));
}

#[unsafe(export_name = "MTLCommandBuffer_encodeWaitForEvent")]
extern "C-unwind" fn fake_encode_wait_for_event(cmdbuf: u64, event: u64, value: u64) {
    if RECORD_WAIT_EVENTS.try_with(Cell::get).unwrap_or(false) {
        WAIT_EVENT_CALLS.with(|calls| calls.borrow_mut().push((cmdbuf, event, value)));
    }
}

#[unsafe(export_name = "MTLCommandBuffer_status")]
extern "C-unwind" fn fake_cmdbuf_status(cmdbuf: u64) -> u64 {
    if cmdbuf == GATED_QUEUE_SENTINEL {
        let open = *CMDBUF_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open {
            4 // WMT_COMMAND_BUFFER_STATUS_COMPLETED
        } else {
            3 // WMT_COMMAND_BUFFER_STATUS_SCHEDULED
        }
    } else if cmdbuf == CUSTOM_GATED_QUEUE_SENTINEL {
        let open = *CUSTOM_CMDBUF_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open {
            4 // WMT_COMMAND_BUFFER_STATUS_COMPLETED
        } else {
            3 // WMT_COMMAND_BUFFER_STATUS_SCHEDULED
        }
    } else if cmdbuf == DEFER_SIGNAL_QUEUE_SENTINEL {
        let open = *DEFER_SIGNAL_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open { 4 } else { 3 }
    } else if cmdbuf == WAIT_PENDING_QUEUE_SENTINEL {
        let open = *WAIT_PENDING_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open { 4 } else { 3 }
    } else if cmdbuf == PIGGYBACK_SIGNAL_QUEUE_SENTINEL {
        let open = *PIGGYBACK_SIGNAL_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open { 4 } else { 3 }
    } else if cmdbuf == FIX_A_QUEUE_SENTINEL {
        let open = *FIX_A_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open { 4 } else { 3 }
    } else if cmdbuf == RESOLVE_SEQ_QUEUE_SENTINEL {
        let open = *RESOLVE_SEQ_GATE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if open { 4 } else { 3 }
    } else {
        4 // WMT_COMMAND_BUFFER_STATUS_COMPLETED
    }
}

#[unsafe(export_name = "MTLCommandBuffer_waitUntilCompleted")]
extern "C-unwind" fn fake_cmdbuf_wait_until_completed(cmdbuf: u64) {
    let gate = if cmdbuf == GATED_QUEUE_SENTINEL {
        Some(&CMDBUF_GATE)
    } else if cmdbuf == CUSTOM_GATED_QUEUE_SENTINEL {
        Some(&CUSTOM_CMDBUF_GATE)
    } else if cmdbuf == DEFER_SIGNAL_QUEUE_SENTINEL {
        Some(&DEFER_SIGNAL_GATE)
    } else if cmdbuf == WAIT_PENDING_QUEUE_SENTINEL {
        Some(&WAIT_PENDING_GATE)
    } else if cmdbuf == PIGGYBACK_SIGNAL_QUEUE_SENTINEL {
        Some(&PIGGYBACK_SIGNAL_GATE)
    } else if cmdbuf == FIX_A_QUEUE_SENTINEL {
        Some(&FIX_A_GATE)
    } else if cmdbuf == RESOLVE_SEQ_QUEUE_SENTINEL {
        Some(&RESOLVE_SEQ_GATE)
    } else {
        None
    };
    if let Some(gate) = gate {
        let mut guard = gate
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*guard {
            guard = gate
                .1
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(guard);
    }
}

#[unsafe(export_name = "MTLCounterSampleBuffer_newTimestampBuffer")]
extern "C-unwind" fn fake_new_timestamp_buffer(_device: u64, _count: u32, _cached: bool) -> u64 {
    let custom = CUSTOM_RING_HANDLE.try_with(Cell::get).unwrap_or(0);
    if custom != 0 {
        return custom;
    }
    0xF100
}

#[unsafe(export_name = "MTLCounterSampleBuffer_resolveCounterRange")]
extern "C-unwind" fn fake_resolve_counter_range(
    csb: u64,
    start: u32,
    count: u32,
    dst: *mut c_void,
    _byte_len: u64,
) {
    if csb == NO_CPU_RESOLVE_SENTINEL_CSB {
        GPU_TS_RESOLVE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if !dst.is_null() {
        let out = dst.cast::<u64>();
        for k in 0..count {
            // SAFETY: test callers allocate `count` `u64` elements at `dst`.
            let slot_ptr = unsafe { out.add(k as usize) };
            let val = if csb == BOUNDED_FALLBACK_CSB {
                match start + k {
                    0 => 1_000,
                    1 => 0,
                    2 => 2_000,
                    n => 2_000 + u64::from(n),
                }
            } else if csb == ZERO_LEAD_FALLBACK_CSB {
                match start + k {
                    0 => 0,
                    1 => 1_000,
                    2 => 2_000,
                    n => 2_000 + u64::from(n),
                }
            } else {
                0xCAFE_0000 + u64::from(k)
            };
            // SAFETY: `slot_ptr` is within `dst`.
            unsafe { slot_ptr.write(val) };
        }
    }
}

#[unsafe(export_name = "MTLCommandEncoder_endEncoding")]
extern "C-unwind" fn fake_end_encoding(_encoder: u64) {}

#[unsafe(export_name = "MTLCommandEncoder_setLabel")]
extern "C-unwind" fn fake_set_label(_encoder: u64, _label: u64) {}

#[unsafe(export_name = "MTLCommandBuffer_commit")]
extern "C-unwind" fn fake_commit(_cmdbuf: u64) {
    if RECORD_COMMITS.try_with(Cell::get).unwrap_or(false) {
        COMMIT_COUNT.with(|c| c.set(c.get() + 1));
    }
}

#[unsafe(export_name = "MetalLayer_getProps")]
extern "C-unwind" fn fake_metal_layer_get_props(
    _layer: u64,
    props: *mut winemetal_wire::WMTLayerProps,
) {
    if !props.is_null() {
        // SAFETY: `props` points to caller-owned `WMTLayerProps`.
        unsafe {
            *props = winemetal_wire::WMTLayerProps {
                device: 0x1001,
                contents_scale: 1.0,
                drawable_width: 64.0,
                drawable_height: 64.0,
                opaque: 1,
                display_sync_enabled: 0,
                framebuffer_only: 0,
                pixel_format: 80,
            };
        }
    }
}

#[unsafe(export_name = "MetalLayer_setProps")]
extern "C-unwind" fn fake_metal_layer_set_props(
    _layer: u64,
    _props: *const winemetal_wire::WMTLayerProps,
) {
}

#[unsafe(export_name = "MetalLayer_setColorSpace")]
extern "C-unwind" fn fake_metal_layer_set_colorspace(_layer: u64, _colorspace: u64) -> bool {
    true
}

#[unsafe(export_name = "MetalLayer_getEDRValue")]
extern "C-unwind" fn fake_metal_layer_get_edr_value(
    _layer: u64,
    value: *mut winemetal_wire::WMTEDRValue,
) {
    if !value.is_null() {
        // SAFETY: `value` points to caller-owned `WMTEDRValue`.
        unsafe {
            *value = winemetal_wire::WMTEDRValue {
                maximum_edr_color_component_value: 0.0,
                maximum_potential_edr_color_component_value: 1.0,
            };
        }
    }
}

#[unsafe(export_name = "MetalLayer_nextDrawable")]
extern "C-unwind" fn fake_metal_layer_next_drawable(_layer: u64) -> u64 {
    0
}

#[unsafe(export_name = "MetalDrawable_texture")]
extern "C-unwind" fn fake_metal_drawable_texture(_drawable: u64) -> u64 {
    0
}

#[unsafe(export_name = "WMTQueryDisplaySettingForLayer")]
extern "C-unwind" fn fake_query_display_setting_for_layer(
    _layer: u64,
    version: *mut u64,
    colorspace: *mut u64,
    metadata: *mut winemetal_wire::WMTHDRMetadata,
    edr_value: *mut winemetal_wire::WMTEDRValue,
) {
    if !version.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *version = 0 };
    }
    if !colorspace.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *colorspace = 0 };
    }
    if !metadata.is_null() {
        // SAFETY: valid out-pointer (`WMTHDRMetadata` is zero-initializable).
        unsafe { ptr::write_bytes(metadata, 0, 1) };
    }
    if !edr_value.is_null() {
        // SAFETY: valid out-pointer.
        unsafe {
            *edr_value = winemetal_wire::WMTEDRValue {
                maximum_edr_color_component_value: 0.0,
                maximum_potential_edr_color_component_value: 1.0,
            };
        }
    }
}

#[unsafe(export_name = "MTLLibrary_newFunctionWithConstants")]
extern "C-unwind" fn fake_new_function_with_constants(
    _library: u64,
    _name: *const core::ffi::c_char,
    _constants: *const winemetal_wire::WMTFunctionConstant,
    _num_constants: u32,
    err_out: *mut u64,
) -> u64 {
    if !err_out.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *err_out = 0 };
    }
    0
}

#[unsafe(export_name = "MTLTexture_width")]
extern "C-unwind" fn fake_texture_width(_texture: u64) -> u64 {
    64
}

#[unsafe(export_name = "MTLTexture_height")]
extern "C-unwind" fn fake_texture_height(_texture: u64) -> u64 {
    64
}

#[unsafe(export_name = "MTLTexture_pixelFormat")]
extern "C-unwind" fn fake_texture_pixel_format(_texture: u64) -> u32 {
    80
}

#[unsafe(export_name = "MTLCommandBuffer_presentDrawable")]
extern "C-unwind" fn fake_present_drawable(_cmdbuf: u64, _drawable: u64) {}

#[unsafe(export_name = "MTLCommandBuffer_presentDrawableAfterMinimumDuration")]
extern "C-unwind" fn fake_present_drawable_after(_cmdbuf: u64, _drawable: u64, _after: f64) {}

#[unsafe(export_name = "MTLBlitCommandEncoder_encodeCommands")]
extern "C-unwind" fn fake_blit_encode_commands(encoder: u64, cmd_head: *const WmtcmdBase) {
    let record = RECORD_BLIT.try_with(Cell::get).unwrap_or(false);
    if !record {
        return;
    }
    let mut cur = cmd_head;
    while !cur.is_null() {
        // SAFETY: `cur` points to a valid `WmtcmdBase` node in the caller's command chain.
        let base = unsafe { *cur };
        let arg = match base.r#type {
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE | WMT_BLIT_COMMAND_UPDATE_FENCE => {
                // SAFETY: `cur` has type `WAIT_FOR_FENCE` or `UPDATE_FENCE` (`WmtcmdBlitFenceOp`).
                unsafe { (*cur.cast::<WmtcmdBlitFenceOp>()).fence }
            }
            WMT_BLIT_COMMAND_FILL_BUFFER => {
                // SAFETY: `cur` has type `FILL_BUFFER` (`WmtcmdBlitFillbuffer`).
                unsafe { (*cur.cast::<WmtcmdBlitFillbuffer>()).buffer }
            }
            WMT_BLIT_COMMAND_RESOLVE_COUNTERS => {
                // SAFETY: `cur` has type `RESOLVE_COUNTERS` (`WmtcmdBlitResolvecounters`).
                u64::from(unsafe { (*cur.cast::<WmtcmdBlitResolvecounters>()).len })
            }
            _ => 0,
        };
        BLIT_OPS.with(|ops| ops.borrow_mut().push((encoder, base.r#type, arg)));
        cur = base.next.ptr as *const WmtcmdBase;
    }
}

fn empty_render_pass_info() -> WMTRenderPassInfo {
    WMTRenderPassInfo {
        colors: [WMTColorAttachmentInfo {
            texture: 0,
            load_action: WMT_LOAD_ACTION_DONT_CARE,
            store_action: WMT_STORE_ACTION_STORE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_color: WMTClearColor {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            resolve_texture: 0,
            resolve_level: 0,
            resolve_slice: 0,
            resolve_depth_plane: 0,
        }; 8],
        depth: WMTDepthAttachmentInfo {
            texture: 0,
            load_action: WMT_LOAD_ACTION_CLEAR,
            store_action: WMT_STORE_ACTION_DONT_CARE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_depth: 1.0,
        },
        stencil: WMTStencilAttachmentInfo {
            texture: 0,
            load_action: WMT_LOAD_ACTION_CLEAR,
            store_action: WMT_STORE_ACTION_DONT_CARE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_stencil: 0,
        },
        default_raster_sample_count: 1,
        render_target_array_length: 0,
        tile_width: 0,
        tile_height: 0,
        render_target_height: 1080,
        render_target_width: 1920,
        visibility_accumulate: 0,
        visibility_buffer: 0,
        sample_buffers: [WMTRenderPassSampleBufferInfo {
            sample_buffer: 0,
            end_of_fragment_sample_index: DONT_SAMPLE,
            start_of_vertex_sample_index: DONT_SAMPLE,
        }; 4],
    }
}

fn make_clear_encoder(position: u32) -> ClearEncoderData {
    let mut base = EncoderData::new(EncoderType::Clear, u64::from(position));
    base.position = position;
    base.writes_unknown = false;
    ClearEncoderData {
        base,
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: None,
        clear_dsv: 0,
        array_length: 0,
        width: 1920,
        height: 1080,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    }
}

fn make_render_encoder(position: u32, join: bool) -> RenderEncoderData {
    let mut base = EncoderData::new(EncoderType::Render, u64::from(position));
    base.position = position;
    base.join = join;
    base.writes_unknown = false;
    RenderEncoderData {
        base,
        colors: core::array::from_fn(|_| RenderEncoderColorAttachmentData::default()),
        depth: RenderEncoderDepthAttachmentData::default(),
        stencil: RenderEncoderStencilAttachmentData::default(),
        default_raster_sample_count: 1,
        render_target_array_length: 0,
        render_target_height: 1080,
        render_target_width: 1920,
        cmd_head: WmtcmdRenderNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
        },
        cmd_tail: ptr::null_mut(),
        dsv_read: ptr::null(),
        pso_sets: Vec::new(),
        dsv_planar_flags: 0,
        dsv_readonly_flags: 0,
        dsv_explicit_discard: 0,
        render_target_count: 0,
        use_visibility_result: false,
        visibility_active: false,
        visibility_buffer: 0,
        visibility_buffer_key: ptr::null(),
        use_tessellation: false,
        use_geometry: false,
        has_non_adaptable_pso: false,
        has_ps: false,
        color_written_mask: 0,
        simultaneous_color_mask: 0,
        simultaneous_dsv: false,
        uav_writes: false,
        pre_raster_reads_uav: false,
        ps_reads_uav: false,
        vs_reads_texture: false,
        depth_read: false,
        depth_written: false,
        stencil_read: false,
        stencil_written: false,
        suspending_or_resuming: false,
        pre_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
        },
        pre_tail: ptr::null_mut(),
    }
}

fn make_blit_encoder(position: u32) -> BlitEncoderData {
    let mut base = EncoderData::new(EncoderType::Blit, u64::from(position));
    base.position = position;
    base.writes_unknown = false;
    BlitEncoderData {
        base,
        cmd_head: WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
        },
        cmd_tail: ptr::null_mut(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    }
}

#[test]
fn order_as_cpp() {
    let mut state = OrderState::new(false);
    for (i, handle) in state.fence_handles.iter_mut().enumerate() {
        *handle = 1000 + i as u64;
    }

    // Encoder 0: a drawing render pass with `join = true` in overlap mode (`!serial`) allocates
    // both its own fence (0) and an early fence (1), setting `group_wait = early = 1`.
    let mut draw_cmd = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    let mut non_draw_cmd = WmtcmdRenderSetpso {
        r#type: WMT_RENDER_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr {
            ptr: (&raw mut draw_cmd) as _,
        },
        pso: 1,
    };
    let mut r0 = make_render_encoder(0, true);
    r0.cmd_head.next.ptr = (&raw mut non_draw_cmd) as _;
    assert!(draws(&r0));

    let f0 = state.order(Some(&r0.base), false, true);
    assert_eq!(f0, 0);
    assert_eq!(state.early, 1);
    assert_eq!(state.group_wait, 1);
    assert_eq!(state.next_fence, 2);
    assert_eq!(state.waits, [] as [u16; 0]);
    assert_eq!(state.frontier, vec![0]);

    // Encoder 1: non-join blit encoder at position 1 with no extra deps waits only on `group_wait` (1).
    let mut b1 = make_blit_encoder(1);
    b1.base.join = false;
    let f1 = state.order(Some(&b1.base), false, false);
    assert_eq!(f1, 2);
    assert_eq!(state.early, NO_FENCE);
    assert_eq!(state.waits, vec![1]);
    assert_eq!(state.frontier, vec![0, 2]);

    // Encoder 2: non-join blit encoder at position 2 depending on position 1 waits on `[group_wait, list_fences[1]]` = `[1, 2]`.
    let deps = [1u32];
    let mut b2 = make_blit_encoder(2);
    b2.base.join = false;
    b2.base.deps = deps.as_ptr();
    b2.base.dep_count = 1;
    let f2 = state.order(Some(&b2.base), false, false);
    assert_eq!(f2, 3);
    assert_eq!(state.waits, vec![1, 2]);
    assert_eq!(state.frontier, vec![0, 2, 3]);

    // Encoder 3: a join encoder waits on the entire frontier `[0, 2, 3]` and resets the frontier to `[f3]`.
    let mut b3 = make_blit_encoder(3);
    b3.base.join = true;
    let f3 = state.order(Some(&b3.base), false, false);
    assert_eq!(f3, 4);
    assert_eq!(state.waits, vec![0, 2, 3]);
    assert_eq!(state.frontier, vec![4]);
    assert_eq!(state.group_wait, 4);

    // Queue's own work (`None`) joins the frontier `[4]`, sets `list_join = u32::MAX`, and a
    // subsequent non-join encoder at position 4 adopts `list_join = 4` and ignores earlier deps `< 4`.
    let fq = state.order(None, true, false);
    assert_eq!(fq, 5);
    assert_eq!(state.waits, vec![4]);
    assert_eq!(state.list_join, u32::MAX);

    let old_deps = [1u32];
    let mut b4 = make_blit_encoder(4);
    b4.base.join = false;
    b4.base.deps = old_deps.as_ptr();
    b4.base.dep_count = 1;
    let f4 = state.order(Some(&b4.base), false, false);
    assert_eq!(f4, 6);
    assert_eq!(state.list_join, 4);
    assert_eq!(state.waits, vec![5]);
}

#[test]
fn plan_merge_as_cpp() {
    let tex_key = ptr::without_provenance::<c_void>(0xA000);
    let other_key = ptr::without_provenance::<c_void>(0xB000);

    // Build a submission chain:
    // Clear (0) -> Render (1) -> Timestamp-only Blit (2) -> Render (3, across crossable barrier) -> Render (4, across opaque barrier).
    let mut clear = make_clear_encoder(0);
    clear.base.write_count = 1;
    clear.base.writes[0] = tex_key;
    clear.clear_dsv = 1;
    clear.depth_stencil = (0.5, 0);

    let mut r1 = make_render_encoder(1, true);
    r1.base.write_count = 1;
    r1.base.writes[0] = tex_key;
    r1.dsv_planar_flags = 1;
    r1.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r1.depth.store_action = WMT_STORE_ACTION_STORE;

    let mut ts_blit = make_blit_encoder(2);
    ts_blit.base.timestamp_only = true;
    ts_blit.base.num_samples = 1;
    ts_blit.base.samples[0] = EncoderSample {
        buffer: 0x55,
        index: 7,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    };

    let mut r2 = make_render_encoder(3, false);
    r2.base.write_count = 1;
    r2.base.writes[0] = tex_key;
    r2.dsv_planar_flags = 1;
    r2.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r2.depth.store_action = WMT_STORE_ACTION_STORE;
    r2.base.barriers = 1;
    r2.base.barriers_last = 1;

    let mut r3 = make_render_encoder(4, false);
    r3.base.write_count = 1;
    r3.base.writes[0] = tex_key;
    r3.dsv_planar_flags = 1;
    r3.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r3.depth.store_action = WMT_STORE_ACTION_STORE;
    r3.base.barriers = 2;
    r3.base.barriers_last = 2;

    clear.base.next = &raw mut r1.base;
    r1.base.next = &raw mut ts_blit.base;
    ts_blit.base.next = &raw mut r2.base;
    r2.base.next = &raw mut r3.base;

    let mut sub = Submission::new();
    sub.entry = &raw mut clear.base;
    sub.encoder_count = 5;
    sub.barrier_count = 2;
    // Barrier 1 names `tex_key` (the render target attachment written by the passes -> crossable!).
    sub.barrier_names.push((1, tex_key));
    // Barrier 2 is an always-opaque barrier (e.g. `SplitEnd`) -> refuses crossing!
    sub.barrier_opaque.push((2, BarrierOpacity::SplitEnd));
    sub.barrier_names.push((2, other_key));

    assert!(same_target(&r1, &r2));
    assert!(same_target(&r2, &r3));

    let subs = [&sub];
    // SAFETY: `clear` and `subs` point to stack-allocated encoders valid for this scope.
    let target = unsafe { clear_target(&raw const clear, 0, &subs) };
    assert_eq!(target, Some((0, &raw mut r1)));

    let mut info = empty_render_pass_info();
    apply_clear(&clear, &r1, &mut info);
    assert_eq!(info.depth.load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info.depth.clear_depth, 0.5);

    let mut plan = MergePlan::new(true, true, false);
    // SAFETY: `r1` and `subs` point to stack-allocated encoders valid for this scope.
    unsafe { plan.plan_merge(&raw mut r1, 0, &subs, &mut info, true, false) };

    // `plan.merged` contains `ts_blit` and `r2`, stopping before `r3` because barrier 2 is opaque.
    assert_eq!(plan.merged, vec![&raw mut ts_blit.base, &raw mut r2.base]);
    assert_eq!(info.sample_buffers[0].sample_buffer, 0x55);
    assert_eq!(info.sample_buffers[0].end_of_fragment_sample_index, 7);
}

#[test]
fn serial_from_env_defaults_to_overlap_and_honors_escape_hatches() {
    assert!(!serial_from_env(None, None));
    assert!(!serial_from_env(Some(""), None));
    assert!(!serial_from_env(Some("1"), None));
    assert!(serial_from_env(Some("0"), None));
    assert!(serial_from_env(None, Some("1")));
    assert!(serial_from_env(Some("1"), Some("1")));
}

#[test]
fn timestamp_folding_as_cpp() {
    let mut ts = TimestampState::new();

    // Queue a pending sample on buffer `0xAAA`.
    ts.pending_samples.push(EncoderSample {
        buffer: 0xAAA,
        index: 3,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    });

    // When the next encoder uses the same counter sample buffer `0xAAA`, `take_pending` folds it
    // into the encoder's start without flushing a lone blit.
    let mut flushed = Vec::new();
    let (start_buf, start_idx) = ts.take_pending(0xAAA, |buf, idx, why| {
        flushed.push((buf, idx, why as u8));
    });
    assert_eq!(flushed, [] as [(u64, u64, u8); 0]);
    assert_eq!((start_buf, start_idx), (0xAAA, 3));
    assert_eq!(ts.pending_samples.len(), 0);

    // Multiple pending samples: all but the last are flushed as `LoneReason::Several`, and if the
    // next encoder uses a different buffer, the last is also flushed as `LoneReason::CounterBuffer`.
    ts.pending_samples.push(EncoderSample {
        buffer: 0xAAA,
        index: 5,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    });
    ts.pending_samples.push(EncoderSample {
        buffer: 0xAAA,
        index: 6,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    });
    let (start_buf2, start_idx2) = ts.take_pending(0xCCC, |buf, idx, why| {
        flushed.push((buf, idx, why as u8));
    });
    assert_eq!((start_buf2, start_idx2), (0, DONT_SAMPLE));
    assert_eq!(
        flushed,
        vec![
            (0xAAA, 5, LoneReason::Several as u8),
            (0xAAA, 6, LoneReason::CounterBuffer as u8)
        ]
    );

    // Shared counter ring (`Point`, `TakeStart`, `Trailing`, `Attach`):
    // Pending start sample + encoder's own sample + trailing timestamp-only blit before a Clear
    // fold into a single attachment `(ring_samples, start_slot = 0, end_slot = 1)`.
    let qv = crate::query_heap::QueryValues::new(3);
    ts.pending_samples.push(EncoderSample {
        buffer: 0xAAA,
        index: 0,
        values: Some(std::sync::Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    });

    let mut blit = make_blit_encoder(0);
    blit.base.num_samples = 1;
    blit.base.samples[0] = EncoderSample {
        buffer: 0xAAA,
        index: 1,
        values: Some(std::sync::Arc::clone(&qv)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };

    let mut trailing_ts = make_blit_encoder(1);
    trailing_ts.base.timestamp_only = true;
    trailing_ts.base.num_samples = 1;
    trailing_ts.base.samples[0] = EncoderSample {
        buffer: 0xAAA,
        index: 2,
        values: Some(std::sync::Arc::clone(&qv)),
        value_slot: 2,
        ..EncoderSample::EMPTY
    };

    let mut clear_after = make_clear_encoder(2);
    trailing_ts.base.next = &raw mut clear_after.base;
    blit.base.next = &raw mut trailing_ts.base;

    let mut sub = Submission::new();
    sub.entry = &raw mut blit.base;
    let subs = [&sub];

    let mut sample_first = 0u64;
    let mut sample_count = 0u32;
    let mut sample_heaps = Vec::new();
    let mut sample_values = Vec::new();
    let mut pending_scatter = Vec::new();
    let mut ring = RingSampling {
        samples: 0xF000,
        ring_cap: crate::query_heap::TIMESTAMPS_PER_BUFFER,
        ring_done: 0,
        gpu_timestamps: false,
        pool_id: 1,
        slot_seq: 1,
        sample_first: &mut sample_first,
        sample_count: &mut sample_count,
        sample_heaps: &mut sample_heaps,
        sample_values: &mut sample_values,
        pending_scatter: &mut pending_scatter,
    };

    // SAFETY: `blit` and `subs` point to stack-allocated encoders valid for this scope.
    let (att, num_att, owed) = unsafe { ts.attach(&raw mut blit.base, 0, &subs, true, &mut ring) };
    assert_eq!(num_att, 1);
    assert!(owed);
    assert_eq!(att.sample_buffer, 0xF000);
    assert_eq!(att.start_of_encoder_sample_index, 0);
    assert_eq!(att.end_of_encoder_sample_index, 1);
    assert_eq!(*ring.sample_count, 2);
    // Fix 1.2: when `folding = true`, trailing timestamps before a `Clear` are NOT folded back
    // onto the prior encoder (`sample_values.len() == 2`, `!ts.taken`).
    assert_eq!(ring.sample_values.len(), 2);
    assert!(!ts.taken);

    // Trailing timestamps before a `Resolve` (or `next = null`) DO fold onto `blit` (`len == 3`, `ts.taken`).
    let mut resolve_after = EncoderData::new(EncoderType::Resolve, 2);
    trailing_ts.base.next = &raw mut resolve_after;
    ts.ends.clear();
    ring.sample_values.clear();
    ts.pending_samples.push(EncoderSample {
        buffer: 0xAAA,
        index: 0,
        values: Some(std::sync::Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    });
    // SAFETY: `blit` and `subs` point to stack-allocated encoders valid for this scope.
    let (_att2, _num_att2, _owed2) =
        unsafe { ts.attach(&raw mut blit.base, 0, &subs, true, &mut ring) };
    assert_eq!(sample_values.len(), 3);
    assert!(ts.taken);
    assert_eq!(ts.taken_stop, &raw mut resolve_after);
}

#[test]
fn cmdbuf_slots_clamped() {
    assert_eq!(slots_from_env(None), 64);
    assert_eq!(slots_from_env(Some("")), 64);
    assert_eq!(slots_from_env(Some("abc")), 64);
    assert_eq!(slots_from_env(Some("0")), 1);
    assert_eq!(slots_from_env(Some("-8")), 64);
    assert_eq!(slots_from_env(Some("1")), 1);
    assert_eq!(slots_from_env(Some("16")), 16);
    assert_eq!(slots_from_env(Some("64")), 64);
    assert_eq!(slots_from_env(Some("65")), 64);
    assert_eq!(slots_from_env(Some("999")), 64);
}

fn make_fake_list(
    dev: *mut Device,
    blits: &mut [BlitEncoderData],
    cmds: &mut [WmtcmdBlitCopyFromBufferToBuffer],
) -> Box<List> {
    if !dev.is_null() {
        // SAFETY: `dev` is a live `Device` COM object; `List::drop` releases one reference.
        unsafe { crate::com::add_ref_com(dev) };
    }
    let mut list = List::new_closed(dev);
    let n = blits.len();
    for i in 0..n {
        cmds[i] = WmtcmdBlitCopyFromBufferToBuffer {
            r#type: WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            src: 0x1000,
            src_offset: 0,
            dst: 0x2000,
            dst_offset: 0,
            copy_length: 64,
        };
        blits[i] = make_blit_encoder(u32::try_from(i).unwrap_or(0));
        blits[i].cmd_head = WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr {
                ptr: (&raw mut cmds[i]) as _,
            },
        };
        blits[i].cmd_tail = (&raw mut cmds[i]).cast::<WmtcmdBase>();
    }
    for i in 0..n.saturating_sub(1) {
        blits[i].base.next = &raw mut blits[i + 1].base;
    }
    list.submission.entry = &raw mut blits[0].base;
    list.submission.encoder_count = n;
    list
}

#[test]
fn execute_allocates_as_cpp() {
    let dev = Box::into_raw(Device::new_dummy());

    let mut blits_1 = (0..1).map(make_blit_encoder).collect::<Vec<_>>();
    let mut cmds_1 = vec![
        WmtcmdBlitCopyFromBufferToBuffer {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
            src: 0,
            src_offset: 0,
            dst: 0,
            dst_offset: 0,
            copy_length: 0,
        };
        1
    ];
    let mut blits_64 = (0..64).map(make_blit_encoder).collect::<Vec<_>>();
    let mut cmds_64 = vec![
        WmtcmdBlitCopyFromBufferToBuffer {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
            src: 0,
            src_offset: 0,
            dst: 0,
            dst_offset: 0,
            copy_length: 0,
        };
        64
    ];

    let list_1 = make_fake_list(dev, &mut blits_1, &mut cmds_1);
    let list_64 = make_fake_list(dev, &mut blits_64, &mut cmds_64);

    let queue = Queue::new_for_test(dev);

    // Warm up once so any one-time initialization happens before comparing 1 vs 64 encoders.
    queue.execute(&[&list_64]);

    let allocs_1 = count_allocs(|| {
        queue.execute(&[&list_1]);
    });
    let allocs_64 = count_allocs(|| {
        queue.execute(&[&list_64]);
    });

    assert_eq!(allocs_1, allocs_64);
    assert_eq!(allocs_64, 0);

    drop(list_64);
    drop(list_1);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

/// Every `ExecuteCommandLists` commits its command buffer before it returns.
///
/// The GPU starts on it at once (GPU overlap spec §3.10; check.sh "a Wait rides in its
/// `ExecuteCommandLists`' command buffer, which commits at once": `d3d12_hazards queues` commits
/// 6). a284b01 held up to 8 executes in one open buffer until a `Signal`, `Wait` or `Present`.
#[test]
fn execute_commits_at_once() {
    let dev = Box::into_raw(Device::new_dummy());
    let mut blits = (0..1).map(make_blit_encoder).collect::<Vec<_>>();
    let mut cmds = vec![
        WmtcmdBlitCopyFromBufferToBuffer {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::NULL,
            src: 0,
            src_offset: 0,
            dst: 0,
            dst_offset: 0,
            copy_length: 0,
        };
        1
    ];
    let list = make_fake_list(dev, &mut blits, &mut cmds);
    let queue = Queue::new_for_test(dev);
    queue.execute(&[&list]);
    assert!(!dxmt_util::sync::lock(&queue.commit).open);
    drop(queue);
    drop(list);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn framegen_order_joins() {
    let mut state = OrderState::new(false);
    for (i, handle) in state.fence_handles.iter_mut().enumerate() {
        *handle = 2000 + i as u64;
    }

    // Populate the frontier with two overlapping encoders (fences 0 and 1, handles 2000 and 2001).
    let mut b0 = make_blit_encoder(0);
    b0.base.join = true;
    assert_eq!(state.order(Some(&b0.base), false, false), 0);

    let mut b1 = make_blit_encoder(1);
    b1.base.join = false;
    assert_eq!(state.order(Some(&b1.base), false, false), 1);
    assert_eq!(state.frontier, vec![0, 1]);

    // SAFETY: fake test handles `0xB001` and `0xB002` with `NSObject_release` faked in `lib.rs`.
    let begin = unsafe { Obj::adopt(0xB001) }.expect("non-zero handle");
    // SAFETY: fake test handle `0xB002`.
    let end = unsafe { Obj::adopt(0xB002) }.expect("non-zero handle");

    BLIT_OPS.with(|ops| ops.borrow_mut().clear());
    RECORD_BLIT.with(|r| r.set(true));

    let mut fg_order = FrameGenOrder::new(&mut state, 0xD000);
    fg_order.wait(&begin);
    fg_order.update(&end);

    RECORD_BLIT.with(|r| r.set(false));
    let recorded = BLIT_OPS.with(|ops| ops.borrow().clone());

    assert_eq!(fg_order.done, 2);
    // `wait(&begin)` joins the frontier `[0, 1]` (handles 2000, 2001), emits `ScratchFill`
    // (`0x9000`), and `update(&end)` updates `fences_[done]` (fence 2 -> handle 2002).
    assert_eq!(
        recorded,
        vec![
            (0xB001, WMT_BLIT_COMMAND_WAIT_FOR_FENCE, 2000),
            (0xB001, WMT_BLIT_COMMAND_WAIT_FOR_FENCE, 2001),
            (0xB001, WMT_BLIT_COMMAND_FILL_BUFFER, 0x9000),
            (0xB002, WMT_BLIT_COMMAND_UPDATE_FENCE, 2002),
        ]
    );
}

#[test]
fn same_target_rejects_tessellation_mismatch() {
    let plain = List::empty_render_pass();
    let mut tess = List::empty_render_pass();
    tess.use_tessellation = true;
    let mut geom = List::empty_render_pass();
    geom.use_geometry = true;

    assert!(same_target(&plain, &plain));
    assert!(same_target(&tess, &tess));
    assert!(same_target(&geom, &geom));
    assert!(!same_target(&plain, &tess));
    assert!(!same_target(&tess, &plain));
    assert!(!same_target(&plain, &geom));
    assert!(!same_target(&geom, &plain));
    assert!(!same_target(&geom, &tess));
}

#[test]
fn render_join_stage_picks_pre_raster_for_tessellation() {
    let mut data = List::empty_render_pass();
    assert_eq!(render_join_stage(&data), WMT_RENDER_STAGE_VERTEX);

    data.use_tessellation = true;
    assert_eq!(render_join_stage(&data), WMT_RENDER_STAGE_PRE_RASTER);

    data.use_tessellation = false;
    data.use_geometry = true;
    assert_eq!(render_join_stage(&data), WMT_RENDER_STAGE_PRE_RASTER);
}

#[test]
fn queue_opens_concurrent_compute_encoder_when_flag_enabled() {
    use winemetal_wire::{WMT_COMPUTE_COMMAND_DISPATCH, WMTSize, WmtcmdComputeDispatch};

    use crate::encoder::ComputeEncoderData;

    let dev = Box::into_raw(Device::new_dummy());
    let mut dispatch = WmtcmdComputeDispatch {
        r#type: WMT_COMPUTE_COMMAND_DISPATCH,
        reserved: [0; 3],
        next: MemPtr::NULL,
        size: WMTSize {
            width: 1,
            height: 1,
            depth: 1,
        },
    };
    let mut base = EncoderData::new(EncoderType::Compute, 0);
    base.position = 0;
    base.writes_unknown = false;
    let mut compute = ComputeEncoderData {
        base,
        cmd_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr {
                ptr: (&raw mut dispatch) as u64,
            },
        },
        cmd_tail: (&raw mut dispatch).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut compute.base;
    list.submission.encoder_count = 1;

    COMPUTE_CONCURRENT_FLAGS.with(|flags| flags.borrow_mut().clear());
    let queue = Queue::new_for_test(dev);
    queue.execute(&[&list]);
    let flags = COMPUTE_CONCURRENT_FLAGS.with(|f| f.borrow().clone());
    assert_eq!(flags, vec![true]);

    drop(queue);
    drop(list);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn gpu_fence_signal_encodes_shared_event_directly_with_ring_timestamps() {
    use std::sync::{Arc, atomic::Ordering};

    use dxmt_core::fence::Fence;
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::{fence::FenceObject, query_heap::QueryValues};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle (`NSObject_release` is a no-op in tests).
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);
    let mut blit = make_blit_encoder(0);
    blit.base.num_samples = 1;
    blit.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    let mut fill = WmtcmdBlitFillbuffer {
        r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0x1000,
        offset: 0,
        length: 4,
        value: 0,
    };
    blit.cmd_head.next = MemPtr {
        ptr: (&raw mut fill) as u64,
    };
    blit.cmd_tail = (&raw mut fill).cast::<WmtcmdBase>();

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    list.submission.timestamps = true;

    let queue = Queue::new_for_test(dev);
    queue.execute(&[&list]);
    // Ring sampling must NOT increment `cpu_work` when `GPU_FENCE_SIGNAL` is enabled.
    assert_eq!(queue.pool.cpu_work.load(Ordering::Acquire), 0);

    // SAFETY: fake non-zero handles with no-op `NSObject_release`.
    let mtl_dev = unsafe { Obj::adopt(0x1001) }.expect("non-zero");
    // SAFETY: fake non-zero handles with no-op `NSObject_release`.
    let helper_q = unsafe { Obj::adopt(0x1002) }.expect("non-zero");
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE200));
    let fence_obj = FenceObject {
        // SAFETY: `LIST_VTBL` is static and larger than `ID3D12Fence1Vtbl`.
        vtbl: unsafe { &*(&raw const crate::list::LIST_VTBL).cast() },
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        fence: Fence::new(&mtl_dev, &helper_q),
        flags: 0,
        queue_signals: Arc::new(std::sync::Mutex::new(Vec::new())),
        pending_present_flushes: std::sync::Mutex::new(Vec::new()),
    };
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    SIGNAL_EVENT_CALLS.with(|c| c.borrow_mut().clear());
    assert_eq!(queue.signal(&fence_obj, 7), crate::com::S_OK);
    let calls = SIGNAL_EVENT_CALLS.with(|c| c.borrow().clone());
    // `shared` (0xE200), `gpu_shared` (0xE201), and `gpu` (0xE100) are signaled on the GPU CB
    // (`shared` first so transitive waits on `shared` do not race with `gpu` or `gpu_shared`).
    let generation = fence_obj.fence.current();
    assert_eq!(
        calls,
        vec![
            (0x7000, generation.shared.handle(), 7),
            (0x7000, generation.gpu_shared.handle(), 7),
            (0x7000, generation.gpu.handle(), 7),
        ]
    );

    drop(queue);
    drop(list);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn gpu_fence_signal_still_defers_when_resolve_query_data_pending() {
    use std::sync::{Arc, atomic::Ordering};

    use dxmt_core::fence::Fence;
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::{encoder::TimestampResolve, fence::FenceObject, query_heap::QueryValues};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);
    let mut blit = make_blit_encoder(0);
    blit.base.num_samples = 1;
    blit.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    let mut fill = WmtcmdBlitFillbuffer {
        r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0x1000,
        offset: 0,
        length: 4,
        value: 0,
    };
    blit.cmd_head.next = MemPtr {
        ptr: (&raw mut fill) as u64,
    };
    blit.cmd_tail = (&raw mut fill).cast::<WmtcmdBase>();

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    list.submission.timestamps = true;
    let mut dst_buf = [0u64; 1];
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst_buf.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    let mut queue = Queue::new_spawned_for_test(dev);
    // SAFETY: fake sentinel handle with no-op `NSObject_release`.
    queue.mtl_queue = unsafe { Obj::adopt(DEFER_SIGNAL_QUEUE_SENTINEL) };
    queue.execute(&[&list]);
    // Pending `ResolveQueryData` MUST still increment `cpu_work` and defer `shared` event signal.
    assert_eq!(queue.pool.cpu_work.load(Ordering::Acquire), 1);

    // SAFETY: fake non-zero handles.
    let mtl_dev = unsafe { Obj::adopt(0x1001) }.expect("non-zero");
    // SAFETY: fake non-zero handles.
    let helper_q = unsafe { Obj::adopt(0x1002) }.expect("non-zero");
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE200));
    let fence_obj = FenceObject {
        // SAFETY: `LIST_VTBL` is static and larger than `ID3D12Fence1Vtbl`.
        vtbl: unsafe { &*(&raw const crate::list::LIST_VTBL).cast() },
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        fence: Fence::new(&mtl_dev, &helper_q),
        flags: 0,
        queue_signals: Arc::new(std::sync::Mutex::new(Vec::new())),
        pending_present_flushes: std::sync::Mutex::new(Vec::new()),
    };
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    SIGNAL_EVENT_CALLS.with(|c| c.borrow_mut().clear());
    assert_eq!(queue.signal(&fence_obj, 9), crate::com::S_OK);
    let calls = SIGNAL_EVENT_CALLS.with(|c| c.borrow().clone());
    let shared_before_retire = fence_obj.fence.completed_value();
    {
        let mut gate = DEFER_SIGNAL_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        DEFER_SIGNAL_GATE.1.notify_all();
    }
    // `gpu` and `gpu_shared` are encoded on the command buffer; `shared` stays deferred to CPU.
    let generation = fence_obj.fence.current();
    assert_eq!(shared_before_retire, 0);
    assert_eq!(
        calls,
        vec![
            (DEFER_SIGNAL_QUEUE_SENTINEL, generation.gpu.handle(), 9),
            (
                DEFER_SIGNAL_QUEUE_SENTINEL,
                generation.gpu_shared.handle(),
                9
            ),
        ]
    );
    drop(queue);
    drop(list);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn query_heap_drop_before_ring_retire_is_safe() {
    use std::sync::Arc;

    use crate::{
        abi::{
            objects::{D3D12_QUERY_HEAP_TYPE_TIMESTAMP, QueryHeapDesc},
            vtbl::ID3D12QueryHeapVtbl,
        },
        com::IID_ID3D12_QUERY_HEAP,
        query_heap::{QueryHeap, QueryValues, create_query_heap},
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let desc = QueryHeapDesc {
        r#type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
        count: 4,
        node_mask: 1,
    };
    let iid = IID_ID3D12_QUERY_HEAP;
    let mut raw_heap: *mut c_void = ptr::null_mut();
    // SAFETY: valid device and out-pointer.
    let hr = unsafe {
        create_query_heap(
            dev.cast(),
            (&raw const desc).cast(),
            (&raw const iid).cast(),
            &raw mut raw_heap,
        )
    };
    assert_eq!(hr, crate::com::S_OK);
    // SAFETY: `raw_heap` is a valid `QueryHeap` COM object.
    let qv: Arc<QueryValues> = unsafe { Arc::clone(&(*raw_heap.cast::<QueryHeap>()).values) };

    // Spawn a real Queue (with waiting thread), submit a ring-sampled command list, then drop QueryHeap.
    let queue = Queue::new_spawned_for_test(dev);
    let mut blit = make_blit_encoder(0);
    blit.base.num_samples = 1;
    blit.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 2,
        ..EncoderSample::EMPTY
    };
    let mut fill = WmtcmdBlitFillbuffer {
        r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0x1000,
        offset: 0,
        length: 4,
        value: 0,
    };
    blit.cmd_head.next = MemPtr {
        ptr: (&raw mut fill) as u64,
    };
    blit.cmd_tail = (&raw mut fill).cast::<WmtcmdBase>();

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    list.submission.timestamps = true;

    queue.execute(&[&list]);
    // Immediately drop the COM QueryHeap while the command buffer is in-flight!
    // SAFETY: `raw_heap` is a valid `QueryHeap` COM object pointer.
    let vtbl_ptr = unsafe { *raw_heap.cast::<*const ID3D12QueryHeapVtbl>() };
    // SAFETY: `vtbl_ptr` points to a valid `ID3D12QueryHeapVtbl`.
    let vtbl = unsafe { &*vtbl_ptr };
    // SAFETY: `raw_heap` is valid.
    unsafe { (vtbl.release)(raw_heap) };

    // Dropping `queue` joins `wait_thread`, retiring the slot and writing `qv.slots[2]`.
    let other_pool = queue.pool.pool_id() ^ 1;
    drop(queue);
    let deps = qv.snapshot_other_queues(other_pool);
    assert_eq!(deps, Vec::new());
    qv.wait_retired(&deps);
    assert_eq!(qv.load(2), 0xCAFE_0000);

    drop(list);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn same_queue_rolling_query_heap_resolve_does_not_deadlock() {
    use std::{
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    // 1. Unit-level single-queue fast-path check: zero-dep snapshot even with slot 2 in flight.
    let unit_qv = QueryValues::new(2);
    let pool_a = 0x1000usize;
    unit_qv.mark_submitted(pool_a, 1);
    let deps = unit_qv.snapshot_other_queues(pool_a);
    assert_eq!(deps, Vec::new());
    unit_qv.mark_submitted(pool_a, 2);
    unit_qv.mark_retired(pool_a, 1);
    unit_qv.wait_retired(&deps);

    // 2. End-to-end 2-execute same-queue test where slot 1 resolves while slot 2 is in flight.
    *CMDBUF_GATE.0.lock().expect("gate") = false;

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);

    // CmdBuf 1: EndQuery(heap, 0) + ResolveQueryData(heap, 0, dst_buf).
    let mut blit1 = make_blit_encoder(0);
    blit1.base.num_samples = 1;
    blit1.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    let mut fill1 = WmtcmdBlitFillbuffer {
        r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0x1000,
        offset: 0,
        length: 4,
        value: 0,
    };
    blit1.cmd_head.next = MemPtr {
        ptr: (&raw mut fill1) as u64,
    };
    blit1.cmd_tail = (&raw mut fill1).cast::<WmtcmdBase>();

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list1 = List::new_closed(dev);
    list1.submission.entry = &raw mut blit1.base;
    list1.submission.encoder_count = 1;
    list1.submission.timestamps = true;
    let mut dst_buf = [0u64; 1];
    list1.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst_buf.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    // CmdBuf 2: EndQuery(heap, 1) on the SAME rolling QueryHeap, submitted before CmdBuf 1 retires.
    let mut blit2 = make_blit_encoder(0);
    blit2.base.num_samples = 1;
    blit2.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 1,
        values: Some(Arc::clone(&qv)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    let mut fill2 = WmtcmdBlitFillbuffer {
        r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0x1000,
        offset: 0,
        length: 4,
        value: 0,
    };
    blit2.cmd_head.next = MemPtr {
        ptr: (&raw mut fill2) as u64,
    };
    blit2.cmd_tail = (&raw mut fill2).cast::<WmtcmdBase>();

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list2 = List::new_closed(dev);
    list2.submission.entry = &raw mut blit2.base;
    list2.submission.encoder_count = 1;
    list2.submission.timestamps = true;

    let mut queue = Queue::new_spawned_for_test(dev);
    // SAFETY: fake sentinel handle with no-op `NSObject_release`.
    queue.mtl_queue = unsafe { Obj::adopt(GATED_QUEUE_SENTINEL) };

    // Submit CmdBuf 1 (blocks in waitUntilCompleted until gate opens), then CmdBuf 2.
    queue.execute(&[&list1]);
    queue.execute(&[&list2]);

    // Release gate so wait_thread retires CmdBuf 1 while CmdBuf 2 is already in-flight.
    {
        let mut gate = CMDBUF_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        CMDBUF_GATE.1.notify_all();
    }

    let deadline = Instant::now() + Duration::from_millis(500);
    let mut drained = false;
    while Instant::now() < deadline {
        if queue.pool.sync.lock().expect("sync").count == 0 {
            drained = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    if !drained {
        // Avoid hanging forever in `Queue::drop` if `wait_thread` self-deadlocked.
        core::mem::forget(queue);
        core::mem::forget(list2);
        core::mem::forget(list1);
        panic!("same-queue rolling QueryHeap resolve deadlocked on CmdBuf 2");
    }

    drop(queue);
    assert_eq!(dst_buf[0], 0xCAFE_0000);
    assert_eq!(qv.load(1), 0xCAFE_0000);

    drop(list2);
    drop(list1);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn alloc_pre_fence_wrap_around_updates_group_wait_and_list_join() {
    let mut order = OrderState::new(false);
    order.order_precise = false;
    let mut e_join = make_blit_encoder(0);
    e_join.base.join = true;
    e_join.base.position = 0;
    let _f0 = order.order(Some(&e_join.base), false, false);

    let mut e_overlap = make_blit_encoder(1);
    e_overlap.base.join = false;
    e_overlap.base.position = 1;
    let render_fence = order.order(Some(&e_overlap.base), false, false);

    // Force `next_fence` to collide with `group - 1` so `alloc_pre_fence` triggers wrap-around.
    let next = usize::from(order.next_fence);
    order.fence_group[next] = order.group - 1;
    let pos = 7u32;
    let _pre_fence = order.alloc_pre_fence(render_fence, pos);

    assert_eq!(order.group_wait, render_fence);
    assert_eq!(
        order.fence_group[usize::from(order.group_wait)],
        order.group
    );
    assert_eq!(order.list_join, pos);
}

#[test]
fn cross_queue_resolve_waits_for_pending_ring_values() {
    use std::{sync::Arc, thread, time::Duration};

    use crate::query_heap::QueryValues;

    let qv = QueryValues::new(2);
    let pool_a = 0x1000usize;
    let pool_b = 0x2000usize;
    qv.mark_submitted(pool_a, 1);
    let deps = qv.snapshot_other_queues(pool_b);
    assert_eq!(deps, vec![(pool_a, 1)]);
    let writer = Arc::clone(&qv);
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        writer.store(0, 0xDEAD_BEEF);
        writer.mark_retired(pool_a, 1);
    });
    qv.wait_retired(&deps);
    assert_eq!(qv.load(0), 0xDEAD_BEEF);
    handle.join().expect("writer thread");
}

fn seed_test_fences(queue: &Queue) {
    let mut commit = queue.commit.lock().expect("commit");
    let order = &mut commit.order;
    for (idx, (slot, handle)) in order
        .fences
        .iter_mut()
        .zip(order.fence_handles.iter_mut())
        .enumerate()
    {
        let h = 0xA000 + idx as u64;
        // SAFETY: test stubs `NSObject_release` as a no-op.
        *slot = unsafe { Obj::adopt(h) };
        *handle = h;
    }
    drop(commit);
}

fn make_test_rt_view(pixel_format: u32, handle: u64) -> crate::encoder::TextureViewRef {
    use std::sync::Arc;

    use dxmt_core::resource::{Texture, TextureAllocationFlags, TextureViewDescriptor};
    use winemetal_sys::wire::{WMT_TEXTURE_TYPE2D, WMTTextureInfo};

    let info = WMTTextureInfo {
        pixel_format,
        width: 64,
        height: 64,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    // SAFETY: fake device handle for test descriptor.
    let obj = unsafe { Obj::adopt(1) }.expect("nonzero");
    let tex = Arc::new(Texture::new(info, &obj));
    let allocation = tex.allocate(TextureAllocationFlags::SHARED);
    let key = TextureViewDescriptor {
        format: pixel_format,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    crate::encoder::TextureViewRef {
        descriptor: tex,
        allocation,
        key,
        texture: handle,
        gpu_resource_id: handle,
    }
}

fn init_test_render_rt(r: &mut RenderEncoderData, rt: &crate::encoder::TextureViewRef) {
    r.render_target_width = 64;
    r.render_target_height = 64;
    r.render_target_array_length = 1;
    r.render_target_count = 1;
    r.colors[0].attachment = Some(rt.clone());
    r.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    r.colors[0].store_action = WMT_STORE_ACTION_STORE;
    r.cmd_tail = (&raw mut r.cmd_head).cast::<WmtcmdBase>();
}

#[test]
fn merge_works_in_overlap_mode_and_unions_external_deps_excluding_self() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    queue.commit.lock().expect("commit").order.order_precise = false;
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7001);
    let mut b0 = make_blit_encoder(0);
    b0.base.join = true;
    b0.cmd_tail = (&raw mut b0.cmd_head).cast::<WmtcmdBase>();

    let mut b1 = make_blit_encoder(1);
    b1.base.join = false;
    b1.cmd_tail = (&raw mut b1.cmd_head).cast::<WmtcmdBase>();

    let mut r_a = make_render_encoder(2, false);
    init_test_render_rt(&mut r_a, &rt0);

    let deps = [1u32, 2u32];
    let mut r_b = make_render_encoder(3, false);
    init_test_render_rt(&mut r_b, &rt0);
    r_b.base.deps = deps.as_ptr();
    r_b.base.dep_count = 2;

    b0.base.next = &raw mut b1.base;
    b1.base.next = &raw mut r_a.base;
    r_a.base.next = &raw mut r_b.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut b0.base;
    list.submission.encoder_count = 4;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops.len(), 1, "r_a and r_b must merge into one render pass");
    let waits: Vec<u64> = ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    let updates: Vec<u64> = ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .collect();
    assert_eq!(updates, vec![0xA002]);
    assert!(waits.contains(&0xA000), "must wait on group_wait");
    assert!(
        waits.contains(&0xA001),
        "must union external dep b1 (0xA001)"
    );
    assert!(
        !waits.contains(&0xA002),
        "must NOT wait on merged render pass's own fence"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn merge_in_overlap_mode_upgrades_strict_on_joined_or_cross_list_merge() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    queue.commit.lock().expect("commit").order.order_precise = false;
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7001);
    let mut b0 = make_blit_encoder(0);
    b0.base.join = true;
    b0.cmd_tail = (&raw mut b0.cmd_head).cast::<WmtcmdBase>();

    let mut b1 = make_blit_encoder(1);
    b1.base.join = false;
    b1.cmd_tail = (&raw mut b1.cmd_head).cast::<WmtcmdBase>();

    let mut r_a = make_render_encoder(2, false);
    init_test_render_rt(&mut r_a, &rt0);

    b0.base.next = &raw mut b1.base;
    b1.base.next = &raw mut r_a.base;

    let mut list0 = List::new_closed(ptr::null_mut());
    list0.submission.entry = &raw mut b0.base;
    list0.submission.encoder_count = 3;

    // Cross-list pass (`m_list = 1 != 0`) merges into `r_a` and must upgrade to `strict = true`.
    let mut r_b = make_render_encoder(0, false);
    init_test_render_rt(&mut r_b, &rt0);

    let mut list1 = List::new_closed(ptr::null_mut());
    list1.submission.entry = &raw mut r_b.base;
    list1.submission.encoder_count = 1;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list0, &list1]);
    RECORD_FENCES.with(|c| c.set(false));

    let ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops.len(), 1);
    let waits: Vec<u64> = ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    assert!(waits.contains(&0xA000));
    assert!(
        waits.contains(&0xA001),
        "strict upgrade must wait on entire frontier including b1"
    );

    drop(list1);
    drop(list0);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn pre_tail_indirect_resolve_uses_distinct_fence_from_render_pass() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7001);
    let mut r0 = make_render_encoder(0, true);
    init_test_render_rt(&mut r0, &rt0);
    r0.pre_tail = (&raw mut r0.pre_head).cast::<WmtcmdBase>();

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 1;

    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let compute_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
    let render_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(compute_ops.len(), 1);
    assert_eq!(render_ops.len(), 1);

    let pre_updates: Vec<u64> = compute_ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .collect();
    let render_waits: Vec<u64> = render_ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    let render_updates: Vec<u64> = render_ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .collect();

    assert_eq!(pre_updates.len(), 1);
    assert_eq!(render_waits, pre_updates);
    assert_eq!(render_updates.len(), 1);
    assert_ne!(
        pre_updates[0], render_updates[0],
        "pre_tail resolve must use a distinct fence from the render pass"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

fn make_upscale_encoder(position: u32, join: bool) -> crate::encoder::TemporalUpscaleEncoderData {
    use std::sync::Arc;

    use dxmt_core::presenter::framegen::{CameraParams, TemporalScaler};
    use winemetal_sys::wire::{WMTFXTemporalScalerInfo, WMTFXTemporalScalerProps};

    // SAFETY: `WMTFXTemporalScalerInfo` is a C POD struct valid when zeroed.
    let info: WMTFXTemporalScalerInfo = unsafe { core::mem::zeroed() };
    // SAFETY: `WMTFXTemporalScalerProps` is a C POD struct valid when zeroed.
    let props: WMTFXTemporalScalerProps = unsafe { core::mem::zeroed() };
    // SAFETY: `0x1001` is the fake `MTLDevice` handle handled by `device::temporal::tests` stubs.
    let scaler = Arc::new(unsafe { TemporalScaler::new(0x1001, info) });
    let mut base = EncoderData::new(EncoderType::TemporalUpscale, u64::from(position));
    base.position = position;
    base.join = join;
    base.writes_unknown = false;
    crate::encoder::TemporalUpscaleEncoderData {
        base,
        scaler: Some(scaler),
        color: None,
        depth: None,
        motion: None,
        exposure: None,
        reactive: None,
        output: None,
        depth_scratch: None,
        motion_scratch: None,
        output_scratch: None,
        props,
        camera: CameraParams::ZERO,
    }
}

#[test]
fn metalfx_upscale_skips_both_dummy_blits_on_single_wait_join_without_timestamps() {
    struct UpscaleCase {
        frontier: usize,
        up_join: bool,
        trailing_b2: bool,
        end_ts: bool,
        expected_blits: usize,
        expected_fence: u64,
        msg: &'static str,
    }

    // Direct `OrderState` guard check: `!join && !strict` must NEVER alias even on `frontier.len() == 1`.
    let mut state = OrderState::new(false);
    let mut r0_join = make_blit_encoder(0);
    r0_join.base.join = true;
    let f0 = state.order(Some(&r0_join.base), false, false);
    assert_eq!(state.frontier, vec![f0]);
    let up_no_join = make_upscale_encoder(1, false);
    assert_eq!(
        state.try_order_single_fence_passthrough(&up_no_join.base, false),
        None
    );

    let cases = [
        UpscaleCase {
            frontier: 1,
            up_join: true,
            trailing_b2: true,
            end_ts: false,
            expected_blits: 2,
            expected_fence: 0xA000,
            msg: "only b0 and b2 should open blit encoders (0 dummy blits around MetalFX)",
        },
        UpscaleCase {
            frontier: 2,
            up_join: false,
            trailing_b2: false,
            end_ts: false,
            expected_blits: 3,
            expected_fence: 0xA002,
            msg: "b0 + b1 + begin blit = 3 (end_enc must be skipped)",
        },
        UpscaleCase {
            frontier: 1,
            up_join: true,
            trailing_b2: false,
            end_ts: true,
            expected_blits: 2,
            expected_fence: 0xA000,
            msg: "b0 + end_enc = 2 blit encoders (begin blit skipped when passthrough succeeds)",
        },
        UpscaleCase {
            frontier: 2,
            up_join: true,
            trailing_b2: false,
            end_ts: true,
            expected_blits: 4,
            expected_fence: 0xA002,
            msg: "b0 + b1 + begin + end_enc = 4 blit encoders when passthrough fails and end timestamp is present",
        },
    ];

    for case in cases {
        let mut dev = Device::new_dummy();
        // SAFETY: fake non-zero `MTLDevice` handle.
        dev.mtl = unsafe { Obj::adopt(0x1001) };
        let dev = Box::into_raw(dev);

        let queue = Queue::new_for_test(dev);
        queue.commit.lock().expect("commit").order.order_precise = false;
        seed_test_fences(&queue);

        let mut b0 = make_blit_encoder(0);
        b0.base.join = true;
        b0.cmd_tail = (&raw mut b0.cmd_head).cast::<WmtcmdBase>();

        let mut b1 = make_blit_encoder(1);
        b1.base.join = false;
        b1.cmd_tail = (&raw mut b1.cmd_head).cast::<WmtcmdBase>();

        let up_pos = if case.frontier == 2 { 2 } else { 1 };
        let mut up = make_upscale_encoder(up_pos, case.up_join);

        let mut b2 = make_blit_encoder(up_pos + 1);
        b2.base.join = true;
        b2.cmd_tail = (&raw mut b2.cmd_head).cast::<WmtcmdBase>();

        let mut ts_end = make_blit_encoder(up_pos + 1);
        ts_end.base.timestamp_only = true;
        ts_end.base.num_samples = 1;
        ts_end.base.samples[0] = EncoderSample {
            buffer: 0xF100,
            index: 0,
            values: None,
            value_slot: 0,
            ..EncoderSample::EMPTY
        };

        let mut encoder_count = 2usize;
        if case.frontier == 2 {
            b0.base.next = &raw mut b1.base;
            b1.base.next = &raw mut up.base;
            encoder_count += 1;
        } else {
            b0.base.next = &raw mut up.base;
        }
        if case.trailing_b2 {
            up.base.next = &raw mut b2.base;
            encoder_count += 1;
        } else if case.end_ts {
            up.base.next = &raw mut ts_end.base;
            encoder_count += 1;
        }

        let mut list = List::new_closed(ptr::null_mut());
        list.submission.entry = &raw mut b0.base;
        list.submission.encoder_count = encoder_count;
        list.submission.timestamps = case.end_ts;

        BLIT_ENCODER_COUNT.with(|c| c.set(0));
        BLIT_SAMPLE_ATTACHED.with(|b| b.set(false));
        TEMPORAL_SCALE_FENCES.with(|v| v.borrow_mut().clear());
        queue.execute(&[&list]);

        let msg = case.msg;
        assert_eq!(
            BLIT_ENCODER_COUNT.with(Cell::get),
            case.expected_blits,
            "{msg}"
        );
        assert_eq!(
            BLIT_SAMPLE_ATTACHED.with(Cell::get),
            case.end_ts,
            "trailing timestamp sample buffer attachment mismatch for {msg}"
        );
        assert_eq!(
            TEMPORAL_SCALE_FENCES.with(|v| v.borrow().clone()),
            vec![case.expected_fence],
            "unexpected MetalFX fence for {msg}"
        );

        drop(list);
        drop(queue);
        // SAFETY: `dev` was allocated via `Box::into_raw`.
        drop(unsafe { Box::from_raw(dev) });
    }
}

#[test]
fn clear_fold_preserves_overlap_when_clear_has_no_join() {
    let tex_rt = make_test_rt_view(70, 0x7001);
    let tex_other = make_test_rt_view(70, 0x7002);
    let key_rt = tex_rt.descriptor_ptr();
    let key_other = tex_other.descriptor_ptr();

    for (clear_dep, expect_b1_wait) in [(0_u32, false), (1_u32, true)] {
        let mut dev = Device::new_dummy();
        // SAFETY: fake non-zero `MTLDevice` handle.
        dev.mtl = unsafe { Obj::adopt(0x1001) };
        let dev = Box::into_raw(dev);

        let queue = Queue::new_for_test(dev);
        queue.commit.lock().expect("commit").order.order_precise = false;
        seed_test_fences(&queue);

        // Encoder 0: initial blit with join=true so group_wait is established at fence 0 (0xA000).
        let mut b0 = make_blit_encoder(0);
        b0.base.join = true;
        b0.base.writes[0] = key_rt;
        b0.base.write_count = 1;
        b0.cmd_tail = (&raw mut b0.cmd_head).cast::<WmtcmdBase>();

        // Encoder 1: independent blit writing `tex_other` (join=false, fence 1 = 0xA001).
        let mut b1 = make_blit_encoder(1);
        b1.base.join = false;
        b1.base.writes[0] = key_other;
        b1.base.write_count = 1;
        b1.cmd_tail = (&raw mut b1.cmd_head).cast::<WmtcmdBase>();

        // Encoder 2: ClearRTV on `tex_rt` (join=false) that folds into Render pass 3.
        let clear_deps = [clear_dep];
        let mut clr = make_clear_encoder(2);
        clr.base.join = false;
        clr.base.deps = clear_deps.as_ptr();
        clr.base.dep_count = 1;
        clr.base.writes[0] = key_rt;
        clr.base.write_count = 1;
        clr.attachment = Some(tex_rt.clone());
        clr.width = 64;
        clr.height = 64;
        clr.array_length = 1;

        // Encoder 3: Render pass on `tex_rt` (join=false, deps=[2]).
        let render_deps = [2_u32];
        let mut r3 = make_render_encoder(3, false);
        init_test_render_rt(&mut r3, &tex_rt);
        r3.base.deps = render_deps.as_ptr();
        r3.base.dep_count = 1;
        r3.base.writes[0] = key_rt;
        r3.base.write_count = 1;
        r3.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
        r3.colors[0].store_action = WMT_STORE_ACTION_STORE;

        b0.base.next = &raw mut b1.base;
        b1.base.next = &raw mut clr.base;
        clr.base.next = &raw mut r3.base;

        let mut list = List::new_closed(ptr::null_mut());
        list.submission.entry = &raw mut b0.base;
        list.submission.encoder_count = 4;

        RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
        RECORD_FENCES.with(|c| c.set(true));
        queue.execute(&[&list]);
        RECORD_FENCES.with(|c| c.set(false));

        let ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
        assert_eq!(ops.len(), 1);
        let waits: Vec<u64> = ops[0]
            .iter()
            .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
            .map(|&(_, f)| f)
            .collect();
        assert!(waits.contains(&0xA000), "must wait on b0 (0xA000)");
        assert_eq!(
            waits.contains(&0xA001),
            expect_b1_wait,
            "unexpected wait on b1 (0xA001) for clear_dep={clear_dep}; waits={waits:?}"
        );

        drop(list);
        drop(queue);
        // SAFETY: `dev` was allocated via `Box::into_raw`.
        drop(unsafe { Box::from_raw(dev) });
    }
}

#[test]
fn dsv_prune_keeps_clear_and_resolve_and_suspending() {
    struct DsvPruneCase {
        depth_load: u32,
        depth_store: u32,
        stencil_tex: u64,
        stencil_load: u32,
        stencil_store: u32,
        depth_rw: (bool, bool),
        stencil_rw: (bool, bool),
        suspending: bool,
        exp_depth: (u32, u32),
        exp_stencil: (u32, u32),
    }

    let cases = [
        // 1. Depth-only pass drops unused stencil load and store.
        DsvPruneCase {
            depth_load: WMT_LOAD_ACTION_LOAD,
            depth_store: WMT_STORE_ACTION_STORE,
            stencil_tex: 0x1111,
            stencil_load: WMT_LOAD_ACTION_LOAD,
            stencil_store: WMT_STORE_ACTION_STORE,
            depth_rw: (true, true),
            stencil_rw: (false, false),
            suspending: false,
            exp_depth: (WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE),
            exp_stencil: (WMT_LOAD_ACTION_DONT_CARE, WMT_STORE_ACTION_DONT_CARE),
        },
        // 2. Read-only depth in practice drops depth store.
        DsvPruneCase {
            depth_load: WMT_LOAD_ACTION_LOAD,
            depth_store: WMT_STORE_ACTION_STORE,
            stencil_tex: 0,
            stencil_load: WMT_LOAD_ACTION_DONT_CARE,
            stencil_store: WMT_STORE_ACTION_DONT_CARE,
            depth_rw: (true, false),
            stencil_rw: (false, false),
            suspending: false,
            exp_depth: (WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_DONT_CARE),
            exp_stencil: (WMT_LOAD_ACTION_DONT_CARE, WMT_STORE_ACTION_DONT_CARE),
        },
        // 3. CLEAR keeps STORE even when depth_written == false.
        DsvPruneCase {
            depth_load: WMT_LOAD_ACTION_CLEAR,
            depth_store: WMT_STORE_ACTION_STORE,
            stencil_tex: 0x1111,
            stencil_load: WMT_LOAD_ACTION_CLEAR,
            stencil_store: WMT_STORE_ACTION_STORE,
            depth_rw: (false, false),
            stencil_rw: (false, false),
            suspending: false,
            exp_depth: (WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE),
            exp_stencil: (WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE),
        },
        // 4. STORE_AND_MULTISAMPLE_RESOLVE is untouched.
        DsvPruneCase {
            depth_load: WMT_LOAD_ACTION_LOAD,
            depth_store: WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE,
            stencil_tex: 0,
            stencil_load: WMT_LOAD_ACTION_DONT_CARE,
            stencil_store: WMT_STORE_ACTION_DONT_CARE,
            depth_rw: (false, false),
            stencil_rw: (false, false),
            suspending: false,
            exp_depth: (
                WMT_LOAD_ACTION_LOAD,
                WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE,
            ),
            exp_stencil: (WMT_LOAD_ACTION_DONT_CARE, WMT_STORE_ACTION_DONT_CARE),
        },
        // 5. suspending_or_resuming == true is untouched.
        DsvPruneCase {
            depth_load: WMT_LOAD_ACTION_LOAD,
            depth_store: WMT_STORE_ACTION_STORE,
            stencil_tex: 0x1111,
            stencil_load: WMT_LOAD_ACTION_LOAD,
            stencil_store: WMT_STORE_ACTION_STORE,
            depth_rw: (false, false),
            stencil_rw: (false, false),
            suspending: true,
            exp_depth: (WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE),
            exp_stencil: (WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE),
        },
    ];

    for case in cases {
        let mut info = empty_render_pass_info();
        info.depth.texture = 0x1111;
        info.depth.load_action = case.depth_load;
        info.depth.store_action = case.depth_store;
        info.stencil.texture = case.stencil_tex;
        info.stencil.load_action = case.stencil_load;
        info.stencil.store_action = case.stencil_store;

        super::prune_dsv_actions(
            &mut info,
            case.depth_rw,
            case.stencil_rw,
            case.suspending,
            true,
        );

        assert_eq!(
            (info.depth.load_action, info.depth.store_action),
            case.exp_depth
        );
        assert_eq!(
            (info.stencil.load_action, info.stencil.store_action),
            case.exp_stencil
        );
    }
}

#[test]
fn dsv_prune_merged_pass_ors_write_flags_from_second_pass() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let dsv = make_test_rt_view(260, 0x8001);
    let dsv_key = dsv.descriptor_ptr();

    let mut r1 = make_render_encoder(0, true);
    r1.dsv_planar_flags = 3;
    r1.dsv_readonly_flags = 0;
    r1.depth.attachment = Some(dsv.clone());
    r1.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r1.depth.store_action = WMT_STORE_ACTION_STORE;
    r1.stencil.attachment = Some(dsv.clone());
    r1.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    r1.stencil.store_action = WMT_STORE_ACTION_STORE;
    r1.base.writes[0] = dsv_key;
    r1.base.write_count = 1;
    r1.depth_read = true;
    r1.depth_written = false;
    r1.stencil_read = false;
    r1.stencil_written = false;
    r1.cmd_tail = (&raw mut r1.cmd_head).cast::<WmtcmdBase>();

    let mut r2 = make_render_encoder(1, false);
    r2.dsv_planar_flags = 3;
    r2.dsv_readonly_flags = 0;
    r2.depth.attachment = Some(dsv.clone());
    r2.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r2.depth.store_action = WMT_STORE_ACTION_STORE;
    r2.stencil.attachment = Some(dsv);
    r2.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    r2.stencil.store_action = WMT_STORE_ACTION_STORE;
    r2.base.writes[0] = dsv_key;
    r2.base.write_count = 1;
    r2.depth_read = true;
    r2.depth_written = true;
    r2.stencil_read = true;
    r2.stencil_written = false;
    r2.cmd_tail = (&raw mut r2.cmd_head).cast::<WmtcmdBase>();

    r1.base.next = &raw mut r2.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r1.base;
    list.submission.encoder_count = 2;

    LAST_RENDER_PASS_INFO.with(|cell| *cell.borrow_mut() = None);
    queue.execute(&[&list]);

    let info = LAST_RENDER_PASS_INFO
        .with(|cell| *cell.borrow())
        .expect("render pass info captured");
    assert_eq!(info.depth.load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(
        info.depth.store_action, WMT_STORE_ACTION_STORE,
        "merged pass 2 depth_written=true must keep depth STORE"
    );
    assert_eq!(
        info.stencil.load_action, WMT_LOAD_ACTION_LOAD,
        "merged pass 2 stencil_read=true must keep stencil LOAD"
    );
    assert_eq!(
        info.stencil.store_action, WMT_STORE_ACTION_DONT_CARE,
        "stencil_written=false across both merged passes must prune stencil STORE"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

fn make_test_fence_object() -> crate::fence::FenceObject {
    use dxmt_core::fence::Fence;
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    // SAFETY: fake non-zero handles with no-op `NSObject_release`.
    let mtl_dev = unsafe { Obj::adopt(0x1001) }.expect("non-zero");
    // SAFETY: fake non-zero handles with no-op `NSObject_release`.
    let helper_q = unsafe { Obj::adopt(0x1002) }.expect("non-zero");
    crate::fence::FenceObject {
        // SAFETY: `LIST_VTBL` is static and larger than `ID3D12Fence1Vtbl`.
        vtbl: unsafe { &*(&raw const crate::list::LIST_VTBL).cast() },
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        fence: Fence::new(&mtl_dev, &helper_q),
        flags: 0,
        queue_signals: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        pending_present_flushes: std::sync::Mutex::new(Vec::new()),
    }
}

#[test]
fn custom_resolves_counter_clears_after_retire() {
    use std::{
        sync::{Arc, atomic::Ordering},
        thread,
        time::{Duration, Instant},
    };

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    *CUSTOM_CMDBUF_GATE.0.lock().expect("gate") = false;
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);
    let mut blit1 = make_blit_encoder(0);
    blit1.cmd_tail = (&raw mut blit1.cmd_head).cast::<WmtcmdBase>();
    let mut dst1 = [0u64; 1];

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list1 = List::new_closed(dev);
    list1.submission.entry = &raw mut blit1.base;
    list1.submission.encoder_count = 1;
    list1.submission.custom_resolves = true;
    list1.submission.timestamps = true;
    list1.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst1.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    let mut blit2 = make_blit_encoder(0);
    blit2.cmd_tail = (&raw mut blit2.cmd_head).cast::<WmtcmdBase>();
    let mut dst2 = [0u64; 1];
    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list2 = List::new_closed(dev);
    list2.submission.entry = &raw mut blit2.base;
    list2.submission.encoder_count = 1;
    list2.submission.custom_resolves = false;
    list2.submission.timestamps = true;
    list2.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst2.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    let mut queue = Queue::new_spawned_for_test(dev);
    // SAFETY: fake sentinel handle with no-op `NSObject_release`.
    queue.mtl_queue = unsafe { Obj::adopt(CUSTOM_GATED_QUEUE_SENTINEL) };

    let fence1 = make_test_fence_object();
    let fence2 = make_test_fence_object();

    // While list1 (`custom_resolves = true`) is in-flight, signal must hold (`hold == true`).
    queue.execute(&[&list1]);
    SIGNAL_EVENT_CALLS.with(|c| c.borrow_mut().clear());
    assert_eq!(queue.signal(&fence1, 1), crate::com::S_OK);
    assert!(
        SIGNAL_EVENT_CALLS.with(|c| c.borrow().is_empty()),
        "signal while custom_resolves is in-flight must hold GPU event encoding"
    );

    // Release gate so list1 and signal1 retire.
    {
        let mut gate = CUSTOM_CMDBUF_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        CUSTOM_CMDBUF_GATE.1.notify_all();
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut drained = false;
    while Instant::now() < deadline {
        if queue.pool.sync.lock().expect("sync").count == 0
            && queue.pool.cpu_work.load(Ordering::Acquire) == 0
        {
            drained = true;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(drained, "queue must retire in-flight work");
    assert_eq!(queue.pool.custom_resolves.load(Ordering::Acquire), 0);

    // Subsequent list2 has `custom_resolves = false`: signal must NOT hold `gpu` or `gpu_shared`.
    *CUSTOM_CMDBUF_GATE.0.lock().expect("gate") = false;
    queue.execute(&[&list2]);
    assert_eq!(queue.pool.cpu_work.load(Ordering::Acquire), 1);
    SIGNAL_EVENT_CALLS.with(|c| c.borrow_mut().clear());
    assert_eq!(queue.signal(&fence2, 2), crate::com::S_OK);
    let calls = SIGNAL_EVENT_CALLS.with(|c| c.borrow().clone());
    {
        let mut gate = CUSTOM_CMDBUF_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        CUSTOM_CMDBUF_GATE.1.notify_all();
    }
    let gen2 = fence2.fence.current();
    assert_eq!(
        calls,
        vec![
            (CUSTOM_GATED_QUEUE_SENTINEL, gen2.gpu.handle(), 2),
            (CUSTOM_GATED_QUEUE_SENTINEL, gen2.gpu_shared.handle(), 2),
        ],
        "retired custom_resolves must NOT leave subsequent deferred signal on hold=true; got {calls:?}"
    );

    drop(queue);
    drop(list2);
    drop(list1);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn queue_wait_skips_cpu_owe_when_signal_already_gpu_direct() {
    use std::sync::atomic::Ordering;

    for (wait_val, expected_cpu_work, expected_wait_2) in
        [(1_u64, 0_u32, false), (2_u64, 1_u32, true)]
    {
        let mut dev = Device::new_dummy();
        // SAFETY: fake non-zero `MTLDevice` handle.
        dev.mtl = unsafe { Obj::adopt(0x1001) };
        let dev = Box::into_raw(dev);

        let q1 = Queue::new_for_test(dev);
        let q2 = Queue::new_for_test(dev);
        let fence = make_test_fence_object();

        assert_eq!(q1.signal(&fence, 1), crate::com::S_OK);
        WAIT_EVENT_CALLS.with(|v| v.borrow_mut().clear());
        RECORD_WAIT_EVENTS.with(|c| c.set(true));
        assert_eq!(q2.wait(&fence, wait_val), crate::com::S_OK);
        RECORD_WAIT_EVENTS.with(|c| c.set(false));
        let wait_calls = WAIT_EVENT_CALLS.with(|v| v.borrow().clone());
        let generation = fence.fence.current();
        let expected_event = if expected_wait_2 {
            generation.gpu.handle()
        } else {
            generation.shared.handle()
        };
        assert_eq!(
            wait_calls,
            vec![(0x7000, expected_event, wait_val)],
            "unexpected wait event for wait_val={wait_val}"
        );

        assert_eq!(
            q2.pool.cpu_work.load(Ordering::Acquire),
            expected_cpu_work,
            "unexpected cpu_work for wait_val={wait_val}"
        );
        if expected_wait_2 {
            let has_wait_2 = q2
                .pool
                .slots
                .iter()
                .any(|s| s.lock().expect("slot").waits.iter().any(|&(_, v)| v == 2));
            assert!(has_wait_2);
        } else {
            let any_waits = q2
                .pool
                .slots
                .iter()
                .any(|s| !s.lock().expect("slot").waits.is_empty());
            assert!(
                !any_waits,
                "GPU-direct wait must not enqueue CPU wait on shared event"
            );
        }

        drop(q2);
        drop(q1);
        // SAFETY: `dev` was allocated via `Box::into_raw`.
        drop(unsafe { Box::from_raw(dev) });
    }
}

#[test]
fn queue_wait_keeps_cpu_owe_when_signal_has_cpu_pending() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);
    let mut blit = make_blit_encoder(0);
    blit.cmd_tail = (&raw mut blit.cmd_head).cast::<WmtcmdBase>();
    let mut dst = [0u64; 1];

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    list.submission.timestamps = true;
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    let mut q1 = Queue::new_spawned_for_test(dev);
    // SAFETY: fake sentinel handle with no-op `NSObject_release`.
    q1.mtl_queue = unsafe { Obj::adopt(WAIT_PENDING_QUEUE_SENTINEL) };
    let q2 = Queue::new_for_test(dev);
    let fence = make_test_fence_object();

    q1.execute(&[&list]);
    assert_eq!(q1.signal(&fence, 1), crate::com::S_OK);
    // `q1` had `cpu_work == 1`, so `signal(&fence, 1)` deferred `shared` to CPU (`cpu_pending > 0`).
    assert_eq!(q2.wait(&fence, 1), crate::com::S_OK);

    assert_eq!(q2.pool.cpu_work.load(Ordering::Acquire), 1);
    let has_wait_1 = q2
        .pool
        .slots
        .iter()
        .any(|s| s.lock().expect("slot").waits.iter().any(|&(_, v)| v == 1));
    assert!(has_wait_1);

    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE800));
    let fence2 = make_test_fence_object();
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));
    SIGNAL_EVENT_CALLS.with(|c| c.borrow_mut().clear());
    let sig_hr = q2.signal(&fence2, 1);
    let sig_calls = SIGNAL_EVENT_CALLS.with(|c| c.borrow().clone());
    let gen2_shared = fence2.fence.current().shared.handle();
    let gen2_completed = fence2.fence.completed_value();

    {
        let mut gate = WAIT_PENDING_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        WAIT_PENDING_GATE.1.notify_all();
    }
    assert_eq!(sig_hr, crate::com::S_OK);
    assert!(
        !sig_calls.iter().any(|&(_, ev, _)| ev == gen2_shared),
        "transitive signal after CPU-owed wait must not encode shared on GPU: {sig_calls:?}"
    );
    assert_eq!(gen2_completed, 0);
    drop(q2);
    drop(q1);
    drop(list);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_sparse_positions_fill_list_fences_with_no_fence() {
    let mut order = OrderState::new(false);
    order.order_precise = false;
    let mut enc0 = EncoderData::new(EncoderType::Compute, 0);
    enc0.position = 2;
    let f0 = order.order(Some(&enc0), false, false);
    assert_eq!(order.list_fences.len(), 3);
    assert_eq!(order.list_fences[0], NO_FENCE);
    assert_eq!(order.list_fences[1], NO_FENCE);
    assert_eq!(order.list_fences[2], f0);

    let mut enc1 = EncoderData::new(EncoderType::Compute, 0);
    enc1.position = 5;
    enc1.join = true;
    let f1 = order.try_order_single_fence_passthrough(&enc1, false);
    assert_eq!(f1, Some(f0));
    assert_eq!(order.list_fences.len(), 6);
    assert_eq!(order.list_fences[3], NO_FENCE);
    assert_eq!(order.list_fences[4], NO_FENCE);
    assert_eq!(order.list_fences[5], f0);
}

#[test]
fn dynamic_ring_cap_4096_and_wait_thread_advances_ring_done_under_gpu_timestamps() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    // SAFETY: fake non-zero scatter PSO handle.
    let scatter_pso = unsafe { Obj::adopt(0x5CA7) };
    let _ = dev.scatter_timestamps_pso.set(scatter_pso);
    let dev = Box::into_raw(dev);

    // 1. Default 4096 counter sample buffer allocation under GPU_TIMESTAMPS=1.
    let mut blit1 = make_blit_encoder(0);
    blit1.base.num_samples = 1;
    blit1.base.samples[0] = EncoderSample {
        buffer: NO_CPU_RESOLVE_SENTINEL_CSB,
        index: 0,
        values: None,
        value_slot: 0,
        // SAFETY: fake non-zero `MTLBuffer` handle for `results_obj`.
        results_obj: unsafe { Obj::adopt(0x7001) },
        results_gpu_address: 0xDEAD_0000,
        results_key: 0x7001,
    };
    blit1.cmd_tail = (&raw mut blit1.cmd_head).cast::<WmtcmdBase>();
    let mut list1 = List::new_closed(ptr::null_mut());
    list1.submission.entry = &raw mut blit1.base;
    list1.submission.encoder_count = 1;
    list1.submission.timestamps = true;

    CUSTOM_RING_HANDLE.with(|c| c.set(NO_CPU_RESOLVE_SENTINEL_CSB));
    GPU_TS_RESOLVE_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
    let q_4k = Queue::new_spawned_for_test(dev);
    let pool_4k = std::sync::Arc::clone(&q_4k.pool);
    q_4k.commit.lock().expect("commit").gpu_timestamps = true;
    q_4k.execute(&[&list1]);
    CUSTOM_RING_HANDLE.with(|c| c.set(0));

    assert_eq!(
        q_4k.commit.lock().expect("commit").timestamps.ring_cap,
        4096
    );
    assert_eq!(
        q_4k.pool
            .cpu_work
            .load(std::sync::atomic::Ordering::Acquire),
        0,
        "GPU_TIMESTAMPS must never call pool.owe()"
    );
    drop(q_4k);
    assert_eq!(
        GPU_TS_RESOLVE_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "GPU_TIMESTAMPS must skip CPU MTLCounterSampleBuffer_resolveCounterRange"
    );
    assert!(
        pool_4k.ring_done.load(std::sync::atomic::Ordering::Acquire) >= 1,
        "waiting_thread_loop MUST advance ring_done even under GPU_TIMESTAMPS"
    );

    drop(list1);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn gpu_scatter_uses_setbytes_up_to_256_and_host_malloc_above_256_across_three_flush_points() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle and scatter PSO handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    // SAFETY: fake non-zero scatter PSO handle.
    let scatter_pso = unsafe { Obj::adopt(0x5CA7) };
    let _ = dev.scatter_timestamps_pso.set(scatter_pso);
    let dev = Box::into_raw(dev);

    // Small batch (<= 256): verify inline WMT_COMPUTE_COMMAND_SET_BYTES and all 3 flush points.
    let res_key = 0xABCD_0001usize;
    let res_ptr = core::ptr::without_provenance::<c_void>(res_key);
    let mut b_sample = make_blit_encoder(0);
    b_sample.base.timestamp_only = true;
    b_sample.base.num_samples = 1;
    b_sample.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: None,
        value_slot: 0,
        // SAFETY: fake live `MTLBuffer` handle.
        results_obj: unsafe { Obj::adopt(0x7100) },
        results_gpu_address: 0x1000_0000,
        results_key: res_key,
    };
    b_sample.cmd_tail = (&raw mut b_sample.cmd_head).cast::<WmtcmdBase>();

    let mut b_resolve = make_blit_encoder(1);
    b_resolve.base.query_resolve_only = true;
    b_resolve.has_query_resolve = true;
    b_resolve.reads[0] = res_ptr;
    b_resolve.read_count = 1;
    let mut copy_cmd = WmtcmdBlitCopyFromBufferToBuffer {
        r#type: WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0x7100,
        src_offset: 0,
        dst: 0x8100,
        dst_offset: 0,
        copy_length: 8,
    };
    b_resolve.cmd_head.next = MemPtr::from_ptr((&raw mut copy_cmd).cast::<u8>());
    b_resolve.cmd_tail = (&raw mut copy_cmd).cast::<WmtcmdBase>();

    b_sample.base.next = &raw mut b_resolve.base;
    let mut list_pt2 = List::new_closed(ptr::null_mut());
    list_pt2.submission.entry = &raw mut b_sample.base;
    list_pt2.submission.encoder_count = 2;
    list_pt2.submission.timestamps = true;

    let queue = Queue::new_for_test(dev);
    queue.commit.lock().expect("commit").gpu_timestamps = true;
    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    BLIT_OPS.with(|v| v.borrow_mut().clear());
    NEW_BUFFER_LOG.with(|v| v.borrow_mut().clear());
    RECORD_SCATTER.with(|c| c.set(true));
    RECORD_BLIT.with(|c| c.set(true));
    RECORD_NEW_BUFFER.with(|c| c.set(true));
    queue.execute(&[&list_pt2]);
    RECORD_SCATTER.with(|c| c.set(false));
    RECORD_BLIT.with(|c| c.set(false));
    RECORD_NEW_BUFFER.with(|c| c.set(false));

    let compute_ops = COMPUTE_SCATTER_OPS.with(|v| v.borrow().clone());
    assert!(
        compute_ops
            .iter()
            .any(|&(ty, idx, len)| ty == WMT_COMPUTE_COMMAND_SET_BYTES && idx == 2 && len == 16),
        "<= 256 scatter entries must pass via WMT_COMPUTE_COMMAND_SET_BYTES at index 2; got {compute_ops:?}"
    );
    assert!(
        compute_ops
            .iter()
            .any(|&(ty, _, _)| ty == WMT_COMPUTE_COMMAND_USE_RESOURCE),
        "flush_ring_to_results must emit UseResource on touched heap.results"
    );
    let blit_ops = BLIT_OPS.with(|v| v.borrow().clone());
    assert!(
        blit_ops
            .iter()
            .any(|&(_, ty, _)| ty == WMT_BLIT_COMMAND_RESOLVE_COUNTERS),
        "Point 2 (before ResolveQueryData blit) must emit WMT_BLIT_COMMAND_RESOLVE_COUNTERS"
    );
    let new_bufs = NEW_BUFFER_LOG.with(|v| v.borrow().clone());
    assert!(
        new_bufs
            .iter()
            .all(|&(len, mem)| !(mem != 0 && len >= 16384)),
        "<= 256 scatter entries must NOT allocate a host scatter buffer; got {new_bufs:?}"
    );

    // Large batch (> 256 entries -> 257): verify fresh host-malloc STORAGE_MODE_SHARED buffer
    // (`info.memory != 0`, bypassing VM guest arena!).
    let mut big_blits = Vec::<BlitEncoderData>::with_capacity(257);
    let mut big_fills = Vec::<WmtcmdBlitFillbuffer>::with_capacity(257);
    for idx in 0..257u32 {
        let mut b = make_blit_encoder(idx);
        b.base.num_samples = 1;
        b.base.samples[0] = EncoderSample {
            buffer: 0xF100,
            index: 0,
            values: None,
            value_slot: idx,
            // SAFETY: fake live `MTLBuffer` handle.
            results_obj: unsafe { Obj::adopt(0x7200) },
            results_gpu_address: 0x2000_0000,
            results_key: 0x7200,
        };
        big_fills.push(WmtcmdBlitFillbuffer {
            r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer: 0x1000,
            offset: 0,
            length: 4,
            value: 0,
        });
        big_blits.push(b);
    }
    for idx in 0..257usize {
        big_blits[idx].cmd_head.next = MemPtr::from_ptr((&raw mut big_fills[idx]).cast::<u8>());
        big_blits[idx].cmd_tail = (&raw mut big_fills[idx]).cast::<WmtcmdBase>();
        if idx + 1 < 257 {
            let next_ptr = &raw mut big_blits[idx + 1].base;
            big_blits[idx].base.next = next_ptr;
        }
    }
    let mut list_big = List::new_closed(ptr::null_mut());
    list_big.submission.entry = &raw mut big_blits[0].base;
    list_big.submission.encoder_count = 257;
    list_big.submission.timestamps = true;

    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    NEW_BUFFER_LOG.with(|v| v.borrow_mut().clear());
    RECORD_SCATTER.with(|c| c.set(true));
    RECORD_NEW_BUFFER.with(|c| c.set(true));
    queue.execute(&[&list_big]);
    RECORD_SCATTER.with(|c| c.set(false));
    RECORD_NEW_BUFFER.with(|c| c.set(false));

    let compute_ops_big = COMPUTE_SCATTER_OPS.with(|v| v.borrow().clone());
    assert!(
        compute_ops_big
            .iter()
            .any(|&(ty, idx, buf)| ty == WMT_COMPUTE_COMMAND_SET_BUFFER
                && idx == 2
                && buf == 0x9000),
        "> 256 scatter entries must bind host-malloc buffer via SET_BUFFER index 2; got {compute_ops_big:?}"
    );
    let new_bufs_big = NEW_BUFFER_LOG.with(|v| v.borrow().clone());
    assert!(
        new_bufs_big
            .iter()
            .any(|&(len, mem)| len >= 16384 && mem != 0),
        "> 256 scatter entries must allocate host-malloc buffer with non-null info.memory; got {new_bufs_big:?}"
    );

    drop(list_big);
    drop(list_pt2);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn wraparound_fixes_suppress_early_take_start_wait_prev_and_clamp_cpu_timestamps() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::timestamp::sanitize_cpu_timestamp;

    // 1. CPU timestamp sanitization never returns `0` (`0` and `DONT_SAMPLE` fall back to
    //    `last_valid`), advances `last_valid` on larger valid hardware ticks, and NEVER upward-clamps
    //    smaller valid hardware ticks (`180` returns `180`, not `250`).
    let zero_floor = AtomicU64::new(0);
    assert_eq!(sanitize_cpu_timestamp(0, &zero_floor), 1);

    let last_valid = AtomicU64::new(100);
    assert_eq!(sanitize_cpu_timestamp(0, &last_valid), 100);
    assert_eq!(last_valid.load(Ordering::Acquire), 100);
    assert_eq!(sanitize_cpu_timestamp(250, &last_valid), 250);
    assert_eq!(last_valid.load(Ordering::Acquire), 250);
    assert_eq!(sanitize_cpu_timestamp(0, &last_valid), 250);
    assert_eq!(last_valid.load(Ordering::Acquire), 250);
    assert_eq!(sanitize_cpu_timestamp(DONT_SAMPLE, &last_valid), 250);
    assert_eq!(sanitize_cpu_timestamp(180, &last_valid), 180);
    assert_eq!(last_valid.load(Ordering::Acquire), 250);

    // 2. `last_valid_cpu_ts` is per-queue (independent between Direct and AsyncCompute queues),
    //    and `end_of_fragment_sample_index != DONT_SAMPLE` / `take_start` no longer suppress
    //    the `early` vertex fence or inject `prev_encoder_fence` waits!
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    let queue2 = Queue::new_for_test(dev);
    assert_eq!(
        sanitize_cpu_timestamp(400, &queue.pool.last_valid_cpu_ts),
        400
    );
    assert_eq!(sanitize_cpu_timestamp(0, &queue2.pool.last_valid_cpu_ts), 1);
    assert_eq!(
        sanitize_cpu_timestamp(350, &queue2.pool.last_valid_cpu_ts),
        350
    );
    assert_eq!(
        sanitize_cpu_timestamp(DONT_SAMPLE, &queue2.pool.last_valid_cpu_ts),
        350
    );
    drop(queue2);
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7001);
    let mut r0 = make_render_encoder(0, true);
    init_test_render_rt(&mut r0, &rt0);
    let mut draw0 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    r0.cmd_head.next = MemPtr::from_ptr((&raw mut draw0).cast::<u8>());
    r0.cmd_tail = (&raw mut draw0).cast::<WmtcmdBase>();
    r0.base.num_samples = 1;
    r0.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    };

    let mut ts_only = make_blit_encoder(1);
    ts_only.base.timestamp_only = true;
    ts_only.base.num_samples = 1;
    ts_only.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 1,
        values: None,
        value_slot: 1,
        ..EncoderSample::EMPTY
    };

    let rt1 = make_test_rt_view(71, 0x7002);
    let mut r1 = make_render_encoder(2, false);
    init_test_render_rt(&mut r1, &rt1);
    let mut draw1 = draw0;
    r1.cmd_head.next = MemPtr::from_ptr((&raw mut draw1).cast::<u8>());
    r1.cmd_tail = (&raw mut draw1).cast::<WmtcmdBase>();
    r1.base.writes_unknown = false;
    r1.base.writes[0] = core::ptr::without_provenance::<c_void>(0x9999);
    r1.base.write_count = 1;

    r0.base.next = &raw mut ts_only.base;
    ts_only.base.next = &raw mut r1.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 3;
    list.submission.timestamps = true;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops.len(), 2);
    // Pass 0 (`r0`) keeps its `early` vertex fence update alongside the main fragment fence.
    let p0_updates: Vec<u64> = ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .collect();
    assert_eq!(
        p0_updates.len(),
        2,
        "end_of_fragment sample must preserve early vertex fence update; got {:?}",
        ops[0]
    );
    // Pass 1 (`r1`) calls `take_start` with disjoint writes: waits ONLY on `early` (`group_wait`),
    // NOT on Pass 0's fragment `prev_encoder_fence`.
    let p1_waits: Vec<u64> = ops[1]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    assert!(
        !p1_waits.contains(&p0_updates[0]) && p1_waits.contains(&p0_updates[1]),
        "take_start must wait only on early vertex fence {:?}, NOT main prev_encoder_fence {:?}; got {:?}",
        p0_updates[1],
        p0_updates[0],
        p1_waits
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn zero_cb_signal_timeline_wait_same_queue_elision_empty_skip_and_three_path_drain() {
    use std::sync::Arc;

    use dxmt_core::presenter::{Presenter, PresenterDesc};
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::abi::{
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
        vtbl::ID3D12Resource2Vtbl,
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    // SAFETY: test retains one refcount; `tex`'s `Resource::drop` releases a second below.
    unsafe { crate::com::add_ref_com(dev) };
    // SAFETY: second refcount for `tex`.
    unsafe { crate::com::add_ref_com(dev) };

    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    DEFER_NOTIFY.with(|c| c.set(true));
    DEFERRED_NOTIFIES.with(|v| v.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE210));

    // SAFETY: fake non-zero `MTLCommandQueue` handles.
    let q1 =
        Queue::new_with_timeline_for_test(dev, unsafe { Obj::adopt(0x6001) }.expect("q1"), false);
    // SAFETY: fake non-zero `MTLCommandQueue` handle.
    let q2 =
        Queue::new_with_timeline_for_test(dev, unsafe { Obj::adopt(0x6002) }.expect("q2"), false);
    let q1_tl = q1.timeline.as_ref().expect("q1 timeline").handle();

    // 1. Empty-list ExecuteCommandLists commits 0 command buffers.
    let empty_list = List::new_closed(ptr::null_mut());
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    q1.execute(&[&empty_list]);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "empty execute must commit 0 CBs"
    );

    // 2. Execute 1 non-empty list on q1 -> commits 1 CB, timeline_value = 1 (`q1_tl` still 0).
    let mut blit = make_blit_encoder(0);
    blit.cmd_tail = (&raw mut blit.cmd_head).cast::<WmtcmdBase>();
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    q1.execute(&[&list]);
    assert_eq!(q1.commit.lock().expect("commit").timeline_value, 1);

    // 3. Zero-CB Queue::Signal while q1_tl is unsignaled -> 0 CBs committed, registers notify + alias!
    let fence = make_test_fence_object();
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(q1.signal(&fence, 5), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "zero-CB signal must commit 0 CBs"
    );

    // Same-queue wait elision on q1 (`t=1 <= q1.timeline_value=1`): 0 pending_waits!
    assert_eq!(q1.wait(&fence, 5), crate::com::S_OK);
    assert!(q1.commit.lock().expect("commit").pending_waits.is_empty());

    // Cross-queue wait on q2 pushes `(q1_tl, 1)` onto `q2.pending_waits` (gpu_safe timeline alias!).
    let f_shared = fence.fence.current().shared.handle();
    assert_eq!(q2.wait(&fence, 5), crate::com::S_OK);
    assert_eq!(
        q2.commit
            .lock()
            .expect("commit")
            .pending_waits
            .iter()
            .map(|(tl, t)| (tl.handle(), *t))
            .collect::<Vec<_>>(),
        vec![(q1_tl, 1)]
    );

    // Verify q2.execute drains `pending_waits` via `MTLCommandBuffer_encodeWaitForEvent` (Path #1).
    WAIT_EVENT_CALLS.with(|v| v.borrow_mut().clear());
    RECORD_WAIT_EVENTS.with(|c| c.set(true));
    q2.execute(&[&list]);
    RECORD_WAIT_EVENTS.with(|c| c.set(false));
    assert_eq!(
        WAIT_EVENT_CALLS.with(|v| v.borrow().clone()),
        vec![(0x7000, q1_tl, 1)]
    );
    assert!(q2.commit.lock().expect("commit").pending_waits.is_empty());

    // Fire deferred timeline callback -> signals `fence.shared = 5`!
    let notifies: Vec<_> = DEFERRED_NOTIFIES.with(|v| v.borrow_mut().drain(..).collect());
    assert_eq!(notifies.len(), 1);
    for (_, _, cb, ctx_addr) in notifies {
        cb(core::ptr::with_exposed_provenance_mut(ctx_addr));
    }
    assert_eq!(fake_shared_event_signaled_value(f_shared), 5);

    // Path #3: Queue::Signal fallback when `pending_waits` is non-empty!
    let unsignaled_fence = make_test_fence_object();
    q2.commit
        .lock()
        .expect("commit")
        .pending_waits
        .push((Arc::clone(q1.timeline.as_ref().expect("tl")), 2));
    WAIT_EVENT_CALLS.with(|v| v.borrow_mut().clear());
    RECORD_WAIT_EVENTS.with(|c| c.set(true));
    assert_eq!(q2.signal(&unsignaled_fence, 7), crate::com::S_OK);
    RECORD_WAIT_EVENTS.with(|c| c.set(false));
    assert_eq!(
        WAIT_EVENT_CALLS.with(|v| v.borrow().clone()),
        vec![(0x7000, q1_tl, 2)],
        "Path #3 (Queue::signal) must drain pending_waits"
    );

    // Path #2: Queue::present_frame drains `pending_waits` right after `open_cmdbuf`!
    // SAFETY: dummy non-zero `MTLDevice` handle.
    let pres = Arc::new(unsafe {
        Presenter::new(&PresenterDesc {
            device: 0x1001,
            layer: 0,
            library: 0,
            scale_factor: 1.0,
            sample_count: 1,
        })
    });
    // SAFETY: `crate::list::LIST_VTBL` is static and unused here.
    let res_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    let tex = crate::resource::Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: dev,
        texture: None,
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 80,
            sample_desc: SampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 0,
            flags: 0,
        },
        heap_props: HeapProperties {
            r#type: 1,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        },
    };
    q2.commit
        .lock()
        .expect("commit")
        .pending_waits
        .push((Arc::clone(q1.timeline.as_ref().expect("tl")), 3));
    WAIT_EVENT_CALLS.with(|v| v.borrow_mut().clear());
    RECORD_WAIT_EVENTS.with(|c| c.set(true));
    let _ = q2.present(&pres, &tex, ptr::null_mut(), 0.0, 0.0);
    RECORD_WAIT_EVENTS.with(|c| c.set(false));
    assert_eq!(
        WAIT_EVENT_CALLS.with(|v| v.borrow().clone()),
        vec![(0x7000, q1_tl, 3)],
        "Path #2 (Queue::present_frame) must drain pending_waits"
    );

    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    DEFER_NOTIFY.with(|c| c.set(false));
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(tex);
    drop(pres);
    drop(q2);
    drop(q1);
    drop(list);
    drop(empty_list);
    // SAFETY: test retained one refcount matching `release_com::<Device>`.
    unsafe { crate::com::release_com::<Device>(dev.cast()) };
}

#[test]
fn order_precise_persistent_active_raw_war_states_reads_unknown_and_slot_wraparound() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE,
            D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let res_a = core::ptr::without_provenance::<c_void>(0x1111_0001);
    let res_b = core::ptr::without_provenance::<c_void>(0x2222_0002);

    // 1. Persistent `active_raw[A]` across multiple consumers and individual WAR waits for every
    //    `SHADER_READ_STATES` flag.
    for read_state in [
        D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
        D3D12_RESOURCE_STATE_INDEX_BUFFER,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    ] {
        let mut order = OrderState::new(false);
        seed_order_handles(&mut order);

        let mut e_write_a = make_render_encoder(0, false);
        e_write_a.base.writes[0] = res_a;
        e_write_a.base.write_count = 1;
        let f_write_a = order.order_precise(&e_write_a.base, &[], false, false, false);

        order.advance_barriers(&BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key: res_a,
                before: D3D12_RESOURCE_STATE_RENDER_TARGET,
                after: read_state,
                all_subresources: true,
                is_texture: false,
            },
            compute_scope: 0,
        });
        if read_state == D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
            assert!(
                order.active_raw_frag.contains_key(&res_a)
                    && !order.active_raw.contains_key(&res_a),
                "Write->PixelShaderRead ({read_state:#x}) must activate persistent active_raw_frag"
            );
        } else {
            assert!(
                order.active_raw.contains_key(&res_a),
                "Write->ShaderRead ({read_state:#x}) must activate persistent active_raw"
            );
        }

        // Two consecutive non-join compute consumers must BOTH see active_raw[A] (NEVER cleared on first!).
        let mut c1 = EncoderData::new(EncoderType::Compute, 1);
        c1.writes_unknown = false;
        c1.writes[0] = res_b;
        c1.write_count = 1;
        let f_c1 = order.order_precise(&c1, &[], false, false, false);
        assert!(order.waits.contains(&f_write_a));
        assert!(
            order.active_raw.contains_key(&res_a) || order.active_raw_frag.contains_key(&res_a),
            "first non-join consumer must NOT clear active_raw[A] or active_raw_frag[A]"
        );

        let mut c2 = EncoderData::new(EncoderType::Compute, 2);
        c2.writes_unknown = false;
        let f_c2 = order.order_precise(&c2, &[], false, false, false);
        assert!(
            order.waits.contains(&f_write_a),
            "second non-join consumer must STILL wait on persistent active_raw[A]"
        );

        // Transition A back from `read_state` -> RENDER_TARGET retires active_raw[A]
        // and records `pending_war[A]` so subsequent writer waits on both `f_c1` and `f_c2`.
        order.advance_barriers(&BarrierEvent {
            barrier_id: 2,
            kind: BarrierEventKind::Transition {
                key: res_a,
                before: read_state,
                after: D3D12_RESOURCE_STATE_RENDER_TARGET,
                all_subresources: true,
                is_texture: false,
            },
            compute_scope: 0,
        });
        assert!(
            !order.active_raw.contains_key(&res_a) && !order.active_raw_frag.contains_key(&res_a),
            "Read->Write transition must remove active_raw[A] and active_raw_frag[A]"
        );
        let mut e_rewrite_a = make_render_encoder(3, false);
        e_rewrite_a.base.writes[0] = res_a;
        e_rewrite_a.base.write_count = 1;
        let _f_re = order.order_precise(&e_rewrite_a.base, &[], false, false, false);
        assert!(
            order.waits.contains(&f_c1) && order.waits.contains(&f_c2),
            "writer after WAR transition ({read_state:#x}) must wait on both readers {f_c1} and {f_c2}; waits={:?}",
            order.waits
        );
    }

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    // 2. BlitEncoderData::reads_unknown triggers conservative `pending_full_join` on next pass.
    let mut blit_overflow = make_blit_encoder(4);
    blit_overflow.reads_unknown = true;
    let f_overflow = order.order_precise(&blit_overflow.base, &[], false, false, false);
    assert!(order.pending_full_join);
    let next_after = make_blit_encoder(5);
    let _ = order.order_precise(&next_after.base, &[], false, false, false);
    assert!(order.waits.contains(&f_overflow));

    // 3. Wraparound across > 512 encoders (`FENCE_COUNT = 512`) triggers wraparound full join cleanly.
    let mut saw_wrap_join = false;
    for step in 0..(super::order::FENCE_COUNT + 10) {
        let mut e = make_blit_encoder(u32::try_from(step).unwrap_or(0) + 10);
        e.base.writes[0] = core::ptr::without_provenance::<c_void>(0x4000_0000 + step * 16);
        e.base.write_count = 1;
        let prev_last_join = order.last_join_seq;
        let _ = order.order_precise(&e.base, &[], false, false, false);
        if step > 1 && order.last_join_seq > prev_last_join {
            saw_wrap_join = true;
        }
    }
    assert!(
        saw_wrap_join,
        "exceeding FENCE_COUNT=512 non-join slots must trigger wraparound full join"
    );
}

fn seed_order_handles(order: &mut OrderState) {
    order.order_precise = true;
    for (idx, h) in order.fence_handles.iter_mut().enumerate() {
        *h = 0xB000 + idx as u64;
    }
}

#[test]
fn order_precise_c2_bindless_uav_raw_waw_and_global_uav_non_bindless_waits() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let key_r = core::ptr::without_provenance::<c_void>(0x1001_0001);
    let key_x = core::ptr::without_provenance::<c_void>(0x2002_0002);
    let key_y = core::ptr::without_provenance::<c_void>(0x3003_0003);

    // 1. Render writes `key_r` (`last_writer[key_r] = Some(f_r0)`), then Compute writes `key_r`
    //    bindlessly (not in `c.writes`). `Uav { key: key_r }` must STILL collect `f_c0`!
    let mut r0 = make_render_encoder(0, false);
    r0.base.writes[0] = key_r;
    r0.base.write_count = 1;
    let _f_r0 = order.order_precise(&r0.base, &[], false, false, false);

    let mut c0 = EncoderData::new(EncoderType::Compute, 1);
    c0.position = 1;
    c0.writes_unknown = false;
    let f_c0 = order.order_precise(&c0, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Uav {
            key: key_r,
            simultaneous: false,
        },
        compute_scope: 0,
    });

    // Non-bindless Blit reading `key_r` (`has_shader_reads == false`) must wait on `f_c0`.
    let mut b0 = make_blit_encoder(2);
    b0.reads[0] = key_r;
    b0.read_count = 1;
    let _f_b0 = order.order_precise(&b0.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_c0),
        "Blit reading key_r after keyed UAV barrier must wait on bindless Compute f_c0; waits={:?}",
        order.waits
    );

    // 2. Compute writes `key_x` bindlessly, then Transition(UNORDERED_ACCESS | NON_PIXEL_SRV -> RENDER_TARGET).
    //    Render writing `key_x` must wait on `f_c1` (WAW).
    let mut c1 = EncoderData::new(EncoderType::Compute, 3);
    c1.position = 3;
    c1.writes_unknown = false;
    let f_c1 = order.order_precise(&c1, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_x,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    let mut r1 = make_render_encoder(4, false);
    r1.base.writes[0] = key_x;
    r1.base.write_count = 1;
    let _f_r1 = order.order_precise(&r1.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_c1),
        "Render writing key_x after UAV->RT transition must wait on bindless Compute f_c1; waits={:?}",
        order.waits
    );

    // 3. Global UAV(NULL) barrier after Compute followed by non-bindless Blit:
    //    ALL encoder classes must wait on global `uav_writers[null]`.
    let mut c2 = EncoderData::new(EncoderType::Compute, 5);
    c2.position = 5;
    c2.writes_unknown = false;
    let f_c2 = order.order_precise(&c2, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 3,
        kind: BarrierEventKind::Uav {
            key: ptr::null(),
            simultaneous: true,
        },
        compute_scope: 0,
    });
    let mut b1 = make_blit_encoder(6);
    b1.reads[0] = key_y;
    b1.read_count = 1;
    let _f_b1 = order.order_precise(&b1.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_c2),
        "Blit after global UAV(NULL) barrier must wait on Compute f_c2; waits={:?}",
        order.waits
    );

    // 4. Transition with UAV before-state -> COPY_SOURCE records `uav_writers[key_y]` for Blit.
    let mut c3 = EncoderData::new(EncoderType::Compute, 7);
    c3.position = 7;
    c3.writes_unknown = false;
    let f_c3 = order.order_precise(&c3, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 4,
        kind: BarrierEventKind::Transition {
            key: key_y,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_COPY_SOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    let mut b2 = make_blit_encoder(8);
    b2.reads[0] = key_y;
    b2.read_count = 1;
    let _f_b2 = order.order_precise(&b2.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_c3),
        "Blit reading key_y after UAV->COPY_SOURCE must wait on Compute f_c3; waits={:?}",
        order.waits
    );
}

#[test]
fn order_precise_c3_common_transitions_and_partial_subresource_active_raw() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    order.stage_precise = false;
    seed_order_handles(&mut order);

    let key_a = core::ptr::without_provenance::<c_void>(0x1111_AAAA);
    let key_b = core::ptr::without_provenance::<c_void>(0x2222_BBBB);

    // 1. Subresource-only Read->Write transition (`all_subresources = false`) keeps `active_raw[key_a]`.
    let mut r0 = make_render_encoder(0, false);
    r0.base.writes[0] = key_a;
    r0.base.write_count = 1;
    let f_r0 = order.order_precise(&r0.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw.contains_key(&key_a));

    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: false,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order.active_raw.contains_key(&key_a),
        "partial subresource Read->Write must NOT remove active_raw[key_a]"
    );
    order.advance_barriers(&BarrierEvent {
        barrier_id: 3,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        !order.active_raw.contains_key(&key_a),
        "ALL_SUBRESOURCES Read->Write must remove active_raw[key_a]"
    );

    // 2. COMMON -> READ with live last_writer propagates into active_raw[key_a].
    order.advance_barriers(&BarrierEvent {
        barrier_id: 4,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order
            .active_raw
            .get(&key_a)
            .is_some_and(|v| v.iter().any(|fr| fr.fence == f_r0)),
        "COMMON -> READ must propagate live last_writer into active_raw"
    );

    // 3. COMMON -> READ with no tracked writer: Compute coverage collects into active_uav_raw /
    //    uav_writers without full join, while Blit coverage with no tracked writer sets pending_full_join.
    let mut c0 = EncoderData::new(EncoderType::Compute, 1);
    c0.position = 1;
    c0.writes_unknown = false;
    let compute_fence = order.order_precise(&c0, &[], false, false, false);
    assert!(!order.pending_full_join);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 5,
        kind: BarrierEventKind::Transition {
            key: key_b,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        !order.pending_full_join,
        "COMMON -> READ with Compute coverage must track uav_writers/active_uav_raw instead of full join"
    );
    assert!(
        order
            .active_uav_raw
            .iter()
            .any(|fr| fr.fence == compute_fence),
        "COMMON -> READ must collect live Compute into active_uav_raw"
    );
    assert!(
        order
            .uav_writers
            .get(&key_b)
            .is_some_and(|v| v.iter().any(|fr| fr.fence == compute_fence)),
        "COMMON -> READ must collect live Compute into uav_writers[key_b]"
    );

    let b_untracked = make_blit_encoder(2);
    let _ = order.order_precise(&b_untracked.base, &[], false, false, false);
    let key_c = core::ptr::without_provenance::<c_void>(0x3333_CCCC);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 6,
        kind: BarrierEventKind::Transition {
            key: key_c,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order.pending_full_join,
        "COMMON -> READ with untracked writer and Blit coverage must set pending_full_join"
    );

    // 4. COMMON -> WRITE always sets pending_full_join.
    let b_join = make_blit_encoder(2);
    let _ = order.order_precise(&b_join.base, &[], true, false, false);
    assert!(!order.pending_full_join);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 6,
        kind: BarrierEventKind::Transition {
            key: key_b,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order.pending_full_join,
        "COMMON -> WRITE must set pending_full_join"
    );
}

#[test]
fn order_precise_c4_multi_reader_blit_and_render_war_and_writer_clears_readers() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_DEPTH_READ,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let key = core::ptr::without_provenance::<c_void>(0xCAFE_BEEF);

    // Seed initial join so subsequent readers don't full_join.
    let init = make_blit_encoder(0);
    let _ = order.order_precise(&init.base, &[], true, false, false);

    // Two overlapping Blit readers `b1` and `b2` + two overlapping Render DSV readers `r1` and `r2`.
    let mut b1 = make_blit_encoder(1);
    b1.reads[0] = key;
    b1.read_count = 1;
    let f_b1 = order.order_precise(&b1.base, &[], false, false, false);

    let mut b2 = make_blit_encoder(2);
    b2.reads[0] = key;
    b2.read_count = 1;
    let f_b2 = order.order_precise(&b2.base, &[], false, false, false);

    let mut r1 = make_render_encoder(3, false);
    r1.dsv_read = key;
    let f_dsv1 = order.order_precise(&r1.base, &[], false, false, false);

    let mut r2 = make_render_encoder(4, false);
    r2.dsv_read = key;
    let f_dsv2 = order.order_precise(&r2.base, &[], false, false, false);

    assert_eq!(order.last_blit_reader.get(&key).map(Vec::len), Some(2));
    assert_eq!(order.last_render_reader.get(&key).map(Vec::len), Some(2));

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key,
            before: D3D12_RESOURCE_STATE_COPY_SOURCE | D3D12_RESOURCE_STATE_DEPTH_READ,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    let mut writer = make_render_encoder(5, false);
    writer.base.writes[0] = key;
    writer.base.write_count = 1;
    let _f_w = order.order_precise(&writer.base, &[], false, false, false);

    assert!(order.waits.contains(&f_b1), "writer must wait on b1");
    assert!(order.waits.contains(&f_b2), "writer must wait on b2");
    assert!(order.waits.contains(&f_dsv1), "writer must wait on dsv1");
    assert!(order.waits.contains(&f_dsv2), "writer must wait on dsv2");
    assert!(
        !order.last_blit_reader.contains_key(&key),
        "writer must clear last_blit_reader[key]"
    );
    assert!(
        !order.last_render_reader.contains_key(&key),
        "writer must clear last_render_reader[key]"
    );
}

#[test]
fn c6_empty_list_execute_still_advances_barrier_events_under_order_precise() {
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    queue.commit.lock().expect("commit").order.order_precise = true;
    let mut empty_list = List::new_closed(ptr::null_mut());
    empty_list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Opaque {
            opacity: BarrierOpacity::SplitEnd,
        },
        compute_scope: 0,
    });

    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    queue.execute(&[&empty_list]);
    RECORD_COMMITS.with(|c| c.set(false));

    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "empty execute commits 0 CBs"
    );
    assert!(
        queue.commit.lock().expect("commit").order.pending_full_join,
        "empty list's barrier_events must still advance commit.order state"
    );

    drop(empty_list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn c7_merged_render_pass_reapplies_intermediate_war_barriers_after_commit() {
    use crate::{
        abi::barrier::{D3D12_RESOURCE_STATE_DEPTH_READ, D3D12_RESOURCE_STATE_DEPTH_WRITE},
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7001);
    let rt_other = make_test_rt_view(70, 0x7002);
    let dsv_key = core::ptr::without_provenance::<c_void>(0xD500_0001);

    // R0 (position 0): reads `dsv_key`, draws to `rt0`.
    let mut r0 = make_render_encoder(0, true);
    init_test_render_rt(&mut r0, &rt0);
    r0.dsv_read = dsv_key;
    r0.base.barriers = 0;
    r0.base.barriers_last = 0;

    // Intermediate barrier 1: `dsv_key` DEPTH_READ -> DEPTH_WRITE (crossable between R0 and R1).
    // R1 (position 1): merges with R0 (`F_M`), draws to `rt0`.
    let mut r1 = make_render_encoder(1, false);
    init_test_render_rt(&mut r1, &rt0);
    r1.base.barriers = 1;
    r1.base.barriers_last = 1;

    // R2 (position 2): writes `dsv_key` on `rt_other` (does not merge with R0/R1).
    let mut r2 = make_render_encoder(2, false);
    init_test_render_rt(&mut r2, &rt_other);
    r2.base.writes[0] = dsv_key;
    r2.base.write_count = 1;
    r2.base.barriers = 1;
    r2.base.barriers_last = 1;

    r0.base.next = &raw mut r1.base;
    r1.base.next = &raw mut r2.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 3;
    list.submission.barrier_count = 1;
    list.submission.barrier_transitions.push((
        1,
        dsv_key,
        D3D12_RESOURCE_STATE_DEPTH_READ,
        D3D12_RESOURCE_STATE_DEPTH_WRITE,
    ));
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: dsv_key,
            before: D3D12_RESOURCE_STATE_DEPTH_READ,
            after: D3D12_RESOURCE_STATE_DEPTH_WRITE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops.len(), 2, "R0+R1 must merge, followed by R2");
    let fm_update = ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("F_M update fence");
    let r2_waits: Vec<u64> = ops[1]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    assert!(
        r2_waits.contains(&fm_update),
        "R2 writing dsv_key after merged F_M must wait on F_M ({fm_update:#x}); waits={r2_waits:?}"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn c8_order_precise_disables_passthrough_and_tracks_upscale_io_keys() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let color = make_test_rt_view(70, 0xC001);
    let output = make_test_rt_view(70, 0xD001);

    let mut b0 = make_blit_encoder(0);
    b0.base.join = true;
    b0.base.writes[0] = color.descriptor_ptr();
    b0.base.write_count = 1;
    let f_b0 = order.order_precise(&b0.base, &[], false, false, false);

    let mut up = make_upscale_encoder(1, true);
    up.color = Some(color);
    up.output = Some(output.clone());
    up.base.writes[0] = output.descriptor_ptr();
    up.base.write_count = 1;

    assert_eq!(
        order.try_order_single_fence_passthrough(&up.base, false),
        None,
        "order_precise must disable try_order_single_fence_passthrough"
    );

    let f_up = order.order_precise(&up.base, &[], false, false, false);
    assert_ne!(f_up, f_b0, "MetalFX under order_precise gets its own fence");
    assert!(
        order.waits.contains(&f_b0),
        "TemporalUpscale must wait on explicit input writer f_b0"
    );

    let mut b_after = make_blit_encoder(2);
    b_after.reads[0] = output.descriptor_ptr();
    b_after.read_count = 1;
    let _f_after = order.order_precise(&b_after.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_up),
        "subsequent reader of upscale output must wait on f_up"
    );
}

#[test]
fn c9_order_scatter_no_fence_ring_resolved_barriers_and_legacy_full_join() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let ring_resolved_key = core::ptr::without_provenance::<c_void>(0x8888_0001);
    let res_a = core::ptr::without_provenance::<c_void>(0x7777_0001);

    // 1. `order_scatter_compute` with `NO_FENCE` must not panic.
    let f_sc0 = order.order_scatter_compute(NO_FENCE, &[res_a], ring_resolved_key);
    assert!(usize::from(f_sc0) < super::order::FENCE_COUNT);

    // 2. Subsequent `order_scatter_blit` must wait on `f_sc0` via `ring_resolved_key`!
    let f_bl1 = order.order_scatter_blit(&[], ring_resolved_key);
    assert!(
        order.waits.contains(&f_sc0),
        "order_scatter_blit must wait on prior order_scatter_compute touching ring_resolved"
    );
    let _f_sc1 = order.order_scatter_compute(f_bl1, &[res_a], ring_resolved_key);
    assert!(order.waits.contains(&f_bl1));

    // 3. When `order_precise == false`, `order_scatter_blit` and `order_scatter_compute` force full_join.
    let mut legacy = OrderState::new(false);
    legacy.order_precise = false;
    for (idx, h) in legacy.fence_handles.iter_mut().enumerate() {
        *h = 0xB000 + idx as u64;
    }
    let mut e0 = make_blit_encoder(0);
    e0.base.join = true;
    let f0 = legacy.order(Some(&e0.base), false, false);
    let mut e1 = make_blit_encoder(1);
    e1.base.join = false;
    let f1 = legacy.order(Some(&e1.base), false, false);
    let _f_sb = legacy.order_scatter_blit(&[], ring_resolved_key);
    assert!(
        legacy.waits.contains(&f0) && legacy.waits.contains(&f1),
        "legacy mode order_scatter_blit must force full_join across frontier; waits={:?}",
        legacy.waits
    );
}

#[test]
fn c9_m2_flush_ring_emits_memory_barrier_between_runs_and_chunks_over_256_inline() {
    let dev = Device::new_dummy();
    // Leave `dev.mtl = None` so `mtl_device == 0`, forcing RetainedHostBuffer::from_entries -> None (M2).
    // SAFETY: fake non-zero scatter PSO handle.
    let scatter_pso = unsafe { Obj::adopt(0x5CA7) };
    let _ = dev.scatter_timestamps_pso.set(scatter_pso);
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let mut commit = queue.commit.lock().expect("commit");
    commit.gpu_timestamps = true;
    // SAFETY: fake live ring handles.
    commit.timestamps.ring = unsafe { Obj::adopt(0xF100) };
    // SAFETY: fake live ring_resolved handle.
    commit.timestamps.ring_resolved = unsafe { Obj::adopt(0xF200) };
    commit.timestamps.ring_cap = 4096;
    commit.timestamps.ring_next = 2;
    commit.timestamps.flushed_cursor = 0;

    let mut inflight = queue.pool.slots[0].lock().expect("slot0");
    // 300 entries for res_a (> 256 -> 2 chunks) + 1 entry for res_b -> 3 dispatches total!
    for i in 0..300u32 {
        inflight
            .pending_scatter
            .push(super::timestamp::PendingScatter {
                // SAFETY: fake live handle.
                results_obj: unsafe { Obj::adopt(0x7100) }.expect("obj"),
                results_key: 0x7100,
                ring_idx: i,
                dst_offset: i * 8,
                flags: 1,
                sample_fence: NO_FENCE,
            });
    }
    inflight
        .pending_scatter
        .push(super::timestamp::PendingScatter {
            // SAFETY: fake live handle.
            results_obj: unsafe { Obj::adopt(0x7200) }.expect("obj"),
            results_key: 0x7200,
            ring_idx: 300,
            dst_offset: 0,
            flags: 1,
            sample_fence: NO_FENCE,
        });

    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    RECORD_SCATTER.with(|c| c.set(true));
    queue.flush_ring_to_results(&mut commit, &mut inflight, 0x7000, 0);
    RECORD_SCATTER.with(|c| c.set(false));

    let ops = COMPUTE_SCATTER_OPS.with(|v| v.borrow().clone());
    let setbytes_lens: Vec<u64> = ops
        .iter()
        .filter(|&&(ty, idx, _)| ty == WMT_COMPUTE_COMMAND_SET_BYTES && idx == 2)
        .map(|&(_, _, len)| len)
        .collect();
    assert_eq!(
        setbytes_lens,
        vec![256 * 16, 44 * 16, 16],
        "M2 must pre-chunk >256 inline entries to <=4096 B; got {setbytes_lens:?}"
    );
    let mem_barriers = ops
        .iter()
        .filter(|&&(ty, _, _)| ty == winemetal_sys::wire::WMT_COMPUTE_COMMAND_MEMORY_BARRIER)
        .count();
    assert_eq!(
        mem_barriers, 2,
        "C9 must emit WmtcmdComputeMemoryBarrier between each of the 3 dispatches"
    );

    drop(inflight);
    drop(commit);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn m1_alloc_pre_fence_wraparound_syncs_frontier_dag_and_clears_dag_maps() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let key_a = core::ptr::without_provenance::<c_void>(0x1111_2222);
    let b_init = make_blit_encoder(0);
    let f_init = order.order_precise(&b_init.base, &[], true, false, false);

    // Two independent non-join encoders after `f_init` both wait on `f_init` and form a
    // 2-entry `frontier_dag` (`[f0, render_fence]`).
    let mut b0 = make_blit_encoder(1);
    b0.base.writes[0] = key_a;
    b0.base.write_count = 1;
    let f0 = order.order_precise(&b0.base, &[], false, false, false);
    assert_eq!(order.waits, vec![f_init]);

    let r1 = make_render_encoder(2, false);
    let render_fence = order.order_precise(&r1.base, &[], false, false, false);
    assert_eq!(order.waits, vec![f_init]);
    assert_eq!(order.frontier_dag.len(), 2);

    // Populate a DAG map entry and simulate wraparound (`slot_seq[next_fence] > last_join_seq`).
    order
        .pending_war
        .entry(key_a)
        .or_default()
        .push(super::order::FenceRef { fence: f0, seq: 1 });
    let next = usize::from(order.next_fence);
    order.slot_seq[next] = order.last_join_seq + 1;

    let _pre = order.alloc_pre_fence(render_fence, 5);
    assert!(
        order.waits.contains(&f0),
        "M1 wraparound must drain frontier_dag (excluding render_fence) into waits"
    );
    assert!(
        order.pending_war.is_empty(),
        "M1 wraparound must call clear_dag_maps()"
    );
    assert_eq!(order.frontier_dag.len(), 1);
    assert_eq!(order.frontier_dag[0].fence, render_fence);
    assert!(order.last_join_seq > 0);
    assert_eq!(order.last_join_fence.map(|f| f.fence), Some(render_fence));
}

#[test]
fn m4_mid_list_commit_attaches_cpu_timestamp_resolves_after_list_encoders() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let count = 4100usize;
    let qv = crate::query_heap::QueryValues::new(count);
    let mut blits = Vec::<BlitEncoderData>::with_capacity(count);
    let mut fills = Vec::<WmtcmdBlitFillbuffer>::with_capacity(count);
    for idx in 0..count {
        let idx_u32 = u32::try_from(idx).unwrap_or(0);
        let mut b = make_blit_encoder(idx_u32);
        b.base.num_samples = 1;
        b.base.samples[0] = EncoderSample {
            buffer: 0xF100,
            index: 0,
            values: Some(std::sync::Arc::clone(&qv)),
            value_slot: idx_u32,
            ..EncoderSample::EMPTY
        };
        fills.push(WmtcmdBlitFillbuffer {
            r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer: 0x1000,
            offset: 0,
            length: 4,
            value: 0,
        });
        blits.push(b);
    }
    for idx in 0..count {
        blits[idx].cmd_head.next = MemPtr::from_ptr((&raw mut fills[idx]).cast::<u8>());
        blits[idx].cmd_tail = (&raw mut fills[idx]).cast::<WmtcmdBase>();
        if idx + 1 < count {
            let next_ptr = &raw mut blits[idx + 1].base;
            blits[idx].base.next = next_ptr;
        }
    }
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut blits[0].base;
    list.submission.encoder_count = count;
    list.submission.timestamps = true;
    let mut dst_val = 0u64;
    list.submission
        .timestamp_resolves
        .push(crate::encoder::TimestampResolve {
            samples: 0xF100,
            start: 4099,
            count: 1,
            dst: (&raw mut dst_val).cast::<c_void>(),
            aliases: Vec::new(),
            values: Some(std::sync::Arc::clone(&qv)),
            values_base: 0,
        });

    let mut queue = Queue::new_spawned_for_test(dev);
    // SAFETY: fake sentinel queue so CB 1 retires while `ensure_ring_headroom` blocks for CB 2.
    queue.mtl_queue = unsafe { Obj::adopt(0x7000_0001) };
    queue.execute(&[&list]);

    drop(queue);
    assert_ne!(
        dst_val, 0,
        "M4: sub.timestamp_resolves must attach to final CB 2 AFTER sample 4099 populates qv"
    );
    assert_eq!(
        dst_val,
        qv.load(4099),
        "M4: resolved CPU timestamp must match CB 2 sample slot 4099"
    );

    drop(list);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn m5_signal_pending_waits_commits_first_and_same_queue_wait_sets_pending_full_join() {
    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    DEFER_NOTIFY.with(|c| c.set(true));
    DEFERRED_NOTIFIES.with(|v| v.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE510));

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    // SAFETY: fake non-zero `MTLCommandQueue` handles.
    let q1 =
        Queue::new_with_timeline_for_test(dev, unsafe { Obj::adopt(0x6011) }.expect("q1"), false);
    // SAFETY: fake non-zero `MTLCommandQueue` handle.
    let q2 =
        Queue::new_with_timeline_for_test(dev, unsafe { Obj::adopt(0x6012) }.expect("q2"), false);
    let q2_tl = q2.timeline.as_ref().expect("q2 tl").handle();

    // 1. M5a: When q2 has `pending_waits`, `q2.signal` commits CB first, increments `timeline_value`,
    //    and registers timeline notify on the committed `t`.
    let fence = make_test_fence_object();
    q2.commit
        .lock()
        .expect("commit")
        .pending_waits
        .push((std::sync::Arc::clone(q1.timeline.as_ref().expect("tl")), 1));
    assert_eq!(q2.signal(&fence, 9), crate::com::S_OK);
    let t_after = q2.commit.lock().expect("commit").timeline_value;
    assert_eq!(t_after, 1);
    let notifies = DEFERRED_NOTIFIES.with(|v| v.borrow().clone());
    assert_eq!(notifies.len(), 1);
    assert_eq!(notifies[0].0, q2_tl);
    assert_eq!(notifies[0].1, 1);

    // 2. M5c: Same-queue `wait` on `q2` while `q2_tl` is still `< t_after` elides Metal wait
    //    AND sets `commit.order.pending_full_join = true`!
    assert!(!q2.commit.lock().expect("commit").order.pending_full_join);
    assert_eq!(q2.wait(&fence, 9), crate::com::S_OK);
    assert!(
        q2.commit.lock().expect("commit").order.pending_full_join,
        "M5c: same-queue elision while tl < target_t must set pending_full_join = true"
    );

    // Drain deferred notify so TimelineNotifyCtx drops cleanly.
    for (_, _, cb, ctx_addr) in
        DEFERRED_NOTIFIES.with(|v| v.borrow_mut().drain(..).collect::<Vec<_>>())
    {
        cb(core::ptr::with_exposed_provenance_mut(ctx_addr));
    }

    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    DEFER_NOTIFY.with(|c| c.set(false));
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(q2);
    drop(q1);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn pending_timestamp_flushed_before_query_resolve_only_blit_and_deferred_render_resolve() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` and scatter PSO handles.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    // SAFETY: fake non-zero scatter PSO handle.
    let scatter_pso = unsafe { Obj::adopt(0x5CA7) };
    let _ = dev.scatter_timestamps_pso.set(scatter_pso);
    let dev = Box::into_raw(dev);

    // Case 1: EndQuery(TIMESTAMP) (`timestamp_only` blit) followed directly by
    // ResolveQueryData(TIMESTAMP) (`query_resolve_only` blit) with NO intervening render/compute.
    let res_key = 0xABCD_0011usize;
    let res_ptr = core::ptr::without_provenance::<c_void>(res_key);
    let mut b_sample = make_blit_encoder(0);
    b_sample.base.timestamp_only = true;
    b_sample.base.num_samples = 1;
    b_sample.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: None,
        value_slot: 0,
        // SAFETY: fake live `MTLBuffer` handle.
        results_obj: unsafe { Obj::adopt(0x7100) },
        results_gpu_address: 0x1000_0000,
        results_key: res_key,
    };
    b_sample.cmd_tail = (&raw mut b_sample.cmd_head).cast::<WmtcmdBase>();

    let mut b_resolve = make_blit_encoder(1);
    b_resolve.base.query_resolve_only = true;
    b_resolve.has_query_resolve = true;
    b_resolve.reads[0] = res_ptr;
    b_resolve.read_count = 1;
    let mut copy_cmd = WmtcmdBlitCopyFromBufferToBuffer {
        r#type: WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0x7100,
        src_offset: 0,
        dst: 0x8100,
        dst_offset: 0,
        copy_length: 8,
    };
    b_resolve.cmd_head.next = MemPtr::from_ptr((&raw mut copy_cmd).cast::<u8>());
    b_resolve.cmd_tail = (&raw mut copy_cmd).cast::<WmtcmdBase>();
    b_sample.base.next = &raw mut b_resolve.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut b_sample.base;
    list.submission.encoder_count = 2;
    list.submission.timestamps = true;

    let queue = Queue::new_for_test(dev);
    queue.commit.lock().expect("commit").gpu_timestamps = true;
    BLIT_OPS.with(|v| v.borrow_mut().clear());
    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    BLIT_SAMPLE_ATTACHED.with(|b| b.set(false));
    RECORD_BLIT.with(|c| c.set(true));
    RECORD_SCATTER.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_BLIT.with(|c| c.set(false));
    RECORD_SCATTER.with(|c| c.set(false));

    assert!(
        BLIT_SAMPLE_ATTACHED.with(Cell::get),
        "pending timestamp must be sampled onto the GPU ring before ResolveQueryData"
    );
    let blit_ops = BLIT_OPS.with(|v| v.borrow().clone());
    let resolve_idx = blit_ops
        .iter()
        .position(|&(_, ty, _)| ty == WMT_BLIT_COMMAND_RESOLVE_COUNTERS)
        .expect("flush_ring_to_results must emit RESOLVE_COUNTERS");
    let copy_idx = blit_ops
        .iter()
        .position(|&(_, ty, _)| ty == WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER)
        .expect("ResolveQueryData must emit COPY_FROM_BUFFER_TO_BUFFER");
    assert!(
        resolve_idx < copy_idx,
        "RESOLVE_COUNTERS ({resolve_idx}) must precede ResolveQueryData copy ({copy_idx}); ops={blit_ops:?}"
    );
    let compute_ops = COMPUTE_SCATTER_OPS.with(|v| v.borrow().clone());
    assert!(
        compute_ops
            .iter()
            .any(|&(ty, idx, len)| ty == WMT_COMPUTE_COMMAND_SET_BYTES && idx == 2 && len == 16),
        "scatter compute pass must run for the flushed pending timestamp; ops={compute_ops:?}"
    );

    // Case 2: Merged render pass with a deferred `query_resolve_only` blit and a pending sample
    // queued directly in `commit.timestamps.pending_samples` (simulating an unconsumed pending sample
    // reaching `need_deferred_flush`).
    let rt0 = make_test_rt_view(72, 0x2000);
    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    let mut d0 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    r0.cmd_head.next = MemPtr::from_ptr((&raw mut d0).cast::<u8>());
    r0.cmd_tail = (&raw mut d0).cast::<WmtcmdBase>();

    let mut b_def = make_blit_encoder(1);
    b_def.base.query_resolve_only = true;
    b_def.has_query_resolve = true;
    b_def.reads[0] = res_ptr;
    b_def.read_count = 1;
    let mut def_copy = WmtcmdBlitCopyFromBufferToBuffer {
        r#type: WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0x7100,
        src_offset: 0,
        dst: 0x8100,
        dst_offset: 0,
        copy_length: 8,
    };
    b_def.cmd_head.next = MemPtr::from_ptr((&raw mut def_copy).cast::<u8>());
    b_def.cmd_tail = (&raw mut def_copy).cast::<WmtcmdBase>();

    let mut r1 = make_render_encoder(2, false);
    init_test_render_rt(&mut r1, &rt0);
    let mut d1 = d0;
    r1.cmd_head.next = MemPtr::from_ptr((&raw mut d1).cast::<u8>());
    r1.cmd_tail = (&raw mut d1).cast::<WmtcmdBase>();

    r0.base.next = &raw mut b_def.base;
    b_def.base.next = &raw mut r1.base;

    let mut merge_list = List::new_closed(ptr::null_mut());
    merge_list.submission.entry = &raw mut r0.base;
    merge_list.submission.encoder_count = 3;
    merge_list.submission.timestamps = true;

    queue
        .commit
        .lock()
        .expect("commit")
        .timestamps
        .pending_samples
        .push(EncoderSample {
            buffer: 0xF100,
            index: 0,
            values: None,
            value_slot: 0,
            // SAFETY: fake live `MTLBuffer` handle.
            results_obj: unsafe { Obj::adopt(0x7100) },
            results_gpu_address: 0x1000_0000,
            results_key: res_key,
        });

    BLIT_OPS.with(|v| v.borrow_mut().clear());
    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    RECORD_BLIT.with(|c| c.set(true));
    RECORD_SCATTER.with(|c| c.set(true));
    queue.execute(&[&merge_list]);
    RECORD_BLIT.with(|c| c.set(false));
    RECORD_SCATTER.with(|c| c.set(false));

    let blit_ops_def = BLIT_OPS.with(|v| v.borrow().clone());
    let resolve_idx_def = blit_ops_def
        .iter()
        .position(|&(_, ty, _)| ty == WMT_BLIT_COMMAND_RESOLVE_COUNTERS)
        .expect("deferred render resolve must emit RESOLVE_COUNTERS");
    let copy_idx_def = blit_ops_def
        .iter()
        .position(|&(_, ty, _)| ty == WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER)
        .expect("deferred render resolve must emit COPY_FROM_BUFFER_TO_BUFFER");
    assert!(
        resolve_idx_def < copy_idx_def,
        "RESOLVE_COUNTERS ({resolve_idx_def}) must precede deferred ResolveQueryData ({copy_idx_def}); ops={blit_ops_def:?}"
    );
    assert!(
        queue
            .commit
            .lock()
            .expect("commit")
            .timestamps
            .pending_samples
            .is_empty()
    );

    drop(merge_list);
    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn deferred_signals_piggyback_zero_cb_without_cpu_work_cascade() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    {
        let mut gate = PIGGYBACK_SIGNAL_GATE.0.lock().expect("gate");
        *gate = false;
    }
    PIGGYBACK_TRACKED_SHARED_HANDLE.store(0, Ordering::Release);
    PIGGYBACK_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE710));

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let qv = QueryValues::new(4);
    let mut blit = make_blit_encoder(0);
    blit.cmd_tail = (&raw mut blit.cmd_head).cast::<WmtcmdBase>();
    let mut dst = [0u64; 1];

    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut list = List::new_closed(dev);
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    list.submission.timestamps = true;
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    // SAFETY: fake non-zero `MTLCommandQueue` sentinel handle.
    let queue = Queue::new_with_timeline_for_test(
        dev,
        unsafe { Obj::adopt(PIGGYBACK_SIGNAL_QUEUE_SENTINEL) }.expect("queue"),
        true,
    );
    let fence = make_test_fence_object();
    let f_shared = fence.fence.current().shared.handle();
    PIGGYBACK_TRACKED_SHARED_HANDLE.store(f_shared, Ordering::Release);

    // 1. Execute CB #1 (`seq = 1`) with `owes_cpu = true` while gated behind `PIGGYBACK_SIGNAL_GATE`.
    queue.execute(&[&list]);
    assert_eq!(queue.pool.cpu_work.load(Ordering::Acquire), 1);
    assert_eq!(queue.commit.lock().expect("commit").last_committed_seq, 1);

    // 2. `Queue::signal(f, 1)` must commit 0 extra CBs, push `(1, f=1)` onto `pool.deferred_signals`,
    //    increment `f.cpu_pending` to 1, and NOT bump `pool.cpu_work` above 1!
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(queue.signal(&fence, 1), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "deferred_signals piggybacking must commit 0 extra CBs"
    );
    assert_eq!(
        queue.pool.cpu_work.load(Ordering::Acquire),
        1,
        "deferred_signals piggybacking must NOT bump cpu_work above 1"
    );
    assert_eq!(fence.fence.cpu_pending(), 1);
    {
        let deferred = queue.pool.deferred_signals.lock().expect("deferred");
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred[0].0, 1);
        assert_eq!(deferred[0].1.value, 1);
    }

    // 3. Open gate to retire CB #1: `waiting_thread_loop` drains `deferred_signals`, advances
    //    `f.shared` to 1, decrements `cpu_pending` to 0, and decrements `cpu_work` to 0.
    {
        let mut gate = PIGGYBACK_SIGNAL_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        PIGGYBACK_SIGNAL_GATE.1.notify_all();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while queue.pool.cpu_work.load(Ordering::Acquire) != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(queue.pool.cpu_work.load(Ordering::Acquire), 0);
    assert_eq!(fence.fence.cpu_pending(), 0);
    assert_eq!(fence.fence.completed_value(), 1);
    assert!(
        queue
            .pool
            .deferred_signals
            .lock()
            .expect("deferred")
            .is_empty()
    );
    assert!(queue.pool.retired_seq.load(Ordering::Acquire) >= 1);

    // 4. Next `Queue::signal` sees `cpu_work == 0` and takes the fast 0-CB timeline path.
    let fence2 = make_test_fence_object();
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(queue.signal(&fence2, 2), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "post-retire Queue::signal must take the fast 0-CB timeline path"
    );
    assert!(
        queue
            .pool
            .deferred_signals
            .lock()
            .expect("deferred")
            .is_empty()
    );

    PIGGYBACK_TRACKED_SHARED_HANDLE.store(0, Ordering::Release);
    PIGGYBACK_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(queue);
    drop(list);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_precise_post_join_non_join_encoders_wait_on_last_join_fence_in_parallel() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let r0_key = core::ptr::without_provenance::<c_void>(0x1111_CAFE);

    // E0 writes R0 -> Transition(R0: RT -> PIXEL_SRV).
    let mut e0 = make_render_encoder(0, false);
    e0.base.writes[0] = r0_key;
    e0.base.write_count = 1;
    let _f0 = order.order_precise(&e0.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: r0_key,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw.contains_key(&r0_key) || order.active_raw_frag.contains_key(&r0_key));

    // Present full join via `order(None, true, false)` (same path as `join_render`/`join_blit`),
    // clearing DAG maps and setting `last_join_fence = Some(F_join)`.
    let f_join = order.order(None, true, false);
    assert_eq!(order.last_join_fence.map(|f| f.fence), Some(f_join));
    assert!(order.last_writer.is_empty());
    assert!(order.active_raw.is_empty() && order.active_raw_frag.is_empty());

    // E1 reads R0 (`!full_join`): must wait on `F_join` (NOT empty `[]`!).
    let mut e1 = make_render_encoder(1, false);
    e1.dsv_read = r0_key;
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    assert_eq!(
        order.waits,
        vec![f_join],
        "E1 after Present full join must wait on F_join"
    );

    // E2 independent (`!full_join`): must ALSO wait on `F_join` (and NOT `E1`, preserving overlap).
    let e2 = make_blit_encoder(2);
    let _f2 = order.order_precise(&e2.base, &[], false, false, false);
    assert_eq!(
        order.waits,
        vec![f_join],
        "independent E2 after Present full join must wait on F_join, not E1"
    );
    assert!(
        !order.waits.contains(&f1),
        "E2 must still overlap in parallel with E1"
    );

    // Scatter blit after a full join waits on `F_join`; scatter compute after `f_sb` waits on `f_sb`
    // (transitively covering `F_join`), while scatter compute with NO_FENCE after a full join waits on `F_join`.
    let f_join2 = order.order(None, true, false);
    let f_sb = order.order_scatter_blit(&[], ptr::null());
    assert_eq!(order.waits, vec![f_join2]);
    let _f_sc = order.order_scatter_compute(f_sb, &[], ptr::null());
    assert_eq!(order.waits, vec![f_sb]);
    let f_join3 = order.order(None, true, false);
    let _f_sc2 = order.order_scatter_compute(NO_FENCE, &[], ptr::null());
    assert_eq!(order.waits, vec![f_join3]);
}

#[test]
fn order_precise_execute_boundary_arms_pending_full_join_while_preserving_intra_batch_overlap() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);
    queue.commit.lock().expect("commit").order.order_precise = true;

    let rt_0 = make_test_rt_view(70, 0x7100);
    let rt_a = make_test_rt_view(70, 0x7101);
    let rt_b = make_test_rt_view(70, 0x7102);
    let rt_c = make_test_rt_view(70, 0x7103);
    let rt_d = make_test_rt_view(70, 0x7104);
    let rt_e = make_test_rt_view(70, 0x7105);

    // Execute #1: initial `l1_0` followed by two independent non-join render passes `l1_a` and `l1_b`
    // (no shared keys) leaves two distinct fences `[f_a, f_b]` in `frontier_dag`.
    let mut l1_0 = make_render_encoder(0, false);
    init_test_render_rt(&mut l1_0, &rt_0);
    let mut l1_a = make_render_encoder(1, false);
    init_test_render_rt(&mut l1_a, &rt_a);
    let mut l1_b = make_render_encoder(2, false);
    init_test_render_rt(&mut l1_b, &rt_b);
    l1_0.base.next = &raw mut l1_a.base;
    l1_a.base.next = &raw mut l1_b.base;

    let mut list1 = List::new_closed(ptr::null_mut());
    list1.submission.entry = &raw mut l1_0.base;
    list1.submission.encoder_count = 3;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list1]);
    RECORD_FENCES.with(|c| c.set(false));

    assert!(
        !queue.commit.lock().expect("commit").order.pending_full_join,
        "execute under order_precise must advance execute boundary without forcing pending_full_join"
    );

    let ops1 = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops1.len(), 3);
    let f_l1_0 = ops1[0]
        .iter()
        .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("l1_0 update fence");
    let f_a = ops1[1]
        .iter()
        .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("l1_a update fence");
    let f_b = ops1[2]
        .iter()
        .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("l1_b update fence");
    assert_ne!(f_a, f_b);

    // Execute #2: `l2_0` (pure Render on distinct RTV) overlaps with Execute #1's pure Render
    // frontier (`f_a`, `f_b`) and only waits on `last_join_fence` (`f_l1_0`), while subsequent
    // independent `l2_1` and `l2_2` also overlap.
    let mut l2_0 = make_render_encoder(0, false);
    init_test_render_rt(&mut l2_0, &rt_c);
    let mut l2_1 = make_render_encoder(1, false);
    init_test_render_rt(&mut l2_1, &rt_d);
    let mut l2_2 = make_render_encoder(2, false);
    init_test_render_rt(&mut l2_2, &rt_e);
    l2_0.base.next = &raw mut l2_1.base;
    l2_1.base.next = &raw mut l2_2.base;

    let mut list2 = List::new_closed(ptr::null_mut());
    list2.submission.entry = &raw mut l2_0.base;
    list2.submission.encoder_count = 3;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list2]);
    RECORD_FENCES.with(|c| c.set(false));

    let ops2 = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(ops2.len(), 3);
    let waits_of = |ops: &[(u16, u64)]| -> Vec<u64> {
        ops.iter()
            .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
            .map(|&(_, f)| f)
            .collect()
    };
    let update_of = |ops: &[(u16, u64)]| -> u64 {
        ops.iter()
            .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
            .map(|&(_, f)| f)
            .expect("update fence")
    };

    let l2_0_waits = waits_of(&ops2[0]);
    assert!(
        l2_0_waits.contains(&f_l1_0) && !l2_0_waits.contains(&f_a) && !l2_0_waits.contains(&f_b),
        "pure Render l2_0 in Execute #2 must overlap with Execute #1 pure Render frontier [{f_a:#x}, {f_b:#x}]; waits={l2_0_waits:?}"
    );
    let f_l2_1 = update_of(&ops2[1]);
    let l2_1_waits = waits_of(&ops2[1]);
    let l2_2_waits = waits_of(&ops2[2]);
    assert_eq!(l2_1_waits, vec![f_l1_0]);
    assert_eq!(
        l2_2_waits,
        vec![f_l1_0],
        "independent l2_2 inside Execute #2 must overlap with l2_1 ({f_l2_1:#x}); waits={l2_2_waits:?}"
    );
    assert!(!l2_2_waits.contains(&f_l2_1));

    drop(list2);
    drop(list1);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_precise_bug5_mid_encoder_barriers_raw_and_post_commit_uav_to_srv() {
    use winemetal_sys::wire::{WMT_COMPUTE_COMMAND_DISPATCH, WMTSize, WmtcmdComputeDispatch};

    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind, ComputeEncoderData},
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);
    queue.commit.lock().expect("commit").order.order_precise = true;

    let rt0 = make_test_rt_view(70, 0x7200);
    let rt1 = make_test_rt_view(70, 0x7201);
    let key_t = rt0.descriptor_ptr();
    let key_u = core::ptr::without_provenance::<c_void>(0x5555_0001);

    // Render0 (writes T): barriers = 0, barriers_last = 0.
    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    r0.base.writes[0] = key_t;
    r0.base.write_count = 1;

    // Compute (opened with barriers = 0, contains mid-encoder barriers #1 and #2 -> barriers_last = 2).
    let mut dispatch = WmtcmdComputeDispatch {
        r#type: WMT_COMPUTE_COMMAND_DISPATCH,
        reserved: [0; 3],
        next: MemPtr::NULL,
        size: WMTSize {
            width: 1,
            height: 1,
            depth: 1,
        },
    };
    let mut c_base = EncoderData::new(EncoderType::Compute, 1);
    c_base.position = 1;
    c_base.writes_unknown = false;
    c_base.barriers = 0;
    c_base.barriers_last = 2;
    let mut c0 = ComputeEncoderData {
        base: c_base,
        cmd_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut dispatch).cast::<u8>()),
        },
        cmd_tail: (&raw mut dispatch).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };

    // Render2 (reads U after Compute's mid-encoder UAV->PIXEL_SRV barrier #2).
    let mut r2 = make_render_encoder(2, false);
    init_test_render_rt(&mut r2, &rt1);
    r2.base.barriers = 2;
    r2.base.barriers_last = 2;

    r0.base.next = &raw mut c0.base;
    c0.base.next = &raw mut r2.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 3;
    list.submission.barrier_count = 2;
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_t,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_u,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let r_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    let c_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(r_ops.len(), 2);
    assert_eq!(c_ops.len(), 1);

    let render_fence = r_ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("Render0 update fence");
    let compute_fence = c_ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, f)| f)
        .expect("Compute update fence");
    let c0_waits: Vec<u64> = c_ops[0]
        .iter()
        .filter(|&&(t, _)| t == WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();
    let r2_waits: Vec<u64> = r_ops[1]
        .iter()
        .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, f)| f)
        .collect();

    assert!(
        c0_waits.contains(&render_fence),
        "Compute with mid-encoder RT->NON_PIXEL_SRV barrier must wait on Render0 ({render_fence:#x}); waits={c0_waits:?}"
    );
    assert!(
        r2_waits.contains(&compute_fence),
        "Render2 after Compute's mid-encoder UAV->PIXEL_SRV barrier must wait on Compute ({compute_fence:#x}); waits={r2_waits:?}"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_precise_bug6_mid_encoder_and_merged_srv_to_rt_non_pruning_pre_pass() {
    use winemetal_sys::wire::{WMT_COMPUTE_COMMAND_DISPATCH, WMTSize, WmtcmdComputeDispatch};

    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind, ComputeEncoderData},
    };

    // Part A: Mid-encoder SRV -> RT (all_subresources = true) inside Compute must NOT prune
    // active_raw[A] before Compute is ordered, and MUST prune active_raw[A] after Compute commits.
    {
        let mut dev = Device::new_dummy();
        // SAFETY: fake non-zero `MTLDevice` handle.
        dev.mtl = unsafe { Obj::adopt(0x1001) };
        let dev = Box::into_raw(dev);

        let queue = Queue::new_for_test(dev);
        seed_test_fences(&queue);
        queue.commit.lock().expect("commit").order.order_precise = true;

        let rt_a = make_test_rt_view(70, 0x7300);
        let key_a = rt_a.descriptor_ptr();

        let mut r0 = make_render_encoder(0, false);
        init_test_render_rt(&mut r0, &rt_a);
        r0.base.writes[0] = key_a;
        r0.base.write_count = 1;

        let mut dispatch = WmtcmdComputeDispatch {
            r#type: WMT_COMPUTE_COMMAND_DISPATCH,
            reserved: [0; 3],
            next: MemPtr::NULL,
            size: WMTSize {
                width: 1,
                height: 1,
                depth: 1,
            },
        };
        let mut c_base = EncoderData::new(EncoderType::Compute, 1);
        c_base.position = 1;
        c_base.writes_unknown = false;
        c_base.barriers = 1;
        c_base.barriers_last = 2;
        let mut c1 = ComputeEncoderData {
            base: c_base,
            cmd_head: WmtcmdComputeNop {
                r#type: 0,
                reserved: [0; 3],
                next: MemPtr::from_ptr((&raw mut dispatch).cast::<u8>()),
            },
            cmd_tail: (&raw mut dispatch).cast::<WmtcmdBase>(),
            emitted_barrier_scopes: 0xFF,
            last_barrier_cmd: ptr::null_mut(),
        };
        r0.base.next = &raw mut c1.base;

        let mut list = List::new_closed(ptr::null_mut());
        list.submission.entry = &raw mut r0.base;
        list.submission.encoder_count = 2;
        list.submission.barrier_count = 2;
        list.submission.barrier_events.push(BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key: key_a,
                before: D3D12_RESOURCE_STATE_RENDER_TARGET,
                after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });
        list.submission.barrier_events.push(BarrierEvent {
            barrier_id: 2,
            kind: BarrierEventKind::Transition {
                key: key_a,
                before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                after: D3D12_RESOURCE_STATE_RENDER_TARGET,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });

        RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
        COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
        RECORD_FENCES.with(|c| c.set(true));
        queue.execute(&[&list]);
        RECORD_FENCES.with(|c| c.set(false));

        let r_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
        let c_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
        let f_r0 = r_ops[0]
            .iter()
            .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
            .map(|&(_, f)| f)
            .expect("Render0 update fence");
        let c1_waits: Vec<u64> = c_ops[0]
            .iter()
            .filter(|&&(t, _)| t == WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE)
            .map(|&(_, f)| f)
            .collect();
        assert!(
            c1_waits.contains(&f_r0),
            "Compute with mid-encoder SRV->RT barrier must STILL wait on Render0 ({f_r0:#x}); waits={c1_waits:?}"
        );
        assert!(
            !queue
                .commit
                .lock()
                .expect("commit")
                .order
                .active_raw
                .contains_key(&key_a),
            "mid-encoder SRV->RT replay after Compute must prune active_raw[A]"
        );

        drop(list);
        drop(queue);
        // SAFETY: `dev` was allocated via `Box::into_raw`.
        drop(unsafe { Box::from_raw(dev) });
    }

    // Part B: Merged R1 + R2 with intermediate SRV -> RT (all_subresources = true) between R1 and R2.
    {
        let mut dev = Device::new_dummy();
        // SAFETY: fake non-zero `MTLDevice` handle.
        dev.mtl = unsafe { Obj::adopt(0x1001) };
        let dev = Box::into_raw(dev);

        let queue = Queue::new_for_test(dev);
        seed_test_fences(&queue);
        queue.commit.lock().expect("commit").order.order_precise = true;

        let rt_a = make_test_rt_view(70, 0x7310);
        let rt_b = make_test_rt_view(70, 0x7311);
        let key_a = rt_a.descriptor_ptr();

        let mut r0 = make_render_encoder(0, false);
        init_test_render_rt(&mut r0, &rt_a);
        r0.base.writes[0] = key_a;
        r0.base.write_count = 1;

        let mut r1 = make_render_encoder(1, false);
        init_test_render_rt(&mut r1, &rt_b);
        r1.base.barriers = 1;
        r1.base.barriers_last = 1;

        let mut r2 = make_render_encoder(2, false);
        init_test_render_rt(&mut r2, &rt_b);
        r2.base.barriers = 2;
        r2.base.barriers_last = 2;

        r0.base.next = &raw mut r1.base;
        r1.base.next = &raw mut r2.base;

        let mut list = List::new_closed(ptr::null_mut());
        list.submission.entry = &raw mut r0.base;
        list.submission.encoder_count = 3;
        list.submission.barrier_count = 2;
        list.submission.barrier_transitions.push((
            2,
            key_a,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        ));
        list.submission.barrier_events.push(BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key: key_a,
                before: D3D12_RESOURCE_STATE_RENDER_TARGET,
                after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });
        list.submission.barrier_events.push(BarrierEvent {
            barrier_id: 2,
            kind: BarrierEventKind::Transition {
                key: key_a,
                before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                after: D3D12_RESOURCE_STATE_RENDER_TARGET,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });

        RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
        RECORD_FENCES.with(|c| c.set(true));
        queue.execute(&[&list]);
        RECORD_FENCES.with(|c| c.set(false));

        let r_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
        assert_eq!(r_ops.len(), 2, "R0 followed by merged R1+R2");
        let f_r0 = r_ops[0]
            .iter()
            .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
            .map(|&(_, f)| f)
            .expect("R0 update fence");
        let merged_waits: Vec<u64> = r_ops[1]
            .iter()
            .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
            .map(|&(_, f)| f)
            .collect();
        assert!(
            merged_waits.contains(&f_r0),
            "merged R1+R2 across SRV->RT must STILL wait on R0 ({f_r0:#x}); waits={merged_waits:?}"
        );
        assert!(
            !queue
                .commit
                .lock()
                .expect("commit")
                .order
                .active_raw
                .contains_key(&key_a),
            "replaying merged SRV->RT after R1+R2 must prune active_raw[A]"
        );

        drop(list);
        drop(queue);
        // SAFETY: `dev` was allocated via `Box::into_raw`.
        drop(unsafe { Box::from_raw(dev) });
    }
}

#[test]
fn order_precise_bug7_common_to_read_with_compute_and_blit_to_srv_to_uav() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    // 1. COMMON -> SRV when last_writer holds stale Render while parallel Compute is live in frontier_dag.
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let key_x = core::ptr::without_provenance::<c_void>(0x8888_0001);
    let key_t = core::ptr::without_provenance::<c_void>(0x9999_0001);

    let init0 = make_blit_encoder(0);
    let _ = order.order_precise(&init0.base, &[], true, false, false);

    let mut r0 = make_render_encoder(1, false);
    r0.base.writes[0] = key_x;
    r0.base.write_count = 1;
    let render_fence = order.order_precise(&r0.base, &[], false, false, false);

    let mut c0 = EncoderData::new(EncoderType::Compute, 2);
    c0.position = 2;
    c0.writes_unknown = false;
    let compute_fence = order.order_precise(&c0, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_x,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order
            .active_uav_raw_frag
            .iter()
            .any(|fr| fr.fence == compute_fence),
        "COMMON -> PIXEL_SHADER_RESOURCE must collect live Compute into active_uav_raw_frag even when stale last_writer exists"
    );

    let r1 = make_render_encoder(2, false);
    let _ = order.order_precise(&r1.base, &[], false, false, false);
    assert!(
        order.waits.contains(&render_fence) && order.waits.contains(&compute_fence),
        "Render reading after COMMON->SRV must wait on both stale writer ({render_fence}) and live Compute ({compute_fence}); waits={:?}",
        order.waits
    );

    // 2. Blit(T) -> Transition(COPY_DEST -> SRV) -> Transition(SRV -> UAV, all_subresources) -> Compute.
    let mut order2 = OrderState::new(false);
    seed_order_handles(&mut order2);

    let init = make_blit_encoder(0);
    let _ = order2.order_precise(&init.base, &[], true, false, false);

    let mut b0 = make_blit_encoder(1);
    b0.base.writes[0] = key_t;
    b0.base.write_count = 1;
    let blit_fence = order2.order_precise(&b0.base, &[], false, false, false);

    order2.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_t,
            before: D3D12_RESOURCE_STATE_COPY_DEST,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    order2.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_t,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    // Bindless Compute (key_t not in c1.writes) must still wait on Blit blit_fence via active_uav_war!
    let mut c1 = EncoderData::new(EncoderType::Compute, 2);
    c1.position = 2;
    c1.writes_unknown = false;
    let _ = order2.order_precise(&c1, &[], false, false, false);
    assert!(
        order2.waits.contains(&blit_fence),
        "Compute after Blit -> COPY_DEST->SRV -> SRV->UAV must wait on Blit ({blit_fence}); waits={:?}",
        order2.waits
    );
}

#[test]
fn fix_a_signal_timeline_owes_queue_uses_gpu_safe_alias_and_falls_back_on_cpu_or_custom() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    struct GateGuard;
    impl Drop for GateGuard {
        fn drop(&mut self) {
            BLOCKED_WAIT_SHARED_EVENT.store(0, Ordering::Release);
            FIX_A_TRACKED_SHARED_HANDLE.store(0, Ordering::Release);
            FIX_A_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
            FIX_A_TRANS_SHARED_HANDLE.store(0, Ordering::Release);
            FIX_A_TRANS_SHARED_VALUE.store(0, Ordering::Release);
            {
                let mut wgate = BLOCKED_WAIT_GATE
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *wgate = true;
            }
            BLOCKED_WAIT_GATE.1.notify_all();
            {
                let mut gate = FIX_A_GATE
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *gate = true;
            }
            FIX_A_GATE.1.notify_all();
        }
    }

    let _blocked_wait_lock = BLOCKED_WAIT_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    {
        let mut gate = FIX_A_GATE.0.lock().expect("gate");
        *gate = false;
    }
    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    DEFER_NOTIFY.with(|c| c.set(true));
    DEFERRED_NOTIFIES.with(|v| v.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE810));

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    // 1. `owes_queue == true` (`!hold`, gated behind FIX_A_GATE): `q_a.signal` defers
    //    `shared` to `deferred_signals` AND records a `gpu_safe = true` timeline alias so `q_b.wait`
    //    waits directly on `(qa_timeline, 1)` with zero CPU stall!
    let q_a = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake sentinel `MTLCommandQueue` handle.
        unsafe { Obj::adopt(FIX_A_QUEUE_SENTINEL) }.expect("qa"),
        true,
    );
    let q_b = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6102) }.expect("qb"),
        true,
    );
    let q_c = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6103) }.expect("qc"),
        false,
    );
    let _gate_guard = GateGuard;
    let first_timeline = q_a.timeline.as_ref().expect("qa tl").handle();
    let second_timeline = q_b.timeline.as_ref().expect("qb tl").handle();

    let qv = QueryValues::new(4);
    let mut blit = make_blit_encoder(0);
    blit.cmd_tail = (&raw mut blit.cmd_head).cast::<WmtcmdBase>();
    let mut dst = [0u64; 1];
    // SAFETY: `dev` is live; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut ts_list = List::new_closed(dev);
    ts_list.submission.entry = &raw mut blit.base;
    ts_list.submission.encoder_count = 1;
    ts_list.submission.timestamps = true;
    ts_list
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0xF100,
            start: 0,
            count: 1,
            dst: dst.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&qv)),
            values_base: 0,
        });

    let mut plain_blit = make_blit_encoder(0);
    plain_blit.cmd_tail = (&raw mut plain_blit.cmd_head).cast::<WmtcmdBase>();
    let mut plain_list = List::new_closed(ptr::null_mut());
    plain_list.submission.entry = &raw mut plain_blit.base;
    plain_list.submission.encoder_count = 1;

    // 1. Two-track `gpu_safe` + `cpu_deferred` for READBACK resolves (`cpu_work > 0`, `!hold`):
    //    `q_a.signal` defers `shared` to `deferred_signals` AND records a `gpu_safe = true,
    //    cpu_deferred = true` timeline alias so `q_b.wait` waits on `q_a`'s GPU timeline
    //    (`blocked_on_cpu_event.is_none()`) while queuing `(f_gpu_shared, 1)` in
    //    `pending_cpu_waits` so a subsequent `q_b.signal(&f_trans, 1)` holds consumer CPU
    //    visibility until `q_a` finishes its READBACK resolve!
    q_a.execute(&[&ts_list]);
    let t_res = q_a.commit.lock().expect("commit").timeline_value;
    assert_eq!(q_a.pool.cpu_work.load(Ordering::Acquire), 1);

    let f_gpu = make_test_fence_object();
    let f_gpu_shared = f_gpu.fence.current().shared.handle();
    FIX_A_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
    FIX_A_TRACKED_SHARED_HANDLE.store(f_gpu_shared, Ordering::Release);
    assert_eq!(q_a.signal(&f_gpu, 1), crate::com::S_OK);
    assert_eq!(f_gpu.fence.cpu_pending(), 1);
    assert_eq!(q_a.wait(&f_gpu, 1), crate::com::S_OK);
    assert!(q_a.commit.lock().expect("commit").pending_waits.is_empty());

    assert_eq!(q_b.wait(&f_gpu, 1), crate::com::S_OK);
    assert_eq!(
        q_b.commit
            .lock()
            .expect("commit")
            .pending_waits
            .iter()
            .map(|(tl, t)| (tl.handle(), *t))
            .collect::<Vec<_>>(),
        vec![(first_timeline, t_res)],
        "READBACK resolve on q_a must still let cross-queue q_b.wait use q_a's GPU timeline"
    );
    assert!(
        q_b.commit
            .lock()
            .expect("commit")
            .blocked_on_cpu_event
            .is_none(),
        "gpu_safe timeline wait on READBACK resolve must not poison blocked_on_cpu_event"
    );
    assert_eq!(
        q_b.commit
            .lock()
            .expect("commit")
            .pending_cpu_waits
            .iter()
            .map(|(obj, val)| (obj.handle(), *val))
            .collect::<Vec<_>>(),
        vec![(f_gpu_shared, 1)],
        "cpu_deferred alias must queue producer shared event in pending_cpu_waits"
    );

    {
        let mut wgate = BLOCKED_WAIT_GATE.0.lock().expect("wait gate");
        *wgate = false;
    }
    BLOCKED_WAIT_SHARED_EVENT.store(f_gpu_shared, Ordering::Release);
    let f_trans = make_test_fence_object();
    FIX_A_TRANS_SHARED_VALUE.store(0, Ordering::Release);
    FIX_A_TRANS_SHARED_HANDLE.store(f_trans.fence.current().shared.handle(), Ordering::Release);
    assert_eq!(q_b.signal(&f_trans, 1), crate::com::S_OK);
    assert!(
        q_b.commit
            .lock()
            .expect("commit")
            .pending_cpu_waits
            .is_empty(),
        "q_b.signal must drain pending_cpu_waits into inflight.waits"
    );
    assert!(
        q_b.pool.has_pending_cpu_deferrals(),
        "pending_cpu_waits must keep q_b.pool.has_pending_cpu_deferrals() true until retired"
    );
    let trans_alias = f_trans
        .fence
        .current()
        .lookup_timeline_alias(1)
        .expect("transitive timeline alias");
    assert_eq!(
        (trans_alias.0.handle(), trans_alias.2, trans_alias.3),
        (second_timeline, true, true),
        "consumer queue signal must remain gpu_safe=true and propagate cpu_deferred=true"
    );
    assert_eq!(
        f_gpu.fence.completed_value(),
        0,
        "q_a's fence must stay unsignaled while q_a READBACK resolve is pending"
    );
    assert_eq!(
        f_trans.fence.completed_value(),
        0,
        "q_b's transitive fence must wait behind pending_cpu_waits before advancing shared"
    );

    // Open gates so q_a retires its READBACK resolve and q_b's wait on f_gpu_shared completes.
    {
        let mut gate = FIX_A_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        FIX_A_GATE.1.notify_all();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while q_a.pool.cpu_work.load(Ordering::Acquire) != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(q_a.pool.cpu_work.load(Ordering::Acquire), 0);
    assert_eq!(f_gpu.fence.completed_value(), 1);
    {
        let mut wgate = BLOCKED_WAIT_GATE.0.lock().expect("wait gate");
        *wgate = true;
        drop(wgate);
        BLOCKED_WAIT_GATE.1.notify_all();
    }
    let deadline_b = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while q_b.pool.has_pending_cpu_deferrals() && std::time::Instant::now() < deadline_b {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!q_b.pool.has_pending_cpu_deferrals());
    assert_eq!(f_trans.fence.completed_value(), 1);
    BLOCKED_WAIT_SHARED_EVENT.store(0, Ordering::Release);

    // `q_b` (`has_pending_cpu_deferrals() == false`) signaling a fence with `cpu_pending() != 0`
    // while `retired_seq == last_committed_seq` still falls back conservatively.
    let f_pending = make_test_fence_object();
    f_pending.fence.add_cpu_pending();
    let seq_before = q_b.commit.lock().expect("commit").last_committed_seq;
    assert_eq!(q_b.signal(&f_pending, 2), crate::com::S_OK);
    assert!(
        q_b.commit.lock().expect("commit").last_committed_seq > seq_before,
        "q_b signaling a fence with cpu_pending() != 0 must take conservative CB fallback"
    );
    assert_eq!(f_pending.fence.completed_value(), 0);
    f_pending.fence.finish_cpu_pending();

    // `owes_queue == false` (plain work, no pending CPU resolves): `q_a.signal` sets `gpu_safe = true`
    // so cross-queue `q_b.wait` waits directly on `(first_timeline, t)` with zero CPU stall.
    q_a.execute(&[&plain_list]);
    let t_fast = q_a.commit.lock().expect("commit").timeline_value;
    let f_fast = make_test_fence_object();
    assert_eq!(q_a.signal(&f_fast, 1), crate::com::S_OK);
    assert_eq!(q_b.wait(&f_fast, 1), crate::com::S_OK);
    assert_eq!(
        q_b.commit
            .lock()
            .expect("commit")
            .pending_waits
            .iter()
            .map(|(tl, t)| (tl.handle(), *t))
            .collect::<Vec<_>>(),
        vec![(first_timeline, t_fast)],
        "owes_queue == false must let q_b wait directly on first_timeline"
    );
    assert!(
        q_b.commit
            .lock()
            .expect("commit")
            .blocked_on_cpu_event
            .is_none()
    );
    q_b.commit.lock().expect("commit").pending_waits.clear();

    // 2. `custom_resolves != 0` (`FenceCustom` pattern, `hold == true`): must NOT record a `gpu_safe`
    //    timeline alias, forcing `q_b` to wait on `generation.shared`!
    {
        let mut gate = FIX_A_GATE.0.lock().expect("gate");
        *gate = false;
    }
    ts_list.submission.custom_resolves = true;
    q_a.execute(&[&ts_list]);
    let f_custom = make_test_fence_object();
    let f_custom_shared = f_custom.fence.current().shared.handle();
    assert_eq!(q_a.signal(&f_custom, 1), crate::com::S_OK);
    assert_eq!(q_b.wait(&f_custom, 1), crate::com::S_OK);
    assert_eq!(
        q_b.commit
            .lock()
            .expect("commit")
            .pending_waits
            .iter()
            .map(|(tl, t)| (tl.handle(), *t))
            .collect::<Vec<_>>(),
        vec![(f_custom_shared, 1)],
        "custom_resolves != 0 (hold) must fall back to generation.shared"
    );
    q_b.commit.lock().expect("commit").pending_waits.clear();
    q_b.commit.lock().expect("commit").blocked_on_cpu_event = None;

    {
        let mut gate = FIX_A_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        FIX_A_GATE.1.notify_all();
    }
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while q_a.pool.cpu_work.load(Ordering::Acquire) != 0 && std::time::Instant::now() < deadline2 {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(q_a.pool.cpu_work.load(Ordering::Acquire), 0);

    // 3. Transitive `blocked_on_cpu_event` propagation (`FenceCpuLate` pattern):
    //    `q_b` waits on unsignaled CPU fence `cpu_gate` -> `q_b.execute` -> `q_b.signal(&f_chain, 1)`
    //    records `gpu_safe = false` -> `q_c.wait(&f_chain, 1)` falls back to `f_chain.shared` AND
    //    sets `q_c.blocked_on_cpu_event` -> `q_c.execute` -> `q_c.signal(&f_chain2, 1)` ALSO sets
    //    `gpu_safe = false`! Once `cpu_gate` is signaled, `q_b.signal` clears `blocked_on_cpu_event`
    //    and resumes `gpu_safe = true`.
    let cpu_gate = make_test_fence_object();
    assert_eq!(q_b.wait(&cpu_gate, 1), crate::com::S_OK);
    q_b.execute(&[&plain_list]);
    let f_chain = make_test_fence_object();
    let f_chain_shared = f_chain.fence.current().shared.handle();
    assert_eq!(q_b.signal(&f_chain, 1), crate::com::S_OK);

    assert_eq!(q_c.wait(&f_chain, 1), crate::com::S_OK);
    assert_eq!(
        q_c.commit
            .lock()
            .expect("commit")
            .pending_waits
            .iter()
            .map(|(tl, t)| (tl.handle(), *t))
            .collect::<Vec<_>>(),
        vec![(f_chain_shared, 1)],
        "cross-queue wait on CPU-gated queue must fall back to generation.shared"
    );
    assert!(
        q_c.commit
            .lock()
            .expect("commit")
            .blocked_on_cpu_event
            .is_some()
    );
    q_c.execute(&[&plain_list]);
    let f_chain2 = make_test_fence_object();
    assert_eq!(q_c.signal(&f_chain2, 1), crate::com::S_OK);
    let alias2 = f_chain2
        .fence
        .current()
        .lookup_timeline_alias(1)
        .expect("f_chain2 alias");
    assert!(
        !alias2.2,
        "blocked_on_cpu_event must propagate gpu_safe=false transitively to q_c"
    );

    // Signaling `cpu_gate` clears `q_b.blocked_on_cpu_event` on next `q_b.signal`, restoring `gpu_safe = true`.
    cpu_gate.fence.signal(1);
    q_b.execute(&[&plain_list]);
    let f_resumed = make_test_fence_object();
    assert_eq!(q_b.signal(&f_resumed, 1), crate::com::S_OK);
    assert!(
        q_b.commit
            .lock()
            .expect("commit")
            .blocked_on_cpu_event
            .is_none()
    );
    let resumed_alias = f_resumed
        .fence
        .current()
        .lookup_timeline_alias(1)
        .expect("resumed alias");
    assert_eq!(
        (resumed_alias.0.handle(), resumed_alias.2),
        (second_timeline, true)
    );

    // Drain deferred notifies so TimelineNotifyCtx drops cleanly.
    for (_, _, cb, ctx_addr) in
        DEFERRED_NOTIFIES.with(|v| v.borrow_mut().drain(..).collect::<Vec<_>>())
    {
        cb(core::ptr::with_exposed_provenance_mut(ctx_addr));
    }

    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    DEFER_NOTIFY.with(|c| c.set(false));
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(plain_list);
    drop(q_c);
    drop(q_b);
    drop(q_a);
    drop(ts_list);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn fix_b_order_precise_early_vertex_fence_suppress_early_and_512bit_transitive_reduction() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let k_rt0 = core::ptr::without_provenance::<c_void>(0x1010_0001);
    let k1 = core::ptr::without_provenance::<c_void>(0x1010_0002);
    let k2 = core::ptr::without_provenance::<c_void>(0x1010_0003);

    let mut draw_cmd = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };

    // 1. `full_join` Render pass with draws + `allow_early == true` + `!has_uav` allocates `early`,
    //    sets `last_join_fence = Some(early)`, while `frontier_dag` and `last_writer` hold `main_fence`.
    let mut r_join = make_render_encoder(0, true);
    r_join.cmd_head.next = MemPtr::from_ptr((&raw mut draw_cmd).cast::<u8>());
    r_join.cmd_tail = (&raw mut draw_cmd).cast::<WmtcmdBase>();
    r_join.base.writes[0] = k_rt0;
    r_join.base.write_count = 1;
    let main_fence = order.order_precise(&r_join.base, &[], false, false, true);
    let early_fence = order.early;
    assert_ne!(early_fence, NO_FENCE);
    assert_ne!(early_fence, main_fence);
    assert_eq!(order.last_join_fence.map(|f| f.fence), Some(early_fence));
    assert_eq!(order.frontier_dag[0].fence, main_fence);
    assert_eq!(
        order.last_writer.get(&k_rt0).map(|f| f.fence),
        Some(main_fence)
    );

    // Independent pass waits ONLY on `early_fence` (vertex-stage overlap!).
    let b_indep = make_blit_encoder(1);
    let f_indep = order.order_precise(&b_indep.base, &[], false, false, false);
    assert_eq!(order.waits, vec![early_fence]);

    // Consumer reading `k_rt0` waits on `main_fence` (`FRAGMENT` stage), NOT `early_fence`.
    let mut b_raw = make_blit_encoder(2);
    b_raw.reads[0] = k_rt0;
    b_raw.read_count = 1;
    let _f_raw = order.order_precise(&b_raw.base, &[], false, false, false);
    assert_eq!(order.waits, vec![main_fence]);

    // 2. `suppress_early(main_fence)` restores `last_join_fence` from `early` to `main_fence`.
    order.pending_full_join = true;
    let mut r_sup = make_render_encoder(3, true);
    r_sup.cmd_head.next = MemPtr::from_ptr((&raw mut draw_cmd).cast::<u8>());
    r_sup.cmd_tail = (&raw mut draw_cmd).cast::<WmtcmdBase>();
    let main2 = order.order_precise(&r_sup.base, &[], false, false, true);
    assert_ne!(order.early, NO_FENCE);
    order.suppress_early(main2);
    assert_eq!(order.early, NO_FENCE);
    assert_eq!(order.last_join_fence.map(|f| f.fence), Some(main2));

    // 3. Exact 512-bit transitive reduction: `E0` (join) -> `E1` (writes k1) -> `E2` (reads k1, writes k2)
    //    -> `E3` (reads k1 AND k2) drops redundant ancestor `E1` (and `last_join_fence`) and waits ONLY on `[E2]`.
    let e0 = make_blit_encoder(4);
    let _f0 = order.order_precise(&e0.base, &[], true, false, false);

    let mut e1 = make_blit_encoder(5);
    e1.base.writes[0] = k1;
    e1.base.write_count = 1;
    let f1 = order.order_precise(&e1.base, &[], false, false, false);

    let mut e2 = make_blit_encoder(6);
    e2.reads[0] = k1;
    e2.read_count = 1;
    e2.base.writes[0] = k2;
    e2.base.write_count = 1;
    let f2 = order.order_precise(&e2.base, &[], false, false, false);
    assert_eq!(order.waits, vec![f1]);

    let mut e3 = make_blit_encoder(7);
    e3.reads[0] = k1;
    e3.reads[1] = k2;
    e3.read_count = 2;
    let _f3 = order.order_precise(&e3.base, &[], false, false, false);
    assert_eq!(
        order.waits,
        vec![f2],
        "transitive reduction must drop redundant ancestor {f1} and keep only {f2}; waits={:?}",
        order.waits
    );
    let _ = f_indep;
}

#[test]
fn fix_c_folded_timestamp_blit_with_legacy_join_does_not_force_full_join_under_order_precise() {
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);
    {
        let mut commit = queue.commit.lock().expect("commit");
        commit.order.order_precise = true;
        commit.merge.merge = true;
    }

    let rt0 = make_test_rt_view(70, 0x7400);
    let rt1 = make_test_rt_view(70, 0x7401);
    let rt2 = make_test_rt_view(70, 0x7402);

    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    let mut draw0 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    r0.cmd_head.next = MemPtr::from_ptr((&raw mut draw0).cast::<u8>());
    r0.cmd_tail = (&raw mut draw0).cast::<WmtcmdBase>();

    // Folded `timestamp_only` blit with legacy `join = true`!
    let mut ts_blit = make_blit_encoder(1);
    ts_blit.base.timestamp_only = true;
    ts_blit.base.join = true;
    ts_blit.base.num_samples = 1;
    ts_blit.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    };

    let mut r1 = make_render_encoder(2, false);
    init_test_render_rt(&mut r1, &rt1);
    let mut draw1 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    r1.cmd_head.next = MemPtr::from_ptr((&raw mut draw1).cast::<u8>());
    r1.cmd_tail = (&raw mut draw1).cast::<WmtcmdBase>();
    let mut r2 = make_render_encoder(3, false);
    init_test_render_rt(&mut r2, &rt2);
    let mut draw2 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    r2.cmd_head.next = MemPtr::from_ptr((&raw mut draw2).cast::<u8>());
    r2.cmd_tail = (&raw mut draw2).cast::<WmtcmdBase>();

    r0.base.next = &raw mut ts_blit.base;
    ts_blit.base.next = &raw mut r1.base;
    r1.base.next = &raw mut r2.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 4;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let r_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(
        r_ops.len(),
        3,
        "r0, r1, r2 must encode 3 separate render passes"
    );
    let waits_of = |ops: &[(u16, u64)]| -> Vec<u64> {
        ops.iter()
            .filter(|&&(t, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
            .map(|&(_, f)| f)
            .collect()
    };
    let update_of = |ops: &[(u16, u64)]| -> u64 {
        ops.iter()
            .find(|&&(t, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
            .map(|&(_, f)| f)
            .expect("update fence")
    };

    let f_r1 = update_of(&r_ops[1]);
    let r1_waits = waits_of(&r_ops[1]);
    let r2_waits = waits_of(&r_ops[2]);
    assert_eq!(
        r1_waits, r2_waits,
        "r1 and r2 must wait on the same r0 join fence without bogus full_join from ts_blit.join"
    );
    assert!(
        !r2_waits.contains(&f_r1),
        "r2 must overlap in parallel with r1 ({f_r1:#x}); waits={r2_waits:?}"
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn legacy_order_uses_128_fence_wrap_and_skips_dag_maps() {
    let mut order = OrderState::new(false);
    order.order_precise = false;
    assert!(!order.order_precise);
    assert_eq!(
        order.fence_wrap_count(),
        u16::try_from(super::order::LEGACY_FENCE_COUNT).expect("128 fits u16")
    );
    let mut r = make_render_encoder(0, true);
    for i in 0..130u32 {
        r.base.position = i;
        r.base.join = i == 0;
        let fence = order.order(Some(&r.base), false, true);
        assert!(fence < 128, "legacy fence must wrap at 128; got {fence}");
    }
    assert!(
        order.last_writer.is_empty(),
        "legacy !order_precise must skip record_legacy_dag_sync"
    );
}

#[test]
fn cross_queue_qv_resolve_waits_for_gpu_fence_signal_queue_retirement() {
    use std::{sync::Arc, thread, time::Duration};

    use dxmt_core::fence::Fence;
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::{encoder::TimestampResolve, fence::FenceObject, query_heap::QueryValues};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    // Queue A records a submission (`last_committed_seq = 1`) and waits in its completion thread
    // before retiring `retired_seq = 1` and writing `qv[0]`.
    let queue_a = Queue::new_for_test(dev);
    {
        let mut commit_a = dxmt_util::sync::lock(&queue_a.commit);
        commit_a.last_committed_seq = 1;
    }
    // Reset `retired_seq` to `0` so Queue A's seq 1 is still in-flight on CPU!
    queue_a
        .pool
        .retired_seq
        .store(0, std::sync::atomic::Ordering::Release);

    // SAFETY: fake non-zero handles.
    let mtl_dev = unsafe { Obj::adopt(0x1001) }.expect("non-zero");
    // SAFETY: fake non-zero handles.
    let helper_q = unsafe { Obj::adopt(0x1002) }.expect("non-zero");
    let fence_obj = FenceObject {
        // SAFETY: `LIST_VTBL` is static and larger than `ID3D12Fence1Vtbl`.
        vtbl: unsafe { &*(&raw const crate::list::LIST_VTBL).cast() },
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        fence: Fence::new(&mtl_dev, &helper_q),
        flags: 0,
        queue_signals: Arc::new(std::sync::Mutex::new(Vec::new())),
        pending_present_flushes: std::sync::Mutex::new(Vec::new()),
    };
    assert_eq!(queue_a.signal(&fence_obj, 5), crate::com::S_OK);
    // Reset `retired_seq` to `0` after `signal` (since `new_for_test` has no wait_thread) so
    // Queue A's seq 1 simulates an in-flight GPU submission not yet retired on CPU!
    queue_a
        .pool
        .retired_seq
        .store(0, std::sync::atomic::Ordering::Release);
    // Simulate GPU having signaled `generation.shared` on Queue A before Queue A's CPU thread retired.
    fence_obj.fence.current().advance_shared(5);

    let queue_b = Queue::new_spawned_for_test(dev);
    assert_eq!(queue_b.wait(&fence_obj, 5), crate::com::S_OK);

    let qv = QueryValues::new(2);
    let mut dst_buf = [0u64; 1];
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 1,
        dst: dst_buf.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    let qv_writer = Arc::clone(&qv);
    let pool_a = Arc::clone(&queue_a.pool);
    let producer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        qv_writer.store(0, 0xCAFE_BEEF);
        let _guard = dxmt_util::sync::lock(&pool_a.deferred_signals);
        pool_a
            .retired_seq
            .store(1, std::sync::atomic::Ordering::Release);
        pool_a.retired_cv.notify_all();
    });

    queue_b.execute(&[&list]);
    // Drain Queue B's wait thread so `dst_buf` is populated before assertions.
    drop(queue_b);
    producer.join().expect("producer thread");
    assert_eq!(
        dst_buf[0], 0xCAFE_BEEF,
        "Queue B ResolveQueryData must wait for Queue A's retired_seq before reading qv"
    );

    drop(list);
    drop(queue_a);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn last_resolve_seq_allows_zero_cb_gpu_signal_and_zero_cb_deferral_on_cpu_pending() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    {
        let mut gate = RESOLVE_SEQ_GATE.0.lock().expect("gate");
        *gate = false;
    }
    RESOLVE_SEQ_TRACKED_SHARED_HANDLE.store(0, Ordering::Release);
    RESOLVE_SEQ_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    DEFER_NOTIFY.with(|c| c.set(true));
    DEFERRED_NOTIFIES.with(|v| v.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xE910));

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake sentinel `MTLCommandQueue` handle.
        unsafe { Obj::adopt(RESOLVE_SEQ_QUEUE_SENTINEL) }.expect("queue"),
        true,
    );

    // 1. Plain submission with `timestamps = true` (no `ResolveQueryData`):
    //    `last_resolve_seq` stays 0, `has_pending_resolves()` is false, and `Queue::signal`
    //    takes the 0-CB GPU timeline path with `gpu_safe = true` even while CB #1 is gated!
    let mut ts_only_blit = make_blit_encoder(0);
    ts_only_blit.cmd_tail = (&raw mut ts_only_blit.cmd_head).cast::<WmtcmdBase>();
    let mut no_resolve_list = List::new_closed(ptr::null_mut());
    no_resolve_list.submission.entry = &raw mut ts_only_blit.base;
    no_resolve_list.submission.encoder_count = 1;
    no_resolve_list.submission.timestamps = true;

    queue.execute(&[&no_resolve_list]);
    assert_eq!(queue.pool.last_resolve_seq.load(Ordering::Acquire), 0);
    assert!(!queue.pool.has_pending_resolves());

    let f_fast = make_test_fence_object();
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(queue.signal(&f_fast, 1), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(COMMIT_COUNT.with(Cell::get), 0);
    assert_eq!(f_fast.fence.cpu_pending(), 0);
    let fast_alias = f_fast
        .fence
        .current()
        .lookup_timeline_alias(1)
        .expect("fast timeline alias");
    assert!(
        fast_alias.2,
        "without ResolveQueryData, alias must be gpu_safe"
    );

    // 2. Submission WITH `timestamp_resolves` (`seq = 2`): sets `last_resolve_seq = 2` and
    //    `has_pending_resolves() == true`. `Queue::signal(&f_res, 1)` defers onto
    //    `deferred_signals` with 0 extra CBs!
    let qv = QueryValues::new(4);
    let mut res_blit = make_blit_encoder(0);
    res_blit.cmd_tail = (&raw mut res_blit.cmd_head).cast::<WmtcmdBase>();
    let mut dst = [0u64; 1];
    // SAFETY: `dev` is valid; `List::drop` releases one reference.
    unsafe { crate::com::add_ref_com(dev) };
    let mut resolve_list = List::new_closed(dev);
    resolve_list.submission.entry = &raw mut res_blit.base;
    resolve_list.submission.encoder_count = 1;
    resolve_list.submission.timestamps = true;
    resolve_list
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0xF100,
            start: 0,
            count: 1,
            dst: dst.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&qv)),
            values_base: 0,
        });

    queue.execute(&[&resolve_list]);
    assert_eq!(queue.pool.last_resolve_seq.load(Ordering::Acquire), 2);
    assert!(queue.pool.has_pending_resolves());

    let f_res = make_test_fence_object();
    RESOLVE_SEQ_TRACKED_SHARED_HANDLE
        .store(f_res.fence.current().shared.handle(), Ordering::Release);
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(queue.signal(&f_res, 1), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(COMMIT_COUNT.with(Cell::get), 0);
    assert_eq!(f_res.fence.cpu_pending(), 1);

    // 3. Even if `has_pending_resolves()` is false (simulated by lowering `last_resolve_seq` to 0
    //    while `seq = 2` is still unretired), signaling `f_res` while `f_res.cpu_pending() != 0`
    //    and `retired_seq < last_committed_seq` still piggybacks on `deferred_signals` with 0 CBs!
    queue.pool.last_resolve_seq.store(0, Ordering::Release);
    assert!(!queue.pool.has_pending_resolves());
    COMMIT_COUNT.with(|c| c.set(0));
    RECORD_COMMITS.with(|c| c.set(true));
    assert_eq!(queue.signal(&f_res, 2), crate::com::S_OK);
    RECORD_COMMITS.with(|c| c.set(false));
    assert_eq!(
        COMMIT_COUNT.with(Cell::get),
        0,
        "cpu_pending != 0 with unretired last_committed_seq must piggyback onto deferred_signals with 0 CBs"
    );
    assert_eq!(f_res.fence.cpu_pending(), 2);

    {
        let mut gate = RESOLVE_SEQ_GATE.0.lock().expect("gate");
        *gate = true;
        drop(gate);
        RESOLVE_SEQ_GATE.1.notify_all();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while f_res.fence.cpu_pending() != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(f_res.fence.cpu_pending(), 0);
    assert_eq!(f_res.fence.completed_value(), 2);

    for (_, _, cb, ctx_addr) in
        DEFERRED_NOTIFIES.with(|v| v.borrow_mut().drain(..).collect::<Vec<_>>())
    {
        cb(core::ptr::with_exposed_provenance_mut(ctx_addr));
    }
    RESOLVE_SEQ_TRACKED_SHARED_HANDLE.store(0, Ordering::Release);
    RESOLVE_SEQ_TRACKED_SHARED_VALUE.store(0, Ordering::Release);
    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    DEFER_NOTIFY.with(|c| c.set(false));
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(resolve_list);
    drop(no_resolve_list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn device_wide_last_valid_cpu_ts_and_empty_render_with_samples_to_blit() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    let mut dev = Device::new_dummy();
    // SAFETY: fake sentinel `MTLDevice` handle returning `777_000` from `sampleTimestamps`.
    dev.mtl = unsafe { Obj::adopt(SAMPLE_TS_DEVICE_SENTINEL) };
    let dev = Box::into_raw(dev);

    // 1. Each queue seeds its own `InflightPool::last_valid_cpu_ts` via `MTLDevice_sampleTimestamps`
    //    and keeps it independent across Direct and Compute queues; unwritten `qv` (`0`) resolves to
    //    that queue's `last_valid_cpu_ts` while non-zero `qv` (`420_000`) is preserved untouched.
    let direct_q = Queue::new_for_test(dev);
    let mut compute_q = Queue::new_spawned_for_test(dev);
    compute_q.desc.r#type = 2; // D3D12_COMMAND_LIST_TYPE_COMPUTE
    assert_eq!(
        direct_q.pool.last_valid_cpu_ts.load(Ordering::Acquire),
        777_000
    );
    assert_eq!(
        compute_q.pool.last_valid_cpu_ts.load(Ordering::Acquire),
        777_000
    );
    direct_q
        .pool
        .last_valid_cpu_ts
        .store(999_000, Ordering::Release);
    compute_q
        .pool
        .last_valid_cpu_ts
        .store(500_000, Ordering::Release);

    let qv = QueryValues::new(4);
    // Slot 0 left as 0 (unwritten -> falls back to `last_valid_cpu_ts`), slot 1 written (`420_000`).
    qv.store(1, 420_000);
    let mut dst_buf = [0u64; 2];
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0xF100,
        start: 0,
        count: 2,
        dst: dst_buf.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });
    compute_q.execute(&[&list]);
    drop(compute_q);
    assert_eq!(
        dst_buf[0], 500_000,
        "unwritten QueryValues slot 0 (0) must sanitize to that queue's last_valid_cpu_ts"
    );
    assert_eq!(dst_buf[1], 420_000);

    // 2. Empty zero-draw `Render` pass with sample buffer emits `MTLBlitCommandEncoder`
    //    instead of an empty `MTLRenderCommandEncoder`, and signals any `fence` (and `early` if
    //    allocated) before a subsequent drawing `Render` pass in the same command buffer.
    let rt0 = make_test_rt_view(70, 0x7500);
    let rt1 = make_test_rt_view(71, 0x7501);
    let mut empty_r = make_render_encoder(0, true);
    init_test_render_rt(&mut empty_r, &rt0);
    empty_r.base.num_samples = 1;
    empty_r.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 3,
        values: None,
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    let mut draw_cmd = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        reserved: [0; 3],
        next: MemPtr::NULL,
        primitive_type: 3,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    let mut draw_r = make_render_encoder(1, true);
    init_test_render_rt(&mut draw_r, &rt1);
    draw_r.cmd_head.next.ptr = (&raw mut draw_cmd) as _;
    draw_r.cmd_tail = (&raw mut draw_cmd).cast();
    empty_r.base.next = &raw mut draw_r.base;
    let mut r_list = List::new_closed(ptr::null_mut());
    r_list.submission.entry = &raw mut empty_r.base;
    r_list.submission.encoder_count = 2;

    seed_test_fences(&direct_q);
    BLIT_ENCODER_COUNT.with(|c| c.set(0));
    BLIT_SAMPLE_ATTACHED.with(|b| b.set(false));
    BLIT_OPS.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().clear());
    RECORD_BLIT.with(|c| c.set(true));
    RECORD_FENCES.with(|c| c.set(true));
    direct_q.execute(&[&r_list]);
    RECORD_FENCES.with(|c| c.set(false));
    RECORD_BLIT.with(|c| c.set(false));

    assert_eq!(
        BLIT_ENCODER_COUNT.with(Cell::get),
        1,
        "empty zero-draw Render pass with samples must emit a blit encoder"
    );
    assert!(BLIT_SAMPLE_ATTACHED.with(Cell::get));
    let empty_blit_updates: Vec<u64> = BLIT_OPS.with(|v| {
        v.borrow()
            .iter()
            .filter(|(enc, ty, _)| *enc == 0x8001 && *ty == WMT_BLIT_COMMAND_UPDATE_FENCE)
            .map(|(_, _, fence)| *fence)
            .collect()
    });
    assert!(
        !empty_blit_updates.is_empty(),
        "empty render blit encoder must emit WMT_BLIT_COMMAND_UPDATE_FENCE: {empty_blit_updates:?}"
    );
    let render_ops = RENDER_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(
        render_ops.len(),
        1,
        "only the drawing Render pass may open MTLRenderCommandEncoder: {render_ops:?}"
    );
    let mut wait_count = 0usize;
    for (op_ty, fence_id) in &render_ops[0] {
        if *op_ty == WMT_RENDER_COMMAND_WAIT_FOR_FENCE {
            wait_count += 1;
            assert!(
                empty_blit_updates.contains(fence_id),
                "downstream render pass wait on fence {fence_id} must be signaled by empty render blit encoder {empty_blit_updates:?}"
            );
        }
    }
    assert!(
        wait_count > 0,
        "downstream joined render pass must wait on empty render blit fence: {render_ops:?}"
    );

    drop(r_list);
    drop(list);
    drop(direct_q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn trailing_stops_before_clear_when_folding_and_bounded_cb_local_fallback_prevents_underflow() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{
        encoder::{ClearEncoderData, EncoderSample, TimestampResolve},
        query_heap::QueryValues,
    };

    // 1. `TimestampState::trailing` with `folding = true` stops before `EncoderType::Clear` so
    //    `Q_start` stays pending for the post-clear Render pass instead of folding backward onto
    //    `Render0.end_of_fragment`.
    let mut ts_state = super::timestamp::TimestampState::new();
    let mut render0 = make_render_encoder(0, false);
    let mut clear1 = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 1),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: None,
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    let q_start = EncoderSample {
        buffer: 0xF100,
        index: 5,
        values: None,
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    clear1.base.samples[0] = q_start;
    clear1.base.num_samples = 1;
    render0.base.next = &raw mut clear1.base;

    let sub = Submission {
        entry: &raw mut render0.base,
        encoder_count: 2,
        ..Submission::default()
    };
    // SAFETY: `render0` and `clear1` are valid encoder nodes in `sub`.
    unsafe { ts_state.trailing(&raw mut render0.base, 0, &[&sub], true) };
    assert!(
        ts_state.ends.is_empty() && !ts_state.taken,
        "folding=true must NOT fold Clear encoder samples backward onto Render0"
    );

    // 2. Bounded CB-local fallback & monotonic floor in `waiting_thread_loop`:
    //    `BOUNDED_FALLBACK_CSB` returns `[1_000, 0, 2_000]`. With `last_valid_cpu_ts = 500`,
    //    slot 1 (`0`) falls back to `prev = 1_000` (bounded above by `next = 2_000`).
    //    When `last_valid_cpu_ts = 5_000`, all slots clamp monotonically to `5_000` (eliminating
    //    intra-queue wraparounds). And `ResolveQueryData` keeps out-of-order valid non-zero slots
    //    untouched (`[3_000, 1_500]`).
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    let queue = Queue::new_spawned_for_test(dev);
    queue.pool.last_valid_cpu_ts.store(500, Ordering::Release);
    let qv_cb = QueryValues::new(4);
    qv_cb.store(0, 999_999);
    qv_cb.store(1, 999_999);
    qv_cb.store(2, 999_999);
    let qv_ooo = QueryValues::new(4);
    qv_ooo.store(0, 3_000);
    qv_ooo.store(1, 1_500);
    // Slot 2 left as 0.

    let mut blit0 = make_blit_encoder(0);
    blit0.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 0,
        values: Some(Arc::clone(&qv_cb)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    blit0.base.num_samples = 1;
    let mut blit1 = make_blit_encoder(1);
    blit1.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 1,
        values: Some(Arc::clone(&qv_cb)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    blit1.base.num_samples = 1;
    let mut blit2 = make_blit_encoder(2);
    blit2.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 2,
        values: Some(Arc::clone(&qv_cb)),
        value_slot: 2,
        ..EncoderSample::EMPTY
    };
    blit2.base.num_samples = 1;
    blit0.base.next = &raw mut blit1.base;
    blit1.base.next = &raw mut blit2.base;

    let mut dst_cb = [0u64; 3];
    let mut dst_ooo = [0u64; 3];
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut blit0.base;
    list.submission.encoder_count = 3;
    list.submission.timestamps = true;
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: BOUNDED_FALLBACK_CSB,
        start: 0,
        count: 3,
        dst: dst_cb.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv_cb)),
        values_base: 0,
    });
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: BOUNDED_FALLBACK_CSB,
        start: 0,
        count: 3,
        dst: dst_ooo.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv_ooo)),
        values_base: 0,
    });

    CUSTOM_RING_HANDLE.with(|c| c.set(BOUNDED_FALLBACK_CSB));
    queue.execute(&[&list]);
    CUSTOM_RING_HANDLE.with(|c| c.set(0));
    drop(queue);

    assert_eq!(
        dst_cb,
        [1_000, 1_000, 2_000],
        "zero sample between 1000 and 2000 must stay bounded (<= 2000) instead of clamping to 5000"
    );
    assert_eq!(
        dst_ooo,
        [3_000, 1_500, 1_500],
        "ResolveQueryData must preserve out-of-order valid non-zero slots while filling zero from prev_resolved"
    );

    // 3. Ring overflow still pushes `(u32::MAX, heap_idx, slot)` and overwrites stale QueryValues.
    let q_ov = Queue::new_spawned_for_test(dev);
    q_ov.pool.last_valid_cpu_ts.store(4_200, Ordering::Release);
    let qv_stale = QueryValues::new(2);
    qv_stale.store(0, 123_456);
    {
        let mut c = q_ov.commit.lock().expect("commit");
        let cap = u64::from(c.timestamps.ring_cap.max(1));
        c.timestamps.ring_next = cap;
    }
    let mut ov_blit = make_blit_encoder(0);
    ov_blit.base.samples[0] = EncoderSample {
        buffer: 0xF100,
        index: 0,
        values: Some(Arc::clone(&qv_stale)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    ov_blit.base.num_samples = 1;
    let mut dst_stale = [0u64; 1];
    let mut ov_list = List::new_closed(ptr::null_mut());
    ov_list.submission.entry = &raw mut ov_blit.base;
    ov_list.submission.encoder_count = 1;
    ov_list.submission.timestamps = true;
    ov_list
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0xF100,
            start: 0,
            count: 1,
            dst: dst_stale.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&qv_stale)),
            values_base: 0,
        });
    q_ov.execute(&[&ov_list]);
    drop(q_ov);
    assert_eq!(
        dst_stale[0], 4_200,
        "ring overflow must overwrite stale QueryValues slot with fallback instead of keeping 123_456"
    );

    drop(ov_list);
    drop(list);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn merged_render_passes_splice_pre_tail_and_propagate_visibility_buffer() {
    use winemetal_wire::{
        WMT_COMPUTE_COMMAND_SET_PSO, WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        WMT_VISIBILITY_RESULT_MODE_DISABLED, WmtcmdComputeSetpso, WmtcmdRenderSetvisibilitymode,
    };

    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_OCCLUSION,
        list::{
            copy::end_query,
            state::{close, create_command_list},
        },
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);
    {
        let mut commit = queue.commit.lock().expect("commit");
        commit.order.order_precise = false;
        commit.merge.order_precise = super::merge::OrderPrecise::Off;
    }

    // 1. Merge Render0 (no pre_tail, vis=0) + Render1 (pre_head..pre_tail, vis=0x9000):
    //    - single MTLRenderCommandEncoder with `visibility_buffer == 0x9000` and `visibility_accumulate == 1`
    //    - single `indirect resolve` compute encoder splicing Render1's pre chain, then restoring `pre_tail.next = NULL`
    let rt0 = make_test_rt_view(70, 0x7600);
    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    let mut r1 = make_render_encoder(1, false);
    init_test_render_rt(&mut r1, &rt0);
    r1.visibility_buffer = 0x9000;
    r1.visibility_buffer_key = core::ptr::without_provenance(0x9000);

    let mut pre1 = WmtcmdComputeSetpso {
        r#type: WMT_COMPUTE_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr::NULL,
        pso: 0xDEAD,
        threadgroup_size: winemetal_wire::WMTSize {
            width: 4,
            height: 1,
            depth: 1,
        },
    };
    r1.pre_head.next = MemPtr::from_ptr((&raw mut pre1).cast::<u8>());
    r1.pre_tail = (&raw mut pre1).cast::<WmtcmdBase>();

    let mut r2 = make_render_encoder(2, false);
    init_test_render_rt(&mut r2, &rt0);
    let mut pre2 = WmtcmdComputeSetpso {
        r#type: WMT_COMPUTE_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr::NULL,
        pso: 0xBEEF,
        threadgroup_size: winemetal_wire::WMTSize {
            width: 8,
            height: 1,
            depth: 1,
        },
    };
    r2.pre_head.next = MemPtr::from_ptr((&raw mut pre2).cast::<u8>());
    r2.pre_tail = (&raw mut pre2).cast::<WmtcmdBase>();

    r0.base.next = &raw mut r1.base;
    r1.base.next = &raw mut r2.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 3;

    LAST_RENDER_PASS_INFO.with(|c| *c.borrow_mut() = None);
    COMPUTE_SCATTER_OPS.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_SCATTER.with(|c| c.set(true));
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));
    RECORD_SCATTER.with(|c| c.set(false));

    assert_eq!(
        RENDER_FENCE_OPS.with(|v| v.borrow().len()),
        1,
        "merged Render0 + Render1(pre_tail, vis) + Render2(pre_tail) must emit 1 MTLRenderCommandEncoder"
    );
    let pass_info = LAST_RENDER_PASS_INFO
        .with(|c| *c.borrow())
        .expect("render pass info");
    assert_eq!(pass_info.visibility_buffer, 0x9000);
    assert_eq!(pass_info.visibility_accumulate, 1);
    assert_eq!(
        pre1.next.ptr, 0,
        "spliced pre_tail.next must be restored to MemPtr::NULL after encode_indirect_resolve"
    );
    assert_eq!(pre2.next.ptr, 0);

    // 2. `end_query` immediately encodes `WMT_RENDER_COMMAND_SET_VISIBILITY_MODE(DISABLED)` on an
    //    active Render encoder with `visibility_buffer != 0` and clears `DirtyFlags::VISIBILITY_BUFFER`.
    let iid_alloc = crate::com::IID_ID3D12_COMMAND_ALLOCATOR;
    let iid_list = crate::com::IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_alloc: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` and `raw_alloc` are valid test pointers.
    let alloc_hr = unsafe {
        crate::allocator::create_command_allocator(
            dev.cast(),
            0,
            (&raw const iid_alloc).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(alloc_hr, crate::com::S_OK);
    let alloc = raw_alloc.cast::<crate::allocator::Allocator>();
    let mut raw_list: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` and `alloc` are valid test objects.
    let list_hr = unsafe {
        create_command_list(
            dev.cast(),
            0,
            0,
            alloc.cast(),
            ptr::null_mut(),
            (&raw const iid_list).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(list_hr, crate::com::S_OK);
    // SAFETY: `raw_list` and `alloc` are live and open.
    let rec_list = unsafe { &mut *raw_list.cast::<List>() };
    let mut open_render = Box::new(make_render_encoder(0, false));
    open_render.visibility_buffer = 0x7777;
    open_render.visibility_active = true;
    open_render.cmd_tail = (&raw mut open_render.cmd_head).cast::<WmtcmdBase>();
    // SAFETY: `alloc` is open and recording.
    unsafe { (*alloc).encoder_current = (&raw mut open_render.base).cast() };
    rec_list
        .dirty_state
        .insert(crate::list::DirtyFlags::VISIBILITY_BUFFER);
    // SAFETY: `raw_list` is valid and open.
    unsafe { end_query(raw_list, ptr::null_mut(), D3D12_QUERY_TYPE_OCCLUSION, 0) };
    assert!(
        !rec_list
            .dirty_state
            .contains(crate::list::DirtyFlags::VISIBILITY_BUFFER)
    );
    assert!(!open_render.visibility_active);
    let vis_cmd_ptr = ptr::with_exposed_provenance::<WmtcmdRenderSetvisibilitymode>(
        usize::try_from(open_render.cmd_head.next.ptr).unwrap_or(0),
    );
    assert!(!vis_cmd_ptr.is_null());
    // SAFETY: `vis_cmd_ptr` points to the `WmtcmdRenderSetvisibilitymode` node just appended.
    let vis_cmd = unsafe { *vis_cmd_ptr };
    assert_eq!(vis_cmd.r#type, WMT_RENDER_COMMAND_SET_VISIBILITY_MODE);
    assert_eq!(vis_cmd.mode, WMT_VISIBILITY_RESULT_MODE_DISABLED);
    // SAFETY: `alloc` is open and recording.
    unsafe { (*alloc).encoder_current = ptr::null_mut() };
    // SAFETY: `raw_list` is open.
    assert_eq!(unsafe { close(raw_list) }, crate::com::S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { crate::com::release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` is a valid `Allocator` COM pointer.
    unsafe { crate::com::release_com::<crate::allocator::Allocator>(alloc.cast()) };

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn monotonic_timestamp_floor_leading_zero_and_retired_seq_split() {
    use std::sync::{Arc, atomic::Ordering};

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    struct BlockedWaitGuard;
    impl Drop for BlockedWaitGuard {
        fn drop(&mut self) {
            CUSTOM_RING_HANDLE.with(|c| c.set(0));
            BLOCKED_WAIT_SHARED_EVENT.store(0, Ordering::Release);
            {
                let mut wgate = BLOCKED_WAIT_GATE
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *wgate = true;
            }
            BLOCKED_WAIT_GATE.1.notify_all();
        }
    }

    let _blocked_wait_lock = BLOCKED_WAIT_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _guard = BlockedWaitGuard;

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    // 1. `BOUNDED_FALLBACK_CSB` (`[1_000, 0, 2_000]`) with `last_valid_cpu_ts = 5_000`
    //    clamps monotonically to `[5_000, 5_000, 5_000]` and advances `dev.last_gpu_ts`.
    let q_mono = Queue::new_spawned_for_test(dev);
    q_mono
        .pool
        .last_valid_cpu_ts
        .store(5_000, Ordering::Release);
    let mono_values = QueryValues::new(3);
    let mut mb0 = make_blit_encoder(0);
    mb0.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 0,
        values: Some(Arc::clone(&mono_values)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    mb0.base.num_samples = 1;
    let mut mb1 = make_blit_encoder(1);
    mb1.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 1,
        values: Some(Arc::clone(&mono_values)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    mb1.base.num_samples = 1;
    let mut mb2 = make_blit_encoder(2);
    mb2.base.samples[0] = EncoderSample {
        buffer: BOUNDED_FALLBACK_CSB,
        index: 2,
        values: Some(Arc::clone(&mono_values)),
        value_slot: 2,
        ..EncoderSample::EMPTY
    };
    mb2.base.num_samples = 1;
    mb0.base.next = &raw mut mb1.base;
    mb1.base.next = &raw mut mb2.base;

    let mut dst_mono = [0u64; 3];
    let mut list_mono = List::new_closed(ptr::null_mut());
    list_mono.submission.entry = &raw mut mb0.base;
    list_mono.submission.encoder_count = 3;
    list_mono.submission.timestamps = true;
    list_mono
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: BOUNDED_FALLBACK_CSB,
            start: 0,
            count: 3,
            dst: dst_mono.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&mono_values)),
            values_base: 0,
        });
    CUSTOM_RING_HANDLE.with(|c| c.set(BOUNDED_FALLBACK_CSB));
    q_mono.execute(&[&list_mono]);
    CUSTOM_RING_HANDLE.with(|c| c.set(0));
    drop(q_mono);
    assert_eq!(dst_mono, [5_000, 5_000, 5_000]);
    // SAFETY: `dev` is live until the end of the test.
    assert!(unsafe { (*dev).last_gpu_ts.load(Ordering::Acquire) } >= 5_000);

    // 2. `ZERO_LEAD_FALLBACK_CSB` (`[0, 1_000, 2_000]`) on a fresh device with
    //    `last_valid_cpu_ts = 500` resolves slot 0 forward-then-clamped to `[1_000, 1_000, 2_000]`.
    let mut dev_lead = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev_lead.mtl = unsafe { Obj::adopt(0x1001) };
    let dev_lead = Box::into_raw(dev_lead);
    let q_lead = Queue::new_spawned_for_test(dev_lead);
    q_lead.pool.last_valid_cpu_ts.store(500, Ordering::Release);
    let lead_values = QueryValues::new(3);
    let mut lb0 = make_blit_encoder(0);
    lb0.base.samples[0] = EncoderSample {
        buffer: ZERO_LEAD_FALLBACK_CSB,
        index: 0,
        values: Some(Arc::clone(&lead_values)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    lb0.base.num_samples = 1;
    let mut lb1 = make_blit_encoder(1);
    lb1.base.samples[0] = EncoderSample {
        buffer: ZERO_LEAD_FALLBACK_CSB,
        index: 1,
        values: Some(Arc::clone(&lead_values)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    lb1.base.num_samples = 1;
    let mut lb2 = make_blit_encoder(2);
    lb2.base.samples[0] = EncoderSample {
        buffer: ZERO_LEAD_FALLBACK_CSB,
        index: 2,
        values: Some(Arc::clone(&lead_values)),
        value_slot: 2,
        ..EncoderSample::EMPTY
    };
    lb2.base.num_samples = 1;
    lb0.base.next = &raw mut lb1.base;
    lb1.base.next = &raw mut lb2.base;

    let mut dst_lead = [0u64; 3];
    let mut list_lead = List::new_closed(ptr::null_mut());
    list_lead.submission.entry = &raw mut lb0.base;
    list_lead.submission.encoder_count = 3;
    list_lead.submission.timestamps = true;
    list_lead
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: ZERO_LEAD_FALLBACK_CSB,
            start: 0,
            count: 3,
            dst: dst_lead.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&lead_values)),
            values_base: 0,
        });
    CUSTOM_RING_HANDLE.with(|c| c.set(ZERO_LEAD_FALLBACK_CSB));
    q_lead.execute(&[&list_lead]);
    CUSTOM_RING_HANDLE.with(|c| c.set(0));
    drop(q_lead);
    assert_eq!(dst_lead, [1_000, 1_000, 2_000]);
    // SAFETY: `dev_lead` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev_lead) });

    // 3. `retired_seq` advances BEFORE `inflight.waits` so producers unblock while
    //    `cpu_wait_retired_seq` keeps `has_pending_cpu_deferrals()` true for deferred signals.
    let q_wait = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6101) }.expect("q_wait"),
        true,
    );
    let f_block = make_test_fence_object();
    let f_block_shared = f_block.fence.current().shared.handle();
    BLOCKED_WAIT_SHARED_EVENT.store(f_block_shared, Ordering::Release);
    {
        let mut wgate = BLOCKED_WAIT_GATE.0.lock().expect("wait gate");
        *wgate = false;
    }
    let qv_ts = QueryValues::new(1);
    let mut ts_blit = make_blit_encoder(0);
    ts_blit.cmd_tail = (&raw mut ts_blit.cmd_head).cast::<WmtcmdBase>();
    let mut ts_dst = [0u64; 1];
    let mut ts_list = List::new_closed(ptr::null_mut());
    ts_list.submission.entry = &raw mut ts_blit.base;
    ts_list.submission.encoder_count = 1;
    ts_list.submission.timestamps = true;
    ts_list
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0xF100,
            start: 0,
            count: 1,
            dst: ts_dst.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(qv_ts),
            values_base: 0,
        });
    {
        let mut c = q_wait.commit.lock().expect("commit");
        // SAFETY: `f_block_shared` is a live `MTLSharedEvent` handle retained for `pending_cpu_waits`.
        let retained = unsafe { Obj::retain(f_block_shared) }.expect("retain shared event");
        c.pending_cpu_waits.push((retained, 1));
    }
    q_wait.execute(&[&ts_list]);
    let seq = q_wait.commit.lock().expect("commit").last_committed_seq;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while q_wait.pool.retired_seq.load(Ordering::Acquire) < seq
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let retired_while_blocked = q_wait.pool.retired_seq.load(Ordering::Acquire);
    let cpu_wait_while_blocked = q_wait.pool.cpu_wait_retired_seq.load(Ordering::Acquire);
    let deferrals_while_blocked = q_wait.pool.has_pending_cpu_deferrals();
    let f_follow = make_test_fence_object();
    assert_eq!(q_wait.signal(&f_follow, 1), crate::com::S_OK);
    let follow_target_seq = q_wait
        .pool
        .deferred_signals
        .lock()
        .expect("deferred")
        .front()
        .map(|(s, _)| *s);
    let follow_pending_while_blocked = f_follow.fence.cpu_pending();

    // Open gate BEFORE assertions so `q_wait` cannot deadlock on drop.
    {
        let mut wgate = BLOCKED_WAIT_GATE.0.lock().expect("wait gate");
        *wgate = true;
        drop(wgate);
        BLOCKED_WAIT_GATE.1.notify_all();
    }
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while (q_wait.pool.has_pending_cpu_deferrals() || f_follow.fence.cpu_pending() != 0)
        && std::time::Instant::now() < deadline2
    {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let follow_pending_after_unblock = f_follow.fence.cpu_pending();
    drop(q_wait);
    BLOCKED_WAIT_SHARED_EVENT.store(0, Ordering::Release);

    assert_eq!(retired_while_blocked, seq);
    assert!(
        cpu_wait_while_blocked < seq,
        "cpu_wait_retired_seq ({cpu_wait_while_blocked}) must trail seq ({seq}) while wait blocks"
    );
    assert!(deferrals_while_blocked);
    assert_eq!(follow_target_seq, Some(seq));
    assert_eq!(follow_pending_while_blocked, 1);
    assert_eq!(follow_pending_after_unblock, 0);

    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn open_cb_signal_target_seq_and_zero_csb_query_heap() {
    use crate::{
        abi::objects::{D3D12_QUERY_HEAP_TYPE_TIMESTAMP, QueryHeapDesc},
        com::IID_ID3D12_QUERY_HEAP,
        query_heap::{QueryHeap, create_query_heap, timestamp_blits},
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);

    // 1. Committed seq N (`!commit.open`): `Queue::signal` targets N, NOT N + 1;
    //    and `cpu_pending != 0` opening a CB targets `last_committed_seq == N + 1` and records
    //    `gpu_shared` signaling on `generation`.
    let q = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6102) }.expect("q"),
        true,
    );
    let mut blit = make_blit_encoder(0);
    blit.cmd_tail = (&raw mut blit.cmd_head).cast::<WmtcmdBase>();
    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut blit.base;
    list.submission.encoder_count = 1;
    q.execute(&[&list]);
    let seq_committed = {
        let c = q.commit.lock().expect("commit");
        assert!(!c.open, "execute should commit its command buffer");
        c.last_committed_seq
    };
    let fence = make_test_fence_object();
    assert_eq!(q.signal(&fence, 7), crate::com::S_OK);
    assert_eq!(
        fence
            .queue_signals
            .lock()
            .expect("signals")
            .last()
            .map(|s| (s.pool_id, s.value, s.target_seq)),
        Some((q.pool.pool_id(), 7, seq_committed)),
        "signal without open CB must target last_committed_seq ({seq_committed}), not +1"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while q
        .pool
        .retired_seq
        .load(std::sync::atomic::Ordering::Acquire)
        < seq_committed
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(
        q.pool
            .retired_seq
            .load(std::sync::atomic::Ordering::Acquire),
        seq_committed
    );

    let fence2 = make_test_fence_object();
    fence2.fence.add_cpu_pending();
    assert_eq!(q.signal(&fence2, 9), crate::com::S_OK);
    let seq_after = q.commit.lock().expect("commit").last_committed_seq;
    assert_eq!(seq_after, seq_committed + 1);
    assert_eq!(
        fence2
            .queue_signals
            .lock()
            .expect("signals")
            .last()
            .map(|s| (s.pool_id, s.value, s.target_seq)),
        Some((q.pool.pool_id(), 9, seq_after)),
    );
    assert!(
        fence2.fence.current().has_gpu_shared_signal(9),
        "open-CB signal with !hold and no CPU blocker must mark generation gpu_shared signal"
    );
    fence2.fence.finish_cpu_pending();
    fence2.fence.finish_cpu_pending();
    drop(q);

    // 2. Default `!timestamp_blits()`: TIMESTAMP query heap creates 0 MTLCounterSampleBuffers.
    assert!(
        !timestamp_blits(),
        "TIMESTAMP_BLITS should be default-OFF in host test suite"
    );
    let desc = QueryHeapDesc {
        r#type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
        count: 8,
        node_mask: 0,
    };
    let mut raw_heap: *mut c_void = ptr::null_mut();
    let iid = IID_ID3D12_QUERY_HEAP;
    // SAFETY: `dev` and `desc` are valid stack/heap objects.
    let hr = unsafe {
        create_query_heap(
            dev.cast(),
            (&raw const desc).cast(),
            (&raw const iid).cast(),
            &raw mut raw_heap,
        )
    };
    assert_eq!(hr, crate::com::S_OK);
    // SAFETY: `raw_heap` is a live `QueryHeap` COM pointer.
    let heap = unsafe { &*raw_heap.cast::<QueryHeap>() };
    assert!(
        heap.counters.is_empty(),
        "TIMESTAMP QueryHeap must allocate 0 CSBs when !timestamp_blits()"
    );
    assert_eq!(heap.values.len(), 8);
    // SAFETY: `raw_heap` owns one COM ref from `create_query_heap`.
    unsafe { crate::com::release_com::<QueryHeap>(raw_heap.cast()) };

    // 3. Deferred FLIP_DISCARD present copy is stored when trailing and materialized on next execute.
    let q_def = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6201) }.expect("q1"),
        true,
    );
    let q_other = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6202) }.expect("q2"),
        true,
    );
    // SAFETY: fake device handle; test `NSObject_release` is a no-op.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("fake device handle");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 64,
        height: 64,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff)
            | (1 << 8)
            | (1 << 16)
            | (winemetal_wire::WMT_TEXTURE_USAGE_RENDER_TARGET << 24),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = std::sync::Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = std::sync::Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let src_alloc = src_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty());
    let dst_alloc = dst_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty());
    let _ = src_tex.rename(src_alloc);
    let _ = dst_tex.rename(dst_alloc);
    let mut copy_cmd = winemetal_wire::WmtcmdBlitCopyTexture {
        r#type: winemetal_wire::WMT_BLIT_COMMAND_COPY_TEXTURE,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0xABCD,
        dst: 0xDCBA,
    };
    let mut blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 1),
        cmd_head: winemetal_wire::WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut copy_cmd).cast::<u8>()),
        },
        cmd_tail: (&raw mut copy_cmd).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: Some(crate::encoder::DeferredPresentCopyDesc {
            queue_pool_id: q_def.pool_id(),
            src_tex: std::sync::Arc::clone(&src_tex),
            dst_tex: std::sync::Arc::clone(&dst_tex),
            src_handle: 0xABCD,
            dst_handle: 0xDCBA,
            src_heap: None,
        }),
        retained_objs: Vec::new(),
    };
    blit.base.writes_unknown = false;
    let mut copy_list = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    copy_list.submission.entry = &raw mut blit.base;
    copy_list.submission.encoder_count = 1;
    q_def.execute(&[&copy_list]);
    {
        let c = q_def.commit.lock().expect("commit");
        assert_eq!(
            c.execute_calls, 0,
            "standalone deferred_present_copy must skip open_cmdbuf"
        );
        assert_eq!(
            c.last_committed_seq, 0,
            "standalone deferred_present_copy must commit 0 MTLCommandBuffers"
        );
    }
    let deferred_some = q_def
        .commit
        .lock()
        .expect("commit")
        .deferred_present_copy
        .is_some();
    assert!(
        deferred_some,
        "trailing CopyResource to FLIP_DISCARD backbuffer must defer onto owning Queue"
    );
    // Submitting subsequent work on another queue must NOT steal or clear `q_def`'s deferral.
    let mut empty_exec = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    let mut null_enc = EncoderData::new(EncoderType::Null, 2);
    empty_exec.submission.entry = &raw mut null_enc;
    empty_exec.submission.encoder_count = 1;
    q_other.execute(&[&empty_exec]);
    assert!(
        q_def
            .commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "another queue's execute must not steal or clear q_def's deferred_present_copy"
    );
    q_def.execute(&[&empty_exec]);
    let deferred_none = q_def
        .commit
        .lock()
        .expect("commit")
        .deferred_present_copy
        .is_none();
    assert!(
        deferred_none,
        "subsequent Queue::execute on owning queue must materialize and clear deferred present copy"
    );
    drop(empty_exec);
    drop(copy_list);
    drop(q_other);
    drop(q_def);

    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn upscale_explicit_keys_serialize_shared_scaler_and_allow_disjoint_overlap() {
    use std::sync::Arc;

    let mut order = OrderState::new(false);
    order.order_precise = true;
    seed_order_handles(&mut order);

    let c1 = make_test_rt_view(70, 0x1001);
    let o1 = make_test_rt_view(70, 0x2001);
    let c2 = make_test_rt_view(70, 0x1002);
    let o2 = make_test_rt_view(70, 0x2002);
    let c3 = make_test_rt_view(70, 0x1003);
    let o3 = make_test_rt_view(70, 0x2003);

    let mut up1 = make_upscale_encoder(0, false);
    up1.color = Some(c1);
    up1.output = Some(o1.clone());
    up1.base.writes[0] = o1.descriptor_ptr();
    up1.base.write_count = 1;
    let shared_scaler = up1.scaler.clone().expect("scaler");
    let f1 = order.order_precise(&up1.base, &[], false, false, false);
    assert!(!order.pending_full_join);

    let mut up2 = make_upscale_encoder(1, false);
    up2.scaler = Some(Arc::clone(&shared_scaler));
    up2.color = Some(c2);
    up2.output = Some(o2.clone());
    up2.base.writes[0] = o2.descriptor_ptr();
    up2.base.write_count = 1;
    let f2 = order.order_precise(&up2.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f1),
        "TemporalUpscale sharing a MetalFX scaler must serialize against prior use f1"
    );
    assert!(!order.pending_full_join);

    let mut up3 = make_upscale_encoder(2, false);
    up3.color = Some(c3);
    up3.output = Some(o3.clone());
    up3.base.writes[0] = o3.descriptor_ptr();
    up3.base.write_count = 1;
    let _f3 = order.order_precise(&up3.base, &[], false, false, false);
    assert!(
        !order.waits.contains(&f2),
        "disjoint TemporalUpscale with distinct scaler and textures must overlap freely"
    );
}

#[test]
fn timestamp_only_submission_skips_mtl_cmdbuf_and_lone_end_blit_without_gpu_timestamps() {
    use std::sync::Arc;

    use crate::{encoder::TimestampResolve, query_heap::QueryValues};

    let dev = Box::into_raw(Device::new_dummy());
    // SAFETY: fake non-zero `MTLDevice` handle.
    let mtl_obj = unsafe { Obj::adopt(0x1001) };
    // SAFETY: `dev` was just created via `Box::into_raw`.
    unsafe { (*dev).mtl = mtl_obj };
    let q = Queue::new_with_timeline_for_test(
        dev,
        // SAFETY: fake non-zero `MTLCommandQueue` handle.
        unsafe { Obj::adopt(0x6103) }.expect("q"),
        true,
    );

    let qv = Arc::new(QueryValues::new(4));
    let mut dst_buf = [0u64; 2];
    let mut ts_only = make_blit_encoder(0);
    ts_only.base.timestamp_only = true;
    ts_only.base.num_samples = 1;
    ts_only.base.samples[0] = EncoderSample {
        buffer: 0,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };

    let mut list_ts = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    list_ts.submission.entry = &raw mut ts_only.base;
    list_ts.submission.encoder_count = 1;
    list_ts.submission.timestamps = true;
    list_ts
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0,
            start: 0,
            count: 1,
            dst: dst_buf.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&qv)),
            values_base: 0,
        });

    // 1. Idle queue (`retired_seq == last_committed_seq == 0`): resolves synchronously with 0 CBs.
    q.execute(&[&list_ts]);
    {
        let c = q.commit.lock().expect("commit");
        assert_eq!(
            c.execute_calls, 0,
            "idle timestamp-only submit must skip open_cmdbuf"
        );
        assert_eq!(c.last_committed_seq, 0);
    }
    assert_ne!(qv.load(0), 0);
    assert_eq!(dst_buf[0], qv.load(0));

    // 2. While prior CB (`seq = 1`) is still open on CPU wait thread (simulated via virtual slot),
    //    subsequent timestamp-only submit uses `cmdbuf = None` virtual inflight slot (0 Metal CBs)
    //    and preserves monotonic ordering.
    {
        let mut sync = q.pool.sync.lock().expect("sync");
        assert_eq!(sync.seq, 1);
        sync.seq = 2;
        sync.count = 1;
    }
    {
        let mut inflight1 = q.pool.slots[1].lock().expect("slot1");
        inflight1.cmdbuf = None;
        inflight1.seq = 1;
        inflight1.pool_id = q.pool.pool_id();
    }
    q.commit.lock().expect("commit").last_committed_seq = 1;

    let mut dst2 = [0u64; 1];
    let mut ts_only2 = make_blit_encoder(0);
    ts_only2.base.timestamp_only = true;
    ts_only2.base.num_samples = 1;
    ts_only2.base.samples[0] = EncoderSample {
        buffer: 0,
        index: 1,
        values: Some(Arc::clone(&qv)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    let mut list_ts2 = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    list_ts2.submission.entry = &raw mut ts_only2.base;
    list_ts2.submission.encoder_count = 1;
    list_ts2.submission.timestamps = true;
    list_ts2
        .submission
        .timestamp_resolves
        .push(TimestampResolve {
            samples: 0,
            start: 1,
            count: 1,
            dst: dst2.as_mut_ptr().cast(),
            aliases: Vec::new(),
            values: Some(Arc::clone(&qv)),
            values_base: 0,
        });

    q.execute(&[&list_ts2]);
    assert_eq!(q.commit.lock().expect("commit").last_committed_seq, 2);
    assert!(
        q.pool.slots[2].lock().expect("slot2").cmdbuf.is_none(),
        "virtual timestamp-only slot must not allocate an MTLCommandBuffer"
    );
    q.pool.seq_cv.notify_one();
    q.pool.wait_retired_seq(2);
    assert!(dst2[0] >= dst_buf[0] && dst2[0] > 0);

    drop(list_ts2);
    drop(list_ts);
    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn deferred_present_copy_with_trailing_timestamp_only_resolves_samples_and_defers() {
    use std::sync::Arc;

    use crate::encoder::TimestampResolve;

    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle returning non-zero counter/timestamp samples.
    dev_box.mtl = unsafe { Obj::adopt(SAMPLE_TS_DEVICE_SENTINEL) };
    let dev = Box::into_raw(dev_box);
    // SAFETY: fake `MTLCommandQueue` handle.
    let q_mtl = unsafe { Obj::adopt(0xE203) }.expect("non-zero");
    let q = Queue::new_with_timeline_for_test(dev, q_mtl, true);

    // SAFETY: fake `MTLDevice` handle for `Texture::new`.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("non-zero");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let _ = src_tex.rename(src_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty()));
    let _ = dst_tex.rename(dst_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty()));

    // 1. Zero-CB path: [deferred_present_copy -> timestamp_only] skips open_cmdbuf, resolves ts, defers.
    let qv = crate::query_heap::QueryValues::new(2);
    let mut dst_ts = [0u64; 1];
    let mut copy_cmd = winemetal_wire::WmtcmdBlitCopyTexture {
        r#type: winemetal_wire::WMT_BLIT_COMMAND_COPY_TEXTURE,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0xABCD,
        dst: 0xDCBA,
    };
    let mut dpc_blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 1),
        cmd_head: winemetal_wire::WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut copy_cmd).cast::<u8>()),
        },
        cmd_tail: (&raw mut copy_cmd).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: Some(crate::encoder::DeferredPresentCopyDesc {
            queue_pool_id: q.pool_id(),
            src_tex: Arc::clone(&src_tex),
            dst_tex: Arc::clone(&dst_tex),
            src_handle: 0xABCD,
            dst_handle: 0xDCBA,
            src_heap: None,
        }),
        retained_objs: Vec::new(),
    };
    dpc_blit.base.writes_unknown = false;
    let mut ts_after = make_blit_encoder(1);
    ts_after.base.timestamp_only = true;
    ts_after.base.num_samples = 1;
    ts_after.base.samples[0] = EncoderSample {
        buffer: 0,
        index: 0,
        values: Some(Arc::clone(&qv)),
        value_slot: 0,
        ..EncoderSample::EMPTY
    };
    dpc_blit.base.next = &raw mut ts_after.base;

    let mut list0 = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    list0.submission.entry = &raw mut dpc_blit.base;
    list0.submission.encoder_count = 2;
    list0.submission.timestamps = true;
    list0.submission.timestamp_resolves.push(TimestampResolve {
        samples: 0,
        start: 0,
        count: 1,
        dst: dst_ts.as_mut_ptr().cast(),
        aliases: Vec::new(),
        values: Some(Arc::clone(&qv)),
        values_base: 0,
    });

    q.execute(&[&list0]);
    assert_eq!(q.commit.lock().expect("commit").execute_calls, 0);
    assert_ne!(dst_ts[0], 0);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some()
    );

    // 2. Multi-encoder path: [Blit(real), deferred_present_copy, timestamp_only] defers dpc AND
    //    records the trailing timestamp_only sample.
    q.commit.lock().expect("commit").deferred_present_copy = None;
    let mut copy_cmd2 = copy_cmd;
    let mut dpc_blit2 = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 2),
        cmd_head: winemetal_wire::WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut copy_cmd2).cast::<u8>()),
        },
        cmd_tail: (&raw mut copy_cmd2).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: Some(crate::encoder::DeferredPresentCopyDesc {
            queue_pool_id: q.pool_id(),
            src_tex,
            dst_tex,
            src_handle: 0xABCD,
            dst_handle: 0xDCBA,
            src_heap: None,
        }),
        retained_objs: Vec::new(),
    };
    dpc_blit2.base.writes_unknown = false;
    let mut pre_blit_cmd = copy_cmd;
    let mut real_blit = make_blit_encoder(0);
    real_blit.cmd_head.next = MemPtr::from_ptr((&raw mut pre_blit_cmd).cast::<u8>());
    real_blit.cmd_tail = (&raw mut pre_blit_cmd).cast::<WmtcmdBase>();
    real_blit.base.next = &raw mut dpc_blit2.base;
    let mut ts_after2 = make_blit_encoder(2);
    ts_after2.base.timestamp_only = true;
    ts_after2.base.num_samples = 1;
    ts_after2.base.samples[0] = EncoderSample {
        buffer: 0,
        index: 1,
        values: Some(Arc::clone(&qv)),
        value_slot: 1,
        ..EncoderSample::EMPTY
    };
    dpc_blit2.base.next = &raw mut ts_after2.base;

    let mut list1 = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    list1.submission.entry = &raw mut real_blit.base;
    list1.submission.encoder_count = 3;
    list1.submission.timestamps = true;

    q.execute(&[&list1]);
    let seq_committed = q.commit.lock().expect("commit").last_committed_seq;
    q.pool.wait_retired_seq(seq_committed);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some()
    );
    assert_ne!(
        qv.load(1),
        0,
        "trailing timestamp_only sample after deferred_present_copy must never be dropped"
    );

    drop(list1);
    drop(list0);
    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_skips_early_vertex_fence_when_strict_serial_or_uav_writes() {
    let mut state = OrderState::new(false);
    for (i, h) in state.fence_handles.iter_mut().enumerate() {
        *h = 1000 + i as u64;
    }
    let mut non_draw_cmd = WmtcmdRenderDraw {
        r#type: winemetal_wire::WMT_RENDER_COMMAND_DRAW,
        primitive_type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    let mut r = make_render_encoder(0, false);
    r.cmd_head.next.ptr = (&raw mut non_draw_cmd) as _;
    assert!(draws(&r));

    // force_join = true (strict) MUST NOT emit an early vertex fence.
    let f0 = state.order(Some(&r.base), true, true);
    assert_eq!(f0, 0);
    assert_eq!(state.early, NO_FENCE);
    assert_eq!(state.group_wait, 0);

    // force_join = false, allow_early = true (!uav_writes), !serial MUST emit early vertex fence.
    r.base.join = true;
    let f1 = state.order(Some(&r.base), false, true);
    assert_eq!(f1, 1);
    assert_eq!(state.early, 2);
    assert_eq!(state.group_wait, 2);

    // allow_early = false (uav_writes = true) MUST suppress early fence.
    let f2 = state.order(Some(&r.base), false, false);
    assert_eq!(f2, 3);
    assert_eq!(state.early, NO_FENCE);
    assert_eq!(state.group_wait, 3);

    // serial = true MUST suppress early fence even when force_join = false and allow_early = true.
    state.serial = true;
    let f3 = state.order(Some(&r.base), false, true);
    assert_eq!(f3, 4);
    assert_eq!(state.early, NO_FENCE);
    assert_eq!(state.group_wait, 4);
}

#[test]
fn signal_and_wait_flush_deferred_present_copy_before_fence_ordering() {
    use std::sync::Arc;

    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle for test queue creation.
    dev_box.mtl = unsafe { Obj::adopt(0xE105) };
    let dev = Box::into_raw(dev_box);
    // SAFETY: fake `MTLCommandQueue` handle.
    let q_mtl = unsafe { Obj::adopt(0xE205) }.expect("non-zero");
    let q = Queue::new_with_timeline_for_test(dev, q_mtl, false);

    // SAFETY: fake `MTLDevice` handle for `Texture::new`.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("non-zero");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));

    let seed_dpc = || crate::device::DeferredPresentCopy {
        queue_pool_id: q.pool.pool_id(),
        src_tex: Arc::clone(&src_tex),
        dst_tex: Arc::clone(&dst_tex),
        src_handle: 0xABCD,
        dst_handle: 0xDCBA,
        src_heap: None,
    };

    // 1. `Queue::signal` keeps `deferred_present_copy` deferred (0 CBs committed),
    //    sets `asked_value() == 5`, and increments `cpu_pending` until flushed.
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());
    let fence = make_test_fence_object();
    let shared_handle = fence.fence.current().shared.handle();
    SIGNAL_EVENT_CALLS.with(|v| v.borrow_mut().clear());
    BLIT_ENCODER_COUNT.with(|c| c.set(0));
    assert_eq!(q.signal(&fence, 5), crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "Queue::signal must keep deferred_present_copy deferred"
    );
    assert_eq!(q.commit.lock().expect("commit").timeline_value, 0);
    assert_eq!(fence.fence.asked_value(), 5);
    assert_eq!(fence.fence.cpu_pending(), 1);
    assert!(SIGNAL_EVENT_CALLS.with(|v| v.borrow().is_empty()));

    // External observation via `FenceObject::get_completed_value` flushes both
    // `deferred_present_copy` and the deferred fence signal cleanly.
    let _ = fence.get_completed_value();
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_none(),
        "FenceObject::get_completed_value must flush deferred_present_copy"
    );
    assert_eq!(q.commit.lock().expect("commit").timeline_value, 1);
    assert_eq!(fence.fence.cpu_pending(), 0);
    assert_eq!(BLIT_ENCODER_COUNT.with(Cell::get), 1);
    assert!(
        SIGNAL_EVENT_CALLS.with(|v| v.borrow().contains(&(0x7000, shared_handle, 5))),
        "flushing deferred_present_copy must encode deferred signal 5"
    );

    // 2. `Queue::wait` must also flush pending `deferred_present_copy` (and any signal deferred behind it).
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());
    assert_eq!(q.signal(&fence, 6), crate::com::S_OK);
    assert_eq!(fence.fence.cpu_pending(), 1);
    assert_eq!(q.wait(&fence, 6), crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_none(),
        "Queue::wait must flush deferred_present_copy"
    );
    assert_eq!(q.commit.lock().expect("commit").timeline_value, 2);
    assert_eq!(fence.fence.cpu_pending(), 0);

    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn deferred_present_copy_defers_when_signal_timeline_disabled() {
    use std::sync::Arc;

    use dxmt_core::presenter::{Presenter, PresenterDesc};
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::abi::{
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
        vtbl::ID3D12Resource2Vtbl,
    };

    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle for test queue creation.
    dev_box.mtl = unsafe { Obj::adopt(0xE106) };
    let dev = Box::into_raw(dev_box);

    let mut q_def = Queue::new_for_test(dev);
    // SAFETY: fake non-zero `MTLCommandQueue` handle.
    q_def.mtl_queue = unsafe { Obj::adopt(0x6301) };
    assert!(!q_def.signal_timeline);
    assert!(q_def.timeline.is_none());

    // SAFETY: fake device handle; test `NSObject_release` is a no-op.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("fake device handle");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 64,
        height: 64,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff)
            | (1 << 8)
            | (1 << 16)
            | (winemetal_wire::WMT_TEXTURE_USAGE_RENDER_TARGET << 24),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let src_alloc = src_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty());
    let dst_alloc = dst_tex.allocate(dxmt_core::resource::TextureAllocationFlags::empty());
    let _ = src_tex.rename(src_alloc);
    let _ = dst_tex.rename(dst_alloc);
    let mut copy_cmd = winemetal_wire::WmtcmdBlitCopyTexture {
        r#type: winemetal_wire::WMT_BLIT_COMMAND_COPY_TEXTURE,
        reserved: [0; 3],
        next: MemPtr::NULL,
        src: 0xABCD,
        dst: 0xDCBA,
    };
    let mut blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 1),
        cmd_head: winemetal_wire::WmtcmdBlitNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut copy_cmd).cast::<u8>()),
        },
        cmd_tail: (&raw mut copy_cmd).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: Some(crate::encoder::DeferredPresentCopyDesc {
            queue_pool_id: q_def.pool_id(),
            src_tex: Arc::clone(&src_tex),
            dst_tex: Arc::clone(&dst_tex),
            src_handle: 0xABCD,
            dst_handle: 0xDCBA,
            src_heap: None,
        }),
        retained_objs: Vec::new(),
    };
    blit.base.writes_unknown = false;
    let mut copy_list = List::new_closed(dev);
    // SAFETY: `dev` is live; `List::drop` releases one ref.
    unsafe { crate::com::add_ref_com(dev) };
    copy_list.submission.entry = &raw mut blit.base;
    copy_list.submission.encoder_count = 1;
    q_def.execute(&[&copy_list]);
    let (execute_calls, last_committed_seq, dpc_some) = {
        let c = q_def.commit.lock().expect("commit");
        (
            c.execute_calls,
            c.last_committed_seq,
            c.deferred_present_copy.is_some(),
        )
    };
    assert_eq!(
        execute_calls, 0,
        "standalone deferred_present_copy must skip open_cmdbuf even when signal_timeline=false"
    );
    assert_eq!(
        last_committed_seq, 0,
        "standalone deferred_present_copy must not commit a command buffer yet"
    );
    assert!(
        dpc_some,
        "deferred_present_copy must remain deferred until signal or present"
    );

    let fence = make_test_fence_object();
    let shared_handle = fence.fence.current().shared.handle();
    SIGNAL_EVENT_CALLS.with(|v| v.borrow_mut().clear());
    BLIT_ENCODER_COUNT.with(|c| c.set(0));
    assert_eq!(q_def.signal(&fence, 1), crate::com::S_OK);
    let (after_sig_seq, after_sig_dpc_some) = {
        let c = q_def.commit.lock().expect("commit");
        (c.last_committed_seq, c.deferred_present_copy.is_some())
    };
    assert_eq!(
        after_sig_seq, 0,
        "Queue::signal must keep deferred_present_copy deferred with 0 CBs committed"
    );
    assert!(
        after_sig_dpc_some,
        "Queue::signal must leave deferred_present_copy deferred until Present or fence observation"
    );
    assert_eq!(fence.fence.asked_value(), 1);
    assert_eq!(fence.fence.cpu_pending(), 1);

    // Calling `Queue::present` with matching `backbuffer` elides the deferred copy AND drains
    // the deferred signal onto Present's command buffer with balanced `cpu_pending == 0`.
    // SAFETY: dummy non-zero `MTLDevice` handle.
    let pres = Arc::new(unsafe {
        Presenter::new(&PresenterDesc {
            device: 0x1001,
            layer: 0,
            library: 0,
            scale_factor: 1.0,
            sample_count: 1,
        })
    });
    // SAFETY: `crate::list::LIST_VTBL` is static and unused here.
    let res_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    let backbuffer = crate::resource::Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(Arc::clone(&dst_tex)),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 80,
            sample_desc: SampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 0,
            flags: 0,
        },
        heap_props: HeapProperties {
            r#type: 1,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        },
    };
    assert_eq!(
        q_def.present(&pres, &backbuffer, ptr::null_mut(), 0.0, 0.0),
        crate::com::S_OK
    );
    let (after_pres_seq, after_pres_dpc_none, after_pres_sigs_empty) = {
        let c = q_def.commit.lock().expect("commit");
        (
            c.last_committed_seq,
            c.deferred_present_copy.is_none(),
            c.deferred_present_signals.is_empty(),
        )
    };
    assert_eq!(after_pres_seq, 1);
    assert!(after_pres_dpc_none);
    assert!(after_pres_sigs_empty);
    assert_eq!(fence.fence.cpu_pending(), 0);
    assert_eq!(
        BLIT_ENCODER_COUNT.with(Cell::get),
        0,
        "Queue::present must elide deferred_present_copy instead of emitting a copy blit"
    );
    assert!(
        SIGNAL_EVENT_CALLS.with(|v| v.borrow().contains(&(0x7000, shared_handle, 1))),
        "Queue::present must encode deferred signal 1 onto Present's command buffer"
    );

    drop(backbuffer);
    drop(pres);
    drop(copy_list);
    drop(q_def);

    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn fence_polling_and_older_set_event_do_not_flush_deferred_present_copy_while_gpu_inflight() {
    use core::sync::atomic::Ordering;
    use std::sync::Arc;

    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xEA10));

    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle for test queue creation.
    dev_box.mtl = unsafe { Obj::adopt(0xE107) };
    let dev = Box::into_raw(dev_box);
    // SAFETY: fake `MTLCommandQueue` handle.
    let q_mtl = unsafe { Obj::adopt(0xE207) }.expect("non-zero");
    let q = Queue::new_with_timeline_for_test(dev, q_mtl, false);

    // SAFETY: fake `MTLDevice` handle for `Texture::new`.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("non-zero");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let seed_dpc = || crate::device::DeferredPresentCopy {
        queue_pool_id: q.pool.pool_id(),
        src_tex: Arc::clone(&src_tex),
        dst_tex: Arc::clone(&dst_tex),
        src_handle: 0xABCD,
        dst_handle: 0xDCBA,
        src_heap: None,
    };

    // Simulate earlier in-flight GPU work (`last_committed_seq == 5`, `retired_seq == 3`).
    q.commit.lock().expect("commit").last_committed_seq = 5;
    q.pool.retired_seq.store(3, Ordering::Release);
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());

    // SAFETY: fake `MTLCommandQueue` handle for `Fence::new`.
    let helper_q = unsafe { Obj::adopt(0xE208) }.expect("non-zero");
    let mut fence_raw: *mut c_void = ptr::null_mut();
    let core_fence = dxmt_core::fence::Fence::new(&tex_dev, &helper_q);
    core_fence.signal(8);
    let iid_fence = crate::com::IID_ID3D12_FENCE;
    // SAFETY: `dev`, `iid_fence`, and `&raw mut fence_raw` are valid test arguments.
    let hr_fence = unsafe {
        crate::fence::create_with_fence(
            dev,
            core_fence,
            0,
            (&raw const iid_fence).cast(),
            &raw mut fence_raw,
        )
    };
    assert_eq!(hr_fence, crate::com::S_OK);
    // SAFETY: `fence_raw` is a live `FenceObject` created by `create_with_fence`.
    let fence = unsafe { &*fence_raw.cast::<crate::fence::FenceObject>() };
    // Defer signals 10 and 12 (registering min_val = 10 for this queue).
    assert_eq!(q.signal(fence, 10), crate::com::S_OK);
    assert_eq!(q.signal(fence, 12), crate::com::S_OK);

    // 1. Polling `GetCompletedValue()` while `retired_seq (3) < last_committed_seq (5)` must NOT
    //    flush `deferred_present_copy`!
    assert_eq!(fence.get_completed_value(), 8);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "get_completed_value must NOT flush deferred_present_copy while GPU work is in flight"
    );

    // 2. Waiting on an already-completed or lower value (`value == 8`, `< min_val == 10`) via
    //    `SetEventOnCompletion(8, null)` must NOT flush `deferred_present_copy`!
    // SAFETY: `fence_raw` is a live `FenceObject` with `FENCE_VTBL`.
    let hr_old = unsafe { (fence.vtbl.set_event_on_completion)(fence_raw, 8, ptr::null_mut()) };
    assert_eq!(hr_old, crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "SetEventOnCompletion(8) must NOT flush deferred_present_copy for deferred signal 10"
    );

    // 3. Waiting on `value == 9` (`> completed 8`, `< min_val 10`) with a non-null event also
    //    must NOT flush `deferred_present_copy`!
    let fake_event: *mut c_void = ptr::with_exposed_provenance_mut(0x1234_usize);
    // SAFETY: `fence_raw` is a live `FenceObject` with `FENCE_VTBL`.
    let hr_mid = unsafe { (fence.vtbl.set_event_on_completion)(fence_raw, 9, fake_event) };
    assert_eq!(hr_mid, crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "SetEventOnCompletion(9 < 10) must NOT flush deferred_present_copy"
    );

    // 4. Once `retired_seq` advances to `last_committed_seq` (5), `get_completed_value()` flushes!
    q.pool.retired_seq.store(5, Ordering::Release);
    let _ = fence.get_completed_value();
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_none(),
        "get_completed_value must flush deferred_present_copy once retired_seq >= last_committed_seq"
    );
    assert_eq!(fence.fence.cpu_pending(), 0);

    // 5. Even when `retired_seq < last_committed_seq`, `SetEventOnCompletion(13)` (>= min_val 13)
    //    must flush `deferred_present_copy` before waiting so it never deadlocks.
    q.commit.lock().expect("commit").last_committed_seq = 8;
    q.pool.retired_seq.store(6, Ordering::Release);
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());
    assert_eq!(q.signal(fence, 13), crate::com::S_OK);
    // SAFETY: `fence_raw` is a live `FenceObject` with `FENCE_VTBL`.
    let hr_cur = unsafe { (fence.vtbl.set_event_on_completion)(fence_raw, 13, fake_event) };
    assert_eq!(hr_cur, crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_none(),
        "SetEventOnCompletion(13) must flush deferred_present_copy for deferred signal 13"
    );
    assert_eq!(fence.fence.cpu_pending(), 0);

    // SAFETY: release the test `FenceObject` before freeing `dev`.
    unsafe { (fence.vtbl.release)(fence_raw) };
    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));

    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn multi_frame_present_resets_fence_minimum_deferred_value() {
    use core::sync::atomic::Ordering;
    use std::sync::Arc;

    SHARED_EVENT_TRACKING.with(|c| c.set(true));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0xEB10));

    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle for test queue creation.
    dev_box.mtl = unsafe { Obj::adopt(0xE108) };
    let dev = Box::into_raw(dev_box);
    // SAFETY: fake `MTLCommandQueue` handle.
    let q_mtl = unsafe { Obj::adopt(0xE209) }.expect("non-zero");
    let q = Queue::new_with_timeline_for_test(dev, q_mtl, false);

    // SAFETY: fake `MTLDevice` handle for `Texture::new`.
    let tex_dev = unsafe { Obj::adopt(1) }.expect("non-zero");
    let tex_info = winemetal_wire::WMTTextureInfo {
        pixel_format: 80,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (winemetal_wire::WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let dst_tex = Arc::new(dxmt_core::resource::Texture::new(tex_info, &tex_dev));
    let seed_dpc = || crate::device::DeferredPresentCopy {
        queue_pool_id: q.pool.pool_id(),
        src_tex: Arc::clone(&src_tex),
        dst_tex: Arc::clone(&dst_tex),
        src_handle: 0xABCD,
        dst_handle: 0xDCBA,
        src_heap: None,
    };

    // SAFETY: fake `MTLCommandQueue` handle for `Fence::new`.
    let helper_q = unsafe { Obj::adopt(0xE20A) }.expect("non-zero");
    let mut fence_raw: *mut c_void = ptr::null_mut();
    let core_fence = dxmt_core::fence::Fence::new(&tex_dev, &helper_q);
    let iid_fence = crate::com::IID_ID3D12_FENCE;
    // SAFETY: `dev`, `iid_fence`, and `&raw mut fence_raw` are valid test arguments.
    let hr_fence = unsafe {
        crate::fence::create_with_fence(
            dev,
            core_fence,
            0,
            (&raw const iid_fence).cast(),
            &raw mut fence_raw,
        )
    };
    assert_eq!(hr_fence, crate::com::S_OK);
    // SAFETY: `fence_raw` is a live `FenceObject` with `FENCE_VTBL`.
    let fence = unsafe { &*fence_raw.cast::<crate::fence::FenceObject>() };

    // Frame 1: defer copy + signal(1), then drain deferred signals on Present (via flush).
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());
    assert_eq!(q.signal(fence, 1), crate::com::S_OK);
    q.flush_deferred_present_copy();
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_signals
            .is_empty()
    );

    // Frame 2: advance GPU submissions (`last_committed_seq > retired_seq`), defer copy + signal(3).
    q.commit.lock().expect("commit").last_committed_seq = 10;
    q.pool.retired_seq.store(8, Ordering::Release);
    q.commit.lock().expect("commit").deferred_present_copy = Some(seed_dpc());
    assert_eq!(q.signal(fence, 3), crate::com::S_OK);

    // Frame 2 waits on Frame 1's fence value (`1`) via `SetEventOnCompletion(1, fake_event)` while
    // `fence.completed_value() == 0`. Frame 2's only live deferred signal on `fence` is `3 > 1`,
    // so Frame 2's `deferred_present_copy` MUST NOT be flushed!
    let fake_event: *mut c_void = ptr::with_exposed_provenance_mut(0x1235_usize);
    // SAFETY: `fence_raw` is a live `FenceObject` with `FENCE_VTBL`.
    let hr_wait1 = unsafe { (fence.vtbl.set_event_on_completion)(fence_raw, 1, fake_event) };
    assert_eq!(hr_wait1, crate::com::S_OK);
    assert!(
        q.commit
            .lock()
            .expect("commit")
            .deferred_present_copy
            .is_some(),
        "SetEventOnCompletion(1) on Frame 2 must NOT flush deferred_present_copy whose only live deferred signal is 3"
    );

    // Cleanup.
    q.flush_deferred_present_copy();
    // SAFETY: release the test `FenceObject` before freeing `dev`.
    unsafe { (fence.vtbl.release)(fence_raw) };
    SHARED_EVENT_TRACKING.with(|c| c.set(false));
    SHARED_SIGNALED_VALUES.with(|m| m.borrow_mut().clear());
    NEXT_SHARED_EVENT_HANDLE.with(|c| c.set(0));
    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

fn capture_render_fence_stages(
    order: &mut OrderState,
    fence: u16,
    before: u8,
) -> Vec<(u16, u64, u8)> {
    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    // SAFETY: fake `MTLRenderCommandEncoder` handle `0x8200` is intercepted by `fake_render_encode_commands`.
    unsafe {
        order.encode_render(
            0x8200,
            fence,
            before,
            ptr::null_mut(),
            ptr::null_mut(),
            NO_FENCE,
        );
    };
    RECORD_FENCES.with(|c| c.set(false));
    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().pop().unwrap_or_default())
}

#[test]
fn stage_precise_pixel_srv_waits_at_fragment_while_join_stays_at_vertex() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let f_join = order.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x1010_0001);

    let mut e0 = make_render_encoder(1, false);
    e0.base.writes[0] = key_a;
    e0.base.write_count = 1;
    let f0 = order.order_precise(&e0.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw_frag.contains_key(&key_a));
    assert!(!order.active_raw.contains_key(&key_a));

    let e1 = make_render_encoder(2, false);
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    let stages = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);

    let waits: Vec<(u64, u8)> = stages
        .iter()
        .filter(|&&(t, _, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE)
        .map(|&(_, fh, st)| (fh, st))
        .collect();
    assert!(
        waits.contains(&(
            order.fence_handles[usize::from(f_join)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "last_join_fence must wait at VERTEX; waits={waits:?}"
    );
    assert!(
        waits.contains(&(
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "PIXEL_SHADER_RESOURCE RAW wait must wait at FRAGMENT; waits={waits:?}"
    );
}

#[test]
fn stage_precise_non_pixel_srv_and_common_wait_at_vertex() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let _ = order.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x1020_0001);
    let key_b = core::ptr::without_provenance::<c_void>(0x1020_0002);

    let mut e0 = make_render_encoder(1, false);
    e0.base.writes[0] = key_a;
    e0.base.write_count = 1;
    let f0 = order.order_precise(&e0.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    let e1 = make_render_encoder(2, false);
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    let stages1 = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "NON_PIXEL_SHADER_RESOURCE must wait at VERTEX; stages={stages1:?}"
    );

    let _ = order.order(None, true, false);
    let mut e2 = make_render_encoder(3, false);
    e2.base.writes[0] = key_b;
    e2.base.write_count = 1;
    let f2 = order.order_precise(&e2.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_b,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_COMMON,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    let e3 = make_render_encoder(4, false);
    let f3 = order.order_precise(&e3.base, &[], false, false, false);
    let stages3 = capture_render_fence_stages(&mut order, f3, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages3.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f2)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "transition to COMMON must wait at VERTEX; stages={stages3:?}"
    );
}

#[test]
fn stage_precise_read_to_read_promotion_moves_frag_raw_to_vertex() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let _ = order.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x1030_0001);

    let mut e0 = make_render_encoder(1, false);
    e0.base.writes[0] = key_a;
    e0.base.write_count = 1;
    let f0 = order.order_precise(&e0.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw_frag.contains_key(&key_a));
    assert!(!order.active_raw.contains_key(&key_a));

    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    assert!(!order.active_raw_frag.contains_key(&key_a));
    assert!(order.active_raw.contains_key(&key_a));

    let e1 = make_render_encoder(2, false);
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    let stages = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "PIXEL_SRV -> NON_PIXEL_SRV promotion must upgrade wait to VERTEX; stages={stages:?}"
    );
}

#[test]
fn stage_precise_common_to_render_target_avoids_full_join_and_waits_at_fragment() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_STREAM_OUT,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);

    let f_join = order.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x1040_0001);
    let key_b = core::ptr::without_provenance::<c_void>(0x1040_0002);

    let e0 = make_render_encoder(1, false);
    let f0 = order.order_precise(&e0.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        !order.pending_full_join,
        "COMMON -> RENDER_TARGET under stage_precise must avoid pending_full_join"
    );

    let mut e1 = make_render_encoder(2, false);
    e1.base.writes[0] = key_a;
    e1.base.write_count = 1;
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    let stages = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_join)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "last_join_fence stays at VERTEX; stages={stages:?}"
    );
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "COMMON -> RENDER_TARGET WAR wait must wait at FRAGMENT; stages={stages:?}"
    );

    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_b,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_STREAM_OUT,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order.pending_full_join,
        "COMMON -> STREAM_OUT must still trigger pending_full_join"
    );
}

#[test]
fn stage_precise_asymmetric_transitive_dominance() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    // 1. `frag_wait` (`f_b`) dominating `vtx_wait` (`f_a`) must NOT eliminate `vtx_wait`.
    let mut order1 = OrderState::new(false);
    seed_order_handles(&mut order1);
    let _ = order1.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x1050_0001);
    let key_b = core::ptr::without_provenance::<c_void>(0x1050_0002);

    let mut e_a = make_render_encoder(1, false);
    e_a.base.writes[0] = key_a;
    e_a.base.write_count = 1;
    let f_a = order1.order_precise(&e_a.base, &[], false, false, false);
    order1.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    // `e_b` waits on `f_a` (via `active_raw[key_a]`), so `f_b` transitively dominates `f_a`.
    let mut e_b = make_render_encoder(2, false);
    e_b.base.writes[0] = key_b;
    e_b.base.write_count = 1;
    let f_b = order1.order_precise(&e_b.base, &[], false, false, false);
    assert!(order1.waits.contains(&f_a));
    order1.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_b,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    let e_c = make_render_encoder(3, false);
    let f_c = order1.order_precise(&e_c.base, &[], false, false, false);
    let stages1 = capture_render_fence_stages(&mut order1, f_c, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order1.fence_handles[usize::from(f_a)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "frag_wait dominating vtx_wait must NOT eliminate vtx_wait; stages={stages1:?}"
    );
    assert!(
        stages1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order1.fence_handles[usize::from(f_b)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "frag_wait f_b must remain at FRAGMENT; stages={stages1:?}"
    );

    // 2. `vtx_wait` (`f_y`) dominating `frag_wait` (`f_x`) MUST eliminate `frag_wait`.
    let mut order2 = OrderState::new(false);
    seed_order_handles(&mut order2);
    let _ = order2.order(None, true, false);
    let key_x = core::ptr::without_provenance::<c_void>(0x1050_0003);
    let key_y = core::ptr::without_provenance::<c_void>(0x1050_0004);

    let mut e_x = make_render_encoder(1, false);
    e_x.base.writes[0] = key_x;
    e_x.base.write_count = 1;
    let f_x = order2.order_precise(&e_x.base, &[], false, false, false);
    order2.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_x,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    // `e_y` waits on `f_x` (via `active_raw_frag[key_x]`), so `f_y` transitively dominates `f_x`.
    let mut e_y = make_render_encoder(2, false);
    e_y.base.writes[0] = key_y;
    e_y.base.write_count = 1;
    let f_y = order2.order_precise(&e_y.base, &[], false, false, false);
    assert!(order2.waits.contains(&f_x));
    order2.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_y,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    let e_z = make_render_encoder(3, false);
    let f_z = order2.order_precise(&e_z.base, &[], false, false, false);
    let stages2 = capture_render_fence_stages(&mut order2, f_z, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages2.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order2.fence_handles[usize::from(f_y)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "vtx_wait f_y must wait at VERTEX; stages={stages2:?}"
    );
    assert!(
        !stages2.iter().any(|&(t, fh, _)| {
            t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE && fh == order2.fence_handles[usize::from(f_x)]
        }),
        "vtx_wait dominating frag_wait must eliminate f_x; stages={stages2:?}"
    );
}

#[test]
fn stage_precise_fallbacks_to_before_stage() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let key_a = core::ptr::without_provenance::<c_void>(0x1060_0001);

    // 1. Direct order_precise fallbacks: `uav_writes`, `use_geometry`, `use_tessellation`, `stage_precise = false`.
    for (label, mut_enc, stage_precise, expected_before) in [
        (
            "uav_writes",
            (|r: &mut RenderEncoderData| r.uav_writes = true) as fn(&mut RenderEncoderData),
            true,
            WMT_RENDER_STAGE_VERTEX,
        ),
        (
            "use_geometry",
            (|r: &mut RenderEncoderData| r.use_geometry = true) as fn(&mut RenderEncoderData),
            true,
            WMT_RENDER_STAGE_PRE_RASTER,
        ),
        (
            "use_tessellation",
            (|r: &mut RenderEncoderData| r.use_tessellation = true) as fn(&mut RenderEncoderData),
            true,
            WMT_RENDER_STAGE_PRE_RASTER,
        ),
        (
            "stage_precise=false",
            (|_: &mut RenderEncoderData| {}) as fn(&mut RenderEncoderData),
            false,
            WMT_RENDER_STAGE_VERTEX,
        ),
    ] {
        let mut order = OrderState::new(false);
        seed_order_handles(&mut order);
        order.stage_precise = stage_precise;
        let _ = order.order(None, true, false);

        let mut e0 = make_render_encoder(1, false);
        e0.base.writes[0] = key_a;
        e0.base.write_count = 1;
        let f0 = order.order_precise(&e0.base, &[], false, false, false);
        order.advance_barriers(&BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key: key_a,
                before: D3D12_RESOURCE_STATE_RENDER_TARGET,
                after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });

        let mut e1 = make_render_encoder(2, false);
        mut_enc(&mut e1);
        let f1 = order.order_precise(&e1.base, &[], false, false, false);
        let stages = capture_render_fence_stages(&mut order, f1, expected_before);
        assert!(
            stages.contains(&(
                WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                order.fence_handles[usize::from(f0)],
                expected_before
            )),
            "{label} must fall back to {expected_before}; stages={stages:?}"
        );
    }

    // 2. `has_any_pre_tail` in `Queue::execute` clears `wait_stages` so `pre_fence` waits at `before`.
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let rt0 = make_test_rt_view(70, 0x7700);
    let rt1 = make_test_rt_view(70, 0x7701);
    let key_rt0 = rt0.descriptor_ptr();

    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    r0.base.writes[0] = key_rt0;
    r0.base.write_count = 1;

    let mut pre1 = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut r1 = make_render_encoder(1, false);
    init_test_render_rt(&mut r1, &rt1);
    r1.base.barriers = 1;
    r1.base.barriers_last = 1;
    r1.pre_head.next = MemPtr::from_ptr((&raw mut pre1).cast::<u8>());
    r1.pre_tail = (&raw mut pre1).cast::<WmtcmdBase>();
    r0.base.next = &raw mut r1.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 2;
    list.submission.barrier_count = 1;
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_rt0,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().clear());
    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let stages = RENDER_FENCE_STAGES.with(|v| v.borrow().clone());
    let c_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(stages.len(), 2);
    assert_eq!(c_ops.len(), 1);
    let pre_fence_handle = c_ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh)| fh)
        .expect("pre_tail compute update fence");
    assert!(
        stages[1].contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            pre_fence_handle,
            WMT_RENDER_STAGE_VERTEX
        )),
        "has_any_pre_tail render pass must wait on pre_fence at VERTEX; stages={:?}",
        stages[1]
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn stage_precise_aliasing_sets_pending_full_join_and_fences_all_encoders() {
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    // 1. Specific `before_key`/`after_key` Aliasing sets `pending_full_join` and fences Render at VERTEX.
    let _ = order.order(None, true, false);
    let before_render = core::ptr::without_provenance::<c_void>(0x2010_0001);
    let after_render = core::ptr::without_provenance::<c_void>(0x2010_0002);

    let mut e0 = make_render_encoder(1, false);
    e0.base.writes[0] = before_render;
    e0.base.write_count = 1;
    let f0 = order.order_precise(&e0.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Aliasing {
            before_key: before_render,
            after_key: after_render,
            after_uav: false,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);

    let mut e1 = make_render_encoder(2, false);
    e1.base.writes[0] = after_render;
    e1.base.write_count = 1;
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    assert!(!order.pending_full_join);
    let stages1 = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "Aliasing -> Render must wait on prior writer at VERTEX; stages={stages1:?}"
    );
    assert!(
        !stages1.iter().any(|&(t, fh, st)| {
            t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE
                && fh == order.fence_handles[usize::from(f0)]
                && st == WMT_RENDER_STAGE_FRAGMENT
        }),
        "Aliasing -> Render must NOT defer wait to FRAGMENT; stages={stages1:?}"
    );

    // 2. Wildcard `before_key: ptr::null()` Aliasing sets `pending_full_join` and fences Render at VERTEX.
    let _ = order.order(None, true, false);
    let before_wild = core::ptr::without_provenance::<c_void>(0x2010_0003);
    let after_wild = core::ptr::without_provenance::<c_void>(0x2010_0004);
    let mut e_w0 = make_render_encoder(3, false);
    e_w0.base.writes[0] = before_wild;
    e_w0.base.write_count = 1;
    let f_w0 = order.order_precise(&e_w0.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Aliasing {
            before_key: ptr::null(),
            after_key: after_wild,
            after_uav: false,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);
    let mut e_w1 = make_render_encoder(4, false);
    e_w1.base.writes[0] = after_wild;
    e_w1.base.write_count = 1;
    let f_w1 = order.order_precise(&e_w1.base, &[], false, false, false);
    let stages_w1 = capture_render_fence_stages(&mut order, f_w1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages_w1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_w0)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "Wildcard Aliasing -> Render must wait on prior writer at VERTEX; stages={stages_w1:?}"
    );

    // 3. Aliasing (specific and wildcard) followed by Blit fences against prior writers.
    let _ = order.order(None, true, false);
    let before_read = core::ptr::without_provenance::<c_void>(0x2010_0005);
    let after_read = core::ptr::without_provenance::<c_void>(0x2010_0006);
    let mut e2 = make_render_encoder(5, false);
    e2.base.writes[0] = before_read;
    e2.base.write_count = 1;
    let f2 = order.order_precise(&e2.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 3,
        kind: BarrierEventKind::Aliasing {
            before_key: before_read,
            after_key: after_read,
            after_uav: false,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);
    let mut b_read = make_blit_encoder(6);
    b_read.reads[0] = after_read;
    b_read.read_count = 1;
    let _f_br = order.order_precise(&b_read.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f2),
        "Blit reading after_key after Aliasing must wait on f2; waits={:?}",
        order.waits
    );

    let _ = order.order(None, true, false);
    let before_blit = core::ptr::without_provenance::<c_void>(0x2010_0007);
    let after_blit = core::ptr::without_provenance::<c_void>(0x2010_0008);
    let mut e3 = make_render_encoder(7, false);
    e3.base.writes[0] = before_blit;
    e3.base.write_count = 1;
    let f3 = order.order_precise(&e3.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 4,
        kind: BarrierEventKind::Aliasing {
            before_key: ptr::null(),
            after_key: after_blit,
            after_uav: false,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);
    let mut b_write = make_blit_encoder(8);
    b_write.base.writes[0] = after_blit;
    b_write.base.write_count = 1;
    let _f_bw = order.order_precise(&b_write.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f3),
        "Blit writing after_key after wildcard Aliasing must wait on f3; waits={:?}",
        order.waits
    );

    // 4. Aliasing (specific `after_uav: true` and wildcard `before_key: ptr::null()`) followed by Compute fences against prior writers.
    let _ = order.order(None, true, false);
    let before_uav = core::ptr::without_provenance::<c_void>(0x2010_0009);
    let after_uav = core::ptr::without_provenance::<c_void>(0x2010_000A);
    let mut e4 = make_render_encoder(9, false);
    e4.base.writes[0] = before_uav;
    e4.base.write_count = 1;
    let f4 = order.order_precise(&e4.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 5,
        kind: BarrierEventKind::Aliasing {
            before_key: before_uav,
            after_key: after_uav,
            after_uav: true,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);
    let mut c4 = EncoderData::new(EncoderType::Compute, 10);
    c4.position = 10;
    c4.writes_unknown = false;
    let _f_c4 = order.order_precise(&c4, &[], false, false, false);
    assert!(
        order.waits.contains(&f4),
        "Compute after Aliasing(after_uav=true) must wait on f4; waits={:?}",
        order.waits
    );

    let _ = order.order(None, true, false);
    let before_compute = core::ptr::without_provenance::<c_void>(0x2010_000B);
    let after_compute = core::ptr::without_provenance::<c_void>(0x2010_000C);
    let mut e5 = make_render_encoder(11, false);
    e5.base.writes[0] = before_compute;
    e5.base.write_count = 1;
    let f5 = order.order_precise(&e5.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 6,
        kind: BarrierEventKind::Aliasing {
            before_key: ptr::null(),
            after_key: after_compute,
            after_uav: false,
        },
        compute_scope: 0,
    });
    assert!(order.pending_full_join);
    let mut c5 = EncoderData::new(EncoderType::Compute, 12);
    c5.position = 12;
    c5.writes_unknown = false;
    let _f_c5 = order.order_precise(&c5, &[], false, false, false);
    assert!(
        order.waits.contains(&f5),
        "Compute after wildcard Aliasing must wait on f5; waits={:?}",
        order.waits
    );
}

#[test]
fn stage_precise_texture_non_pixel_srv_respects_vs_reads_texture() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let _ = order.order(None, true, false);
    let key_tex = core::ptr::without_provenance::<c_void>(0x2020_0001);
    let key_buf = core::ptr::without_provenance::<c_void>(0x2020_0002);
    let key_tex_gen = core::ptr::without_provenance::<c_void>(0x2020_0003);
    let key_buf_gen = core::ptr::without_provenance::<c_void>(0x2020_0004);

    // 1. Texture (`is_texture: true`) RT -> PIXEL_SRV | NON_PIXEL_SRV routes to `active_raw_tex`:
    //    `vs_reads_texture == false` waits at FRAGMENT, `vs_reads_texture == true` waits at VERTEX.
    let mut e0 = make_render_encoder(1, false);
    e0.base.writes[0] = key_tex;
    e0.base.write_count = 1;
    let f0 = order.order_precise(&e0.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_tex,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw_tex.contains_key(&key_tex));
    assert!(!order.active_raw.contains_key(&key_tex));

    let e1 = make_render_encoder(2, false);
    let f1 = order.order_precise(&e1.base, &[], false, false, false);
    let stages1 = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages1.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "is_texture=true with vs_reads_texture=false must wait at FRAGMENT; stages={stages1:?}"
    );

    let mut e2 = make_render_encoder(3, false);
    e2.vs_reads_texture = true;
    let f2 = order.order_precise(&e2.base, &[], false, false, false);
    assert!(order.wait_stages.contains(&0));
    let stages2 = capture_render_fence_stages(&mut order, f2, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages2.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "is_texture=true with vs_reads_texture=true must wait at VERTEX (0); stages={stages2:?}"
    );

    // 2. Buffer (`is_texture: false`) RT -> PIXEL_SRV | NON_PIXEL_SRV routes to `active_raw`:
    //    waits at VERTEX even when `vs_reads_texture == false`.
    let _ = order.order(None, true, false);
    let mut e3 = make_render_encoder(4, false);
    e3.base.writes[0] = key_buf;
    e3.base.write_count = 1;
    let f3 = order.order_precise(&e3.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_buf,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw.contains_key(&key_buf));
    assert!(!order.active_raw_tex.contains_key(&key_buf));

    let e4 = make_render_encoder(5, false);
    let f4 = order.order_precise(&e4.base, &[], false, false, false);
    assert!(order.wait_stages.contains(&0));
    let stages4 = capture_render_fence_stages(&mut order, f4, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages4.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f3)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "is_texture=false with vs_reads_texture=false must wait at VERTEX (0); stages={stages4:?}"
    );

    // 3. Texture (`is_texture: true`) RT -> GENERIC_READ routes to `active_raw_tex`:
    //    `vs_reads_texture == false` waits at FRAGMENT, `vs_reads_texture == true` waits at VERTEX.
    let _ = order.order(None, true, false);
    let mut e5 = make_render_encoder(6, false);
    e5.base.writes[0] = key_tex_gen;
    e5.base.write_count = 1;
    let f5 = order.order_precise(&e5.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 3,
        kind: BarrierEventKind::Transition {
            key: key_tex_gen,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_GENERIC_READ,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw_tex.contains_key(&key_tex_gen));
    assert!(!order.active_raw.contains_key(&key_tex_gen));

    let e6 = make_render_encoder(7, false);
    let f6 = order.order_precise(&e6.base, &[], false, false, false);
    let stages6 = capture_render_fence_stages(&mut order, f6, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages6.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f5)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "is_texture=true GENERIC_READ with vs_reads_texture=false must wait at FRAGMENT; stages={stages6:?}"
    );

    let mut e7 = make_render_encoder(8, false);
    e7.vs_reads_texture = true;
    let f7 = order.order_precise(&e7.base, &[], false, false, false);
    assert!(order.wait_stages.contains(&0));
    let stages7 = capture_render_fence_stages(&mut order, f7, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages7.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f5)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "is_texture=true GENERIC_READ with vs_reads_texture=true must wait at VERTEX (0); stages={stages7:?}"
    );

    // 4. Buffer (`is_texture: false`) RT -> GENERIC_READ routes to `active_raw`:
    //    waits at VERTEX even when `vs_reads_texture == false`.
    let _ = order.order(None, true, false);
    let mut e8 = make_render_encoder(9, false);
    e8.base.writes[0] = key_buf_gen;
    e8.base.write_count = 1;
    let f8 = order.order_precise(&e8.base, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 4,
        kind: BarrierEventKind::Transition {
            key: key_buf_gen,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_GENERIC_READ,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    assert!(order.active_raw.contains_key(&key_buf_gen));
    assert!(!order.active_raw_tex.contains_key(&key_buf_gen));

    let e9 = make_render_encoder(10, false);
    let f9 = order.order_precise(&e9.base, &[], false, false, false);
    assert!(order.wait_stages.contains(&0));
    let stages9 = capture_render_fence_stages(&mut order, f9, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages9.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f8)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "is_texture=false GENERIC_READ with vs_reads_texture=false must wait at VERTEX (0); stages={stages9:?}"
    );
}

#[test]
fn prune_color_actions_prunes_unwritten_load_store_and_preserves_protected_slots() {
    use winemetal_wire::{
        WMT_LOAD_ACTION_CLEAR, WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_DONT_CARE, WMT_STORE_ACTION_STORE,
    };

    use super::prune_color_actions;

    let make_info = || {
        let mut info = empty_render_pass_info();
        for (idx, c) in info.colors.iter_mut().enumerate() {
            c.texture = 0x1000 + idx as u64;
        }
        // Slot 0: unwritten (LOAD, STORE) -> pruned to (DONT_CARE, DONT_CARE).
        info.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
        info.colors[0].store_action = WMT_STORE_ACTION_STORE;
        // Slot 1: unwritten (LOAD, DONT_CARE) -> pruned to (DONT_CARE, DONT_CARE).
        info.colors[1].load_action = WMT_LOAD_ACTION_LOAD;
        info.colors[1].store_action = WMT_STORE_ACTION_DONT_CARE;
        // Slot 2: written bit set -> preserved.
        info.colors[2].load_action = WMT_LOAD_ACTION_LOAD;
        info.colors[2].store_action = WMT_STORE_ACTION_STORE;
        // Slot 3: (CLEAR, STORE) -> preserved (clear + store).
        info.colors[3].load_action = WMT_LOAD_ACTION_CLEAR;
        info.colors[3].store_action = WMT_STORE_ACTION_STORE;
        // Slot 4: (DONT_CARE, STORE) discard side-effect -> preserved.
        info.colors[4].load_action = WMT_LOAD_ACTION_DONT_CARE;
        info.colors[4].store_action = WMT_STORE_ACTION_STORE;
        // Slot 5: MSAA resolve target present -> preserved.
        info.colors[5].load_action = WMT_LOAD_ACTION_LOAD;
        info.colors[5].store_action = WMT_STORE_ACTION_STORE;
        info.colors[5].resolve_texture = 0x2005;
        // Slot 6: texture == 0 -> untouched.
        info.colors[6].texture = 0;
        info.colors[6].load_action = WMT_LOAD_ACTION_LOAD;
        info.colors[6].store_action = WMT_STORE_ACTION_STORE;
        info
    };

    let written_mask = 1u8 << 2;

    // `allow_prune == false` leaves all slots untouched.
    let mut no_prune = make_info();
    prune_color_actions(&mut no_prune, written_mask, false, false);
    assert_eq!(no_prune.colors[0].load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(no_prune.colors[0].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(no_prune.colors[1].load_action, WMT_LOAD_ACTION_LOAD);

    // `suspending_or_resuming == true` leaves all slots untouched.
    let mut suspended = make_info();
    prune_color_actions(&mut suspended, written_mask, true, true);
    assert_eq!(suspended.colors[0].load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(suspended.colors[0].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(suspended.colors[1].load_action, WMT_LOAD_ACTION_LOAD);

    // Normal prune: slots 0 and 1 prune; slots 2..=6 remain untouched.
    let mut info = make_info();
    prune_color_actions(&mut info, written_mask, false, true);
    assert_eq!(info.colors[0].load_action, WMT_LOAD_ACTION_DONT_CARE);
    assert_eq!(info.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(info.colors[1].load_action, WMT_LOAD_ACTION_DONT_CARE);
    assert_eq!(info.colors[1].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(info.colors[2].load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(info.colors[2].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(info.colors[3].load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info.colors[3].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(info.colors[4].load_action, WMT_LOAD_ACTION_DONT_CARE);
    assert_eq!(info.colors[4].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(info.colors[5].load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(info.colors[5].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(info.colors[6].load_action, WMT_LOAD_ACTION_LOAD);
    assert_eq!(info.colors[6].store_action, WMT_STORE_ACTION_STORE);
}

#[test]
fn order_precise_upscale_passthrough_reuses_single_frontier_and_rejects_multi_frontier() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.order_precise);

    let color = make_test_rt_view(70, 0xE001);
    let output = make_test_rt_view(70, 0xE002);
    let other = make_test_rt_view(70, 0xE003);

    // 1. Single live frontier `f0`, plus `pending_full_join = true`: passthrough reuses `f0`.
    let mut b0 = make_blit_encoder(0);
    b0.base.join = true;
    b0.base.writes[0] = color.descriptor_ptr();
    b0.base.write_count = 1;
    let f0 = order.order_precise(&b0.base, &[], false, false, false);
    assert_eq!(order.frontier_dag.len(), 1);
    let seq_before = order.slot_seq[usize::from(f0)];
    order.pending_full_join = true;

    let mut up = make_upscale_encoder(1, false);
    up.color = Some(color);
    up.output = Some(output.clone());

    assert_eq!(
        order.try_order_precise_upscale_passthrough(&up.base),
        Some(f0)
    );
    assert_eq!(order.slot_seq[usize::from(f0)], seq_before + 1);
    assert!(!order.pending_full_join);
    assert_eq!(order.waits, [] as [u16; 0]);
    let writer = order
        .last_writer
        .get(&output.descriptor_ptr())
        .copied()
        .expect("up.output must be recorded in last_writer");
    assert_eq!(writer.fence, f0);
    assert_eq!(writer.seq, seq_before + 1);

    // Subsequent reader of `up.output` waits on `f0`.
    let mut reader = make_blit_encoder(2);
    reader.reads[0] = output.descriptor_ptr();
    reader.read_count = 1;
    let f_read = order.order_precise(&reader.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f0),
        "reader of upscale output must wait on reused fence f0"
    );

    // 2. Two independent frontiers (`frontier_dag.len() == 2`):
    //    (a) when `up` depends on only `f_read` (not `f_indep`), passthrough reuses `f_read`,
    //        advances `slot_seq[f_read]` / `frontier_dag` to a fresh `fence_seq`, and preserves
    //        `f_indep` on `frontier_dag`.
    let mut independent = make_blit_encoder(3);
    independent.base.writes[0] = other.descriptor_ptr();
    independent.base.write_count = 1;
    let f_indep = order.order_precise(&independent.base, &[], false, false, false);
    assert_ne!(f_indep, f_read);
    assert_eq!(order.frontier_dag.len(), 2);
    let seq_multi_before = order.slot_seq[usize::from(f_read)];
    assert_eq!(
        order.try_order_precise_upscale_passthrough(&up.base),
        Some(f_read)
    );
    let expected_seq = order.fence_seq;
    assert!(expected_seq > seq_multi_before);
    assert_eq!(order.slot_seq[usize::from(f_read)], expected_seq);
    assert_eq!(order.frontier_dag.len(), 2);
    assert!(order.frontier_dag.iter().any(|fe| {
        fe.fence == f_read
            && fe.seq == expected_seq
            && fe.cov[super::order::EncoderClass::Compute as usize] == expected_seq
    }));
    assert!(order.frontier_dag.iter().any(|fe| fe.fence == f_indep));
    let multi_writer = order
        .last_writer
        .get(&output.descriptor_ptr())
        .copied()
        .expect("up.output must be recorded in last_writer");
    assert_eq!(
        multi_writer,
        super::order::FenceRef {
            fence: f_read,
            seq: expected_seq,
        }
    );
    assert_eq!(order.prev_encoder_ref, Some(multi_writer));

    //    (b) if another live frontier entry (`f_indep`) reaches `f_read`, concurrent `MTLFence`
    //        reuse is unsafe and passthrough returns `None`.
    let rf = usize::from(f_read);
    order.slot_reach[usize::from(f_indep)][rf / 64] |= 1u64 << (rf % 64);
    assert_eq!(order.try_order_precise_upscale_passthrough(&up.base), None);
    order.slot_reach[usize::from(f_indep)][rf / 64] &= !(1u64 << (rf % 64));

    // 3. When `up` depends on BOTH `f_read` and `f_indep` (`waits.len() == 2`), passthrough returns `None`.
    up.exposure = Some(other);
    assert_eq!(order.try_order_precise_upscale_passthrough(&up.base), None);
}

#[test]
fn execute_splices_pre_tail_under_order_precise() {
    use winemetal_wire::{WMT_COMPUTE_COMMAND_SET_PSO, WmtcmdComputeSetpso};

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);
    let (order_precise, merge_precise_on) = {
        let commit = queue.commit.lock().expect("commit");
        (
            commit.order.order_precise,
            matches!(commit.merge.order_precise, super::merge::OrderPrecise::On),
        )
    };
    assert!(order_precise);
    assert!(merge_precise_on);

    let rt0 = make_test_rt_view(70, 0xF100);
    let mut r0 = make_render_encoder(0, false);
    init_test_render_rt(&mut r0, &rt0);
    let mut r1 = make_render_encoder(1, false);
    init_test_render_rt(&mut r1, &rt0);

    let mut pre1 = WmtcmdComputeSetpso {
        r#type: WMT_COMPUTE_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr::NULL,
        pso: 0xC0DE,
        threadgroup_size: winemetal_wire::WMTSize {
            width: 4,
            height: 1,
            depth: 1,
        },
    };
    r1.pre_head.next = MemPtr::from_ptr((&raw mut pre1).cast::<u8>());
    r1.pre_tail = (&raw mut pre1).cast::<WmtcmdBase>();
    r0.base.next = &raw mut r1.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut r0.base;
    list.submission.encoder_count = 2;

    RENDER_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    assert_eq!(
        RENDER_FENCE_OPS.with(|v| v.borrow().len()),
        1,
        "order_precise must merge Render0 + Render1(pre_tail) into 1 render encoder"
    );
    assert_eq!(
        pre1.next.ptr, 0,
        "spliced pre_tail.next must be restored to NULL"
    );

    drop(queue);
    // SAFETY: `dev` was allocated by `Box::into_raw(Device::new_dummy())`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn order_precise_alloc_pre_fence_skips_wrap_drain_when_slot_retired_and_drains_when_live() {
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.order_precise);
    let _ = order.order(None, true, false);

    let key_live = core::ptr::without_provenance::<c_void>(0xF201);
    let key_render = core::ptr::without_provenance::<c_void>(0xF202);

    // 1. Seed a live frontier on `f0` and a second render frontier `render_fence`, then advance
    //    `next_fence` across 512 slots back to a retired slot (`slot_seq <= last_join_seq`).
    let mut b0 = make_blit_encoder(1);
    b0.base.writes[0] = key_live;
    b0.base.write_count = 1;
    let f0 = order.order_precise(&b0.base, &[], false, false, false);

    let mut r0 = make_render_encoder(2, false);
    r0.base.writes[0] = key_render;
    r0.base.write_count = 1;
    let render_fence = order.order_precise(&r0.base, &[], false, false, false);
    assert_eq!(order.frontier_dag.len(), 2);

    // Pick a retired fence slot (`slot_seq <= last_join_seq`) even though
    // `fence_group + 1 >= group`.
    let retired_slot = usize::from(render_fence) + 1;
    order.next_fence = u16::try_from(retired_slot).expect("slot fits u16");
    order.slot_seq[retired_slot] = order.last_join_seq;
    order.fence_group[retired_slot] = order.group;
    order.waits.clear();

    let _pre_retired = order.alloc_pre_fence(render_fence, 2);
    assert_eq!(
        order.waits,
        [] as [u16; 0],
        "retired slot under order_precise must NOT trigger spurious full-frontier drain"
    );
    assert_eq!(order.frontier_dag.len(), 2);
    assert!(order.frontier_dag.iter().any(|fe| fe.fence == f0));

    // 2. When `slot_seq[next_fence] > last_join_seq`, `alloc_pre_fence` drains `frontier_dag`.
    let live_slot = retired_slot + 1;
    order.next_fence = u16::try_from(live_slot).expect("slot fits u16");
    order.slot_seq[live_slot] = order.last_join_seq + 1;
    let _pre_live = order.alloc_pre_fence(render_fence, 3);
    assert!(
        order.waits.contains(&f0),
        "live slot collision under order_precise must drain unrelated frontier f0 into waits"
    );
}

#[test]
fn order_precise_simultaneous_transition_stage_splits_without_full_join() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.order_precise);
    assert!(order.stage_precise);
    let _ = order.order(None, true, false);

    let key_sim = core::ptr::without_provenance::<c_void>(0xF301);

    let mut r0 = make_render_encoder(1, false);
    r0.base.writes[0] = key_sim;
    r0.base.write_count = 1;
    let f0 = order.order_precise(&r0.base, &[], false, false, false);

    // 1. RENDER_TARGET -> PIXEL_SHADER_RESOURCE via `SimultaneousTransition`:
    //    must NOT set `pending_full_join`, and subsequent render pass waits at FRAGMENT.
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::SimultaneousTransition {
            key: key_sim,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(!order.pending_full_join);

    let r1 = make_render_encoder(1, false);
    let f1 = order.order_precise(&r1.base, &[], false, false, false);
    let stages = capture_render_fence_stages(&mut order, f1, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f0)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "SimultaneousTransition RT->PSR must wait at FRAGMENT; stages={stages:?}"
    );

    // 2. Also ensure a Compute frontier wait is fenced on `PIXEL_SHADER_RESOURCE -> RENDER_TARGET`
    //    via `SimultaneousTransition` without setting `pending_full_join`.
    let mut comp = EncoderData::new(EncoderType::Compute, 2);
    comp.writes_unknown = false;
    let f_comp = order.order_precise(&comp, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::SimultaneousTransition {
            key: key_sim,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(!order.pending_full_join);

    let mut r2 = make_render_encoder(3, false);
    r2.base.writes[0] = key_sim;
    r2.base.write_count = 1;
    let _f2 = order.order_precise(&r2.base, &[], false, false, false);
    assert!(
        order.waits.contains(&f_comp),
        "SimultaneousTransition PSR->RT must fence prior Compute frontier reader"
    );
}

#[test]
fn order_precise_compute_skips_active_raw_frag_and_fences_uav_psr_uav_war() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    // 1. `EncoderType::Compute` does NOT wait on `active_raw_frag` or `active_uav_raw_frag`.
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    let _ = order.order(None, true, false);
    let key_rt = core::ptr::without_provenance::<c_void>(0xF401);
    let key_uav = core::ptr::without_provenance::<c_void>(0xF402);

    let mut r_rt = make_render_encoder(1, false);
    r_rt.base.writes[0] = key_rt;
    r_rt.base.write_count = 1;
    let f_rt = order.order_precise(&r_rt.base, &[], false, false, false);

    let mut r_uav = make_render_encoder(2, false);
    r_uav.uav_writes = true;
    let f_uav = order.order_precise(&r_uav.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_rt,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_uav,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(!order.active_raw_frag.is_empty());
    assert!(order.active_uav_raw_frag.iter().any(|r| r.fence == f_uav));

    let mut comp = EncoderData::new(EncoderType::Compute, 2);
    comp.writes_unknown = false;
    let _f_comp = order.order_precise(&comp, &[], false, false, false);
    assert!(
        !order.waits.contains(&f_rt),
        "Compute must NOT wait on active_raw_frag"
    );
    assert!(
        !order.waits.contains(&f_uav),
        "Compute must NOT wait on active_uav_raw_frag"
    );

    // 2. `UAV -> PIXEL_SHADER_RESOURCE -> UAV` with zero readers still fences `Compute2`
    //    behind `Compute1` via `active_uav_war`.
    let mut order2 = OrderState::new(false);
    seed_order_handles(&mut order2);
    let _ = order2.order(None, true, false);
    let key_buf = core::ptr::without_provenance::<c_void>(0xF403);

    let mut comp1 = EncoderData::new(EncoderType::Compute, 1);
    comp1.writes_unknown = false;
    let f_c1 = order2.order_precise(&comp1, &[], false, false, false);

    order2.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_buf,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    order2.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_buf,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });
    assert!(
        order2.active_uav_war.iter().any(|r| r.fence == f_c1),
        "UAV->PSR->UAV with zero readers must populate active_uav_war with Compute1"
    );

    let mut comp2 = EncoderData::new(EncoderType::Compute, 1);
    comp2.writes_unknown = false;
    let _f_c2 = order2.order_precise(&comp2, &[], false, false, false);
    assert!(
        order2.waits.contains(&f_c1),
        "Compute2 after UAV->PSR->UAV must wait on Compute1"
    );
}

#[test]
fn stage_precise_splits_vertex_and_fragment_across_has_any_pre_tail() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    // 1. `OrderState::order_precise` keeps `use_stage_split` active on `pre_tail` render passes
    //    and splits `INDIRECT_ARGUMENT` (`wait_stage = 0`) vs `PIXEL_SHADER_RESOURCE` (`FRAGMENT`).
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.order_precise);
    assert!(order.stage_precise);

    let mut init_blit = make_blit_encoder(0);
    init_blit.base.join = true;
    let _f_init = order.order_precise(&init_blit.base, &[], false, false, false);

    let key_srv = core::ptr::without_provenance::<c_void>(0xF501);
    let key_icb = core::ptr::without_provenance::<c_void>(0xF502);

    let mut prod_srv = make_render_encoder(1, false);
    prod_srv.base.writes[0] = key_srv;
    prod_srv.base.write_count = 1;
    let f_srv = order.order_precise(&prod_srv.base, &[], false, false, false);

    let mut prod_icb = EncoderData::new(EncoderType::Compute, 2);
    prod_icb.writes_unknown = false;
    prod_icb.writes[0] = key_icb;
    prod_icb.write_count = 1;
    let f_icb = order.order_precise(&prod_icb, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_srv,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_icb,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    let mut pre_cmd = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut r_pre = make_render_encoder(3, false);
    r_pre.pre_tail = (&raw mut pre_cmd).cast::<WmtcmdBase>();
    let f_render = order.order_precise(&r_pre.base, &[], false, false, false);
    assert_eq!(order.waits.len(), order.wait_stages.len());
    let idx_icb = order
        .waits
        .iter()
        .position(|&f| f == f_icb)
        .expect("f_icb in waits");
    let idx_srv = order
        .waits
        .iter()
        .position(|&f| f == f_srv)
        .expect("f_srv in waits");
    assert_eq!(order.wait_stages[idx_icb], 0);
    assert_eq!(order.wait_stages[idx_srv], WMT_RENDER_STAGE_FRAGMENT);
    let _ = f_render;

    // 2. End-to-end `Queue::execute`: ICB resolver compute pass waits only on `f_icb` (NOT
    //    `f_srv`), and the render encoder waits on `pre_fence` at VERTEX and `f_srv` at FRAGMENT.
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let rt_srv = make_test_rt_view(70, 0xF510);
    let rt_final = make_test_rt_view(70, 0xF511);
    let key_rt_srv = rt_srv.descriptor_ptr();
    let key_icb_exec = core::ptr::without_provenance::<c_void>(0xF512);

    let mut e_init = make_blit_encoder(0);
    e_init.base.join = true;

    let mut e_srv = make_render_encoder(1, false);
    init_test_render_rt(&mut e_srv, &rt_srv);
    e_srv.base.writes[0] = key_rt_srv;
    e_srv.base.write_count = 1;

    let mut icb_cmd = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut e_icb = crate::encoder::ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 2),
        cmd_head: winemetal_wire::WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut icb_cmd).cast::<u8>()),
        },
        cmd_tail: (&raw mut icb_cmd).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    e_icb.base.writes_unknown = false;
    e_icb.base.writes[0] = key_icb_exec;
    e_icb.base.write_count = 1;

    let mut pre_exec = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut e_draw = make_render_encoder(3, false);
    init_test_render_rt(&mut e_draw, &rt_final);
    e_draw.base.barriers = 1;
    e_draw.base.barriers_last = 2;
    e_draw.pre_head.next = MemPtr::from_ptr((&raw mut pre_exec).cast::<u8>());
    e_draw.pre_tail = (&raw mut pre_exec).cast::<WmtcmdBase>();

    e_init.base.next = &raw mut e_srv.base;
    e_srv.base.next = &raw mut e_icb.base;
    e_icb.base.next = &raw mut e_draw.base;

    let mut list = List::new_closed(ptr::null_mut());
    list.submission.entry = &raw mut e_init.base;
    list.submission.encoder_count = 4;
    list.submission.barrier_count = 2;
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_rt_srv,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    list.submission.barrier_events.push(BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_icb_exec,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().clear());
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    queue.execute(&[&list]);
    RECORD_FENCES.with(|c| c.set(false));

    let r_stages = RENDER_FENCE_STAGES.with(|v| v.borrow().clone());
    let c_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
    assert_eq!(r_stages.len(), 2);
    assert_eq!(c_ops.len(), 2);

    let f_srv_handle = r_stages[0]
        .iter()
        .find(|&&(t, _, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh, _)| fh)
        .expect("producer SRV render update fence");
    let f_icb_handle = c_ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh)| fh)
        .expect("producer ICB compute update fence");
    let pre_fence_handle = c_ops[1]
        .iter()
        .find(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh)| fh)
        .expect("resolver pre_fence update");

    assert!(
        c_ops[1].contains(&(WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE, f_icb_handle)),
        "ICB resolver compute pass must wait on f_icb; c_ops={:?}",
        c_ops[1]
    );
    assert!(
        !c_ops[1].contains(&(WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE, f_srv_handle)),
        "ICB resolver compute pass must NOT wait on f_srv; c_ops={:?}",
        c_ops[1]
    );
    assert!(
        r_stages[1].contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            pre_fence_handle,
            WMT_RENDER_STAGE_VERTEX
        )),
        "Render encoder must wait on pre_fence at VERTEX; stages={:?}",
        r_stages[1]
    );
    assert!(
        r_stages[1].contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            f_srv_handle,
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "Render encoder must wait on f_srv at FRAGMENT; stages={:?}",
        r_stages[1]
    );

    drop(list);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn stage_precise_keyed_uav_barrier_and_srv_transition_waits_at_frag_only() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let f_init = order.order(None, true, false);
    let key_uav = core::ptr::without_provenance::<c_void>(0x3030_0001);

    let mut c1 = EncoderData::new(EncoderType::Compute, 1);
    c1.writes_unknown = false;
    let f_c1 = order.order_precise(&c1, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Uav {
            key: key_uav,
            simultaneous: false,
        },
        compute_scope: 0,
    });
    assert!(order.active_uav_barrier_raw.iter().any(|r| r.fence == f_c1));
    assert_eq!(order.active_uav_raw, []);

    let mut c2 = EncoderData::new(EncoderType::Compute, 2);
    c2.writes_unknown = false;
    let f_c2 = order.order_precise(&c2, &[], false, false, false);
    assert!(order.waits.contains(&f_c1));

    order.advance_barriers(&BarrierEvent {
        barrier_id: 2,
        kind: BarrierEventKind::Transition {
            key: key_uav,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: 0,
    });

    let r_srv = make_render_encoder(3, false);
    let f_r = order.order_precise(&r_srv.base, &[], false, false, false);
    assert!(
        order
            .waits
            .iter()
            .zip(order.wait_stages.iter())
            .all(|(&f, &s)| s != 0 || f == f_init),
        "pure-SRV Render must not wait on Compute at VERTEX; waits={:?}, stages={:?}",
        order.waits,
        order.wait_stages
    );
    assert!(
        order
            .waits
            .iter()
            .zip(order.wait_stages.iter())
            .any(|(&f, &s)| f == f_c2 && s == WMT_RENDER_STAGE_FRAGMENT),
        "pure-SRV Render must wait on Compute2 at FRAGMENT; waits={:?}, stages={:?}",
        order.waits,
        order.wait_stages
    );
    let stages = capture_render_fence_stages(&mut order, f_r, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_c2)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "expected Compute2 wait at FRAGMENT; stages={stages:?}"
    );
    assert!(
        !stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_c1)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "must not wait on Compute1 at VERTEX; stages={stages:?}"
    );
}

#[test]
fn stage_precise_keyed_uav_barrier_ps_reads_uav_waits_at_frag_only() {
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let f_init = order.order(None, true, false);
    let key_uav = core::ptr::without_provenance::<c_void>(0x3030_0002);

    let mut comp = EncoderData::new(EncoderType::Compute, 1);
    comp.writes_unknown = false;
    let f_comp = order.order_precise(&comp, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Uav {
            key: key_uav,
            simultaneous: false,
        },
        compute_scope: 0,
    });

    let mut r_ps_uav = make_render_encoder(2, false);
    r_ps_uav.ps_reads_uav = true;
    r_ps_uav.pre_raster_reads_uav = false;
    let f_r = order.order_precise(&r_ps_uav.base, &[], false, false, false);
    assert!(
        order
            .waits
            .iter()
            .zip(order.wait_stages.iter())
            .all(|(&f, &s)| s != 0 || f == f_init)
    );
    assert!(
        order
            .waits
            .iter()
            .zip(order.wait_stages.iter())
            .any(|(&f, &s)| f == f_comp && s == WMT_RENDER_STAGE_FRAGMENT)
    );
    let stages = capture_render_fence_stages(&mut order, f_r, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_comp)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "ps_reads_uav Render must wait at FRAGMENT; stages={stages:?}"
    );
}

#[test]
fn stage_precise_keyed_uav_barrier_pre_raster_reads_uav_waits_at_vertex() {
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let _ = order.order(None, true, false);
    let key_uav = core::ptr::without_provenance::<c_void>(0x3030_0003);

    let mut comp = EncoderData::new(EncoderType::Compute, 1);
    comp.writes_unknown = false;
    let f_comp = order.order_precise(&comp, &[], false, false, false);
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Uav {
            key: key_uav,
            simultaneous: false,
        },
        compute_scope: 0,
    });

    let mut r_pre_uav = make_render_encoder(2, false);
    r_pre_uav.pre_raster_reads_uav = true;
    let f_r = order.order_precise(&r_pre_uav.base, &[], false, false, false);
    assert!(
        order
            .waits
            .iter()
            .zip(order.wait_stages.iter())
            .any(|(&f, &s)| f == f_comp && s == 0)
    );
    let stages = capture_render_fence_stages(&mut order, f_r, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_comp)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "pre_raster_reads_uav Render must wait at VERTEX; stages={stages:?}"
    );
}

#[test]
fn stage_precise_simultaneous_or_null_uav_barrier_waits_at_vertex() {
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let key_sim = core::ptr::without_provenance::<c_void>(0x3030_0004);
    for (barrier_idx, barrier_key) in [(1, key_sim), (2, ptr::null())] {
        let mut order = OrderState::new(false);
        seed_order_handles(&mut order);
        assert!(order.stage_precise);

        let _ = order.order(None, true, false);
        let mut comp = EncoderData::new(EncoderType::Compute, 1);
        comp.writes_unknown = false;
        let f_comp = order.order_precise(&comp, &[], false, false, false);
        order.advance_barriers(&BarrierEvent {
            barrier_id: barrier_idx,
            kind: BarrierEventKind::Uav {
                key: barrier_key,
                simultaneous: true,
            },
            compute_scope: 0,
        });
        assert!(order.active_uav_raw.iter().any(|r| r.fence == f_comp));

        let r_srv = make_render_encoder(2, false);
        let f_r = order.order_precise(&r_srv.base, &[], false, false, false);
        assert!(
            order
                .waits
                .iter()
                .zip(order.wait_stages.iter())
                .any(|(&f, &s)| f == f_comp && s == 0)
        );
        let stages = capture_render_fence_stages(&mut order, f_r, WMT_RENDER_STAGE_VERTEX);
        assert!(
            stages.contains(&(
                WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                order.fence_handles[usize::from(f_comp)],
                WMT_RENDER_STAGE_VERTEX
            )),
            "simultaneous/null UAV barrier must wait at VERTEX; stages={stages:?}"
        );
    }
}

#[test]
fn flush_and_wait_idle_commits_open_cmdbuf_and_waits_retired() {
    let mut dev_box = Device::new_dummy();
    // SAFETY: fake live `MTLDevice` handle for test queue creation.
    dev_box.mtl = unsafe { Obj::adopt(0xE107) };
    let dev = Box::into_raw(dev_box);
    // SAFETY: fake non-zero `MTLCommandQueue` handle.
    let q_mtl = unsafe { Obj::adopt(0xE207) }.expect("non-zero");
    let q = Queue::new_with_timeline_for_test(dev, q_mtl, true);

    {
        let mut commit = q.commit.lock().expect("commit");
        let _ = q.open_cmdbuf(&mut commit);
        assert!(commit.open, "open_cmdbuf must mark commit.open = true");
        assert_eq!(commit.last_committed_seq, 0);
    }
    assert_eq!(q.pool.retired_seq(), 0);

    q.flush_and_wait_idle();

    let last_committed = {
        let commit = q.commit.lock().expect("commit");
        assert!(
            !commit.open,
            "flush_and_wait_idle must commit any open command buffer"
        );
        assert!(commit.last_committed_seq >= 1);
        commit.last_committed_seq
    };
    assert!(
        q.pool.retired_seq() >= last_committed,
        "flush_and_wait_idle must wait until retired_seq ({}) >= last_committed_seq ({last_committed})",
        q.pool.retired_seq()
    );

    // Calling again when idle must remain a no-op without advancing seq.
    q.flush_and_wait_idle();
    assert_eq!(
        q.commit.lock().expect("commit").last_committed_seq,
        last_committed
    );

    drop(q);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

fn make_test_texture_resource(
    rt: &crate::encoder::TextureViewRef,
) -> Box<crate::resource::Resource> {
    use dxmt_util::{com::ComObject, private_data::PrivateData};

    use crate::abi::{
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
        vtbl::ID3D12Resource2Vtbl,
    };

    // SAFETY: `LIST_VTBL` is larger than `ID3D12Resource2Vtbl` and consists of non-null function
    // pointers; tests never dispatch through `Resource::vtbl`.
    let vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    Box::new(crate::resource::Resource {
        vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(std::sync::Arc::clone(&rt.descriptor)),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 70,
            sample_desc: SampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 0,
            flags: 0,
        },
        heap_props: HeapProperties {
            r#type: 1,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        },
    })
}

fn make_split_transition(
    flags: u32,
    resource: *mut c_void,
    state_before: u32,
    state_after: u32,
) -> crate::abi::barrier::ResourceBarrier {
    use core::mem::ManuallyDrop;

    use crate::abi::barrier::{
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, ResourceBarrier, ResourceBarrierBody,
        ResourceTransitionBarrier,
    };

    ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource,
                subresource: 0,
                state_before,
                state_after,
            }),
        },
    }
}

fn capture_compute_fence_ops(order: &mut OrderState, fence: u16) -> Vec<(u16, u64)> {
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    // SAFETY: fake `MTLComputeCommandEncoder` handle `0x8300` is intercepted by `fake_compute_encode_commands`.
    unsafe { order.encode_compute(0x8300, fence, ptr::null_mut(), ptr::null_mut()) };
    RECORD_FENCES.with(|c| c.set(false));
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().pop().unwrap_or_default())
}

fn capture_blit_fence_ops(order: &mut OrderState, fence: u16) -> Vec<(u64, u16, u64)> {
    BLIT_OPS.with(|v| v.borrow_mut().clear());
    RECORD_BLIT.with(|c| c.set(true));
    // SAFETY: fake `MTLBlitCommandEncoder` handle `0x8400` is intercepted by `fake_blit_encode_commands`.
    unsafe { order.encode_blit(0x8400, fence, ptr::null_mut(), ptr::null_mut()) };
    RECORD_BLIT.with(|c| c.set(false));
    BLIT_OPS.with(|v| v.borrow().clone())
}

#[test]
fn split_barriers_avoid_full_join_wait_at_fragment_and_allow_pass_merging() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY, D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::ComputeEncoderData,
        list::barrier::resource_barrier,
    };

    let rt_view = make_test_rt_view(70, 0xF601);
    let uav_view = make_test_rt_view(70, 0xF602);
    let other_view = make_test_rt_view(70, 0xF603);
    let mut res_rt = make_test_texture_resource(&rt_view);
    let mut res_uav = make_test_texture_resource(&uav_view);
    let key_rt = rt_view.descriptor_ptr();
    let key_uav = uav_view.descriptor_ptr();
    let key_other = other_view.descriptor_ptr();

    let mut barrier_list = List::new_closed(ptr::null_mut());
    let bars = [
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            (&raw mut *res_rt).cast::<c_void>(),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            (&raw mut *res_rt).cast::<c_void>(),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            (&raw mut *res_uav).cast::<c_void>(),
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            (&raw mut *res_uav).cast::<c_void>(),
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
    ];
    for b in &bars {
        // SAFETY: `barrier_list` and `b` are valid.
        unsafe { resource_barrier((&raw mut *barrier_list).cast(), 1, ptr::from_ref(b).cast()) };
    }
    assert_eq!(barrier_list.submission.barrier_count, 4);
    assert_eq!(barrier_list.submission.barrier_events.len(), 2);

    // 1. OrderState keeps `pending_full_join == false` and waits at FRAGMENT for both split ends.
    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);
    let f_join = order.order(None, true, false);

    let mut e_rt = make_render_encoder(1, false);
    e_rt.base.writes[0] = key_rt;
    e_rt.base.write_count = 1;
    let f_rt = order.order_precise(&e_rt.base, &[], false, false, false);

    let mut e_comp = EncoderData::new(EncoderType::Compute, 2);
    e_comp.writes_unknown = false;
    e_comp.writes[0] = key_uav;
    e_comp.write_count = 1;
    let f_comp = order.order_precise(&e_comp, &[], false, false, false);

    for ev in &barrier_list.submission.barrier_events {
        order.advance_barriers(ev);
        assert!(
            !order.pending_full_join,
            "split END_ONLY transition must not trigger pending_full_join"
        );
    }

    let e_cons = make_render_encoder(3, false);
    let f_cons = order.order_precise(&e_cons.base, &[], false, false, false);
    let stages = capture_render_fence_stages(&mut order, f_cons, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_join)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "expected last_join_fence at VERTEX; stages={stages:?}"
    );
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_rt)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "split END_ONLY RT->PSR must wait at FRAGMENT; stages={stages:?}"
    );
    assert!(
        stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_comp)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "split END_ONLY UAV->PSR must wait at FRAGMENT; stages={stages:?}"
    );

    // 2. Render, Compute, and Blit pass merging all cross unrelated split barriers.
    let mut r1 = make_render_encoder(10, false);
    init_test_render_rt(&mut r1, &other_view);
    r1.base.writes[0] = key_other;
    r1.base.write_count = 1;
    let mut r2 = make_render_encoder(11, false);
    init_test_render_rt(&mut r2, &other_view);
    r2.base.writes[0] = key_other;
    r2.base.write_count = 1;
    r2.base.barriers = 4;
    r2.base.barriers_last = 4;
    r1.base.next = &raw mut r2.base;
    barrier_list.submission.entry = &raw mut r1.base;
    barrier_list.submission.encoder_count = 2;

    let mut info = empty_render_pass_info();
    info.colors[0].texture = other_view.texture;
    let mut plan = MergePlan::new(true, true, false);
    // SAFETY: `r1` and `barrier_list.submission` are valid for this scope.
    unsafe {
        plan.plan_merge(
            &raw mut r1,
            0,
            &[&barrier_list.submission],
            &mut info,
            false,
            false,
        );
    }
    assert_eq!(
        plan.merged,
        vec![&raw mut r2.base],
        "render passes must merge across unrelated split barriers"
    );

    let key_c1 = core::ptr::without_provenance::<c_void>(0xF611);
    let key_c2 = core::ptr::without_provenance::<c_void>(0xF612);
    let mut cmd_c1 = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut cmd_c2 = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut c1 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 20),
        cmd_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut cmd_c1).cast::<u8>()),
        },
        cmd_tail: (&raw mut cmd_c1).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    c1.base.writes_unknown = false;
    c1.base.writes[0] = key_c1;
    c1.base.write_count = 1;
    let mut c2 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 21),
        cmd_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut cmd_c2).cast::<u8>()),
        },
        cmd_tail: (&raw mut cmd_c2).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    c2.base.writes_unknown = false;
    c2.base.writes[0] = key_c2;
    c2.base.write_count = 1;
    c2.base.barriers = 4;
    c2.base.barriers_last = 4;
    c1.base.next = &raw mut c2.base;
    barrier_list.submission.entry = &raw mut c1.base;
    barrier_list.submission.encoder_count = 2;

    // SAFETY: `c1` and `barrier_list.submission` are valid for this scope.
    unsafe { plan.plan_compute_merge(&raw mut c1, 0, &[&barrier_list.submission], false) };
    assert_eq!(
        plan.merged,
        vec![&raw mut c2.base],
        "compute passes must merge across unrelated split barriers"
    );

    let blit_key_1 = core::ptr::without_provenance::<c_void>(0xF621);
    let blit_key_2 = core::ptr::without_provenance::<c_void>(0xF622);
    let mut blit_cmd_1 = WmtcmdBlitNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut blit_cmd_2 = WmtcmdBlitNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut b1 = make_blit_encoder(30);
    b1.base.writes[0] = blit_key_1;
    b1.base.write_count = 1;
    b1.cmd_head.next = MemPtr::from_ptr((&raw mut blit_cmd_1).cast::<u8>());
    b1.cmd_tail = (&raw mut blit_cmd_1).cast::<WmtcmdBase>();
    let mut b2 = make_blit_encoder(31);
    b2.base.writes[0] = blit_key_2;
    b2.base.write_count = 1;
    b2.base.barriers = 4;
    b2.base.barriers_last = 4;
    b2.cmd_head.next = MemPtr::from_ptr((&raw mut blit_cmd_2).cast::<u8>());
    b2.cmd_tail = (&raw mut blit_cmd_2).cast::<WmtcmdBase>();
    b1.base.next = &raw mut b2.base;
    barrier_list.submission.entry = &raw mut b1.base;
    barrier_list.submission.encoder_count = 2;

    // SAFETY: `b1` and `barrier_list.submission` are valid for this scope.
    unsafe { plan.plan_blit_merge(&raw mut b1, 0, &[&barrier_list.submission], false) };
    assert_eq!(
        plan.merged,
        vec![&raw mut b2.base],
        "blit passes must merge across unrelated split barriers"
    );
}

#[test]
fn cross_command_list_split_barrier_preserves_producer_consumer_fence_waits() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY, D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::ComputeEncoderData,
        list::barrier::resource_barrier,
    };

    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev = Box::into_raw(dev);
    let queue = Queue::new_for_test(dev);
    seed_test_fences(&queue);

    let rt_view = make_test_rt_view(70, 0xF701);
    let blit_view = make_test_rt_view(70, 0xF702);
    let uav_view = make_test_rt_view(70, 0xF703);
    let cons_view = make_test_rt_view(70, 0xF704);

    let mut res_rt = make_test_texture_resource(&rt_view);
    let mut res_blit = make_test_texture_resource(&blit_view);
    let mut res_uav = make_test_texture_resource(&uav_view);
    let key_rt = rt_view.descriptor_ptr();
    let key_blit = blit_view.descriptor_ptr();
    let key_uav = uav_view.descriptor_ptr();

    let mut list0 = List::new_closed(ptr::null_mut());
    let mut e_init = make_blit_encoder(0);
    e_init.base.join = true;

    let mut e_rt_prod = make_render_encoder(1, false);
    init_test_render_rt(&mut e_rt_prod, &rt_view);
    e_rt_prod.base.writes[0] = key_rt;
    e_rt_prod.base.write_count = 1;

    let mut cmd_blit = WmtcmdBlitNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut e_blit_prod = make_blit_encoder(2);
    e_blit_prod.base.writes[0] = key_blit;
    e_blit_prod.base.write_count = 1;
    e_blit_prod.cmd_head.next = MemPtr::from_ptr((&raw mut cmd_blit).cast::<u8>());
    e_blit_prod.cmd_tail = (&raw mut cmd_blit).cast::<WmtcmdBase>();

    let mut cmd_comp = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut e_comp_prod = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 3),
        cmd_head: WmtcmdComputeNop {
            r#type: 0,
            reserved: [0; 3],
            next: MemPtr::from_ptr((&raw mut cmd_comp).cast::<u8>()),
        },
        cmd_tail: (&raw mut cmd_comp).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    e_comp_prod.base.writes_unknown = false;
    e_comp_prod.base.writes[0] = key_uav;
    e_comp_prod.base.write_count = 1;

    e_init.base.next = &raw mut e_rt_prod.base;
    e_rt_prod.base.next = &raw mut e_blit_prod.base;
    e_blit_prod.base.next = &raw mut e_comp_prod.base;
    list0.submission.entry = &raw mut e_init.base;
    list0.submission.encoder_count = 4;

    let begin_bars = [
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            (&raw mut *res_rt).cast::<c_void>(),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            (&raw mut *res_blit).cast::<c_void>(),
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            (&raw mut *res_uav).cast::<c_void>(),
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
    ];
    // SAFETY: `list0` and `begin_bars` are valid.
    unsafe { resource_barrier((&raw mut *list0).cast(), 3, begin_bars.as_ptr().cast()) };

    let mut list1 = List::new_closed(ptr::null_mut());
    let end_bars = [
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            (&raw mut *res_rt).cast::<c_void>(),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            (&raw mut *res_blit).cast::<c_void>(),
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        make_split_transition(
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            (&raw mut *res_uav).cast::<c_void>(),
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
    ];
    // SAFETY: `list1` and `end_bars` are valid.
    unsafe { resource_barrier((&raw mut *list1).cast(), 3, end_bars.as_ptr().cast()) };

    let mut e_cons = make_render_encoder(0, false);
    init_test_render_rt(&mut e_cons, &cons_view);
    e_cons.base.barriers = list1.submission.barrier_count;
    e_cons.base.barriers_last = list1.submission.barrier_count;
    list1.submission.entry = &raw mut e_cons.base;
    list1.submission.encoder_count = 1;

    RENDER_FENCE_STAGES.with(|v| v.borrow_mut().clear());
    COMPUTE_FENCE_OPS.with(|v| v.borrow_mut().clear());
    BLIT_OPS.with(|v| v.borrow_mut().clear());
    RECORD_FENCES.with(|c| c.set(true));
    RECORD_BLIT.with(|c| c.set(true));
    queue.execute(&[&list0, &list1]);
    RECORD_FENCES.with(|c| c.set(false));
    RECORD_BLIT.with(|c| c.set(false));

    let r_stages = RENDER_FENCE_STAGES.with(|v| v.borrow().clone());
    let c_ops = COMPUTE_FENCE_OPS.with(|v| v.borrow().clone());
    let blit_ops = BLIT_OPS.with(|v| v.borrow().clone());
    assert_eq!(r_stages.len(), 2);
    assert_eq!(c_ops.len(), 1);

    let f_rt_handle = r_stages[0]
        .iter()
        .find(|&&(t, _, _)| t == WMT_RENDER_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh, _)| fh)
        .expect("RTV producer update fence");
    let f_blit_handle = blit_ops
        .iter()
        .filter(|&&(_, t, _)| t == WMT_BLIT_COMMAND_UPDATE_FENCE)
        .map(|&(_, _, fh)| fh)
        .nth(1)
        .expect("Blit producer update fence");
    let f_comp_handle = c_ops[0]
        .iter()
        .find(|&&(t, _)| t == WMT_COMPUTE_COMMAND_UPDATE_FENCE)
        .map(|&(_, fh)| fh)
        .expect("Compute UAV producer update fence");

    let cons_stages = &r_stages[1];
    assert!(
        cons_stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            f_rt_handle,
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "consumer must wait on RTV producer at FRAGMENT; stages={cons_stages:?}"
    );
    assert!(
        cons_stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            f_blit_handle,
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "consumer must wait on Blit producer at FRAGMENT; stages={cons_stages:?}"
    );
    assert!(
        cons_stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            f_comp_handle,
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "consumer must wait on Compute UAV producer at FRAGMENT; stages={cons_stages:?}"
    );

    drop(list1);
    drop(list0);
    drop(queue);
    // SAFETY: `dev` was allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(dev) });
}

#[test]
fn stage_precise_common_to_uav_avoids_full_join_and_fences_only_uav_and_stage_consumers() {
    use crate::{
        abi::barrier::{D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS},
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let key_uav = core::ptr::without_provenance::<c_void>(0x3040_0001);
    let setup = || {
        let mut order = OrderState::new(false);
        seed_order_handles(&mut order);
        assert!(order.stage_precise);
        let f_join = order.order(None, true, false);

        let e_r = make_render_encoder(1, false);
        let f_r = order.order_precise(&e_r.base, &[], false, false, false);

        let mut e_ruav = make_render_encoder(2, false);
        e_ruav.uav_writes = true;
        let f_ruav = order.order_precise(&e_ruav.base, &[], false, false, false);

        let mut e_c = EncoderData::new(EncoderType::Compute, 3);
        e_c.writes_unknown = false;
        let f_c = order.order_precise(&e_c, &[], false, false, false);

        let e_b = make_blit_encoder(4);
        let f_b = order.order_precise(&e_b.base, &[], false, false, false);

        order.advance_barriers(&BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key: key_uav,
                before: D3D12_RESOURCE_STATE_COMMON,
                after: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });
        assert!(
            !order.pending_full_join,
            "non-simultaneous COMMON -> UNORDERED_ACCESS under stage_precise must keep pending_full_join=false"
        );
        (order, f_join, [f_r, f_ruav, f_c, f_b])
    };

    // 1. Pure SRV/RTV/DSV Render must NOT wait on any of the 4 frontier fences.
    {
        let (mut order, f_join, frontier) = setup();
        let e_pure = make_render_encoder(5, false);
        let f_pure = order.order_precise(&e_pure.base, &[], false, false, false);
        let stages = capture_render_fence_stages(&mut order, f_pure, WMT_RENDER_STAGE_VERTEX);
        assert!(stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_join)],
            WMT_RENDER_STAGE_VERTEX
        )));
        for f in frontier {
            assert!(
                !stages.iter().any(|&(t, fh, _)| {
                    t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE
                        && fh == order.fence_handles[usize::from(f)]
                }),
                "pure Render must not stall on frontier fence {f}; stages={stages:?}"
            );
        }
    }

    // 2. Blit must NOT wait on any of the 4 frontier fences.
    {
        let (mut order, f_join, frontier) = setup();
        let e_blit = make_blit_encoder(5);
        let f_blit = order.order_precise(&e_blit.base, &[], false, false, false);
        let b_ops = capture_blit_fence_ops(&mut order, f_blit);
        assert!(b_ops.contains(&(
            0x8400,
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_join)]
        )));
        for f in frontier {
            assert!(
                !b_ops.contains(&(
                    0x8400,
                    WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                    order.fence_handles[usize::from(f)]
                )),
                "Blit must not stall on frontier fence {f}; b_ops={b_ops:?}"
            );
        }
    }

    // 3. Compute waits on all 4 frontier classes.
    {
        let (mut order, _, frontier) = setup();
        let mut e_comp = EncoderData::new(EncoderType::Compute, 5);
        e_comp.writes_unknown = false;
        let f_comp = order.order_precise(&e_comp, &[], false, false, false);
        let c_ops = capture_compute_fence_ops(&mut order, f_comp);
        for f in frontier {
            assert!(
                c_ops.contains(&(
                    WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE,
                    order.fence_handles[usize::from(f)]
                )),
                "Compute must wait on frontier fence {f}; c_ops={c_ops:?}"
            );
        }
    }

    // 4. RenderUav waits on all 4 frontier classes.
    {
        let (mut order, _, frontier) = setup();
        let mut e_ruav = make_render_encoder(5, false);
        e_ruav.uav_writes = true;
        let f_ruav = order.order_precise(&e_ruav.base, &[], false, false, false);
        let stages = capture_render_fence_stages(&mut order, f_ruav, WMT_RENDER_STAGE_VERTEX);
        for f in frontier {
            assert!(
                stages.iter().any(|&(t, fh, _)| {
                    t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE
                        && fh == order.fence_handles[usize::from(f)]
                }),
                "RenderUav must wait on frontier fence {f}; stages={stages:?}"
            );
        }
    }

    // 5. `ps_reads_uav` Render waits on all 4 frontier classes at `WMT_RENDER_STAGE_FRAGMENT`.
    {
        let (mut order, _, frontier) = setup();
        let mut e_ps = make_render_encoder(5, false);
        e_ps.ps_reads_uav = true;
        let f_ps = order.order_precise(&e_ps.base, &[], false, false, false);
        let stages = capture_render_fence_stages(&mut order, f_ps, WMT_RENDER_STAGE_VERTEX);
        for f in frontier {
            assert!(
                stages.contains(&(
                    WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                    order.fence_handles[usize::from(f)],
                    WMT_RENDER_STAGE_FRAGMENT
                )),
                "ps_reads_uav Render must wait on frontier fence {f} at FRAGMENT; stages={stages:?}"
            );
        }
    }

    // 6. `pre_raster_reads_uav` Render waits on all 4 frontier classes at `WMT_RENDER_STAGE_VERTEX`.
    {
        let (mut order, _, frontier) = setup();
        let mut e_pre = make_render_encoder(5, false);
        e_pre.pre_raster_reads_uav = true;
        let f_pre = order.order_precise(&e_pre.base, &[], false, false, false);
        let stages = capture_render_fence_stages(&mut order, f_pre, WMT_RENDER_STAGE_VERTEX);
        for f in frontier {
            assert!(
                stages.contains(&(
                    WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                    order.fence_handles[usize::from(f)],
                    WMT_RENDER_STAGE_VERTEX
                )),
                "pre_raster_reads_uav Render must wait on frontier fence {f} at VERTEX; stages={stages:?}"
            );
        }
    }
}

#[test]
fn common_to_write_falls_back_to_full_join_when_simultaneous_or_stage_precise_off() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let key = core::ptr::without_provenance::<c_void>(0x3050_0001);

    // 1. SimultaneousTransition `COMMON -> UNORDERED_ACCESS` sets `pending_full_join = true`.
    let mut order_sim = OrderState::new(false);
    assert!(order_sim.stage_precise);
    order_sim.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::SimultaneousTransition {
            key,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        order_sim.pending_full_join,
        "SimultaneousTransition COMMON -> UNORDERED_ACCESS must set pending_full_join"
    );

    // 2. `stage_precise = false` `COMMON -> WRITE` sets `pending_full_join = true`.
    for after in [
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    ] {
        let mut order_off = OrderState::new(false);
        order_off.stage_precise = false;
        order_off.advance_barriers(&BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Transition {
                key,
                before: D3D12_RESOURCE_STATE_COMMON,
                after,
                all_subresources: true,
                is_texture: true,
            },
            compute_scope: 0,
        });
        assert!(
            order_off.pending_full_join,
            "stage_precise=false COMMON -> {after:#x} must set pending_full_join"
        );
    }
}

#[test]
fn stage_precise_common_to_copy_dest_avoids_full_join_and_fences_blit_writer() {
    use crate::{
        abi::barrier::{D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST},
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    seed_order_handles(&mut order);
    assert!(order.stage_precise);

    let f_join = order.order(None, true, false);
    let key_a = core::ptr::without_provenance::<c_void>(0x3060_0001);
    let key_other = core::ptr::without_provenance::<c_void>(0x3060_0002);
    let key_read = core::ptr::without_provenance::<c_void>(0x3060_0003);

    let mut e_r = make_render_encoder(1, false);
    e_r.base.writes[0] = key_a;
    e_r.base.write_count = 1;
    let f_r = order.order_precise(&e_r.base, &[], false, false, false);

    let mut e_c = EncoderData::new(EncoderType::Compute, 2);
    e_c.writes_unknown = false;
    let f_c = order.order_precise(&e_c, &[], false, false, false);

    let mut e_b_read = make_blit_encoder(3);
    e_b_read.reads[0] = key_read;
    e_b_read.read_count = 1;
    let f_b_read = order.order_precise(&e_b_read.base, &[], false, false, false);

    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_COPY_DEST,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    assert!(
        !order.pending_full_join,
        "non-simultaneous COMMON -> COPY_DEST under stage_precise must avoid pending_full_join"
    );

    let mut b_unrelated = make_blit_encoder(4);
    b_unrelated.base.writes[0] = key_other;
    b_unrelated.base.write_count = 1;
    let f_unrelated = order.order_precise(&b_unrelated.base, &[], false, false, false);
    let unrelated_ops = capture_blit_fence_ops(&mut order, f_unrelated);
    assert!(unrelated_ops.contains(&(
        0x8400,
        WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
        order.fence_handles[usize::from(f_join)]
    )));
    for f in [f_r, f_c, f_b_read] {
        assert!(
            !unrelated_ops.contains(&(
                0x8400,
                WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                order.fence_handles[usize::from(f)]
            )),
            "unrelated Blit must not wait on {f}; ops={unrelated_ops:?}"
        );
    }

    let mut b_writer = make_blit_encoder(5);
    b_writer.base.writes[0] = key_a;
    b_writer.base.write_count = 1;
    let f_writer = order.order_precise(&b_writer.base, &[], false, false, false);
    let writer_ops = capture_blit_fence_ops(&mut order, f_writer);
    for f in [f_r, f_c, f_b_read] {
        assert!(
            writer_ops.contains(&(
                0x8400,
                WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                order.fence_handles[usize::from(f)]
            )),
            "Blit writer of key_a must wait on prior frontier reader/writer {f}; ops={writer_ops:?}"
        );
    }
}

#[test]
fn execute_boundary_stage_precise_overlaps_pure_render_vertex_with_prior_fragment() {
    use crate::{
        abi::barrier::{
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        },
        encoder::{BarrierEvent, BarrierEventKind},
    };

    let mut order = OrderState::new(false);
    order.order_precise = true;
    order.stage_precise = true;
    seed_order_handles(&mut order);

    let f_join = order.order(None, true, false);
    let key_rt_a = core::ptr::without_provenance::<c_void>(0x2010_0001);
    let key_rt_b = core::ptr::without_provenance::<c_void>(0x2010_0002);

    // Batch A: pure Render pass writing `key_rt_a` (FRAGMENT).
    let mut e_a = make_render_encoder(1, false);
    e_a.base.writes[0] = key_rt_a;
    e_a.base.write_count = 1;
    let f_a = order.order_precise(&e_a.base, &[], false, false, false);
    order.advance_execute_boundary();

    // Batch B: distinct-RTV Render pass has no wait on `f_a` at all (only `f_join`).
    let mut e_b_distinct = make_render_encoder(2, false);
    e_b_distinct.base.writes[0] = key_rt_b;
    e_b_distinct.base.write_count = 1;
    let f_b_distinct = order.order_precise(&e_b_distinct.base, &[], false, false, false);
    let stages_distinct =
        capture_render_fence_stages(&mut order, f_b_distinct, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages_distinct.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_join)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "distinct RTV must wait only on last_join_fence at VERTEX; stages={stages_distinct:?}"
    );
    assert!(
        !stages_distinct
            .iter()
            .any(|&(t, h, _)| t == WMT_RENDER_COMMAND_WAIT_FOR_FENCE
                && h == order.fence_handles[usize::from(f_a)]),
        "distinct RTV must NOT wait on Batch A pure Render {f_a}; stages={stages_distinct:?}"
    );

    // Batch B: Render pass after `ResourceBarrier(RTV -> PS_SRV)` on `key_rt_a` waits on `f_a`
    // ONLY at FRAGMENT stage (`use_stage_split`), overlapping Batch B VERTEX with Batch A FRAGMENT.
    order.advance_barriers(&BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: key_rt_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });
    let mut e_b_srv = make_render_encoder(3, false);
    e_b_srv.base.writes[0] = key_rt_b;
    e_b_srv.base.write_count = 1;
    let f_b_srv = order.order_precise(&e_b_srv.base, &[], false, false, false);
    let stages_srv = capture_render_fence_stages(&mut order, f_b_srv, WMT_RENDER_STAGE_VERTEX);
    assert!(
        stages_srv.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_a)],
            WMT_RENDER_STAGE_FRAGMENT
        )),
        "RTV -> PS_SRV across ExecuteCommandLists must wait on f_a at FRAGMENT; stages={stages_srv:?}"
    );
    assert!(
        !stages_srv.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order.fence_handles[usize::from(f_a)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "RTV -> PS_SRV across ExecuteCommandLists must NOT block VERTEX on f_a; stages={stages_srv:?}"
    );
}

#[test]
fn execute_boundary_fences_decayed_compute_and_blit_writes_before_next_batch_readers() {
    let key_buf_src = core::ptr::without_provenance::<c_void>(0x2020_0001);
    let key_buf_dst = core::ptr::without_provenance::<c_void>(0x2020_0002);

    // 1. Batch A Compute UAV write -> Batch B Render & Blit COPY_SOURCE without explicit barrier.
    let mut order_comp = OrderState::new(false);
    order_comp.order_precise = true;
    order_comp.stage_precise = true;
    seed_order_handles(&mut order_comp);
    let _ = order_comp.order(None, true, false);

    let mut e_comp = EncoderData::new(EncoderType::Compute, 1);
    e_comp.writes_unknown = false;
    let f_comp = order_comp.order_precise(&e_comp, &[], false, false, false);
    order_comp.advance_execute_boundary();

    let e_render = make_render_encoder(2, false);
    let f_render = order_comp.order_precise(&e_render.base, &[], false, false, false);
    let render_stages =
        capture_render_fence_stages(&mut order_comp, f_render, WMT_RENDER_STAGE_VERTEX);
    assert!(
        render_stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order_comp.fence_handles[usize::from(f_comp)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "next-batch Render must wait on Batch A Compute fence at VERTEX; stages={render_stages:?}"
    );

    let mut e_blit_read = make_blit_encoder(3);
    e_blit_read.reads[0] = key_buf_src;
    e_blit_read.read_count = 1;
    let f_blit_read = order_comp.order_precise(&e_blit_read.base, &[], false, false, false);
    let blit_ops = capture_blit_fence_ops(&mut order_comp, f_blit_read);
    assert!(
        blit_ops.contains(&(
            0x8400,
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
            order_comp.fence_handles[usize::from(f_comp)]
        )),
        "next-batch Blit COPY_SOURCE must wait on Batch A Compute fence; ops={blit_ops:?}"
    );

    // 2. Batch A Blit write -> Batch B Render & Blit COPY_SOURCE without explicit barrier.
    let mut order_blit = OrderState::new(false);
    order_blit.order_precise = true;
    order_blit.stage_precise = true;
    seed_order_handles(&mut order_blit);
    let _ = order_blit.order(None, true, false);

    let mut e_b_write = make_blit_encoder(1);
    e_b_write.base.writes[0] = key_buf_dst;
    e_b_write.base.write_count = 1;
    let f_b_write = order_blit.order_precise(&e_b_write.base, &[], false, false, false);
    order_blit.advance_execute_boundary();

    let e_render2 = make_render_encoder(2, false);
    let f_render2 = order_blit.order_precise(&e_render2.base, &[], false, false, false);
    let second_render_stages =
        capture_render_fence_stages(&mut order_blit, f_render2, WMT_RENDER_STAGE_VERTEX);
    assert!(
        second_render_stages.contains(&(
            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
            order_blit.fence_handles[usize::from(f_b_write)],
            WMT_RENDER_STAGE_VERTEX
        )),
        "next-batch Render must wait on Batch A Blit writer fence at VERTEX; stages={second_render_stages:?}"
    );

    let mut e_b_copy = make_blit_encoder(3);
    e_b_copy.reads[0] = key_buf_dst;
    e_b_copy.read_count = 1;
    let f_b_copy = order_blit.order_precise(&e_b_copy.base, &[], false, false, false);
    let copy_ops = capture_blit_fence_ops(&mut order_blit, f_b_copy);
    assert!(
        copy_ops.contains(&(
            0x8400,
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
            order_blit.fence_handles[usize::from(f_b_write)]
        )),
        "next-batch Blit COPY_SOURCE must wait on Batch A Blit writer fence; ops={copy_ops:?}"
    );

    // 3. Batch A Render writing occlusion visibility_buffer -> Batch B Blit COPY_SOURCE without barrier.
    let mut order_vis = OrderState::new(false);
    order_vis.order_precise = true;
    order_vis.stage_precise = true;
    seed_order_handles(&mut order_vis);
    let _ = order_vis.order(None, true, false);

    let mut e_vis = make_render_encoder(1, false);
    e_vis.visibility_buffer = 0x9000;
    let f_vis = order_vis.order_precise(&e_vis.base, &[], false, false, false);
    order_vis.advance_execute_boundary();

    let mut e_vis_copy = make_blit_encoder(2);
    e_vis_copy.reads[0] = key_buf_src;
    e_vis_copy.read_count = 1;
    let f_vis_copy = order_vis.order_precise(&e_vis_copy.base, &[], false, false, false);
    let vis_copy_ops = capture_blit_fence_ops(&mut order_vis, f_vis_copy);
    assert!(
        vis_copy_ops.contains(&(
            0x8400,
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
            order_vis.fence_handles[usize::from(f_vis)]
        )),
        "next-batch Blit COPY_SOURCE must wait on Batch A visibility_buffer Render fence; ops={vis_copy_ops:?}"
    );
}

#[test]
fn execute_boundary_fences_decayed_render_reads_before_compute_and_blit_writes() {
    let key_buf_dst = core::ptr::without_provenance::<c_void>(0x2030_0001);

    // 1. Batch A Render -> advance_execute_boundary -> Batch B Compute UAV write without barrier.
    let mut order_comp = OrderState::new(false);
    order_comp.order_precise = true;
    order_comp.stage_precise = true;
    seed_order_handles(&mut order_comp);
    let _ = order_comp.order(None, true, false);

    let e_render = make_render_encoder(1, false);
    let f_render = order_comp.order_precise(&e_render.base, &[], false, false, false);
    order_comp.advance_execute_boundary();

    let mut e_comp = EncoderData::new(EncoderType::Compute, 2);
    e_comp.writes_unknown = false;
    let f_comp = order_comp.order_precise(&e_comp, &[], false, false, false);
    let comp_ops = capture_compute_fence_ops(&mut order_comp, f_comp);
    assert!(
        comp_ops.contains(&(
            WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE,
            order_comp.fence_handles[usize::from(f_render)]
        )),
        "next-batch Compute UAV write must wait on Batch A Render fence; ops={comp_ops:?}"
    );

    // 2. Batch A Render -> advance_execute_boundary -> Batch B Blit COPY_DEST write without barrier.
    let mut order_blit = OrderState::new(false);
    order_blit.order_precise = true;
    order_blit.stage_precise = true;
    seed_order_handles(&mut order_blit);
    let _ = order_blit.order(None, true, false);

    let e_render2 = make_render_encoder(1, false);
    let f_render2 = order_blit.order_precise(&e_render2.base, &[], false, false, false);
    order_blit.advance_execute_boundary();

    let mut e_blit_write = make_blit_encoder(2);
    e_blit_write.base.writes[0] = key_buf_dst;
    e_blit_write.base.write_count = 1;
    let f_blit_write = order_blit.order_precise(&e_blit_write.base, &[], false, false, false);
    let blit_ops = capture_blit_fence_ops(&mut order_blit, f_blit_write);
    assert!(
        blit_ops.contains(&(
            0x8400,
            WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
            order_blit.fence_handles[usize::from(f_render2)]
        )),
        "next-batch Blit COPY_DEST write must wait on Batch A Render fence; ops={blit_ops:?}"
    );
}
