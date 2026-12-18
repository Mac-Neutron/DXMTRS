//! `ID3D12CommandQueue` and `IMTLSwapChainFactory` (`d3d12_command_queue.cpp`): encoder ordering,
//!
//! merging, clear/timestamp folding, in-flight command-buffer pool, completion thread, and present.

pub mod dump;
pub mod merge;
pub mod order;
pub mod timestamp;

use core::{
    cell::Cell,
    ffi::{CStr, c_char, c_void},
    fmt::Write as _,
    mem::offset_of,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence},
};
use std::{
    alloc::{self, Layout},
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    thread::{self, JoinHandle},
    time::Duration,
};

use dxmt_core::{
    fence::{Fence, Generation},
    presenter::{
        PresentFenceEncoder, Presenter,
        framegen::{self, FrameGen},
    },
    settings::{Flags, settings},
};
use dxmt_util::{
    com::ComObject,
    private_data::{self, HasPrivateData, PrivateData},
    qpc,
    sync::lock,
};
use winemetal_sys::{
    MTLBlitCommandEncoder_encodeCommands, MTLCommandBuffer_blitCommandEncoder,
    MTLCommandBuffer_blitCommandEncoderWithSampleBuffers, MTLCommandBuffer_commit,
    MTLCommandBuffer_computeCommandEncoder,
    MTLCommandBuffer_computeCommandEncoderWithSampleBuffers, MTLCommandBuffer_encodeSignalEvent,
    MTLCommandBuffer_encodeTemporalDenoisedScale, MTLCommandBuffer_encodeTemporalScale,
    MTLCommandBuffer_encodeWaitForEvent, MTLCommandBuffer_error, MTLCommandBuffer_presentDrawable,
    MTLCommandBuffer_presentDrawableAfterMinimumDuration, MTLCommandBuffer_renderCommandEncoder,
    MTLCommandBuffer_status, MTLCommandBuffer_waitUntilCompleted, MTLCommandEncoder_endEncoding,
    MTLCommandEncoder_setLabel, MTLCommandQueue_addResidencySet, MTLCommandQueue_commandBuffer,
    MTLCounterSampleBuffer_newTimestampBuffer, MTLCounterSampleBuffer_resolveCounterRange,
    MTLDevice_newBuffer, MTLDevice_newCommandQueue, MTLDevice_newFence, MTLDevice_newSharedEvent,
    MTLDevice_sampleTimestamps, MTLRenderCommandEncoder_encodeCommands,
    MTLSharedEvent_signaledValue, MTLSharedEvent_waitUntilSignaledValue, MTLTexture_height,
    MTLTexture_width, NSObject_description, NSString_getCString,
    NSString_lengthOfBytesUsingEncoding, NSString_string, Obj, Pool,
    wire::{
        MemPtr, WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES,
        WMT_BLIT_COMMAND_COPY_TEXTURE, WMT_BLIT_COMMAND_RESOLVE_COUNTERS,
        WMT_BLIT_COMMAND_UPDATE_FENCE, WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
        WMT_COMMAND_BUFFER_STATUS_ERROR, WMT_COMMAND_BUFFER_STATUS_SCHEDULED,
        WMT_COMPUTE_COMMAND_DISPATCH, WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
        WMT_COMPUTE_COMMAND_SET_BUFFER, WMT_COMPUTE_COMMAND_SET_BYTES, WMT_COMPUTE_COMMAND_SET_PSO,
        WMT_COMPUTE_COMMAND_USE_RESOURCE, WMT_LOAD_ACTION_CLEAR, WMT_LOAD_ACTION_DONT_CARE,
        WMT_LOAD_ACTION_LOAD, WMT_RENDER_COMMAND_UPDATE_FENCE, WMT_RENDER_STAGE_FRAGMENT,
        WMT_RENDER_STAGE_PRE_RASTER, WMT_RENDER_STAGE_VERTEX,
        WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED, WMT_RESOURCE_STORAGE_MODE_PRIVATE,
        WMT_RESOURCE_STORAGE_MODE_SHARED, WMT_RESOURCE_USAGE_WRITE, WMT_STORE_ACTION_DONT_CARE,
        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE, WMT_STORE_ACTION_STORE,
        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE, WMTBufferInfo, WMTFXTemporalScalerProps,
        WMTRenderPassInfo, WMTRenderPassSampleBufferInfo, WMTSampleBufferAttachmentInfo, WMTSize,
        WMTUTF8_STRING_ENCODING, WmtcmdBase, WmtcmdBlitCopyTexture, WmtcmdBlitFenceOp,
        WmtcmdBlitNop, WmtcmdBlitResolvecounters, WmtcmdComputeDispatch,
        WmtcmdComputeMemoryBarrier, WmtcmdComputeSetbuffer, WmtcmdComputeSetbytes,
        WmtcmdComputeSetpso, WmtcmdComputeUseresource, WmtcmdRenderFenceOp, WmtcmdRenderSetpso,
    },
};

use self::{
    merge::{AsSubmission, ClearFold, MergePlan, apply_clear, clear_target},
    order::{
        FENCE_COUNT, FrameGenOrder, LEGACY_FENCE_COUNT, NO_FENCE, OrderState, serial_from_env,
    },
    timestamp::{
        DONT_SAMPLE, LoneReason, MAX_INLINE_SCATTER_ENTRIES, PendingScatter, RING_HEADROOM,
        RING_TIMESTAMPS, RingSampling, TimestampScatterEntry, TimestampScatterParams,
        TimestampState, sanitize_cpu_timestamp,
    },
};
use crate::{
    abi::{
        ext::{
            Hwnd, IID_D3D12_COMMAND_QUEUE_DOWNLEVEL, IID_IMTL_SWAP_CHAIN_FACTORY,
            IMTLSwapChainFactoryVtbl, SwapChainDesc1, SwapChainFullscreenDesc,
        },
        queue::CommandQueueDesc,
        vtbl::{ID3D12CommandQueueVtbl, IUnknownVtbl},
    },
    com::{
        self, ComRefCounted, E_FAIL, E_INVALIDARG, Hresult, IID_ID3D10_DEVICE, IID_ID3D10_DEVICE1,
        IID_ID3D11_DEVICE, IID_ID3D11_DEVICE1, IID_ID3D11_DEVICE2, IID_ID3D11_DEVICE3,
        IID_ID3D11_DEVICE4, IID_ID3D11_DEVICE5, IID_ID3D12_COMMAND_QUEUE, IID_ID3D12_DEVICE_CHILD,
        IID_ID3D12_OBJECT, IID_ID3D12_PAGEABLE, IID_IUNKNOWN, S_OK,
    },
    device::Device,
    encoder::{
        BLIT_READS_CAP, BlitEncoderData, ClearEncoderData, ComputeEncoderData, EncoderData,
        EncoderType, FrameGenUiEncoderData, RenderEncoderData, ResolveEncoderData,
        TemporalDenoisedUpscaleEncoderData, TemporalUpscaleEncoderData, TextureViewRef,
        TimestampResolve,
    },
    fence::{self, CrossQueueSignal, FenceObject},
    list::{self, List},
    query_heap::{QueryValues, TIMESTAMPS_PER_BUFFER},
    resource::Resource,
    slot, swapchain,
};

#[cfg(windows)]
unsafe extern "system" {
    fn ReleaseSemaphore(semaphore: *mut c_void, count: i32, previous: *mut i32) -> i32;
    fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
}

/// Default and maximum number of in-flight command buffer slots (`kCommandQueueSlots = 64`).
pub const COMMAND_QUEUE_SLOTS: u32 = 64;

/// Render stage waited on when joining prior fences into a render encoder.
///
/// Object/mesh passes (geometry or tessellation) join at `PRE_RASTER`, whereas ordinary vertex
/// passes join at `VERTEX`.
#[must_use]
pub const fn render_join_stage(data: &RenderEncoderData) -> u8 {
    if data.use_geometry || data.use_tessellation {
        WMT_RENDER_STAGE_PRE_RASTER
    } else {
        WMT_RENDER_STAGE_VERTEX
    }
}

/// Clamps `DXMT_D3D12_CMDBUF_SLOTS` to `1..=64`, defaulting to `64` (`SlotsFromEnv`,
///
/// `d3d12_command_queue.cpp:1494-1504`).
#[must_use]
pub fn slots_from_env(raw: Option<&str>) -> u32 {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return COMMAND_QUEUE_SLOTS;
    };
    let Ok(parsed) = s.parse::<u64>() else {
        return COMMAND_QUEUE_SLOTS;
    };
    u32::try_from(parsed)
        .unwrap_or(COMMAND_QUEUE_SLOTS)
        .clamp(1, COMMAND_QUEUE_SLOTS)
}

/// Fence signal deferred behind pending CPU work (`DeferredSignal`,
///
/// `d3d12_command_queue.cpp:1227`).
struct DeferredSignal {
    fence: Arc<Fence>,
    generation: Generation,
    value: u64,
    forward: bool,
    gpu_shared_encoded: bool,
}

/// In-flight CPU timestamp resolve (`TimestampResolve`, `d3d12_device.hpp:56-66`).
struct InflightResolve {
    samples: u64,
    start: u32,
    count: u32,
    dst: *mut c_void,
    aliases: Vec<(u32, u32)>,
    values: Option<Arc<QueryValues>>,
    values_base: u32,
    pending_deps: Vec<(usize, u64)>,
}

// SAFETY: `dst` points to a GPU-visible destination buffer kept alive until deferred fence signals
// complete on the waiting thread, and `values` is an `Arc<QueryValues>`.
unsafe impl Send for InflightResolve {}

/// Host-malloc-backed `STORAGE_MODE_SHARED` buffer retained until command buffer retirement.
///
/// Used when `entries.len() > 256` (`> 4096` B) so the VM guest arena is never pressured and
/// multiple timestamp scatter flushes inside one command buffer never overwrite live arguments.
struct HostAllocPages {
    addr: usize,
    layout: Layout,
}

impl Drop for HostAllocPages {
    fn drop(&mut self) {
        // SAFETY: freed only once, after `RetainedHostBuffer::obj` is released.
        unsafe { alloc::dealloc(ptr::with_exposed_provenance_mut(self.addr), self.layout) };
    }
}

/// Host-malloc-backed `STORAGE_MODE_SHARED` buffer retained until command buffer retirement.
///
/// Used when `entries.len() > 256` (`> 4096` B) so the VM guest arena is never pressured and
/// multiple timestamp scatter flushes inside one command buffer never overwrite live arguments.
struct RetainedHostBuffer {
    obj: Obj,
    _pages: HostAllocPages,
}

impl RetainedHostBuffer {
    fn from_entries(mtl_device: u64, entries: &[TimestampScatterEntry]) -> Option<Self> {
        if mtl_device == 0 || entries.is_empty() {
            return None;
        }
        let byte_len = core::mem::size_of_val(entries);
        let page = 16384usize;
        let aligned = (byte_len + (page - 1)) & !(page - 1);
        let layout = Layout::from_size_align(aligned.max(page), page).ok()?;
        // SAFETY: `layout.size()` is non-zero and page-aligned.
        let raw_ptr = unsafe { alloc::alloc_zeroed(layout) };
        if raw_ptr.is_null() {
            return None;
        }
        // SAFETY: `raw_ptr` has `aligned >= byte_len` writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(entries.as_ptr().cast::<u8>(), raw_ptr, byte_len);
        }
        let mut info = WMTBufferInfo {
            length: layout.size() as u64,
            options: WMT_RESOURCE_STORAGE_MODE_SHARED | WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED,
            memory: MemPtr::from_ptr(raw_ptr),
            gpu_address: 0,
        };
        // SAFETY: `mtl_device` is a live `MTLDevice` and `info.memory` stays allocated until
        // `HostAllocPages::drop`, which runs after `obj` drops.
        let raw_buf = unsafe { MTLDevice_newBuffer(mtl_device, &raw mut info) };
        // SAFETY: `MTLDevice_newBuffer` returns a +1 retained handle or 0.
        let Some(obj) = (unsafe { Obj::adopt(raw_buf) }) else {
            // SAFETY: `raw_ptr` was allocated with `layout` above.
            unsafe { alloc::dealloc(raw_ptr, layout) };
            return None;
        };
        Some(Self {
            obj,
            _pages: HostAllocPages {
                addr: raw_ptr.expose_provenance(),
                layout,
            },
        })
    }
}

type ResolveFenceWait = (Arc<Mutex<Vec<CrossQueueSignal>>>, Option<Obj>, u64);

/// One slot in the queue's in-flight command-buffer ring (`InflightCommandBuffer`,
///
/// `d3d12_command_queue.cpp:1233`).
struct InflightCommandBuffer {
    cmdbuf: Option<Obj>,
    seq: u64,
    pool_id: usize,
    semaphore: *mut c_void,
    owes_cpu: bool,
    has_custom_resolves: bool,
    gpu_timestamps: bool,
    submit_gpu_ts: u64,
    ring_cap: u32,
    waits: Vec<(Obj, u64)>,
    resolve_pool_waits: Vec<(Weak<InflightPool>, u64)>,
    resolve_fence_waits: Vec<ResolveFenceWait>,
    resolves: Vec<InflightResolve>,
    signals: Vec<DeferredSignal>,
    samples: u64,
    sample_first: u64,
    sample_count: u32,
    sample_heaps: Vec<Arc<QueryValues>>,
    sample_values: Vec<(u32, u32, u32)>,
    pending_scatter: Vec<PendingScatter>,
    retained_objs: Vec<Obj>,
    retained_obj_filter: [u64; 32],
    retained_host_bufs: Vec<RetainedHostBuffer>,
}

// SAFETY: `semaphore` is a thread-safe OS semaphore handle (`HANDLE`), and `sample_heaps` holds
// `Arc<QueryValues>` handles.
unsafe impl Send for InflightCommandBuffer {}

impl InflightCommandBuffer {
    const fn new() -> Self {
        Self {
            cmdbuf: None,
            seq: 0,
            pool_id: 0,
            semaphore: ptr::null_mut(),
            owes_cpu: false,
            has_custom_resolves: false,
            gpu_timestamps: false,
            submit_gpu_ts: 0,
            ring_cap: TIMESTAMPS_PER_BUFFER,
            waits: Vec::new(),
            resolve_pool_waits: Vec::new(),
            resolve_fence_waits: Vec::new(),
            resolves: Vec::new(),
            signals: Vec::new(),
            samples: 0,
            sample_first: 0,
            sample_count: 0,
            sample_heaps: Vec::new(),
            sample_values: Vec::new(),
            pending_scatter: Vec::new(),
            retained_objs: Vec::new(),
            retained_obj_filter: [0; 32],
            retained_host_bufs: Vec::new(),
        }
    }

    fn clear_for_reuse(&mut self) {
        self.cmdbuf = None;
        self.semaphore = ptr::null_mut();
        self.owes_cpu = false;
        self.has_custom_resolves = false;
        self.gpu_timestamps = false;
        self.submit_gpu_ts = 0;
        self.ring_cap = TIMESTAMPS_PER_BUFFER;
        self.waits.clear();
        self.resolve_pool_waits.clear();
        self.resolve_fence_waits.clear();
        self.resolves.clear();
        self.signals.clear();
        self.samples = 0;
        self.sample_first = 0;
        self.sample_count = 0;
        let pool_id = self.pool_id;
        let seq = self.seq;
        for qv in self.sample_heaps.drain(..) {
            qv.mark_retired(pool_id, seq);
        }
        self.seq = 0;
        self.pool_id = 0;
        self.sample_values.clear();
        self.pending_scatter.clear();
        self.retained_objs.clear();
        self.retained_obj_filter = [0; 32];
        self.retained_host_bufs.clear();
    }

    /// Retains `handle` once per in-flight command buffer via `retained_obj_filter`.
    ///
    /// # Safety
    ///
    /// `handle` is 0 or a live Metal object handle valid for this command buffer's lifetime.
    unsafe fn retain_handle(&mut self, handle: u64) {
        if handle == 0 {
            return;
        }
        let slot = usize::try_from(((handle >> 4) ^ (handle >> 12)) & 31).unwrap_or(0);
        if self.retained_obj_filter[slot] == handle {
            return;
        }
        // SAFETY: caller contract guarantees `handle` is a live Metal object handle.
        if let Some(obj) = unsafe { Obj::retain(handle) } {
            self.retained_obj_filter[slot] = handle;
            self.retained_objs.push(obj);
        }
    }

    const fn ring_sampling(
        &mut self,
        samples: u64,
        ring_cap: u32,
        ring_done: u64,
    ) -> RingSampling<'_> {
        RingSampling {
            samples,
            ring_cap,
            ring_done,
            gpu_timestamps: self.gpu_timestamps,
            pool_id: self.pool_id,
            slot_seq: self.seq,
            sample_first: &mut self.sample_first,
            sample_count: &mut self.sample_count,
            sample_heaps: &mut self.sample_heaps,
            sample_values: &mut self.sample_values,
            pending_scatter: &mut self.pending_scatter,
        }
    }

    const fn ring_sampling_opt(
        &mut self,
        samples: u64,
        ring_cap: u32,
        ring_done: u64,
    ) -> Option<RingSampling<'_>> {
        if samples != 0 {
            Some(self.ring_sampling(samples, ring_cap, ring_done))
        } else {
            None
        }
    }
}

/// Sequence numbers and active slot count coordinating the submission thread and waiting thread
///
/// (`d3d12_command_queue.cpp:1221-1223`).
struct InflightSync {
    seq: u64,
    count: u32,
    stop: u64,
}

/// Shared pool of in-flight command buffers between [`Queue`] and its completion thread.
pub struct InflightPool {
    slots: [Mutex<InflightCommandBuffer>; COMMAND_QUEUE_SLOTS as usize],
    sync: Mutex<InflightSync>,
    seq_cv: Condvar,
    count_cv: Condvar,
    ring_cv: Condvar,
    cpu_work: AtomicU32,
    custom_resolves: AtomicU32,
    ring_done: AtomicU64,
    deferred_signals: Mutex<VecDeque<(u64, DeferredSignal)>>,
    retired_cv: Condvar,
    retired_seq: AtomicU64,
    cpu_wait_retired_seq: AtomicU64,
    pub last_resolve_seq: AtomicU64,
    pub last_cpu_wait_seq: AtomicU64,
    stopped: AtomicBool,
    pub last_valid_cpu_ts: AtomicU64,
    cmdbuf_slots: u32,
    device: *mut Device,
}

// SAFETY: `device` is a thread-safe COM `Device` pointer kept alive for the lifetime of `Queue`.
unsafe impl Send for InflightPool {}
// SAFETY: all mutable state on `InflightPool` is synchronized through `Mutex` or atomics.
unsafe impl Sync for InflightPool {}

impl InflightPool {
    fn new(device: *mut Device, cmdbuf_slots: u32) -> Arc<Self> {
        let mut seed_ts = 1u64;
        if !device.is_null() {
            // SAFETY: `device` is a live `Device` pointer for the lifetime of `Queue`.
            if let Some(mtl) = unsafe { (*device).mtl.as_ref() } {
                let mut cpu_ts = 0u64;
                let mut gpu_ts = 0u64;
                // SAFETY: `mtl` is a live `MTLDevice` and `cpu_ts`/`gpu_ts` are stack locals.
                unsafe {
                    MTLDevice_sampleTimestamps(mtl.handle(), &raw mut cpu_ts, &raw mut gpu_ts);
                }
                seed_ts = gpu_ts.max(1);
            }
        }
        let last_valid_cpu_ts = AtomicU64::new(seed_ts);
        Arc::new(Self {
            slots: core::array::from_fn(|_| Mutex::new(InflightCommandBuffer::new())),
            sync: Mutex::new(InflightSync {
                seq: 1,
                count: 0,
                stop: 0,
            }),
            seq_cv: Condvar::new(),
            count_cv: Condvar::new(),
            ring_cv: Condvar::new(),
            cpu_work: AtomicU32::new(0),
            custom_resolves: AtomicU32::new(0),
            ring_done: AtomicU64::new(0),
            deferred_signals: Mutex::new(VecDeque::new()),
            retired_cv: Condvar::new(),
            retired_seq: AtomicU64::new(0),
            cpu_wait_retired_seq: AtomicU64::new(0),
            last_resolve_seq: AtomicU64::new(0),
            last_cpu_wait_seq: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            last_valid_cpu_ts,
            cmdbuf_slots: cmdbuf_slots.clamp(1, COMMAND_QUEUE_SLOTS),
            device,
        })
    }

    /// Returns whether any committed command buffer with CPU resolves has not yet retired.
    #[must_use]
    pub fn has_pending_resolves(&self) -> bool {
        self.retired_seq.load(Ordering::Acquire) < self.last_resolve_seq.load(Ordering::Acquire)
    }

    /// Returns whether any committed command buffer with CPU resolves or CPU waits has not retired.
    #[must_use]
    pub fn has_pending_cpu_deferrals(&self) -> bool {
        self.cpu_work.load(Ordering::Acquire) != 0
            || self.has_pending_resolves()
            || self.cpu_wait_retired_seq.load(Ordering::Acquire)
                < self.last_cpu_wait_seq.load(Ordering::Acquire)
    }

    fn min_gpu_ts(&self) -> u64 {
        if self.device.is_null() {
            1
        } else {
            // SAFETY: `self.device` is kept alive by the owning `Queue`.
            unsafe { (&*self.device).min_gpu_ts }.max(1)
        }
    }

    fn record_last_gpu_ts(&self, ts: u64) {
        if !self.device.is_null() {
            // SAFETY: `self.device` is kept alive by the owning `Queue`.
            unsafe { (&*self.device).last_gpu_ts.fetch_max(ts, Ordering::Relaxed) };
        }
    }

    /// Returns the unique queue pool identifier for cross-queue query tracking.
    #[must_use]
    pub fn pool_id(&self) -> usize {
        core::ptr::from_ref(self) as usize
    }

    /// Returns the highest command-buffer sequence retired by this pool's completion thread.
    #[must_use]
    pub fn retired_seq(&self) -> u64 {
        self.retired_seq.load(Ordering::Acquire)
    }

    /// Blocks until `self.retired_seq() >= target_seq` or this pool's wait thread has exited.
    pub fn wait_retired_seq(&self, target_seq: u64) {
        if target_seq == 0 || self.retired_seq.load(Ordering::Acquire) >= target_seq {
            return;
        }
        let mut guard = lock(&self.deferred_signals);
        while self.retired_seq.load(Ordering::Acquire) < target_seq
            && !self.stopped.load(Ordering::Acquire)
        {
            guard = self
                .retired_cv
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(guard);
    }

    fn owe(&self, inflight: &mut InflightCommandBuffer) {
        if inflight.owes_cpu {
            return;
        }
        inflight.owes_cpu = true;
        self.cpu_work.fetch_add(1, Ordering::Relaxed);
    }

    fn finish_cpu_work(&self) {
        self.cpu_work.fetch_sub(1, Ordering::Release);
    }

    fn waiting_thread_loop(&self) {
        boost_thread_priority();
        let mut internal_seq = 1u64;
        let mut sample_scratch_values = Vec::<u64>::new();
        loop {
            {
                let mut sync = lock(&self.sync);
                while sync.seq == internal_seq {
                    sync = self
                        .seq_cv
                        .wait(sync)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                if sync.stop == internal_seq {
                    drop(sync);
                    let _guard = lock(&self.deferred_signals);
                    self.stopped.store(true, Ordering::Release);
                    self.retired_cv.notify_all();
                    break;
                }
            }

            let slot_idx =
                usize::try_from(internal_seq % u64::from(self.cmdbuf_slots)).unwrap_or(0);
            {
                let _pool = Pool::new();
                {
                    let mut inflight = lock(&self.slots[slot_idx]);
                    let cmdbuf_handle = inflight.cmdbuf.as_ref().map_or(0, Obj::handle);
                    if cmdbuf_handle != 0 {
                        // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                        let status = unsafe { MTLCommandBuffer_status(cmdbuf_handle) };
                        if status <= WMT_COMMAND_BUFFER_STATUS_SCHEDULED {
                            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                            unsafe { MTLCommandBuffer_waitUntilCompleted(cmdbuf_handle) };
                        }
                    }
                    crate::scope!("queue.(retire a completed command buffer)");
                    let status = if cmdbuf_handle != 0 {
                        // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                        unsafe { MTLCommandBuffer_status(cmdbuf_handle) }
                    } else {
                        0
                    };
                    let failed = status == WMT_COMMAND_BUFFER_STATUS_ERROR;
                    if failed {
                        let desc = cmdbuf_error_description(cmdbuf_handle);
                        crate::err!("Device error: {desc}");
                        if !self.device.is_null() {
                            // SAFETY: `self.device` is kept alive by the owning `Queue`.
                            let dev = unsafe { &*self.device };
                            crate::device::null::reset_atomic64_locks(dev);
                        }
                    }

                    release_semaphore(inflight.semaphore);

                    let n = inflight.sample_count;
                    if n > 0 {
                        if !inflight.sample_values.is_empty() {
                            let cap_u32 = inflight.ring_cap.max(1);
                            let cap = u64::from(cap_u32);
                            sample_scratch_values.resize(n as usize, 0);
                            let first = u32::try_from(inflight.sample_first % cap).unwrap_or(0);
                            let head = n.min(cap_u32 - first);
                            // SAFETY: `inflight.samples` is a live `MTLCounterSampleBuffer` and
                            // `sample_scratch_values` has at least `head` `u64` elements.
                            unsafe {
                                MTLCounterSampleBuffer_resolveCounterRange(
                                    inflight.samples,
                                    first,
                                    head,
                                    sample_scratch_values.as_mut_ptr().cast::<c_void>(),
                                    u64::from(head) * 8,
                                );
                            }
                            if head < n {
                                let tail = n - head;
                                // SAFETY: `head < n` and `sample_scratch_values.len() == n`.
                                let tail_ptr = unsafe {
                                    sample_scratch_values.as_mut_ptr().add(head as usize)
                                };
                                // SAFETY: `inflight.samples` is live and `tail_ptr` has `tail`
                                // elements.
                                unsafe {
                                    MTLCounterSampleBuffer_resolveCounterRange(
                                        inflight.samples,
                                        0,
                                        tail,
                                        tail_ptr.cast::<c_void>(),
                                        u64::from(tail) * 8,
                                    );
                                }
                            }
                        }
                        self.ring_done
                            .store(inflight.sample_first + u64::from(n), Ordering::Release);
                        {
                            let _sync = lock(&self.sync);
                            self.ring_cv.notify_all();
                        }
                    } else {
                        sample_scratch_values.clear();
                    }
                    if !inflight.sample_values.is_empty() {
                        let scratch = if n > 0 {
                            sample_scratch_values.as_slice()
                        } else {
                            &[]
                        };
                        let mut floor = self
                            .last_valid_cpu_ts
                            .load(Ordering::Acquire)
                            .max(inflight.submit_gpu_ts)
                            .max(self.min_gpu_ts());
                        for &(index, heap_idx, value_slot) in &inflight.sample_values {
                            if let Some(qv) = inflight.sample_heaps.get(heap_idx as usize) {
                                let idx = index as usize;
                                let raw = scratch.get(idx).copied().unwrap_or(0);
                                let candidate = if raw != 0 && raw != DONT_SAMPLE {
                                    raw
                                } else {
                                    let prefix_end = idx.min(scratch.len());
                                    let prev_in_cb = scratch[..prefix_end]
                                        .iter()
                                        .rev()
                                        .copied()
                                        .find(|&v| v != 0 && v != DONT_SAMPLE);
                                    let suffix_start = idx.saturating_add(1).min(scratch.len());
                                    let next_in_cb = scratch[suffix_start..]
                                        .iter()
                                        .copied()
                                        .find(|&v| v != 0 && v != DONT_SAMPLE);
                                    match (prev_in_cb, next_in_cb) {
                                        (Some(p), Some(n)) => p.min(n),
                                        (Some(p), None) => p,
                                        (None, Some(n)) => n,
                                        (None, None) => floor,
                                    }
                                };
                                let val = candidate.max(floor);
                                floor = val;
                                qv.store(value_slot as usize, val);
                            }
                        }
                        self.last_valid_cpu_ts.fetch_max(floor, Ordering::AcqRel);
                        self.record_last_gpu_ts(floor);
                    }
                    let my_pool_id = self.pool_id();
                    let seq = inflight.seq;
                    for qv in inflight.sample_heaps.drain(..) {
                        qv.mark_retired(my_pool_id, seq);
                    }

                    if inflight.owes_cpu && !failed && !inflight.resolves.is_empty() {
                        for (weak_pool, target_seq) in &inflight.resolve_pool_waits {
                            if let Some(pool) = weak_pool.upgrade() {
                                pool.wait_retired_seq(*target_seq);
                            }
                        }
                        for (signals, shared_opt, wait_val) in &inflight.resolve_fence_waits {
                            if let Some(shared) = shared_opt {
                                // SAFETY: `shared` is a live `MTLSharedEvent`.
                                unsafe {
                                    MTLSharedEvent_waitUntilSignaledValue(
                                        shared.handle(),
                                        *wait_val,
                                        u64::MAX,
                                    );
                                }
                            }
                            let mut targets: Vec<(Arc<Self>, u64)> = Vec::new();
                            {
                                let sigs = lock(signals);
                                for s in sigs.iter() {
                                    if s.pool_id == my_pool_id || s.value < *wait_val {
                                        continue;
                                    }
                                    if let Some(pool) = s.pool.upgrade() {
                                        if let Some(existing) = targets
                                            .iter_mut()
                                            .find(|(p, _)| p.pool_id() == s.pool_id)
                                        {
                                            existing.1 = existing.1.min(s.target_seq);
                                        } else {
                                            targets.push((pool, s.target_seq));
                                        }
                                    }
                                }
                            }
                            for (pool, target_seq) in targets {
                                pool.wait_retired_seq(target_seq);
                            }
                        }
                    }
                    for r in &inflight.resolves {
                        if let Some(qv) = &r.values {
                            qv.wait_retired(&r.pending_deps);
                            resolve_qv_cpu_range(
                                qv,
                                r.values_base,
                                r.start,
                                r.count,
                                r.dst.cast::<u64>(),
                                &r.aliases,
                                &self.last_valid_cpu_ts,
                            );
                            continue;
                        }
                        let dst = r.dst.cast::<u64>();
                        if r.samples == 0 {
                            if !dst.is_null() {
                                let fallback = sanitize_cpu_timestamp(0, &self.last_valid_cpu_ts);
                                for k in 0..(r.count as usize) {
                                    // SAFETY: `dst.add(k)` points within `r.count` `u64` elements.
                                    let out = unsafe { dst.add(k) };
                                    // SAFETY: `out` is writable inside `dst`.
                                    unsafe { *out = fallback };
                                }
                                for &(slot, _) in &r.aliases {
                                    // SAFETY: `dst.add(slot)` points to an 8-byte `u64` slot.
                                    let out = unsafe { dst.add(slot as usize) };
                                    // SAFETY: `out` is writable inside `dst`.
                                    unsafe { *out = fallback };
                                }
                            }
                            continue;
                        }
                        let byte_len = u64::from(r.count) * 8;
                        // SAFETY: `r.samples` is a live `MTLCounterSampleBuffer` and `r.dst`
                        // points to `byte_len` writable bytes.
                        unsafe {
                            MTLCounterSampleBuffer_resolveCounterRange(
                                r.samples, r.start, r.count, r.dst, byte_len,
                            );
                        }
                        if !dst.is_null() {
                            for k in 0..(r.count as usize) {
                                // SAFETY: `dst.add(k)` points within `r.count` `u64` elements.
                                let out = unsafe { dst.add(k) };
                                // SAFETY: `out` was just populated by `resolveCounterRange`.
                                let raw = unsafe { *out };
                                // SAFETY: write sanitized non-zero monotonic fallback tick.
                                unsafe {
                                    *out = sanitize_cpu_timestamp(raw, &self.last_valid_cpu_ts);
                                };
                            }
                            for &(slot, sample) in &r.aliases {
                                // SAFETY: `dst.add(slot)` points to an 8-byte slot in `r.dst`.
                                let slot_ptr = unsafe { dst.add(slot as usize) }.cast::<c_void>();
                                // SAFETY: `r.samples` is live and `slot_ptr` is 8 writable
                                // bytes.
                                unsafe {
                                    MTLCounterSampleBuffer_resolveCounterRange(
                                        r.samples, sample, 1, slot_ptr, 8,
                                    );
                                }
                                // SAFETY: `dst.add(slot)` points to an 8-byte `u64` slot.
                                let out = unsafe { dst.add(slot as usize) };
                                // SAFETY: `out` was just populated by `resolveCounterRange`.
                                let raw = unsafe { *out };
                                // SAFETY: write sanitized non-zero monotonic fallback tick.
                                unsafe {
                                    *out = sanitize_cpu_timestamp(raw, &self.last_valid_cpu_ts);
                                };
                            }
                        }
                    }
                    let owes_cpu = inflight.owes_cpu;
                    let waits = core::mem::take(&mut inflight.waits);
                    let signals = core::mem::take(&mut inflight.signals);
                    if inflight.has_custom_resolves {
                        self.custom_resolves.fetch_sub(1, Ordering::Release);
                    }
                    inflight.clear_for_reuse();
                    drop(inflight);

                    {
                        let _deferred = lock(&self.deferred_signals);
                        self.retired_seq.store(internal_seq, Ordering::Release);
                        self.retired_cv.notify_all();
                    }

                    if owes_cpu && !failed {
                        for (shared, value) in &waits {
                            // SAFETY: `shared` is a live `MTLSharedEvent`.
                            unsafe {
                                MTLSharedEvent_waitUntilSignaledValue(
                                    shared.handle(),
                                    *value,
                                    u64::MAX,
                                );
                            }
                        }
                    }
                    for d in &signals {
                        if d.gpu_shared_encoded && !failed {
                            d.generation.advance_cpu_shared(d.value);
                        } else {
                            d.generation.advance_shared(d.value);
                            if d.forward || failed {
                                d.fence.forward(&d.generation, d.value);
                            }
                        }
                        d.fence.finish_cpu_pending();
                    }
                    let drained = {
                        let mut deferred = lock(&self.deferred_signals);
                        self.cpu_wait_retired_seq
                            .store(internal_seq, Ordering::Release);
                        let mut ready = Vec::new();
                        while deferred
                            .front()
                            .is_some_and(|(seq, _)| *seq <= internal_seq)
                        {
                            if let Some((_, sig)) = deferred.pop_front() {
                                ready.push(sig);
                            }
                        }
                        ready
                    };
                    for d in drained {
                        if d.gpu_shared_encoded && !failed {
                            d.generation.advance_cpu_shared(d.value);
                        } else {
                            d.generation.advance_shared(d.value);
                        }
                        d.fence.finish_cpu_pending();
                    }
                    if owes_cpu {
                        self.finish_cpu_work();
                    }
                }
            }

            {
                let mut sync = lock(&self.sync);
                sync.count -= 1;
            }
            self.count_cv.notify_one();
            internal_seq += 1;
        }
    }
}

/// Fence signal deferred behind [`QueueCommitState::deferred_present_copy`].
pub struct PendingPresentSignal {
    pub fence: Arc<Fence>,
    pub generation: Generation,
    pub value: u64,
    pub queue_signals: Arc<Mutex<Vec<CrossQueueSignal>>>,
}

/// Weakly-referenced handle allowing [`FenceObject`] to flush a queue's deferred present copy.
pub struct QueueFlushHandle {
    queue: Mutex<usize>,
}

impl QueueFlushHandle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(0),
        })
    }

    /// Flushes any pending deferred present copy and signals on the owning queue if still live.
    pub fn flush(&self) {
        let guard = lock(&self.queue);
        if *guard != 0 {
            // SAFETY: `*guard` is the live `Queue` pointer, kept valid while `self.queue` is
            // locked because `Queue::drop` clears `*guard = 0` under this same lock before
            // tearing down `Queue`.
            let q = unsafe { &*ptr::with_exposed_provenance::<Queue>(*guard) };
            q.flush_deferred_present_copy();
        }
    }

    /// Queries live deferred-present state for `fence` (`has_any`, `min_value`, `ready_on_gpu`).
    #[must_use]
    pub fn deferred_state_for_fence(&self, fence: &Arc<Fence>) -> (bool, Option<u64>, bool) {
        let guard = lock(&self.queue);
        if *guard != 0 {
            // SAFETY: `*guard` is the live `Queue` pointer protected by `self.queue`.
            let q = unsafe { &*ptr::with_exposed_provenance::<Queue>(*guard) };
            q.deferred_state_for_fence(fence)
        } else {
            (false, None, false)
        }
    }
}

