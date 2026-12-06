//! Timestamp counter sampling, folding, and shared sample buffer ring
//!
//! (`d3d12_command_queue.cpp:576-660, 1269-1355`).

use core::{
    ptr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::sync::Arc;

use winemetal_sys::{Obj, wire::WMTSampleBufferAttachmentInfo};

use super::merge::AsSubmission;
use crate::{
    encoder::{EncoderData, EncoderSample, EncoderType},
    query_heap::{QueryValues, TIMESTAMPS_PER_BUFFER},
};

/// Sentinel sample index (`MTLCounterDontSample = ~0ull`).
pub const DONT_SAMPLE: u64 = u64::MAX;

/// Preferred shared ring counter capacity (`RING_TIMESTAMPS`), matching
///
/// [`TIMESTAMPS_PER_BUFFER`] to avoid wasted failed 8192-entry Metal allocations on `AGXG17X`.
pub const RING_TIMESTAMPS: u32 = TIMESTAMPS_PER_BUFFER;

/// Number of headroom slots reserved to avoid overwriting live ring entries before a commit.
pub const RING_HEADROOM: u32 = 64;

/// Maximum entries passed inline via `WmtcmdComputeSetbytes` (`256 * 16 B = 4096 B`).
pub const MAX_INLINE_SCATTER_ENTRIES: usize = 256;

static RING_FULL_WARNED: AtomicBool = AtomicBool::new(false);

/// Wire-compatible entry passed to the `dxmt_scatter_timestamps` Metal kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TimestampScatterEntry {
    pub ring_idx: u32,
    pub dst_offset: u32,
    pub flags: u32,
    pub reserved: u32,
}

/// Wire-compatible parameter block passed to `dxmt_scatter_timestamps` (`buffer(3)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct TimestampScatterParams {
    pub count: u32,
    pub ring_cap: u32,
    pub seed_ring_idx: u32,
    pub reserved: u32,
    pub initial_ts: u64,
}

/// Unflushed GPU timestamp scatter item accumulated during `Queue::execute`.
pub struct PendingScatter {
    pub results_obj: Obj,
    pub results_key: usize,
    pub ring_idx: u32,
    pub dst_offset: u32,
    pub flags: u32,
    pub sample_fence: u16,
}

/// Reason a timestamp sample could not be folded into the next encoder (`LoneReason`,
///
/// `d3d12_command_queue.cpp:582`).
pub enum LoneReason {
    CounterBuffer = 0,
    Several = 1,
    NoStart = 2,
    End = 3,
}

impl Clone for LoneReason {
    fn clone(&self) -> Self {
        match self {
            Self::CounterBuffer => Self::CounterBuffer,
            Self::Several => Self::Several,
            Self::NoStart => Self::NoStart,
            Self::End => Self::End,
        }
    }
}

