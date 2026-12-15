//! Render-pass merge planning and clear folding (`d3d12_command_queue.cpp:207-574`).

use core::{ffi::c_void, ptr};

use dxmt_core::settings::{Flags, settings};
use winemetal_sys::wire::{
    WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES, WMT_LOAD_ACTION_CLEAR,
    WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_DONT_CARE,
    WMT_STORE_ACTION_MULTISAMPLE_RESOLVE, WMT_STORE_ACTION_STORE,
    WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE, WMT_TEXTURE_USAGE_SHADER_WRITE,
    WMTRenderPassInfo, WMTRenderPassSampleBufferInfo,
};

use super::timestamp::DONT_SAMPLE;
use crate::{
    abi::barrier::{
        D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_DEPTH_READ, D3D12_RESOURCE_STATE_DEPTH_WRITE,
        D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_DEST,
        D3D12_RESOURCE_STATE_RESOLVE_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
    },
    encoder::{
        BarrierEventKind, BarrierOpacity, BlitEncoderData, CLEAR_DEPTH_STENCIL, ClearEncoderData,
        ComputeEncoderData, DiscardedSubresource, EncoderData, EncoderType, FrameGenUiEncoderData,
        PlacedRange, RenderEncoderData, ResolveEncoderData, Submission,
        TemporalDenoisedUpscaleEncoderData, TemporalUpscaleEncoderData, TextureViewRef, clear_slot,
    },
    list::{List, clear, draw},
};

/// Provides read access to a command list's recorded [`Submission`].
pub trait AsSubmission {
    /// Borrows the underlying [`Submission`].
    fn as_submission(&self) -> &Submission;
}

impl AsSubmission for Submission {
    fn as_submission(&self) -> &Submission {
        self
    }
}

impl AsSubmission for List {
    fn as_submission(&self) -> &Submission {
        self.submission()
    }
}

impl<T: AsSubmission + ?Sized> AsSubmission for &T {
    fn as_submission(&self) -> &Submission {
        (**self).as_submission()
    }
}

const CROSS_WRITE: i32 = 8;
const _: () = assert!(BarrierOpacity::KINDS == 7);

const NON_ATTACHMENT_READ_STATES: u32 = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_COPY_SOURCE
    | D3D12_RESOURCE_STATE_RESOLVE_SOURCE
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;

const SHADER_OR_RENDER_READABLE: u32 = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_UNORDERED_ACCESS
    | D3D12_RESOURCE_STATE_DEPTH_READ
    | D3D12_RESOURCE_STATE_RENDER_TARGET
    | D3D12_RESOURCE_STATE_DEPTH_WRITE
    | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
    | D3D12_RESOURCE_STATE_INDEX_BUFFER
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;

#[derive(PartialEq, Eq)]
enum MergeRefusal {
    Timestamps,
    Resolver,
    Barrier(i32),
    Attachments,
    Other,
}

/// Barrier range `(after, until]` in `lists[list_idx]` between merged render passes (`Crossing`,
///
/// `d3d12_command_queue.cpp:234-238`).
pub struct Crossing {
    pub list_idx: usize,
    pub after: u32,
    pub until: u32,
}

/// Clear-only encoder folded into a later render pass's load action (`ClearFold`,
///
/// `d3d12_command_queue.cpp:470-475`).
pub struct ClearFold {
    pub clear_list: usize,
    pub list: usize,
    pub target: *mut EncoderData,
    pub clear: *const ClearEncoderData,
}

/// Whether query-resolve-only blits are folded past merged render passes.
pub enum DeferredResolves {
    Off,
    On,
}

/// Whether cross-list precise ordering is active (`ORDER_PRECISE`).
pub enum OrderPrecise {
    Off,
    On,
}

/// Reusable scratch state for render-pass merge planning and clear folding
///
/// (`d3d12_command_queue.cpp:227-574`).
pub struct MergePlan {
    pub merge: bool,
    pub deferred_resolves: DeferredResolves,
    pub extended: bool,
    pub superset: bool,
    pub order_precise: OrderPrecise,
    pub merged: Vec<*mut EncoderData>,
    pub merged_lists: Vec<usize>,
    pub merge_step_barriers: Vec<u8>,
    pub folds: Vec<*mut EncoderData>,
    pub fold_lists: Vec<usize>,
    pub deferred: Vec<*mut EncoderData>,
    pub crossings: Vec<Crossing>,
    pub merged_list: usize,
    pub skipped: Vec<(*mut EncoderData, u16)>,
    pub skip: usize,
    pub clear_folds: Vec<ClearFold>,
}

impl MergePlan {
    /// Creates a [`MergePlan`] with pre-allocated scratch buffers.
    #[must_use]
    pub fn new(merge: bool, deferred_resolves: bool, extended: bool) -> Self {
        Self {
            merge,
            deferred_resolves: if deferred_resolves {
                DeferredResolves::On
            } else {
                DeferredResolves::Off
            },
            extended,
            superset: false,
            order_precise: if settings().enabled(Flags::ORDER_PRECISE) {
                OrderPrecise::On
            } else {
                OrderPrecise::Off
            },
            merged: Vec::with_capacity(64),
            merged_lists: Vec::with_capacity(64),
            merge_step_barriers: Vec::with_capacity(64),
            folds: Vec::with_capacity(64),
            fold_lists: Vec::with_capacity(64),
            deferred: Vec::with_capacity(64),
            crossings: Vec::with_capacity(64),
            merged_list: 0,
            skipped: Vec::with_capacity(64),
            skip: 0,
            clear_folds: Vec::with_capacity(64),
        }
    }

    /// Enables or disables attachment-superset expansion when `self.extended` is set.
    #[must_use]
    pub const fn with_superset(mut self, superset: bool) -> Self {
        self.superset = superset;
        self
    }

    /// Checks whether the barriers recorded in `self.crossings` can be crossed when merging `base`
    ///
    /// and `next` (`Crossable`, `d3d12_command_queue.cpp:253-299`).
    ///
    /// Returns `-1` when allowed, or a non-negative refusal reason index otherwise.
    #[must_use]
    pub fn crossable<S: AsSubmission>(
        &self,
        base: &RenderEncoderData,
        next: &RenderEncoderData,
        lists: &[S],
        _serial: bool,
    ) -> i32 {
        if self.crossings.is_empty() {
            return -1;
        }
        let (uav_writes, opaque_writes) = self.crossing_flags(&base.base, base.uav_writes, next);

        for c in &self.crossings {
            let sub = lists[c.list_idx].as_submission();
            for &(call, why) in &sub.barrier_opaque {
                if call <= c.after || call > c.until {
                    continue;
                }
                if why == BarrierOpacity::Simultaneous {
                    if uav_writes
                        || opaque_writes
                        || simultaneous_call_blocks(sub, call, |k| {
                            self.deferred_write(k)
                                || self.writes_key(&base.base, Some(&next.base), k)
                                || self.binds_attachment(base, Some(next), k)
                        })
                    {
                        return why as i32;
                    }
                } else if why >= BarrierOpacity::ALWAYS || uav_writes {
                    return why as i32;
                }
            }
            for &(call, key) in &sub.barrier_names {
                if call > c.after && call <= c.until && !key.is_null() {
                    if opaque_writes || self.deferred_write(key) {
                        return CROSS_WRITE;
                    }
                    if self.writes_key(&base.base, Some(&next.base), key) {
                        crate::count!(
                            "#render pass merges across a barrier naming their target",
                            1
                        );
                    }
                }
            }
            for al in &sub.barrier_aliasing {
                if al.call > c.after
                    && al.call <= c.until
                    && ((al.before.is_null() && al.after.is_null())
                        || (!al.before.is_null()
                            && (opaque_writes || self.deferred_write(al.before)))
                        || (!al.after.is_null()
                            && (opaque_writes || self.deferred_write(al.after))))
                {
                    return CROSS_WRITE;
                }
            }
            for &(call, key, before, after) in &sub.barrier_transitions {
                if call <= c.after || call > c.until {
                    continue;
                }
                if (before == D3D12_RESOURCE_STATE_COMMON || after == D3D12_RESOURCE_STATE_COMMON)
                    && (key.is_null()
                        || opaque_writes
                        || self.deferred_write(key)
                        || self.writes_key(&base.base, Some(&next.base), key)
                        || self.binds_attachment(base, Some(next), key))
                {
                    return BarrierOpacity::Common as i32;
                }
                if self.extended
                    && !key.is_null()
                    && (((before | after) & NON_ATTACHMENT_READ_STATES) != 0
                        || after == D3D12_RESOURCE_STATE_COMMON)
                    && self.writes_key(&base.base, Some(&next.base), key)
                {
                    return CROSS_WRITE;
                }
            }
        }
        -1
    }

