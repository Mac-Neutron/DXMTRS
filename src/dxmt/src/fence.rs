//! CPU/GPU synchronization fences and the shared-event listener (`dxmt_fence.*`).
//!
//! A [`Fence`] pairs a `MTLSharedEvent` (CPU-visible and shareable across queues) with a
//! `MTLEvent` (GPU-only). Because `MTLSharedEvent` values only increase while a D3D12 fence can be
//! reset to a lower value, [`Fence::ask`] opens a new [`Generation`] whenever a signal requests a
//! value below the current shared event's signaled value. [`EventListener`] runs winemetal's
//! listener thread and registers Win32 events for single- and multi-fence completion.

use core::{
    ffi::c_void,
    ops::Deref,
    sync::atomic::{AtomicU32, AtomicU64, Ordering, fence},
};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::Duration,
};

use dxmt_util::sync::lock;
#[cfg(not(test))]
use winemetal_sys::Pool;
use winemetal_sys::{
    MTLCommandBuffer_commit, MTLCommandBuffer_encodeSignalEvent, MTLCommandQueue_commandBuffer,
    MTLDevice_newEvent, MTLDevice_newSharedEvent, MTLSharedEvent_setWin32EventAtValue,
    MTLSharedEvent_setWin32EventAtValues, MTLSharedEvent_signalValue, MTLSharedEvent_signaledValue,
    MTLSharedEvent_waitUntilSignaledValue, Obj, SharedEventListener_create,
    SharedEventListener_destroy, SharedEventListener_start,
};

use crate::settings::{Flags, settings};

/// A Win32 `HANDLE` passed to winemetal's shared-event notifications.
pub type Handle = *mut c_void;

/// The listener thread's 15-character name.
const LISTENER_THREAD: &str = "dxmt-event-list";

/// Stack reservation of the listener thread, matching `dxmt::thread`.
const STACK: usize = 0x10_0000;

fn retain(object: &Obj) -> Obj {
    // SAFETY: `object` is a live Objective-C object.
    unsafe { Obj::retain(object.handle()) }.expect("a live object's handle is non-zero")
}

#[derive(Default)]
struct TimelineAliasState {
    entries: Vec<(u64, Arc<Obj>, u64, bool, bool)>,
}

/// Shared inner state of one [`Fence`] generation (`DXMTFence::Generation`).
pub struct GenerationInner {
    pub shared: Obj,
    pub gpu_shared: Obj,
    pub gpu: Obj,
    signal_lock: Mutex<u64>,
    gpu_signal_lock: Mutex<u64>,
    gpu_shared_target: AtomicU64,
    timeline_aliases: Mutex<TimelineAliasState>,
}

/// One generation of a [`Fence`]: its `MTLSharedEvent` and `MTLEvent` (`DXMTFence::Generation`).
#[derive(Clone)]
pub struct Generation(Arc<GenerationInner>);