/// Submission-side state protected by `mutex_commit_` (`d3d12_command_queue.cpp:1357`).
pub struct QueueCommitState {
    pub order: OrderState,
    pub merge: MergePlan,
    pub timestamps: TimestampState,
    pub gpu_timestamps: bool,
    pub open: bool,
    pub open_seq: u64,
    pub last_committed_seq: u64,
    pub execute_calls: u64,
    pub timeline_value: u64,
    pub pending_waits: Vec<(Arc<Obj>, u64)>,
    pub pending_cpu_waits: Vec<(Obj, u64)>,
    pub pending_resolve_pool_waits: Vec<(Weak<InflightPool>, u64)>,
    pub pending_resolve_fence_waits: Vec<ResolveFenceWait>,
    pub blocked_on_cpu_event: Option<(Arc<Obj>, u64)>,
    pub deferred_present_copy: Option<crate::device::DeferredPresentCopy>,
    pub deferred_present_signals: Vec<PendingPresentSignal>,
}

impl QueueCommitState {
    fn new(serial: bool) -> Self {
        let merge = settings().enabled(Flags::MERGE);
        let deferred_resolves = settings().enabled(Flags::DEFER_RESOLVES);
        let extended = settings().enabled(Flags::MERGE_EXTENDED);
        let superset = extended && settings().enabled(Flags::MERGE_SUPERSET);
        Self {
            order: OrderState::new(serial),
            merge: MergePlan::new(merge, deferred_resolves, extended).with_superset(superset),
            timestamps: TimestampState::new(),
            gpu_timestamps: settings().enabled(Flags::GPU_TIMESTAMPS),
            open: false,
            open_seq: 1,
            last_committed_seq: 0,
            execute_calls: 0,
            timeline_value: 0,
            pending_waits: Vec::new(),
            pending_cpu_waits: Vec::new(),
            pending_resolve_pool_waits: Vec::new(),
            pending_resolve_fence_waits: Vec::new(),
            blocked_on_cpu_event: None,
            deferred_present_copy: None,
            deferred_present_signals: Vec::new(),
        }
    }
}

/// `MTLD3D12CommandQueueImpl` (`d3d12_command_queue.cpp:1227`).
///
/// Primary vtable pointer (`ID3D12CommandQueue`) sits at offset 0; the companion
/// `IMTLSwapChainFactory` vtable pointer sits at [`Queue::FACTORY_OFFSET`].
#[repr(C)]
pub struct Queue {
    pub vtbl: &'static ID3D12CommandQueueVtbl,
    pub swapchain_factory_vtbl: &'static IMTLSwapChainFactoryVtbl,
    pub com: ComObject,
    pub private_data: PrivateData,
    pub device: *mut Device,
    pub mtl_queue: Option<Obj>,
    pub timeline: Option<Arc<Obj>>,
    pub frame_gen: Mutex<FrameGen>,
    pub desc: CommandQueueDesc,
    pub holds_device_ref: bool,
    pub fences: [Option<Obj>; FENCE_COUNT],
    pub pool: Arc<InflightPool>,
    pub commit: Mutex<QueueCommitState>,
    pub wait_thread: Option<JoinHandle<()>>,
    pub queue_index: u32,
    pub signal_timeline: bool,
    pub flush_handle: Arc<QueueFlushHandle>,
}

impl ComRefCounted for Queue {
    fn com(&self) -> &ComObject {
        &self.com
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if let Ok(fg) = self.frame_gen.lock()
            && fg.running()
        {
            fg.drain();
        }
        self.flush_deferred_present_copy();
        *lock(&self.flush_handle.queue) = 0;
        {
            let commit = lock(&self.commit);
            if commit.open {
                let slot_idx = usize::try_from(commit.open_seq % u64::from(self.pool.cmdbuf_slots))
                    .unwrap_or(0);
                let inflight = lock(&self.pool.slots[slot_idx]);
                self.commit_open_cmdbuf(commit, inflight);
            } else {
                drop(commit);
            }
            let mut sync = lock(&self.pool.sync);
            let stop_seq = sync.seq;
            sync.stop = stop_seq;
            sync.seq = stop_seq + 1;
        }
        self.pool.seq_cv.notify_one();
        if let Some(handle) = self.wait_thread.take() {
            wait_until_finished(handle);
            dump::save_dumps();
        }
        if self.holds_device_ref && !self.device.is_null() {
            // SAFETY: `self.holds_device_ref` guarantees `self` owns one public reference to
            // `self.device`.
            unsafe { com::release_com(self.device) };
        }
    }
}

impl Queue {
    /// Byte offset of `swapchain_factory_vtbl` inside `Queue` (`IMTLSwapChainFactory` companion
    ///
    /// pointer).
    pub const FACTORY_OFFSET: usize = offset_of!(Self, swapchain_factory_vtbl);

    /// Constructs an in-process test [`Queue`] bound to `device` without spawning a background
    ///
    /// waiting thread.
    #[must_use]
    pub fn new_for_test(device: *mut Device) -> Self {
        Self {
            vtbl: &QUEUE_VTBL,
            swapchain_factory_vtbl: &SWAPCHAIN_FACTORY_VTBL,
            com: ComObject::new(),
            private_data: PrivateData::default(),
            device,
            mtl_queue: None,
            timeline: None,
            frame_gen: Mutex::new(FrameGen::new()),
            desc: CommandQueueDesc {
                r#type: 0,
                priority: 0,
                flags: 0,
                node_mask: 1,
            },
            holds_device_ref: false,
            fences: core::array::from_fn(|_| None),
            pool: InflightPool::new(device, COMMAND_QUEUE_SLOTS),
            commit: Mutex::new(QueueCommitState::new(serial_from_env(None, None))),
            wait_thread: None,
            queue_index: 0,
            signal_timeline: false,
            flush_handle: QueueFlushHandle::new(),
        }
    }

    /// Constructs a test [`Queue`] with its background waiting thread running.
    #[cfg(test)]
    #[must_use]
    pub fn new_spawned_for_test(device: *mut Device) -> Self {
        let pool = InflightPool::new(device, COMMAND_QUEUE_SLOTS);
        let thread_pool = Arc::clone(&pool);
        let wait_thread = std::thread::Builder::new()
            .name("dxmt-test-wait".to_owned())
            .spawn(move || thread_pool.waiting_thread_loop())
            .ok();
        Self {
            vtbl: &QUEUE_VTBL,
            swapchain_factory_vtbl: &SWAPCHAIN_FACTORY_VTBL,
            com: ComObject::new(),
            private_data: PrivateData::default(),
            device,
            mtl_queue: None,
            timeline: None,
            frame_gen: Mutex::new(FrameGen::new()),
            desc: CommandQueueDesc {
                r#type: 0,
                priority: 0,
                flags: 0,
                node_mask: 1,
            },
            holds_device_ref: false,
            fences: core::array::from_fn(|_| None),
            pool,
            commit: Mutex::new(QueueCommitState::new(serial_from_env(None, None))),
            wait_thread,
            queue_index: 0,
            signal_timeline: false,
            flush_handle: QueueFlushHandle::new(),
        }
    }

    /// Constructs a test [`Queue`] equipped with a per-queue `MTLSharedEvent` timeline.
    #[cfg(test)]
    #[must_use]
    pub fn new_with_timeline_for_test(device: *mut Device, mtl_queue: Obj, spawned: bool) -> Self {
        let mut q = if spawned {
            Self::new_spawned_for_test(device)
        } else {
            Self::new_for_test(device)
        };
        let mtl_dev = q.mtl_device_handle();
        if mtl_dev != 0 {
            // SAFETY: `mtl_dev` is a live test `MTLDevice` handle.
            let raw_tl = unsafe { MTLDevice_newSharedEvent(mtl_dev) };
            // SAFETY: `newSharedEvent` returns a +1 object handle or 0.
            q.timeline = unsafe { Obj::adopt(raw_tl) }.map(Arc::new);
        }
        q.mtl_queue = Some(mtl_queue);
        q.signal_timeline = true;
        q
    }

    fn owe_ring_sample(&self, inflight: &mut InflightCommandBuffer) {
        if !inflight.gpu_timestamps && !settings().enabled(Flags::GPU_FENCE_SIGNAL) {
            self.pool.owe(inflight);
        }
    }

    fn mtl_device_obj(&self) -> Option<&Obj> {
        if self.device.is_null() {
            return None;
        }
        // SAFETY: `self.device` is valid for the lifetime of `self`.
        unsafe { (*self.device).mtl.as_ref() }
    }

    fn mtl_device_handle(&self) -> u64 {
        self.mtl_device_obj().map_or(0, Obj::handle)
    }

    fn open_cmdbuf(&self, commit: &mut QueueCommitState) -> (usize, u64) {
        if commit.open {
            let slot_idx =
                usize::try_from(commit.open_seq % u64::from(self.pool.cmdbuf_slots)).unwrap_or(0);
            let handle = lock(&self.pool.slots[slot_idx])
                .cmdbuf
                .as_ref()
                .map_or(0, Obj::handle);
            return (slot_idx, handle);
        }
        let seq = {
            crate::scope!("queue.(wait for a command buffer slot)");
            let mut sync = lock(&self.pool.sync);
            while sync.count >= self.pool.cmdbuf_slots {
                sync = self
                    .pool
                    .count_cv
                    .wait(sync)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            sync.seq
        };
        crate::scope!("queue.(new command buffer)");
        let slot_idx = usize::try_from(seq % u64::from(self.pool.cmdbuf_slots)).unwrap_or(0);
        let mtl_queue = self.mtl_queue.as_ref().map_or(0, Obj::handle);
        // SAFETY: `mtl_queue` is 0 (in fake tests) or a live `MTLCommandQueue` handle.
        let raw_cmdbuf = unsafe { MTLCommandQueue_commandBuffer(mtl_queue) };
        // SAFETY: `commandBuffer` returns an autoreleased `MTLCommandBuffer` handle or 0.
        let cmdbuf_obj = unsafe { Obj::retain(raw_cmdbuf) };
        let handle = cmdbuf_obj.as_ref().map_or(0, Obj::handle);
        {
            let mut inflight = lock(&self.pool.slots[slot_idx]);
            inflight.cmdbuf = cmdbuf_obj;
            inflight.seq = seq;
            inflight.pool_id = self.pool.pool_id();
        }
        commit.open = true;
        commit.open_seq = seq;
        (slot_idx, handle)
    }

    fn drain_pending_waits(commit: &mut QueueCommitState, cmdbuf_handle: u64) {
        for (ev, val) in commit.pending_waits.drain(..) {
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `ev` is a live
            // `MTLEvent` or `MTLSharedEvent`.
            unsafe { MTLCommandBuffer_encodeWaitForEvent(cmdbuf_handle, ev.handle(), val) };
        }
    }

    fn order_encoder(
        order: &mut OrderState,
        cur_ref: &EncoderData,
        merged: &[*mut EncoderData],
        strict: bool,
        wait_prev: bool,
        allow_early: bool,
    ) -> u16 {
        let prev = order.prev_encoder_fence;
        if order.order_precise {
            return order.order_precise(cur_ref, merged, strict, wait_prev, allow_early);
        }
        let fence = order.order(Some(cur_ref), strict, allow_early);
        if wait_prev {
            order.append_prev_wait(prev);
        }
        fence
    }

    fn advance_barriers_until_with_prune(
        order: &mut OrderState,
        lists: &[&List],
        list_idx: usize,
        max_call: u32,
        prune_raw: bool,
    ) {
        if !order.order_precise {
            return;
        }
        let Some(sub) = lists.get(list_idx).map(merge::AsSubmission::as_submission) else {
            return;
        };
        let mut cur = order.barrier_cursors[list_idx];
        while cur < sub.barrier_events.len() {
            let ev = &sub.barrier_events[cur];
            if ev.barrier_id > max_call {
                break;
            }
            order.advance_barriers_with_prune(ev, prune_raw);
            cur += 1;
        }
        order.barrier_cursors[list_idx] = cur;
    }

    fn advance_barriers_until(
        order: &mut OrderState,
        lists: &[&List],
        list_idx: usize,
        max_call: u32,
    ) {
        Self::advance_barriers_until_with_prune(order, lists, list_idx, max_call, true);
    }

    fn replay_barrier_range(
        order: &mut OrderState,
        lists: &[&List],
        list_idx: usize,
        start: usize,
        end: usize,
    ) {
        if !order.order_precise || end <= start {
            return;
        }
        let Some(sub) = lists.get(list_idx).map(merge::AsSubmission::as_submission) else {
            return;
        };
        for ev in &sub.barrier_events[start..end] {
            order.advance_barriers_with_prune(ev, true);
        }
    }

    fn commit_open_cmdbuf_locked(
        &self,
        commit: &mut QueueCommitState,
        mut inflight: MutexGuard<'_, InflightCommandBuffer>,
    ) {
        if !commit.open {
            drop(inflight);
            return;
        }
        crate::scope!("queue.(commit)");
        crate::count!("#command buffers committed", 1);
        if !self.device.is_null() {
            // SAFETY: `self.device` is a live `Device` pointer for the lifetime of `Queue`.
            crate::device::residency::flush(unsafe { &*self.device });
        }
        let cmdbuf_handle = inflight.cmdbuf.as_ref().map_or(0, Obj::handle);
        if self.signal_timeline
            && let Some(tl) = &self.timeline
            && cmdbuf_handle != 0
        {
            commit.timeline_value += 1;
            let t = commit.timeline_value;
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `tl` is a live
            // `MTLSharedEvent`.
            unsafe { MTLCommandBuffer_encodeSignalEvent(cmdbuf_handle, tl.handle(), t) };
        }
        if !commit.pending_cpu_waits.is_empty() {
            if !inflight.owes_cpu {
                self.pool.owe(&mut inflight);
            }
            inflight.waits.append(&mut commit.pending_cpu_waits);
        }
        if !inflight.waits.is_empty() {
            self.pool
                .last_cpu_wait_seq
                .fetch_max(inflight.seq, Ordering::Release);
        }
        if !inflight.resolves.is_empty() || inflight.has_custom_resolves {
            self.pool
                .last_resolve_seq
                .fetch_max(inflight.seq, Ordering::Release);
        }
        inflight.submit_gpu_ts = if self.device.is_null() {
            1
        } else {
            // SAFETY: `self.device` is kept alive by the owning `Queue`.
            unsafe { (&*self.device).sample_gpu_ts() }
        };
        commit.last_committed_seq = inflight.seq;
        // SAFETY: `cmdbuf_handle` is 0 or a live `MTLCommandBuffer` handle.
        unsafe { MTLCommandBuffer_commit(cmdbuf_handle) };
        commit.open = false;
        if self.wait_thread.is_none() {
            {
                let _guard = lock(&self.pool.deferred_signals);
                self.pool
                    .retired_seq
                    .store(commit.last_committed_seq, Ordering::Release);
                self.pool
                    .cpu_wait_retired_seq
                    .store(commit.last_committed_seq, Ordering::Release);
                self.pool.retired_cv.notify_all();
            }
            if inflight.has_custom_resolves {
                self.pool.custom_resolves.fetch_sub(1, Ordering::Release);
            }
            if inflight.owes_cpu {
                self.pool.finish_cpu_work();
            }
            for d in &inflight.signals {
                d.fence.finish_cpu_pending();
            }
            inflight.clear_for_reuse();
            drop(inflight);
            return;
        }
        drop(inflight);
        {
            let mut sync = lock(&self.pool.sync);
            sync.seq += 1;
            sync.count += 1;
        }
        self.pool.seq_cv.notify_one();
    }

    fn commit_open_cmdbuf(
        &self,
        mut commit: MutexGuard<'_, QueueCommitState>,
        inflight: MutexGuard<'_, InflightCommandBuffer>,
    ) {
        self.commit_open_cmdbuf_locked(&mut commit, inflight);
        drop(commit);
    }

    fn flush_ring_to_results(
        &self,
        commit: &mut QueueCommitState,
        inflight: &mut InflightCommandBuffer,
        cmdbuf_handle: u64,
        mtl_device: u64,
    ) {
        if inflight.pending_scatter.is_empty() || !commit.gpu_timestamps {
            return;
        }
        let ring_handle = commit.timestamps.ring.as_ref().map_or(0, Obj::handle);
        let ring_resolved_handle = commit
            .timestamps
            .ring_resolved
            .as_ref()
            .map_or(0, Obj::handle);
        if ring_handle == 0
            || ring_resolved_handle == 0
            || cmdbuf_handle == 0
            || self.device.is_null()
        {
            inflight.pending_scatter.clear();
            commit.timestamps.sample_fences.clear();
            commit.timestamps.flushed_cursor = commit.timestamps.ring_next;
            return;
        }
        // SAFETY: `self.device` stays alive for the lifetime of `self`.
        let Some(pso) = (unsafe { (*self.device).scatter_timestamps_pso() }) else {
            inflight.pending_scatter.clear();
            commit.timestamps.sample_fences.clear();
            commit.timestamps.flushed_cursor = commit.timestamps.ring_next;
            return;
        };
        let ring_resolved_key = ptr::with_exposed_provenance::<c_void>(
            usize::try_from(ring_resolved_handle).unwrap_or(0),
        );
        let cap_u32 = commit.timestamps.ring_cap.max(1);
        let cap = u64::from(cap_u32);
        let from = commit.timestamps.flushed_cursor;
        let to = commit.timestamps.ring_next;
        let resolve_len = u32::try_from(to.wrapping_sub(from).min(cap)).unwrap_or(0);
        let mut blit_fence = NO_FENCE;
        if resolve_len > 0 {
            let first = u32::try_from(from % cap).unwrap_or(0);
            let head = resolve_len.min(cap_u32 - first);
            let mut resolve_cmds = [WmtcmdBlitResolvecounters {
                r#type: WMT_BLIT_COMMAND_RESOLVE_COUNTERS,
                reserved: [0; 3],
                next: MemPtr::NULL,
                sample_buffer: ring_handle,
                start: first,
                len: head,
                dst_buffer: ring_resolved_handle,
                dst_offset: u64::from(first) * 8,
            }; 2];
            let tail_ptr = if head < resolve_len {
                let tail = resolve_len - head;
                resolve_cmds[1] = WmtcmdBlitResolvecounters {
                    r#type: WMT_BLIT_COMMAND_RESOLVE_COUNTERS,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    sample_buffer: ring_handle,
                    start: 0,
                    len: tail,
                    dst_buffer: ring_resolved_handle,
                    dst_offset: 0,
                };
                let second_ptr = ptr::from_ref(&resolve_cmds[1]).cast::<u8>();
                resolve_cmds[0].next = MemPtr::from_ptr(second_ptr);
                ptr::from_mut(&mut resolve_cmds[1]).cast::<WmtcmdBase>()
            } else {
                ptr::from_mut(&mut resolve_cmds[0]).cast::<WmtcmdBase>()
            };
            let head_ptr = ptr::from_mut(&mut resolve_cmds[0]).cast::<WmtcmdBase>();
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
            let blit_enc = unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) };
            set_cstr_label(blit_enc, c"flush_ring_resolve");
            blit_fence = commit
                .order
                .order_scatter_blit(&commit.timestamps.sample_fences, ring_resolved_key);
            // SAFETY: `blit_enc` is a live `MTLBlitCommandEncoder` and `head_ptr..tail_ptr` is
            // valid.
            unsafe {
                commit
                    .order
                    .encode_blit(blit_enc, blit_fence, head_ptr, tail_ptr);
            }
            // SAFETY: `blit_enc` is ended once.
            unsafe { MTLCommandEncoder_endEncoding(blit_enc) };
        }

        let mut seen_keys = Vec::<*const c_void>::new();
        let mut unique_handles = Vec::<u64>::new();
        for item in &inflight.pending_scatter {
            let key_ptr = ptr::with_exposed_provenance(item.results_key);
            if !seen_keys.contains(&key_ptr) {
                seen_keys.push(key_ptr);
                let h = item.results_obj.handle();
                if h != 0 {
                    unique_handles.push(h);
                }
            }
        }
        for &h in &unique_handles {
            // SAFETY: each handle came from a live `item.results_obj` `MTLBuffer`.
            unsafe { inflight.retain_handle(h) };
        }
        let scatter_fence =
            commit
                .order
                .order_scatter_compute(blit_fence, &seen_keys, ring_resolved_key);

        let mut runs = Vec::<(
            u64,
            Option<u64>,
            Vec<TimestampScatterEntry>,
            TimestampScatterParams,
        )>::new();
        let mut idx = 0usize;
        while idx < inflight.pending_scatter.len() {
            let key = inflight.pending_scatter[idx].results_key;
            let res_handle = inflight.pending_scatter[idx].results_obj.handle();
            let mut end = idx + 1;
            while end < inflight.pending_scatter.len()
                && inflight.pending_scatter[end].results_key == key
            {
                end += 1;
            }
            if res_handle != 0 {
                let slice = &inflight.pending_scatter[idx..end];
                let entries: Vec<TimestampScatterEntry> = slice
                    .iter()
                    .map(|p| TimestampScatterEntry {
                        ring_idx: p.ring_idx,
                        dst_offset: p.dst_offset,
                        flags: p.flags,
                        reserved: 0,
                    })
                    .collect();
                let seed = commit.timestamps.last_seed;
                if let Some(last_entry) = entries.last() {
                    commit.timestamps.last_seed = last_entry.ring_idx;
                }
                if entries.len() <= MAX_INLINE_SCATTER_ENTRIES {
                    let params = TimestampScatterParams {
                        count: u32::try_from(entries.len()).unwrap_or(u32::MAX),
                        ring_cap: cap_u32,
                        seed_ring_idx: seed,
                        reserved: 0,
                        initial_ts: 0,
                    };
                    runs.push((res_handle, None, entries, params));
                } else if let Some(host_buf) =
                    RetainedHostBuffer::from_entries(mtl_device, &entries)
                {
                    let buf_h = host_buf.obj.handle();
                    inflight.retained_host_bufs.push(host_buf);
                    let params = TimestampScatterParams {
                        count: u32::try_from(entries.len()).unwrap_or(u32::MAX),
                        ring_cap: cap_u32,
                        seed_ring_idx: seed,
                        reserved: 0,
                        initial_ts: 0,
                    };
                    runs.push((res_handle, Some(buf_h), Vec::new(), params));
                } else {
                    let mut chunk_seed = seed;
                    for chunk in entries.chunks(MAX_INLINE_SCATTER_ENTRIES) {
                        let params = TimestampScatterParams {
                            count: u32::try_from(chunk.len()).unwrap_or(u32::MAX),
                            ring_cap: cap_u32,
                            seed_ring_idx: chunk_seed,
                            reserved: 0,
                            initial_ts: 0,
                        };
                        if let Some(last_entry) = chunk.last() {
                            chunk_seed = last_entry.ring_idx;
                        }
                        runs.push((res_handle, None, chunk.to_vec(), params));
                    }
                }
            }
            idx = end;
        }