    fn crossing_flags(
        &self,
        base: &EncoderData,
        base_uav_writes: bool,
        next: &RenderEncoderData,
    ) -> (bool, bool) {
        let uav_writes = base_uav_writes
            || next.uav_writes
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                let enc = unsafe { &*p };
                if enc.kind == EncoderType::Render {
                    // SAFETY: `enc.kind == EncoderType::Render`.
                    unsafe { (*p.cast::<RenderEncoderData>()).uav_writes }
                } else {
                    false
                }
            });
        let opaque_writes = base.writes_unknown
            || next.base.writes_unknown
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                unsafe { (*p).writes_unknown }
            })
            || self.folds.iter().any(|&p| {
                // SAFETY: `self.folds` holds valid encoder pointers from `lists`.
                unsafe { (*p).writes_unknown }
            });
        (uav_writes, opaque_writes)
    }

    fn resolve_crossable<S: AsSubmission>(
        &self,
        base: &RenderEncoderData,
        res: &ResolveEncoderData,
        lists: &[S],
        _serial: bool,
        src_key: *const c_void,
        dst_key: *const c_void,
    ) -> bool {
        if self.crossings.is_empty() {
            return true;
        }
        let uav_writes = base.uav_writes
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                let enc = unsafe { &*p };
                if enc.kind == EncoderType::Render {
                    // SAFETY: `enc.kind == EncoderType::Render`.
                    unsafe { (*p.cast::<RenderEncoderData>()).uav_writes }
                } else {
                    false
                }
            });
        let opaque_writes = base.base.writes_unknown
            || res.base.writes_unknown
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                unsafe { (*p).writes_unknown }
            })
            || self.folds.iter().any(|&p| {
                // SAFETY: `self.folds` holds valid encoder pointers from `lists`.
                unsafe { (*p).writes_unknown }
            });
        if opaque_writes || self.deferred_write(src_key) || self.deferred_write(dst_key) {
            return false;
        }

        for c in &self.crossings {
            let sub = lists[c.list_idx].as_submission();
            for &(call, why) in &sub.barrier_opaque {
                if call <= c.after || call > c.until {
                    continue;
                }
                if why == BarrierOpacity::Simultaneous {
                    if uav_writes
                        || simultaneous_call_blocks(sub, call, |k| {
                            k == src_key
                                || k == dst_key
                                || self.deferred_write(k)
                                || self.writes_key(&base.base, None, k)
                                || self.binds_attachment(base, None, k)
                        })
                    {
                        return false;
                    }
                } else if why >= BarrierOpacity::ALWAYS || uav_writes {
                    return false;
                }
            }
            for &(call, key) in &sub.barrier_names {
                if call > c.after && call <= c.until && (key.is_null() || self.deferred_write(key))
                {
                    return false;
                }
            }
            for al in &sub.barrier_aliasing {
                if al.call > c.after
                    && al.call <= c.until
                    && (al.before.is_null()
                        || al.after.is_null()
                        || al.before == src_key
                        || al.before == dst_key
                        || al.after == src_key
                        || al.after == dst_key
                        || self.deferred_write(al.before)
                        || self.deferred_write(al.after))
                {
                    return false;
                }
            }
            for &(call, key, before, after) in &sub.barrier_transitions {
                if call <= c.after || call > c.until {
                    continue;
                }
                if key.is_null() {
                    return false;
                }
                if key == src_key {
                    if before != D3D12_RESOURCE_STATE_RENDER_TARGET
                        || after != D3D12_RESOURCE_STATE_RESOLVE_SOURCE
                    {
                        return false;
                    }
                } else if key == dst_key {
                    if after != D3D12_RESOURCE_STATE_RESOLVE_DEST
                        || before == D3D12_RESOURCE_STATE_COMMON
                        || (before & SHADER_OR_RENDER_READABLE) != 0
                    {
                        return false;
                    }
                } else if (((after & NON_ATTACHMENT_READ_STATES) != 0
                    || after == D3D12_RESOURCE_STATE_COMMON)
                    && self.writes_key(&base.base, None, key))
                    || ((before == D3D12_RESOURCE_STATE_COMMON
                        || after == D3D12_RESOURCE_STATE_COMMON)
                        && (self.writes_key(&base.base, None, key)
                            || self.binds_attachment(base, None, key)))
                {
                    return false;
                }
            }
        }
        true
    }

    fn binds_attachment(
        &self,
        base: &RenderEncoderData,
        next: Option<&RenderEncoderData>,
        key: *const c_void,
    ) -> bool {
        render_binds_key(base, key)
            || next.is_some_and(|n| render_binds_key(n, key))
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                let enc = unsafe { &*p };
                match enc.kind {
                    EncoderType::Render => {
                        // SAFETY: `enc.kind == EncoderType::Render`.
                        render_binds_key(unsafe { &*p.cast::<RenderEncoderData>() }, key)
                    }
                    EncoderType::Resolve => {
                        // SAFETY: `enc.kind == EncoderType::Resolve`.
                        let res = unsafe { &*p.cast::<ResolveEncoderData>() };
                        res.src.as_ref().is_some_and(|s| s.descriptor_ptr() == key)
                            || res.dst.as_ref().is_some_and(|d| d.descriptor_ptr() == key)
                    }
                    _ => false,
                }
            })
    }

    fn writes_key(
        &self,
        base: &EncoderData,
        next: Option<&EncoderData>,
        key: *const c_void,
    ) -> bool {
        encoder_writes(base, key)
            || next.is_some_and(|n| encoder_writes(n, key))
            || self.merged.iter().any(|&p| {
                // SAFETY: `self.merged` holds valid encoder pointers.
                encoder_writes(unsafe { &*p }, key)
            })
            || self.folds.iter().any(|&p| {
                // SAFETY: `self.folds` holds valid encoder pointers.
                encoder_writes(unsafe { &*p }, key)
            })
    }

    fn deferred_write(&self, key: *const c_void) -> bool {
        let is_deferred_write = |p: *mut EncoderData| {
            // SAFETY: `p` is a valid encoder pointer in `self.merged` or `self.folds`.
            let enc = unsafe { &*p };
            enc.kind == EncoderType::Blit && enc.query_resolve_only && encoder_writes(enc, key)
        };
        self.merged.iter().copied().any(is_deferred_write)
            || self.folds.iter().copied().any(is_deferred_write)
    }

    /// Computes render-pass merges and timestamp folds into `base` (`PlanMerge`,
    ///
    /// `d3d12_command_queue.cpp:344-445`).
    ///
    /// # Safety
    ///
    /// All encoder pointers reachable from `base` and `lists` must be valid for the call.
    pub unsafe fn plan_merge<S: AsSubmission>(
        &mut self,
        base: *mut RenderEncoderData,
        list: usize,
        lists: &[S],
        info: &mut WMTRenderPassInfo,
        serial: bool,
        sampling: bool,
    ) {
        self.merged.clear();
        self.merged_lists.clear();
        self.folds.clear();
        self.fold_lists.clear();
        self.deferred.clear();
        // SAFETY: `base` is a valid `RenderEncoderData` pointer for the call.
        let base_ref = unsafe { &*base };
        let mut active_vis = base_ref.visibility_buffer;
        let mut active_vis_key = base_ref.visibility_buffer_key;
        let mut prev_vis_active = base_ref.visibility_active;
        let mut att_state = MergeAttachments::from_base(base_ref, info);
        let mut samples = usize::from(base_ref.base.num_samples);
        let mut prev_enc: *mut EncoderData = base.cast::<EncoderData>();
        let mut cursor = base_ref.base.next;
        let mut l = list;
        let mut last_list = list;
        self.crossings.clear();

        loop {
            let allowed_barriers = if l == last_list {
                // SAFETY: `prev_enc` is a valid encoder pointer in `lists[last_list]`.
                unsafe { (*prev_enc).barriers_last }
            } else {
                0
            };
            if cursor.is_null() {
                let done = lists[l].as_submission();
                if done.barrier_count != allowed_barriers {
                    self.crossings.push(Crossing {
                        list_idx: l,
                        after: allowed_barriers,
                        until: done.barrier_count,
                    });
                }
                l += 1;
                if l == lists.len() {
                    break;
                }
                let next_sub = lists[l].as_submission();
                cursor = next_sub.entry;
                if lists[list..l]
                    .iter()
                    .any(|prev| ptr::eq(prev.as_submission(), next_sub))
                {
                    // SAFETY: `cursor` is null or a valid encoder pointer in `lists[l]`.
                    unsafe { refuse_merge(cursor, &MergeRefusal::Other) };
                    break;
                }
                continue;
            }
            // SAFETY: `cursor` is non-null and points to a valid `EncoderData` in `lists[l]`.
            let cur_ref = unsafe { &*cursor };
            if cur_ref.kind == EncoderType::Null {
                cursor = cur_ref.next;
                continue;
            }
            if cur_ref.barriers_last != allowed_barriers {
                self.crossings.push(Crossing {
                    list_idx: l,
                    after: allowed_barriers,
                    until: cur_ref.barriers_last,
                });
            }
            if cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only {
                self.folds.push(cursor);
                self.fold_lists.push(l);
                cursor = cur_ref.next;
                continue;
            }
            if matches!(self.deferred_resolves, DeferredResolves::On)
                && cur_ref.kind == EncoderType::Blit
                && cur_ref.query_resolve_only
                && cur_ref.num_samples == 0
                && !cur_ref.writes_unknown
            {
                self.folds.push(cursor);
                self.fold_lists.push(l);
                cursor = cur_ref.next;
                continue;
            }
            if self.extended && cur_ref.kind == EncoderType::Resolve {
                // SAFETY: `cur_ref.kind == EncoderType::Resolve` guarantees `ResolveEncoderData`.
                let res_ref = unsafe { &*cursor.cast::<ResolveEncoderData>() };
                let mut n = samples;
                let mut fold_ok = true;
                for &fold_ptr in &self.folds {
                    // SAFETY: `fold_ptr` is a valid `EncoderData` pointer.
                    let fold_ref = unsafe { &*fold_ptr };
                    fold_ok = fold_ok && fits_samples(fold_ref, &mut n, info, sampling);
                }
                fold_ok = fold_ok && fits_samples(&res_ref.base, &mut n, info, sampling);
                let folded_slot = if fold_ok {
                    if let (Some(src), Some(dst)) = (res_ref.src.as_ref(), res_ref.dst.as_ref()) {
                        let slot = (0..base_ref.colors.len()).find(|&idx| {
                            let col = &base_ref.colors[idx];
                            !att_state.color_terminal[idx]
                                && info.colors[idx].resolve_texture == 0
                                && col.level == 0
                                && col.slice == 0
                                && col.depth_plane == 0
                                && col.attachment.as_ref().is_some_and(|att| att == src)
                        });
                        slot.and_then(|slot| {
                            let src_key = src.descriptor_ptr();
                            let dst_key = dst.descriptor_ptr();
                            if self.resolve_crossable(
                                base_ref, res_ref, lists, serial, src_key, dst_key,
                            ) {
                                Some((slot, dst))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((slot, dst)) = folded_slot {
                    if !self.crossings.is_empty() {
                        crate::count!("#render pass merges across barriers", 1);
                    }
                    info.colors[slot].resolve_texture = dst.texture;
                    info.colors[slot].resolve_level = 0;
                    info.colors[slot].resolve_slice = 0;
                    info.colors[slot].resolve_depth_plane = 0;
                    info.colors[slot].store_action = if unsafe {
                        // SAFETY: `base_ref`, `res_ref`, and all encoders in `lists` are valid.
                        resolve_src_overwritten_before_read(base_ref, slot, res_ref, l, lists)
                    } {
                        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
                    } else {
                        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE
                    };
                    self.merged.extend_from_slice(&self.folds);
                    self.merged_lists.extend_from_slice(&self.fold_lists);
                    for &f in &self.folds {
                        // SAFETY: `f` is a valid encoder pointer in `self.folds`.
                        if unsafe { (*f).query_resolve_only } {
                            self.deferred.push(f);
                        }
                    }
                    self.merged.push(cursor);
                    self.merged_lists.push(l);
                    self.folds.clear();
                    self.fold_lists.clear();
                    self.merged_list = l;
                } else {
                    for sb in &mut info.sample_buffers[samples..n] {
                        *sb = WMTRenderPassSampleBufferInfo {
                            sample_buffer: 0,
                            end_of_fragment_sample_index: 0,
                            start_of_vertex_sample_index: 0,
                        };
                    }
                    let refusal = if fold_ok {
                        MergeRefusal::Attachments
                    } else {
                        MergeRefusal::Timestamps
                    };
                    // SAFETY: `cursor` is a valid encoder pointer.
                    unsafe { refuse_merge(cursor, &refusal) };
                }
                break;
            }
            if cur_ref.kind != EncoderType::Render {
                break;
            }
            let next_ptr = cursor.cast::<RenderEncoderData>();
            // SAFETY: `cur_ref.kind == EncoderType::Render` guarantees `cursor` is a
            // `RenderEncoderData`.
            let next_ref = unsafe { &*next_ptr };
            let mut n = samples;
            let att_ok = if self.extended {
                self.can_merge_extended(base_ref, &att_state, next_ref, l, lists)
            } else {
                same_target(base_ref, next_ref)
            };
            let vis_ok = (next_ref.visibility_buffer == 0
                || active_vis == 0
                || active_vis == next_ref.visibility_buffer)
                && (next_ref.visibility_buffer == 0
                    || (!next_ref.visibility_buffer_key.is_null()
                        && !self.deferred_write(next_ref.visibility_buffer_key)))
                && (active_vis == 0
                    || active_vis_key.is_null()
                    || !self.deferred_write(active_vis_key))
                && (!prev_vis_active || next_ref.visibility_buffer != 0);
            let clear_fold_ok = self.extended
                || !self
                    .clear_folds
                    .iter()
                    .any(|f| f.list == l && ptr::eq(f.target, cursor));
            let prior_uav_writes = base_ref.uav_writes
                || self.merged.iter().any(|&p| {
                    // SAFETY: `self.merged` holds valid encoder pointers from `lists`.
                    let enc = unsafe { &*p };
                    enc.kind == EncoderType::Render
                        // SAFETY: `enc.kind == EncoderType::Render`.
                        && unsafe { (*p.cast::<RenderEncoderData>()).uav_writes }
                });
            let pre_tail_ok = next_ref.pre_tail.is_null()
                || matches!(self.order_precise, OrderPrecise::Off)
                || !prior_uav_writes;
            let mut ok = pre_tail_ok && att_ok && vis_ok && clear_fold_ok;
            for &fold_ptr in &self.folds {
                // SAFETY: `fold_ptr` is a valid `EncoderData` pointer.
                let fold_ref = unsafe { &*fold_ptr };
                ok = ok && fits_samples(fold_ref, &mut n, info, sampling);
            }
            ok = ok && fits_samples(&next_ref.base, &mut n, info, sampling);
            let why = if ok {
                self.crossable(base_ref, next_ref, lists, serial)
            } else {
                -1
            };
            if !ok || why >= 0 {
                for sb in &mut info.sample_buffers[samples..n] {
                    *sb = WMTRenderPassSampleBufferInfo {
                        sample_buffer: 0,
                        end_of_fragment_sample_index: 0,
                        start_of_vertex_sample_index: 0,
                    };
                }
                if why >= 0 {
                    // SAFETY: `cursor` is a valid encoder pointer.
                    unsafe { refuse_merge(cursor, &MergeRefusal::Barrier(why)) };
                } else {
                    let refusal = if !pre_tail_ok {
                        MergeRefusal::Resolver
                    } else if !att_ok {
                        MergeRefusal::Attachments
                    } else if !vis_ok || !clear_fold_ok {
                        MergeRefusal::Other
                    } else {
                        MergeRefusal::Timestamps
                    };
                    // SAFETY: `cursor` is a valid encoder pointer.
                    unsafe { refuse_merge(cursor, &refusal) };
                }
                break;
            }
            if active_vis == 0 && next_ref.visibility_buffer != 0 {
                active_vis = next_ref.visibility_buffer;
                active_vis_key = next_ref.visibility_buffer_key;
            }
            prev_vis_active = next_ref.visibility_active;
            samples = n;
            if self.extended {
                apply_merged_attachments(&mut att_state, next_ref, info);
                for f in &self.clear_folds {
                    if f.list == l && ptr::eq(f.target, cursor) {
                        // SAFETY: `f.clear` is a valid `ClearEncoderData` from `lists`.
                        let clear_ref = unsafe { &*f.clear };
                        apply_clear(clear_ref, next_ref, info);
                    }
                }
            }
            if !self.crossings.is_empty() {
                crate::count!("#render pass merges across barriers", 1);
            }
            self.merged.extend_from_slice(&self.folds);
            self.merged_lists.extend_from_slice(&self.fold_lists);
            for &f in &self.folds {
                // SAFETY: `f` is a valid encoder pointer in `self.folds`.
                if unsafe { (*f).query_resolve_only } {
                    self.deferred.push(f);
                }
            }
            self.merged.push(cursor);
            self.merged_lists.push(l);
            self.folds.clear();
            self.fold_lists.clear();
            prev_enc = cursor;
            last_list = l;
            self.merged_list = l;
            cursor = next_ref.base.next;
        }
    }

    /// Collects consecutive non-empty `Blit` passes (plus intermediate `Null` / `timestamp_only`
    ///
    /// blits) across submissions so `queue` encodes them in a single `MTLBlitCommandEncoder`.
    ///
    /// # Safety
    ///
    /// All encoder pointers reachable from `base` and `lists` must be valid for the call.
    pub unsafe fn plan_blit_merge<S: AsSubmission>(
        &mut self,
        base: *mut BlitEncoderData,
        list: usize,
        lists: &[S],
        sampling: bool,
    ) {
        self.merged.clear();
        self.merged_lists.clear();
        self.merge_step_barriers.clear();
        self.folds.clear();
        self.fold_lists.clear();
        self.deferred.clear();
        self.crossings.clear();
        // SAFETY: `base` is a valid `BlitEncoderData` pointer for the call.
        let base_ref = unsafe { &*base };
        if base_ref.base.timestamp_only
            || base_ref.base.query_resolve_only
            || base_ref.has_query_resolve
            || base_ref.deferred_present_copy.is_some()
            || base_ref.cmd_tail.is_null()
            || ptr::eq(
                base_ref.cmd_tail.cast_const(),
                (&raw const base_ref.cmd_head).cast(),
            )
        {
            return;
        }
        let mut sample_bufs = [0u64; 4];
        let mut samples = 0usize;
        if !sampling
            && (!base_ref.base.extra_samples.is_empty()
                || !fits_sample_bufs(&base_ref.base, &mut samples, &mut sample_bufs))
        {
            return;
        }
        let mut accum_writes_unknown = base_ref.base.writes_unknown;
        let mut accum_writes: Vec<*const c_void> = if accum_writes_unknown {
            Vec::new()
        } else {
            base_ref.base.writes[..usize::from(base_ref.base.write_count)].to_vec()
        };
        let mut prev_enc: *mut EncoderData = base.cast::<EncoderData>();
        let mut cursor = base_ref.base.next;
        let mut l = list;
        let mut last_list = list;

        loop {
            let allowed_barriers = if l == last_list {
                // SAFETY: `prev_enc` is a valid encoder pointer in `lists[last_list]`.
                unsafe { (*prev_enc).barriers_last }
            } else {
                0
            };
            if cursor.is_null() {
                let done = lists[l].as_submission();
                if done.barrier_count != allowed_barriers {
                    self.crossings.push(Crossing {
                        list_idx: l,
                        after: allowed_barriers,
                        until: done.barrier_count,
                    });
                }
                l += 1;
                if l == lists.len() {
                    break;
                }
                let next_sub = lists[l].as_submission();
                cursor = next_sub.entry;
                if lists[list..l]
                    .iter()
                    .any(|prev| ptr::eq(prev.as_submission(), next_sub))
                {
                    break;
                }
                continue;
            }
            // SAFETY: `cursor` is non-null and points to a valid `EncoderData` in `lists[l]`.
            let cur_ref = unsafe { &*cursor };
            if cur_ref.kind == EncoderType::Null {
                cursor = cur_ref.next;
                continue;
            }
            let cross_start = self.crossings.len();
            if cur_ref.barriers_last != allowed_barriers {
                self.crossings.push(Crossing {
                    list_idx: l,
                    after: allowed_barriers,
                    until: cur_ref.barriers_last,
                });
            }
            if cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only {
                self.folds.push(cursor);
                self.fold_lists.push(l);
                cursor = cur_ref.next;
                continue;
            }
            if cur_ref.kind != EncoderType::Blit {
                break;
            }
            // SAFETY: `cur_ref.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
            let next_ref = unsafe { &*cursor.cast::<BlitEncoderData>() };
            if next_ref.base.query_resolve_only
                || next_ref.has_query_resolve
                || next_ref.deferred_present_copy.is_some()
                || next_ref.cmd_tail.is_null()
                || ptr::eq(
                    next_ref.cmd_tail.cast_const(),
                    (&raw const next_ref.cmd_head).cast(),
                )
            {
                break;
            }
            if !sampling {
                let mut ok = next_ref.base.extra_samples.is_empty();
                for &fold_ptr in &self.folds {
                    // SAFETY: `fold_ptr` is a valid `EncoderData` pointer.
                    let fold_ref = unsafe { &*fold_ptr };
                    ok = ok
                        && fold_ref.extra_samples.is_empty()
                        && fits_sample_bufs(fold_ref, &mut samples, &mut sample_bufs);
                }
                ok = ok && fits_sample_bufs(&next_ref.base, &mut samples, &mut sample_bufs);
                if !ok {
                    break;
                }
            }
            if !blit_crossings_ok(
                &self.crossings[cross_start..],
                lists,
                accum_writes_unknown,
                &accum_writes,
                &next_ref.base,
            ) {
                break;
            }
            accum_writes_unknown |= next_ref.base.writes_unknown;
            if !accum_writes_unknown {
                for &w in &next_ref.base.writes[..usize::from(next_ref.base.write_count)] {
                    if !accum_writes.contains(&w) {
                        accum_writes.push(w);
                    }
                }
            }
            self.merged.extend_from_slice(&self.folds);
            self.merged_lists.extend_from_slice(&self.fold_lists);
            self.merged.push(cursor);
            self.merged_lists.push(l);
            self.folds.clear();
            self.fold_lists.clear();
            prev_enc = cursor;
            last_list = l;
            self.merged_list = l;
            cursor = next_ref.base.next;
        }
    }

    /// Collects consecutive non-empty `Compute` passes (plus intermediate `Null` /
    ///
    /// `timestamp_only` blits) across submissions into a single `MTLComputeCommandEncoder`.
    ///
    /// Populates `self.merge_step_barriers` aligned with `self.merged` holding the
    ///
    /// `WMT_BARRIER_SCOPE_*` mask (`0` = none) to splice before each merged `ComputeEncoderData`
    /// when `CONCURRENT_COMPUTE` is active.
    ///
    /// # Safety
    ///
    /// All encoder pointers reachable from `base` and `lists` must be valid for the call.
    pub unsafe fn plan_compute_merge<S: AsSubmission>(
        &mut self,
        base: *mut ComputeEncoderData,
        list: usize,
        lists: &[S],
        sampling: bool,
    ) {
        const ALL_SCOPES: u8 = WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES;
        self.merged.clear();
        self.merged_lists.clear();
        self.merge_step_barriers.clear();
        self.folds.clear();
        self.fold_lists.clear();
        self.deferred.clear();
        self.crossings.clear();
        // SAFETY: `base` is a valid `ComputeEncoderData` pointer for the call.
        let base_ref = unsafe { &*base };
        if base_ref.cmd_tail.is_null()
            || ptr::eq(
                base_ref.cmd_tail.cast_const(),
                (&raw const base_ref.cmd_head).cast(),
            )
        {
            return;
        }
        let mut sample_bufs = [0u64; 4];
        let mut samples = 0usize;
        if !sampling
            && (!base_ref.base.extra_samples.is_empty()
                || !fits_sample_bufs(&base_ref.base, &mut samples, &mut sample_bufs))
        {
            return;
        }
        let mut accum_writes_unknown = base_ref.base.writes_unknown;
        let mut accum_write_scope = if accum_writes_unknown {
            ALL_SCOPES
        } else {
            base_ref.base.write_scope
        };
        let mut accum_writes: Vec<*const c_void> = if accum_writes_unknown {
            Vec::new()
        } else {
            base_ref.base.writes[..usize::from(base_ref.base.write_count)].to_vec()
        };
        let mut prev_enc: *mut EncoderData = base.cast::<EncoderData>();
        let mut cursor = base_ref.base.next;
        let mut l = list;
        let mut last_list = list;
        let mut prev_compute_list = list;
        let mut step_cross_start = 0usize;

        loop {
            let allowed_barriers = if l == last_list {
                // SAFETY: `prev_enc` is a valid encoder pointer in `lists[last_list]`.
                unsafe { (*prev_enc).barriers_last }
            } else {
                0
            };
            if cursor.is_null() {
                let done = lists[l].as_submission();
                if done.barrier_count != allowed_barriers {
                    self.crossings.push(Crossing {
                        list_idx: l,
                        after: allowed_barriers,
                        until: done.barrier_count,
                    });
                }
                l += 1;
                if l == lists.len() {
                    break;
                }
                let next_sub = lists[l].as_submission();
                cursor = next_sub.entry;
                if lists[list..l]
                    .iter()
                    .any(|prev| ptr::eq(prev.as_submission(), next_sub))
                {
                    break;
                }
                continue;
            }
            // SAFETY: `cursor` is non-null and points to a valid `EncoderData` in `lists[l]`.
            let cur_ref = unsafe { &*cursor };
            if cur_ref.kind == EncoderType::Null {
                cursor = cur_ref.next;
                continue;
            }
            if cur_ref.barriers_last != allowed_barriers {
                self.crossings.push(Crossing {
                    list_idx: l,
                    after: allowed_barriers,
                    until: cur_ref.barriers_last,
                });
            }
            if cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only {
                self.folds.push(cursor);
                self.fold_lists.push(l);
                cursor = cur_ref.next;
                continue;
            }
            if cur_ref.kind != EncoderType::Compute {
                break;
            }
            // SAFETY: `cur_ref.kind == EncoderType::Compute` guarantees `ComputeEncoderData`.
            let next_ref = unsafe { &*cursor.cast::<ComputeEncoderData>() };
            if next_ref.cmd_tail.is_null()
                || ptr::eq(
                    next_ref.cmd_tail.cast_const(),
                    (&raw const next_ref.cmd_head).cast(),
                )
            {
                break;
            }
            if !sampling {
                let mut ok = next_ref.base.extra_samples.is_empty();
                for &fold_ptr in &self.folds {
                    // SAFETY: `fold_ptr` is a valid `EncoderData` pointer.
                    let fold_ref = unsafe { &*fold_ptr };
                    ok = ok
                        && fold_ref.extra_samples.is_empty()
                        && fits_sample_bufs(fold_ref, &mut samples, &mut sample_bufs);
                }
                ok = ok && fits_sample_bufs(&next_ref.base, &mut samples, &mut sample_bufs);
                if !ok {
                    break;
                }
            }
            let step_crossings = &self.crossings[step_cross_start..];
            if !compute_crossings_ok(step_crossings, lists) {
                break;
            }
            let next_writes = &next_ref.base.writes[..usize::from(next_ref.base.write_count)];
            let writes_hazard = accum_writes_unknown
                || next_ref.base.writes_unknown
                || next_writes.iter().any(|w| accum_writes.contains(w));
            let mut crossing_scope = 0_u8;
            for c in step_crossings {
                let sub = lists[c.list_idx].as_submission();
                if sub.barrier_events.is_empty() && c.until > c.after {
                    crossing_scope = ALL_SCOPES;
                    break;
                }
                for ev in &sub.barrier_events {
                    if ev.barrier_id > c.after && ev.barrier_id <= c.until {
                        crossing_scope |= ev.compute_scope;
                    }
                }
            }
            let written_scope = if accum_writes_unknown {
                ALL_SCOPES
            } else {
                accum_write_scope
            };
            let mut raw_scope = crossing_scope;
            if writes_hazard
                || (l != prev_compute_list && (accum_writes_unknown || !accum_writes.is_empty()))
            {
                raw_scope |= written_scope;
            }
            let step_scope = raw_scope & written_scope;
            accum_writes_unknown |= next_ref.base.writes_unknown;
            accum_write_scope |= if next_ref.base.writes_unknown {
                ALL_SCOPES
            } else {
                next_ref.base.write_scope
            };
            if !accum_writes_unknown {
                for &w in next_writes {
                    if !accum_writes.contains(&w) {
                        accum_writes.push(w);
                    }
                }
            }
            let fold_count = self.folds.len();
            self.merged.extend_from_slice(&self.folds);
            self.merged_lists.extend_from_slice(&self.fold_lists);
            self.merge_step_barriers
                .resize(self.merge_step_barriers.len() + fold_count, 0);
            self.merged.push(cursor);
            self.merged_lists.push(l);
            self.merge_step_barriers.push(step_scope);
            self.folds.clear();
            self.fold_lists.clear();
            prev_enc = cursor;
            last_list = l;
            prev_compute_list = l;
            step_cross_start = self.crossings.len();
            self.merged_list = l;
            cursor = next_ref.base.next;
        }
    }
}

fn fits_sample_bufs(e: &EncoderData, n: &mut usize, bufs: &mut [u64; 4]) -> bool {
    let count = usize::from(e.num_samples);
    for sample in &e.samples[..count] {
        let buf = sample.buffer;
        if buf == 0 {
            continue;
        }
        if *n == bufs.len() || bufs[..*n].contains(&buf) {
            return false;
        }
        bufs[*n] = buf;
        *n += 1;
    }
    true
}

fn simultaneous_call_blocks(
    sub: &Submission,
    call: u32,
    key_blocks: impl Fn(*const c_void) -> bool,
) -> bool {
    let mut saw_event = false;
    for ev in &sub.barrier_events {
        if ev.barrier_id != call {
            continue;
        }
        saw_event = true;
        match ev.kind {
            BarrierEventKind::Opaque { opacity } if opacity >= BarrierOpacity::ALWAYS => {
                return true;
            }
            BarrierEventKind::SimultaneousTransition { key, .. }
                if key.is_null() || key_blocks(key) =>
            {
                return true;
            }
            _ => {}
        }
    }
    !saw_event
}

fn blit_crossings_ok<S: AsSubmission>(
    crossings: &[Crossing],
    lists: &[S],
    accum_writes_unknown: bool,
    accum_writes: &[*const c_void],
    next: &EncoderData,
) -> bool {
    let any_writes = |key: *const c_void| {
        accum_writes_unknown
            || next.writes_unknown
            || accum_writes.contains(&key)
            || next.writes[..usize::from(next.write_count)].contains(&key)
    };
    for c in crossings {
        let sub = lists[c.list_idx].as_submission();
        if sub.barrier_opaque.iter().any(|&(call, why)| {
            if call <= c.after || call > c.until {
                return false;
            }
            if why == BarrierOpacity::Simultaneous {
                simultaneous_call_blocks(sub, call, any_writes)
            } else {
                why >= BarrierOpacity::ALWAYS
            }
        }) {
            return false;
        }
        if sub.barrier_aliasing.iter().any(|al| {
            al.call > c.after
                && al.call <= c.until
                && ((al.before.is_null() && al.after.is_null())
                    || (!al.before.is_null() && any_writes(al.before))
                    || (!al.after.is_null() && any_writes(al.after)))
        }) {
            return false;
        }
        if sub
            .barrier_transitions
            .iter()
            .any(|&(call, key, before, after)| {
                call > c.after
                    && call <= c.until
                    && (before == D3D12_RESOURCE_STATE_COMMON
                        || after == D3D12_RESOURCE_STATE_COMMON)
                    && (key.is_null() || any_writes(key))
            })
        {
            return false;
        }
    }
    true
}

fn compute_crossings_ok<S: AsSubmission>(crossings: &[Crossing], lists: &[S]) -> bool {
    for c in crossings {
        let sub = lists[c.list_idx].as_submission();
        if sub.barrier_opaque.iter().any(|&(call, why)| {
            if call <= c.after || call > c.until {
                return false;
            }
            if why == BarrierOpacity::Simultaneous {
                simultaneous_call_blocks(sub, call, |_| false)
            } else {
                why >= BarrierOpacity::ALWAYS
            }
        }) {
            return false;
        }
        if sub
            .barrier_aliasing
            .iter()
            .any(|al| al.call > c.after && al.call <= c.until)
        {
            return false;
        }
    }
    true
}

fn encoder_writes(enc: &EncoderData, key: *const c_void) -> bool {
    let n = usize::from(enc.write_count);
    enc.writes[..n].contains(&key)
}

fn fits_samples(
    e: &EncoderData,
    n: &mut usize,
    info: &mut WMTRenderPassInfo,
    sampling: bool,
) -> bool {
    if sampling {
        return true;
    }
    let count = usize::from(e.num_samples);
    for sample in &e.samples[..count] {
        if *n == info.sample_buffers.len() {
            return false;
        }
        let buf = sample.buffer;
        if info.sample_buffers[..*n]
            .iter()
            .any(|sb| sb.sample_buffer == buf)
        {
            return false;
        }
        info.sample_buffers[*n] = WMTRenderPassSampleBufferInfo {
            sample_buffer: buf,
            end_of_fragment_sample_index: u64::from(sample.index),
            start_of_vertex_sample_index: DONT_SAMPLE,
        };
        *n += 1;
    }
    true
}

unsafe fn refuse_merge(mut e: *mut EncoderData, why: &MergeRefusal) {
    #[cfg(not(feature = "perf-build"))]
    {
        static MERGE_IDS: std::sync::LazyLock<[crate::stats::StatId; 5]> =
            std::sync::LazyLock::new(|| {
                [
                    crate::stats::id("#render pass merges refused (timestamps)"),
                    crate::stats::id("#render pass merges refused (resolver)"),
                    crate::stats::id("#render pass merges refused (barrier)"),
                    crate::stats::id("#render pass merges refused (attachments)"),
                    crate::stats::id("#render pass merges refused (other)"),
                ]
            });
        if !crate::stats::on() {
            return;
        }
        let merge_ids = *MERGE_IDS;
        while !e.is_null() {
            // SAFETY: `e` is a valid encoder pointer in the submission list.
            let enc = unsafe { &*e };
            if enc.kind == EncoderType::Null
                || (enc.kind == EncoderType::Blit && enc.timestamp_only)
            {
                e = enc.next;
            } else {
                break;
            }
        }
        if !e.is_null() {
            // SAFETY: `e` is non-null and valid.
            let enc = unsafe { &*e };
            if enc.kind == EncoderType::Render {
                let idx = match *why {
                    MergeRefusal::Timestamps => 0,
                    MergeRefusal::Resolver => 1,
                    MergeRefusal::Barrier(_) => 2,
                    MergeRefusal::Attachments => 3,
                    MergeRefusal::Other => 4,
                };
                crate::stats::count_id(merge_ids[idx], 1);
            }
        }
        if let MergeRefusal::Barrier(crossing) = *why {
            static CROSSING_IDS: std::sync::LazyLock<[crate::stats::StatId; 9]> =
                std::sync::LazyLock::new(|| {
                    [
                        crate::stats::id("#render pass merges refused (barrier): UNORDERED_ACCESS"),
                        crate::stats::id("#render pass merges refused (barrier): a UAV barrier"),
                        crate::stats::id(
                            "#render pass merges refused (barrier): an aliasing barrier",
                        ),
                        crate::stats::id(
                            "#render pass merges refused (barrier): a split barrier's end",
                        ),
                        crate::stats::id(
                            "#render pass merges refused (barrier): an unknown resource",
                        ),
                        crate::stats::id(
                            "#render pass merges refused (barrier): simultaneous access",
                        ),
                        crate::stats::id("#render pass merges refused (barrier): COMMON"),
                        crate::stats::id("#render pass merges refused (barrier): overlap order"),
                        crate::stats::id(
                            "#render pass merges refused (barrier): a resource the passes write",
                        ),
                    ]
                });
            if let Ok(idx) = usize::try_from(crossing)
                && let Some(&id) = CROSSING_IDS.get(idx)
            {
                crate::stats::count_id(id, 1);
            }
        }
    }
    #[cfg(feature = "perf-build")]
    let _ = (&mut e, why, Option::from(()));
}

/// Returns `true` when `a` and `b` can be encoded as one Metal render pass (`SameTarget`,
///
/// `d3d12_command_queue.cpp:209-225`).
#[must_use]
pub fn same_target(a: &RenderEncoderData, b: &RenderEncoderData) -> bool {
    for i in 0..a.colors.len() {
        let x = &a.colors[i];
        let y = &b.colors[i];
        let ok = x.attachment == y.attachment
            && x.level == y.level
            && x.slice == y.slice
            && x.depth_plane == y.depth_plane
            && y.resolve_attachment.is_none()
            && (y.attachment.is_none()
                || (y.load_action == WMT_LOAD_ACTION_LOAD
                    && y.store_action == WMT_STORE_ACTION_STORE))
            && (x.attachment.is_none() || x.store_action == WMT_STORE_ACTION_STORE);
        if !ok {
            return false;
        }
    }
    let depth_ok = a.depth.attachment == b.depth.attachment
        && a.depth.level == b.depth.level
        && a.depth.slice == b.depth.slice
        && a.depth.depth_plane == b.depth.depth_plane
        && (b.depth.attachment.is_none() || b.depth.load_action == WMT_LOAD_ACTION_LOAD)
        && (a.depth.attachment.is_none()
            || (a.depth.store_action == b.depth.store_action
                && (a.depth.store_action == WMT_STORE_ACTION_STORE
                    || (a.depth.store_action == WMT_STORE_ACTION_DONT_CARE
                        && (a.dsv_readonly_flags & 1) != 0
                        && (b.dsv_readonly_flags & 1) != 0))));
    let stencil_ok = a.stencil.attachment == b.stencil.attachment
        && a.stencil.level == b.stencil.level
        && a.stencil.slice == b.stencil.slice
        && a.stencil.depth_plane == b.stencil.depth_plane
        && (b.stencil.attachment.is_none() || b.stencil.load_action == WMT_LOAD_ACTION_LOAD)
        && (a.stencil.attachment.is_none()
            || (a.stencil.store_action == b.stencil.store_action
                && (a.stencil.store_action == WMT_STORE_ACTION_STORE
                    || (a.stencil.store_action == WMT_STORE_ACTION_DONT_CARE
                        && (a.dsv_readonly_flags & 2) != 0
                        && (b.dsv_readonly_flags & 2) != 0))));

    depth_ok
        && stencil_ok
        && a.render_target_width == b.render_target_width
        && a.render_target_height == b.render_target_height
        && a.render_target_array_length == b.render_target_array_length
        && a.default_raster_sample_count == b.default_raster_sample_count
        && a.dsv_planar_flags == b.dsv_planar_flags
        && a.dsv_readonly_flags == b.dsv_readonly_flags
        && a.use_geometry == b.use_geometry
        && a.use_tessellation == b.use_tessellation
}

struct MergeAttachments {
    colors: [Option<(TextureViewRef, u16, u16, u32)>; 8],
    depth: Option<(TextureViewRef, u16, u16, u32)>,
    stencil: Option<(TextureViewRef, u16, u16, u32)>,
    any_non_adaptable: bool,
    color_terminal: [bool; 8],
    depth_terminal: bool,
    stencil_terminal: bool,
}

impl MergeAttachments {
    fn from_base(base: &RenderEncoderData, info: &WMTRenderPassInfo) -> Self {
        let mut color_terminal = [false; 8];
        let colors = core::array::from_fn(|i| {
            let color = &base.colors[i];
            color.attachment.as_ref().map(|att| {
                if color.resolve_attachment.is_some()
                    || info.colors[i].resolve_texture != 0
                    || info.colors[i].store_action == WMT_STORE_ACTION_DONT_CARE
                {
                    color_terminal[i] = true;
                }
                (att.clone(), color.level, color.slice, color.depth_plane)
            })
        });
        let depth = base.depth.attachment.as_ref().map(|att| {
            (
                att.clone(),
                base.depth.level,
                base.depth.slice,
                base.depth.depth_plane,
            )
        });
        let stencil = base.stencil.attachment.as_ref().map(|att| {
            (
                att.clone(),
                base.stencil.level,
                base.stencil.slice,
                base.stencil.depth_plane,
            )
        });
        Self {
            colors,
            depth,
            stencil,
            any_non_adaptable: base.has_non_adaptable_pso,
            color_terminal,
            depth_terminal: base.depth.attachment.is_some()
                && (base.dsv_explicit_discard & 1) != 0
                && info.depth.store_action == WMT_STORE_ACTION_DONT_CARE,
            stencil_terminal: base.stencil.attachment.is_some()
                && (base.dsv_explicit_discard & 2) != 0
                && info.stencil.store_action == WMT_STORE_ACTION_DONT_CARE,
        }
    }
}

const fn dsv_load_store_ok(load_action: u32, store_action: u32) -> bool {
    (load_action == WMT_LOAD_ACTION_LOAD || load_action == WMT_LOAD_ACTION_DONT_CARE)
        && (store_action == WMT_STORE_ACTION_STORE || store_action == WMT_STORE_ACTION_DONT_CARE)
}

fn superset_key_safe<S: AsSubmission>(
    crossings: &[Crossing],
    lists: &[S],
    key: *const c_void,
    uav_writes: bool,
) -> bool {
    for c in crossings {
        let sub = lists[c.list_idx].as_submission();
        if sub.barrier_opaque.iter().any(|&(call, why)| {
            if call <= c.after || call > c.until {
                return false;
            }
            if why == BarrierOpacity::Simultaneous {
                uav_writes || simultaneous_call_blocks(sub, call, |k| k == key)
            } else {
                why > BarrierOpacity::UavState || uav_writes
            }
        }) {
            return false;
        }
        if sub
            .barrier_names
            .iter()
            .any(|&(call, k)| call > c.after && call <= c.until && (k.is_null() || k == key))
        {
            return false;
        }
        if sub.barrier_aliasing.iter().any(|al| {
            al.call > c.after
                && al.call <= c.until
                && (al.before.is_null()
                    || al.after.is_null()
                    || al.before == key
                    || al.after == key)
        }) {
            return false;
        }
        if sub
            .barrier_transitions
            .iter()
            .any(|&(call, k, _, _)| call > c.after && call <= c.until && (k.is_null() || k == key))
        {
            return false;
        }
    }
    true
}

impl MergePlan {
    fn can_merge_extended<S: AsSubmission>(
        &self,
        base: &RenderEncoderData,
        state: &MergeAttachments,
        next: &RenderEncoderData,
        _next_list: usize,
        lists: &[S],
    ) -> bool {
        if base.render_target_width != next.render_target_width
            || base.render_target_height != next.render_target_height
            || base.render_target_array_length != next.render_target_array_length
            || base.default_raster_sample_count != next.default_raster_sample_count
            || base.use_geometry != next.use_geometry
            || base.use_tessellation != next.use_tessellation
        {
            return false;
        }

        let mut added = [ptr::null(); 10];
        let mut added_count = 0usize;
        let mut omitted = [ptr::null(); 10];
        let mut omitted_count = 0usize;
        let mut added_color_count = 0usize;
        let mut omitted_color_count = 0usize;
        let mut union_color_count = 0usize;

        for i in 0..base.colors.len() {
            let y = &next.colors[i];
            match (&state.colors[i], y.attachment.as_ref()) {
                (Some((u_att, u_lvl, u_sl, u_dp)), Some(y_att)) => {
                    if *u_att != *y_att
                        || *u_lvl != y.level
                        || *u_sl != y.slice
                        || *u_dp != y.depth_plane
                    {
                        return false;
                    }
                    let load_ok = y.load_action == WMT_LOAD_ACTION_LOAD
                        || y.load_action == WMT_LOAD_ACTION_DONT_CARE;
                    let store_ok = match y.store_action {
                        WMT_STORE_ACTION_STORE | WMT_STORE_ACTION_DONT_CARE => {
                            y.resolve_attachment.is_none()
                        }
                        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
                        | WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE => {
                            y.resolve_attachment.is_some()
                        }
                        _ => false,
                    };
                    if state.color_terminal[i] || !load_ok || !store_ok {
                        return false;
                    }
                    union_color_count += 1;
                }
                (None, Some(y_att)) => {
                    if !self.superset {
                        return false;
                    }
                    if (next.simultaneous_color_mask & (1_u8 << i)) != 0 {
                        return false;
                    }
                    let load_ok = y.load_action == WMT_LOAD_ACTION_LOAD
                        || y.load_action == WMT_LOAD_ACTION_DONT_CARE
                        || y.load_action == WMT_LOAD_ACTION_CLEAR;
                    let store_ok = match y.store_action {
                        WMT_STORE_ACTION_STORE | WMT_STORE_ACTION_DONT_CARE => {
                            y.resolve_attachment.is_none()
                        }
                        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
                        | WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE => {
                            y.resolve_attachment.is_some()
                        }
                        _ => false,
                    };
                    if !load_ok || !store_ok {
                        return false;
                    }
                    added[added_count] = y_att.descriptor_ptr();
                    added_count += 1;
                    added_color_count += 1;
                    union_color_count += 1;
                }
                (Some((u_att, _, _, _)), None) => {
                    if !self.superset {
                        return false;
                    }
                    omitted[omitted_count] = u_att.descriptor_ptr();
                    omitted_count += 1;
                    omitted_color_count += 1;
                    union_color_count += 1;
                }
                (None, None) => {}
            }
        }

        let state_color_count = union_color_count - added_color_count;
        let next_color_count = union_color_count - omitted_color_count;
        if (added_color_count > 0 || omitted_color_count > 0)
            && union_color_count > 2
            && (state_color_count < 3 || next_color_count < 3)
        {
            return false;
        }

        match (&state.depth, next.depth.attachment.as_ref()) {
            (Some((u_att, u_lvl, u_sl, u_dp)), Some(y_att)) => {
                if *u_att != *y_att
                    || *u_lvl != next.depth.level
                    || *u_sl != next.depth.slice
                    || *u_dp != next.depth.depth_plane
                    || state.depth_terminal
                    || !dsv_load_store_ok(next.depth.load_action, next.depth.store_action)
                {
                    return false;
                }
            }
            (None, Some(y_att)) => {
                if !self.superset {
                    return false;
                }
                if next.simultaneous_dsv {
                    return false;
                }
                let load_ok = next.depth.load_action == WMT_LOAD_ACTION_LOAD
                    || next.depth.load_action == WMT_LOAD_ACTION_DONT_CARE
                    || next.depth.load_action == WMT_LOAD_ACTION_CLEAR;
                let store_ok = next.depth.store_action == WMT_STORE_ACTION_STORE
                    || next.depth.store_action == WMT_STORE_ACTION_DONT_CARE;
                if !load_ok || !store_ok {
                    return false;
                }
                added[added_count] = y_att.descriptor_ptr();
                added_count += 1;
            }
            (Some((u_att, _, _, _)), None) => {
                if !self.superset {
                    return false;
                }
                omitted[omitted_count] = u_att.descriptor_ptr();
                omitted_count += 1;
            }
            (None, None) => {}
        }

        match (&state.stencil, next.stencil.attachment.as_ref()) {
            (Some((u_att, u_lvl, u_sl, u_dp)), Some(y_att)) => {
                if *u_att != *y_att
                    || *u_lvl != next.stencil.level
                    || *u_sl != next.stencil.slice
                    || *u_dp != next.stencil.depth_plane
                    || state.stencil_terminal
                    || !dsv_load_store_ok(next.stencil.load_action, next.stencil.store_action)
                {
                    return false;
                }
            }
            (None, Some(y_att)) => {
                if !self.superset {
                    return false;
                }
                if next.simultaneous_dsv {
                    return false;
                }
                let load_ok = next.stencil.load_action == WMT_LOAD_ACTION_LOAD
                    || next.stencil.load_action == WMT_LOAD_ACTION_DONT_CARE
                    || next.stencil.load_action == WMT_LOAD_ACTION_CLEAR;
                let store_ok = next.stencil.store_action == WMT_STORE_ACTION_STORE
                    || next.stencil.store_action == WMT_STORE_ACTION_DONT_CARE;
                if !load_ok || !store_ok {
                    return false;
                }
                added[added_count] = y_att.descriptor_ptr();
                added_count += 1;
            }
            (Some((u_att, _, _, _)), None) => {
                if !self.superset {
                    return false;
                }
                omitted[omitted_count] = u_att.descriptor_ptr();
                omitted_count += 1;
            }
            (None, None) => {}
        }

        if added_count == 0 && omitted_count == 0 {
            return true;
        }
        if !self.superset {
            return false;
        }
        if base.use_geometry
            || base.use_tessellation
            || state.any_non_adaptable
            || next.has_non_adaptable_pso
        {
            return false;
        }
        if added_count > 0 || omitted_count > 0 {
            let (uav_writes, _) = self.crossing_flags(&base.base, base.uav_writes, next);
            if added_count > 0 {
                let prior_uav_or_unknown = base.uav_writes
                    || base.base.writes_unknown
                    || self.merged.iter().any(|&p| {
                        // SAFETY: `p` is a valid encoder header in `lists`.
                        let enc = unsafe { &*p };
                        if enc.writes_unknown {
                            return true;
                        }
                        if enc.kind == EncoderType::Render {
                            // SAFETY: `enc.kind == EncoderType::Render`.
                            return unsafe { (*p.cast::<RenderEncoderData>()).uav_writes };
                        }
                        false
                    })
                    || self.folds.iter().any(|&p| {
                        // SAFETY: `p` is a valid encoder header in `lists`.
                        unsafe { (*p).writes_unknown }
                    });
                if prior_uav_or_unknown {
                    return false;
                }
                for &key in &added[..added_count] {
                    if self.writes_key(&base.base, None, key)
                        || self.deferred_write(key)
                        || !superset_key_safe(&self.crossings, lists, key, uav_writes)
                    {
                        return false;
                    }
                }
            }
            if omitted_count > 0 {
                if next.uav_writes || next.base.writes_unknown {
                    return false;
                }
                for &key in &omitted[..omitted_count] {
                    if encoder_writes(&next.base, key)
                        || !superset_key_safe(&self.crossings, lists, key, uav_writes)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }
}

fn apply_merged_attachments(
    state: &mut MergeAttachments,
    next: &RenderEncoderData,
    info: &mut WMTRenderPassInfo,
) {
    state.any_non_adaptable |= next.has_non_adaptable_pso;
    for (i, y) in next.colors.iter().enumerate() {
        let Some(att) = y.attachment.as_ref() else {
            continue;
        };
        if state.colors[i].is_none() {
            info.colors[i].texture = att.texture();
            info.colors[i].load_action = y.load_action;
            info.colors[i].level = y.level;
            info.colors[i].slice = y.slice;
            info.colors[i].depth_plane = y.depth_plane;
            info.colors[i].clear_color = y.clear_color;
            state.colors[i] = Some((att.clone(), y.level, y.slice, y.depth_plane));
        }
        info.colors[i].store_action = y.store_action;
        if let Some(resolve) = y.resolve_attachment.as_ref() {
            info.colors[i].resolve_texture = resolve.texture;
            info.colors[i].resolve_level = y.resolve_level;
            info.colors[i].resolve_slice = y.resolve_slice;
            info.colors[i].resolve_depth_plane = y.resolve_depth_plane;
            state.color_terminal[i] = true;
        } else if y.store_action == WMT_STORE_ACTION_DONT_CARE {
            state.color_terminal[i] = true;
        }
    }
    if let Some(att) = next.depth.attachment.as_ref() {
        if state.depth.is_none() {
            info.depth.texture = att.texture();
            info.depth.load_action = next.depth.load_action;
            info.depth.level = next.depth.level;
            info.depth.slice = next.depth.slice;
            info.depth.depth_plane = next.depth.depth_plane;
            info.depth.clear_depth = next.depth.clear_depth;
            info.depth.store_action = next.depth.store_action;
            state.depth = Some((
                att.clone(),
                next.depth.level,
                next.depth.slice,
                next.depth.depth_plane,
            ));
        }
        if (next.dsv_explicit_discard & 1) != 0 {
            info.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
            state.depth_terminal = true;
        } else if next.depth.store_action == WMT_STORE_ACTION_STORE {
            info.depth.store_action = WMT_STORE_ACTION_STORE;
        }
    }
    if let Some(att) = next.stencil.attachment.as_ref() {
        if state.stencil.is_none() {
            info.stencil.texture = att.texture();
            info.stencil.load_action = next.stencil.load_action;
            info.stencil.level = next.stencil.level;
            info.stencil.slice = next.stencil.slice;
            info.stencil.depth_plane = next.stencil.depth_plane;
            info.stencil.clear_stencil = next.stencil.clear_stencil;
            info.stencil.store_action = next.stencil.store_action;
            state.stencil = Some((
                att.clone(),
                next.stencil.level,
                next.stencil.slice,
                next.stencil.depth_plane,
            ));
        }
        if (next.dsv_explicit_discard & 2) != 0 {
            info.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
            state.stencil_terminal = true;
        } else if next.stencil.store_action == WMT_STORE_ACTION_STORE {
            info.stencil.store_action = WMT_STORE_ACTION_STORE;
        }
    }
}

fn render_binds_key(r: &RenderEncoderData, key: *const c_void) -> bool {
    r.colors.iter().any(|c| {
        c.attachment
            .as_ref()
            .is_some_and(|a| a.descriptor_ptr() == key)
            || c.resolve_attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == key)
    }) || r
        .depth
        .attachment
        .as_ref()
        .is_some_and(|a| a.descriptor_ptr() == key)
        || r.stencil
            .attachment
            .as_ref()
            .is_some_and(|a| a.descriptor_ptr() == key)
}

fn barrier_names(sub: &Submission, after: u32, until: u32, texture: *const c_void) -> bool {
    sub.barrier_names
        .iter()
        .any(|&(call, key)| call > after && call <= until && (key.is_null() || key == texture))
}

fn barrier_unknown(sub: &Submission, after: u32, until: u32) -> bool {
    sub.barrier_names
        .iter()
        .any(|&(call, key)| call > after && call <= until && key.is_null())
}

fn barrier_aliasing_blocks_clear(
    sub: &Submission,
    after: u32,
    until: u32,
    texture: *const c_void,
    clear_range: PlacedRange,
    same_heap_conflict: bool,
    saw_aliasing: &mut bool,
) -> bool {
    for al in &sub.barrier_aliasing {
        if al.call > after && al.call <= until {
            *saw_aliasing = true;
            let placed_conflict = !clear_range.heap.is_null()
                && ((!al.before.is_null() && al.before_range.overlaps(&clear_range))
                    || (!al.after.is_null() && al.after_range.overlaps(&clear_range))
                    || al.after.is_null()
                    || same_heap_conflict);
            if (al.before.is_null() && al.after.is_null())
                || al.before == texture
                || al.after == texture
                || placed_conflict
            {
                return true;
            }
        }
    }
    *saw_aliasing && same_heap_conflict
}

const MAX_CLEAR_FOLD_SCAN: usize = 128;

fn barrier_events_block_key(sub: &Submission, after: u32, until: u32, key: *const c_void) -> bool {
    if sub.barrier_events.iter().any(|ev| {
        ev.barrier_id > after
            && ev.barrier_id <= until
            && match ev.kind {
                BarrierEventKind::Transition { key: k, .. }
                | BarrierEventKind::SimultaneousTransition { key: k, .. }
                | BarrierEventKind::Uav { key: k, .. } => k.is_null() || k == key,
                BarrierEventKind::Aliasing { .. } => false,
                BarrierEventKind::Opaque { opacity } => opacity >= BarrierOpacity::ALWAYS,
            }
    }) {
        return true;
    }
    sub.barrier_aliasing.iter().any(|al| {
        al.call > after
            && al.call <= until
            && (al.before.is_null() || al.after.is_null() || al.before == key || al.after == key)
    })
}

fn upscale_binds_key(up: &TemporalUpscaleEncoderData, key: *const c_void) -> bool {
    [
        up.color.as_ref(),
        up.depth.as_ref(),
        up.motion.as_ref(),
        up.exposure.as_ref(),
        up.reactive.as_ref(),
        up.output.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|v| v.descriptor_ptr() == key)
}

fn denoised_upscale_binds_key(up: &TemporalDenoisedUpscaleEncoderData, key: *const c_void) -> bool {
    [
        up.color.as_ref(),
        up.output.as_ref(),
        up.depth.as_ref(),
        up.motion.as_ref(),
        up.diffuse_albedo.as_ref(),
        up.specular_albedo.as_ref(),
        up.normal.as_ref(),
        up.roughness.as_ref(),
        up.specular_hit_distance.as_ref(),
        up.denoise_strength_mask.as_ref(),
        up.transparency_overlay.as_ref(),
        up.exposure.as_ref(),
        up.reactive.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|v| v.descriptor_ptr() == key)
}

unsafe fn resolve_src_overwritten_before_read<S: AsSubmission>(
    base_ref: &RenderEncoderData,
    slot: usize,
    res_ref: &ResolveEncoderData,
    start_list: usize,
    lists: &[S],
) -> bool {
    let col = &base_ref.colors[slot];
    let Some(src_att) = col.attachment.as_ref() else {
        return false;
    };
    let src_key = src_att.descriptor_ptr();
    let min_array = u32::from(base_ref.render_target_array_length.max(1));
    let mut scan_l = start_list;
    let mut scan_cur = res_ref.base.next;
    let mut scan_after = res_ref.base.barriers.max(res_ref.base.barriers_last);
    let mut scanned = 0usize;

    while scanned < MAX_CLEAR_FOLD_SCAN {
        let sub = lists[scan_l].as_submission();
        if scan_cur.is_null() {
            if barrier_events_block_key(sub, scan_after, u32::MAX, src_key) {
                return false;
            }
            if draw::discard_covers_attachment(
                &sub.trailing_discards,
                src_att,
                col.level,
                col.slice,
                col.depth_plane,
            ) {
                return true;
            }
            scan_l += 1;
            if scan_l == lists.len() {
                return false;
            }
            let next_sub = lists[scan_l].as_submission();
            if draw::discard_covers_attachment(
                &next_sub.leading_discards,
                src_att,
                col.level,
                col.slice,
                col.depth_plane,
            ) {
                return true;
            }
            if next_sub.leading_hazard_before_first_pass.is_some() {
                return false;
            }
            scan_cur = next_sub.entry;
            scan_after = 0;
            continue;
        }
        // SAFETY: `scan_cur` is non-null and points to a valid `EncoderData` in `lists[scan_l]`.
        let cur_ref = unsafe { &*scan_cur };
        if cur_ref.kind == EncoderType::Null
            || (cur_ref.kind == EncoderType::Blit
                && (cur_ref.timestamp_only || cur_ref.query_resolve_only))
        {
            scan_cur = cur_ref.next;
            continue;
        }
        scanned += 1;
        let until = cur_ref.barriers.max(cur_ref.barriers_last);
        if barrier_events_block_key(sub, scan_after, until, src_key) {
            return false;
        }
        scan_after = until;

        match cur_ref.kind {
            EncoderType::Null => {}
            EncoderType::Clear => {
                // SAFETY: `kind == Clear` guarantees `ClearEncoderData`.
                let clear = unsafe { &*scan_cur.cast::<ClearEncoderData>() };
                if clear.clear_dsv == 0
                    && clear.array_length.max(1) >= min_array
                    && let Some(att) = clear.attachment.as_ref()
                    && view_covers_subresource(
                        (att, 0, 0, clear.depth_plane),
                        (src_att, col.level, col.slice, col.depth_plane),
                    )
                {
                    return true;
                }
                if cur_ref.writes_unknown
                    || cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&src_key)
                {
                    return false;
                }
            }
            EncoderType::Render => {
                // SAFETY: `kind == Render` guarantees `RenderEncoderData`.
                let render = unsafe { &*scan_cur.cast::<RenderEncoderData>() };
                if cur_ref.writes_unknown
                    || cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&src_key)
                    || render.dsv_read == src_key
                    || render
                        .depth
                        .attachment
                        .as_ref()
                        .is_some_and(|a| a.descriptor_ptr() == src_key)
                    || render
                        .stencil
                        .attachment
                        .as_ref()
                        .is_some_and(|a| a.descriptor_ptr() == src_key)
                {
                    return false;
                }
                let mut overwritten = false;
                for nc in &render.colors {
                    if nc
                        .resolve_attachment
                        .as_ref()
                        .is_some_and(|a| a.descriptor_ptr() == src_key)
                    {
                        return false;
                    }
                    if let Some(na) = nc.attachment.as_ref()
                        && na.descriptor_ptr() == src_key
                    {
                        if nc.load_action == WMT_LOAD_ACTION_LOAD {
                            return false;
                        }
                        if !render.suspending_or_resuming
                            && u32::from(render.render_target_array_length.max(1)) >= min_array
                            && view_covers_subresource(
                                (na, nc.level, nc.slice, nc.depth_plane),
                                (src_att, col.level, col.slice, col.depth_plane),
                            )
                        {
                            overwritten = true;
                        } else {
                            return false;
                        }
                    }
                }
                if overwritten {
                    return true;
                }
            }
            EncoderType::Blit => {
                // SAFETY: `kind == Blit` guarantees `BlitEncoderData`.
                let blit = unsafe { &*scan_cur.cast::<BlitEncoderData>() };
                if blit.reads_unknown
                    || cur_ref.writes_unknown
                    || blit.reads[..usize::from(blit.read_count)].contains(&src_key)
                    || cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&src_key)
                {
                    return false;
                }
            }
            EncoderType::Compute => {
                if cur_ref.writes_unknown
                    || cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&src_key)
                {
                    return false;
                }
            }
            EncoderType::Resolve => {
                // SAFETY: `kind == Resolve` guarantees `ResolveEncoderData`.
                let res = unsafe { &*scan_cur.cast::<ResolveEncoderData>() };
                if res
                    .src
                    .as_ref()
                    .is_some_and(|a| a.descriptor_ptr() == src_key)
                    || res
                        .dst
                        .as_ref()
                        .is_some_and(|a| a.descriptor_ptr() == src_key)
                {
                    return false;
                }
            }
            EncoderType::TemporalUpscale => {
                // SAFETY: `kind == TemporalUpscale` guarantees `TemporalUpscaleEncoderData`.
                let up = unsafe { &*scan_cur.cast::<TemporalUpscaleEncoderData>() };
                if upscale_binds_key(up, src_key) {
                    return false;
                }
            }
            EncoderType::TemporalDenoisedScale => {
                // SAFETY: `kind == TemporalDenoisedScale` guarantees `TemporalDenoisedUpscaleEncoderData`.
                let up = unsafe { &*scan_cur.cast::<TemporalDenoisedUpscaleEncoderData>() };
                if denoised_upscale_binds_key(up, src_key) {
                    return false;
                }
            }
            EncoderType::FrameGenUi => {
                // SAFETY: `kind == FrameGenUi` guarantees `FrameGenUiEncoderData`.
                let fg = unsafe { &*scan_cur.cast::<FrameGenUiEncoderData>() };
                if fg
                    .ui_texture
                    .as_ref()
                    .is_some_and(|a| a.descriptor_ptr() == src_key)
                {
                    return false;
                }
            }
        }
        scan_cur = cur_ref.next;
    }
    false
}

/// Finds the later render pass in `lists` that `clear` can fold into as a load action
///
/// (`ClearTarget`, `d3d12_command_queue.cpp:504-554`).
///
/// # Safety
///
/// All encoder pointers reachable from `clear` and `lists` must be valid for the call.
#[must_use]
pub unsafe fn clear_target<S: AsSubmission>(
    clear: *const ClearEncoderData,
    mut l: usize,
    lists: &[S],
) -> Option<(usize, *mut RenderEncoderData)> {
    // SAFETY: `clear` is a valid `ClearEncoderData` pointer for the call.
    let clear_ref = unsafe { &*clear };
    if clear_ref.base.num_samples != 0 {
        return None;
    }
    let texture = if clear_ref.base.write_count > 0 {
        clear_ref.base.writes[0]
    } else {
        ptr::null()
    };
    if texture.is_null() {
        return None;
    }
    let clear_range = clear_ref.placed_range();
    let mut cursor = clear_ref.base.next;
    let mut after = clear_ref.base.barriers;
    let mut named = false;
    let mut skipped_other_clears = false;
    let mut skipped_same_heap = false;
    let mut saw_aliasing = false;
    let mut skipped_non_clear = 0usize;
    let mut had_non_clear_barrier_block = false;

    loop {
        let sub = lists[l].as_submission();
        if cursor.is_null() {
            let same_heap_conflict =
                skipped_other_clears && !clear_range.heap.is_null() && skipped_same_heap;
            if barrier_unknown(sub, after, u32::MAX)
                || barrier_aliasing_blocks_clear(
                    sub,
                    after,
                    u32::MAX,
                    texture,
                    clear_range,
                    same_heap_conflict,
                    &mut saw_aliasing,
                )
            {
                crate::count!("#clear folds refused (barrier)", 1);
                return None;
            }
            if barrier_names(sub, after, u32::MAX, texture) {
                named = true;
            }
            had_non_clear_barrier_block |= barrier_events_block_key(sub, after, u32::MAX, texture);
            if skipped_non_clear > 0 && had_non_clear_barrier_block {
                crate::count!("#clear folds refused (barrier)", 1);
                return None;
            }
            l += 1;
            if l == lists.len() {
                crate::count!("#clear folds refused (no target)", 1);
                return None;
            }
            cursor = lists[l].as_submission().entry;
            after = 0;
            continue;
        }
        // SAFETY: `cursor` is non-null and points to a valid `EncoderData` in `lists[l]`.
        let cur_ref = unsafe { &*cursor };
        if cur_ref.kind == EncoderType::Null
            || (cur_ref.kind == EncoderType::Blit && cur_ref.timestamp_only)
        {
            cursor = cur_ref.next;
            continue;
        }
        let until = cur_ref.barriers.max(cur_ref.barriers_last);
        if cur_ref.kind == EncoderType::Clear
            && cur_ref.write_count > 0
            && cur_ref.writes[0] != texture
        {
            skipped_other_clears = true;
            if !clear_range.heap.is_null() {
                // SAFETY: `cur_ref.kind == EncoderType::Clear` guarantees `ClearEncoderData`.
                let other = unsafe { &*cursor.cast::<ClearEncoderData>() };
                if other.placed_range().overlaps(&clear_range) {
                    skipped_same_heap = true;
                }
            }
            if saw_aliasing && !clear_range.heap.is_null() && skipped_same_heap {
                crate::count!("#clear folds refused (barrier)", 1);
                return None;
            }
            had_non_clear_barrier_block |= barrier_events_block_key(sub, after, until, texture);
            if skipped_non_clear > 0 && had_non_clear_barrier_block {
                crate::count!("#clear folds refused (barrier)", 1);
                return None;
            }
            cursor = cur_ref.next;
            continue;
        }
        let same_heap_conflict =
            skipped_other_clears && !clear_range.heap.is_null() && skipped_same_heap;
        if barrier_unknown(sub, after, until)
            || barrier_aliasing_blocks_clear(
                sub,
                after,
                until,
                texture,
                clear_range,
                same_heap_conflict,
                &mut saw_aliasing,
            )
        {
            crate::count!("#clear folds refused (barrier)", 1);
            return None;
        }
        if barrier_names(sub, after, until, texture) {
            named = true;
        }
        had_non_clear_barrier_block |= barrier_events_block_key(sub, after, until, texture);
        if cur_ref.kind == EncoderType::Render {
            let r_ptr = cursor.cast::<RenderEncoderData>();
            // SAFETY: `cur_ref.kind == EncoderType::Render`.
            let r_ref = unsafe { &*r_ptr };
            if clear_slot(clear_ref, r_ref) >= 0 {
                if skipped_non_clear > 0 && had_non_clear_barrier_block {
                    crate::count!("#clear folds refused (barrier)", 1);
                    return None;
                }
                if named {
                    crate::count!("#clear folds across a barrier naming its texture", 1);
                }
                return Some((l, r_ptr));
            }
        }
        if had_non_clear_barrier_block || skipped_non_clear >= MAX_CLEAR_FOLD_SCAN {
            crate::count!("#clear folds refused (no target)", 1);
            return None;
        }
        let can_skip = match cur_ref.kind {
            EncoderType::Compute => {
                !cur_ref.writes_unknown
                    && !cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&texture)
            }
            EncoderType::Blit => {
                // SAFETY: `cur_ref.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
                let blit = unsafe { &*cursor.cast::<BlitEncoderData>() };
                !cur_ref.writes_unknown
                    && !blit.reads_unknown
                    && !cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&texture)
                    && !blit.reads[..usize::from(blit.read_count)].contains(&texture)
            }
            EncoderType::Render => {
                // SAFETY: `cur_ref.kind == EncoderType::Render` guarantees `RenderEncoderData`.
                let r_ref = unsafe { &*cursor.cast::<RenderEncoderData>() };
                !cur_ref.writes_unknown
                    && !cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&texture)
                    && !render_binds_key(r_ref, texture)
                    && r_ref.dsv_read != texture
            }
            EncoderType::Resolve => {
                // SAFETY: `cur_ref.kind == EncoderType::Resolve` guarantees `ResolveEncoderData`.
                let res = unsafe { &*cursor.cast::<ResolveEncoderData>() };
                !cur_ref.writes_unknown
                    && res
                        .src
                        .as_ref()
                        .is_none_or(|a| a.descriptor_ptr() != texture)
                    && res
                        .dst
                        .as_ref()
                        .is_none_or(|a| a.descriptor_ptr() != texture)
            }
            EncoderType::TemporalUpscale => {
                // SAFETY: `kind == TemporalUpscale` guarantees `TemporalUpscaleEncoderData`.
                let up = unsafe { &*cursor.cast::<TemporalUpscaleEncoderData>() };
                !cur_ref.writes_unknown && !upscale_binds_key(up, texture)
            }
            EncoderType::TemporalDenoisedScale => {
                // SAFETY: `kind == TemporalDenoisedScale` guarantees
                // `TemporalDenoisedUpscaleEncoderData`.
                let up = unsafe { &*cursor.cast::<TemporalDenoisedUpscaleEncoderData>() };
                !cur_ref.writes_unknown && !denoised_upscale_binds_key(up, texture)
            }
            EncoderType::Null | EncoderType::Clear | EncoderType::FrameGenUi => false,
        };
        if !can_skip {
            crate::count!("#clear folds refused (no target)", 1);
            return None;
        }
        skipped_non_clear += 1;
        after = until;
        cursor = cur_ref.next;
    }
}