impl Deref for Generation {
    type Target = GenerationInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Generation {
    fn new(device: &Obj) -> Self {
        // SAFETY: `device` is a live `MTLDevice`.
        let shared = unsafe { MTLDevice_newSharedEvent(device.handle()) };
        // SAFETY: `newSharedEvent` returns a +1 object handle.
        let shared = unsafe { Obj::adopt(shared) }.expect("MTLDevice_newSharedEvent returned nil");
        // SAFETY: `device` is a live `MTLDevice`.
        let gpu_shared = unsafe { MTLDevice_newSharedEvent(device.handle()) };
        // SAFETY: `newSharedEvent` returns a +1 object handle.
        let gpu_shared =
            unsafe { Obj::adopt(gpu_shared) }.expect("MTLDevice_newSharedEvent returned nil");
        // SAFETY: `device` is a live `MTLDevice`.
        let gpu = unsafe { MTLDevice_newEvent(device.handle()) };
        // SAFETY: `newEvent` returns a +1 object handle.
        let gpu = unsafe { Obj::adopt(gpu) }.expect("MTLDevice_newEvent returned nil");
        Self(Arc::new(GenerationInner {
            shared,
            gpu_shared,
            gpu,
            signal_lock: Mutex::new(0),
            gpu_signal_lock: Mutex::new(0),
            gpu_shared_target: AtomicU64::new(0),
            timeline_aliases: Mutex::new(TimelineAliasState::default()),
        }))
    }

    /// Monotonically advances only CPU-visible `self.shared` to at least `value`.
    ///
    /// Also prunes any timeline aliases whose fence value is now satisfied (`<= value`).
    pub fn advance_cpu_shared(&self, value: u64) {
        let mut guard = lock(&self.signal_lock);
        // SAFETY: `self.shared` is a live `MTLSharedEvent`.
        let current = (*guard).max(unsafe { MTLSharedEvent_signaledValue(self.shared.handle()) });
        if value <= current {
            *guard = current;
            return;
        }
        *guard = value;
        // SAFETY: `self.shared` is a live `MTLSharedEvent`; keep `signal_lock` held across
        // `signalValue` so monotonically increasing calls cannot reach Metal out of order.
        unsafe { MTLSharedEvent_signalValue(self.shared.handle(), value) };
        drop(guard);
        let mut aliases = lock(&self.timeline_aliases);
        aliases
            .entries
            .retain(|(alias_val, _, _, _, _)| *alias_val > value);
    }

    /// Monotonically advances `self.gpu_shared` to at least `value` under `gpu_signal_lock`.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "hold gpu_signal_lock across MTLSharedEvent_signalValue to preserve monotonic ordering"
    )]
    pub fn advance_gpu_shared(&self, value: u64) {
        self.gpu_shared_target.fetch_max(value, Ordering::AcqRel);
        let mut guard = lock(&self.gpu_signal_lock);
        // SAFETY: `self.gpu_shared` is a live `MTLSharedEvent`.
        let current =
            (*guard).max(unsafe { MTLSharedEvent_signaledValue(self.gpu_shared.handle()) });
        if value <= current {
            *guard = current;
            return;
        }
        *guard = value;
        // SAFETY: `self.gpu_shared` is a live `MTLSharedEvent`; keep `gpu_signal_lock` held across
        // `signalValue` so monotonically increasing calls cannot reach Metal out of order.
        unsafe { MTLSharedEvent_signalValue(self.gpu_shared.handle(), value) };
    }

    /// Monotonically advances both `self.shared` and `self.gpu_shared` to at least `value`.
    pub fn advance_shared(&self, value: u64) {
        self.advance_cpu_shared(value);
        self.advance_gpu_shared(value);
    }

    /// Records that a GPU command buffer has encoded a signal of `value` on `self.gpu_shared`.
    pub fn record_gpu_shared_signal(&self, value: u64) {
        self.gpu_shared_target.fetch_max(value, Ordering::AcqRel);
    }

    /// Returns whether `self.gpu_shared` has already been signaled or queued to `>= value`.
    #[must_use]
    pub fn has_gpu_shared_signal(&self, value: u64) -> bool {
        if self.gpu_shared_target.load(Ordering::Acquire) >= value {
            return true;
        }
        // SAFETY: `self.gpu_shared` is a live `MTLSharedEvent`.
        unsafe { MTLSharedEvent_signaledValue(self.gpu_shared.handle()) >= value }
    }

    /// Records a queue-timeline alias `(fence_val -> (tl, target_t, gpu_safe, cpu_deferred))`.
    pub fn record_timeline_alias(
        &self,
        fence_val: u64,
        timeline: Arc<Obj>,
        target_t: u64,
        gpu_safe: bool,
        cpu_deferred: bool,
    ) {
        let mut aliases = lock(&self.timeline_aliases);
        // SAFETY: `self.shared` is a live `MTLSharedEvent`.
        let shared_val = unsafe { MTLSharedEvent_signaledValue(self.shared.handle()) };
        aliases
            .entries
            .retain(|(alias_val, _, _, _, _)| *alias_val > shared_val);
        aliases
            .entries
            .push((fence_val, timeline, target_t, gpu_safe, cpu_deferred));
    }

    /// Looks up a single-queue timeline alias covering `wait_val`, or `None` if unsafe/absent.
    ///
    /// Returns `None` when two or more distinct queue timelines have pending signals on this
    /// generation (single-signaler guard), forcing the caller to wait on `self.shared` instead.
    #[must_use]
    pub fn lookup_timeline_alias(&self, wait_val: u64) -> Option<(Arc<Obj>, u64, bool, bool)> {
        let mut aliases = lock(&self.timeline_aliases);
        if let Some((_, tl, t, gpu_safe, cpu_deferred)) =
            aliases.entries.iter().find(|(alias_val, tl, t, _, _)| {
                // SAFETY: `tl` is a live `MTLSharedEvent`.
                *alias_val >= wait_val && unsafe { MTLSharedEvent_signaledValue(tl.handle()) >= *t }
            })
        {
            return Some((Arc::clone(tl), *t, *gpu_safe, *cpu_deferred));
        }
        // SAFETY: `self.shared` is a live `MTLSharedEvent`.
        let shared_val = unsafe { MTLSharedEvent_signaledValue(self.shared.handle()) };
        aliases
            .entries
            .retain(|(alias_val, _, _, _, _)| *alias_val > shared_val);
        let first_tl = aliases.entries.first()?.1.handle();
        if aliases
            .entries
            .iter()
            .any(|(_, tl, _, _, _)| tl.handle() != first_tl)
        {
            return None;
        }
        aliases
            .entries
            .iter()
            .filter(|(alias_val, _, _, _, _)| *alias_val >= wait_val)
            .min_by_key(|(alias_val, _, _, _, _)| *alias_val)
            .map(|(_, tl, t, gpu_safe, cpu_deferred)| {
                (Arc::clone(tl), *t, *gpu_safe, *cpu_deferred)
            })
    }
}