/// Sanitizes a resolved CPU fallback timestamp (`0` / `~0ULL` fallback floor; never `0`).
///
/// Advances `last_valid` when `raw` is a valid hardware tick, and always returns `raw.max(1)`
/// without clamping valid hardware ticks upward to an earlier maximum.
#[must_use]
pub fn sanitize_cpu_timestamp(raw: u64, last_valid: &AtomicU64) -> u64 {
    if raw == 0 || raw == DONT_SAMPLE {
        return last_valid.load(Ordering::Acquire).max(1);
    }
    let clamped = raw.max(1);
    let mut prev = last_valid.load(Ordering::Acquire);
    while clamped > prev {
        match last_valid.compare_exchange_weak(prev, clamped, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
    clamped
}

/// Borrowed in-flight ring sampling fields updated by [`TimestampState::point`],
///
/// [`TimestampState::take_start`], and [`TimestampState::attach`].
pub struct RingSampling<'a> {
    pub samples: u64,
    pub ring_cap: u32,
    pub ring_done: u64,
    pub gpu_timestamps: bool,
    pub pool_id: usize,
    pub slot_seq: u64,
    pub sample_first: &'a mut u64,
    pub sample_count: &'a mut u32,
    pub sample_heaps: &'a mut Vec<Arc<QueryValues>>,
    pub sample_values: &'a mut Vec<(u32, u32, u32)>,
    pub pending_scatter: &'a mut Vec<PendingScatter>,
}

/// Per-queue timestamp folding and ring-sampling state
///
/// (`d3d12_command_queue.cpp:578-617, 1276-1355`).
pub struct TimestampState {
    pub pending_samples: Vec<EncoderSample>,
    pub pending_join: bool,
    pub ring: Option<Obj>,
    pub ring_resolved: Option<Obj>,
    pub ring_cap: u32,
    pub ring_failed: bool,
    pub ring_next: u64,
    pub flushed_cursor: u64,
    pub taken: bool,
    pub taken_stop: *mut EncoderData,
    pub ends: Vec<EncoderSample>,
    pub sample_fences: Vec<u16>,
    pub last_seed: u32,
    pub monotonic_ts: u64,
}

impl TimestampState {
    /// Creates a [`TimestampState`] with pre-allocated scratch vectors.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending_samples: Vec::with_capacity(64),
            pending_join: false,
            ring: None,
            ring_resolved: None,
            ring_cap: TIMESTAMPS_PER_BUFFER,
            ring_failed: false,
            ring_next: 0,
            flushed_cursor: 0,
            taken: false,
            taken_stop: ptr::null_mut(),
            ends: Vec::with_capacity(64),
            sample_fences: Vec::with_capacity(64),
            last_seed: u32::MAX,
            monotonic_ts: 0,
        }
    }

    /// Tags newly recorded [`PendingScatter`] items (`from_idx..`) with `fence` and records it in
    ///
    /// `self.sample_fences` for targeted resolve-encoder synchronization.
    pub fn tag_scatter_fences(
        pending_scatter: &mut [PendingScatter],
        sample_fences: &mut Vec<u16>,
        from_idx: usize,
        fence: u16,
    ) {
        if from_idx >= pending_scatter.len() {
            return;
        }
        for item in &mut pending_scatter[from_idx..] {
            item.sample_fence = fence;
        }
        if fence != u16::MAX && !sample_fences.contains(&fence) {
            sample_fences.push(fence);
        }
    }

    /// Consumes pending samples for the next encoder whose own counter sample buffer is `own`
    ///
    /// (`TakePending`, `d3d12_command_queue.cpp:588-602`).
    ///
    /// Calls `flush_one(buffer, index, reason)` for each sample that must be emitted in its own
    /// lone blit encoder, and returns `(buffer, start_index)` for the sample folded into the next
    /// encoder's start (or `(0, DONT_SAMPLE)` when none fits).
    pub fn take_pending(
        &mut self,
        own: u64,
        mut flush_one: impl FnMut(u64, u64, LoneReason),
    ) -> (u64, u64) {
        let Some(last) = self.pending_samples.last().cloned() else {
            return (0, DONT_SAMPLE);
        };
        let fits = own == 0 || own == last.buffer;
        let len = self.pending_samples.len();
        let flush_count = if fits { len - 1 } else { len };
        for (k, sample) in self.pending_samples[..flush_count].iter().enumerate() {
            let reason = if k + 1 < len {
                LoneReason::Several
            } else {
                LoneReason::CounterBuffer
            };
            flush_one(sample.buffer, u64::from(sample.index), reason);
        }
        self.pending_samples.clear();
        if !fits {
            return (0, DONT_SAMPLE);
        }
        crate::count!("#timestamps at the next encoder's start", 1);
        (last.buffer, u64::from(last.index))
    }

    /// Allocates one slot in the shared counter sample buffer ring for `samples` (`Point`,
    ///
    /// `d3d12_command_queue.cpp:1287-1305`).
    ///
    /// Returns `(slot, newly_owed)`.
    pub fn point(&mut self, samples: &[EncoderSample], ring: &mut RingSampling<'_>) -> (u64, bool) {
        allocate_ring_slot(&mut self.ring_next, samples, ring)
    }

    /// Allocates one slot in the shared counter sample buffer ring for `self.ends`.
    pub fn point_ends(&mut self, ring: &mut RingSampling<'_>) -> (u64, bool) {
        allocate_ring_slot(&mut self.ring_next, &self.ends, ring)
    }

    /// Allocates one slot in the shared counter sample buffer ring for `self.pending_samples`.
    pub fn point_pending(&mut self, ring: &mut RingSampling<'_>) -> (u64, bool) {
        allocate_ring_slot(&mut self.ring_next, &self.pending_samples, ring)
    }

    /// Takes the waiting timestamps' slot in the shared ring for the start of the current encoder
    ///
    /// (`TakeStart`, `d3d12_command_queue.cpp:1309-1315`).
    pub fn take_start(&mut self, ring: &mut RingSampling<'_>) -> (u64, bool) {
        let (slot, owed) = allocate_ring_slot(&mut self.ring_next, &self.pending_samples, ring);
        if slot != DONT_SAMPLE {
            crate::count!("#timestamps at the next encoder's start", 1);
        }
        self.pending_samples.clear();
        (slot, owed)
    }

    /// Appends to `self.ends` the timestamp-only blits right after `e` when the encoder after them
    ///
    /// takes no start sample (`Trailing`, `d3d12_command_queue.cpp:1321-1342`).
    ///
    /// # Safety
    ///
    /// All encoder pointers reachable from `e` and `lists` must be valid for the call.
    pub unsafe fn trailing<S: AsSubmission>(
        &mut self,
        e: *mut EncoderData,
        mut l: usize,
        lists: &[S],
        folding: bool,
    ) {
        let mark = self.ends.len();
        // SAFETY: `e` is a valid encoder pointer in `lists[l]`.
        let mut cursor = unsafe { (*e).next };
        loop {
            if cursor.is_null() {
                l += 1;
                if l == lists.len() {
                    break;
                }
                cursor = lists[l].as_submission().entry;
            } else {
                // SAFETY: `cursor` is non-null and valid in `lists[l]`.
                let cur_ref = unsafe { &*cursor };
                if cur_ref.kind == EncoderType::Null {
                    cursor = cur_ref.next;
                } else if folding && cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only {
                    let count = usize::from(cur_ref.num_samples);
                    self.ends.extend_from_slice(&cur_ref.samples[..count]);
                    self.ends.extend(cur_ref.extra_samples.iter().cloned());
                    cursor = cur_ref.next;
                } else {
                    break;
                }
            }
        }
        if !cursor.is_null() {
            // SAFETY: `cursor` is non-null and valid in `lists[l]`.
            let cur_kind = unsafe { (*cursor).kind };
            if (folding && cur_kind == EncoderType::Clear)
                || (cur_kind != EncoderType::Clear && cur_kind != EncoderType::Resolve)
            {
                self.ends.truncate(mark);
                return;
            }
        }
        if self.ends.len() > mark {
            self.taken = true;
            self.taken_stop = cursor;
        }
    }

    /// Builds a blit or compute encoder's single ring sample buffer attachment (`Attach`,
    ///
    /// `d3d12_command_queue.cpp:1346-1355`).
    ///
    /// # Safety
    ///
    /// All encoder pointers reachable from `e` and `lists` must be valid for the call.
    pub unsafe fn attach<S: AsSubmission>(
        &mut self,
        e: *mut EncoderData,
        l: usize,
        lists: &[S],
        folding: bool,
        ring: &mut RingSampling<'_>,
    ) -> (WMTSampleBufferAttachmentInfo, u32, bool) {
        // SAFETY: forwarded caller's precondition.
        unsafe { self.attach_merged(e, l, &[], l, lists, folding, ring) }
    }

    /// Attaches ring timestamps covering `e` plus any `merged` encoders into `self.ends`, resolving
    ///
    /// trailing timestamps after the final merged encoder (`trail_enc` in `merged_list`).
    ///
    /// # Safety
    ///
    /// `e`, every pointer in `merged`, and all encoders in `lists` must be valid.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors attach() while passing merged encoder slice and list index"
    )]
    pub unsafe fn attach_merged<S: AsSubmission>(
        &mut self,
        e: *mut EncoderData,
        l: usize,
        merged: &[*mut EncoderData],
        merged_list: usize,
        lists: &[S],
        folding: bool,
        ring: &mut RingSampling<'_>,
    ) -> (WMTSampleBufferAttachmentInfo, u32, bool) {
        let (start, owed_start) = self.take_start(ring);
        // SAFETY: `e` is a valid encoder pointer in `lists[l]`.
        let e_ref = unsafe { &*e };
        let own_count = usize::from(e_ref.num_samples);
        self.ends.clear();
        self.ends.extend_from_slice(&e_ref.samples[..own_count]);
        self.ends.extend(e_ref.extra_samples.iter().cloned());
        for &m in merged {
            // SAFETY: `m` is a valid encoder header in `lists`.
            let m_ref = unsafe { &*m };
            let m_count = usize::from(m_ref.num_samples);
            self.ends.extend_from_slice(&m_ref.samples[..m_count]);
            self.ends.extend(m_ref.extra_samples.iter().cloned());
        }
        let (trail_enc, trail_list) = merged
            .last()
            .copied()
            .map_or((e, l), |last| (last, merged_list));
        // SAFETY: forwarded caller's precondition.
        unsafe { self.trailing(trail_enc, trail_list, lists, folding) };
        let (end, owed_end) = self.point_ends(ring);
        let att = WMTSampleBufferAttachmentInfo {
            sample_buffer: ring.samples,
            start_of_encoder_sample_index: start,
            end_of_encoder_sample_index: end,
        };
        let count = u32::from(start != DONT_SAMPLE || end != DONT_SAMPLE);
        (att, count, owed_start || owed_end)
    }
}