/// Applies a folded clear `c` into the render pass `r`'s [`WMTRenderPassInfo`] (`ApplyClear`,
///
/// `d3d12_command_queue.cpp:559-574`).
pub fn apply_clear(c: &ClearEncoderData, r: &RenderEncoderData, info: &mut WMTRenderPassInfo) {
    let slot = clear_slot(c, r);
    if slot == CLEAR_DEPTH_STENCIL {
        if (c.clear_dsv & 1) != 0 && r.depth.load_action == WMT_LOAD_ACTION_LOAD {
            info.depth.load_action = WMT_LOAD_ACTION_CLEAR;
            info.depth.clear_depth = c.depth_stencil.0;
            if (r.dsv_explicit_discard & 1) == 0 {
                info.depth.store_action = WMT_STORE_ACTION_STORE;
            }
        }
        if (c.clear_dsv & 2) != 0 && r.stencil.load_action == WMT_LOAD_ACTION_LOAD {
            info.stencil.load_action = WMT_LOAD_ACTION_CLEAR;
            info.stencil.clear_stencil = c.depth_stencil.1;
            if (r.dsv_explicit_discard & 2) == 0 {
                info.stencil.store_action = WMT_STORE_ACTION_STORE;
            }
        }
    } else if let Ok(idx) = usize::try_from(slot)
        && idx < r.colors.len()
        && r.colors[idx].load_action == WMT_LOAD_ACTION_LOAD
    {
        info.colors[idx].load_action = WMT_LOAD_ACTION_CLEAR;
        info.colors[idx].clear_color = c.color;
    }
}

