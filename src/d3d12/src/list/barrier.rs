//! `ResourceBarrier` and enhanced `Barrier` classification (`d3d12_command_list.cpp:1221, 2423`).

use core::{ffi::c_void, ptr, slice};
use std::sync::Arc;

use dxmt_core::{
    format,
    settings::{Flags, settings},
};
use winemetal_wire::{
    WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES, WMT_TEXTURE_USAGE_SHADER_WRITE,
};

use crate::{
    abi::{
        barrier::{
            BarrierGroup, D3D12_BARRIER_TYPE_BUFFER, D3D12_BARRIER_TYPE_GLOBAL,
            D3D12_BARRIER_TYPE_TEXTURE, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
            D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY, D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_DEPTH_READ, D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
            D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, D3D12_TEXTURE_BARRIER_FLAG_DISCARD,
            ResourceBarrier,
        },
        resource::{
            D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        },
    },
    allocator::Allocator,
    encoder::{
        AliasingBarrier, BarrierEvent, BarrierEventKind, BarrierOpacity, DiscardedSubresource,
        EncoderData, EncoderType, PlacedRange,
    },
    list::List,
    resource::Resource,
    resource_math::decompose_subresource,
};

const READ_ONLY_STATES: u32 = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
    | D3D12_RESOURCE_STATE_INDEX_BUFFER
    | D3D12_RESOURCE_STATE_DEPTH_READ
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    | D3D12_RESOURCE_STATE_COPY_SOURCE
    | D3D12_RESOURCE_STATE_RESOLVE_SOURCE
    | D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE;

const fn read_only(state: u32) -> bool {
    state != D3D12_RESOURCE_STATE_COMMON && (state & !READ_ONLY_STATES) == 0
}

const fn write_ends(state: u32) -> bool {
    state == D3D12_RESOURCE_STATE_RENDER_TARGET
        || state == D3D12_RESOURCE_STATE_DEPTH_WRITE
        || state == D3D12_RESOURCE_STATE_COPY_DEST
        || state == D3D12_RESOURCE_STATE_RESOLVE_DEST
}

const COMPUTE_RELEVANT_STATES: u32 = D3D12_RESOURCE_STATE_UNORDERED_ACCESS
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;

const fn state_needs_compute_barrier(before: u32, after: u32) -> bool {
    before == D3D12_RESOURCE_STATE_COMMON
        || after == D3D12_RESOURCE_STATE_COMMON
        || ((before | after) & COMPUTE_RELEVANT_STATES) != 0
}

/// Returns the Metal compute barrier scope bitmask for `raw` (`Resource` or null).
///
/// # Safety
///
/// If non-null, `raw` must point to a valid [`Resource`].
unsafe fn resource_compute_scope(raw: *const c_void) -> u8 {
    if raw.is_null() {
        return WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES;
    }
    // SAFETY: `raw` is non-null and points to a valid `Resource`.
    let r = unsafe { &*raw.cast::<Resource>() };
    r.buffer.as_ref().map_or_else(
        || {
            if r.texture.is_some() {
                WMT_BARRIER_SCOPE_TEXTURES
            } else {
                WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES
            }
        },
        |buf| {
            if buf.has_texel_views() {
                WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES
            } else {
                WMT_BARRIER_SCOPE_BUFFERS
            }
        },
    )
}

/// `ResourceKey` (`d3d12_command_list.cpp:138-146`).
///
/// # Safety
///
/// If non-null, `raw` must point to a valid [`Resource`].
unsafe fn resource_key(raw: *const c_void) -> *const c_void {
    if raw.is_null() {
        return ptr::null();
    }
    // SAFETY: `raw` is non-null and points to a valid `Resource`.
    let r = unsafe { &*raw.cast::<Resource>() };
    if let Some(tex) = r.texture.as_ref() {
        return Arc::as_ptr(tex).cast::<c_void>();
    }
    if let Some(buf) = r.buffer.as_ref() {
        return Arc::as_ptr(buf).cast::<c_void>();
    }
    ptr::null()
}