/// A CPU/GPU fence (`DXMTFence`).
pub struct Fence {
    device: Obj,
    helper_queue: Obj,
    generation: Mutex<Generation>,
    asked: AtomicU64,
    cpu_pending: AtomicU32,
}

impl Fence {
    /// Creates a fence on `device` whose CPU signals forward to GPU events via `helper_queue`.
    #[must_use]
    pub fn new(device: &Obj, helper_queue: &Obj) -> Arc<Self> {
        let generation = Generation::new(device);
        Arc::new(Self {
            device: retain(device),
            helper_queue: retain(helper_queue),
            generation: Mutex::new(generation),
            asked: AtomicU64::new(0),
            cpu_pending: AtomicU32::new(0),
        })
    }

    /// Returns the fence's current `(shared, gpu)` event generation.
    #[must_use]
    pub fn current(&self) -> Generation {
        self.lock().clone()
    }

    /// Records an in-flight CPU-deferred signal on this fence before publishing `asked`.
    pub fn add_cpu_pending(&self) {
        self.cpu_pending.fetch_add(1, Ordering::Release);
    }

    /// Marks one CPU-deferred signal on this fence completed after signaling `shared`.
    pub fn finish_cpu_pending(&self) {
        self.cpu_pending.fetch_sub(1, Ordering::Release);
    }

    /// Returns the number of unresolved CPU-deferred signals on this fence.
    #[must_use]
    pub fn cpu_pending(&self) -> u32 {
        self.cpu_pending.load(Ordering::Acquire)
    }

    /// Returns the highest fence value requested on this fence so far.
    #[must_use]
    pub fn asked_value(&self) -> u64 {
        self.asked.load(Ordering::Acquire)
    }

