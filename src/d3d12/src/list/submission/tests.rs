use core::ptr;

use super::*;
use crate::{
    abi::vtbl::ID3D12CommandAllocatorVtbl,
    allocator::{Allocator, cast_allocator, create_command_allocator},
    com::{E_FAIL, IID_ID3D12_COMMAND_ALLOCATOR, S_OK},
    encoder::{AliasingBarrier, BarrierOpacity, PlacedRange, TimestampResolve},
    list::{List, state},
};

#[test]
fn fields_as_cpp() {
    let mut list = List::new_closed(ptr::null_mut());

    // Reset initializes the recording submission state (`encoder_count = usize::MAX`).
    reset(&mut list);
    assert!(list.submission.entry.is_null());
    assert_eq!(list.submission.encoder_count, usize::MAX);
    assert_eq!(list.submission.barrier_count, 0);
    assert!(!list.submission.timestamps);
    assert!(!list.submission.custom_resolves);
    assert_eq!(list.submission.timestamp_resolves.len(), 0);
    assert_eq!(list.submission.barrier_names.len(), 0);
    assert_eq!(list.submission.barrier_opaque.len(), 0);
    assert_eq!(list.submission.barrier_transitions.len(), 0);
    assert_eq!(list.submission.barrier_aliasing.len(), 0);
    assert_eq!(list.submission.barrier_events.len(), 0);

    // Populate fields as command recording does.
    list.submission.timestamps = true;
    list.submission.custom_resolves = true;
    list.submission.timestamp_resolves.push(TimestampResolve {
        samples: 1,
        start: 0,
        count: 2,
        dst: ptr::null_mut(),
        aliases: vec![(0, 1)],
        values: None,
        values_base: 0,
    });
    list.submission.barrier_names.push((0, ptr::null()));
    list.submission
        .barrier_opaque
        .push((0, BarrierOpacity::UavBarrier));
    list.submission
        .barrier_transitions
        .push((1, ptr::null(), 0x10, 0x20));
    list.submission.barrier_aliasing.push(AliasingBarrier {
        call: 1,
        before: ptr::null(),
        after: ptr::null(),
        before_range: PlacedRange::EMPTY,
        after_range: PlacedRange::EMPTY,
    });
    list.submission
        .barrier_events
        .push(crate::encoder::BarrierEvent {
            barrier_id: 1,
            kind: crate::encoder::BarrierEventKind::Opaque {
                opacity: BarrierOpacity::UavBarrier,
            },
            compute_scope: 0,
        });

    // First `finish` succeeds and marks the submission closed; a second `finish` returns `E_FAIL`.
    assert_eq!(finish(&mut list), S_OK);
    assert!(list.submission.encoder_count < usize::MAX);
    assert_eq!(finish(&mut list), E_FAIL);

    // `reset` clears all submission vectors and flags and re-opens recording.
    reset(&mut list);
    assert!(list.submission.entry.is_null());
    assert_eq!(list.submission.encoder_count, usize::MAX);
    assert_eq!(list.submission.barrier_count, 0);
    assert!(!list.submission.timestamps);
    assert!(!list.submission.custom_resolves);
    assert_eq!(list.submission.timestamp_resolves.len(), 0);
    assert_eq!(list.submission.barrier_names.len(), 0);
    assert_eq!(list.submission.barrier_opaque.len(), 0);
    assert_eq!(list.submission.barrier_transitions.len(), 0);
    assert_eq!(list.submission.barrier_aliasing.len(), 0);
    assert_eq!(list.submission.barrier_events.len(), 0);
}