/// Returns `true` when `alloc` has already recorded at least one non-null, non-timestamp encoder.
fn has_real_encoder_recorded(alloc: &Allocator) -> bool {
    let is_real = |enc: *mut EncoderData| -> bool {
        if enc.is_null() {
            return false;
        }
        // SAFETY: `enc` is a live `EncoderData` node on `alloc`.
        let e = unsafe { &*enc };
        e.kind != EncoderType::Null && !(e.kind == EncoderType::Blit && e.timestamp_only)
    };
    if is_real(alloc.encoder_current) {
        return true;
    }
    let mut cur = alloc.encoder_first;
    while !cur.is_null() {
        if is_real(cur) {
            return true;
        }
        // SAFETY: `cur` is a live `EncoderData` node on `alloc`.
        cur = unsafe { (*cur).next };
    }
    false
}

/// Placed-heap byte range of `raw` (`PlacedRange::EMPTY` for null or committed resources).
///
/// # Safety
///
/// If non-null, `raw` must point to a valid [`Resource`].
const unsafe fn resource_placed_range(raw: *const c_void) -> PlacedRange {
    if raw.is_null() {
        return PlacedRange::EMPTY;
    }
    // SAFETY: `raw` is non-null and points to a valid `Resource`.
    unsafe { &*raw.cast::<Resource>() }.placed_range()
}