fn view_covers_subresource(
    next: (&TextureViewRef, u16, u16, u32),
    cand: (&TextureViewRef, u16, u16, u32),
) -> bool {
    let (next_att, next_level, next_slice, next_depth_plane) = next;
    let (cand_att, cand_level, cand_slice, cand_depth_plane) = cand;
    if next_att.descriptor_ptr() != cand_att.descriptor_ptr()
        || next_depth_plane != cand_depth_plane
    {
        return false;
    }
    let cand_mip = cand_att
        .key
        .first_mip()
        .saturating_add(u32::from(cand_level));
    let cand_s = cand_att
        .key
        .first_slice()
        .saturating_add(u32::from(cand_slice));
    let cand_end = cand_s.saturating_add(cand_att.key.array_size().max(1));
    let v_mip = next_att
        .key
        .first_mip()
        .saturating_add(u32::from(next_level));
    let v_s = next_att
        .key
        .first_slice()
        .saturating_add(u32::from(next_slice));
    let v_end = v_s.saturating_add(next_att.key.array_size().max(1));
    v_mip == cand_mip && v_s <= cand_s && v_end >= cand_end
}

fn purge_active_for_tex(tex_ptr: *const c_void, active_discards: &mut Vec<DiscardedSubresource>) {
    if !tex_ptr.is_null() {
        active_discards.retain(|d| d.tex_ptr != tex_ptr);
    }
}