fn register_sample_heap(s: &EncoderSample, ring: &mut RingSampling<'_>) -> u32 {
    if let Some(qv) = &s.values {
        if let Some(pos) = ring.sample_heaps.iter().position(|h| Arc::ptr_eq(h, qv)) {
            u32::try_from(pos).unwrap_or(u32::MAX)
        } else {
            qv.mark_submitted(ring.pool_id, ring.slot_seq);
            let idx = u32::try_from(ring.sample_heaps.len()).unwrap_or(u32::MAX);
            ring.sample_heaps.push(Arc::clone(qv));
            idx
        }
    } else {
        u32::MAX
    }
}

fn allocate_ring_slot(
    ring_next: &mut u64,
    samples: &[EncoderSample],
    ring: &mut RingSampling<'_>,
) -> (u64, bool) {
    if samples.is_empty() {
        return (DONT_SAMPLE, false);
    }
    let cap = u64::from(ring.ring_cap.max(1));
    if ring_next.wrapping_sub(ring.ring_done) == cap {
        if !RING_FULL_WARNED.swap(true, Ordering::Relaxed) {
            crate::warn!(
                "D3D12CommandQueue: over {cap} timestamps in flight; later ones keep old values"
            );
        }
        let mut newly_owed = false;
        for s in samples {
            newly_owed |= *ring.sample_count == 0 && ring.sample_values.is_empty();
            let heap_idx = register_sample_heap(s, ring);
            ring.sample_values.push((u32::MAX, heap_idx, s.value_slot));
        }
        return (DONT_SAMPLE, newly_owed);
    }
    let gpu_timestamps = ring.gpu_timestamps;
    let slot = *ring_next % cap;
    let ring_idx = u32::try_from(slot).unwrap_or(0);
    if *ring.sample_count == 0 {
        *ring.sample_first = *ring_next;
    }
    let mut newly_owed = false;
    for s in samples {
        if gpu_timestamps
            && let Some(res_obj) = s.results_obj.as_ref()
            // SAFETY: `res_obj` is a live `MTLBuffer` whose retain count is incremented here.
            && let Some(retained_res) = unsafe { Obj::retain(res_obj.handle()) }
        {
            ring.pending_scatter.push(PendingScatter {
                results_obj: retained_res,
                results_key: s.results_key,
                ring_idx,
                dst_offset: s.value_slot.saturating_mul(8),
                flags: 1,
                sample_fence: u16::MAX,
            });
            continue;
        }
        newly_owed |= *ring.sample_count == 0 && ring.sample_values.is_empty();
        let heap_idx = register_sample_heap(s, ring);
        ring.sample_values
            .push((*ring.sample_count, heap_idx, s.value_slot));
    }
    *ring.sample_count += 1;
    *ring_next += 1;
    (slot, newly_owed)
}

impl Default for TimestampState {
    fn default() -> Self {
        Self::new()
    }
}