        if !runs.is_empty() {
            let mut set_pso = WmtcmdComputeSetpso {
                r#type: WMT_COMPUTE_COMMAND_SET_PSO,
                reserved: [0; 3],
                next: MemPtr::NULL,
                pso: pso.handle(),
                threadgroup_size: WMTSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            };
            let mut set_ring = WmtcmdComputeSetbuffer {
                r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
                reserved: [0; 3],
                next: MemPtr::NULL,
                buffer: ring_resolved_handle,
                offset: 0,
                index: 1,
            };
            let mut use_res = Vec::with_capacity(unique_handles.len());
            let mut mem_barriers = Vec::with_capacity(runs.len().saturating_sub(1));
            let mut set_res_bufs = Vec::with_capacity(runs.len());
            let mut set_entry_bufs = Vec::with_capacity(runs.len());
            let mut set_entry_bytes = Vec::with_capacity(runs.len());
            let mut set_param_bytes = Vec::with_capacity(runs.len());
            let mut dispatches = Vec::with_capacity(runs.len());
            let mut chain =
                Vec::<*mut WmtcmdBase>::with_capacity(2 + unique_handles.len() + runs.len() * 5);
            chain.push(ptr::from_mut(&mut set_pso).cast::<WmtcmdBase>());
            chain.push(ptr::from_mut(&mut set_ring).cast::<WmtcmdBase>());
            for &res_h in &unique_handles {
                use_res.push(WmtcmdComputeUseresource {
                    r#type: WMT_COMPUTE_COMMAND_USE_RESOURCE,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    resource: res_h,
                    usage: WMT_RESOURCE_USAGE_WRITE,
                });
                let last_idx = use_res.len() - 1;
                chain.push(ptr::from_mut(&mut use_res[last_idx]).cast::<WmtcmdBase>());
            }
            for (run_idx, (res_h, host_buf_h, entries, params)) in runs.iter().enumerate() {
                if run_idx > 0 {
                    mem_barriers.push(WmtcmdComputeMemoryBarrier {
                        r#type: WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        scope: WMT_BARRIER_SCOPE_BUFFERS,
                    });
                    let mb_idx = mem_barriers.len() - 1;
                    chain.push(ptr::from_mut(&mut mem_barriers[mb_idx]).cast::<WmtcmdBase>());
                }
                set_res_bufs.push(WmtcmdComputeSetbuffer {
                    r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    buffer: *res_h,
                    offset: 0,
                    index: 0,
                });
                let res_idx = set_res_bufs.len() - 1;
                chain.push(ptr::from_mut(&mut set_res_bufs[res_idx]).cast::<WmtcmdBase>());

                if let Some(buf_h) = *host_buf_h {
                    set_entry_bufs.push(WmtcmdComputeSetbuffer {
                        r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        buffer: buf_h,
                        offset: 0,
                        index: 2,
                    });
                    let eb_idx = set_entry_bufs.len() - 1;
                    chain.push(ptr::from_mut(&mut set_entry_bufs[eb_idx]).cast::<WmtcmdBase>());
                } else {
                    set_entry_bytes.push(WmtcmdComputeSetbytes {
                        r#type: WMT_COMPUTE_COMMAND_SET_BYTES,
                        reserved: [0; 3],
                        next: MemPtr::NULL,
                        bytes: MemPtr::from_ptr(entries.as_ptr().cast::<u8>()),
                        length: core::mem::size_of_val(entries.as_slice()) as u64,
                        index: 2,
                    });
                    let eb_idx = set_entry_bytes.len() - 1;
                    chain.push(ptr::from_mut(&mut set_entry_bytes[eb_idx]).cast::<WmtcmdBase>());
                }

                set_param_bytes.push(WmtcmdComputeSetbytes {
                    r#type: WMT_COMPUTE_COMMAND_SET_BYTES,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    bytes: MemPtr::from_ptr(ptr::from_ref(params).cast::<u8>()),
                    length: size_of::<TimestampScatterParams>() as u64,
                    index: 3,
                });
                let pb_idx = set_param_bytes.len() - 1;
                chain.push(ptr::from_mut(&mut set_param_bytes[pb_idx]).cast::<WmtcmdBase>());

                dispatches.push(WmtcmdComputeDispatch {
                    r#type: WMT_COMPUTE_COMMAND_DISPATCH,
                    reserved: [0; 3],
                    next: MemPtr::NULL,
                    size: WMTSize {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                });
                let d_idx = dispatches.len() - 1;
                chain.push(ptr::from_mut(&mut dispatches[d_idx]).cast::<WmtcmdBase>());
            }
            for pair in chain.windows(2) {
                // SAFETY: all pointers in `chain` point into fixed-capacity vectors alive for
                // this call.
                unsafe { (*pair[0]).next = MemPtr::from_ptr(pair[1].cast::<u8>()) };
            }
            let head_ptr = chain[0];
            let tail_ptr = chain[chain.len() - 1];
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
            let compute_enc =
                unsafe { MTLCommandBuffer_computeCommandEncoder(cmdbuf_handle, false) };
            set_cstr_label(compute_enc, c"flush_ring_scatter");
            // SAFETY: `compute_enc` is live and `head_ptr..tail_ptr` is a valid command chain.
            unsafe {
                commit
                    .order
                    .encode_compute(compute_enc, scatter_fence, head_ptr, tail_ptr);
            }
            // SAFETY: `compute_enc` is ended once.
            unsafe { MTLCommandEncoder_endEncoding(compute_enc) };
        }
        inflight.pending_scatter.clear();
        commit.timestamps.sample_fences.clear();
        commit.timestamps.flushed_cursor = commit.timestamps.ring_next;
    }

    fn flush_pending_before_resolve(
        &self,
        commit: &mut QueueCommitState,
        inflight: &mut InflightCommandBuffer,
        cmdbuf_handle: u64,
        mtl_device: u64,
        ring_handle: u64,
        ring_done: u64,
    ) {
        if !commit.timestamps.pending_samples.is_empty() {
            let ring_opt =
                inflight.ring_sampling_opt(ring_handle, commit.timestamps.ring_cap, ring_done);
            if flush_pending(
                cmdbuf_handle,
                mtl_device,
                &mut commit.timestamps,
                &mut commit.order,
                ring_opt,
                &LoneReason::NoStart,
            ) {
                self.owe_ring_sample(inflight);
            }
        }
        if !inflight.pending_scatter.is_empty() {
            self.flush_ring_to_results(commit, inflight, cmdbuf_handle, mtl_device);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared barrier-range and strictness collector across Render/Blit/Compute merges"
    )]
    fn prepare_merged_ordering(
        order: &mut order::OrderState,
        merged: &[*mut EncoderData],
        merged_lists: &[usize],
        cur_list: usize,
        lists: &[&List],
        mid_barrier_range: Option<(usize, usize)>,
        order_precise: bool,
        strict: &mut bool,
    ) -> Vec<(usize, usize, usize)> {
        let mut ranges = Vec::new();
        if order_precise && let Some((s, e)) = mid_barrier_range {
            ranges.push((cur_list, s, e));
        }
        for (&m, &m_list) in merged.iter().zip(merged_lists) {
            // SAFETY: `m` is a valid encoder header from `lists`.
            let m_ref = unsafe { &*m };
            if !order_precise && (m_ref.join || m_list != cur_list) {
                *strict = true;
            }
            if order_precise {
                for between in cur_list..m_list {
                    let start = order.barrier_cursors[between];
                    Self::advance_barriers_until_with_prune(order, lists, between, u32::MAX, false);
                    let end = order.barrier_cursors[between];
                    if end > start {
                        ranges.push((between, start, end));
                    }
                }
                let m_end_call = m_ref.barriers.max(m_ref.barriers_last);
                let start = order.barrier_cursors[m_list];
                Self::advance_barriers_until_with_prune(order, lists, m_list, m_end_call, false);
                let end = order.barrier_cursors[m_list];
                if end > start {
                    ranges.push((m_list, start, end));
                }
            }
        }
        ranges
    }

    fn apply_merged_waits(
        order: &mut order::OrderState,
        merged: &[*mut EncoderData],
        cur_pos: u32,
        order_precise: bool,
        strict: bool,
    ) {
        if order_precise || strict || merged.is_empty() {
            return;
        }
        for &m in merged {
            // SAFETY: `m` is a valid encoder header in `lists`.
            let m_ref = unsafe { &*m };
            if !m_ref.deps.is_null() {
                for dep_idx in 0..(m_ref.dep_count as usize) {
                    // SAFETY: `dep_idx < m_ref.dep_count` is within `m_ref.deps`.
                    let dep_ptr = unsafe { m_ref.deps.add(dep_idx) };
                    // SAFETY: `dep_ptr` points to a valid `u32` dependency.
                    let dep = unsafe { *dep_ptr };
                    if dep < order.list_join || dep == cur_pos {
                        continue;
                    }
                    let is_self_merge = merged.iter().any(|&mp| {
                        // SAFETY: `mp` is a valid encoder header in `lists`.
                        unsafe { (*mp).position == dep }
                    });
                    if is_self_merge {
                        continue;
                    }
                    let dep_fence = order
                        .list_fences
                        .get(dep as usize)
                        .copied()
                        .unwrap_or(NO_FENCE);
                    if dep_fence != NO_FENCE && !order.waits.contains(&dep_fence) {
                        order.waits.push(dep_fence);
                    }
                }
            }
        }
    }

    pub fn pool_id(&self) -> usize {
        self.pool.pool_id()
    }

    /// Returns `(has_any_for_fence, min_value_for_fence, ready_on_gpu)` from live commit state.
    #[must_use]
    pub fn deferred_state_for_fence(&self, fence: &Arc<Fence>) -> (bool, Option<u64>, bool) {
        let commit = lock(&self.commit);
        let min_val = commit
            .deferred_present_signals
            .iter()
            .filter(|s| Arc::ptr_eq(&s.fence, fence))
            .map(|s| s.value)
            .min();
        let has_any = min_val.is_some();
        let ready = (commit.deferred_present_copy.is_some()
            || !commit.deferred_present_signals.is_empty())
            && self.pool.retired_seq() >= commit.last_committed_seq;
        drop(commit);
        (has_any, min_val, ready)
    }

    pub fn flush_deferred_present_copy(&self) {
        let deferred_copy;
        let mut commit = lock(&self.commit);
        if commit.deferred_present_copy.is_none() && commit.deferred_present_signals.is_empty() {
            return;
        }
        let (slot_idx, cmdbuf_handle) = self.open_cmdbuf(&mut commit);
        Self::drain_pending_waits(&mut commit, cmdbuf_handle);
        let mut inflight = lock(&self.pool.slots[slot_idx]);
        deferred_copy = commit.deferred_present_copy.take();
        if let Some(ref pc) = deferred_copy {
            Self::encode_deferred_present_copy_blit(&mut commit, &mut inflight, cmdbuf_handle, pc);
        }
        Self::encode_deferred_present_signals(
            &mut commit,
            &mut inflight,
            &self.pool,
            cmdbuf_handle,
        );
        self.commit_open_cmdbuf(commit, inflight);
    }

    fn encode_deferred_present_signals(
        commit: &mut QueueCommitState,
        inflight: &mut InflightCommandBuffer,
        pool: &Arc<InflightPool>,
        cmdbuf_handle: u64,
    ) {
        if commit.deferred_present_signals.is_empty() {
            return;
        }
        if let Some((ref ev, ev_val)) = commit.blocked_on_cpu_event {
            // SAFETY: `ev` is a live `MTLSharedEvent`.
            if unsafe { MTLSharedEvent_signaledValue(ev.handle()) } >= ev_val {
                commit.blocked_on_cpu_event = None;
            }
        }
        let mut pending = core::mem::take(&mut commit.deferred_present_signals);
        let mut idx = 0usize;
        while idx < pending.len() {
            let remaining_same = pending[idx + 1..]
                .iter()
                .filter(|other| Arc::ptr_eq(&other.fence, &pending[idx].fence))
                .count();
            let our_pending = u32::try_from(1 + remaining_same).unwrap_or(u32::MAX);
            let sig = &pending[idx];
            let other_cpu_pending = sig.fence.cpu_pending() > our_pending;
            let owes = inflight.owes_cpu
                || !commit.pending_cpu_waits.is_empty()
                || pool.has_pending_cpu_deferrals()
                || other_cpu_pending;
            let hold = owes && pool.custom_resolves.load(Ordering::Acquire) != 0;
            let gpu_shared_ok = !hold && commit.blocked_on_cpu_event.is_none();
            if owes {
                if !hold {
                    // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and
                    // `sig.generation.gpu` is a live `MTLEvent`.
                    unsafe {
                        MTLCommandBuffer_encodeSignalEvent(
                            cmdbuf_handle,
                            sig.generation.gpu.handle(),
                            sig.value,
                        );
                    }
                }
            } else {
                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and
                // `sig.generation.shared` is a live `MTLSharedEvent`.
                unsafe {
                    MTLCommandBuffer_encodeSignalEvent(
                        cmdbuf_handle,
                        sig.generation.shared.handle(),
                        sig.value,
                    );
                }
            }
            if gpu_shared_ok {
                sig.generation.record_gpu_shared_signal(sig.value);
                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and
                // `sig.generation.gpu_shared` is a live `MTLSharedEvent`.
                unsafe {
                    MTLCommandBuffer_encodeSignalEvent(
                        cmdbuf_handle,
                        sig.generation.gpu_shared.handle(),
                        sig.value,
                    );
                }
            }
            if owes {
                crate::count!("#fence signals deferred to the CPU", 1);
                if hold {
                    crate::count!("#fence signals forwarded to the GPU event", 1);
                }
                inflight.signals.push(DeferredSignal {
                    fence: Arc::clone(&sig.fence),
                    generation: sig.generation.clone(),
                    value: sig.value,
                    forward: hold,
                    gpu_shared_encoded: gpu_shared_ok,
                });
            } else {
                if !hold {
                    // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and
                    // `sig.generation.gpu` is a live `MTLEvent`.
                    unsafe {
                        MTLCommandBuffer_encodeSignalEvent(
                            cmdbuf_handle,
                            sig.generation.gpu.handle(),
                            sig.value,
                        );
                    }
                }
                sig.fence.finish_cpu_pending();
            }
            crate::fence::record_cross_queue_signal(
                &sig.queue_signals,
                sig.value,
                pool,
                inflight.seq,
            );
            idx += 1;
        }
        pending.clear();
        commit.deferred_present_signals = pending;
    }

    pub fn flush_and_wait_idle(&self) {
        self.flush_deferred_present_copy();
        {
            let fg = lock(&self.frame_gen);
            fg.drain();
        }
        let target_seq = {
            let mut commit = lock(&self.commit);
            if commit.open {
                let slot_idx = usize::try_from(commit.open_seq % u64::from(self.pool.cmdbuf_slots))
                    .unwrap_or(0);
                let inflight = lock(&self.pool.slots[slot_idx]);
                self.commit_open_cmdbuf_locked(&mut commit, inflight);
            }
            commit.last_committed_seq
        };
        self.pool.wait_retired_seq(target_seq);
    }