fn purge_active_view(
    view: Option<&TextureViewRef>,
    active_discards: &mut Vec<DiscardedSubresource>,
) {
    if let Some(v) = view {
        purge_active_for_tex(v.descriptor_ptr(), active_discards);
    }
}

fn apply_barrier_event(
    ev: &crate::encoder::BarrierEvent,
    active_discards: &mut Vec<DiscardedSubresource>,
) {
    match ev.kind {
        BarrierEventKind::Transition { key, .. }
        | BarrierEventKind::SimultaneousTransition { key, .. }
        | BarrierEventKind::Uav { key, .. } => {
            if key.is_null() {
                active_discards.clear();
            } else {
                active_discards.retain(|d| d.tex_ptr != key);
            }
        }
        BarrierEventKind::Aliasing {
            before_key,
            after_key,
            ..
        } => {
            if before_key.is_null() || after_key.is_null() {
                active_discards.clear();
            } else {
                active_discards.retain(|d| d.tex_ptr != before_key && d.tex_ptr != after_key);
            }
        }
        BarrierEventKind::Opaque { .. } => {
            active_discards.clear();
        }
    }
}

fn advance_discard_barriers(
    sub: &Submission,
    max_barrier: u32,
    b_cursor: &mut usize,
    active_discards: &mut Vec<DiscardedSubresource>,
) {
    while let Some(ev) = sub.barrier_events.get(*b_cursor) {
        if ev.barrier_id > max_barrier {
            break;
        }
        apply_barrier_event(ev, active_discards);
        *b_cursor += 1;
    }
}