/// `ID3D12GraphicsCommandList::ResourceBarrier` (`d3d12_command_list.cpp:1352`).
///
/// # Safety
///
/// `this` and `barriers` are caller-supplied pointers.
pub unsafe fn resource_barrier(this: *mut c_void, num_barriers: u32, barriers: *const c_void) {
    crate::scope!("list.ResourceBarrier");
    crate::count!("#resource barriers", u64::from(num_barriers));
    if this.is_null() || (num_barriers > 0 && barriers.is_null()) {
        return;
    }
    // SAFETY: `this` is a non-null `List` pointer.
    let list = unsafe { &mut *this.cast::<List>() };
    let slice = if num_barriers == 0 {
        &[]
    } else {
        // SAFETY: `barriers` points to `num_barriers` contiguous `ResourceBarrier` entries.
        unsafe { slice::from_raw_parts(barriers.cast::<ResourceBarrier>(), num_barriers as usize) }
    };

    let precise = settings().enabled(Flags::BARRIER_PRECISE);
    let mut join = false;
    let mut opaque: Option<BarrierOpacity> = None;
    let mut compute_scope: u8 = 0;
    list.barrier_scratch.clear();
    let open_compute = if precise && !list.allocator.is_null() {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &*list.allocator };
        if !alloc.encoder_current.is_null()
            // SAFETY: `alloc.encoder_current` is a live `EncoderData` node on `alloc`.
            && unsafe { (*alloc.encoder_current).kind } == EncoderType::Compute
        {
            // SAFETY: `alloc.encoder_current` remains live for the read-only loop below.
            Some(unsafe { &*alloc.encoder_current })
        } else {
            None
        }
    } else {
        None
    };

    for b in slice {
        if join
            && opaque.is_some_and(|o| o >= BarrierOpacity::ALWAYS)
            && (!precise
                || compute_scope == (WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES))
        {
            break;
        }
        if (b.flags & D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY) != 0 {
            continue;
        }
        let key = if b.r#type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION {
            // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION` selects `transition`.
            let tr = unsafe { &*b.barrier.transition };
            // SAFETY: `tr.resource` is null or a valid `Resource`.
            unsafe { resource_key(tr.resource.cast_const()) }
        } else {
            ptr::null()
        };
        let end_only = (b.flags & D3D12_RESOURCE_BARRIER_FLAG_END_ONLY) != 0;
        let split_opaque = end_only && !precise;
        let simultaneous = if key.is_null() || split_opaque {
            false
        } else {
            // SAFETY: `key` is non-null, so `b` is a transition barrier with a non-null `Resource`.
            let tr = unsafe { &*b.barrier.transition };
            // SAFETY: `tr.resource` is a non-null `Resource`.
            let res = unsafe { &*tr.resource.cast::<Resource>() };
            (res.desc_scoped().flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS) != 0
        };
        if key.is_null() || split_opaque || simultaneous {
            join = true;
            if precise {
                compute_scope |= match b.r#type {
                    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                        // SAFETY: `b.r#type == TRANSITION` selects `transition`.
                        let tr = unsafe { &*b.barrier.transition };
                        if state_needs_compute_barrier(tr.state_before, tr.state_after) {
                            // SAFETY: `tr.resource` is null or a valid `Resource`.
                            unsafe { resource_compute_scope(tr.resource.cast_const()) }
                        } else {
                            0
                        }
                    }
                    D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                        // SAFETY: `b.r#type == UAV` selects `uav`.
                        let uav = unsafe { &*b.barrier.uav };
                        // SAFETY: `uav.resource` is null or a valid `Resource`.
                        unsafe { resource_compute_scope(uav.resource.cast_const()) }
                    }
                    _ => {
                        // SAFETY: `b.r#type == ALIASING` selects `aliasing`.
                        let al = unsafe { &*b.barrier.aliasing };
                        // SAFETY: `al.resource_before` is null or a valid `Resource`.
                        let scope_before =
                            unsafe { resource_compute_scope(al.resource_before.cast_const()) };
                        // SAFETY: `al.resource_after` is null or a valid `Resource`.
                        let scope_after =
                            unsafe { resource_compute_scope(al.resource_after.cast_const()) };
                        scope_before | scope_after
                    }
                };
            } else {
                compute_scope = WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES;
            }
            let aliasing_with_after = b.r#type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING && {
                // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING` selects `aliasing`.
                let al = unsafe { &*b.barrier.aliasing };
                !al.resource_after.is_null()
            };
            let why = if b.r#type == D3D12_RESOURCE_BARRIER_TYPE_UAV {
                BarrierOpacity::UavBarrier
            } else if aliasing_with_after {
                BarrierOpacity::Aliasing
            } else if split_opaque {
                BarrierOpacity::SplitEnd
            } else if key.is_null() {
                BarrierOpacity::Unknown
            } else {
                BarrierOpacity::Simultaneous
            };
            opaque = Some(opaque.map_or(why, |prev| prev.max(why)));
            continue;
        }
        // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION` selects `transition`.
        let tr = unsafe { &*b.barrier.transition };
        let before = tr.state_before;
        let after = tr.state_after;
        if read_only(before) && read_only(after) {
            continue;
        }
        if !precise {
            compute_scope = WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES;
        } else if state_needs_compute_barrier(before, after) {
            let written_in_compute = open_compute.is_none_or(|enc| {
                ((before | after) & D3D12_RESOURCE_STATE_UNORDERED_ACCESS) != 0
                    || before == D3D12_RESOURCE_STATE_COMMON
                    || enc.writes_unknown
                    || enc.writes[..usize::from(enc.write_count)].contains(&key)
            });
            if written_in_compute {
                // SAFETY: `tr.resource` is a non-null `Resource`.
                compute_scope |= unsafe { resource_compute_scope(tr.resource.cast_const()) };
            }
        }
        if ((before | after) & D3D12_RESOURCE_STATE_UNORDERED_ACCESS) != 0 {
            opaque = Some(opaque.map_or(BarrierOpacity::UavState, |prev| {
                prev.max(BarrierOpacity::UavState)
            }));
        }
        if (before == D3D12_RESOURCE_STATE_COMMON || after == D3D12_RESOURCE_STATE_COMMON)
            && !precise
        {
            opaque = Some(opaque.map_or(BarrierOpacity::Common, |prev| {
                prev.max(BarrierOpacity::Common)
            }));
        }
        if write_ends(before) && after == D3D12_RESOURCE_STATE_COMMON && precise {
            list.barrier_scratch.push(key);
            continue;
        }
        if !write_ends(before) || after == D3D12_RESOURCE_STATE_COMMON {
            join = true;
            continue;
        }
        list.barrier_scratch.push(key);
    }

    let call = if list.allocator.is_null() {
        list.submission.barrier_count += 1;
        list.submission.barrier_count
    } else {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &mut *list.allocator };
        alloc.barrier(join, &list.barrier_scratch);
        if alloc.encoder_current.is_null() {
            list.inside_render_pass = false;
        }
        if compute_scope != 0 && settings().enabled(Flags::CONCURRENT_COMPUTE) {
            alloc.compute_memory_barrier(compute_scope);
        }
        alloc.barrier_calls()
    };
    if let Some(why) = opaque {
        list.submission.barrier_opaque.push((call, why));
    }
    let mut clear_discardable_render = false;
    for b in slice {
        match b.r#type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION` selects `transition`.
                let tr = unsafe { &*b.barrier.transition };
                // SAFETY: `tr.resource` is null or a valid `Resource`.
                let key = unsafe { resource_key(tr.resource.cast_const()) };
                let begin_only = (b.flags & D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY) != 0;
                let end_only = (b.flags & D3D12_RESOURCE_BARRIER_FLAG_END_ONLY) != 0;
                let simultaneous = if key.is_null() || begin_only || (end_only && !precise) {
                    false
                } else {
                    // SAFETY: `key` is non-null, so `tr.resource` is a non-null `Resource`.
                    let res = unsafe { &*tr.resource.cast::<Resource>() };
                    (res.desc_scoped().flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS) != 0
                };
                let is_texture = !key.is_null() && {
                    // SAFETY: `key` is non-null, so `tr.resource` is a non-null `Resource`.
                    unsafe {
                        (*tr.resource.cast::<Resource>()).desc_scoped().dimension
                            != D3D12_RESOURCE_DIMENSION_BUFFER
                    }
                };
                list.submission.barrier_names.push((call, key));
                if !begin_only {
                    if (key.is_null() || is_texture)
                        && (tr.state_after == D3D12_RESOURCE_STATE_COMMON
                            || (tr.state_after
                                & (READ_ONLY_STATES | D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
                                != 0)
                    {
                        clear_discardable_render = true;
                    }
                    list.submission.barrier_transitions.push((
                        call,
                        key,
                        tr.state_before,
                        tr.state_after,
                    ));
                    let (kind, ev_compute_scope) = if end_only && !precise {
                        (
                            BarrierEventKind::Opaque {
                                opacity: BarrierOpacity::SplitEnd,
                            },
                            WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
                        )
                    } else if key.is_null() {
                        (
                            BarrierEventKind::Opaque {
                                opacity: BarrierOpacity::Unknown,
                            },
                            WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
                        )
                    } else {
                        let ev_scope =
                            if state_needs_compute_barrier(tr.state_before, tr.state_after) {
                                // SAFETY: `tr.resource` is null or a valid `Resource`.
                                unsafe { resource_compute_scope(tr.resource.cast_const()) }
                            } else {
                                0
                            };
                        let kind = if simultaneous {
                            BarrierEventKind::SimultaneousTransition {
                                key,
                                before: tr.state_before,
                                after: tr.state_after,
                                all_subresources: tr.subresource
                                    == D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                is_texture,
                            }
                        } else {
                            BarrierEventKind::Transition {
                                key,
                                before: tr.state_before,
                                after: tr.state_after,
                                all_subresources: tr.subresource
                                    == D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                is_texture,
                            }
                        };
                        (kind, ev_scope)
                    };
                    list.submission.barrier_events.push(BarrierEvent {
                        barrier_id: call,
                        kind,
                        compute_scope: ev_compute_scope,
                    });
                }
                if key.is_null() {
                    list.discarded_resources.clear();
                } else {
                    list.discarded_resources.retain(|d| d.tex_ptr != key);
                }
            }
            D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_UAV` selects `uav`.
                let uav = unsafe { &*b.barrier.uav };
                // SAFETY: `uav.resource` is null or a valid `Resource`.
                let key = unsafe { resource_key(uav.resource.cast_const()) };
                let (is_texture, simultaneous) = if key.is_null() {
                    (true, true)
                } else {
                    // SAFETY: `key` is non-null, so `uav.resource` is a non-null `Resource`.
                    let desc = unsafe { (*uav.resource.cast::<Resource>()).desc_scoped() };
                    (
                        desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER,
                        (desc.flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS) != 0,
                    )
                };
                if key.is_null() || is_texture {
                    clear_discardable_render = true;
                }
                if !key.is_null() {
                    list.submission.barrier_names.push((call, key));
                }
                // SAFETY: `uav.resource` is null or a valid `Resource`.
                let uav_scope = unsafe { resource_compute_scope(uav.resource.cast_const()) };
                list.submission.barrier_events.push(BarrierEvent {
                    barrier_id: call,
                    kind: BarrierEventKind::Uav { key, simultaneous },
                    compute_scope: uav_scope,
                });
                if key.is_null() {
                    list.discarded_resources.clear();
                } else {
                    list.discarded_resources.retain(|d| d.tex_ptr != key);
                }
            }
            _ => {
                clear_discardable_render = true;
                // SAFETY: `b.r#type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING` selects `aliasing`.
                let al = unsafe { &*b.barrier.aliasing };
                let before_key = if al.resource_before.is_null() {
                    ptr::null()
                } else {
                    // SAFETY: `al.resource_before` is a non-null `Resource`.
                    unsafe { resource_key(al.resource_before.cast_const()) }
                };
                let after_key = if al.resource_after.is_null() {
                    ptr::null()
                } else {
                    // SAFETY: `al.resource_after` is a non-null `Resource`.
                    unsafe { resource_key(al.resource_after.cast_const()) }
                };
                // SAFETY: `al.resource_before` and `al.resource_after` are null or valid `Resource`s.
                let before_range =
                    unsafe { resource_placed_range(al.resource_before.cast_const()) };
                // SAFETY: `al.resource_after` is null or a valid `Resource`.
                let after_range = unsafe { resource_placed_range(al.resource_after.cast_const()) };

                if before_key.is_null() || after_key.is_null() {
                    list.discarded_resources.clear();
                } else {
                    list.discarded_resources
                        .retain(|d| d.tex_ptr != before_key && d.tex_ptr != after_key);
                }

                if before_key.is_null() && after_key.is_null() {
                    list.submission.barrier_names.push((call, ptr::null()));
                    list.submission.barrier_events.push(BarrierEvent {
                        barrier_id: call,
                        kind: BarrierEventKind::Opaque {
                            opacity: BarrierOpacity::Unknown,
                        },
                        compute_scope: WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
                    });
                } else {
                    list.submission.barrier_aliasing.push(AliasingBarrier {
                        call,
                        before: before_key,
                        after: after_key,
                        before_range,
                        after_range,
                    });
                    let (kind, al_scope) = if after_key.is_null() {
                        (
                            BarrierEventKind::Opaque {
                                opacity: BarrierOpacity::Unknown,
                            },
                            WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
                        )
                    } else {
                        // SAFETY: `after_key` is non-null, so `al.resource_after` is a non-null
                        // `Resource`.
                        let after_flags =
                            unsafe { (*al.resource_after.cast::<Resource>()).desc_scoped().flags };
                        if (after_flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS) != 0 {
                            (
                                BarrierEventKind::Opaque {
                                    opacity: BarrierOpacity::Simultaneous,
                                },
                                WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
                            )
                        } else {
                            // SAFETY: `al.resource_before` is null or a valid `Resource`.
                            let scope_before =
                                unsafe { resource_compute_scope(al.resource_before.cast_const()) };
                            // SAFETY: `al.resource_after` is a non-null `Resource`.
                            let scope_after =
                                unsafe { resource_compute_scope(al.resource_after.cast_const()) };
                            (
                                BarrierEventKind::Aliasing {
                                    before_key,
                                    after_key,
                                    after_uav: (after_flags
                                        & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
                                        != 0,
                                },
                                scope_before | scope_after,
                            )
                        }
                    };
                    list.submission.barrier_events.push(BarrierEvent {
                        barrier_id: call,
                        kind,
                        compute_scope: al_scope,
                    });
                }
            }
        }
    }
    if clear_discardable_render {
        let no_real_encoder = if list.allocator.is_null() {
            list.submission.entry.is_null()
        } else {
            // SAFETY: `list.allocator` is a valid `Allocator` while recording.
            let alloc = unsafe { &mut *list.allocator };
            alloc.last_discardable_render = ptr::null_mut();
            alloc.open_render_hazard = !alloc.encoder_current.is_null();
            !has_real_encoder_recorded(alloc)
        };
        if no_real_encoder {
            list.submission.had_boundary_hazard_barrier = true;
            list.submission
                .leading_hazard_before_first_pass
                .get_or_insert(call);
        }
    }
    if !list.allocator.is_null() && list.discarded_resources.is_empty() {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &mut *list.allocator };
        alloc.discard_tracking = false;
        alloc.discard_purges.clear();
    }
}

