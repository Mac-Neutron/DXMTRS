//! Command-list submission finalization (`Close`/`Reset`, `d3d12_command_list.cpp:349-365`).

use core::ptr;

use crate::{
    com::{E_FAIL, Hresult, S_OK},
    list::List,
};

/// Finalizes `list`'s [`Submission`](crate::encoder::Submission) on `Close`
///
/// (`d3d12_command_list.cpp:349`).
pub fn finish(list: &mut List) -> Hresult {
    if list.submission.encoder_count < usize::MAX {
        return E_FAIL;
    }
    list.submission.trailing_discards.clear();
    list.submission
        .trailing_discards
        .append(&mut list.discarded_resources);
    if list.allocator.is_null() {
        list.submission.trailing_discardable_render = ptr::null_mut();
        list.submission.encoder_count = 0;
        return S_OK;
    }
    // SAFETY: `list.allocator` points to the active `Allocator` while recording.
    let alloc = unsafe { &mut *list.allocator };
    list.submission.barrier_count = alloc.barrier_calls();
    if !alloc.encoder_current.is_null() {
        alloc.invalidate_current_pass();
    }
    list.submission.trailing_discardable_render = alloc.last_discardable_render;
    match alloc.end_record() {
        Ok((first, count)) => {
            list.submission.entry = first;
            list.submission.encoder_count = count;
            S_OK
        }
        Err(hr) => hr,
    }
}

/// Clears `list`'s [`Submission`](crate::encoder::Submission) on `Reset`
///
/// (`d3d12_command_list.cpp:293-310`).
pub fn reset(list: &mut List) {
    list.submission.entry = ptr::null_mut();
    list.submission.encoder_count = usize::MAX;
    list.submission.barrier_count = 0;
    list.submission.timestamp_resolves.clear();
    list.submission.timestamps = false;
    list.submission.custom_resolves = false;
    list.submission.barrier_names.clear();
    list.submission.barrier_opaque.clear();
    list.submission.barrier_transitions.clear();
    list.submission.barrier_aliasing.clear();
    list.submission.barrier_events.clear();
    list.submission.leading_discards.clear();
    list.submission.had_boundary_hazard_barrier = false;
    list.submission.leading_hazard_before_first_pass = None;
    list.submission.trailing_discardable_render = ptr::null_mut();
    list.submission.trailing_discards.clear();
    list.discarded_resources.clear();
    list.pending_resolves.clear();
}

#[cfg(test)]
mod tests;