fn downgrade_boundary_render_by_clear(
    prev_render: &mut RenderEncoderData,
    clear: &ClearEncoderData,
) {
    if prev_render.suspending_or_resuming
        || clear.array_length.max(1) < u32::from(prev_render.render_target_array_length.max(1))
    {
        return;
    }
    let Some(att) = clear.attachment.as_ref() else {
        return;
    };
    if clear.clear_dsv == 0 {
        for color in &mut prev_render.colors {
            if let Some(cand_att) = color.attachment.as_ref()
                && view_covers_subresource(
                    (att, 0, 0, clear.depth_plane),
                    (cand_att, color.level, color.slice, color.depth_plane),
                )
            {
                if color.store_action == WMT_STORE_ACTION_STORE
                    && color.resolve_attachment.is_none()
                {
                    color.store_action = WMT_STORE_ACTION_DONT_CARE;
                    crate::count!("#cross-list/retroactive store discards", 1);
                } else if color.store_action == WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE {
                    color.store_action = WMT_STORE_ACTION_MULTISAMPLE_RESOLVE;
                    crate::count!("#cross-list/retroactive store discards", 1);
                }
            }
        }
    }
    if (clear.clear_dsv & 1) != 0
        && prev_render.depth.store_action == WMT_STORE_ACTION_STORE
        && (prev_render.dsv_readonly_flags & 1) == 0
        && let Some(cand_att) = prev_render.depth.attachment.as_ref()
        && view_covers_subresource(
            (att, 0, 0, 0),
            (
                cand_att,
                prev_render.depth.level,
                prev_render.depth.slice,
                0,
            ),
        )
    {
        prev_render.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
        prev_render.dsv_explicit_discard |= 1;
        crate::count!("#cross-list/retroactive store discards", 1);
    }
    if (clear.clear_dsv & 2) != 0
        && prev_render.stencil.store_action == WMT_STORE_ACTION_STORE
        && (prev_render.dsv_readonly_flags & 2) == 0
        && let Some(cand_att) = prev_render.stencil.attachment.as_ref()
        && view_covers_subresource(
            (att, 0, 0, 0),
            (
                cand_att,
                prev_render.stencil.level,
                prev_render.stencil.slice,
                0,
            ),
        )
    {
        prev_render.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
        prev_render.dsv_explicit_discard |= 2;
        crate::count!("#cross-list/retroactive store discards", 1);
    }
}