    fn encode_deferred_present_copy_blit(
        commit: &mut QueueCommitState,
        inflight: &mut InflightCommandBuffer,
        cmdbuf_handle: u64,
        pc: &crate::device::DeferredPresentCopy,
    ) {
        if pc.src_handle == 0 || pc.dst_handle == 0 || cmdbuf_handle == 0 {
            return;
        }
        // SAFETY: `pc.src_handle` and `pc.dst_handle` are live `MTLTexture` handles kept alive by
        // `pc.src_tex` and `pc.dst_tex`.
        unsafe { inflight.retain_handle(pc.src_handle) };
        // SAFETY: see above.
        unsafe { inflight.retain_handle(pc.dst_handle) };
        if let Some(ref heap) = pc.src_heap {
            let heap_handle = heap.mtl_heap_handle();
            // SAFETY: `heap_handle` is 0 or a live `MTLHeap` handle kept alive by `heap`.
            unsafe { inflight.retain_handle(heap_handle) };
        }
        // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
        let encoder = unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) };
        if encoder == 0 {
            return;
        }
        let mut blit_enc = BlitEncoderData {
            base: EncoderData::new(EncoderType::Blit, 0),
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
        };
        blit_enc.reads[0] = Arc::as_ptr(&pc.src_tex).cast();
        blit_enc.read_count = 1;
        blit_enc.base.writes[0] = Arc::as_ptr(&pc.dst_tex).cast();
        blit_enc.base.write_count = 1;
        let fence = Self::order_encoder(&mut commit.order, &blit_enc.base, &[], true, false, false);
        let mut cmd = WmtcmdBlitCopyTexture {
            r#type: WMT_BLIT_COMMAND_COPY_TEXTURE,
            reserved: [0; 3],
            next: MemPtr::NULL,
            src: pc.src_handle,
            dst: pc.dst_handle,
        };
        let cmd_ptr = ptr::from_mut(&mut cmd).cast::<WmtcmdBase>();
        // SAFETY: `encoder` is live and `cmd` is a single-node command chain on the stack.
        unsafe { commit.order.encode_blit(encoder, fence, cmd_ptr, cmd_ptr) };
        // SAFETY: `encoder` is ended once.
        unsafe { MTLCommandEncoder_endEncoding(encoder) };
        if commit.order.order_precise {
            commit.order.pending_full_join = true;
        }
        crate::count!("#deferred present copies materialized", 1);
    }

    fn ensure_ring_headroom<'a>(
        &'a self,
        mut commit_guard: MutexGuard<'a, QueueCommitState>,
        mut inflight: MutexGuard<'a, InflightCommandBuffer>,
        slot_idx: &mut usize,
        cmdbuf_handle: &mut u64,
        ring_handle: u64,
        mtl_device: u64,
    ) -> (
        MutexGuard<'a, QueueCommitState>,
        MutexGuard<'a, InflightCommandBuffer>,
        u64,
    ) {
        let cap = commit_guard.timestamps.ring_cap.max(1);
        let threshold = u64::from(cap).saturating_sub(u64::from(RING_HEADROOM));
        let mut ring_done = self.pool.ring_done.load(Ordering::Acquire);
        if ring_handle == 0 || threshold == 0 {
            return (commit_guard, inflight, ring_done);
        }
        if commit_guard.timestamps.ring_next.wrapping_sub(ring_done) < threshold {
            return (commit_guard, inflight, ring_done);
        }
        if u64::from(inflight.sample_count) >= threshold {
            self.flush_ring_to_results(
                &mut commit_guard,
                &mut inflight,
                *cmdbuf_handle,
                mtl_device,
            );
            self.commit_open_cmdbuf_locked(&mut commit_guard, inflight);
            let (new_slot, new_cb) = self.open_cmdbuf(&mut commit_guard);
            Self::drain_pending_waits(&mut commit_guard, new_cb);
            *slot_idx = new_slot;
            *cmdbuf_handle = new_cb;
            inflight = lock(&self.pool.slots[new_slot]);
            inflight.samples = ring_handle;
            inflight.ring_cap = commit_guard.timestamps.ring_cap;
            inflight.gpu_timestamps = commit_guard.gpu_timestamps;
            ring_done = self.pool.ring_done.load(Ordering::Acquire);
        }
        if self.wait_thread.is_some()
            && commit_guard.timestamps.ring_next.wrapping_sub(ring_done) >= threshold
        {
            let committed_end = commit_guard
                .timestamps
                .ring_next
                .saturating_sub(u64::from(inflight.sample_count));
            if committed_end > ring_done {
                drop(inflight);
                let mut sync = lock(&self.pool.sync);
                loop {
                    ring_done = self.pool.ring_done.load(Ordering::Acquire);
                    if commit_guard.timestamps.ring_next.wrapping_sub(ring_done) < threshold
                        || ring_done >= committed_end
                        || sync.count == 0
                    {
                        break;
                    }
                    sync = self
                        .pool
                        .ring_cv
                        .wait(sync)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                drop(sync);
                inflight = lock(&self.pool.slots[*slot_idx]);
                ring_done = self.pool.ring_done.load(Ordering::Acquire);
            }
            if commit_guard.timestamps.ring_next.wrapping_sub(ring_done) >= threshold
                && inflight.sample_count > 0
            {
                self.flush_ring_to_results(
                    &mut commit_guard,
                    &mut inflight,
                    *cmdbuf_handle,
                    mtl_device,
                );
                self.commit_open_cmdbuf_locked(&mut commit_guard, inflight);
                let (new_slot, new_cb) = self.open_cmdbuf(&mut commit_guard);
                Self::drain_pending_waits(&mut commit_guard, new_cb);
                *slot_idx = new_slot;
                *cmdbuf_handle = new_cb;
                inflight = lock(&self.pool.slots[new_slot]);
                inflight.samples = ring_handle;
                inflight.ring_cap = commit_guard.timestamps.ring_cap;
                inflight.gpu_timestamps = commit_guard.gpu_timestamps;
                drop(inflight);
                let mut sync = lock(&self.pool.sync);
                loop {
                    ring_done = self.pool.ring_done.load(Ordering::Acquire);
                    if commit_guard.timestamps.ring_next.wrapping_sub(ring_done) < threshold
                        || sync.count == 0
                    {
                        break;
                    }
                    sync = self
                        .pool
                        .ring_cv
                        .wait(sync)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                drop(sync);
                inflight = lock(&self.pool.slots[*slot_idx]);
                ring_done = self.pool.ring_done.load(Ordering::Acquire);
            }
        }
        (commit_guard, inflight, ring_done)
    }

    /// Executes `lists` in a single Metal command buffer (`ExecuteCommandLists`,
    ///
    /// `d3d12_command_queue.cpp:1604`).
    #[expect(
        clippy::significant_drop_tightening,
        reason = "inflight slot lock protects accumulated state until commit_open_cmdbuf_locked"
    )]
    pub fn execute(&self, lists: &[&List]) {
        crate::scope!("queue.ExecuteCommandLists");
        let _pool = Pool::new();
        let mtl_device = self.mtl_device_handle();
        let mut commit_guard = lock(&self.commit);
        if self.try_execute_timestamp_only_without_cmdbuf(&mut commit_guard, lists) {
            return;
        }
        commit_guard.execute_calls += 1;
        let (mut slot_idx, mut cmdbuf_handle) = self.open_cmdbuf(&mut commit_guard);
        Self::drain_pending_waits(&mut commit_guard, cmdbuf_handle);
        let mut inflight = lock(&self.pool.slots[slot_idx]);
        let prev_deferred_copy = commit_guard.deferred_present_copy.take();
        if let Some(ref pc) = prev_deferred_copy {
            Self::encode_deferred_present_copy_blit(
                &mut commit_guard,
                &mut inflight,
                cmdbuf_handle,
                pc,
            );
        }
        Self::encode_deferred_present_signals(
            &mut commit_guard,
            &mut inflight,
            &self.pool,
            cmdbuf_handle,
        );
        let mut pending_defer_copy: Option<crate::encoder::DeferredPresentCopyDesc> = None;
        let dumping = dump::is_dumping();
        let serial = commit_guard.order.serial || dumping;
        let fold_timestamps = !dumping && commit_guard.merge.merge;
        let gpu_timestamps = commit_guard.gpu_timestamps;
        let order_precise = commit_guard.order.order_precise;
        if commit_guard.timestamps.ring.is_none()
            && !commit_guard.timestamps.ring_failed
            && lists.iter().any(|l| l.as_submission().timestamps)
            && !crate::query_heap::timestamp_blits()
        {
            let (raw_ring, cap) = if mtl_device != 0 {
                // SAFETY: `mtl_device` is a live `MTLDevice` handle.
                let r = unsafe {
                    MTLCounterSampleBuffer_newTimestampBuffer(mtl_device, RING_TIMESTAMPS, true)
                };
                if r != 0 {
                    (r, RING_TIMESTAMPS)
                } else if RING_TIMESTAMPS != TIMESTAMPS_PER_BUFFER {
                    // SAFETY: `mtl_device` is a live `MTLDevice` handle.
                    let r4 = unsafe {
                        MTLCounterSampleBuffer_newTimestampBuffer(
                            mtl_device,
                            TIMESTAMPS_PER_BUFFER,
                            true,
                        )
                    };
                    (r4, TIMESTAMPS_PER_BUFFER)
                } else {
                    (0, TIMESTAMPS_PER_BUFFER)
                }
            } else {
                (0, TIMESTAMPS_PER_BUFFER)
            };
            // SAFETY: `newTimestampBuffer` returns a +1 `MTLCounterSampleBuffer` handle or 0.
            commit_guard.timestamps.ring = unsafe { Obj::adopt(raw_ring) };
            commit_guard.timestamps.ring_cap = cap;
            commit_guard.timestamps.ring_failed = commit_guard.timestamps.ring.is_none();
            if commit_guard.timestamps.ring_failed {
                crate::warn!(
                    "D3D12CommandQueue: no counter buffer left for timestamps; they go to their query heaps' own"
                );
            } else if mtl_device != 0 {
                let mut info = WMTBufferInfo {
                    length: u64::from(cap) * 8,
                    options: WMT_RESOURCE_STORAGE_MODE_PRIVATE
                        | WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED,
                    memory: MemPtr::NULL,
                    gpu_address: 0,
                };
                // SAFETY: `mtl_device` is a live `MTLDevice` handle and `info` is valid.
                let raw_resolved = unsafe { MTLDevice_newBuffer(mtl_device, &raw mut info) };
                // SAFETY: `newBuffer` returns a +1 `MTLBuffer` handle or 0.
                commit_guard.timestamps.ring_resolved = unsafe { Obj::adopt(raw_resolved) };
            }
        }
        let ring_handle = commit_guard.timestamps.ring.as_ref().map_or(0, Obj::handle);
        if ring_handle != 0 {
            inflight.samples = ring_handle;
        }
        inflight.ring_cap = commit_guard.timestamps.ring_cap;
        inflight.gpu_timestamps = gpu_timestamps;
        let mut ring_done = self.pool.ring_done.load(Ordering::Acquire);
        commit_guard.timestamps.taken = false;
        commit_guard.timestamps.taken_stop = ptr::null_mut();
        commit_guard.merge.skipped.clear();
        commit_guard.merge.skip = 0;
        commit_guard.merge.clear_folds.clear();
        commit_guard.order.barrier_cursors.clear();
        commit_guard.order.barrier_cursors.resize(lists.len(), 0);
        merge::apply_execute_discards(lists);

        let mut any_custom_resolves = false;
        for (i, list_item) in lists.iter().enumerate() {
            let sub = list_item.as_submission();
            any_custom_resolves |= sub.custom_resolves;
            let mut current = sub.entry;
            let mut previous: *mut EncoderData = ptr::null_mut();
            commit_guard.order.list_join = 0;
            while !current.is_null() {
                if commit_guard.timestamps.taken
                    && ptr::eq(current, commit_guard.timestamps.taken_stop)
                {
                    commit_guard.timestamps.taken = false;
                }
                if commit_guard.merge.skip < commit_guard.merge.skipped.len()
                    && ptr::eq(
                        commit_guard.merge.skipped[commit_guard.merge.skip].0,
                        current,
                    )
                {
                    let fence = commit_guard.merge.skipped[commit_guard.merge.skip].1;
                    commit_guard.merge.skip += 1;
                    // SAFETY: `current` is a valid encoder header in `sub`.
                    let cur_ref = unsafe { &*current };
                    let pos = cur_ref.position as usize;
                    if pos >= commit_guard.order.list_fences.len() {
                        commit_guard.order.list_fences.resize(pos + 1, NO_FENCE);
                    }
                    commit_guard.order.list_fences[pos] = fence;
                    if cur_ref.kind == EncoderType::Render {
                        crate::count!("#render passes merged", 1);
                    } else if cur_ref.query_resolve_only {
                        crate::count!("#timestamp resolves moved after a merged pass", 1);
                    } else if cur_ref.kind == EncoderType::Resolve {
                        crate::count!("#resolves folded into render pass", 1);
                    } else if cur_ref.kind == EncoderType::Compute {
                        crate::count!("#compute passes merged", 1);
                    } else if cur_ref.kind == EncoderType::Blit && !cur_ref.timestamp_only {
                        crate::count!("#blit passes merged", 1);
                    } else {
                        crate::count!("#timestamp blits folded", 1);
                    }
                    current = cur_ref.next;
                    continue;
                }
                (commit_guard, inflight, ring_done) = self.ensure_ring_headroom(
                    commit_guard,
                    inflight,
                    &mut slot_idx,
                    &mut cmdbuf_handle,
                    ring_handle,
                    mtl_device,
                );
                let commit = &mut *commit_guard;
                // SAFETY: `current` is a valid encoder header in `sub`.
                let cur_ref = unsafe { &*current };
                if fold_timestamps && cur_ref.kind == EncoderType::Clear {
                    let clear_ptr = current.cast::<ClearEncoderData>();
                    // SAFETY: `cur_ref.kind == EncoderType::Clear` guarantees `ClearEncoderData`,
                    // and all encoders in `lists` are valid for the duration of `execute`.
                    if let Some((at, target)) = unsafe { clear_target(clear_ptr, i, lists) } {
                        Self::advance_barriers_until(
                            &mut commit.order,
                            lists,
                            i,
                            cur_ref.barriers.max(cur_ref.barriers_last),
                        );
                        crate::count!("#clears folded at execute", 1);
                        // SAFETY: `clear_ptr` points to a valid `ClearEncoderData` in `lists`.
                        let c_ref = unsafe { &*clear_ptr };
                        if c_ref.clear_dsv != 0 {
                            // SAFETY: `target` points to a live `RenderEncoderData` in `lists`.
                            let t_mut = unsafe { &mut *target };
                            if (c_ref.clear_dsv & 1) != 0
                                && t_mut.depth.load_action == WMT_LOAD_ACTION_LOAD
                            {
                                t_mut.depth_written = true;
                            }
                            if (c_ref.clear_dsv & 2) != 0
                                && t_mut.stencil.load_action == WMT_LOAD_ACTION_LOAD
                            {
                                t_mut.stencil_written = true;
                            }
                            let dsv_key = c_ref.base.writes[0];
                            let w_cnt = usize::from(t_mut.base.write_count);
                            if !dsv_key.is_null() && !t_mut.base.writes[..w_cnt].contains(&dsv_key)
                            {
                                if w_cnt < t_mut.base.writes.len() {
                                    t_mut.base.writes[w_cnt] = dsv_key;
                                    t_mut.base.write_count += 1;
                                    t_mut.base.write_scope |= WMT_BARRIER_SCOPE_TEXTURES;
                                } else {
                                    t_mut.base.writes_unknown = true;
                                    t_mut.base.write_scope =
                                        WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES;
                                }
                            }
                        }
                        commit.merge.clear_folds.push(ClearFold {
                            clear_list: i,
                            list: at,
                            target: target.cast::<EncoderData>(),
                            clear: clear_ptr,
                        });
                        let pos = cur_ref.position as usize;
                        if pos >= commit.order.list_fences.len() {
                            commit.order.list_fences.resize(pos + 1, NO_FENCE);
                        }
                        commit.order.list_fences[pos] = NO_FENCE;
                        if !order_precise {
                            commit.timestamps.pending_join |= cur_ref.join;
                        }
                        current = cur_ref.next;
                        continue;
                    }
                }
                if fold_timestamps && cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only {
                    Self::advance_barriers_until(
                        &mut commit.order,
                        lists,
                        i,
                        cur_ref.barriers.max(cur_ref.barriers_last),
                    );
                    if !commit.timestamps.taken {
                        let n = usize::from(cur_ref.num_samples);
                        commit
                            .timestamps
                            .pending_samples
                            .extend_from_slice(&cur_ref.samples[..n]);
                        commit
                            .timestamps
                            .pending_samples
                            .extend(cur_ref.extra_samples.iter().cloned());
                    }
                    if !order_precise {
                        commit.timestamps.pending_join |= cur_ref.join;
                    }
                    current = cur_ref.next;
                    continue;
                }
                let is_meta =
                    cur_ref.kind == EncoderType::Null || cur_ref.kind == EncoderType::FrameGenUi;
                let mut mid_barrier_range: Option<(usize, usize)> = None;
                if !is_meta {
                    Self::advance_barriers_until(&mut commit.order, lists, i, cur_ref.barriers);
                    let end_call = cur_ref.barriers.max(cur_ref.barriers_last);
                    if order_precise && end_call > cur_ref.barriers {
                        let mid_start = commit.order.barrier_cursors[i];
                        Self::advance_barriers_until_with_prune(
                            &mut commit.order,
                            lists,
                            i,
                            end_call,
                            false,
                        );
                        let mid_end = commit.order.barrier_cursors[i];
                        mid_barrier_range = (mid_end > mid_start).then_some((mid_start, mid_end));
                    }
                }
                let mut strict = serial || (!is_meta && commit.timestamps.pending_join);
                if !is_meta {
                    commit.timestamps.pending_join = false;
                }
                let mut pass = 0u32;
                if crate::stats::on() {
                    #[cfg(not(feature = "perf-build"))]
                    static IDS: std::sync::LazyLock<[crate::stats::StatId; 11]> =
                        std::sync::LazyLock::new(|| {
                            [
                                crate::stats::id("#null encoders"),
                                crate::stats::id("#clear passes"),
                                crate::stats::id("#render passes"),
                                crate::stats::id("#blit passes"),
                                crate::stats::id("#compute passes"),
                                crate::stats::id("#resolve passes"),
                                crate::stats::id("#temporal upscale passes"),
                                crate::stats::id("#temporal denoised upscale passes"),
                                crate::stats::id("#framegen ui records"),
                                crate::stats::id("#encoder boundaries"),
                                crate::stats::id("#encoder boundaries with no barrier"),
                            ]
                        });
                    pass = crate::stats::next_pass();
                    #[cfg(not(feature = "perf-build"))]
                    {
                        let kind_idx = match cur_ref.kind {
                            EncoderType::Null => 0,
                            EncoderType::Clear => 1,
                            EncoderType::Render => 2,
                            EncoderType::Blit => 3,
                            EncoderType::Compute => 4,
                            EncoderType::Resolve => 5,
                            EncoderType::TemporalUpscale => 6,
                            EncoderType::TemporalDenoisedScale => 7,
                            EncoderType::FrameGenUi => 8,
                        };
                        crate::stats::count_id(IDS[kind_idx], 1);
                    }
                    if !is_meta {
                        if !previous.is_null() {
                            #[cfg(not(feature = "perf-build"))]
                            crate::stats::count_id(IDS[9], 1);
                            // SAFETY: `previous` points to an earlier valid encoder in `sub`.
                            let prev_barriers = unsafe { (*previous).barriers };
                            if cur_ref.barriers == prev_barriers {
                                #[cfg(not(feature = "perf-build"))]
                                crate::stats::count_id(IDS[10], 1);
                            }
                        }
                        previous = current;
                    }
                }
                match cur_ref.kind {
                    EncoderType::Null => {}
                    EncoderType::FrameGenUi => {
                        if framegen::mode() != framegen::Mode::Off {
                            // SAFETY: `cur_ref.kind == EncoderType::FrameGenUi` guarantees
                            // `FrameGenUiEncoderData`.
                            let data = unsafe { &*current.cast::<FrameGenUiEncoderData>() };
                            let tex_handle =
                                data.ui_texture.as_ref().map_or(0, TextureViewRef::texture);
                            // SAFETY: `tex_handle` is 0 or a live `MTLTexture` handle owned by
                            // `data.ui_texture`.
                            let ui_obj = unsafe { Obj::retain(tex_handle) };
                            let ui_tex = ui_obj
                                .as_ref()
                                .filter(|_| data.ui_format != 0)
                                .map(|obj| (obj, data.ui_format));
                            framegen::record_frame_gen_ui(
                                ui_tex,
                                (data.ui_width, data.ui_height),
                                &data.ui,
                            );
                            if let Some(cam) = &data.camera {
                                framegen::set_camera_params(cam);
                            }
                        }
                    }
                    EncoderType::Clear => {
                        crate::scope!("queue.(encode clear)");
                        let data = current.cast::<ClearEncoderData>();
                        // SAFETY: `cur_ref.kind == EncoderType::Clear` guarantees
                        // `ClearEncoderData`.
                        let data = unsafe { &*data };
                        let mut info = init_render_pass_info();
                        let tex = data.attachment.as_ref().map_or(0, TextureViewRef::texture);
                        if data.clear_dsv != 0 {
                            if (data.clear_dsv & 1) != 0 {
                                info.depth.clear_depth = data.depth_stencil.0;
                                info.depth.texture = tex;
                                info.depth.load_action = WMT_LOAD_ACTION_CLEAR;
                                info.depth.store_action = WMT_STORE_ACTION_STORE;
                                info.depth.depth_plane = data.depth_plane;
                            }
                            if (data.clear_dsv & 2) != 0 {
                                info.stencil.clear_stencil = data.depth_stencil.1;
                                info.stencil.texture = tex;
                                info.stencil.load_action = WMT_LOAD_ACTION_CLEAR;
                                info.stencil.store_action = WMT_STORE_ACTION_STORE;
                                info.stencil.depth_plane = data.depth_plane;
                            }
                            info.render_target_width = data.width;
                            info.render_target_height = data.height;
                        } else {
                            info.colors[0].clear_color = data.color;
                            info.colors[0].texture = tex;
                            info.colors[0].load_action = WMT_LOAD_ACTION_CLEAR;
                            info.colors[0].store_action = WMT_STORE_ACTION_STORE;
                            info.colors[0].depth_plane = data.depth_plane;
                        }
                        info.render_target_array_length =
                            u8::try_from(data.array_length).unwrap_or(0);
                        let ring_opt = inflight.ring_sampling_opt(
                            ring_handle,
                            commit.timestamps.ring_cap,
                            ring_done,
                        );
                        if flush_pending(
                            cmdbuf_handle,
                            mtl_device,
                            &mut commit.timestamps,
                            &mut commit.order,
                            ring_opt,
                            &LoneReason::NoStart,
                        ) {
                            self.owe_ring_sample(&mut inflight);
                        }
                        // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `info` is valid.
                        let encoder = unsafe {
                            MTLCommandBuffer_renderCommandEncoder(cmdbuf_handle, &raw mut info)
                        };
                        label_pass(encoder, pass, "clear", None);
                        let fence = Self::order_encoder(
                            &mut commit.order,
                            cur_ref,
                            &[],
                            strict,
                            false,
                            false,
                        );
                        // SAFETY: `encoder` is a valid `MTLRenderCommandEncoder`.
                        unsafe {
                            commit.order.encode_render(
                                encoder,
                                fence,
                                WMT_RENDER_STAGE_FRAGMENT,
                                ptr::null_mut(),
                                ptr::null_mut(),
                                NO_FENCE,
                            );
                        }
                        // SAFETY: `encoder` is ended once.
                        unsafe { MTLCommandEncoder_endEncoding(encoder) };
                    }
                    EncoderType::Render => {
                        crate::scope!("queue.(encode render)");
                        let data = current.cast::<RenderEncoderData>();
                        // SAFETY: `cur_ref.kind == EncoderType::Render` guarantees
                        // `RenderEncoderData`.
                        let data = unsafe { &*data };
                        let mut render_pass_info = build_render_pass_info(data);
                        let precise = settings().enabled(Flags::BARRIER_PRECISE);
                        let mut folded_join = false;
                        for f in &commit.merge.clear_folds {
                            if f.list == i && ptr::eq(f.target, current) {
                                // SAFETY: `f.clear` is a valid `ClearEncoderData` from `lists`.
                                let clear_ref = unsafe { &*f.clear };
                                apply_clear(clear_ref, data, &mut render_pass_info);
                                if !order_precise
                                    && (!precise
                                        || f.clear_list != i
                                        || clear_ref.base.join
                                        || (clear_ref.clear_dsv
                                            & u32::from(data.dsv_readonly_flags))
                                            != 0)
                                {
                                    folded_join = true;
                                }
                            }
                        }
                        if folded_join {
                            strict = true;
                        }
                        if !dumping && commit.merge.merge {
                            // SAFETY: `current` and all encoders in `lists` are valid for the call.
                            unsafe {
                                commit.merge.plan_merge(
                                    current.cast::<RenderEncoderData>(),
                                    i,
                                    lists,
                                    &mut render_pass_info,
                                    serial,
                                    ring_handle != 0,
                                );
                            }
                        } else {
                            commit.merge.merged.clear();
                            commit.merge.merged_lists.clear();
                            commit.merge.deferred.clear();
                        }
                        {
                            let mut color_written_mask = data.color_written_mask;
                            let mut depth_read = data.depth_read;
                            let mut depth_written = data.depth_written;
                            let mut stencil_read = data.stencil_read;
                            let mut stencil_written = data.stencil_written;
                            let mut suspending_or_resuming = data.suspending_or_resuming;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Render {
                                    // SAFETY: `kind == EncoderType::Render` guarantees
                                    // `RenderEncoderData`.
                                    let m_render = unsafe { &*m.cast::<RenderEncoderData>() };
                                    if render_pass_info.visibility_buffer == 0
                                        && m_render.visibility_buffer != 0
                                    {
                                        render_pass_info.visibility_buffer =
                                            m_render.visibility_buffer;
                                        render_pass_info.visibility_accumulate = 1;
                                    }
                                    color_written_mask |= m_render.color_written_mask;
                                    depth_read |= m_render.depth_read;
                                    depth_written |= m_render.depth_written;
                                    stencil_read |= m_render.stencil_read;
                                    stencil_written |= m_render.stencil_written;
                                    suspending_or_resuming |= m_render.suspending_or_resuming;
                                }
                            }
                            let allow_prune = settings().flags.contains(Flags::DISCARD_LOAD_STORE)
                                && settings().enabled(Flags::DSV_PRUNE);
                            prune_dsv_actions(
                                &mut render_pass_info,
                                (depth_read, depth_written),
                                (stencil_read, stencil_written),
                                suspending_or_resuming,
                                allow_prune,
                            );
                            prune_color_actions(
                                &mut render_pass_info,
                                color_written_mask,
                                suspending_or_resuming,
                                allow_prune,
                            );
                        }
                        if dumping {
                            if !data.pre_tail.is_null() {
                                let pre_fence = commit.order.order(None, true, false);
                                encode_indirect_resolve(
                                    &IndirectResolvePass {
                                        cmdbuf: cmdbuf_handle,
                                        pass,
                                        fence: pre_fence,
                                        ring_handle: 0,
                                        start: DONT_SAMPLE,
                                        current: current.cast::<RenderEncoderData>(),
                                        pre_tail: data.pre_tail,
                                    },
                                    &mut commit.order,
                                );
                            }
                            if let (Some(cmdbuf_ref), Some(mtl_dev_ref)) =
                                (inflight.cmdbuf.as_ref(), self.mtl_device_obj())
                            {
                                let data_mut = current.cast::<RenderEncoderData>();
                                let order = &mut commit.order;
                                dump::with_pass_dumps(|d| {
                                    // SAFETY: `data_mut` points to the live `RenderEncoderData` for
                                    // `current`.
                                    dump::pixel_history(
                                        d,
                                        cmdbuf_ref,
                                        mtl_dev_ref,
                                        unsafe { &mut *data_mut },
                                        &render_pass_info,
                                        order,
                                    );
                                });
                            }
                        }
                        let has_any_pre_tail = !data.pre_tail.is_null()
                            || commit.merge.merged.iter().any(|&m| {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                (unsafe { (*m).kind == EncoderType::Render })
                                    // SAFETY: `kind == EncoderType::Render` guarantees `RenderEncoderData`.
                                    && unsafe { !(*m.cast::<RenderEncoderData>()).pre_tail.is_null() }
                            });
                        let mut resolver_start = DONT_SAMPLE;
                        let scatter_mark = inflight.pending_scatter.len();
                        if ring_handle != 0 {
                            let mut ring_sampling = inflight.ring_sampling(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            let (mut start, owed_start) =
                                commit.timestamps.take_start(&mut ring_sampling);
                            let own_count = usize::from(data.base.num_samples);
                            commit.timestamps.ends.clear();
                            commit
                                .timestamps
                                .ends
                                .extend_from_slice(&data.base.samples[..own_count]);
                            commit
                                .timestamps
                                .ends
                                .extend(data.base.extra_samples.iter().cloned());
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                let m_ref = unsafe { &*m };
                                let m_count = usize::from(m_ref.num_samples);
                                commit
                                    .timestamps
                                    .ends
                                    .extend_from_slice(&m_ref.samples[..m_count]);
                                commit
                                    .timestamps
                                    .ends
                                    .extend(m_ref.extra_samples.iter().cloned());
                            }
                            let (trail_enc, trail_list) = match commit.merge.merged.last().copied()
                            {
                                Some(last) => (last, commit.merge.merged_list),
                                None => (current, i),
                            };
                            // SAFETY: `trail_enc` and `lists` are valid for the call.
                            unsafe {
                                commit.timestamps.trailing(
                                    trail_enc,
                                    trail_list,
                                    lists,
                                    fold_timestamps,
                                );
                            }
                            let (end, owed_end) = commit.timestamps.point_ends(&mut ring_sampling);
                            if owed_start || owed_end {
                                self.owe_ring_sample(&mut inflight);
                            }
                            if has_any_pre_tail && !dumping {
                                core::mem::swap(&mut start, &mut resolver_start);
                            }
                            render_pass_info
                                .sample_buffers
                                .fill(WMTRenderPassSampleBufferInfo {
                                    sample_buffer: 0,
                                    end_of_fragment_sample_index: 0,
                                    start_of_vertex_sample_index: 0,
                                });
                            if start != DONT_SAMPLE || end != DONT_SAMPLE {
                                render_pass_info.sample_buffers[0] =
                                    WMTRenderPassSampleBufferInfo {
                                        sample_buffer: ring_handle,
                                        end_of_fragment_sample_index: end,
                                        start_of_vertex_sample_index: start,
                                    };
                            }
                        } else {
                            if has_any_pre_tail && !dumping {
                                flush_pending(
                                    cmdbuf_handle,
                                    mtl_device,
                                    &mut commit.timestamps,
                                    &mut commit.order,
                                    None,
                                    &LoneReason::NoStart,
                                );
                            }
                            let own_buf = render_pass_info.sample_buffers[0].sample_buffer;
                            let ts = &mut commit.timestamps;
                            let ord = &mut commit.order;
                            let (buffer, index) = ts.take_pending(own_buf, |buf, idx, why| {
                                let _ =
                                    sample_after(cmdbuf_handle, mtl_device, ord, buf, idx, &why);
                            });
                            if buffer != 0 {
                                if render_pass_info.sample_buffers[0].sample_buffer != 0 {
                                    render_pass_info.sample_buffers[0]
                                        .start_of_vertex_sample_index = index;
                                } else {
                                    render_pass_info.sample_buffers[0] =
                                        WMTRenderPassSampleBufferInfo {
                                            sample_buffer: buffer,
                                            end_of_fragment_sample_index: DONT_SAMPLE,
                                            start_of_vertex_sample_index: index,
                                        };
                                }
                            }
                        }
                        let mut merged_barrier_ranges: Vec<(usize, usize, usize)> = Vec::new();
                        if order_precise && let Some((s, e)) = mid_barrier_range {
                            merged_barrier_ranges.push((i, s, e));
                        }
                        if !commit.merge.merged.is_empty() {
                            for (&m, &m_list) in
                                commit.merge.merged.iter().zip(&commit.merge.merged_lists)
                            {
                                // SAFETY: `m` is a valid encoder header from `lists`.
                                let m_ref = unsafe { &*m };
                                if !order_precise && (m_ref.join || m_list != i) {
                                    strict = true;
                                }
                                if !order_precise {
                                    for f in &commit.merge.clear_folds {
                                        if f.list == m_list && ptr::eq(f.target, m) {
                                            // SAFETY: `f.clear` is a valid `ClearEncoderData` from
                                            // `lists`.
                                            let clear_ref = unsafe { &*f.clear };
                                            if !precise
                                                || f.clear_list != m_list
                                                || clear_ref.base.join
                                            {
                                                strict = true;
                                            }
                                        }
                                    }
                                }
                                if order_precise {
                                    for between in i..m_list {
                                        let start = commit.order.barrier_cursors[between];
                                        Self::advance_barriers_until_with_prune(
                                            &mut commit.order,
                                            lists,
                                            between,
                                            u32::MAX,
                                            false,
                                        );
                                        let end = commit.order.barrier_cursors[between];
                                        if end > start {
                                            merged_barrier_ranges.push((between, start, end));
                                        }
                                    }
                                    let m_end_call = m_ref.barriers.max(m_ref.barriers_last);
                                    let start = commit.order.barrier_cursors[m_list];
                                    Self::advance_barriers_until_with_prune(
                                        &mut commit.order,
                                        lists,
                                        m_list,
                                        m_end_call,
                                        false,
                                    );
                                    let end = commit.order.barrier_cursors[m_list];
                                    if end > start {
                                        merged_barrier_ranges.push((m_list, start, end));
                                    }
                                }
                            }
                        }
                        let has_any_uav_writes = data.uav_writes
                            || commit.merge.merged.iter().any(|&m| {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                let kind = unsafe { (*m).kind };
                                if kind == EncoderType::Render {
                                    // SAFETY: `kind == EncoderType::Render` guarantees `RenderEncoderData`.
                                    let render = unsafe { &*m.cast::<RenderEncoderData>() };
                                    render.uav_writes
                                } else {
                                    false
                                }
                            });
                        let fence = Self::order_encoder(
                            &mut commit.order,
                            cur_ref,
                            &commit.merge.merged,
                            strict,
                            false,
                            !has_any_uav_writes,
                        );
                        if order_precise {
                            for &(list_idx, start, end) in &merged_barrier_ranges {
                                Self::replay_barrier_range(
                                    &mut commit.order,
                                    lists,
                                    list_idx,
                                    start,
                                    end,
                                );
                            }
                        }
                        TimestampState::tag_scatter_fences(
                            &mut inflight.pending_scatter,
                            &mut commit.timestamps.sample_fences,
                            scatter_mark,
                            fence,
                        );
                        for f in &commit.merge.clear_folds {
                            if f.list == i && ptr::eq(f.target, current) && f.clear_list == i {
                                // SAFETY: `f.clear` is a valid `ClearEncoderData` from `lists`.
                                let clear_ref = unsafe { &*f.clear };
                                let c_pos = clear_ref.base.position as usize;
                                if c_pos >= commit.order.list_fences.len() {
                                    commit.order.list_fences.resize(c_pos + 1, NO_FENCE);
                                }
                                commit.order.list_fences[c_pos] = fence;
                                if !order_precise
                                    && precise
                                    && !strict
                                    && !cur_ref.join
                                    && !clear_ref.base.deps.is_null()
                                {
                                    for dep_idx in 0..(clear_ref.base.dep_count as usize) {
                                        // SAFETY: `dep_idx < clear_ref.base.dep_count` is
                                        // within `clear_ref.base.deps`.
                                        let dep_ptr = unsafe { clear_ref.base.deps.add(dep_idx) };
                                        // SAFETY: `dep_ptr` points to a valid dependency entry.
                                        let dep = unsafe { *dep_ptr };
                                        if dep < commit.order.list_join || dep == cur_ref.position {
                                            continue;
                                        }
                                        let dep_fence = commit
                                            .order
                                            .list_fences
                                            .get(dep as usize)
                                            .copied()
                                            .unwrap_or(NO_FENCE);
                                        if dep_fence != NO_FENCE
                                            && dep_fence != fence
                                            && !commit.order.waits.contains(&dep_fence)
                                        {
                                            commit.order.waits.push(dep_fence);
                                        }
                                    }
                                }
                            }
                        }
                        let early = commit.order.early;
                        if !order_precise && !strict && !commit.merge.merged.is_empty() {
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists[i]`.
                                let m_ref = unsafe { &*m };
                                if !m_ref.deps.is_null() {
                                    for dep_idx in 0..(m_ref.dep_count as usize) {
                                        // SAFETY: `dep_idx < m_ref.dep_count` is within `m_ref.deps`.
                                        let dep_ptr = unsafe { m_ref.deps.add(dep_idx) };
                                        // SAFETY: `dep_ptr` points to a valid `u32` dependency.
                                        let dep = unsafe { *dep_ptr };
                                        if dep < commit.order.list_join || dep == cur_ref.position {
                                            continue;
                                        }
                                        let is_self_merge = commit.merge.merged.iter().any(|&mp| {
                                            // SAFETY: `mp` is a valid encoder header in `lists`.
                                            unsafe { (*mp).position == dep }
                                        });
                                        if is_self_merge {
                                            continue;
                                        }
                                        let dep_fence = commit
                                            .order
                                            .list_fences
                                            .get(dep as usize)
                                            .copied()
                                            .unwrap_or(NO_FENCE);
                                        if dep_fence != NO_FENCE
                                            && !commit.order.waits.contains(&dep_fence)
                                        {
                                            commit.order.waits.push(dep_fence);
                                        }
                                    }
                                }
                            }
                        }
                        if has_any_pre_tail && !dumping {
                            let pre_fence = commit.order.alloc_pre_fence(fence, cur_ref.position);
                            let split_active = !commit.order.wait_stages.is_empty()
                                && commit.order.wait_stages.len() == commit.order.waits.len();
                            let mut frag_waits: Vec<u16> = Vec::new();
                            if split_active {
                                let mut vtx_waits: Vec<u16> = Vec::new();
                                let waits = core::mem::take(&mut commit.order.waits);
                                let stages = core::mem::take(&mut commit.order.wait_stages);
                                for (w, ws) in waits.into_iter().zip(stages) {
                                    if ws == 0 {
                                        vtx_waits.push(w);
                                    } else {
                                        frag_waits.push(w);
                                    }
                                }
                                commit.order.waits = vtx_waits;
                            }
                            let mut pre_owners: Vec<*mut RenderEncoderData> = Vec::new();
                            if !data.pre_tail.is_null() {
                                pre_owners.push(current.cast::<RenderEncoderData>());
                            }
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Render {
                                    let mr = m.cast::<RenderEncoderData>();
                                    // SAFETY: `mr` is a valid `RenderEncoderData`.
                                    if unsafe { !(*mr).pre_tail.is_null() } {
                                        pre_owners.push(mr);
                                    }
                                }
                            }
                            let first_owner = pre_owners[0];
                            // SAFETY: `first_owner` has a non-null `pre_tail`.
                            let mut last_pre_tail = unsafe { (*first_owner).pre_tail };
                            for &mr in &pre_owners[1..] {
                                // SAFETY: `mr` is a valid `RenderEncoderData`.
                                let next_pre_head = unsafe { &raw mut (*mr).pre_head }.cast::<u8>();
                                // SAFETY: `last_pre_tail` is the tail node of the prior pre chain.
                                unsafe { (*last_pre_tail).next = MemPtr::from_ptr(next_pre_head) };
                                // SAFETY: `mr` has a non-null `pre_tail`.
                                last_pre_tail = unsafe { (*mr).pre_tail };
                            }
                            encode_indirect_resolve(
                                &IndirectResolvePass {
                                    cmdbuf: cmdbuf_handle,
                                    pass,
                                    fence: pre_fence,
                                    ring_handle,
                                    start: resolver_start,
                                    current: first_owner,
                                    pre_tail: last_pre_tail,
                                },
                                &mut commit.order,
                            );
                            for &mr in &pre_owners {
                                // SAFETY: `mr` is a valid `RenderEncoderData` in `pre_owners`.
                                let pre_tail = unsafe { (*mr).pre_tail };
                                // SAFETY: `pre_tail` is valid and its `next` was spliced above.
                                unsafe { (*pre_tail).next = MemPtr::NULL };
                            }
                            commit.order.waits.clear();
                            commit.order.waits.push(pre_fence);
                            commit.order.wait_stages.clear();
                            if split_active && !frag_waits.is_empty() {
                                commit.order.wait_stages.push(0);
                                for fw in frag_waits {
                                    commit.order.waits.push(fw);
                                    commit.order.wait_stages.push(WMT_RENDER_STAGE_FRAGMENT);
                                }
                            }
                        }
                        let mut trailing = [WMTRenderPassSampleBufferInfo {
                            sample_buffer: 0,
                            end_of_fragment_sample_index: 0,
                            start_of_vertex_sample_index: 0,
                        }; 4];
                        for (slot_idx, item) in trailing.iter_mut().enumerate().skip(1) {
                            core::mem::swap(item, &mut render_pass_info.sample_buffers[slot_idx]);
                        }
                        // SAFETY: `current` heads a valid `RenderEncoderData`.
                        let head =
                            unsafe { &raw mut (*current.cast::<RenderEncoderData>()).cmd_head }
                                .cast::<WmtcmdBase>();
                        let sb0 = render_pass_info.sample_buffers[0];
                        let empty_render_with_samples = (data.cmd_tail.is_null()
                            || ptr::eq(data.cmd_tail, head))
                            && commit.merge.merged.is_empty()
                            && !has_any_pre_tail
                            && !dumping
                            && !render_pass_has_side_effects(&render_pass_info)
                            && sb0.sample_buffer != 0
                            && (sb0.start_of_vertex_sample_index != DONT_SAMPLE
                                || sb0.end_of_fragment_sample_index != DONT_SAMPLE);
                        let first_skipped = commit.merge.skipped.len();
                        if empty_render_with_samples {
                            let mut fill = commit.order.scratch_fill(mtl_device);
                            let mut blit_sample = WMTSampleBufferAttachmentInfo {
                                sample_buffer: sb0.sample_buffer,
                                start_of_encoder_sample_index: sb0.start_of_vertex_sample_index,
                                end_of_encoder_sample_index: sb0.end_of_fragment_sample_index,
                            };
                            // SAFETY: `cmdbuf_handle` is live and `blit_sample` is valid on the
                            // stack.
                            let blit_enc = unsafe {
                                MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(
                                    cmdbuf_handle,
                                    &raw mut blit_sample,
                                    1,
                                )
                            };
                            label_pass(blit_enc, pass, "empty render", None);
                            let fill_ptr = ptr::from_mut(&mut fill).cast::<WmtcmdBase>();
                            // SAFETY: `blit_enc` is valid and `fill` is a single-element command
                            // chain on the stack.
                            unsafe {
                                commit
                                    .order
                                    .encode_blit(blit_enc, fence, fill_ptr, fill_ptr);
                            }
                            if early != order::NO_FENCE {
                                <order::OrderState as dump::PixelHistoryFences>::update_blit(
                                    &mut commit.order,
                                    blit_enc,
                                    usize::from(early),
                                );
                            }
                            // SAFETY: `blit_enc` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(blit_enc) };
                        } else {
                            // SAFETY: `cmdbuf_handle` is live and `render_pass_info` is valid.
                            let encoder = unsafe {
                                MTLCommandBuffer_renderCommandEncoder(
                                    cmdbuf_handle,
                                    &raw mut render_pass_info,
                                )
                            };
                            label_pass(encoder, pass, "render", Some(data));
                            let mut saved_pso_overrides: Vec<(*mut WmtcmdRenderSetpso, u64)> =
                                Vec::new();
                            if commit.merge.superset && !commit.merge.merged.is_empty() {
                                let mut u_colors = [0u32; 8];
                                let mut u_color_mask = 0u8;
                                for (idx, c) in data.colors.iter().enumerate() {
                                    if let Some(att) = c.attachment.as_ref() {
                                        u_colors[idx] = att.key.format();
                                        u_color_mask |= 1_u8 << idx;
                                    }
                                }
                                let mut u_depth =
                                    data.depth.attachment.as_ref().map_or(0, |a| a.key.format());
                                let mut u_stencil = data
                                    .stencil
                                    .attachment
                                    .as_ref()
                                    .map_or(0, |a| a.key.format());
                                for &m in &commit.merge.merged {
                                    // SAFETY: `m` is a valid encoder header in `lists`.
                                    if unsafe { (*m).kind } == EncoderType::Render {
                                        // SAFETY: `kind == Render` guarantees `RenderEncoderData`.
                                        let mr = unsafe { &*m.cast::<RenderEncoderData>() };
                                        for (idx, c) in mr.colors.iter().enumerate() {
                                            if let Some(att) = c.attachment.as_ref() {
                                                u_colors[idx] = att.key.format();
                                                u_color_mask |= 1_u8 << idx;
                                            }
                                        }
                                        if u_depth == 0
                                            && let Some(att) = mr.depth.attachment.as_ref()
                                        {
                                            u_depth = att.key.format();
                                        }
                                        if u_stencil == 0
                                            && let Some(att) = mr.stencil.attachment.as_ref()
                                        {
                                            u_stencil = att.key.format();
                                        }
                                    }
                                }
                                let mut patch_render_psos = |r: &RenderEncoderData| {
                                    let mut r_mask = 0u8;
                                    for (idx, c) in r.colors.iter().enumerate() {
                                        if c.attachment.is_some() {
                                            r_mask |= 1_u8 << idx;
                                        }
                                    }
                                    let disabled_color_mask = u_color_mask & !r_mask;
                                    let needs_dsv_adapt = (u_depth != 0
                                        && r.depth.attachment.is_none())
                                        || (u_stencil != 0 && r.stencil.attachment.is_none());
                                    if disabled_color_mask == 0 && !needs_dsv_adapt {
                                        return;
                                    }
                                    let base_key = crate::pipeline::graphics::SupersetPipelineKey {
                                        colors: u_colors,
                                        depth: u_depth,
                                        stencil: u_stencil,
                                        disabled_color_mask,
                                        support_indirect_command_buffers: false,
                                    };
                                    // SAFETY: `self.device` is live if non-null.
                                    let dev_ref = if self.device.is_null() {
                                        None
                                    } else {
                                        // SAFETY: `self.device` is live for `self`'s lifetime.
                                        Some(unsafe { &*self.device })
                                    };
                                    for &(cmd_ptr, ref recipe, support_icb) in &r.pso_sets {
                                        let key = crate::pipeline::graphics::SupersetPipelineKey {
                                            support_indirect_command_buffers: support_icb,
                                            ..base_key
                                        };
                                        let pso_handle = recipe.superset_pso_handle(dev_ref, key);
                                        if pso_handle != 0 {
                                            // SAFETY: `cmd_ptr` is a valid `WmtcmdRenderSetpso`.
                                            let orig = unsafe { (*cmd_ptr).pso };
                                            if orig != pso_handle {
                                                saved_pso_overrides.push((cmd_ptr, orig));
                                                // SAFETY: `cmd_ptr` is restored immediately after
                                                // `encode_render`.
                                                unsafe { (*cmd_ptr).pso = pso_handle };
                                            }
                                        }
                                    }
                                };
                                patch_render_psos(data);
                                for &m in &commit.merge.merged {
                                    // SAFETY: `m` is a valid encoder header in `lists`.
                                    if unsafe { (*m).kind } == EncoderType::Render {
                                        // SAFETY: `kind == Render` guarantees `RenderEncoderData`.
                                        patch_render_psos(unsafe {
                                            &*m.cast::<RenderEncoderData>()
                                        });
                                    }
                                }
                            }
                            let mut tail = data.cmd_tail;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Render {
                                    let m_render = m.cast::<RenderEncoderData>();
                                    // SAFETY: `m_render` is a valid `RenderEncoderData`.
                                    let next_head =
                                        unsafe { &raw mut (*m_render).cmd_head }.cast::<u8>();
                                    // SAFETY: `tail` is the tail node of the preceding render pass.
                                    unsafe { (*tail).next = MemPtr::from_ptr(next_head) };
                                    // SAFETY: `m_render` is a valid `RenderEncoderData`.
                                    tail = unsafe { (*m_render).cmd_tail };
                                }
                            }
                            let stage = render_join_stage(data);
                            // SAFETY: `encoder` is a valid `MTLRenderCommandEncoder` and
                            // `head..tail` is a valid command chain.
                            unsafe {
                                commit
                                    .order
                                    .encode_render(encoder, fence, stage, head, tail, early);
                            }
                            for (cmd_ptr, orig_pso) in saved_pso_overrides {
                                // SAFETY: `cmd_ptr` was saved above from a live `RenderEncoderData`.
                                unsafe { (*cmd_ptr).pso = orig_pso };
                            }
                            tail = data.cmd_tail;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Render {
                                    // SAFETY: `tail` was linked above; restore its `next` to null.
                                    unsafe { (*tail).next = MemPtr::NULL };
                                    let m_render = m.cast::<RenderEncoderData>();
                                    // SAFETY: `m_render` is a valid `RenderEncoderData`.
                                    tail = unsafe { (*m_render).cmd_tail };
                                }
                                commit.merge.skipped.push((m, fence));
                            }
                            // SAFETY: `encoder` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(encoder) };
                        }
                        for t in &trailing {
                            if t.sample_buffer != 0 {
                                let _ = sample_after(
                                    cmdbuf_handle,
                                    mtl_device,
                                    &mut commit.order,
                                    t.sample_buffer,
                                    t.end_of_fragment_sample_index,
                                    &LoneReason::CounterBuffer,
                                );
                            }
                        }
                        let need_deferred_flush = gpu_timestamps
                            && commit.merge.deferred.iter().any(|&d| {
                                // SAFETY: `d` is a valid deferred encoder header in `lists`.
                                unsafe { (*d).query_resolve_only }
                            });
                        if need_deferred_flush {
                            self.flush_pending_before_resolve(
                                commit,
                                &mut inflight,
                                cmdbuf_handle,
                                mtl_device,
                                ring_handle,
                                ring_done,
                            );
                        }
                        for di in 0..commit.merge.deferred.len() {
                            let d = commit.merge.deferred[di];
                            let blit = d.cast::<BlitEncoderData>();
                            // SAFETY: `blit` is a valid `BlitEncoderData`.
                            let blit_ref = unsafe { &*blit };
                            for obj in &blit_ref.retained_objs {
                                // SAFETY: `obj` is a live `MTLBuffer`.
                                unsafe { inflight.retain_handle(obj.handle()) };
                            }
                            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                            let deferred_enc =
                                unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) };
                            label_pass(
                                deferred_enc,
                                pass,
                                "blit (resolves after the merged pass)",
                                None,
                            );
                            let after = if order_precise && blit_ref.base.query_resolve_only {
                                commit.order.order_precise(
                                    &blit_ref.base,
                                    &[],
                                    serial,
                                    false,
                                    false,
                                )
                            } else {
                                commit.order.order(None, true, false)
                            };
                            let d_head = (&raw const blit_ref.cmd_head)
                                .cast::<WmtcmdBase>()
                                .cast_mut();
                            let d_tail = blit_ref.cmd_tail;
                            // SAFETY: `deferred_enc` and `d_head..d_tail` are valid.
                            unsafe {
                                commit
                                    .order
                                    .encode_blit(deferred_enc, after, d_head, d_tail);
                            }
                            // SAFETY: `deferred_enc` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(deferred_enc) };
                            for skipped_entry in &mut commit.merge.skipped[first_skipped..] {
                                if ptr::eq(skipped_entry.0, d) {
                                    skipped_entry.1 = after;
                                }
                            }
                        }
                    }
                    EncoderType::Blit => {
                        crate::scope!("queue.(encode blit)");
                        let data = current.cast::<BlitEncoderData>();
                        // SAFETY: `cur_ref.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
                        let data = unsafe { &*data };
                        if let Some(ref dpc) = data.deferred_present_copy
                            && !dumping
                            && dpc.queue_pool_id == self.pool.pool_id()
                            && commit.timestamps.pending_samples.is_empty()
                            && cur_ref.num_samples == 0
                            && cur_ref.extra_samples.is_empty()
                            && has_only_ts_trailing_encoders(cur_ref.next, &lists[i + 1..])
                        {
                            if let Some((start, end)) = mid_barrier_range.take() {
                                Self::replay_barrier_range(&mut commit.order, lists, i, start, end);
                            }
                            pending_defer_copy = Some(dpc.clone());
                            current = cur_ref.next;
                            continue;
                        }
                        if !dumping
                            && commit.merge.merge
                            && !cur_ref.timestamp_only
                            && !cur_ref.query_resolve_only
                            && !data.has_query_resolve
                            && data.deferred_present_copy.is_none()
                        {
                            // SAFETY: `current` and all encoders in `lists` are valid for the call.
                            unsafe {
                                commit.merge.plan_blit_merge(
                                    current.cast::<BlitEncoderData>(),
                                    i,
                                    lists,
                                    ring_handle != 0,
                                );
                            }
                        } else {
                            commit.merge.merged.clear();
                            commit.merge.merged_lists.clear();
                            commit.merge.merge_step_barriers.clear();
                        }
                        if gpu_timestamps && (cur_ref.query_resolve_only || data.has_query_resolve)
                        {
                            self.flush_pending_before_resolve(
                                commit,
                                &mut inflight,
                                cmdbuf_handle,
                                mtl_device,
                                ring_handle,
                                ring_done,
                            );
                        }
                        for obj in &data.retained_objs {
                            // SAFETY: `obj` is a live `MTLBuffer`.
                            unsafe { inflight.retain_handle(obj.handle()) };
                        }
                        for &m in &commit.merge.merged {
                            // SAFETY: `m` is a valid encoder header in `lists`.
                            let m_hdr = unsafe { &*m };
                            if m_hdr.kind == EncoderType::Blit && !m_hdr.timestamp_only {
                                // SAFETY: `kind == EncoderType::Blit` guarantees `BlitEncoderData`.
                                let m_blit = unsafe { &*m.cast::<BlitEncoderData>() };
                                for obj in &m_blit.retained_objs {
                                    // SAFETY: `obj` is a live `MTLBuffer`.
                                    unsafe { inflight.retain_handle(obj.handle()) };
                                }
                            }
                        }
                        let mut samples = [WMTSampleBufferAttachmentInfo {
                            sample_buffer: 0,
                            start_of_encoder_sample_index: DONT_SAMPLE,
                            end_of_encoder_sample_index: DONT_SAMPLE,
                        }; 4];
                        let mut num_samples = 0u32;
                        for src in &data.base.samples[..usize::from(data.base.num_samples)] {
                            if src.buffer == 0 {
                                continue;
                            }
                            samples[num_samples as usize] = WMTSampleBufferAttachmentInfo {
                                sample_buffer: src.buffer,
                                start_of_encoder_sample_index: DONT_SAMPLE,
                                end_of_encoder_sample_index: u64::from(src.index),
                            };
                            num_samples += 1;
                        }
                        for &m in &commit.merge.merged {
                            // SAFETY: `m` is a valid encoder header in `lists`.
                            let m_ref = unsafe { &*m };
                            for src in &m_ref.samples[..usize::from(m_ref.num_samples)] {
                                if src.buffer == 0 || (num_samples as usize) >= samples.len() {
                                    continue;
                                }
                                samples[num_samples as usize] = WMTSampleBufferAttachmentInfo {
                                    sample_buffer: src.buffer,
                                    start_of_encoder_sample_index: DONT_SAMPLE,
                                    end_of_encoder_sample_index: u64::from(src.index),
                                };
                                num_samples += 1;
                            }
                        }
                        let scatter_mark = inflight.pending_scatter.len();
                        if ring_handle != 0 {
                            let mut ring_sampling = inflight.ring_sampling(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            // SAFETY: `current`, `commit.merge.merged`, and `lists` are valid.
                            let (att, count, owed) = unsafe {
                                commit.timestamps.attach_merged(
                                    current,
                                    i,
                                    &commit.merge.merged,
                                    commit.merge.merged_list,
                                    lists,
                                    fold_timestamps,
                                    &mut ring_sampling,
                                )
                            };
                            samples[0] = att;
                            num_samples = count;
                            if owed {
                                self.owe_ring_sample(&mut inflight);
                            }
                        }
                        // SAFETY: `current` heads a valid `BlitEncoderData`.
                        let head =
                            unsafe { &raw mut (*current.cast::<BlitEncoderData>()).cmd_head }
                                .cast::<WmtcmdBase>();
                        if data.cmd_tail.is_null() || ptr::eq(data.cmd_tail, head) {
                            let ring_opt = inflight.ring_sampling_opt(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            let empty_ctx = EmptyPass {
                                cmdbuf: cmdbuf_handle,
                                mtl_device,
                                current: cur_ref,
                                pass,
                                strict,
                            };
                            let (owed, fence) = encode_empty(
                                &empty_ctx,
                                commit,
                                ring_opt,
                                &mut samples,
                                num_samples,
                            );
                            if owed {
                                self.owe_ring_sample(&mut inflight);
                            }
                            TimestampState::tag_scatter_fences(
                                &mut inflight.pending_scatter,
                                &mut commit.timestamps.sample_fences,
                                scatter_mark,
                                fence,
                            );
                        } else {
                            let own_buf = if num_samples > 0 {
                                samples[0].sample_buffer
                            } else {
                                0
                            };
                            let ts = &mut commit.timestamps;
                            let ord = &mut commit.order;
                            let (buffer, index) = ts.take_pending(own_buf, |buf, idx, why| {
                                let _ =
                                    sample_after(cmdbuf_handle, mtl_device, ord, buf, idx, &why);
                            });
                            if buffer != 0 {
                                if num_samples == 0 {
                                    samples[0] = WMTSampleBufferAttachmentInfo {
                                        sample_buffer: buffer,
                                        start_of_encoder_sample_index: index,
                                        end_of_encoder_sample_index: DONT_SAMPLE,
                                    };
                                    num_samples = 1;
                                } else {
                                    samples[0].start_of_encoder_sample_index = index;
                                }
                            }
                            let merged_barrier_ranges = if commit.merge.merged.is_empty() {
                                Vec::new()
                            } else {
                                Self::prepare_merged_ordering(
                                    &mut commit.order,
                                    &commit.merge.merged,
                                    &commit.merge.merged_lists,
                                    i,
                                    lists,
                                    mid_barrier_range.take(),
                                    order_precise,
                                    &mut strict,
                                )
                            };
                            let encoder = if num_samples > 0 {
                                // SAFETY: `cmdbuf_handle` is live and `samples` has `num_samples`
                                // valid entries.
                                unsafe {
                                    MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(
                                        cmdbuf_handle,
                                        samples.as_mut_ptr(),
                                        u64::from(num_samples),
                                    )
                                }
                            } else {
                                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                                unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) }
                            };
                            label_pass(encoder, pass, "blit", None);
                            let fence = Self::order_encoder(
                                &mut commit.order,
                                cur_ref,
                                &commit.merge.merged,
                                strict,
                                false,
                                false,
                            );
                            if order_precise && !merged_barrier_ranges.is_empty() {
                                for &(list_idx, start, end) in &merged_barrier_ranges {
                                    Self::replay_barrier_range(
                                        &mut commit.order,
                                        lists,
                                        list_idx,
                                        start,
                                        end,
                                    );
                                }
                            }
                            Self::apply_merged_waits(
                                &mut commit.order,
                                &commit.merge.merged,
                                cur_ref.position,
                                order_precise,
                                strict,
                            );
                            TimestampState::tag_scatter_fences(
                                &mut inflight.pending_scatter,
                                &mut commit.timestamps.sample_fences,
                                scatter_mark,
                                fence,
                            );
                            let mut tail = data.cmd_tail;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                let m_hdr = unsafe { &*m };
                                if m_hdr.kind == EncoderType::Blit && !m_hdr.timestamp_only {
                                    let m_blit = m.cast::<BlitEncoderData>();
                                    // SAFETY: `m_blit` is a valid `BlitEncoderData`.
                                    let next_head =
                                        unsafe { &raw mut (*m_blit).cmd_head }.cast::<u8>();
                                    // SAFETY: `tail` is the tail node of the preceding blit chain.
                                    unsafe { (*tail).next = MemPtr::from_ptr(next_head) };
                                    // SAFETY: `m_blit` is a valid `BlitEncoderData`.
                                    tail = unsafe { (*m_blit).cmd_tail };
                                }
                            }
                            // SAFETY: `encoder` and `head..tail` are valid.
                            unsafe { commit.order.encode_blit(encoder, fence, head, tail) };
                            tail = data.cmd_tail;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                let m_hdr = unsafe { &*m };
                                if m_hdr.kind == EncoderType::Blit && !m_hdr.timestamp_only {
                                    // SAFETY: `tail` was linked above; restore its `next` to null.
                                    unsafe { (*tail).next = MemPtr::NULL };
                                    let m_blit = m.cast::<BlitEncoderData>();
                                    // SAFETY: `m_blit` is a valid `BlitEncoderData`.
                                    tail = unsafe { (*m_blit).cmd_tail };
                                }
                                commit.merge.skipped.push((m, fence));
                            }
                            // SAFETY: `encoder` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(encoder) };
                        }
                    }
                    EncoderType::Compute => {
                        crate::scope!("queue.(encode compute)");
                        let data = current.cast::<ComputeEncoderData>();
                        // SAFETY: `cur_ref.kind == EncoderType::Compute` guarantees
                        // `ComputeEncoderData`.
                        let data = unsafe { &*data };
                        if !dumping && commit.merge.merge {
                            // SAFETY: `current` and all encoders in `lists` are valid for the call.
                            unsafe {
                                commit.merge.plan_compute_merge(
                                    current.cast::<ComputeEncoderData>(),
                                    i,
                                    lists,
                                    ring_handle != 0,
                                );
                            }
                        } else {
                            commit.merge.merged.clear();
                            commit.merge.merged_lists.clear();
                            commit.merge.merge_step_barriers.clear();
                        }
                        let mut samples = [WMTSampleBufferAttachmentInfo {
                            sample_buffer: 0,
                            start_of_encoder_sample_index: DONT_SAMPLE,
                            end_of_encoder_sample_index: DONT_SAMPLE,
                        }; 4];
                        let mut num_samples = 0u32;
                        for src in &data.base.samples[..usize::from(data.base.num_samples)] {
                            if src.buffer == 0 {
                                continue;
                            }
                            samples[num_samples as usize] = WMTSampleBufferAttachmentInfo {
                                sample_buffer: src.buffer,
                                start_of_encoder_sample_index: DONT_SAMPLE,
                                end_of_encoder_sample_index: u64::from(src.index),
                            };
                            num_samples += 1;
                        }
                        for &m in &commit.merge.merged {
                            // SAFETY: `m` is a valid encoder header in `lists`.
                            let m_ref = unsafe { &*m };
                            for src in &m_ref.samples[..usize::from(m_ref.num_samples)] {
                                if src.buffer == 0 || (num_samples as usize) >= samples.len() {
                                    continue;
                                }
                                samples[num_samples as usize] = WMTSampleBufferAttachmentInfo {
                                    sample_buffer: src.buffer,
                                    start_of_encoder_sample_index: DONT_SAMPLE,
                                    end_of_encoder_sample_index: u64::from(src.index),
                                };
                                num_samples += 1;
                            }
                        }
                        let scatter_mark = inflight.pending_scatter.len();
                        if ring_handle != 0 {
                            let mut ring_sampling = inflight.ring_sampling(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            // SAFETY: `current`, `commit.merge.merged`, and `lists` are valid.
                            let (att, count, owed) = unsafe {
                                commit.timestamps.attach_merged(
                                    current,
                                    i,
                                    &commit.merge.merged,
                                    commit.merge.merged_list,
                                    lists,
                                    fold_timestamps,
                                    &mut ring_sampling,
                                )
                            };
                            samples[0] = att;
                            num_samples = count;
                            if owed {
                                self.owe_ring_sample(&mut inflight);
                            }
                        }
                        // SAFETY: `current` heads a valid `ComputeEncoderData`.
                        let head =
                            unsafe { &raw mut (*current.cast::<ComputeEncoderData>()).cmd_head }
                                .cast::<WmtcmdBase>();
                        if data.cmd_tail.is_null() || ptr::eq(data.cmd_tail, head) {
                            let ring_opt = inflight.ring_sampling_opt(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            let empty_ctx = EmptyPass {
                                cmdbuf: cmdbuf_handle,
                                mtl_device,
                                current: cur_ref,
                                pass,
                                strict,
                            };
                            let (owed, fence) = encode_empty(
                                &empty_ctx,
                                commit,
                                ring_opt,
                                &mut samples,
                                num_samples,
                            );
                            if owed {
                                self.owe_ring_sample(&mut inflight);
                            }
                            TimestampState::tag_scatter_fences(
                                &mut inflight.pending_scatter,
                                &mut commit.timestamps.sample_fences,
                                scatter_mark,
                                fence,
                            );
                        } else {
                            let own_buf = if num_samples > 0 {
                                samples[0].sample_buffer
                            } else {
                                0
                            };
                            let ts = &mut commit.timestamps;
                            let ord = &mut commit.order;
                            let (buffer, index) = ts.take_pending(own_buf, |buf, idx, why| {
                                let _ =
                                    sample_after(cmdbuf_handle, mtl_device, ord, buf, idx, &why);
                            });
                            if buffer != 0 {
                                if num_samples == 0 {
                                    samples[0] = WMTSampleBufferAttachmentInfo {
                                        sample_buffer: buffer,
                                        start_of_encoder_sample_index: index,
                                        end_of_encoder_sample_index: DONT_SAMPLE,
                                    };
                                    num_samples = 1;
                                } else {
                                    samples[0].start_of_encoder_sample_index = index;
                                }
                            }
                            let merged_barrier_ranges = if commit.merge.merged.is_empty() {
                                Vec::new()
                            } else {
                                Self::prepare_merged_ordering(
                                    &mut commit.order,
                                    &commit.merge.merged,
                                    &commit.merge.merged_lists,
                                    i,
                                    lists,
                                    mid_barrier_range.take(),
                                    order_precise,
                                    &mut strict,
                                )
                            };
                            let concurrent = settings().enabled(Flags::CONCURRENT_COMPUTE);
                            let encoder = if num_samples > 0 {
                                // SAFETY: `cmdbuf_handle` is live and `samples` has `num_samples`
                                // valid entries.
                                unsafe {
                                    MTLCommandBuffer_computeCommandEncoderWithSampleBuffers(
                                        cmdbuf_handle,
                                        concurrent,
                                        samples.as_mut_ptr(),
                                        u64::from(num_samples),
                                    )
                                }
                            } else {
                                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                                unsafe {
                                    MTLCommandBuffer_computeCommandEncoder(
                                        cmdbuf_handle,
                                        concurrent,
                                    )
                                }
                            };
                            label_pass(encoder, pass, "compute", None);
                            let fence = Self::order_encoder(
                                &mut commit.order,
                                cur_ref,
                                &commit.merge.merged,
                                strict,
                                false,
                                false,
                            );
                            if order_precise && !merged_barrier_ranges.is_empty() {
                                for &(list_idx, start, end) in &merged_barrier_ranges {
                                    Self::replay_barrier_range(
                                        &mut commit.order,
                                        lists,
                                        list_idx,
                                        start,
                                        end,
                                    );
                                }
                            }
                            Self::apply_merged_waits(
                                &mut commit.order,
                                &commit.merge.merged,
                                cur_ref.position,
                                order_precise,
                                strict,
                            );
                            TimestampState::tag_scatter_fences(
                                &mut inflight.pending_scatter,
                                &mut commit.timestamps.sample_fences,
                                scatter_mark,
                                fence,
                            );
                            let mut merge_barriers: Vec<WmtcmdComputeMemoryBarrier> =
                                Vec::with_capacity(commit.merge.merged.len());
                            let mut tail = data.cmd_tail;
                            for (&m, &step_scope) in commit
                                .merge
                                .merged
                                .iter()
                                .zip(&commit.merge.merge_step_barriers)
                            {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Compute {
                                    let m_comp = m.cast::<ComputeEncoderData>();
                                    // SAFETY: `m_comp` is a valid `ComputeEncoderData`.
                                    let next_head =
                                        unsafe { &raw mut (*m_comp).cmd_head }.cast::<u8>();
                                    if concurrent && step_scope != 0 {
                                        merge_barriers.push(WmtcmdComputeMemoryBarrier {
                                            r#type: WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
                                            reserved: [0; 3],
                                            next: MemPtr::from_ptr(next_head),
                                            scope: step_scope,
                                        });
                                        let bar_idx = merge_barriers.len() - 1;
                                        let bar_ptr = ptr::from_mut(&mut merge_barriers[bar_idx])
                                            .cast::<u8>();
                                        // SAFETY: `tail` is the tail node of the preceding compute
                                        // chain.
                                        unsafe { (*tail).next = MemPtr::from_ptr(bar_ptr) };
                                    } else {
                                        // SAFETY: `tail` is the tail node of the preceding compute
                                        // chain.
                                        unsafe { (*tail).next = MemPtr::from_ptr(next_head) };
                                    }
                                    // SAFETY: `m_comp` is a valid `ComputeEncoderData`.
                                    tail = unsafe { (*m_comp).cmd_tail };
                                }
                            }
                            // SAFETY: `encoder` and `head..tail` are valid.
                            unsafe { commit.order.encode_compute(encoder, fence, head, tail) };
                            tail = data.cmd_tail;
                            for &m in &commit.merge.merged {
                                // SAFETY: `m` is a valid encoder header in `lists`.
                                if unsafe { (*m).kind } == EncoderType::Compute {
                                    // SAFETY: `tail` was linked above; restore its `next` to null.
                                    unsafe { (*tail).next = MemPtr::NULL };
                                    let m_comp = m.cast::<ComputeEncoderData>();
                                    // SAFETY: `m_comp` is a valid `ComputeEncoderData`.
                                    tail = unsafe { (*m_comp).cmd_tail };
                                }
                                commit.merge.skipped.push((m, fence));
                            }
                            drop(merge_barriers);
                            // SAFETY: `encoder` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(encoder) };
                        }
                    }
                    EncoderType::Resolve => {
                        crate::scope!("queue.(encode resolve)");
                        let data = current.cast::<ResolveEncoderData>();
                        // SAFETY: `cur_ref.kind == EncoderType::Resolve` guarantees
                        // `ResolveEncoderData`.
                        let data = unsafe { &*data };
                        let mut info = init_render_pass_info();
                        info.colors[0].texture =
                            data.src.as_ref().map_or(0, TextureViewRef::texture);
                        info.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
                        info.colors[0].store_action =
                            WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE;
                        info.colors[0].resolve_texture =
                            data.dst.as_ref().map_or(0, TextureViewRef::texture);
                        let ring_opt = inflight.ring_sampling_opt(
                            ring_handle,
                            commit.timestamps.ring_cap,
                            ring_done,
                        );
                        if flush_pending(
                            cmdbuf_handle,
                            mtl_device,
                            &mut commit.timestamps,
                            &mut commit.order,
                            ring_opt,
                            &LoneReason::NoStart,
                        ) {
                            self.owe_ring_sample(&mut inflight);
                        }
                        // SAFETY: `cmdbuf_handle` is live and `info` is valid.
                        let encoder = unsafe {
                            MTLCommandBuffer_renderCommandEncoder(cmdbuf_handle, &raw mut info)
                        };
                        set_cstr_label(encoder, c"ResolvePass");
                        let fence = Self::order_encoder(
                            &mut commit.order,
                            cur_ref,
                            &[],
                            strict,
                            false,
                            false,
                        );
                        // SAFETY: `encoder` is a valid `MTLRenderCommandEncoder`.
                        unsafe {
                            commit.order.encode_render(
                                encoder,
                                fence,
                                WMT_RENDER_STAGE_FRAGMENT,
                                ptr::null_mut(),
                                ptr::null_mut(),
                                NO_FENCE,
                            );
                        }
                        // SAFETY: `encoder` is ended once.
                        unsafe { MTLCommandEncoder_endEncoding(encoder) };
                    }
                    EncoderType::TemporalUpscale | EncoderType::TemporalDenoisedScale => {
                        let is_denoised = cur_ref.kind == EncoderType::TemporalDenoisedScale;
                        if is_denoised {
                            crate::scope!("queue.(encode temporal denoised upscale)");
                        } else {
                            crate::scope!("queue.(encode temporal upscale)");
                        }
                        let (scaler_fence, scaler_handle, label) = if is_denoised {
                            // SAFETY: `cur_ref.kind == EncoderType::TemporalDenoisedScale`
                            // guarantees `TemporalDenoisedUpscaleEncoderData`.
                            let data =
                                unsafe { &*current.cast::<TemporalDenoisedUpscaleEncoderData>() };
                            let s = data.scaler.as_deref();
                            (
                                s.and_then(|x| x.fence()).map_or(0, Obj::handle),
                                s.and_then(|x| x.scaler()).map_or(0, Obj::handle),
                                "denoised_upscale",
                            )
                        } else {
                            // SAFETY: `cur_ref.kind == EncoderType::TemporalUpscale` guarantees
                            // `TemporalUpscaleEncoderData`.
                            let data = unsafe { &*current.cast::<TemporalUpscaleEncoderData>() };
                            let s = data.scaler.as_deref();
                            (
                                s.and_then(|x| x.fence()).map_or(0, Obj::handle),
                                s.and_then(|x| x.scaler()).map_or(0, Obj::handle),
                                "upscale",
                            )
                        };
                        let mut first = WMTSampleBufferAttachmentInfo {
                            sample_buffer: 0,
                            start_of_encoder_sample_index: DONT_SAMPLE,
                            end_of_encoder_sample_index: DONT_SAMPLE,
                        };
                        let mut last = first;
                        let scatter_mark = inflight.pending_scatter.len();
                        if ring_handle != 0 {
                            let mut ring_sampling = inflight.ring_sampling(
                                ring_handle,
                                commit.timestamps.ring_cap,
                                ring_done,
                            );
                            let (start, owed_start) =
                                commit.timestamps.take_start(&mut ring_sampling);
                            first = WMTSampleBufferAttachmentInfo {
                                sample_buffer: ring_handle,
                                start_of_encoder_sample_index: start,
                                end_of_encoder_sample_index: DONT_SAMPLE,
                            };
                            commit.timestamps.ends.clear();
                            // SAFETY: `current` and `lists` are valid for the call.
                            unsafe {
                                commit
                                    .timestamps
                                    .trailing(current, i, lists, fold_timestamps);
                            }
                            let (end, owed_end) = commit.timestamps.point_ends(&mut ring_sampling);
                            last = WMTSampleBufferAttachmentInfo {
                                sample_buffer: ring_handle,
                                start_of_encoder_sample_index: DONT_SAMPLE,
                                end_of_encoder_sample_index: end,
                            };
                            if owed_start || owed_end {
                                self.owe_ring_sample(&mut inflight);
                            }
                        } else {
                            flush_pending(
                                cmdbuf_handle,
                                mtl_device,
                                &mut commit.timestamps,
                                &mut commit.order,
                                None,
                                &LoneReason::NoStart,
                            );
                        }
                        let upscale_fast = settings().enabled(Flags::UPSCALE_FAST);
                        let passthrough_fence =
                            if upscale_fast && first.start_of_encoder_sample_index == DONT_SAMPLE {
                                if commit.order.order_precise {
                                    if commit.order.frontier_dag.len() == 1 || !strict {
                                        commit.order.try_order_precise_upscale_passthrough(cur_ref)
                                    } else {
                                        None
                                    }
                                } else {
                                    commit
                                        .order
                                        .try_order_single_fence_passthrough(cur_ref, strict)
                                }
                            } else {
                                None
                            };
                        let (active_fence, end_blit_info) =
                            if let Some(reuse_idx) = passthrough_fence {
                                TimestampState::tag_scatter_fences(
                                    &mut inflight.pending_scatter,
                                    &mut commit.timestamps.sample_fences,
                                    scatter_mark,
                                    reuse_idx,
                                );
                                let active = commit.order.fence_handles[usize::from(reuse_idx)];
                                let end_opt = if last.end_of_encoder_sample_index == DONT_SAMPLE {
                                    None
                                } else {
                                    Some((active, commit.order.scratch_fill(mtl_device)))
                                };
                                (active, end_opt)
                            } else {
                                let took_start = first.sample_buffer != 0
                                    && first.start_of_encoder_sample_index != DONT_SAMPLE;
                                let fence = Self::order_encoder(
                                    &mut commit.order,
                                    cur_ref,
                                    &[],
                                    strict,
                                    took_start,
                                    false,
                                );
                                TimestampState::tag_scatter_fences(
                                    &mut inflight.pending_scatter,
                                    &mut commit.timestamps.sample_fences,
                                    scatter_mark,
                                    fence,
                                );
                                let done_handle = commit.order.fence_handles[usize::from(fence)];
                                let fx_fence = if upscale_fast {
                                    done_handle
                                } else {
                                    scaler_fence
                                };
                                let fill = commit.order.scratch_fill(mtl_device);
                                let begin = if first.start_of_encoder_sample_index == DONT_SAMPLE {
                                    // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                                    unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) }
                                } else {
                                    // SAFETY: `cmdbuf_handle` is live and `first` is valid.
                                    unsafe {
                                        MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(
                                            cmdbuf_handle,
                                            &raw mut first,
                                            1,
                                        )
                                    }
                                };
                                label_pass(begin, pass, label, None);
                                for idx in 0..commit.order.waits.len() {
                                    let wait = commit.order.waits[idx];
                                    let op = WmtcmdBlitFenceOp {
                                        r#type: WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                                        reserved: [0; 3],
                                        next: MemPtr::NULL,
                                        fence: commit.order.fence_handles[usize::from(wait)],
                                    };
                                    // SAFETY: `begin` is valid and `op` is live on the stack.
                                    unsafe {
                                        MTLBlitCommandEncoder_encodeCommands(
                                            begin,
                                            ptr::from_ref(&op).cast::<WmtcmdBase>(),
                                        );
                                    }
                                }
                                // SAFETY: `begin` is valid and `fill` is live on the stack.
                                unsafe {
                                    MTLBlitCommandEncoder_encodeCommands(
                                        begin,
                                        ptr::from_ref(&fill).cast::<WmtcmdBase>(),
                                    );
                                }
                                let update_scaler = WmtcmdBlitFenceOp {
                                    r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
                                    reserved: [0; 3],
                                    next: MemPtr::NULL,
                                    fence: fx_fence,
                                };
                                // SAFETY: `begin` is valid and `update_scaler` is live on the stack.
                                unsafe {
                                    MTLBlitCommandEncoder_encodeCommands(
                                        begin,
                                        ptr::from_ref(&update_scaler).cast::<WmtcmdBase>(),
                                    );
                                }
                                // SAFETY: `begin` is ended once.
                                unsafe { MTLCommandEncoder_endEncoding(begin) };
                                let end_opt = if !upscale_fast
                                    || last.end_of_encoder_sample_index != DONT_SAMPLE
                                {
                                    Some((done_handle, fill))
                                } else {
                                    None
                                };
                                (fx_fence, end_opt)
                            };

                        let (scaler_opt, depth_tex, motion_tex, fg_props, camera) = if is_denoised {
                            // SAFETY: `cur_ref.kind == EncoderType::TemporalDenoisedScale`
                            // guarantees `TemporalDenoisedUpscaleEncoderData`.
                            let data =
                                unsafe { &*current.cast::<TemporalDenoisedUpscaleEncoderData>() };
                            let color_tex = data.color.as_ref().map_or(0, TextureViewRef::texture);
                            let output_tex =
                                data.output.as_ref().map_or(0, TextureViewRef::texture);
                            let depth_tex = data.depth.as_ref().map_or(0, TextureViewRef::texture);
                            let motion_tex =
                                data.motion.as_ref().map_or(0, TextureViewRef::texture);
                            let diffuse_tex = data
                                .diffuse_albedo
                                .as_ref()
                                .map_or(0, TextureViewRef::texture);
                            let specular_tex = data
                                .specular_albedo
                                .as_ref()
                                .map_or(0, TextureViewRef::texture);
                            let normal_tex =
                                data.normal.as_ref().map_or(0, TextureViewRef::texture);
                            let roughness_tex =
                                data.roughness.as_ref().map_or(0, TextureViewRef::texture);
                            let hit_dist_tex = data
                                .specular_hit_distance
                                .as_ref()
                                .map_or(0, TextureViewRef::texture);
                            let strength_tex = data
                                .denoise_strength_mask
                                .as_ref()
                                .map_or(0, TextureViewRef::texture);
                            let trans_tex = data
                                .transparency_overlay
                                .as_ref()
                                .map_or(0, TextureViewRef::texture);
                            let exposure_tex =
                                data.exposure.as_ref().map_or(0, TextureViewRef::texture);
                            let reactive_tex =
                                data.reactive.as_ref().map_or(0, TextureViewRef::texture);
                            // SAFETY: `cmdbuf_handle` is live and `data.props` is valid.
                            unsafe {
                                MTLCommandBuffer_encodeTemporalDenoisedScale(
                                    cmdbuf_handle,
                                    scaler_handle,
                                    color_tex,
                                    output_tex,
                                    depth_tex,
                                    motion_tex,
                                    diffuse_tex,
                                    specular_tex,
                                    normal_tex,
                                    roughness_tex,
                                    hit_dist_tex,
                                    strength_tex,
                                    trans_tex,
                                    exposure_tex,
                                    reactive_tex,
                                    active_fence,
                                    &raw const data.props,
                                );
                            }
                            let fg_props = WMTFXTemporalScalerProps {
                                input_content_width: data.props.input_content_width,
                                input_content_height: data.props.input_content_height,
                                reset: data.props.reset,
                                depth_reversed: data.props.depth_reversed,
                                motion_vector_scale_x: data.props.motion_vector_scale_x,
                                motion_vector_scale_y: data.props.motion_vector_scale_y,
                                jitter_offset_x: data.props.jitter_offset_x,
                                jitter_offset_y: data.props.jitter_offset_y,
                                pre_exposure: data.props.pre_exposure,
                                color_content_offset_x: 0,
                                color_content_offset_y: 0,
                                depth_content_offset_x: 0,
                                depth_content_offset_y: 0,
                                motion_content_offset_x: 0,
                                motion_content_offset_y: 0,
                                reactive_mask_content_offset_x: 0,
                                reactive_mask_content_offset_y: 0,
                                output_offset_x: 0,
                                output_offset_y: 0,
                            };
                            (
                                data.scaler.as_deref(),
                                depth_tex,
                                motion_tex,
                                fg_props,
                                &data.camera,
                            )
                        } else {
                            // SAFETY: `cur_ref.kind == EncoderType::TemporalUpscale` guarantees
                            // `TemporalUpscaleEncoderData`.
                            let data = unsafe { &*current.cast::<TemporalUpscaleEncoderData>() };
                            let color_tex = data.color.as_ref().map_or(0, TextureViewRef::texture);
                            let output_tex =
                                data.output.as_ref().map_or(0, TextureViewRef::texture);
                            let depth_tex = data.depth.as_ref().map_or(0, TextureViewRef::texture);
                            let motion_tex =
                                data.motion.as_ref().map_or(0, TextureViewRef::texture);
                            let exposure_tex =
                                data.exposure.as_ref().map_or(0, TextureViewRef::texture);
                            let reactive_tex =
                                data.reactive.as_ref().map_or(0, TextureViewRef::texture);
                            // SAFETY: `cmdbuf_handle` is live and `data.props` is valid.
                            unsafe {
                                MTLCommandBuffer_encodeTemporalScale(
                                    cmdbuf_handle,
                                    scaler_handle,
                                    color_tex,
                                    output_tex,
                                    depth_tex,
                                    motion_tex,
                                    exposure_tex,
                                    active_fence,
                                    &raw const data.props,
                                    reactive_tex,
                                );
                            }
                            (
                                data.scaler.as_deref(),
                                depth_tex,
                                motion_tex,
                                data.props,
                                &data.camera,
                            )
                        };
                        if framegen::mode() != framegen::Mode::Off {
                            if camera.is_nonzero() {
                                framegen::set_camera_params(camera);
                            }
                            // SAFETY: `depth_tex` is 0 or a live `MTLTexture` handle.
                            let depth_obj = unsafe { Obj::retain(depth_tex) };
                            // SAFETY: `motion_tex` is 0 or a live `MTLTexture` handle.
                            let motion_obj = unsafe { Obj::retain(motion_tex) };
                            if let (Some(scaler), Some(depth_ref), Some(motion_ref)) =
                                (scaler_opt, depth_obj.as_ref(), motion_obj.as_ref())
                            {
                                framegen::record_upscale(scaler, depth_ref, motion_ref, &fg_props);
                            }
                        }
                        if let Some((done_handle, fill)) = end_blit_info {
                            let end_enc = if last.end_of_encoder_sample_index == DONT_SAMPLE {
                                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                                unsafe { MTLCommandBuffer_blitCommandEncoder(cmdbuf_handle) }
                            } else {
                                // SAFETY: `cmdbuf_handle` is live and `last` is valid.
                                unsafe {
                                    MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(
                                        cmdbuf_handle,
                                        &raw mut last,
                                        1,
                                    )
                                }
                            };
                            let wait_scaler = WmtcmdBlitFenceOp {
                                r#type: WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                                reserved: [0; 3],
                                next: MemPtr::NULL,
                                fence: active_fence,
                            };
                            // SAFETY: `end_enc` is valid and `wait_scaler` is live on the stack.
                            unsafe {
                                MTLBlitCommandEncoder_encodeCommands(
                                    end_enc,
                                    ptr::from_ref(&wait_scaler).cast::<WmtcmdBase>(),
                                );
                            }
                            // SAFETY: `end_enc` is valid and `fill` is live on the stack.
                            unsafe {
                                MTLBlitCommandEncoder_encodeCommands(
                                    end_enc,
                                    ptr::from_ref(&fill).cast::<WmtcmdBase>(),
                                );
                            }
                            let update_done = WmtcmdBlitFenceOp {
                                r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
                                reserved: [0; 3],
                                next: MemPtr::NULL,
                                fence: done_handle,
                            };
                            // SAFETY: `end_enc` is valid and `update_done` is live on the stack.
                            unsafe {
                                MTLBlitCommandEncoder_encodeCommands(
                                    end_enc,
                                    ptr::from_ref(&update_done).cast::<WmtcmdBase>(),
                                );
                            }
                            // SAFETY: `end_enc` is ended once.
                            unsafe { MTLCommandEncoder_endEncoding(end_enc) };
                        }
                    }
                }
                if cur_ref.kind != EncoderType::Render
                    && let Some((start, end)) = mid_barrier_range
                {
                    Self::replay_barrier_range(&mut commit.order, lists, i, start, end);
                }
                if dumping {
                    let cmdbuf_opt = inflight.cmdbuf.as_ref();
                    let mtl_dev_opt = self.mtl_device_obj();
                    let queue_index = self.queue_index;
                    let execute_calls = commit.execute_calls;
                    let order = &mut commit.order;
                    dump::with_pass_dumps(|d| {
                        dump::dump_pass_fenced(
                            d,
                            cur_ref,
                            queue_index,
                            execute_calls,
                            cmdbuf_opt,
                            mtl_dev_opt,
                            Some(order),
                        );
                    });
                }
                current = cur_ref.next;
            }
            Self::advance_barriers_until(&mut commit_guard.order, lists, i, u32::MAX);
            if !sub.timestamp_resolves.is_empty() {
                self.pool.owe(&mut inflight);
                let ring_failed = commit_guard.timestamps.ring_failed;
                let my_pool_id = self.pool.pool_id();
                for r in &sub.timestamp_resolves {
                    inflight
                        .resolves
                        .push(clone_resolve(r, ring_failed, my_pool_id));
                }
            }
        }
        if inflight.resolves.is_empty() {
            commit_guard
                .pending_resolve_pool_waits
                .retain(|(p, seq)| p.upgrade().is_some_and(|pool| pool.retired_seq() < *seq));
            if commit_guard.pending_resolve_fence_waits.len() > 32 {
                let my_pool_id = self.pool.pool_id();
                commit_guard
                    .pending_resolve_fence_waits
                    .retain(|(signals, shared_opt, val)| {
                        let signaled = shared_opt.as_ref().is_some_and(|s| {
                            // SAFETY: `s` is a live `MTLSharedEvent`.
                            unsafe { MTLSharedEvent_signaledValue(s.handle()) >= *val }
                        });
                        if !signaled {
                            return true;
                        }
                        let sigs = lock(signals);
                        sigs.iter().any(|s| {
                            s.pool_id != my_pool_id
                                && s.value >= *val
                                && s.pool
                                    .upgrade()
                                    .is_some_and(|p| p.retired_seq() < s.target_seq)
                        })
                    });
            }
        } else {
            inflight
                .resolve_pool_waits
                .append(&mut commit_guard.pending_resolve_pool_waits);
            inflight
                .resolve_fence_waits
                .append(&mut commit_guard.pending_resolve_fence_waits);
        }
        if any_custom_resolves && !inflight.has_custom_resolves {
            inflight.has_custom_resolves = true;
            self.pool.custom_resolves.fetch_add(1, Ordering::Release);
        }

        let ring_opt =
            inflight.ring_sampling_opt(ring_handle, commit_guard.timestamps.ring_cap, ring_done);
        let commit_ref = &mut *commit_guard;
        if flush_pending(
            cmdbuf_handle,
            mtl_device,
            &mut commit_ref.timestamps,
            &mut commit_ref.order,
            ring_opt,
            &LoneReason::End,
        ) {
            self.owe_ring_sample(&mut inflight);
        }
        if gpu_timestamps && !inflight.pending_scatter.is_empty() {
            self.flush_ring_to_results(&mut commit_guard, &mut inflight, cmdbuf_handle, mtl_device);
        }
        commit_guard.timestamps.pending_join = false;
        commit_guard.timestamps.taken = false;
        if commit_guard.order.order_precise {
            // D3D12 implicit COMMON decay occurs at ExecuteCommandLists boundaries without a
            // ResourceBarrier; keep per-resource DAG state live while fencing decayed writers/readers.
            commit_guard.order.advance_execute_boundary();
        }
        self.commit_open_cmdbuf_locked(&mut commit_guard, inflight);
        if let Some(dpc) = pending_defer_copy {
            commit_guard.deferred_present_copy = Some(crate::device::DeferredPresentCopy {
                queue_pool_id: dpc.queue_pool_id,
                src_tex: dpc.src_tex,
                dst_tex: dpc.dst_tex,
                src_handle: dpc.src_handle,
                dst_handle: dpc.dst_handle,
                src_heap: dpc.src_heap,
            });
        }
        drop(commit_guard);
        drop(prev_deferred_copy);
    }

    /// Encodes a GPU signal on `fence` to `value` (`Signal`, `d3d12_command_queue.cpp:2039`).
    #[expect(
        clippy::significant_drop_tightening,
        reason = "inflight slot lock protects signal encoding until commit_open_cmdbuf_locked consumes it"
    )]
    pub fn signal(&self, fence: &FenceObject, value: u64) -> Hresult {
        crate::scope!("queue.Signal");
        let _pool = Pool::new();
        *lock(&self.flush_handle.queue) = ptr::from_ref(self).expose_provenance();
        let mut commit = lock(&self.commit);
        if commit.deferred_present_copy.is_some()
            && !commit.open
            && commit.pending_waits.is_empty()
            && commit.pending_cpu_waits.is_empty()
        {
            fence.fence.add_cpu_pending();
            let generation = fence.fence.ask(value);
            commit.deferred_present_signals.push(PendingPresentSignal {
                fence: Arc::clone(&fence.fence),
                generation,
                value,
                queue_signals: Arc::clone(&fence.queue_signals),
            });
            fence.register_present_flush(Arc::downgrade(&self.flush_handle));
            return S_OK;
        }
        let mut deferred_copy: Option<crate::device::DeferredPresentCopy> = None;
        if self.signal_timeline
            && !commit.open
            && let Some(tl) = self.timeline.as_ref().map(Arc::clone)
        {
            if commit.deferred_present_copy.is_some()
                || !commit.deferred_present_signals.is_empty()
                || !commit.pending_waits.is_empty()
                || !commit.pending_cpu_waits.is_empty()
            {
                let (slot_idx, cmdbuf_handle) = self.open_cmdbuf(&mut commit);
                Self::drain_pending_waits(&mut commit, cmdbuf_handle);
                let mut inflight = lock(&self.pool.slots[slot_idx]);
                deferred_copy = commit.deferred_present_copy.take();
                if let Some(ref pc) = deferred_copy {
                    Self::encode_deferred_present_copy_blit(
                        &mut commit,
                        &mut inflight,
                        cmdbuf_handle,
                        pc,
                    );
                }
                Self::encode_deferred_present_signals(
                    &mut commit,
                    &mut inflight,
                    &self.pool,
                    cmdbuf_handle,
                );
                self.commit_open_cmdbuf_locked(&mut commit, inflight);
            }
            if let Some((ref ev, ev_val)) = commit.blocked_on_cpu_event {
                // SAFETY: `ev` is a live `MTLSharedEvent`.
                if unsafe { MTLSharedEvent_signaledValue(ev.handle()) } >= ev_val {
                    commit.blocked_on_cpu_event = None;
                }
            }
            let pool_cpu_work = self.pool.has_pending_cpu_deferrals();
            let owes_queue = pool_cpu_work || fence.fence.cpu_pending() != 0;
            let hold = owes_queue && self.pool.custom_resolves.load(Ordering::Acquire) != 0;
            let t = commit.timeline_value;
            let tl_signaled = if t == 0 {
                0
            } else {
                // SAFETY: `tl` is a live `MTLSharedEvent`.
                unsafe { MTLSharedEvent_signaledValue(tl.handle()) }
            };
            let gpu_safe = !hold && commit.blocked_on_cpu_event.is_none();
            if owes_queue && self.wait_thread.is_some() {
                let target_seq = commit.last_committed_seq;
                let cpu_wait_target = self
                    .pool
                    .last_cpu_wait_seq
                    .load(Ordering::Acquire)
                    .min(target_seq);
                let mut deferred = lock(&self.pool.deferred_signals);
                if self.pool.retired_seq.load(Ordering::Acquire) < target_seq
                    || self.pool.cpu_wait_retired_seq.load(Ordering::Acquire) < cpu_wait_target
                {
                    let generation = fence.fence.ask(value);
                    fence.record_queue_signal(value, &self.pool, target_seq);
                    fence.fence.add_cpu_pending();
                    deferred.push_back((
                        target_seq,
                        DeferredSignal {
                            fence: Arc::clone(&fence.fence),
                            generation: generation.clone(),
                            value,
                            forward: false,
                            gpu_shared_encoded: false,
                        },
                    ));
                    drop(deferred);
                    if t > 0 && tl_signaled < t && !hold {
                        generation.record_timeline_alias(
                            value,
                            Arc::clone(&tl),
                            t,
                            gpu_safe,
                            owes_queue,
                        );
                    }
                    crate::count!("#fence signals deferred to the CPU", 1);
                    drop(commit);
                    drop(deferred_copy);
                    return S_OK;
                }
            }
            if fence.fence.cpu_pending() == 0 {
                let generation = fence.fence.ask(value);
                fence.record_queue_signal(value, &self.pool, commit.last_committed_seq);
                if t == 0 || tl_signaled >= t {
                    generation.advance_shared(value);
                } else {
                    generation.record_timeline_alias(
                        value,
                        Arc::clone(&tl),
                        t,
                        gpu_safe,
                        owes_queue,
                    );
                    #[cfg(not(windows))]
                    register_timeline_notify(tl, t, generation, value);
                }
                drop(commit);
                drop(deferred_copy);
                return S_OK;
            }
        }
        if let Some((ref ev, ev_val)) = commit.blocked_on_cpu_event {
            // SAFETY: `ev` is a live `MTLSharedEvent`.
            if unsafe { MTLSharedEvent_signaledValue(ev.handle()) } >= ev_val {
                commit.blocked_on_cpu_event = None;
            }
        }
        let (slot_idx, cmdbuf_handle) = self.open_cmdbuf(&mut commit);
        Self::drain_pending_waits(&mut commit, cmdbuf_handle);
        let mut inflight = lock(&self.pool.slots[slot_idx]);
        if let Some(pc) = commit.deferred_present_copy.take() {
            Self::encode_deferred_present_copy_blit(&mut commit, &mut inflight, cmdbuf_handle, &pc);
            deferred_copy = Some(pc);
        }
        Self::encode_deferred_present_signals(
            &mut commit,
            &mut inflight,
            &self.pool,
            cmdbuf_handle,
        );
        let owes = inflight.owes_cpu
            || !commit.pending_cpu_waits.is_empty()
            || self.pool.has_pending_cpu_deferrals()
            || fence.fence.cpu_pending() != 0;
        let hold = owes && self.pool.custom_resolves.load(Ordering::Acquire) != 0;
        let gpu_shared_ok = !hold && commit.blocked_on_cpu_event.is_none();
        if owes {
            fence.fence.add_cpu_pending();
        }
        let generation = fence.fence.ask(value);
        if owes {
            if !hold {
                // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `generation.gpu` is a
                // live `MTLEvent`.
                unsafe {
                    MTLCommandBuffer_encodeSignalEvent(
                        cmdbuf_handle,
                        generation.gpu.handle(),
                        value,
                    );
                }
            }
        } else {
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `generation.shared` is a
            // live `MTLSharedEvent`.
            unsafe {
                MTLCommandBuffer_encodeSignalEvent(
                    cmdbuf_handle,
                    generation.shared.handle(),
                    value,
                );
            }
        }
        if gpu_shared_ok {
            generation.record_gpu_shared_signal(value);
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `generation.gpu_shared` is
            // a live `MTLSharedEvent`.
            unsafe {
                MTLCommandBuffer_encodeSignalEvent(
                    cmdbuf_handle,
                    generation.gpu_shared.handle(),
                    value,
                );
            }
        }
        if owes {
            crate::count!("#fence signals deferred to the CPU", 1);
            if hold {
                crate::count!("#fence signals forwarded to the GPU event", 1);
            }
            inflight.signals.push(DeferredSignal {
                fence: Arc::clone(&fence.fence),
                generation,
                value,
                forward: hold,
                gpu_shared_encoded: gpu_shared_ok,
            });
        } else if !hold {
            // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `generation.gpu` is a live
            // `MTLEvent`.
            unsafe {
                MTLCommandBuffer_encodeSignalEvent(cmdbuf_handle, generation.gpu.handle(), value);
            }
        }
        let signal_target_seq = inflight.seq;
        fence.record_queue_signal(value, &self.pool, signal_target_seq);
        self.commit_open_cmdbuf_locked(&mut commit, inflight);
        debug_assert_eq!(signal_target_seq, commit.last_committed_seq);
        drop(commit);
        drop(deferred_copy);
        S_OK
    }

    fn record_cross_queue_resolve_wait(
        commit: &mut QueueCommitState,
        my_pool_id: usize,
        fence: &FenceObject,
        shared_handle: u64,
        value: u64,
    ) {
        let mut matched_pools: Vec<(Weak<InflightPool>, u64, usize)> = Vec::new();
        {
            let sigs = lock(&fence.queue_signals);
            for s in sigs.iter() {
                if s.pool_id == my_pool_id || s.value < value {
                    continue;
                }
                if let Some(pool) = s.pool.upgrade()
                    && pool.retired_seq() < s.target_seq
                {
                    if let Some(existing) =
                        matched_pools.iter_mut().find(|(_, _, id)| *id == s.pool_id)
                    {
                        existing.1 = existing.1.min(s.target_seq);
                    } else {
                        matched_pools.push((s.pool.clone(), s.target_seq, s.pool_id));
                    }
                }
            }
            if !sigs.is_empty()
                && sigs
                    .iter()
                    .any(|s| s.pool_id != my_pool_id && s.value >= value)
            {
                for (weak_pool, seq, _) in matched_pools {
                    commit.pending_resolve_pool_waits.push((weak_pool, seq));
                }
                return;
            }
        }
        // Wait-before-signal or same-queue signal only: defer cross-queue pool lookup until resolve.
        // SAFETY: `shared_handle` is a live `MTLSharedEvent`.
        let shared_obj = unsafe { Obj::retain(shared_handle) };
        commit.pending_resolve_fence_waits.push((
            Arc::clone(&fence.queue_signals),
            shared_obj,
            value,
        ));
    }

    /// Encodes a GPU wait on `fence` for `value` (`Wait`, `d3d12_command_queue.cpp:2063`).
    pub fn wait(&self, fence: &FenceObject, value: u64) -> Hresult {
        crate::scope!("queue.Wait");
        self.flush_deferred_present_copy();
        fence.flush_pending_present();
        let my_pool_id = self.pool.pool_id();
        let generation = fence.fence.current();
        // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
        let signaled = unsafe { MTLSharedEvent_signaledValue(generation.shared.handle()) };
        if signaled >= value {
            let mut unretired: Vec<(Weak<InflightPool>, u64)> = Vec::new();
            {
                let sigs = lock(&fence.queue_signals);
                for s in sigs.iter() {
                    if s.pool_id != my_pool_id
                        && s.value >= value
                        && let Some(pool) = s.pool.upgrade()
                        && pool.retired_seq() < s.target_seq
                    {
                        unretired.push((s.pool.clone(), s.target_seq));
                    }
                }
            }
            if !unretired.is_empty() {
                let mut commit = lock(&self.commit);
                commit.pending_resolve_pool_waits.extend(unretired);
            }
            crate::count!("#queue waits already met", 1);
            return S_OK;
        }
        if self.signal_timeline
            && let Some(my_tl) = &self.timeline
        {
            let mut commit = lock(&self.commit);
            Self::record_cross_queue_resolve_wait(
                &mut commit,
                my_pool_id,
                fence,
                generation.shared.handle(),
                value,
            );
            if let Some((tl, target_t, gpu_safe, cpu_deferred)) =
                generation.lookup_timeline_alias(value)
            {
                if tl.handle() == my_tl.handle() && target_t <= commit.timeline_value {
                    // SAFETY: `tl` is a live `MTLSharedEvent`.
                    if unsafe { MTLSharedEvent_signaledValue(tl.handle()) } < target_t {
                        commit.order.pending_full_join = true;
                    }
                    drop(commit);
                    crate::count!("#queue waits already met", 1);
                    return S_OK;
                }
                if tl.handle() != my_tl.handle() && gpu_safe {
                    if cpu_deferred {
                        // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
                        let shared_signaled =
                            unsafe { MTLSharedEvent_signaledValue(generation.shared.handle()) };
                        if shared_signaled < value {
                            let retained = {
                                // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
                                unsafe { Obj::retain(generation.shared.handle()) }
                            };
                            if let Some(shared_obj) = retained {
                                commit.pending_cpu_waits.push((shared_obj, value));
                            }
                        }
                    }
                    // SAFETY: `tl` is a live `MTLSharedEvent`.
                    if unsafe { MTLSharedEvent_signaledValue(tl.handle()) } >= target_t {
                        drop(commit);
                        crate::count!("#queue waits already met", 1);
                        return S_OK;
                    }
                    commit.pending_waits.push((tl, target_t));
                    drop(commit);
                    crate::count!("#queue waits on the GPU event", 1);
                    return S_OK;
                }
            }
            if generation.has_gpu_shared_signal(value) {
                // SAFETY: `generation.gpu_shared` is a live `MTLSharedEvent`.
                let gpu_signaled =
                    unsafe { MTLSharedEvent_signaledValue(generation.gpu_shared.handle()) };
                if gpu_signaled < value {
                    // SAFETY: `generation.gpu_shared` is a live `MTLSharedEvent`.
                    let gpu_shared_obj = unsafe { Obj::retain(generation.gpu_shared.handle()) };
                    if let Some(gpu_shared_obj) = gpu_shared_obj {
                        commit.pending_waits.push((Arc::new(gpu_shared_obj), value));
                    }
                }
                // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
                if unsafe { MTLSharedEvent_signaledValue(generation.shared.handle()) } < value
                    && let Some(shared_obj) =
                        // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
                        unsafe { Obj::retain(generation.shared.handle()) }
                {
                    commit.pending_cpu_waits.push((shared_obj, value));
                }
                drop(commit);
                crate::count!("#queue waits on the GPU event", 1);
                return S_OK;
            }
            // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
            if let Some(shared_obj) = unsafe { Obj::retain(generation.shared.handle()) } {
                let shared_arc = Arc::new(shared_obj);
                commit.pending_waits.push((Arc::clone(&shared_arc), value));
                commit.blocked_on_cpu_event = Some((shared_arc, value));
                drop(commit);
                crate::count!("#queue waits on the GPU event", 1);
            } else {
                drop(commit);
            }
            return S_OK;
        }
        crate::count!("#queue waits on the GPU event", 1);
        let _pool = Pool::new();
        let mut commit = lock(&self.commit);
        Self::record_cross_queue_resolve_wait(
            &mut commit,
            my_pool_id,
            fence,
            generation.shared.handle(),
            value,
        );
        let (slot_idx, cmdbuf_handle) = self.open_cmdbuf(&mut commit);
        let mut inflight = lock(&self.pool.slots[slot_idx]);
        let gpu_direct = settings().enabled(Flags::GPU_FENCE_SIGNAL)
            && fence.fence.asked_value() >= value
            && fence.fence.cpu_pending() == 0;
        let wait_event = if gpu_direct {
            generation.shared.handle()
        } else {
            generation.gpu.handle()
        };
        // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer` and `wait_event` is a live
        // `MTLSharedEvent` or `MTLEvent`.
        unsafe {
            MTLCommandBuffer_encodeWaitForEvent(cmdbuf_handle, wait_event, value);
        }
        if !gpu_direct {
            self.pool.owe(&mut inflight);
            // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
            if let Some(shared_obj) = unsafe { Obj::retain(generation.shared.handle()) } {
                inflight.waits.push((shared_obj, value));
            }
        }
        // The wait rides in the next ExecuteCommandLists' (or Signal's) command buffer.
        drop(inflight);
        S_OK
    }

    /// Presents `backbuffer` through `presenter` (`Present`, `d3d12_command_queue.cpp:2122`).
    pub fn present(
        &self,
        presenter: &Arc<Presenter>,
        backbuffer: &Resource,
        latency_waitable: *mut c_void,
        after: f64,
        refresh: f64,
    ) -> Hresult {
        let hr = self.present_frame(presenter, backbuffer, latency_waitable, after, refresh);
        if let Some(mtl_dev) = self.mtl_device_obj() {
            dump::on_present(mtl_dev);
        } else {
            crate::stat_frame!();
        }
        hr
    }

    fn present_frame(
        &self,
        presenter: &Arc<Presenter>,
        backbuffer: &Resource,
        latency_waitable: *mut c_void,
        after: f64,
        refresh: f64,
    ) -> Hresult {
        let mut handed = false;
        let fg_on = framegen::mode() != framegen::Mode::Off;
        // These can wait for the display or rebuild presenter pipelines. Do them before the
        // queue lock so a drawable wait does not block every Execute/Signal on this queue.
        let (frame_id, metadata) = presenter.synchronize();
        let mut pre_acquired = if fg_on && after <= 0.0 {
            None
        } else {
            presenter.acquire_drawable()
        };
        {
            let _pool = Pool::new();
            let mtl_device = self.mtl_device_handle();
            let deferred_copy_hold;
            let mut commit = lock(&self.commit);
            let (slot_idx, cmdbuf_handle) = self.open_cmdbuf(&mut commit);
            Self::drain_pending_waits(&mut commit, cmdbuf_handle);
            let mut inflight = lock(&self.pool.slots[slot_idx]);
            let mut forwarded_src: Option<Arc<dxmt_core::resource::Texture>> = None;
            deferred_copy_hold = commit.deferred_present_copy.take();
            if let Some(ref pc) = deferred_copy_hold {
                if pc.queue_pool_id == self.pool.pool_id()
                    && backbuffer
                        .texture()
                        .is_some_and(|t| Arc::ptr_eq(t, &pc.dst_tex))
                {
                    // SAFETY: `pc.src_handle` is kept alive by `pc.src_tex`.
                    unsafe { inflight.retain_handle(pc.src_handle) };
                    if let Some(ref heap) = pc.src_heap {
                        let heap_handle = heap.mtl_heap_handle();
                        // SAFETY: `heap_handle` is 0 or a live `MTLHeap` kept alive by `heap`.
                        unsafe { inflight.retain_handle(heap_handle) };
                    }
                    forwarded_src = Some(Arc::clone(&pc.src_tex));
                    crate::count!("#deferred present copies elided", 1);
                } else {
                    Self::encode_deferred_present_copy_blit(
                        &mut commit,
                        &mut inflight,
                        cmdbuf_handle,
                        pc,
                    );
                    Self::encode_deferred_present_signals(
                        &mut commit,
                        &mut inflight,
                        &self.pool,
                        cmdbuf_handle,
                    );
                }
            }
            let view_handle = forwarded_src
                .as_ref()
                .or_else(|| backbuffer.texture())
                .and_then(|t| t.current().map(|a| a.view(t.full_view()).texture))
                .unwrap_or(0);
            if fg_on && after <= 0.0 {
                // SAFETY: `view_handle` is 0 or a live `MTLTexture` handle owned by `backbuffer`.
                let frame_obj = unsafe { Obj::retain(view_handle) };
                if let (Some(cmdbuf_ref), Some(frame_ref)) =
                    (inflight.cmdbuf.as_ref(), frame_obj.as_ref())
                {
                    let mut fg = lock(&self.frame_gen);
                    let mut fg_order = FrameGenOrder::new(&mut commit.order, mtl_device);
                    handed = fg.present(
                        cmdbuf_ref,
                        presenter,
                        frame_ref,
                        &metadata,
                        refresh,
                        &mut fg_order,
                    );
                }
            }
            if !handed {
                if fg_on {
                    let fg = lock(&self.frame_gen);
                    if fg.running() {
                        fg.drain();
                    }
                }
                let fence_handle = Cell::new(0u64);
                let order = &mut commit.order;
                let wait_fn = |enc| match enc {
                    PresentFenceEncoder::Render(enc) => {
                        // SAFETY: `enc` is the present pass's `MTLRenderCommandEncoder`.
                        let fence = unsafe { order.join_render(enc, WMT_RENDER_STAGE_FRAGMENT) };
                        fence_handle.set(order.fence_handles[usize::from(fence)]);
                    }
                    PresentFenceEncoder::Blit(enc) => {
                        // SAFETY: `enc` is the present pass's `MTLBlitCommandEncoder`.
                        let fence = unsafe { order.join_blit(enc) };
                        fence_handle.set(order.fence_handles[usize::from(fence)]);
                    }
                };
                let update_fn = |enc| match enc {
                    PresentFenceEncoder::Render(enc) => {
                        let op = WmtcmdRenderFenceOp {
                            r#type: WMT_RENDER_COMMAND_UPDATE_FENCE,
                            reserved: [0; 3],
                            next: MemPtr::NULL,
                            fence: fence_handle.get(),
                            stages: WMT_RENDER_STAGE_FRAGMENT,
                        };
                        // SAFETY: `enc` is valid and `op` is live on the stack.
                        unsafe {
                            MTLRenderCommandEncoder_encodeCommands(
                                enc,
                                ptr::from_ref(&op).cast::<WmtcmdBase>(),
                            );
                        }
                    }
                    PresentFenceEncoder::Blit(enc) => {
                        let op = WmtcmdBlitFenceOp {
                            r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
                            reserved: [0; 3],
                            next: MemPtr::NULL,
                            fence: fence_handle.get(),
                        };
                        // SAFETY: `enc` is valid and `op` is live on the stack.
                        unsafe {
                            MTLBlitCommandEncoder_encodeCommands(
                                enc,
                                ptr::from_ref(&op).cast::<WmtcmdBase>(),
                            );
                        }
                    }
                };
                let drawable = pre_acquired.take().or_else(|| presenter.acquire_drawable());
                // SAFETY: `cmdbuf_handle` and `view_handle` are live Metal handles.
                let drawable = unsafe {
                    presenter.encode_with_drawable(
                        drawable,
                        cmdbuf_handle,
                        view_handle,
                        &metadata,
                        wait_fn,
                        update_fn,
                    )
                };
                let drawable_handle = drawable.as_ref().map_or(0, Obj::handle);
                if after > 0.0 {
                    // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                    unsafe {
                        MTLCommandBuffer_presentDrawableAfterMinimumDuration(
                            cmdbuf_handle,
                            drawable_handle,
                            after,
                        );
                    }
                } else {
                    // SAFETY: `cmdbuf_handle` is a live `MTLCommandBuffer`.
                    unsafe { MTLCommandBuffer_presentDrawable(cmdbuf_handle, drawable_handle) };
                }
            }
            inflight.semaphore = latency_waitable;
            Self::encode_deferred_present_signals(
                &mut commit,
                &mut inflight,
                &self.pool,
                cmdbuf_handle,
            );
            presenter.frame_done(frame_id);
            if commit.order.order_precise {
                commit.order.pending_full_join = true;
            }
            self.commit_open_cmdbuf(commit, inflight);
        }
        if handed {
            let fg = lock(&self.frame_gen);
            fg.notify();
        } else {
            presenter.request_drawable_prefetch();
        }
        S_OK
    }
}