#[test]
fn command_list_reset_clears_barrier_aliasing_and_barrier_events_across_frame_replay() {
    #[repr(C)]
    struct RawAlloc {
        vtbl: *const ID3D12CommandAllocatorVtbl,
    }
    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `raw_alloc` and `iid` are valid stack pointers for test allocator creation.
    let alloc_hr = unsafe {
        create_command_allocator(
            ptr::null_mut(),
            0,
            (&raw const iid).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(alloc_hr, S_OK);
    // SAFETY: `raw_alloc` was just returned by `create_command_allocator`.
    let alloc: *mut Allocator = unsafe { cast_allocator(raw_alloc) }.expect("valid test allocator");
    let mut list = List::new_closed(ptr::null_mut());

    // Frame 1: record onto closed list after initial reset, including barrier_aliasing + barrier_events.
    // SAFETY: `list` and `alloc` are valid test objects.
    let reset_hr = unsafe { state::reset((&raw mut *list).cast(), alloc.cast(), ptr::null_mut()) };
    assert_eq!(reset_hr, S_OK);
    let key_a = core::ptr::without_provenance::<core::ffi::c_void>(0x1111_0001);
    let key_b = core::ptr::without_provenance::<core::ffi::c_void>(0x2222_0002);
    list.submission
        .barrier_transitions
        .push((2, key_a, 0x04, 0x2000));
    list.submission.barrier_aliasing.push(AliasingBarrier {
        call: 1,
        before: key_a,
        after: key_b,
        before_range: PlacedRange::EMPTY,
        after_range: PlacedRange::EMPTY,
    });
    list.submission
        .barrier_events
        .push(crate::encoder::BarrierEvent {
            barrier_id: 1,
            kind: crate::encoder::BarrierEventKind::Opaque {
                opacity: BarrierOpacity::Aliasing,
            },
            compute_scope: 0,
        });
    // SAFETY: `list` is open and valid.
    assert_eq!(unsafe { state::close((&raw mut *list).cast()) }, S_OK);
    assert_eq!(list.submission.barrier_transitions.len(), 1);
    assert_eq!(list.submission.barrier_aliasing.len(), 1);
    assert_eq!(list.submission.barrier_events.len(), 1);

    // Allocator::Reset + List::Reset for Frame 2 must clear `barrier_transitions`,
    // `barrier_aliasing`, and `barrier_events`.
    // SAFETY: `raw_alloc` is a valid `Allocator` COM object.
    let vtbl = unsafe { (*raw_alloc.cast::<RawAlloc>()).vtbl };
    // SAFETY: `vtbl` points to the static allocator vtable.
    let reset_fn = unsafe { (*vtbl).reset };
    // SAFETY: `raw_alloc` is closed and valid for reset.
    assert_eq!(unsafe { reset_fn(raw_alloc) }, S_OK);
    // SAFETY: `list` and `alloc` are valid test objects.
    let reset_hr = unsafe { state::reset((&raw mut *list).cast(), alloc.cast(), ptr::null_mut()) };
    assert_eq!(reset_hr, S_OK);
    assert!(
        list.submission.barrier_transitions.is_empty(),
        "List::Reset must clear barrier_transitions"
    );
    assert!(
        list.submission.barrier_aliasing.is_empty(),
        "List::Reset must clear barrier_aliasing"
    );
    assert!(
        list.submission.barrier_events.is_empty(),
        "List::Reset must clear barrier_events"
    );

    // Frame 2: record a fresh event and close cleanly without Frame 1 replay.
    list.submission
        .barrier_events
        .push(crate::encoder::BarrierEvent {
            barrier_id: 1,
            kind: crate::encoder::BarrierEventKind::Uav {
                key: key_a,
                simultaneous: false,
            },
            compute_scope: 0,
        });
    // SAFETY: `list` is open and valid.
    assert_eq!(unsafe { state::close((&raw mut *list).cast()) }, S_OK);
    assert_eq!(list.submission.barrier_events.len(), 1);
    assert!(matches!(
        list.submission.barrier_events[0].kind,
        crate::encoder::BarrierEventKind::Uav { .. }
    ));

    drop(list);
    // SAFETY: `raw_alloc` is a valid `ID3D12CommandAllocator` pointer.
    let vtbl = unsafe { (*raw_alloc.cast::<RawAlloc>()).vtbl };
    // SAFETY: `vtbl` is valid and `raw_alloc` has refcount 1.
    let release_fn = unsafe { (*vtbl).release };
    // SAFETY: `raw_alloc` is live with refcount 1.
    let rem = unsafe { release_fn(raw_alloc) };
    assert_eq!(rem, 0);
}

#[test]
fn state_close_populates_trailing_discards_and_trailing_discardable_render() {
    #[repr(C)]
    struct RawAlloc {
        vtbl: *const ID3D12CommandAllocatorVtbl,
    }
    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `raw_alloc` and `iid` are valid stack locals.
    let alloc_hr = unsafe {
        create_command_allocator(
            ptr::null_mut(),
            0,
            (&raw const iid).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(alloc_hr, S_OK);
    // SAFETY: `raw_alloc` was returned by `create_command_allocator`.
    let alloc: *mut Allocator = unsafe { cast_allocator(raw_alloc) }.expect("valid test allocator");
    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` and `alloc` are valid test objects.
    let reset_hr = unsafe { state::reset((&raw mut *list).cast(), alloc.cast(), ptr::null_mut()) };
    assert_eq!(reset_hr, S_OK);

    let tex_key = core::ptr::without_provenance::<core::ffi::c_void>(0xDEAD_BEEF);
    list.discarded_resources
        .push(crate::list::DiscardedSubresource {
            tex_ptr: tex_key,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        });
    let alloc_open_render = |alloc_ref: &mut crate::allocator::Allocator, hazard: bool| {
        let p = alloc_ref
            .allocate_cpu_heap(
                core::mem::size_of::<crate::encoder::RenderEncoderData>(),
                core::mem::align_of::<crate::encoder::RenderEncoderData>(),
            )
            .cast::<core::ffi::c_void>()
            .cast::<crate::encoder::RenderEncoderData>();
        // SAFETY: `p` is freshly allocated with matching size and alignment on `alloc_ref`'s CPU heap.
        unsafe { ptr::write(p, List::empty_render_pass()) };
        alloc_ref.encoder_current = p.cast();
        alloc_ref.open_render_hazard = hazard;
        p
    };

    // SAFETY: `alloc` is open and recording for this test.
    let render_ptr = alloc_open_render(unsafe { &mut *alloc }, false);

    // SAFETY: `list` is open and valid.
    assert_eq!(unsafe { state::close((&raw mut *list).cast()) }, S_OK);
    assert!(
        list.discarded_resources.is_empty(),
        "state::close must move discarded_resources into submission.trailing_discards"
    );
    assert_eq!(list.submission.trailing_discards.len(), 1);
    assert_eq!(list.submission.trailing_discards[0].tex_ptr, tex_key);
    assert_eq!(
        list.submission.trailing_discardable_render, render_ptr,
        "state::close must flush an open Render encoder before reading last_discardable_render"
    );

    // Re-open and close with an open Render encoder flagged by `open_render_hazard = true`:
    // `invalidate_current_pass` must NOT promote it to `trailing_discardable_render`.
    // SAFETY: `list` and `alloc` are valid test objects.
    let reset_hr2 = unsafe { state::reset((&raw mut *list).cast(), alloc.cast(), ptr::null_mut()) };
    assert_eq!(reset_hr2, S_OK);
    // SAFETY: `alloc` is open and recording for this test.
    alloc_open_render(unsafe { &mut *alloc }, true);
    // SAFETY: `list` is open and valid.
    assert_eq!(unsafe { state::close((&raw mut *list).cast()) }, S_OK);
    assert!(
        list.submission.trailing_discardable_render.is_null(),
        "state::close must keep trailing_discardable_render null when open_render_hazard is set"
    );

    drop(list);
    // SAFETY: `raw_alloc` is a valid `ID3D12CommandAllocator` pointer with refcount 1.
    let vtbl = unsafe { (*raw_alloc.cast::<RawAlloc>()).vtbl };
    // SAFETY: `vtbl` is valid.
    let release_fn = unsafe { (*vtbl).release };
    // SAFETY: `raw_alloc` has refcount 1.
    assert_eq!(unsafe { release_fn(raw_alloc) }, 0);
}