/// Purge stale discard hints on enhanced barrier targets (including `SYNC_NONE` transitions).
///
/// # Safety
///
/// Every group's `barriers` pointer must remain valid for `num_barriers` elements.
unsafe fn purge_discarded_enhanced(list: &mut List, groups: &[BarrierGroup]) {
    if list.discarded_resources.is_empty() {
        return;
    }
    for group in groups {
        match group.r#type {
            D3D12_BARRIER_TYPE_TEXTURE if group.num_barriers > 0 => {
                // SAFETY: `group.r#type == D3D12_BARRIER_TYPE_TEXTURE` selects `texture_barriers`.
                let ptr = unsafe { group.barriers.texture_barriers };
                if ptr.is_null() {
                    list.discarded_resources.clear();
                    return;
                }
                // SAFETY: `ptr` points to `group.num_barriers` valid `TextureBarrier` entries.
                let items = unsafe { slice::from_raw_parts(ptr, group.num_barriers as usize) };
                for tb in items {
                    // SAFETY: `tb.resource` is null or a valid `Resource`.
                    let key = unsafe { resource_key(tb.resource.cast_const()) };
                    if key.is_null() {
                        list.discarded_resources.clear();
                        return;
                    }
                    list.discarded_resources.retain(|d| d.tex_ptr != key);
                }
            }
            D3D12_BARRIER_TYPE_BUFFER if group.num_barriers > 0 => {
                // SAFETY: `group.r#type == D3D12_BARRIER_TYPE_BUFFER` selects `buffer_barriers`.
                let ptr = unsafe { group.barriers.buffer_barriers };
                if ptr.is_null() {
                    list.discarded_resources.clear();
                    return;
                }
                // SAFETY: `ptr` points to `group.num_barriers` valid `BufferBarrier` entries.
                let items = unsafe { slice::from_raw_parts(ptr, group.num_barriers as usize) };
                if items.iter().any(|bb| bb.resource.is_null()) {
                    list.discarded_resources.clear();
                    return;
                }
            }
            D3D12_BARRIER_TYPE_GLOBAL if group.num_barriers > 0 => {
                list.discarded_resources.clear();
                return;
            }
            D3D12_BARRIER_TYPE_TEXTURE | D3D12_BARRIER_TYPE_BUFFER | D3D12_BARRIER_TYPE_GLOBAL => {}
            _ => {
                list.discarded_resources.clear();
                return;
            }
        }
    }
}