    /// Returns a generation suitable for signaling `value`.
    ///
    /// Starts a new generation when `value` is strictly below the current shared event's signaled
    /// value, since `MTLSharedEvent` values are monotonic while D3D12 fences can be reset lower.
    #[must_use]
    pub fn ask(&self, value: u64) -> Generation {
        let mut generation = self.lock();
        // SAFETY: `generation.shared` is a live `MTLSharedEvent`.
        let signaled = unsafe { MTLSharedEvent_signaledValue(generation.shared.handle()) };
        if value < signaled {
            *generation = Generation::new(&self.device);
        }
        self.asked.store(value, Ordering::Release);
        generation.clone()
    }

    /// Returns the current generation's `MTLSharedEvent`.
    #[must_use]
    pub fn shared_event(&self) -> Obj {
        retain(&self.lock().shared)
    }

    /// Returns the current generation's signaled value.
    #[must_use]
    pub fn completed_value(&self) -> u64 {
        let shared = self.shared_event();
        // SAFETY: `shared` is a live `MTLSharedEvent`.
        unsafe { MTLSharedEvent_signaledValue(shared.handle()) }
    }

    /// Signals `value` on the CPU and, when `value` is non-zero and `SIGNAL_TIMELINE` is off,
    ///
    /// forwards it to the GPU event.
    pub fn signal(&self, value: u64) {
        let generation = self.ask(value);
        generation.advance_shared(value);
        if value != 0 && !settings().enabled(Flags::SIGNAL_TIMELINE) {
            self.forward(&generation, value);
        }
    }

    /// Encodes a signal of `value` on `generation.gpu` into a command buffer on the helper queue.
    pub fn forward(&self, generation: &Generation, value: u64) {
        // In unit tests `crate::fakes` owns `NSAutoreleasePool_alloc_init`; `#[cfg(not(test))]`
        // keeps `fence::tests` object-call logs uncluttered.
        #[cfg(not(test))]
        let _pool = Pool::new();
        // SAFETY: `self.helper_queue` is a live `MTLCommandQueue`.
        let cmdbuf = unsafe { MTLCommandQueue_commandBuffer(self.helper_queue.handle()) };
        // SAFETY: `cmdbuf` is the command buffer just obtained and `generation.gpu` is a live
        // `MTLEvent`.
        unsafe { MTLCommandBuffer_encodeSignalEvent(cmdbuf, generation.gpu.handle(), value) };
        // SAFETY: `cmdbuf` is the command buffer just encoded into.
        unsafe { MTLCommandBuffer_commit(cmdbuf) };
    }

    /// Blocks until the current shared event reaches `value` or `timeout` milliseconds elapse.
    #[must_use]
    pub fn wait(&self, value: u64, timeout: u64) -> bool {
        let shared = self.shared_event();
        // SAFETY: `shared` is a live `MTLSharedEvent`.
        unsafe { MTLSharedEvent_waitUntilSignaledValue(shared.handle(), value, timeout) }
    }

    fn lock(&self) -> MutexGuard<'_, Generation> {
        lock(&self.generation)
    }
}

/// Winemetal's shared-event listener and its dispatch thread (`EventListener` in `dxmt_fence.hpp`).
pub struct EventListener {
    listener: u64,
    thread: Option<JoinHandle<()>>,
}