fn has_only_ts_trailing_encoders(cursor: *mut EncoderData, rem_lists: &[&List]) -> bool {
    let mut cur = cursor;
    let mut rem_idx = 0usize;
    loop {
        while !cur.is_null() {
            // SAFETY: `cur` is a valid encoder header in the submission list.
            let enc = unsafe { &*cur };
            let allowed = enc.kind == EncoderType::Null
                || enc.kind == EncoderType::FrameGenUi
                || (enc.kind == EncoderType::Blit && enc.timestamp_only && !enc.query_resolve_only);
            if !allowed {
                return false;
            }
            cur = enc.next;
        }
        let Some(next_list) = rem_lists.get(rem_idx) else {
            return true;
        };
        cur = next_list.submission.entry;
        rem_idx += 1;
    }
}

fn resolve_qv_cpu_range(
    qv: &crate::query_heap::QueryValues,
    values_base: u32,
    start: u32,
    count: u32,
    dst: *mut u64,
    aliases: &[(u32, u32)],
    last_valid_cpu_ts: &AtomicU64,
) {
    if dst.is_null() {
        return;
    }
    let base = values_base as usize;
    let mut prev_resolved = 0u64;
    for k in 0..(count as usize) {
        let raw = qv.load(base + (start as usize) + k);
        let val = if raw == 0 {
            if k > 0 {
                prev_resolved
            } else {
                sanitize_cpu_timestamp(0, last_valid_cpu_ts)
            }
        } else {
            raw
        };
        prev_resolved = val;
        // SAFETY: `dst` has at least `count` writable `u64` elements.
        let out = unsafe { dst.add(k) };
        // SAFETY: `out` points to element `k` within `dst`.
        unsafe { *out = val };
    }
    for &(slot, sample) in aliases {
        let raw = qv.load(base + (sample as usize));
        let val = if raw == 0 {
            sanitize_cpu_timestamp(0, last_valid_cpu_ts)
        } else {
            raw
        };
        // SAFETY: `dst` is valid at `slot`.
        let out = unsafe { dst.add(slot as usize) };
        // SAFETY: `out` points to element `slot` within `dst`.
        unsafe { *out = val };
    }
}