fn downgrade_boundary_render_by_render(
    prev_render: &mut RenderEncoderData,
    next_render: &RenderEncoderData,
) {
    if prev_render.suspending_or_resuming
        || next_render.suspending_or_resuming
        || next_render.render_target_array_length.max(1)
            < prev_render.render_target_array_length.max(1)
    {
        return;
    }
    for color in &mut prev_render.colors {
        if let Some(cand_att) = color.attachment.as_ref()
            && next_render.colors.iter().any(|nc| {
                nc.load_action != WMT_LOAD_ACTION_LOAD
                    && nc.attachment.as_ref().is_some_and(|na| {
                        view_covers_subresource(
                            (na, nc.level, nc.slice, nc.depth_plane),
                            (cand_att, color.level, color.slice, color.depth_plane),
                        )
                    })
            })
        {
            if color.store_action == WMT_STORE_ACTION_STORE && color.resolve_attachment.is_none() {
                color.store_action = WMT_STORE_ACTION_DONT_CARE;
                crate::count!("#cross-list/retroactive store discards", 1);
            } else if color.store_action == WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE {
                color.store_action = WMT_STORE_ACTION_MULTISAMPLE_RESOLVE;
                crate::count!("#cross-list/retroactive store discards", 1);
            }
        }
    }
    if prev_render.depth.store_action == WMT_STORE_ACTION_STORE
        && (prev_render.dsv_readonly_flags & 1) == 0
        && let Some(cand_att) = prev_render.depth.attachment.as_ref()
        && next_render.depth.load_action != WMT_LOAD_ACTION_LOAD
        && next_render.depth.attachment.as_ref().is_some_and(|na| {
            view_covers_subresource(
                (na, next_render.depth.level, next_render.depth.slice, 0),
                (
                    cand_att,
                    prev_render.depth.level,
                    prev_render.depth.slice,
                    0,
                ),
            )
        })
    {
        prev_render.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
        prev_render.dsv_explicit_discard |= 1;
        crate::count!("#cross-list/retroactive store discards", 1);
    }
    if prev_render.stencil.store_action == WMT_STORE_ACTION_STORE
        && (prev_render.dsv_readonly_flags & 2) == 0
        && let Some(cand_att) = prev_render.stencil.attachment.as_ref()
        && next_render.stencil.load_action != WMT_LOAD_ACTION_LOAD
        && next_render.stencil.attachment.as_ref().is_some_and(|na| {
            view_covers_subresource(
                (na, next_render.stencil.level, next_render.stencil.slice, 0),
                (
                    cand_att,
                    prev_render.stencil.level,
                    prev_render.stencil.slice,
                    0,
                ),
            )
        })
    {
        prev_render.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
        prev_render.dsv_explicit_discard |= 2;
        crate::count!("#cross-list/retroactive store discards", 1);
    }
}

/// Applies cross-list forward `LOAD -> DONT_CARE` and immediate adjacent cross-list boundary
///
/// `STORE -> DONT_CARE` attachment discard optimizations across `lists` before merge/encode.
pub fn apply_execute_discards<S: AsSubmission>(lists: &[&S]) {
    let flags = settings().flags;
    if !flags.contains(Flags::DISCARD_LOAD_STORE) {
        return;
    }
    let discard_store = flags.contains(Flags::DISCARD_STORE);
    if !discard_store
        && !lists
            .iter()
            .any(|l| !l.as_submission().trailing_discards.is_empty())
    {
        return;
    }

    let mut active_discards: Vec<DiscardedSubresource> = Vec::new();
    let mut prev_discardable_render: *mut RenderEncoderData = ptr::null_mut();

    for (list_idx, list_item) in lists.iter().enumerate() {
        let sub = list_item.as_submission();
        if discard_store && !prev_discardable_render.is_null() && !sub.leading_discards.is_empty() {
            // SAFETY: `prev_discardable_render` points to the immediately preceding closed
            // `RenderEncoderData` in an earlier list of this `ExecuteCommandLists` batch.
            let prev_render = unsafe { &mut *prev_discardable_render };
            if clear::downgrade_render_pass_stores(prev_render, &sub.leading_discards) {
                crate::count!("#cross-list/retroactive store discards", 1);
            }
        }

        let mut b_cursor = 0usize;
        let mut saw_real_encoder = false;
        let mut current = sub.entry;

        while !current.is_null() {
            // SAFETY: `current` points to a valid `EncoderData` in `sub`.
            let cur_ref = unsafe { &*current };
            let b_end = cur_ref.barriers.max(cur_ref.barriers_last);

            advance_discard_barriers(sub, b_end, &mut b_cursor, &mut active_discards);

            let is_real = cur_ref.kind != EncoderType::Null
                && !(cur_ref.kind == EncoderType::Blit
                    && (cur_ref.timestamp_only || cur_ref.query_resolve_only));
            if is_real && !saw_real_encoder {
                saw_real_encoder = true;
                if discard_store && !prev_discardable_render.is_null() {
                    let hazard = sub
                        .leading_hazard_before_first_pass
                        .is_some_and(|b_id| b_id <= b_end);
                    if !hazard {
                        // SAFETY: `prev_discardable_render` points to a live `RenderEncoderData` in
                        // an earlier list of this batch, distinct from `current`.
                        let prev_render = unsafe { &mut *prev_discardable_render };
                        match cur_ref.kind {
                            EncoderType::Clear => {
                                // SAFETY: `kind == Clear` guarantees `ClearEncoderData`.
                                let clear = unsafe { &*current.cast::<ClearEncoderData>() };
                                downgrade_boundary_render_by_clear(prev_render, clear);
                            }
                            EncoderType::Render => {
                                // SAFETY: `kind == Render` guarantees `RenderEncoderData`.
                                let next_render = unsafe { &*current.cast::<RenderEncoderData>() };
                                downgrade_boundary_render_by_render(prev_render, next_render);
                            }
                            _ => {}
                        }
                    }
                    prev_discardable_render = ptr::null_mut();
                }
            }

            match cur_ref.kind {
                EncoderType::Null => {}
                EncoderType::FrameGenUi => {
                    // SAFETY: `kind == FrameGenUi` guarantees `FrameGenUiEncoderData`.
                    let fg = unsafe { &*current.cast::<FrameGenUiEncoderData>() };
                    purge_active_view(fg.ui_texture.as_ref(), &mut active_discards);
                }
                EncoderType::Clear => {
                    // SAFETY: `kind == Clear` guarantees `ClearEncoderData`.
                    let clear = unsafe { &*current.cast::<ClearEncoderData>() };
                    purge_active_view(clear.attachment.as_ref(), &mut active_discards);
                }
                EncoderType::Blit => {
                    if !cur_ref.timestamp_only && !cur_ref.query_resolve_only {
                        // SAFETY: `kind == Blit` guarantees `BlitEncoderData`.
                        let blit = unsafe { &*current.cast::<BlitEncoderData>() };
                        if blit.reads_unknown || cur_ref.writes_unknown {
                            active_discards.clear();
                        } else {
                            for &r in &blit.reads[..usize::from(blit.read_count)] {
                                purge_active_for_tex(r, &mut active_discards);
                            }
                            for &w in &cur_ref.writes[..usize::from(cur_ref.write_count)] {
                                purge_active_for_tex(w, &mut active_discards);
                            }
                        }
                    }
                }
                EncoderType::Compute => {
                    active_discards.retain(|d| !d.allow_uav);
                }
                EncoderType::Resolve => {
                    // SAFETY: `kind == Resolve` guarantees `ResolveEncoderData`.
                    let res = unsafe { &*current.cast::<ResolveEncoderData>() };
                    purge_active_view(res.src.as_ref(), &mut active_discards);
                    purge_active_view(res.dst.as_ref(), &mut active_discards);
                }
                EncoderType::TemporalUpscale => {
                    // SAFETY: `kind == TemporalUpscale` guarantees `TemporalUpscaleEncoderData`.
                    let up = unsafe { &*current.cast::<TemporalUpscaleEncoderData>() };
                    for v in [
                        up.color.as_ref(),
                        up.depth.as_ref(),
                        up.motion.as_ref(),
                        up.exposure.as_ref(),
                        up.reactive.as_ref(),
                        up.output.as_ref(),
                    ] {
                        purge_active_view(v, &mut active_discards);
                    }
                }
                EncoderType::TemporalDenoisedScale => {
                    // SAFETY: `kind == TemporalDenoisedScale` guarantees `TemporalDenoisedUpscaleEncoderData`.
                    let up = unsafe { &*current.cast::<TemporalDenoisedUpscaleEncoderData>() };
                    for v in [
                        up.color.as_ref(),
                        up.output.as_ref(),
                        up.depth.as_ref(),
                        up.motion.as_ref(),
                        up.diffuse_albedo.as_ref(),
                        up.specular_albedo.as_ref(),
                        up.normal.as_ref(),
                        up.roughness.as_ref(),
                        up.specular_hit_distance.as_ref(),
                        up.denoise_strength_mask.as_ref(),
                        up.transparency_overlay.as_ref(),
                        up.exposure.as_ref(),
                        up.reactive.as_ref(),
                    ] {
                        purge_active_view(v, &mut active_discards);
                    }
                }
                EncoderType::Render => {
                    // SAFETY: `kind == Render` guarantees `RenderEncoderData` exclusively owned by
                    // the executing submission.
                    let render = unsafe { &mut *current.cast::<RenderEncoderData>() };
                    if list_idx > 0 && !active_discards.is_empty() && !render.suspending_or_resuming
                    {
                        draw::apply_discarded_to_render_slots(&mut active_discards, render);
                    }
                    for color in &render.colors {
                        purge_active_view(color.attachment.as_ref(), &mut active_discards);
                    }
                    purge_active_view(render.depth.attachment.as_ref(), &mut active_discards);
                    purge_active_view(render.stencil.attachment.as_ref(), &mut active_discards);
                    if render.uav_writes {
                        active_discards.retain(|d| !d.allow_uav);
                    }
                }
            }
            current = cur_ref.next;
        }

        advance_discard_barriers(sub, u32::MAX, &mut b_cursor, &mut active_discards);
        active_discards.extend(sub.trailing_discards.iter().copied());
        if discard_store && (saw_real_encoder || sub.had_boundary_hazard_barrier) {
            prev_discardable_render = sub.trailing_discardable_render;
        }
    }
    if discard_store {
        apply_intra_batch_store_elision(lists);
    }
}

fn downgrade_color_attachment(color: &mut crate::encoder::RenderEncoderColorAttachmentData) {
    if color.store_action == WMT_STORE_ACTION_STORE && color.resolve_attachment.is_none() {
        color.store_action = WMT_STORE_ACTION_DONT_CARE;
        crate::count!("#intra-batch/retroactive store discards", 1);
    } else if color.store_action == WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE {
        color.store_action = WMT_STORE_ACTION_MULTISAMPLE_RESOLVE;
        crate::count!("#intra-batch/retroactive store discards", 1);
    }
    #[cfg(feature = "perf-build")]
    let _ = Option::from(());
}

fn deactivate_on_key_and_discards(
    sub: &Submission,
    (after, until): (u32, u32),
    discards: &[DiscardedSubresource],
    render_a: &mut RenderEncoderData,
    color_active: &mut [bool; 8],
    depth_active: &mut bool,
    stencil_active: &mut bool,
) {
    for (s, active) in color_active.iter_mut().enumerate() {
        if !*active {
            continue;
        }
        let col = &mut render_a.colors[s];
        let Some(att) = col.attachment.as_ref() else {
            *active = false;
            continue;
        };
        let key = att.descriptor_ptr();
        if draw::discard_covers_attachment(discards, att, col.level, col.slice, col.depth_plane) {
            downgrade_color_attachment(col);
            *active = false;
            continue;
        }
        if barrier_events_block_key(sub, after, until, key) || barrier_names(sub, after, until, key)
        {
            *active = false;
        }
    }
    if *depth_active {
        if let Some(att) = render_a.depth.attachment.as_ref() {
            let key = att.descriptor_ptr();
            if draw::discard_covers_attachment(
                discards,
                att,
                render_a.depth.level,
                render_a.depth.slice,
                0,
            ) {
                render_a.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
                render_a.dsv_explicit_discard |= 1;
                crate::count!("#intra-batch/retroactive store discards", 1);
                *depth_active = false;
            } else if barrier_events_block_key(sub, after, until, key)
                || barrier_names(sub, after, until, key)
            {
                *depth_active = false;
            }
        } else {
            *depth_active = false;
        }
    }
    if *stencil_active {
        if let Some(att) = render_a.stencil.attachment.as_ref() {
            let key = att.descriptor_ptr();
            if draw::discard_covers_attachment(
                discards,
                att,
                render_a.stencil.level,
                render_a.stencil.slice,
                0,
            ) {
                render_a.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
                render_a.dsv_explicit_discard |= 2;
                crate::count!("#intra-batch/retroactive store discards", 1);
                *stencil_active = false;
            } else if barrier_events_block_key(sub, after, until, key)
                || barrier_names(sub, after, until, key)
            {
                *stencil_active = false;
            }
        } else {
            *stencil_active = false;
        }
    }
}

fn encoder_key_conflict(
    cur_ref: &EncoderData,
    scan_cur: *mut EncoderData,
    k: *const c_void,
) -> bool {
    match cur_ref.kind {
        EncoderType::Blit => {
            // SAFETY: `cur_ref.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
            let blit = unsafe { &*scan_cur.cast::<BlitEncoderData>() };
            blit.reads[..usize::from(blit.read_count)].contains(&k)
                || cur_ref.writes[..usize::from(cur_ref.write_count)].contains(&k)
        }
        EncoderType::Resolve => {
            // SAFETY: `cur_ref.kind == EncoderType::Resolve` guarantees `ResolveEncoderData`.
            let res = unsafe { &*scan_cur.cast::<ResolveEncoderData>() };
            res.src.as_ref().is_some_and(|a| a.descriptor_ptr() == k)
                || res.dst.as_ref().is_some_and(|a| a.descriptor_ptr() == k)
        }
        EncoderType::TemporalUpscale => {
            // SAFETY: `cur_ref.kind == EncoderType::TemporalUpscale`.
            let up = unsafe { &*scan_cur.cast::<TemporalUpscaleEncoderData>() };
            upscale_binds_key(up, k)
        }
        EncoderType::TemporalDenoisedScale => {
            // SAFETY: `cur_ref.kind == EncoderType::TemporalDenoisedScale`.
            let up = unsafe { &*scan_cur.cast::<TemporalDenoisedUpscaleEncoderData>() };
            denoised_upscale_binds_key(up, k)
        }
        EncoderType::FrameGenUi => {
            // SAFETY: `cur_ref.kind == EncoderType::FrameGenUi`.
            let fg = unsafe { &*scan_cur.cast::<FrameGenUiEncoderData>() };
            fg.ui_texture
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == k)
        }
        EncoderType::Null | EncoderType::Clear | EncoderType::Render | EncoderType::Compute => {
            false
        }
    }
}

fn attachment_may_uav_or_sim(att: &TextureViewRef, sim: bool) -> bool {
    sim || (att.descriptor.info().usage() & WMT_TEXTURE_USAGE_SHADER_WRITE) != 0
}