impl EventListener {
    /// Creates a winemetal shared-event listener and starts its dispatch thread.
    ///
    /// # Panics
    ///
    /// When the listener thread cannot be spawned.
    #[must_use]
    pub fn new() -> Self {
        // SAFETY: no precondition; `drop` destroys the listener.
        let listener = unsafe { SharedEventListener_create() };
        let thread = thread::Builder::new()
            .name(LISTENER_THREAD.to_owned())
            .stack_size(STACK)
            .spawn(move || {
                let _guard = crate::ffi::AbortOnPanic;
                #[cfg(target_os = "macos")]
                // SAFETY: `QOS_CLASS_USER_INTERACTIVE` with relative priority `0` is valid for
                // the calling thread.
                unsafe {
                    libc::pthread_set_qos_class_self_np(
                        libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                        0,
                    );
                }
                // SAFETY: `listener` was created above and `SharedEventListener_start` returns once
                // `drop` calls `SharedEventListener_destroy(listener)`.
                unsafe { SharedEventListener_start(listener) };
            })
            .expect("failed to spawn dxmt-event-list thread");
        Self {
            listener,
            thread: Some(thread),
        }
    }

    /// The underlying winemetal `SharedEventListener` handle.
    #[must_use]
    pub const fn handle(&self) -> u64 {
        self.listener
    }

    /// Registers `event` to be signaled when `fence` reaches `value` (winemetal slot 104).
    pub fn set_event_on_value(&self, fence: &Fence, event: Handle, value: u64) {
        let shared = fence.shared_event();
        notify_value(shared.handle(), self.listener, event, value);
        drop(shared);
    }

    /// Registers `event` to be signaled when `fences` reach `values` (winemetal slot 146).
    ///
    /// When `all` is true every fence must reach its value (`needed = count`); when false any one
    /// fence suffices (`needed = 1`). Each fence's shared event is held alive until the winemetal
    /// call returns.
    ///
    /// # Panics
    ///
    /// When `fences.len() != values.len()` or `fences.len()` exceeds `u32::MAX`.
    pub fn set_event_on_values(&self, fences: &[&Fence], values: &[u64], all: bool, event: Handle) {
        assert_eq!(fences.len(), values.len(), "each fence has a target value");
        let count = u32::try_from(fences.len()).expect("fence count fits in u32");
        if count == 0 {
            return;
        }
        let shared: Vec<Obj> = fences.iter().map(|fence| fence.shared_event()).collect();
        let handles: Vec<u64> = shared.iter().map(Obj::handle).collect();
        let needed = if all { count } else { 1 };
        notify_values(self.listener, &handles, values, count, needed, event);
        drop(shared);
    }
}

fn notify_value(shared: u64, listener: u64, event: Handle, value: u64) {
    // SAFETY: `shared` is kept alive by the caller through the call and `listener` is live;
    // `event` is an opaque Win32 event handle forwarded by value across winemetal's bridge.
    unsafe {
        MTLSharedEvent_setWin32EventAtValue(shared, listener, event, value);
    }
}

fn notify_values(
    listener: u64,
    handles: &[u64],
    values: &[u64],
    count: u32,
    needed: u32,
    event: Handle,
) {
    // SAFETY: `listener` is live, `handles` and `values` hold `count` elements, and the caller
    // keeps every `MTLSharedEvent` alive across the call; `event` is an opaque Win32 handle.
    unsafe {
        MTLSharedEvent_setWin32EventAtValues(
            listener,
            handles.as_ptr(),
            values.as_ptr(),
            count,
            needed,
            event,
        );
    }
}

impl Default for EventListener {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EventListener {
    fn drop(&mut self) {
        thread::sleep(Duration::from_millis(10));
        // SAFETY: `self.listener` was created in `new` and is destroyed once here, waking
        // `SharedEventListener_start`.
        unsafe { SharedEventListener_destroy(self.listener) };
        if let Some(thread) = self.thread.take() {
            wait_until_finished(thread);
        }
    }
}

/// Waits for `handle`'s thread to end by polling, then drops the handle.
///
/// Wine can invalidate a thread handle held across a long session, so PE crates poll
/// `is_finished` rather than blocking on the OS thread handle.
fn wait_until_finished(handle: JoinHandle<()>) {
    while !handle.is_finished() {
        thread::sleep(Duration::from_millis(1));
    }
    fence(Ordering::Acquire);
    drop(handle);
}

#[cfg(test)]
mod tests;