/// Record load-side TBDR `DONT_CARE` hints for full-texture enhanced `DISCARD` barriers.
///
/// # Safety
///
/// Every group's `barriers` pointer must remain valid for `num_barriers` elements.
unsafe fn record_discard_enhanced(list: &mut List, groups: &[BarrierGroup]) {
    if !settings().enabled(Flags::DISCARD_LOAD_STORE) || !settings().enabled(Flags::BARRIER_PRECISE)
    {
        return;
    }
    let mut added = false;
    for group in groups {
        if group.r#type != D3D12_BARRIER_TYPE_TEXTURE || group.num_barriers == 0 {
            continue;
        }
        // SAFETY: `group.r#type == D3D12_BARRIER_TYPE_TEXTURE` selects `texture_barriers`.
        let ptr = unsafe { group.barriers.texture_barriers };
        if ptr.is_null() {
            continue;
        }
        // SAFETY: `ptr` points to `group.num_barriers` valid `TextureBarrier` entries.
        let items = unsafe { slice::from_raw_parts(ptr, group.num_barriers as usize) };
        for tb in items {
            if tb.resource.is_null() || (tb.flags & D3D12_TEXTURE_BARRIER_FLAG_DISCARD) == 0 {
                continue;
            }
            // SAFETY: `tb.resource` is non-null and points to a valid `Resource`.
            let res = unsafe { &*tb.resource.cast::<Resource>() };
            let Some(tex) = res.texture.as_ref() else {
                continue;
            };
            let sr = &tb.subresources;
            let covers_all = (sr.index_or_first_mip_level == 0xffff_ffff && sr.num_mip_levels == 0)
                || {
                    let mip_levels = if res.desc.mip_levels == 0 {
                        decompose_subresource(&res.desc, 0).mip_levels.max(1)
                    } else {
                        u32::from(res.desc.mip_levels)
                    };
                    let array_size = if res.desc.dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                        1
                    } else {
                        u32::from(res.desc.depth_or_array_size).max(1)
                    };
                    let planes =
                        u32::from(format::query_dxgi(res.desc.format).1.planar_count).max(1);
                    sr.index_or_first_mip_level == 0
                        && sr.num_mip_levels >= mip_levels
                        && sr.first_array_slice == 0
                        && sr.num_array_slices >= array_size
                        && sr.first_plane == 0
                        && sr.num_planes >= planes
                };
            if !covers_all {
                continue;
            }
            let tex_ptr = Arc::as_ptr(tex).cast::<c_void>();
            if list
                .discarded_resources
                .iter()
                .any(|d| d.tex_ptr == tex_ptr && d.all)
            {
                continue;
            }
            let allow_uav = (tex.info().usage() & WMT_TEXTURE_USAGE_SHADER_WRITE) != 0;
            list.discarded_resources.push(DiscardedSubresource {
                tex_ptr,
                mip: 0,
                slice: 0,
                plane: 0,
                all: true,
                allow_uav,
            });
            added = true;
        }
    }
    if added && !list.allocator.is_null() {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &mut *list.allocator };
        alloc.discard_tracking = true;
    }
}