fn deactivate_uav_or_sim_attachments(
    render_a: &RenderEncoderData,
    color_active: &mut [bool; 8],
    depth_active: &mut bool,
    stencil_active: &mut bool,
) {
    for (s, active) in color_active.iter_mut().enumerate() {
        if *active
            && render_a.colors[s].attachment.as_ref().is_some_and(|a| {
                attachment_may_uav_or_sim(a, (render_a.simultaneous_color_mask & (1_u8 << s)) != 0)
            })
        {
            *active = false;
        }
    }
    if *depth_active
        && render_a
            .depth
            .attachment
            .as_ref()
            .is_some_and(|a| attachment_may_uav_or_sim(a, render_a.simultaneous_dsv))
    {
        *depth_active = false;
    }
    if *stencil_active
        && render_a
            .stencil
            .attachment
            .as_ref()
            .is_some_and(|a| attachment_may_uav_or_sim(a, render_a.simultaneous_dsv))
    {
        *stencil_active = false;
    }
}

fn deactivate_on_encoder_uses(
    cur_ref: &EncoderData,
    scan_cur: *mut EncoderData,
    render_a: &RenderEncoderData,
    color_active: &mut [bool; 8],
    depth_active: &mut bool,
    stencil_active: &mut bool,
) -> bool {
    match cur_ref.kind {
        EncoderType::Compute => {
            deactivate_uav_or_sim_attachments(render_a, color_active, depth_active, stencil_active);
            return true;
        }
        EncoderType::Blit => {
            // SAFETY: `cur_ref.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
            let blit = unsafe { &*scan_cur.cast::<BlitEncoderData>() };
            if blit.reads_unknown || cur_ref.writes_unknown {
                return false;
            }
        }
        EncoderType::Null | EncoderType::Clear | EncoderType::Render => return true,
        EncoderType::Resolve
        | EncoderType::TemporalUpscale
        | EncoderType::TemporalDenoisedScale
        | EncoderType::FrameGenUi => {}
    }
    for (s, active) in color_active.iter_mut().enumerate() {
        if *active
            && render_a.colors[s]
                .attachment
                .as_ref()
                .is_some_and(|a| encoder_key_conflict(cur_ref, scan_cur, a.descriptor_ptr()))
        {
            *active = false;
        }
    }
    if *depth_active
        && render_a
            .depth
            .attachment
            .as_ref()
            .is_some_and(|a| encoder_key_conflict(cur_ref, scan_cur, a.descriptor_ptr()))
    {
        *depth_active = false;
    }
    if *stencil_active
        && render_a
            .stencil
            .attachment
            .as_ref()
            .is_some_and(|a| encoder_key_conflict(cur_ref, scan_cur, a.descriptor_ptr()))
    {
        *stencil_active = false;
    }
    true
}

fn elide_by_clear(
    clear: &ClearEncoderData,
    render_a: &mut RenderEncoderData,
    color_active: &mut [bool; 8],
    depth_active: &mut bool,
    stencil_active: &mut bool,
) {
    let Some(att) = clear.attachment.as_ref() else {
        return;
    };
    let ckey = att.descriptor_ptr();
    let arr_ok = clear.array_length.max(1) >= u32::from(render_a.render_target_array_length.max(1));
    if clear.clear_dsv == 0 {
        for (s, active) in color_active.iter_mut().enumerate() {
            if !*active {
                continue;
            }
            let col = &mut render_a.colors[s];
            let Some(cand_att) = col.attachment.as_ref() else {
                *active = false;
                continue;
            };
            if cand_att.descriptor_ptr() == ckey {
                if arr_ok
                    && view_covers_subresource(
                        (att, 0, 0, clear.depth_plane),
                        (cand_att, col.level, col.slice, col.depth_plane),
                    )
                {
                    downgrade_color_attachment(col);
                }
                *active = false;
            }
        }
        if *depth_active
            && render_a
                .depth
                .attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == ckey)
        {
            *depth_active = false;
        }
        if *stencil_active
            && render_a
                .stencil
                .attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == ckey)
        {
            *stencil_active = false;
        }
        return;
    }
    for (s, active) in color_active.iter_mut().enumerate() {
        if *active
            && render_a.colors[s]
                .attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == ckey)
        {
            *active = false;
        }
    }
    if *depth_active
        && (clear.clear_dsv & 1) != 0
        && let Some(cand_att) = render_a.depth.attachment.as_ref()
        && cand_att.descriptor_ptr() == ckey
    {
        if arr_ok
            && view_covers_subresource(
                (att, 0, 0, 0),
                (cand_att, render_a.depth.level, render_a.depth.slice, 0),
            )
        {
            render_a.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
            render_a.dsv_explicit_discard |= 1;
            crate::count!("#intra-batch/retroactive store discards", 1);
        }
        *depth_active = false;
    }
    if *stencil_active
        && (clear.clear_dsv & 2) != 0
        && let Some(cand_att) = render_a.stencil.attachment.as_ref()
        && cand_att.descriptor_ptr() == ckey
    {
        if arr_ok
            && view_covers_subresource(
                (att, 0, 0, 0),
                (cand_att, render_a.stencil.level, render_a.stencil.slice, 0),
            )
        {
            render_a.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
            render_a.dsv_explicit_discard |= 2;
            crate::count!("#intra-batch/retroactive store discards", 1);
        }
        *stencil_active = false;
    }
}

fn elide_by_render(
    next_render: &RenderEncoderData,
    render_a: &mut RenderEncoderData,
    color_active: &mut [bool; 8],
    depth_active: &mut bool,
    stencil_active: &mut bool,
) -> bool {
    if next_render.suspending_or_resuming || next_render.base.writes_unknown {
        return false;
    }
    if next_render.uav_writes {
        deactivate_uav_or_sim_attachments(render_a, color_active, depth_active, stencil_active);
    }
    let arr_ok =
        next_render.render_target_array_length.max(1) >= render_a.render_target_array_length.max(1);
    for (s, active) in color_active.iter_mut().enumerate() {
        if !*active {
            continue;
        }
        let col = &mut render_a.colors[s];
        let Some(cand_att) = col.attachment.as_ref() else {
            *active = false;
            continue;
        };
        let key = cand_att.descriptor_ptr();
        if next_render.dsv_read == key
            || next_render.colors.iter().any(|nc| {
                nc.resolve_attachment
                    .as_ref()
                    .is_some_and(|r| r.descriptor_ptr() == key)
            })
            || next_render
                .depth
                .attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == key)
            || next_render
                .stencil
                .attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == key)
        {
            *active = false;
            continue;
        }
        if next_render.colors.iter().any(|nc| {
            nc.attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == key)
        }) {
            if arr_ok
                && next_render.colors.iter().any(|nc| {
                    nc.load_action != WMT_LOAD_ACTION_LOAD
                        && nc.attachment.as_ref().is_some_and(|na| {
                            view_covers_subresource(
                                (na, nc.level, nc.slice, nc.depth_plane),
                                (cand_att, col.level, col.slice, col.depth_plane),
                            )
                        })
                })
            {
                downgrade_color_attachment(col);
            }
            *active = false;
        }
    }
    if *depth_active && let Some(cand_att) = render_a.depth.attachment.as_ref() {
        let dk = cand_att.descriptor_ptr();
        if (next_render.dsv_read == dk && (next_render.dsv_readonly_flags & 1) != 0)
            || render_binds_color_or_resolve(next_render, dk)
        {
            *depth_active = false;
        } else if let Some(na) = next_render.depth.attachment.as_ref()
            && na.descriptor_ptr() == dk
        {
            if arr_ok
                && (next_render.dsv_readonly_flags & 1) == 0
                && next_render.depth.load_action != WMT_LOAD_ACTION_LOAD
                && view_covers_subresource(
                    (na, next_render.depth.level, next_render.depth.slice, 0),
                    (cand_att, render_a.depth.level, render_a.depth.slice, 0),
                )
            {
                render_a.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
                render_a.dsv_explicit_discard |= 1;
                crate::count!("#intra-batch/retroactive store discards", 1);
            }
            *depth_active = false;
        }
    }
    if *stencil_active && let Some(cand_att) = render_a.stencil.attachment.as_ref() {
        let sk = cand_att.descriptor_ptr();
        if (next_render.dsv_read == sk && (next_render.dsv_readonly_flags & 2) != 0)
            || render_binds_color_or_resolve(next_render, sk)
        {
            *stencil_active = false;
        } else if let Some(na) = next_render.stencil.attachment.as_ref()
            && na.descriptor_ptr() == sk
        {
            if arr_ok
                && (next_render.dsv_readonly_flags & 2) == 0
                && next_render.stencil.load_action != WMT_LOAD_ACTION_LOAD
                && view_covers_subresource(
                    (na, next_render.stencil.level, next_render.stencil.slice, 0),
                    (cand_att, render_a.stencil.level, render_a.stencil.slice, 0),
                )
            {
                render_a.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
                render_a.dsv_explicit_discard |= 2;
                crate::count!("#intra-batch/retroactive store discards", 1);
            }
            *stencil_active = false;
        }
    }
    true
}

fn render_binds_color_or_resolve(r: &RenderEncoderData, key: *const c_void) -> bool {
    r.colors.iter().any(|c| {
        c.attachment
            .as_ref()
            .is_some_and(|a| a.descriptor_ptr() == key)
            || c.resolve_attachment
                .as_ref()
                .is_some_and(|a| a.descriptor_ptr() == key)
    })
}

fn apply_intra_batch_store_elision<S: AsSubmission>(lists: &[&S]) {
    for (start_l, list_item) in lists.iter().enumerate() {
        let mut cursor = list_item.as_submission().entry;
        while !cursor.is_null() {
            // SAFETY: `cursor` points to a valid `EncoderData` in `lists[start_l]`.
            let enc = unsafe { &*cursor };
            let next_after_a = enc.next;
            if enc.kind != EncoderType::Render {
                cursor = next_after_a;
                continue;
            }
            // SAFETY: `enc.kind == EncoderType::Render` guarantees `RenderEncoderData` exclusively
            // owned by this executing batch; `scan_cur` strictly starts at `next_after_a` (never
            // aliasing `render_a`).
            let render_a = unsafe { &mut *cursor.cast::<RenderEncoderData>() };
            if render_a.suspending_or_resuming {
                cursor = next_after_a;
                continue;
            }
            let mut color_active = core::array::from_fn(|s| {
                let c = &render_a.colors[s];
                c.attachment.is_some()
                    && ((c.store_action == WMT_STORE_ACTION_STORE
                        && c.resolve_attachment.is_none())
                        || c.store_action == WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE)
            });
            let mut depth_active = render_a.depth.attachment.is_some()
                && render_a.depth.store_action == WMT_STORE_ACTION_STORE
                && (render_a.dsv_readonly_flags & 1) == 0
                && (render_a.dsv_explicit_discard & 1) == 0;
            let mut stencil_active = render_a.stencil.attachment.is_some()
                && render_a.stencil.store_action == WMT_STORE_ACTION_STORE
                && (render_a.dsv_readonly_flags & 2) == 0
                && (render_a.dsv_explicit_discard & 2) == 0;

            let mut scan_l = start_l;
            let mut scan_cur = next_after_a;
            let mut scan_after = render_a.base.barriers.max(render_a.base.barriers_last);
            let mut scanned = 0usize;

            while scanned < MAX_CLEAR_FOLD_SCAN
                && (color_active.iter().any(|&a| a) || depth_active || stencil_active)
            {
                let sub = lists[scan_l].as_submission();
                if scan_cur.is_null() {
                    if barrier_unknown(sub, scan_after, u32::MAX) {
                        break;
                    }
                    deactivate_on_key_and_discards(
                        sub,
                        (scan_after, u32::MAX),
                        &sub.trailing_discards,
                        render_a,
                        &mut color_active,
                        &mut depth_active,
                        &mut stencil_active,
                    );
                    scan_l += 1;
                    if scan_l == lists.len() {
                        break;
                    }
                    let next_sub = lists[scan_l].as_submission();
                    deactivate_on_key_and_discards(
                        next_sub,
                        (0, 0),
                        &next_sub.leading_discards,
                        render_a,
                        &mut color_active,
                        &mut depth_active,
                        &mut stencil_active,
                    );
                    if next_sub.leading_hazard_before_first_pass.is_some() {
                        break;
                    }
                    scan_cur = next_sub.entry;
                    scan_after = 0;
                    continue;
                }
                // SAFETY: `scan_cur` points to a distinct later `EncoderData` in `lists[scan_l]`.
                let cur_ref = unsafe { &*scan_cur };
                if cur_ref.kind == EncoderType::Null
                    || (cur_ref.kind == EncoderType::Blit
                        && (cur_ref.timestamp_only || cur_ref.query_resolve_only))
                {
                    scan_cur = cur_ref.next;
                    continue;
                }
                scanned += 1;
                let until = cur_ref.barriers.max(cur_ref.barriers_last);
                if barrier_unknown(sub, scan_after, until) {
                    break;
                }
                deactivate_on_key_and_discards(
                    sub,
                    (scan_after, until),
                    &[],
                    render_a,
                    &mut color_active,
                    &mut depth_active,
                    &mut stencil_active,
                );
                if !(color_active.iter().any(|&a| a) || depth_active || stencil_active) {
                    break;
                }
                match cur_ref.kind {
                    EncoderType::Clear => {
                        // SAFETY: `kind == EncoderType::Clear` guarantees `ClearEncoderData`.
                        let clear = unsafe { &*scan_cur.cast::<ClearEncoderData>() };
                        elide_by_clear(
                            clear,
                            render_a,
                            &mut color_active,
                            &mut depth_active,
                            &mut stencil_active,
                        );
                    }
                    EncoderType::Render => {
                        // SAFETY: `kind == EncoderType::Render` guarantees `RenderEncoderData`.
                        let next_render = unsafe { &*scan_cur.cast::<RenderEncoderData>() };
                        if !elide_by_render(
                            next_render,
                            render_a,
                            &mut color_active,
                            &mut depth_active,
                            &mut stencil_active,
                        ) {
                            break;
                        }
                    }
                    _ => {
                        if !deactivate_on_encoder_uses(
                            cur_ref,
                            scan_cur,
                            render_a,
                            &mut color_active,
                            &mut depth_active,
                            &mut stencil_active,
                        ) {
                            break;
                        }
                    }
                }
                scan_after = until;
                scan_cur = cur_ref.next;
            }
            cursor = next_after_a;
        }
    }
}

#[cfg(test)]
mod tests;