enum ZeroCbBatch<'a> {
    Plain,
    DeferredPresentCopy(&'a crate::encoder::DeferredPresentCopyDesc),
}

fn classify_zero_cb_batch<'a>(lists: &'a [&'a List], my_pool_id: usize) -> Option<ZeroCbBatch<'a>> {
    let mut deferred_dpc: Option<&'a crate::encoder::DeferredPresentCopyDesc> = None;
    for l in lists {
        let sub = l.as_submission();
        if sub
            .timestamp_resolves
            .iter()
            .any(|r| r.samples != 0 || r.values.is_none())
        {
            return None;
        }
        let mut cursor = sub.entry;
        while !cursor.is_null() {
            // SAFETY: `cursor` points to a valid `EncoderData` node in `sub`.
            let enc = unsafe { &*cursor };
            if enc.kind == EncoderType::Null {
                cursor = enc.next;
                continue;
            }
            if enc.kind == EncoderType::Blit && enc.timestamp_only && !enc.query_resolve_only {
                cursor = enc.next;
                continue;
            }
            if enc.kind == EncoderType::Blit && deferred_dpc.is_none() {
                // SAFETY: `enc.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
                let blit = unsafe { &*cursor.cast::<BlitEncoderData>() };
                if let Some(ref dpc) = blit.deferred_present_copy
                    && dpc.queue_pool_id == my_pool_id
                    && enc.num_samples == 0
                    && enc.extra_samples.is_empty()
                {
                    deferred_dpc = Some(dpc);
                    cursor = enc.next;
                    continue;
                }
            }
            return None;
        }
    }
    Some(deferred_dpc.map_or(ZeroCbBatch::Plain, ZeroCbBatch::DeferredPresentCopy))
}

fn for_each_ts_only_sample(lists: &[&List], mut f: impl FnMut(&crate::encoder::EncoderSample)) {
    for l in lists {
        let mut cursor = l.as_submission().entry;
        while !cursor.is_null() {
            // SAFETY: `cursor` points to a valid `EncoderData` node in `lists`.
            let enc = unsafe { &*cursor };
            if enc.kind == EncoderType::Blit && enc.timestamp_only {
                for s in &enc.samples[..usize::from(enc.num_samples)] {
                    f(s);
                }
                for s in &enc.extra_samples {
                    f(s);
                }
            }
            cursor = enc.next;
        }
    }
}

impl Queue {
    fn store_deferred_present_copy(
        commit_guard: &mut QueueCommitState,
        dpc: &crate::encoder::DeferredPresentCopyDesc,
    ) {
        commit_guard.deferred_present_copy = Some(crate::device::DeferredPresentCopy {
            queue_pool_id: dpc.queue_pool_id,
            src_tex: Arc::clone(&dpc.src_tex),
            dst_tex: Arc::clone(&dpc.dst_tex),
            src_handle: dpc.src_handle,
            dst_handle: dpc.dst_handle,
            src_heap: dpc.src_heap.clone(),
        });
    }

    fn try_execute_timestamp_only_without_cmdbuf(
        &self,
        commit_guard: &mut QueueCommitState,
        lists: &[&List],
    ) -> bool {
        let my_pool_id = self.pool.pool_id();
        if commit_guard.open
            || !commit_guard.pending_waits.is_empty()
            || !commit_guard.timestamps.pending_samples.is_empty()
        {
            return false;
        }
        let found_dpc = match classify_zero_cb_batch(lists, my_pool_id) {
            Some(ZeroCbBatch::Plain) => None,
            Some(ZeroCbBatch::DeferredPresentCopy(dpc)) => Some(dpc),
            None => return false,
        };
        if found_dpc.is_some() && (dump::is_dumping() || !commit_guard.pending_cpu_waits.is_empty())
        {
            return false;
        }
        if commit_guard.deferred_present_copy.is_some() {
            return false;
        }
        let mut has_samples = false;
        for_each_ts_only_sample(lists, |_| has_samples = true);
        let has_resolves = lists
            .iter()
            .any(|l| !l.as_submission().timestamp_resolves.is_empty());
        if (has_samples || has_resolves)
            && (commit_guard.gpu_timestamps || crate::query_heap::timestamp_blits())
        {
            return false;
        }
        if commit_guard.order.order_precise {
            for l in lists {
                for ev in &l.as_submission().barrier_events {
                    commit_guard.order.advance_barriers(ev);
                }
            }
        }
        if !has_samples && !has_resolves {
            if let Some(dpc) = found_dpc {
                Self::store_deferred_present_copy(commit_guard, dpc);
            }
            return true;
        }
        let any_custom_resolves = lists.iter().any(|l| l.as_submission().custom_resolves);
        let any_cross_queue_resolve = lists.iter().any(|l| {
            l.as_submission().timestamp_resolves.iter().any(|r| {
                r.values
                    .as_ref()
                    .is_some_and(|qv| !qv.snapshot_other_queues(my_pool_id).is_empty())
            })
        });
        let retired_up_to_date =
            self.pool.retired_seq.load(Ordering::Acquire) >= commit_guard.last_committed_seq;
        let can_sync = self.wait_thread.is_none()
            || (retired_up_to_date
                && commit_guard.pending_resolve_pool_waits.is_empty()
                && commit_guard.pending_resolve_fence_waits.is_empty()
                && commit_guard.pending_cpu_waits.is_empty()
                && !any_custom_resolves
                && !any_cross_queue_resolve);
        if can_sync {
            let raw_ts = if self.device.is_null() {
                1
            } else {
                // SAFETY: `self.device` is kept alive by the owning `Queue`.
                unsafe { (&*self.device).sample_gpu_ts() }
            };
            let floor = self
                .pool
                .last_valid_cpu_ts
                .load(Ordering::Acquire)
                .max(self.pool.min_gpu_ts());
            let ts = raw_ts.max(floor);
            self.pool.last_valid_cpu_ts.fetch_max(ts, Ordering::AcqRel);
            self.pool.record_last_gpu_ts(ts);
            for_each_ts_only_sample(lists, |s| {
                if let Some(qv) = &s.values {
                    qv.store(s.value_slot as usize, ts);
                }
            });
            for l in lists {
                for r in &l.as_submission().timestamp_resolves {
                    if let Some(qv) = &r.values {
                        resolve_qv_cpu_range(
                            qv,
                            r.values_base,
                            r.start,
                            r.count,
                            r.dst.cast::<u64>(),
                            &r.aliases,
                            &self.pool.last_valid_cpu_ts,
                        );
                    }
                }
            }
            if let Some(dpc) = found_dpc {
                Self::store_deferred_present_copy(commit_guard, dpc);
            }
            return true;
        }
        let seq = {
            let mut sync = lock(&self.pool.sync);
            while sync.count >= self.pool.cmdbuf_slots {
                sync = self
                    .pool
                    .count_cv
                    .wait(sync)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            sync.seq
        };
        let slot_idx = usize::try_from(seq % u64::from(self.pool.cmdbuf_slots)).unwrap_or(0);
        let mut inflight = lock(&self.pool.slots[slot_idx]);
        inflight.cmdbuf = None;
        inflight.seq = seq;
        inflight.pool_id = my_pool_id;
        inflight.gpu_timestamps = false;
        inflight.submit_gpu_ts = if self.device.is_null() {
            1
        } else {
            // SAFETY: `self.device` is kept alive by the owning `Queue`.
            unsafe { (&*self.device).sample_gpu_ts() }
        };
        for_each_ts_only_sample(lists, |s| {
            if let Some(qv) = &s.values {
                let heap_idx = inflight
                    .sample_heaps
                    .iter()
                    .position(|h| Arc::ptr_eq(h, qv))
                    .map_or_else(
                        || {
                            qv.mark_submitted(my_pool_id, seq);
                            let idx =
                                u32::try_from(inflight.sample_heaps.len()).unwrap_or(u32::MAX);
                            inflight.sample_heaps.push(Arc::clone(qv));
                            idx
                        },
                        |pos| u32::try_from(pos).unwrap_or(u32::MAX),
                    );
                inflight
                    .sample_values
                    .push((u32::MAX, heap_idx, s.value_slot));
            }
        });
        let ring_failed = commit_guard.timestamps.ring_failed;
        for l in lists {
            let sub = l.as_submission();
            if !sub.timestamp_resolves.is_empty() {
                self.pool.owe(&mut inflight);
                for r in &sub.timestamp_resolves {
                    inflight
                        .resolves
                        .push(clone_resolve(r, ring_failed, my_pool_id));
                }
            }
        }
        if !inflight.resolves.is_empty() {
            inflight
                .resolve_pool_waits
                .append(&mut commit_guard.pending_resolve_pool_waits);
            inflight
                .resolve_fence_waits
                .append(&mut commit_guard.pending_resolve_fence_waits);
            self.pool.last_resolve_seq.fetch_max(seq, Ordering::Release);
        }
        if any_custom_resolves && !inflight.has_custom_resolves {
            inflight.has_custom_resolves = true;
            self.pool.custom_resolves.fetch_add(1, Ordering::Release);
        }
        if !commit_guard.pending_cpu_waits.is_empty() {
            self.pool.owe(&mut inflight);
            inflight.waits.append(&mut commit_guard.pending_cpu_waits);
            self.pool
                .last_cpu_wait_seq
                .fetch_max(seq, Ordering::Release);
        }
        commit_guard.last_committed_seq = seq;
        drop(inflight);
        {
            let mut sync = lock(&self.pool.sync);
            sync.seq += 1;
            sync.count += 1;
        }
        self.pool.seq_cv.notify_one();
        if let Some(dpc) = found_dpc {
            Self::store_deferred_present_copy(commit_guard, dpc);
        }
        true
    }
}

fn clone_resolve(r: &TimestampResolve, ring_failed: bool, my_pool_id: usize) -> InflightResolve {
    let values = if ring_failed { None } else { r.values.clone() };
    let pending_deps = values
        .as_ref()
        .map_or_else(Vec::new, |qv| qv.snapshot_other_queues(my_pool_id));
    InflightResolve {
        samples: r.samples,
        start: r.start,
        count: r.count,
        dst: r.dst,
        aliases: r.aliases.clone(),
        values,
        values_base: r.values_base,
        pending_deps,
    }
}

fn init_render_pass_info() -> WMTRenderPassInfo {
    // SAFETY: `WMTRenderPassInfo` is a `#[repr(C)]` plain-old-data wire struct valid when zeroed.
    let mut info: WMTRenderPassInfo = unsafe { core::mem::zeroed() };
    for color in &mut info.colors {
        color.load_action = WMT_LOAD_ACTION_CLEAR;
        color.store_action = WMT_STORE_ACTION_STORE;
        color.clear_color.a = 1.0;
    }
    info.stencil.load_action = WMT_LOAD_ACTION_CLEAR;
    info.depth.load_action = WMT_LOAD_ACTION_CLEAR;
    info.depth.clear_depth = 1.0;
    info
}

const fn attachment_has_side_effect(tex: u64, load: u32, store: u32) -> bool {
    tex != 0
        && (load == WMT_LOAD_ACTION_CLEAR
            || store == WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
            || store == WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE
            || (load == WMT_LOAD_ACTION_DONT_CARE && store == WMT_STORE_ACTION_STORE))
}

const fn render_pass_has_side_effects(info: &WMTRenderPassInfo) -> bool {
    let mut i = 0;
    while i < info.colors.len() {
        let c = info.colors[i];
        if attachment_has_side_effect(c.texture, c.load_action, c.store_action) {
            return true;
        }
        i += 1;
    }
    attachment_has_side_effect(
        info.depth.texture,
        info.depth.load_action,
        info.depth.store_action,
    ) || attachment_has_side_effect(
        info.stencil.texture,
        info.stencil.load_action,
        info.stencil.store_action,
    )
}

/// Prunes unused depth/stencil load and store actions based on PSO usage across merged passes.
pub const fn prune_dsv_actions(
    info: &mut WMTRenderPassInfo,
    (depth_read, depth_written): (bool, bool),
    (stencil_read, stencil_written): (bool, bool),
    suspending_or_resuming: bool,
    allow_prune: bool,
) {
    if !allow_prune || suspending_or_resuming {
        return;
    }
    if !stencil_written
        && info.stencil.load_action != WMT_LOAD_ACTION_CLEAR
        && info.stencil.store_action == WMT_STORE_ACTION_STORE
    {
        info.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
    }
    if !stencil_read
        && !stencil_written
        && info.stencil.load_action == WMT_LOAD_ACTION_LOAD
        && info.stencil.store_action == WMT_STORE_ACTION_DONT_CARE
    {
        info.stencil.load_action = WMT_LOAD_ACTION_DONT_CARE;
    }
    if !depth_written
        && info.depth.load_action != WMT_LOAD_ACTION_CLEAR
        && info.depth.store_action == WMT_STORE_ACTION_STORE
    {
        info.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    }
    if !depth_read
        && !depth_written
        && info.depth.load_action == WMT_LOAD_ACTION_LOAD
        && info.depth.store_action == WMT_STORE_ACTION_DONT_CARE
    {
        info.depth.load_action = WMT_LOAD_ACTION_DONT_CARE;
    }
}

/// Prunes unwritten color attachment load/store actions on TBDR when no draw/clear writes them.
pub const fn prune_color_actions(
    info: &mut WMTRenderPassInfo,
    color_written_mask: u8,
    suspending_or_resuming: bool,
    allow_prune: bool,
) {
    if !allow_prune || suspending_or_resuming {
        return;
    }
    let mut i = 0usize;
    while i < 8 {
        if (color_written_mask & (1u8 << i)) == 0
            && info.colors[i].texture != 0
            && info.colors[i].resolve_texture == 0
            && info.colors[i].load_action == WMT_LOAD_ACTION_LOAD
        {
            info.colors[i].load_action = WMT_LOAD_ACTION_DONT_CARE;
            if info.colors[i].store_action == WMT_STORE_ACTION_STORE {
                info.colors[i].store_action = WMT_STORE_ACTION_DONT_CARE;
            }
        }
        i += 1;
    }
}

fn build_render_pass_info(data: &RenderEncoderData) -> WMTRenderPassInfo {
    let mut info = init_render_pass_info();
    for (color_info, color_data) in info.colors.iter_mut().zip(&data.colors) {
        let Some(att) = color_data.attachment.as_ref() else {
            continue;
        };
        color_info.texture = att.texture();
        color_info.load_action = color_data.load_action;
        color_info.store_action = color_data.store_action;
        color_info.level = color_data.level;
        color_info.slice = color_data.slice;
        color_info.depth_plane = color_data.depth_plane;
        color_info.clear_color = color_data.clear_color;
        color_info.resolve_texture = color_data
            .resolve_attachment
            .as_ref()
            .map_or(0, TextureViewRef::texture);
        color_info.resolve_level = color_data.resolve_level;
        color_info.resolve_slice = color_data.resolve_slice;
        color_info.resolve_depth_plane = color_data.resolve_depth_plane;
    }
    if let Some(att) = data.depth.attachment.as_ref() {
        info.depth.texture = att.texture();
        info.depth.load_action = data.depth.load_action;
        info.depth.store_action = data.depth.store_action;
        info.depth.level = data.depth.level;
        info.depth.slice = data.depth.slice;
        info.depth.depth_plane = data.depth.depth_plane;
        info.depth.clear_depth = data.depth.clear_depth;
    }
    if let Some(att) = data.stencil.attachment.as_ref() {
        info.stencil.texture = att.texture();
        info.stencil.load_action = data.stencil.load_action;
        info.stencil.store_action = data.stencil.store_action;
        info.stencil.level = data.stencil.level;
        info.stencil.slice = data.stencil.slice;
        info.stencil.depth_plane = data.stencil.depth_plane;
        info.stencil.clear_stencil = data.stencil.clear_stencil;
    }
    info.default_raster_sample_count = data.default_raster_sample_count;
    info.render_target_array_length = u8::try_from(data.render_target_array_length).unwrap_or(0);
    info.render_target_width = data.render_target_width;
    info.render_target_height = data.render_target_height;
    info.visibility_buffer = data.visibility_buffer;
    info.visibility_accumulate = u8::from(data.visibility_buffer != 0);
    let mut sample_out = 0usize;
    for s in &data.base.samples[..usize::from(data.base.num_samples)] {
        if s.buffer == 0 {
            continue;
        }
        info.sample_buffers[sample_out] = WMTRenderPassSampleBufferInfo {
            sample_buffer: s.buffer,
            end_of_fragment_sample_index: u64::from(s.index),
            start_of_vertex_sample_index: DONT_SAMPLE,
        };
        sample_out += 1;
    }
    info
}

#[cfg(not(windows))]
struct TimelineNotifyCtx {
    _tl: Arc<Obj>,
    generation: Generation,
    value: u64,
}

#[cfg(not(windows))]
extern "C" fn on_timeline_fire(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` was boxed via `Box::into_raw` in `register_timeline_notify` for this one-shot
    // callback.
    let boxed = unsafe { Box::from_raw(ctx.cast::<TimelineNotifyCtx>()) };
    boxed.generation.advance_shared(boxed.value);
}

#[cfg(not(windows))]
fn register_timeline_notify(tl: Arc<Obj>, target_t: u64, generation: Generation, value: u64) {
    let tl_handle = tl.handle();
    let ctx = Box::into_raw(Box::new(TimelineNotifyCtx {
        _tl: tl,
        generation,
        value,
    }))
    .cast::<c_void>();
    // SAFETY: `tl_handle` is a live `MTLSharedEvent` retained by `_tl` until `on_timeline_fire`
    // drops `ctx` once.
    unsafe {
        winemetal_sys::wmt_native_notify_shared_event(tl_handle, target_t, on_timeline_fire, ctx);
    }
}

fn sample_after(
    cmdbuf: u64,
    mtl_device: u64,
    order: &mut OrderState,
    sample_buffer: u64,
    index: u64,
    why: &LoneReason,
) -> u16 {
    crate::count!("#timestamps given their own encoder", 1);
    #[cfg(not(feature = "perf-build"))]
    if crate::stats::on() {
        static IDS: std::sync::LazyLock<[crate::stats::StatId; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    crate::stats::id("#lone timestamps (another counter buffer)"),
                    crate::stats::id("#lone timestamps (several waiting)"),
                    crate::stats::id("#lone timestamps (next encoder takes none)"),
                    crate::stats::id("#lone timestamps (end of call)"),
                ]
            });
        let idx = match why {
            LoneReason::CounterBuffer => 0,
            LoneReason::Several => 1,
            LoneReason::NoStart => 2,
            LoneReason::End => 3,
        };
        crate::stats::count_id(IDS[idx], 1);
    }
    #[cfg(feature = "perf-build")]
    let _ = why;
    let fill = order.scratch_fill(mtl_device);
    let mut attachment = WMTSampleBufferAttachmentInfo {
        sample_buffer,
        start_of_encoder_sample_index: DONT_SAMPLE,
        end_of_encoder_sample_index: index,
    };
    // SAFETY: `cmdbuf` is a live `MTLCommandBuffer` and `attachment` is valid on the stack.
    let blit = unsafe {
        MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(cmdbuf, &raw mut attachment, 1)
    };
    // SAFETY: `blit` is a valid `MTLBlitCommandEncoder`.
    let fence = unsafe { order.join_blit(blit) };
    // SAFETY: `blit` is valid and `fill` is live on the stack.
    unsafe {
        MTLBlitCommandEncoder_encodeCommands(blit, ptr::from_ref(&fill).cast::<WmtcmdBase>());
    }
    let update = WmtcmdBlitFenceOp {
        r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
        reserved: [0; 3],
        next: MemPtr::NULL,
        fence: order.fence_handles[usize::from(fence)],
    };
    // SAFETY: `blit` is valid and `update` is live on the stack.
    unsafe {
        MTLBlitCommandEncoder_encodeCommands(blit, ptr::from_ref(&update).cast::<WmtcmdBase>());
    }
    // SAFETY: `blit` is ended once.
    unsafe { MTLCommandEncoder_endEncoding(blit) };
    fence
}

fn flush_pending(
    cmdbuf: u64,
    mtl_device: u64,
    timestamps: &mut TimestampState,
    order: &mut OrderState,
    ring: Option<RingSampling<'_>>,
    why: &LoneReason,
) -> bool {
    let mut owed = false;
    match ring {
        None => {
            for s in &timestamps.pending_samples {
                if s.buffer != 0 {
                    let _ =
                        sample_after(cmdbuf, mtl_device, order, s.buffer, u64::from(s.index), why);
                }
            }
        }
        Some(mut r) => {
            let scatter_mark = r.pending_scatter.len();
            let ring_buf = r.samples;
            let (slot, newly_owed) = timestamps.point_pending(&mut r);
            owed = newly_owed;
            if slot != DONT_SAMPLE {
                let fence = sample_after(cmdbuf, mtl_device, order, ring_buf, slot, why);
                TimestampState::tag_scatter_fences(
                    r.pending_scatter,
                    &mut timestamps.sample_fences,
                    scatter_mark,
                    fence,
                );
            }
        }
    }
    timestamps.pending_samples.clear();
    owed
}

struct IndirectResolvePass {
    cmdbuf: u64,
    pass: u32,
    fence: u16,
    ring_handle: u64,
    start: u64,
    current: *mut RenderEncoderData,
    pre_tail: *mut WmtcmdBase,
}

fn encode_indirect_resolve(ctx: &IndirectResolvePass, order: &mut OrderState) {
    crate::count!("#indirect resolve passes", 1);
    let mut at = WMTSampleBufferAttachmentInfo {
        sample_buffer: if ctx.start == DONT_SAMPLE {
            0
        } else {
            ctx.ring_handle
        },
        start_of_encoder_sample_index: ctx.start,
        end_of_encoder_sample_index: DONT_SAMPLE,
    };
    let pre = if at.sample_buffer != 0 {
        // SAFETY: `ctx.cmdbuf` is live and `at` is valid.
        unsafe {
            MTLCommandBuffer_computeCommandEncoderWithSampleBuffers(
                ctx.cmdbuf,
                true,
                &raw mut at,
                1,
            )
        }
    } else {
        // SAFETY: `ctx.cmdbuf` is a live `MTLCommandBuffer`.
        unsafe { MTLCommandBuffer_computeCommandEncoder(ctx.cmdbuf, true) }
    };
    label_pass(pre, ctx.pass, "indirect resolve", None);
    // SAFETY: `ctx.current` heads a valid `RenderEncoderData`.
    let pre_head = unsafe { &raw mut (*ctx.current).pre_head }.cast::<WmtcmdBase>();
    // SAFETY: `pre` is a valid `MTLComputeCommandEncoder` and
    // `pre_head..ctx.pre_tail` is a valid command chain.
    unsafe {
        order.encode_compute(pre, ctx.fence, pre_head, ctx.pre_tail);
    }
    // SAFETY: `pre` is ended once.
    unsafe { MTLCommandEncoder_endEncoding(pre) };
}

struct EmptyPass<'a> {
    cmdbuf: u64,
    mtl_device: u64,
    current: &'a EncoderData,
    pass: u32,
    strict: bool,
}

fn encode_empty(
    ctx: &EmptyPass<'_>,
    commit: &mut QueueCommitState,
    ring: Option<RingSampling<'_>>,
    samples: &mut [WMTSampleBufferAttachmentInfo; 4],
    num_samples: u32,
) -> (bool, u16) {
    let owed = flush_pending(
        ctx.cmdbuf,
        ctx.mtl_device,
        &mut commit.timestamps,
        &mut commit.order,
        ring,
        &LoneReason::NoStart,
    );
    let took_start = num_samples > 0
        && samples[0].sample_buffer != 0
        && samples[0].start_of_encoder_sample_index != DONT_SAMPLE;
    let mut fill = commit.order.scratch_fill(ctx.mtl_device);
    let encoder = if num_samples > 0 {
        // SAFETY: `ctx.cmdbuf` is live and `samples` has `num_samples` valid entries.
        unsafe {
            MTLCommandBuffer_blitCommandEncoderWithSampleBuffers(
                ctx.cmdbuf,
                samples.as_mut_ptr(),
                u64::from(num_samples),
            )
        }
    } else {
        // SAFETY: `ctx.cmdbuf` is a live `MTLCommandBuffer`.
        unsafe { MTLCommandBuffer_blitCommandEncoder(ctx.cmdbuf) }
    };
    label_pass(encoder, ctx.pass, "empty", None);
    let fence = Queue::order_encoder(
        &mut commit.order,
        ctx.current,
        &[],
        ctx.strict,
        took_start,
        false,
    );
    let fill_ptr = ptr::from_mut(&mut fill).cast::<WmtcmdBase>();
    // SAFETY: `encoder` is valid and `fill` is a single-element command chain on the stack.
    unsafe { commit.order.encode_blit(encoder, fence, fill_ptr, fill_ptr) };
    // SAFETY: `encoder` is ended once.
    unsafe { MTLCommandEncoder_endEncoding(encoder) };
    (owed, fence)
}

struct StackLabel {
    buf: [u8; 64],
    len: usize,
}

impl StackLabel {
    const fn new() -> Self {
        Self {
            buf: [0; 64],
            len: 0,
        }
    }

    fn as_c_ptr(&mut self) -> *const c_char {
        let end = self.len.min(63);
        self.buf[end] = 0;
        self.buf.as_ptr().cast::<c_char>()
    }
}

impl core::fmt::Write for StackLabel {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let avail = 63usize.saturating_sub(self.len);
        let take = s.len().min(avail);
        self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

fn set_cstr_label(encoder: u64, label: &CStr) {
    // SAFETY: `label` is a valid NUL-terminated string.
    let ns_str = unsafe { NSString_string(label.as_ptr(), WMTUTF8_STRING_ENCODING) };
    // SAFETY: `encoder` is a live `MTLCommandEncoder` and `ns_str` is an autoreleased `NSString`.
    unsafe { MTLCommandEncoder_setLabel(encoder, ns_str) };
}

fn label_pass(encoder: u64, pass: u32, kind: &str, render: Option<&RenderEncoderData>) {
    if !crate::stats::on() {
        return;
    }
    let mut buf = StackLabel::new();
    let _ = write!(buf, "pass-{pass} {kind}");
    if let Some(r) = render {
        let mut colors = 0u32;
        let mut first = 0u64;
        for c in &r.colors {
            if let Some(att) = c.attachment.as_ref() {
                if colors == 0 {
                    first = att.texture();
                }
                colors += 1;
            }
        }
        if first == 0
            && let Some(att) = r.depth.attachment.as_ref()
        {
            first = att.texture();
        }
        let d_suffix = if r.depth.attachment.is_some() {
            "+d"
        } else {
            ""
        };
        let _ = write!(buf, " {colors}c{d_suffix}");
        if first != 0 {
            // SAFETY: `first` is a non-zero `MTLTexture` handle.
            let w = unsafe { MTLTexture_width(first) };
            // SAFETY: `first` is a non-zero `MTLTexture` handle.
            let h = unsafe { MTLTexture_height(first) };
            let _ = write!(buf, " {w}x{h}");
        }
    }
    // SAFETY: `buf.as_c_ptr()` returns a NUL-terminated buffer on the stack.
    let ns_str = unsafe { NSString_string(buf.as_c_ptr(), WMTUTF8_STRING_ENCODING) };
    // SAFETY: `encoder` is a live `MTLCommandEncoder`.
    unsafe { MTLCommandEncoder_setLabel(encoder, ns_str) };
}

fn cmdbuf_error_description(cmdbuf: u64) -> String {
    // SAFETY: `cmdbuf` is a live `MTLCommandBuffer`.
    let err = unsafe { MTLCommandBuffer_error(cmdbuf) };
    if err == 0 {
        return String::new();
    }
    // SAFETY: `err` is an autoreleased `NSError`.
    let desc = unsafe { NSObject_description(err) };
    if desc == 0 {
        return String::new();
    }
    // SAFETY: `desc` is an autoreleased `NSString`.
    let len = unsafe { NSString_lengthOfBytesUsingEncoding(desc, WMTUTF8_STRING_ENCODING) };
    let cap = usize::try_from(len).unwrap_or(0).saturating_add(1);
    let mut buf = vec![0u8; cap];
    // SAFETY: `buf` has capacity `cap` and `desc` is a live `NSString`.
    let ok = unsafe {
        NSString_getCString(
            desc,
            buf.as_mut_ptr().cast::<c_char>(),
            cap as u64,
            WMTUTF8_STRING_ENCODING,
        )
    };
    if ok == 0 {
        return String::new();
    }
    if let Some(nul) = buf.iter().position(|&b| b == 0) {
        buf.truncate(nul);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn release_semaphore(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    #[cfg(windows)]
    {
        // SAFETY: `handle` is a Win32 semaphore handle supplied by the swap chain.
        unsafe { ReleaseSemaphore(handle, 1, ptr::null_mut()) };
    }
    #[cfg(not(windows))]
    {
        // SAFETY: `handle` is a native semaphore handle supplied by the swap chain.
        unsafe { winemetal_sys::wmt_native_release_semaphore(handle, 1, ptr::null_mut()) };
    }
}

#[cfg(windows)]
fn boost_thread_priority() {
    const CURRENT_THREAD: *mut c_void = (-2_isize) as *mut c_void;
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
    // SAFETY: `CURRENT_THREAD` is the Win32 pseudo-handle for the calling thread.
    unsafe { SetThreadPriority(CURRENT_THREAD, THREAD_PRIORITY_TIME_CRITICAL) };
}

#[cfg(target_os = "macos")]
fn boost_thread_priority() {
    // SAFETY: `QOS_CLASS_USER_INTERACTIVE` with relative priority `0` is valid for the calling
    // thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
const fn boost_thread_priority() {}

fn wait_until_finished(handle: JoinHandle<()>) {
    while !handle.is_finished() {
        thread::sleep(Duration::from_millis(1));
    }
    fence(Ordering::Acquire);
    drop(handle);
}

fn timestamp_frequency(device: &Device) -> u64 {
    *device.timestamp_frequency.get_or_init(|| {
        let Some(mtl) = device.mtl.as_ref() else {
            return 1;
        };
        let mut cpu0 = 0u64;
        let mut gpu0 = 0u64;
        let mut cpu1 = 0u64;
        let mut gpu1 = 0u64;
        let (q0, qf) = qpc::now();
        // SAFETY: `mtl` is a live `MTLDevice` and `cpu0`/`gpu0` are valid stack pointers.
        unsafe { MTLDevice_sampleTimestamps(mtl.handle(), &raw mut cpu0, &raw mut gpu0) };
        thread::sleep(Duration::from_millis(10));
        let (q1, _) = qpc::now();
        // SAFETY: `mtl` is a live `MTLDevice` and `cpu1`/`gpu1` are valid stack pointers.
        unsafe { MTLDevice_sampleTimestamps(mtl.handle(), &raw mut cpu1, &raw mut gpu1) };
        if gpu1 <= gpu0 || q1 <= q0 || qf <= 0 {
            return 1;
        }
        let ticks = u128::from(gpu1 - gpu0);
        let freq = u128::try_from(qf).unwrap_or(1);
        let elapsed = u128::try_from(q1 - q0).unwrap_or(1);
        let est = (ticks * freq + elapsed / 2) / elapsed;
        u64::try_from(est).unwrap_or(1).max(1)
    })
}

/// Casts a non-null `ID3D12CommandQueue` pointer if its vtable matches [`Queue`].
///
/// # Safety
///
/// If non-null, `raw` must point to a readable COM object pointer.
#[must_use]
pub unsafe fn cast_queue<'a>(raw: *mut c_void) -> Option<&'a Queue> {
    // SAFETY: forwarded from caller.
    unsafe { com::cast_com::<Queue, ID3D12CommandQueueVtbl>(raw, &QUEUE_VTBL) }
}

/// `ID3D12CommandQueue::QueryInterface` (`d3d12_command_queue.cpp:1549`).
///
/// # Safety
///
/// `this`, `riid`, and `ppv_object` are caller-supplied COM pointers.
unsafe fn query_interface(
    this: *mut c_void,
    riid: *const c_void,
    ppv_object: *mut *mut c_void,
) -> Hresult {
    crate::scope!("queue.QueryInterface");
    let queue_ptr = this.cast::<Queue>();
    // SAFETY: `Queue::FACTORY_OFFSET` is `offset_of!(Queue, swapchain_factory_vtbl)`.
    let factory = unsafe { com::to_companion(queue_ptr, Queue::FACTORY_OFFSET) };
    let qi = com::Qi {
        null_riid: E_INVALIDARG,
        silent: &[
            IID_ID3D10_DEVICE,
            IID_ID3D10_DEVICE1,
            IID_ID3D11_DEVICE,
            IID_ID3D11_DEVICE1,
            IID_ID3D11_DEVICE2,
            IID_ID3D11_DEVICE3,
            IID_ID3D11_DEVICE4,
            IID_ID3D11_DEVICE5,
            IID_D3D12_COMMAND_QUEUE_DOWNLEVEL,
        ],
        log: &crate::LOG,
        miss: com::QiMiss::Once {
            object: &IID_ID3D12_COMMAND_QUEUE,
            name: "D3D12CommandQueue",
        },
    };
    let add_ref = || {
        // SAFETY: `queue_ptr` is a live `Queue`.
        unsafe { com::add_ref_com(queue_ptr) };
    };
    // SAFETY: the application's `riid` and `ppv_object`, null or valid; `this` is a live `Queue`.
    unsafe {
        com::qi_table(
            riid,
            ppv_object,
            &[
                (
                    &[
                        IID_IUNKNOWN,
                        IID_ID3D12_OBJECT,
                        IID_ID3D12_DEVICE_CHILD,
                        IID_ID3D12_PAGEABLE,
                        IID_ID3D12_COMMAND_QUEUE,
                    ],
                    this,
                ),
                (&[IID_IMTL_SWAP_CHAIN_FACTORY], factory),
            ],
            add_ref,
            &qi,
        )
    }
}

/// Primary `ID3D12CommandQueue` vtable for [`Queue`].
impl HasPrivateData for Queue {
    unsafe fn private_data<'a>(this: *mut c_void) -> &'a PrivateData {
        // SAFETY: `this` is a live `Queue`.
        &unsafe { &*this.cast::<Self>() }.private_data
    }
}

pub static QUEUE_VTBL: ID3D12CommandQueueVtbl = ID3D12CommandQueueVtbl {
    query_interface: slot!(
        (this: *mut c_void, riid: *const c_void, ppv_object: *mut *mut c_void) -> Hresult => {
            // SAFETY: caller forwards COM slot arguments.
            unsafe { query_interface(this, riid, ppv_object) }
        }
    ),
    add_ref: slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `Queue` COM pointer.
        unsafe { com::add_ref_com(this.cast::<Queue>()) }
    }),
    release: slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `Queue` COM pointer.
        unsafe { com::release_com(this.cast::<Queue>()) }
    }),
    get_private_data: private_data::get_private_data::<Queue>,
    set_private_data: private_data::set_private_data::<Queue>,
    set_private_data_interface: private_data::set_private_data_interface::<Queue>,
    set_name: private_data::set_name::<Queue>,
    get_device: slot!(
        (this: *mut c_void, riid: *const c_void, out_device: *mut *mut c_void) -> Hresult => {
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            let dev_ptr = queue.device.cast::<c_void>();
            if dev_ptr.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `dev_ptr` is a live `Device` whose vtable starts with `IUnknownVtbl`.
            let unk = unsafe { com::vtbl::<IUnknownVtbl>(dev_ptr) };
            // SAFETY: `dev_ptr` is live and `riid`/`out_device` are forwarded from caller.
            unsafe { (unk.query_interface)(dev_ptr, riid, out_device) }
        }
    ),
    update_tile_mappings: slot!(
        "queue.UpdateTileMappings",
        (
            _this: *mut c_void,
            _resource: *mut c_void,
            _region_count: u32,
            _region_start_coordinates: *const c_void,
            _region_sizes: *const c_void,
            _heap: *mut c_void,
            _range_count: u32,
            _range_flags: *const u32,
            _heap_range_offsets: *const u32,
            _range_tile_counts: *const u32,
            _flags: u32
        ) => {
            let (): () = crate::not_implemented!("ID3D12CommandQueue::UpdateTileMappings");
        }
    ),
    copy_tile_mappings: slot!(
        "queue.CopyTileMappings",
        (
            _this: *mut c_void,
            _dst_resource: *mut c_void,
            _dst_region_start_coordinate: *const c_void,
            _src_resource: *mut c_void,
            _src_region_start_coordinate: *const c_void,
            _region_size: *const c_void,
            _flags: u32
        ) => {
            let (): () = crate::not_implemented!("ID3D12CommandQueue::CopyTileMappings");
        }
    ),
    execute_command_lists: slot!(
        (this: *mut c_void, count: u32, command_lists: *const *mut c_void) => {
            if count == 0 || command_lists.is_null() {
                return;
            }
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            let n = count as usize;
            if n <= 64 {
                // SAFETY: `command_lists` points to at least 1 pointer (`count > 0`).
                let first_raw = unsafe { *command_lists };
                // SAFETY: `first_raw` is a caller-supplied command-list pointer.
                let first_opt = unsafe { list::cast_list(first_raw) };
                if let Some(first) = first_opt {
                    let mut stack_lists = [first; 64];
                    let mut valid_len = 0usize;
                    for idx in 0..n {
                        // SAFETY: `idx < n` is within `command_lists`.
                        let elem_ptr = unsafe { command_lists.add(idx) };
                        // SAFETY: `elem_ptr` is readable.
                        let raw = unsafe { *elem_ptr };
                        // SAFETY: `raw` is a caller-supplied command-list pointer.
                        if let Some(l) = unsafe { list::cast_list(raw) } {
                            stack_lists[valid_len] = l;
                            valid_len += 1;
                        }
                    }
                    queue.execute(&stack_lists[..valid_len]);
                    return;
                }
            }
            let mut heap_lists = Vec::with_capacity(n);
            for idx in 0..n {
                // SAFETY: `idx < n` is within `command_lists`.
                let elem_ptr = unsafe { command_lists.add(idx) };
                // SAFETY: `elem_ptr` is readable.
                let raw = unsafe { *elem_ptr };
                // SAFETY: `raw` is a caller-supplied command-list pointer.
                if let Some(l) = unsafe { list::cast_list(raw) } {
                    heap_lists.push(l);
                }
            }
            if !heap_lists.is_empty() {
                queue.execute(&heap_lists);
            }
        }
    ),
    set_marker: slot!(
        "queue.SetMarker",
        (_this: *mut c_void, _metadata: u32, _data: *const c_void, _size: u32) => {}
    ),
    begin_event: slot!(
        "queue.BeginEvent",
        (_this: *mut c_void, _metadata: u32, _data: *const c_void, _size: u32) => {}
    ),
    end_event: slot!("queue.EndEvent", (_this: *mut c_void) => {}),
    signal: slot!(
        (this: *mut c_void, fence_ptr: *mut c_void, value: u64) -> Hresult => {
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            // SAFETY: `fence_ptr` is a caller-supplied `ID3D12Fence` pointer.
            let Some(fence_obj) = (unsafe { fence::cast_fence(fence_ptr) }) else {
                return E_INVALIDARG;
            };
            queue.signal(fence_obj, value)
        }
    ),
    wait: slot!(
        (this: *mut c_void, fence_ptr: *mut c_void, value: u64) -> Hresult => {
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            // SAFETY: `fence_ptr` is a caller-supplied `ID3D12Fence` pointer.
            let Some(fence_obj) = (unsafe { fence::cast_fence(fence_ptr) }) else {
                return E_INVALIDARG;
            };
            queue.wait(fence_obj, value)
        }
    ),
    get_timestamp_frequency: slot!(
        "queue.GetTimestampFrequency",
        (this: *mut c_void, frequency: *mut u64) -> Hresult => {
            if frequency.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            if queue.device.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `queue.device` is live for the lifetime of `queue`.
            let freq = timestamp_frequency(unsafe { &*queue.device });
            // SAFETY: `frequency` is non-null and writable.
            unsafe { frequency.write_unaligned(freq) };
            S_OK
        }
    ),
    get_clock_calibration: slot!(
        "queue.GetClockCalibration",
        (this: *mut c_void, gpu_timestamp: *mut u64, cpu_timestamp: *mut u64) -> Hresult => {
            // SAFETY: `this` is a live `Queue` COM pointer.
            let queue = unsafe { &*this.cast::<Queue>() };
            let mtl_dev = queue.mtl_device_handle();
            let mut cpu = 0u64;
            let mut gpu = 0u64;
            let (before, _) = qpc::now();
            if mtl_dev != 0 {
                // SAFETY: `mtl_dev` is a live `MTLDevice` and `cpu`/`gpu` are stack locals.
                unsafe { MTLDevice_sampleTimestamps(mtl_dev, &raw mut cpu, &raw mut gpu) };
            }
            let (after, _) = qpc::now();
            if !gpu_timestamp.is_null() {
                // SAFETY: `gpu_timestamp` is non-null and writable.
                unsafe { gpu_timestamp.write_unaligned(gpu) };
            }
            if !cpu_timestamp.is_null() {
                let mid = (before + (after - before) / 2).cast_unsigned();
                // SAFETY: `cpu_timestamp` is non-null and writable.
                unsafe { cpu_timestamp.write_unaligned(mid) };
            }
            S_OK
        }
    ),
    get_desc: slot!(
        "queue.GetDesc",
        (this: *mut c_void, ret: *mut c_void) -> *mut c_void => {
            if !ret.is_null() {
                // SAFETY: `this` is a live `Queue` COM pointer.
                let queue = unsafe { &*this.cast::<Queue>() };
                // SAFETY: `ret` points to a caller-supplied `CommandQueueDesc` return slot.
                unsafe { ret.cast::<CommandQueueDesc>().write_unaligned(queue.desc.clone()) };
            }
            ret
        }
    ),
};

/// Companion `IMTLSwapChainFactory` vtable for [`Queue`], seated at [`Queue::FACTORY_OFFSET`].
pub static SWAPCHAIN_FACTORY_VTBL: IMTLSwapChainFactoryVtbl = IMTLSwapChainFactoryVtbl {
    unknown: IUnknownVtbl {
        query_interface: slot!(
            (this: *mut c_void, riid: *const c_void, object: *mut *mut c_void) -> Hresult => {
                // SAFETY: `this` is at `Queue::FACTORY_OFFSET` inside a live `Queue`.
                let base = unsafe { com::from_companion::<Queue>(this, Queue::FACTORY_OFFSET) };
                // SAFETY: `base` is a live `Queue`.
                unsafe { query_interface(base.cast::<c_void>(), riid, object) }
            }
        ),
        add_ref: slot!((this: *mut c_void) -> u32 => {
            // SAFETY: `this` is at `Queue::FACTORY_OFFSET` inside a live `Queue`.
            unsafe { com::companion_add_ref::<Queue, { Queue::FACTORY_OFFSET }>(this) }
        }),
        release: slot!((this: *mut c_void) -> u32 => {
            // SAFETY: `this` is at `Queue::FACTORY_OFFSET` inside a live `Queue`.
            unsafe { com::companion_release::<Queue, { Queue::FACTORY_OFFSET }>(this) }
        }),
    },
    create_swap_chain: slot!(
        "queue.CreateSwapChain",
        (
            this: *mut c_void,
            factory: *mut c_void,
            hwnd: Hwnd,
            desc: *const SwapChainDesc1,
            fullscreen_desc: *const SwapChainFullscreenDesc,
            out: *mut *mut c_void
        ) -> Hresult => {
            // SAFETY: `this` is at `Queue::FACTORY_OFFSET` inside a live `Queue`.
            let queue_ptr = unsafe { com::from_companion::<Queue>(this, Queue::FACTORY_OFFSET) };
            // SAFETY: `queue_ptr` is a live `Queue`.
            let queue = unsafe { &*queue_ptr };
            if queue.device.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `queue.device` is live for the lifetime of `queue`.
            let device = unsafe { &*queue.device };
            // SAFETY: caller forwards COM slot arguments.
            unsafe {
                swapchain::create(
                    factory,
                    device,
                    queue,
                    hwnd,
                    desc.cast::<c_void>(),
                    fullscreen_desc.cast::<c_void>(),
                    out,
                )
            }
        }
    ),
};

/// `ID3D12Device::CreateCommandQueue` (`d3d12_device.cpp:477`).
///
/// # Safety
///
/// `this`, `desc`, `riid`, and `queue` are caller-supplied COM pointers.
pub unsafe fn create_command_queue(
    this: *mut c_void,
    desc: *const c_void,
    riid: *const c_void,
    queue: *mut *mut c_void,
) -> Hresult {
    crate::scope!("device.CreateCommandQueue");
    // SAFETY: `queue` is null or a writable out-pointer.
    unsafe { com::init_out_ptr(queue) };
    if this.is_null() || desc.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    let dev_ptr = this.cast::<Device>();
    // SAFETY: `dev_ptr` is a live `Device` pointer supplied by the COM slot.
    let dev = unsafe { &*dev_ptr };
    // SAFETY: `desc` is non-null and points to a `CommandQueueDesc`.
    let raw_desc = unsafe { desc.cast::<CommandQueueDesc>().read_unaligned() };
    let normalized_desc = CommandQueueDesc {
        node_mask: 1,
        ..raw_desc
    };

    let env_slots = std::env::var("DXMT_D3D12_CMDBUF_SLOTS").ok();
    let cmdbuf_slots = slots_from_env(env_slots.as_deref());

    let Some(mtl_dev) = dev.mtl.as_ref() else {
        return E_FAIL;
    };
    // SAFETY: `mtl_dev` is a live `MTLDevice`.
    let raw_mtl_queue =
        unsafe { MTLDevice_newCommandQueue(mtl_dev.handle(), u64::from(cmdbuf_slots)) };
    // SAFETY: `newCommandQueue` returns a +1 `MTLCommandQueue` handle or 0.
    let Some(mtl_queue) = (unsafe { Obj::adopt(raw_mtl_queue) }) else {
        return E_FAIL;
    };
    if let Some(res_set) = dev.residency.set.as_ref() {
        // SAFETY: `mtl_queue` and `res_set` are live Metal objects.
        unsafe { MTLCommandQueue_addResidencySet(mtl_queue.handle(), res_set.handle()) };
    }

    let overlap_env = std::env::var("DXMT_D3D12_OVERLAP").ok();
    let serial_env = std::env::var("DXMT_D3D12_SERIAL").ok();
    let serial = serial_from_env(overlap_env.as_deref(), serial_env.as_deref());
    let mut commit_state = QueueCommitState::new(serial);
    let active_fences = if commit_state.order.order_precise {
        FENCE_COUNT
    } else {
        LEGACY_FENCE_COUNT
    };
    let mut fences: [Option<Obj>; FENCE_COUNT] = core::array::from_fn(|_| None);
    let mut fence_handles = [0u64; FENCE_COUNT];
    for i in 0..active_fences {
        // SAFETY: `mtl_dev` is a live `MTLDevice`.
        let raw_fence = unsafe { MTLDevice_newFence(mtl_dev.handle()) };
        // SAFETY: `newFence` returns a +1 `MTLFence` handle or 0.
        let fence_obj = unsafe { Obj::adopt(raw_fence) };
        fence_handles[i] = fence_obj.as_ref().map_or(0, Obj::handle);
        fences[i] = fence_obj;
    }
    commit_state.order.fence_handles = fence_handles;

    let pool = InflightPool::new(dev_ptr, cmdbuf_slots);
    let pool_for_thread = Arc::clone(&pool);
    let wait_thread = com::spawn_thread("dxmt-cmdbuf-waiting-thread", move || {
        pool_for_thread.waiting_thread_loop();
    });

    // SAFETY: `dev_ptr` is a live `Device`; `Queue` holds one public reference while alive.
    unsafe { com::add_ref_com(dev_ptr) };

    let signal_timeline = cfg!(not(windows)) && settings().enabled(Flags::SIGNAL_TIMELINE);
    let timeline = if signal_timeline {
        // SAFETY: `mtl_dev` is a live `MTLDevice`.
        let raw_timeline = unsafe { MTLDevice_newSharedEvent(mtl_dev.handle()) };
        // SAFETY: `newSharedEvent` returns a +1 `MTLSharedEvent` handle or 0.
        unsafe { Obj::adopt(raw_timeline) }.map(Arc::new)
    } else {
        None
    };

    let boxed = Box::new(Queue {
        vtbl: &QUEUE_VTBL,
        swapchain_factory_vtbl: &SWAPCHAIN_FACTORY_VTBL,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: dev_ptr,
        mtl_queue: Some(mtl_queue),
        timeline,
        frame_gen: Mutex::new(FrameGen::new()),
        desc: normalized_desc,
        holds_device_ref: true,
        fences,
        pool,
        commit: Mutex::new(commit_state),
        wait_thread: Some(wait_thread),
        queue_index: dump::next_queue_index(),
        signal_timeline,
        flush_handle: QueueFlushHandle::new(),
    });
    let raw_queue = Box::into_raw(boxed);
    // SAFETY: `raw_queue` is a freshly allocated `Queue` and `riid`/`queue` are caller pointers.
    let hr = unsafe { query_interface(raw_queue.cast::<c_void>(), riid, queue) };
    if hr < 0 {
        // SAFETY: `query_interface` did not hand out a reference, so we reclaim `raw_queue`.
        unsafe { drop(Box::from_raw(raw_queue)) };
    }
    hr
}

/// `ID3D12Device9::CreateCommandQueue1` (`d3d12_device.cpp:1833`).
///
/// # Safety
///
/// `this`, `desc`, `creator_id`, `riid`, and `queue` are caller-supplied COM pointers.
pub unsafe fn create_command_queue1(
    this: *mut c_void,
    desc: *const c_void,
    _creator_id: *const c_void,
    riid: *const c_void,
    queue: *mut *mut c_void,
) -> Hresult {
    crate::scope!("device.CreateCommandQueue1");
    // SAFETY: forwarded from caller.
    unsafe { create_command_queue(this, desc, riid, queue) }
}

#[cfg(test)]
mod tests;