/// `ID3D12GraphicsCommandList7::Barrier` (`d3d12_command_list.cpp:2423`).
///
/// # Safety
///
/// `this` and `barrier_groups` are caller-supplied pointers.
pub unsafe fn barrier(this: *mut c_void, num_barrier_groups: u32, barrier_groups: *const c_void) {
    crate::scope!("list.Barrier");
    if this.is_null() || num_barrier_groups == 0 || barrier_groups.is_null() {
        return;
    }
    // SAFETY: `this` is a live `List` pointer.
    let list = unsafe { &mut *this.cast::<List>() };
    let mut legacy = core::mem::take(&mut list.legacy_barriers);
    legacy.clear();
    if settings().enabled(Flags::BARRIER_PRECISE) {
        // SAFETY: `barrier_groups` points to `num_barrier_groups` `BarrierGroup` entries whose
        // nested barrier arrays are valid for the duration of the call.
        unsafe {
            crate::barrier::precise_legacy_barriers(
                num_barrier_groups,
                barrier_groups.cast::<BarrierGroup>(),
                &mut legacy,
            );
        }
    } else {
        // SAFETY: `barrier_groups` points to `num_barrier_groups` `BarrierGroup` entries whose
        // nested barrier arrays are valid for the duration of the call.
        unsafe {
            crate::barrier::legacy_barriers(
                num_barrier_groups,
                barrier_groups.cast::<BarrierGroup>(),
                &mut legacy,
            );
        }
    }
    if !legacy.is_empty() {
        // SAFETY: `this` is valid and `legacy` holds `legacy.len()` contiguous `ResourceBarrier`
        // entries.
        unsafe {
            resource_barrier(
                this,
                u32::try_from(legacy.len()).unwrap_or(u32::MAX),
                legacy.as_ptr().cast(),
            );
        }
    } else if !list.allocator.is_null() {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &mut *list.allocator };
        alloc.last_discardable_render = ptr::null_mut();
        alloc.open_render_hazard = !alloc.encoder_current.is_null();
        if !has_real_encoder_recorded(alloc) {
            list.submission.had_boundary_hazard_barrier = true;
            list.submission
                .leading_hazard_before_first_pass
                .get_or_insert_with(|| alloc.barrier_calls());
        }
    }
    // SAFETY: `barrier_groups` points to `num_barrier_groups` contiguous `BarrierGroup` items.
    let groups = unsafe {
        slice::from_raw_parts(
            barrier_groups.cast::<BarrierGroup>(),
            num_barrier_groups as usize,
        )
    };
    // SAFETY: nested barrier arrays in `groups` are valid for the duration of this call.
    unsafe { purge_discarded_enhanced(list, groups) };
    if !list.allocator.is_null() && list.discarded_resources.is_empty() {
        // SAFETY: `list.allocator` is a valid `Allocator` while recording.
        let alloc = unsafe { &mut *list.allocator };
        alloc.discard_tracking = false;
        alloc.discard_purges.clear();
    }
    // SAFETY: nested barrier arrays in `groups` are valid for the duration of this call.
    unsafe { record_discard_enhanced(list, groups) };
    // Keep the allocation for the next enhanced barrier on this list.
    list.legacy_barriers = legacy;
}

#[cfg(test)]
mod tests;
