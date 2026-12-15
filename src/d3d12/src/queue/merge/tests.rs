//! Unit tests for render-pass merging and clear folding.

use core::{ffi::c_void, mem::ManuallyDrop, ptr};
use std::sync::Arc;

use dxmt_core::resource::{Texture, TextureAllocationFlags, TextureViewDescriptor};
use dxmt_util::{com::ComObject, private_data::PrivateData};
use winemetal_sys::{
    Obj,
    wire::{
        WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES, WMT_LOAD_ACTION_CLEAR,
        WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_DONT_CARE,
        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE, WMT_STORE_ACTION_STORE,
        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE, WMT_TEXTURE_TYPE2D, WMTClearColor,
        WMTRenderPassInfo, WMTTextureInfo,
    },
};

use super::{MergePlan, apply_clear, same_target};
use crate::{
    abi::{
        barrier::{
            D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_DEPTH_READ,
            D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS, ResourceAliasingBarrier, ResourceBarrier,
            ResourceBarrierBody, ResourceTransitionBarrier,
        },
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
        vtbl::ID3D12Resource2Vtbl,
    },
    encoder::{
        AliasingBarrier, BLIT_READS_CAP, CLEAR_DEPTH_STENCIL, ClearEncoderData, EncoderData,
        EncoderType, PlacedRange, RenderEncoderData, ResolveEncoderData, Submission,
        TextureViewRef, clear_slot,
    },
    list::{List, barrier::resource_barrier},
    resource::Resource,
};

fn make_test_view(pixel_format: u32) -> TextureViewRef {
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
    // SAFETY: `crate::tests` stubs retain/release for test `Obj` handles.
    let obj = unsafe { Obj::adopt(1) }.expect("non-zero fake handle");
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
    TextureViewRef {
        descriptor: tex,
        allocation,
        key,
        texture: u64::from(pixel_format),
        gpu_resource_id: u64::from(pixel_format),
    }
}

#[test]
fn same_target_merges_readonly_dsv_dont_care() {
    let ds = make_test_view(260);
    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    a.dsv_planar_flags = 3;
    b.dsv_planar_flags = 3;
    a.dsv_readonly_flags = 3;
    b.dsv_readonly_flags = 3;

    a.depth.attachment = Some(ds.clone());
    b.depth.attachment = Some(ds.clone());
    a.depth.load_action = WMT_LOAD_ACTION_LOAD;
    b.depth.load_action = WMT_LOAD_ACTION_LOAD;
    a.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    b.depth.store_action = WMT_STORE_ACTION_DONT_CARE;

    a.stencil.attachment = Some(ds.clone());
    b.stencil.attachment = Some(ds);
    a.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    b.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    a.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;
    b.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;

    assert!(same_target(&a, &b));

    // Writable depth/stencil (`dsv_readonly_flags == 0`) with DONT_CARE must not merge.
    a.dsv_readonly_flags = 1;
    b.dsv_readonly_flags = 1;
    assert!(!same_target(&a, &b));

    a.dsv_readonly_flags = 2;
    b.dsv_readonly_flags = 2;
    assert!(!same_target(&a, &b));
}

#[test]
fn apply_clear_preserves_dont_care_load_action() {
    let rt0 = make_test_view(70);
    let ds = make_test_view(260);

    let mut r = List::empty_render_pass();
    r.render_target_width = 64;
    r.render_target_height = 64;
    r.render_target_array_length = 1;
    r.render_target_count = 1;
    r.colors[0].attachment = Some(rt0.clone());
    r.colors[0].load_action = WMT_LOAD_ACTION_DONT_CARE;
    r.depth.attachment = Some(ds.clone());
    r.depth.load_action = WMT_LOAD_ACTION_DONT_CARE;
    r.stencil.attachment = Some(ds.clone());
    r.stencil.load_action = WMT_LOAD_ACTION_DONT_CARE;
    r.dsv_planar_flags = 3;

    let clear_rt = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: WMTClearColor {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        },
        depth_stencil: (0.0, 0),
        attachment: Some(rt0),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    let clear_ds = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 1),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (0.5, 42),
        attachment: Some(ds),
        clear_dsv: 3,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };

    // SAFETY: `WMTRenderPassInfo` is a C POD struct valid when zeroed.
    let mut info: WMTRenderPassInfo = unsafe { core::mem::zeroed() };
    info.colors[0].load_action = WMT_LOAD_ACTION_DONT_CARE;
    info.colors[0].store_action = WMT_STORE_ACTION_STORE;
    info.depth.load_action = WMT_LOAD_ACTION_DONT_CARE;
    info.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    info.stencil.load_action = WMT_LOAD_ACTION_DONT_CARE;
    info.stencil.store_action = WMT_STORE_ACTION_DONT_CARE;

    assert_eq!(clear_slot(&clear_rt, &r), 0);
    assert_eq!(clear_slot(&clear_ds, &r), CLEAR_DEPTH_STENCIL);
    apply_clear(&clear_rt, &r, &mut info);
    apply_clear(&clear_ds, &r, &mut info);

    assert_eq!(info.colors[0].load_action, WMT_LOAD_ACTION_DONT_CARE);
    assert_eq!(info.depth.load_action, WMT_LOAD_ACTION_DONT_CARE);
    assert_eq!(info.stencil.load_action, WMT_LOAD_ACTION_DONT_CARE);

    // When the pass genuinely loads, the clear folds as usual.
    r.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    r.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    info.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    info.depth.load_action = WMT_LOAD_ACTION_LOAD;
    info.stencil.load_action = WMT_LOAD_ACTION_LOAD;

    apply_clear(&clear_rt, &r, &mut info);
    apply_clear(&clear_ds, &r, &mut info);

    assert_eq!(info.colors[0].load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info.depth.load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info.stencil.load_action, WMT_LOAD_ACTION_CLEAR);
}

#[test]
fn same_target_rejects_resolve_or_mismatched_store_action() {
    let rt0 = make_test_view(70);
    let resolve_dst = make_test_view(70);

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    a.colors[0].attachment = Some(rt0.clone());
    b.colors[0].attachment = Some(rt0);
    a.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    b.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    a.colors[0].store_action = WMT_STORE_ACTION_STORE;
    b.colors[0].store_action = WMT_STORE_ACTION_STORE;
    assert!(same_target(&a, &b));

    // Pass B with an inline MSAA resolve attachment must not merge into pass A.
    b.colors[0].resolve_attachment = Some(resolve_dst);
    b.colors[0].store_action = WMT_STORE_ACTION_MULTISAMPLE_RESOLVE;
    assert!(!same_target(&a, &b));

    b.colors[0].store_action = WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE;
    assert!(!same_target(&a, &b));

    // Pass B ending with DONT_CARE on color must not merge into a STORE pass A.
    b.colors[0].resolve_attachment = None;
    b.colors[0].store_action = WMT_STORE_ACTION_DONT_CARE;
    assert!(!same_target(&a, &b));

    // Depth/stencil: STORE pass A must not merge a DONT_CARE pass B (would lose ending discard).
    let ds = make_test_view(260);
    a = List::empty_render_pass();
    b = List::empty_render_pass();
    a.depth.attachment = Some(ds.clone());
    b.depth.attachment = Some(ds);
    a.depth.load_action = WMT_LOAD_ACTION_LOAD;
    b.depth.load_action = WMT_LOAD_ACTION_LOAD;
    a.depth.store_action = WMT_STORE_ACTION_STORE;
    b.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    b.dsv_readonly_flags = 1;
    assert!(!same_target(&a, &b));
}

fn empty_render_pass_info() -> WMTRenderPassInfo {
    // SAFETY: `WMTRenderPassInfo` is a C POD struct valid when zeroed.
    unsafe { core::mem::zeroed() }
}

fn init_color_pass(pass: &mut RenderEncoderData, rt: &TextureViewRef, load: u32, store: u32) {
    pass.render_target_width = 64;
    pass.render_target_height = 64;
    pass.render_target_array_length = 1;
    pass.render_target_count = 1;
    pass.colors[0].attachment = Some(rt.clone());
    pass.colors[0].load_action = load;
    pass.colors[0].store_action = store;
}

#[test]
fn extended_merge_allows_dont_care_load_and_terminal_discard_or_resolve() {
    let rt0 = make_test_view(70);
    let resolve_dst = make_test_view(71);

    // 1. Pass A (STORE) + Pass B (LOAD, DONT_CARE) -> merges; Pass C (LOAD) does not merge after B.
    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    let mut c = List::empty_render_pass();
    init_color_pass(&mut a, &rt0, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(
        &mut b,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_DONT_CARE,
    );
    init_color_pass(&mut c, &rt0, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    a.base.next = (&raw mut b.base).cast();
    b.base.next = (&raw mut c.base).cast();

    let mut sub = Submission {
        entry: &raw mut a.base,
        encoder_count: 3,
        ..Submission::new()
    };
    let subs = [&sub];

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;

    let mut plan = MergePlan::new(true, true, true);
    // SAFETY: encoders and `subs` are valid for the duration of this test.
    unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base]);
    assert_eq!(info.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);

    // 2. Pass A (STORE) + Pass B (LOAD, inline MULTISAMPLE_RESOLVE) -> merges and copies resolve fields;
    //    Pass C (LOAD) does not merge after B.
    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    let mut c = List::empty_render_pass();
    init_color_pass(&mut a, &rt0, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(
        &mut b,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE,
    );
    b.colors[0].resolve_attachment = Some(resolve_dst.clone());
    b.colors[0].resolve_level = 1;
    b.colors[0].resolve_slice = 2;
    b.colors[0].resolve_depth_plane = 0;
    init_color_pass(&mut c, &rt0, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    a.base.next = (&raw mut b.base).cast();
    b.base.next = (&raw mut c.base).cast();
    sub.entry = &raw mut a.base;

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;

    let subs = [&sub];
    // SAFETY: encoders and `subs` are valid for the duration of this test.
    unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base]);
    assert_eq!(info.colors[0].resolve_texture, resolve_dst.texture);
    assert_eq!(info.colors[0].resolve_level, 1);
    assert_eq!(info.colors[0].resolve_slice, 2);
    assert_eq!(
        info.colors[0].store_action,
        WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
    );

    // 3. Pass A (STORE) + Pass B (DONT_CARE load, STORE) -> merges, keeping A's load and B's STORE.
    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    init_color_pass(&mut a, &rt0, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(
        &mut b,
        &rt0,
        WMT_LOAD_ACTION_DONT_CARE,
        WMT_STORE_ACTION_STORE,
    );
    a.base.next = (&raw mut b.base).cast();
    sub.entry = &raw mut a.base;
    sub.encoder_count = 2;

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;

    let subs = [&sub];
    // SAFETY: encoders and `subs` are valid for the duration of this test.
    unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base]);
    assert_eq!(info.colors[0].load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info.colors[0].store_action, WMT_STORE_ACTION_STORE);
}

#[test]
fn extended_merge_depth_write_into_ro_dsv_preserves_store_and_blocks_srv_barrier() {
    let ds = make_test_view(260);
    let ds_key = Arc::as_ptr(&ds.descriptor).cast();

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    a.dsv_planar_flags = 1;
    b.dsv_planar_flags = 1;
    a.dsv_readonly_flags = 0;
    b.dsv_readonly_flags = 1;
    a.depth.attachment = Some(ds.clone());
    b.depth.attachment = Some(ds.clone());
    a.depth.load_action = WMT_LOAD_ACTION_CLEAR;
    a.depth.store_action = WMT_STORE_ACTION_STORE;
    b.depth.load_action = WMT_LOAD_ACTION_LOAD;
    b.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    b.dsv_explicit_discard = 0;
    a.base.writes[0] = ds_key;
    a.base.write_count = 1;
    a.base.barriers_last = 0;
    b.base.barriers_last = 1;
    a.base.next = (&raw mut b.base).cast();

    let mut sub = Submission {
        entry: &raw mut a.base,
        encoder_count: 2,
        barrier_count: 1,
        barrier_names: vec![(1, ds_key)],
        barrier_transitions: vec![(
            1,
            ds_key,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_DEPTH_READ,
        )],
        ..Submission::new()
    };

    let mut info = empty_render_pass_info();
    info.depth.load_action = a.depth.load_action;
    info.depth.store_action = a.depth.store_action;

    let mut plan = MergePlan::new(true, true, true);
    // 1. DEPTH_WRITE -> DEPTH_READ merges and preserves STORE.
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged, vec![&raw mut b.base]);
    assert_eq!(info.depth.store_action, WMT_STORE_ACTION_STORE);

    // 2. Following Pass C with explicit discard merges all three and sets DONT_CARE.
    let mut c = List::empty_render_pass();
    c.dsv_planar_flags = 1;
    c.dsv_readonly_flags = 1;
    c.depth.attachment = Some(ds);
    c.depth.load_action = WMT_LOAD_ACTION_LOAD;
    c.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    c.dsv_explicit_discard = 1;
    b.base.next = (&raw mut c.base).cast();
    c.base.barriers_last = 1;
    sub.encoder_count = 3;
    info.depth.store_action = a.depth.store_action;
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged, vec![&raw mut b.base, &raw mut c.base]);
    assert_eq!(info.depth.store_action, WMT_STORE_ACTION_DONT_CARE);

    // 3. DEPTH_WRITE -> DEPTH_READ | PIXEL_SHADER_RESOURCE barrier naming depth is REFUSED.
    b.base.next = core::ptr::null_mut();
    sub.encoder_count = 2;
    sub.barrier_transitions[0].3 =
        D3D12_RESOURCE_STATE_DEPTH_READ | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    info.depth.store_action = a.depth.store_action;
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn extended_merge_refuses_srv_depth_read_to_depth_write_war_hazard() {
    let ds = make_test_view(260);
    let ds_key = Arc::as_ptr(&ds.descriptor).cast();

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    a.dsv_planar_flags = 1;
    b.dsv_planar_flags = 1;
    a.dsv_readonly_flags = 1;
    b.dsv_readonly_flags = 0;
    a.depth.attachment = Some(ds.clone());
    b.depth.attachment = Some(ds);
    a.depth.load_action = WMT_LOAD_ACTION_LOAD;
    a.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    b.depth.load_action = WMT_LOAD_ACTION_LOAD;
    b.depth.store_action = WMT_STORE_ACTION_STORE;
    a.dsv_explicit_discard = 0;
    b.dsv_explicit_discard = 0;
    b.base.writes[0] = ds_key;
    b.base.write_count = 1;
    a.base.barriers_last = 0;
    b.base.barriers_last = 1;
    a.base.next = (&raw mut b.base).cast();

    let mut sub = Submission {
        entry: &raw mut a.base,
        encoder_count: 2,
        barrier_count: 1,
        barrier_names: vec![(1, ds_key)],
        barrier_transitions: vec![(
            1,
            ds_key,
            D3D12_RESOURCE_STATE_DEPTH_READ | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
        )],
        ..Submission::new()
    };

    let mut info = empty_render_pass_info();
    info.depth.load_action = a.depth.load_action;
    info.depth.store_action = a.depth.store_action;

    let mut plan = MergePlan::new(true, true, true);
    // 1. DEPTH_READ | PIXEL_SHADER_RESOURCE -> DEPTH_WRITE WAR hazard must be REFUSED.
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);

    // 2. Pure DEPTH_READ -> DEPTH_WRITE DOES merge and keeps STORE.
    sub.barrier_transitions[0].2 = D3D12_RESOURCE_STATE_DEPTH_READ;
    info.depth.store_action = a.depth.store_action;
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged, vec![&raw mut b.base]);
    assert_eq!(info.depth.store_action, WMT_STORE_ACTION_STORE);
}

fn make_texture_resource(view: &TextureViewRef) -> Box<Resource> {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12Resource2Vtbl` and consists of non-null function
    // pointers; tests never dispatch through `Resource::vtbl`.
    let vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    Box::new(Resource {
        vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(Arc::clone(&view.descriptor)),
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
            format: 0,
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

fn transition_barrier(
    resource: *mut c_void,
    state_before: u32,
    state_after: u32,
) -> ResourceBarrier {
    ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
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

#[test]
fn standalone_resolve_folds_across_non_srv_dst_barrier_and_refuses_srv_dst() {
    let msaa_rt = make_test_view(70);
    let resolve_dst = make_test_view(71);
    let msaa_key = Arc::as_ptr(&msaa_rt.descriptor).cast();
    let mut msaa_res = make_texture_resource(&msaa_rt);
    let mut dst_res = make_texture_resource(&resolve_dst);
    let msaa_ptr = (&raw mut *msaa_res).cast::<core::ffi::c_void>();
    let dst_ptr = (&raw mut *dst_res).cast::<core::ffi::c_void>();

    let mut a = List::empty_render_pass();
    init_color_pass(
        &mut a,
        &msaa_rt,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    a.base.writes[0] = msaa_key;
    a.base.write_count = 1;
    a.base.barriers_last = 0;

    let mut res_enc = ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(msaa_rt),
        dst: Some(resolve_dst.clone()),
    };
    res_enc.base.writes_unknown = false;
    res_enc.base.barriers_last = 2;
    a.base.next = (&raw mut res_enc.base).cast();

    let entry_ptr = &raw mut a.base;
    let record_barriers = |dst_before: u32| {
        let mut list = List::new_closed(ptr::null_mut());
        let b_src = transition_barrier(
            msaa_ptr,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
        );
        let b_dst = transition_barrier(dst_ptr, dst_before, D3D12_RESOURCE_STATE_RESOLVE_DEST);
        // SAFETY: `list` and `b_src` are valid for the call.
        unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_src).cast()) };
        // SAFETY: `list` and `b_dst` are valid for the call.
        unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_dst).cast()) };
        list.submission.entry = entry_ptr;
        list.submission.encoder_count = 2;
        list
    };

    // 1. src: RENDER_TARGET -> RESOLVE_SOURCE + dst: COPY_DEST -> RESOLVE_DEST folds end-to-end.
    let list_ok = record_barriers(D3D12_RESOURCE_STATE_COPY_DEST);
    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;

    let mut plan = MergePlan::new(true, true, true);
    {
        let subs = [&list_ok.submission];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged, vec![&raw mut res_enc.base]);
    assert_eq!(info.colors[0].resolve_texture, resolve_dst.texture);
    assert_eq!(
        info.colors[0].store_action,
        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE
    );

    // 2. dst: PIXEL_SHADER_RESOURCE -> RESOLVE_DEST is refused.
    let list_srv = record_barriers(D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    let mut info_srv = empty_render_pass_info();
    info_srv.colors[0].load_action = a.colors[0].load_action;
    info_srv.colors[0].store_action = a.colors[0].store_action;
    {
        let subs = [&list_srv.submission];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info_srv, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);
    assert_eq!(info_srv.colors[0].resolve_texture, 0);

    // 3. dst: PRESENT/COMMON (0) -> RESOLVE_DEST is refused conservatively.
    let list_common = record_barriers(D3D12_RESOURCE_STATE_PRESENT);
    let mut info_common = empty_render_pass_info();
    info_common.colors[0].load_action = a.colors[0].load_action;
    info_common.colors[0].store_action = a.colors[0].store_action;
    {
        let subs = [&list_common.submission];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info_common, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);
    assert_eq!(info_common.colors[0].resolve_texture, 0);
}

#[test]
fn legacy_merge_mode_keeps_original_rejections() {
    let rt0 = make_test_view(70);
    let resolve_dst = make_test_view(71);

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    init_color_pass(&mut a, &rt0, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(
        &mut b,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_DONT_CARE,
    );
    a.base.next = (&raw mut b.base).cast();

    let sub = Submission {
        entry: &raw mut a.base,
        encoder_count: 2,
        ..Submission::new()
    };

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;

    let mut plan = MergePlan::new(true, true, false);
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);

    // Standalone resolve is also not folded when `extended = false`.
    let mut res_enc = ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(rt0),
        dst: Some(resolve_dst),
    };
    res_enc.base.writes_unknown = false;
    a.base.next = (&raw mut res_enc.base).cast();
    {
        let subs = [&sub];
        // SAFETY: encoders and `subs` are valid for the duration of this test.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, true, false) };
    }
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn unrelated_common_transition_does_not_block_render_pass_merge() {
    let rt_a = make_test_view(70);
    let tex_b = make_test_view(71);
    let key_a = Arc::as_ptr(&rt_a.descriptor).cast();
    let mut res_a = make_texture_resource(&rt_a);
    let mut res_b = make_texture_resource(&tex_b);
    let ptr_a = (&raw mut *res_a).cast::<c_void>();
    let ptr_b = (&raw mut *res_b).cast::<c_void>();

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    init_color_pass(&mut a, &rt_a, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(&mut b, &rt_a, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    a.base.writes[0] = key_a;
    a.base.write_count = 1;
    a.base.barriers_last = 0;
    b.base.barriers_last = 1;
    a.base.next = (&raw mut b.base).cast();

    // 1. Unrelated resource B: COPY_DEST -> COMMON must NOT block merging passes on RT A.
    let mut list_unrelated = List::new_closed(ptr::null_mut());
    let b_unrelated = transition_barrier(
        ptr_b,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: `list_unrelated` and `b_unrelated` are valid.
    unsafe {
        resource_barrier(
            (&raw mut *list_unrelated).cast(),
            1,
            (&raw const b_unrelated).cast(),
        );
    }
    list_unrelated.submission.entry = &raw mut a.base;
    list_unrelated.submission.encoder_count = 2;

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;
    let mut plan = MergePlan::new(true, true, true);
    {
        let subs = [&list_unrelated.submission];
        // SAFETY: encoders and `subs` are valid.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, false, false) };
    }
    assert_eq!(
        plan.merged,
        vec![&raw mut b.base],
        "unrelated keyed COMMON transition must allow render pass merge"
    );

    // 2. Resource A: RENDER_TARGET -> COMMON MUST refuse merge.
    let mut list_target = List::new_closed(ptr::null_mut());
    let b_target = transition_barrier(
        ptr_a,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: `list_target` and `b_target` are valid.
    unsafe {
        resource_barrier(
            (&raw mut *list_target).cast(),
            1,
            (&raw const b_target).cast(),
        );
    }
    list_target.submission.entry = &raw mut a.base;
    list_target.submission.encoder_count = 2;
    {
        let subs = [&list_target.submission];
        // SAFETY: encoders and `subs` are valid.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, false, false) };
    }
    assert!(
        plan.merged.is_empty(),
        "COMMON transition on render pass attachment must refuse merge"
    );

    // 3. Null-key COMMON transition MUST refuse merge.
    let mut list_null = List::new_closed(ptr::null_mut());
    let b_null = transition_barrier(
        ptr::null_mut(),
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: `list_null` and `b_null` are valid.
    unsafe { resource_barrier((&raw mut *list_null).cast(), 1, (&raw const b_null).cast()) };
    list_null.submission.entry = &raw mut a.base;
    list_null.submission.encoder_count = 2;
    {
        let subs = [&list_null.submission];
        // SAFETY: encoders and `subs` are valid.
        unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, false, false) };
    }
    assert!(
        plan.merged.is_empty(),
        "null-key COMMON transition must refuse merge"
    );
}

#[test]
fn unrelated_aliasing_barrier_still_allows_merge_without_uav_writes() {
    let rt_a = make_test_view(70);
    let tex_b = make_test_view(71);
    let tex_c = make_test_view(72);
    let mut res_b = make_texture_resource(&tex_b);
    let mut res_c = make_texture_resource(&tex_c);

    let mut a = List::empty_render_pass();
    let mut b = List::empty_render_pass();
    init_color_pass(&mut a, &rt_a, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    init_color_pass(&mut b, &rt_a, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    a.base.barriers_last = 0;
    b.base.barriers_last = 1;
    a.base.next = (&raw mut b.base).cast();

    let mut list = List::new_closed(ptr::null_mut());
    let b_alias = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            aliasing: ManuallyDrop::new(ResourceAliasingBarrier {
                resource_before: (&raw mut *res_b).cast::<c_void>(),
                resource_after: (&raw mut *res_c).cast::<c_void>(),
            }),
        },
    };
    // SAFETY: `list` and `b_alias` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_alias).cast()) };
    list.submission.entry = &raw mut a.base;
    list.submission.encoder_count = 2;

    let mut info = empty_render_pass_info();
    info.colors[0].load_action = a.colors[0].load_action;
    info.colors[0].store_action = a.colors[0].store_action;
    let mut plan = MergePlan::new(true, true, true);
    let subs = [&list.submission];
    // SAFETY: encoders and `subs` are valid.
    unsafe { plan.plan_merge(&raw mut a, 0, &subs, &mut info, false, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base]);
}

#[test]
fn lobby_clear_fold_allows_uav_null_and_safe_aliasing_but_blocks_global_or_shared_placed_heap() {
    use super::clear_target;
    use crate::abi::barrier::{D3D12_RESOURCE_BARRIER_TYPE_UAV, ResourceUavBarrier};

    let tex_t = make_test_view(70);
    let view_t = tex_t.clone();
    let tex_other = make_test_view(71);
    let view_other = tex_other.clone();

    let heap_h = core::ptr::without_provenance::<c_void>(0xBEEF_0001);
    let key_b = core::ptr::without_provenance::<c_void>(0xBBBB_0001);
    let key_c = core::ptr::without_provenance::<c_void>(0xCCCC_0001);

    let make_clear = |view: &TextureViewRef, barriers: u32, range: PlacedRange| {
        let mut c = ClearEncoderData {
            base: EncoderData::new(EncoderType::Clear, 0),
            color: WMTClearColor {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            depth_stencil: (1.0, 0),
            attachment: Some(view.clone()),
            clear_dsv: 0,
            array_length: 1,
            width: 64,
            height: 64,
            depth_plane: 0,
            placed_heap: range.heap,
            placed_offset: range.offset,
            placed_size: range.size,
        };
        c.base.barriers = barriers;
        c.base.writes[0] = view.descriptor_ptr();
        c.base.write_count = 1;
        c
    };
    let placed = |offset: u64, size: u64| PlacedRange {
        heap: heap_h,
        offset,
        size,
    };
    let alias_empty = |call: u32, before: *const c_void, after: *const c_void| AliasingBarrier {
        call,
        before,
        after,
        before_range: PlacedRange::EMPTY,
        after_range: PlacedRange::EMPTY,
    };

    // 1. Global UAV(NULL) between Clear(T) and Render(T) (0 intervening GPU encoders): folds cleanly!
    {
        let mut c = make_clear(&view_t, 0, PlacedRange::EMPTY);
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        c.base.next = (&raw mut r.base).cast();
        let mut list = List::new_closed(ptr::null_mut());
        let uav_null = ResourceBarrier {
            r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            barrier: ResourceBarrierBody {
                uav: ManuallyDrop::new(ResourceUavBarrier {
                    resource: ptr::null_mut(),
                }),
            },
        };
        // SAFETY: `list` and `uav_null` are valid.
        unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const uav_null).cast()) };
        list.submission.entry = (&raw mut c.base).cast();
        list.submission.encoder_count = 2;
        let subs = [&list.submission];
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c, 0, &subs) }.is_some());
    }

    // 2. Non-global Aliasing(B, C) between Clear(T) (committed, placed_heap=null) and Render(T): folds!
    {
        let mut c = make_clear(&view_t, 0, PlacedRange::EMPTY);
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        c.base.next = (&raw mut r.base).cast();
        let mut sub = Submission {
            entry: (&raw mut c.base).cast(),
            encoder_count: 2,
            ..Submission::default()
        };
        sub.barrier_aliasing.push(alias_empty(1, key_b, key_c));
        let subs = [&sub];
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c, 0, &subs) }.is_some());
    }

    // 3. Clear(other on heap_H, unknown extent) skipped before Clear(T on heap_H) + Aliasing -> must NOT fold!
    {
        let mut c = make_clear(&view_t, 0, placed(0, 0));
        let mut c_other = make_clear(&view_other, 0, placed(0, 0));
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        c.base.next = (&raw mut c_other.base).cast();
        c_other.base.next = (&raw mut r.base).cast();
        let mut sub = Submission {
            entry: (&raw mut c.base).cast(),
            encoder_count: 3,
            ..Submission::default()
        };
        sub.barrier_aliasing.push(alias_empty(1, key_b, key_c));
        let subs = [&sub];
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c, 0, &subs) }.is_none());
    }

    // 4. GlobalBarrier Aliasing(NULL, NULL) must still block clear fold!
    {
        let mut c = make_clear(&view_t, 0, PlacedRange::EMPTY);
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        c.base.next = (&raw mut r.base).cast();
        let mut sub = Submission {
            entry: (&raw mut c.base).cast(),
            encoder_count: 2,
            ..Submission::default()
        };
        sub.barrier_names.push((1, ptr::null()));
        let subs = [&sub];
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c, 0, &subs) }.is_none());
    }

    // 5. MergePlan::resolve_crossable must respect `sub.barrier_aliasing` targeting `src`/`dst`.
    let mut base_r = List::empty_render_pass();
    base_r.base.writes_unknown = false;
    let mut res_enc = crate::encoder::ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(view_t.clone()),
        dst: Some(view_other.clone()),
    };
    res_enc.base.writes_unknown = false;
    base_r.base.barriers_last = 0;
    res_enc.base.barriers = 1;
    let mut plan = MergePlan::new(true, true, true);
    plan.crossings.push(super::Crossing {
        list_idx: 0,
        after: 0,
        until: 1,
    });
    let mut sub_src = Submission::default();
    sub_src
        .barrier_aliasing
        .push(alias_empty(1, key_b, tex_t.descriptor_ptr()));
    assert!(!plan.resolve_crossable(
        &base_r,
        &res_enc,
        &[&sub_src],
        false,
        tex_t.descriptor_ptr(),
        tex_other.descriptor_ptr(),
    ));

    let mut sub_dst = Submission::default();
    sub_dst
        .barrier_aliasing
        .push(alias_empty(1, tex_other.descriptor_ptr(), key_c));
    assert!(!plan.resolve_crossable(
        &base_r,
        &res_enc,
        &[&sub_dst],
        false,
        tex_t.descriptor_ptr(),
        tex_other.descriptor_ptr(),
    ));

    let mut sub_unrelated = Submission::default();
    sub_unrelated
        .barrier_aliasing
        .push(alias_empty(1, key_b, key_c));
    assert!(plan.resolve_crossable(
        &base_r,
        &res_enc,
        &[&sub_unrelated],
        false,
        tex_t.descriptor_ptr(),
        tex_other.descriptor_ptr(),
    ));

    // 6. M6: Cross-list Aliasing + Clear(other on heap_H, placed_size == 0) must refuse clear fold in both orders.
    {
        // Order A: Clear(T on heap_H) -> Aliasing(B, C) in List 0 -> Clear(other on heap_H) -> Render(T) in List 1.
        let mut c_t = make_clear(&view_t, 0, placed(0, 0));
        let mut alias_first = Submission {
            entry: (&raw mut c_t.base).cast(),
            encoder_count: 1,
            barrier_count: 1,
            ..Submission::default()
        };
        alias_first
            .barrier_aliasing
            .push(alias_empty(1, key_b, key_c));

        let mut c_other = make_clear(&view_other, 0, placed(0, 0));
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        c_other.base.next = (&raw mut r.base).cast();
        let clear_second = Submission {
            entry: (&raw mut c_other.base).cast(),
            encoder_count: 2,
            ..Submission::default()
        };
        let order_a_list = [&alias_first, &clear_second];
        // SAFETY: `c_t` and submissions in `order_a_list` remain live for the duration of the call.
        let folded_a = unsafe { clear_target(&raw mut c_t, 0, &order_a_list) };
        assert!(
            folded_a.is_none(),
            "cross-list Aliasing(List0) + Clear(other same heap in List1) must refuse clear fold"
        );

        // Order B: Clear(T on heap_H) -> Clear(other on heap_H) in List 0 -> Aliasing(B, C) -> Render(T) in List 1.
        let mut c_t2 = make_clear(&view_t, 0, placed(0, 0));
        let mut c_other2 = make_clear(&view_other, 0, placed(0, 0));
        c_t2.base.next = (&raw mut c_other2.base).cast();
        let clear_first = Submission {
            entry: (&raw mut c_t2.base).cast(),
            encoder_count: 2,
            ..Submission::default()
        };

        let mut r2 = List::empty_render_pass();
        init_color_pass(
            &mut r2,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r2.base.barriers = 1;
        let mut alias_second = Submission {
            entry: (&raw mut r2.base).cast(),
            encoder_count: 1,
            barrier_count: 1,
            ..Submission::default()
        };
        alias_second
            .barrier_aliasing
            .push(alias_empty(1, key_b, key_c));
        let second_case = [&clear_first, &alias_second];
        // SAFETY: `c_t2` and submissions in `second_case` remain live for the duration of the call.
        let folded_b = unsafe { clear_target(&raw mut c_t2, 0, &second_case) };
        assert!(
            folded_b.is_none(),
            "cross-list Clear(other same heap in List0) + Aliasing(List1) must refuse clear fold"
        );
    }

    // 7. M6: resolve_crossable must block wildcard aliasing where either `before` or `after` is null.
    {
        let mut wildcard_before = Submission::default();
        wildcard_before
            .barrier_aliasing
            .push(alias_empty(1, ptr::null(), key_b));
        let before_null_list = [&wildcard_before];
        assert!(
            !plan.resolve_crossable(
                &base_r,
                &res_enc,
                &before_null_list,
                false,
                tex_t.descriptor_ptr(),
                tex_other.descriptor_ptr(),
            ),
            "resolve_crossable must block before.is_null() wildcard aliasing"
        );

        let mut wildcard_after = Submission::default();
        wildcard_after
            .barrier_aliasing
            .push(alias_empty(1, key_b, ptr::null()));
        let after_null_list = [&wildcard_after];
        assert!(
            !plan.resolve_crossable(
                &base_r,
                &res_enc,
                &after_null_list,
                false,
                tex_t.descriptor_ptr(),
                tex_other.descriptor_ptr(),
            ),
            "resolve_crossable must block after.is_null() wildcard aliasing"
        );
    }

    // 8. Placed-heap byte-range aliasing precision:
    //    (a) Non-overlapping byte ranges on `heap_h` ALLOW `clear_target` to fold `clear_t`.
    {
        let mut clear_t = make_clear(&view_t, 0, placed(0, 4096));
        let mut other_clear = make_clear(&view_other, 0, placed(4096, 4096));
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        clear_t.base.next = (&raw mut other_clear.base).cast();
        other_clear.base.next = (&raw mut r.base).cast();
        let mut sub = Submission {
            entry: (&raw mut clear_t.base).cast(),
            encoder_count: 3,
            barrier_count: 1,
            ..Submission::default()
        };
        sub.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: key_b,
            after: key_c,
            before_range: placed(4096, 4096),
            after_range: placed(8192, 4096),
        });
        let subs = [&sub];
        let folded =
            // SAFETY: pointers valid for call.
            unsafe { clear_target(&raw mut clear_t, 0, &subs) };
        assert!(
            folded.is_some(),
            "non-overlapping placed-heap byte ranges on heap_h must allow clear_target fold"
        );
    }

    //    (b) Overlapping byte ranges on `heap_h` (either via AliasingBarrier or skipped Clear) REFUSE `clear_target`.
    {
        // Overlapping AliasingBarrier directly on `clear_t` range [0, 4096) vs [2048, 6144).
        let mut clear_t = make_clear(&view_t, 0, placed(0, 4096));
        let mut r = List::empty_render_pass();
        init_color_pass(&mut r, &tex_t, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
        r.base.barriers = 1;
        clear_t.base.next = (&raw mut r.base).cast();
        let mut sub = Submission {
            entry: (&raw mut clear_t.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: key_b,
            after: key_c,
            before_range: placed(2048, 4096),
            after_range: placed(8192, 4096),
        });
        let subs = [&sub];
        let folded =
            // SAFETY: pointers valid for call.
            unsafe { clear_target(&raw mut clear_t, 0, &subs) };
        assert!(
            folded.is_none(),
            "overlapping AliasingBarrier byte range on heap_h must refuse clear_target"
        );

        // Skipped `other_clear` overlapping [2048, 6144) with `clear_t` [0, 4096) + AliasingBarrier.
        let mut clear_t2 = make_clear(&view_t, 0, placed(0, 4096));
        let mut other_clear = make_clear(&view_other, 0, placed(2048, 4096));
        let mut r2 = List::empty_render_pass();
        init_color_pass(
            &mut r2,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r2.base.barriers = 1;
        clear_t2.base.next = (&raw mut other_clear.base).cast();
        other_clear.base.next = (&raw mut r2.base).cast();
        let mut sub_overlap = Submission {
            entry: (&raw mut clear_t2.base).cast(),
            encoder_count: 3,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_overlap.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: key_b,
            after: key_c,
            before_range: placed(8192, 4096),
            after_range: placed(12288, 4096),
        });
        let overlap_list = [&sub_overlap];
        let folded_overlap =
            // SAFETY: pointers valid for call.
            unsafe { clear_target(&raw mut clear_t2, 0, &overlap_list) };
        assert!(
            folded_overlap.is_none(),
            "skipped Clear with overlapping byte range on heap_h + AliasingBarrier must refuse clear_target"
        );
    }

    // 9. Aliasing(NULL, X) allows Clear(T) when X != T and ranges do not overlap, while still
    //    blocking Aliasing(NULL, NULL), Aliasing(NULL, T), Aliasing(X, NULL) on placed T, and
    //    overlapping Aliasing(NULL, X).
    {
        // Committed Clear(T) across Aliasing(NULL, key_b): folds!
        let mut c_comm = make_clear(&view_t, 0, PlacedRange::EMPTY);
        let mut r_comm = List::empty_render_pass();
        init_color_pass(
            &mut r_comm,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r_comm.base.barriers = 1;
        c_comm.base.next = (&raw mut r_comm.base).cast();
        let mut sub_comm = Submission {
            entry: (&raw mut c_comm.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_comm.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: ptr::null(),
            after: key_b,
            before_range: PlacedRange::EMPTY,
            after_range: placed(4096, 4096),
        });
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c_comm, 0, &[&sub_comm]) }.is_some());

        // Non-overlapping placed Clear(T) [0, 4096) across Aliasing(NULL, key_b [4096, 8192)): folds!
        let mut c_non = make_clear(&view_t, 0, placed(0, 4096));
        let mut r_non = List::empty_render_pass();
        init_color_pass(
            &mut r_non,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r_non.base.barriers = 1;
        c_non.base.next = (&raw mut r_non.base).cast();
        let mut sub_non = Submission {
            entry: (&raw mut c_non.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_non.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: ptr::null(),
            after: key_b,
            before_range: PlacedRange::EMPTY,
            after_range: placed(4096, 4096),
        });
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c_non, 0, &[&sub_non]) }.is_some());

        // Overlapping placed Clear(T) [0, 4096) across Aliasing(NULL, key_b [2048, 6144)): refuses!
        let mut c_ov = make_clear(&view_t, 0, placed(0, 4096));
        let mut r_ov = List::empty_render_pass();
        init_color_pass(
            &mut r_ov,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r_ov.base.barriers = 1;
        c_ov.base.next = (&raw mut r_ov.base).cast();
        let mut sub_ov = Submission {
            entry: (&raw mut c_ov.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_ov.barrier_aliasing.push(AliasingBarrier {
            call: 1,
            before: ptr::null(),
            after: key_b,
            before_range: PlacedRange::EMPTY,
            after_range: placed(2048, 4096),
        });
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c_ov, 0, &[&sub_ov]) }.is_none());

        // Aliasing(NULL, NULL) in barrier_aliasing: refuses!
        let mut c_ww = make_clear(&view_t, 0, PlacedRange::EMPTY);
        let mut r_ww = List::empty_render_pass();
        init_color_pass(
            &mut r_ww,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r_ww.base.barriers = 1;
        c_ww.base.next = (&raw mut r_ww.base).cast();
        let mut sub_ww = Submission {
            entry: (&raw mut c_ww.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_ww
            .barrier_aliasing
            .push(alias_empty(1, ptr::null(), ptr::null()));
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c_ww, 0, &[&sub_ww]) }.is_none());

        // Aliasing(key_b, NULL) on placed Clear(T): refuses!
        let mut c_an = make_clear(&view_t, 0, placed(0, 4096));
        let mut r_an = List::empty_render_pass();
        init_color_pass(
            &mut r_an,
            &tex_t,
            WMT_LOAD_ACTION_LOAD,
            WMT_STORE_ACTION_STORE,
        );
        r_an.base.barriers = 1;
        c_an.base.next = (&raw mut r_an.base).cast();
        let mut sub_an = Submission {
            entry: (&raw mut c_an.base).cast(),
            encoder_count: 2,
            barrier_count: 1,
            ..Submission::default()
        };
        sub_an
            .barrier_aliasing
            .push(alias_empty(1, key_b, ptr::null()));
        // SAFETY: pointers valid for call.
        assert!(unsafe { clear_target(&raw mut c_an, 0, &[&sub_an]) }.is_none());
    }
}

fn make_test_view_mip(tex: &Arc<Texture>, pixel_format: u32, first_mip: u32) -> TextureViewRef {
    let key = TextureViewDescriptor {
        format: pixel_format,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    TextureViewRef::from_texture(tex, key).expect("valid TextureViewRef")
}

#[test]
fn apply_execute_discards_forward_cross_list_load_and_boundary_store() {
    use super::apply_execute_discards;
    use crate::encoder::DiscardedSubresource;

    let rt_fwd = make_test_view(80);
    let mut sub0 = Submission::default();
    sub0.trailing_discards.push(DiscardedSubresource {
        tex_ptr: rt_fwd.descriptor_ptr(),
        mip: 0,
        slice: 0,
        plane: 0,
        all: true,
        allow_uav: false,
    });
    let mut pass_fwd = List::empty_render_pass();
    init_color_pass(
        &mut pass_fwd,
        &rt_fwd,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    let sub1 = Submission {
        entry: (&raw mut pass_fwd.base).cast(),
        encoder_count: 1,
        ..Submission::default()
    };
    apply_execute_discards(&[&sub0, &sub1]);
    assert_eq!(
        pass_fwd.colors[0].load_action, WMT_LOAD_ACTION_DONT_CARE,
        "trailing discard from List 0 must downgrade List 1 Render LOAD -> DONT_CARE"
    );
}

#[test]
fn mip_chain_subresource_transition_preserves_mip0_store() {
    use super::apply_execute_discards;
    use crate::encoder::{BarrierEvent, BarrierEventKind};

    let info = WMTTextureInfo {
        pixel_format: 80,
        width: 64,
        height: 64,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (2 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    // SAFETY: `crate::tests` stubs retain/release for test `Obj` handles.
    let dev = unsafe { Obj::adopt(1) }.expect("non-zero fake handle");
    let tex = Arc::new(Texture::new(info, &dev));
    let alloc = tex.allocate(TextureAllocationFlags::SHARED);
    let _ = tex.rename(alloc);
    let view_mip0 = make_test_view_mip(&tex, 80, 0);
    let view_mip1 = make_test_view_mip(&tex, 80, 1);
    let tex_ptr = view_mip0.descriptor_ptr();

    let mut pass1 = List::empty_render_pass();
    init_color_pass(
        &mut pass1,
        &view_mip0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass1.base.position = 0;

    let mut pass2 = List::empty_render_pass();
    init_color_pass(
        &mut pass2,
        &view_mip1,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass2.base.position = 1;
    pass2.base.barriers = 1;
    pass2.base.barriers_last = 1;

    let mut clear_mip0 = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 2),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(view_mip0),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear_mip0.base.barriers = 1;
    clear_mip0.base.barriers_last = 1;

    pass1.base.next = (&raw mut pass2.base).cast();
    pass2.base.next = (&raw mut clear_mip0.base).cast();

    let mut sub0 = Submission {
        entry: (&raw mut pass1.base).cast(),
        encoder_count: 3,
        barrier_count: 1,
        ..Submission::default()
    };
    sub0.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: tex_ptr,
            is_texture: true,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
        },
        compute_scope: 0,
    });
    sub0.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: tex_ptr,
            is_texture: true,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: false,
        },
        compute_scope: 0,
    });

    apply_execute_discards(&[&sub0]);
    assert_eq!(
        pass1.colors[0].store_action, WMT_STORE_ACTION_STORE,
        "Pass 1 rendering Mip 0 must preserve STORE when Mip 1 renders and Mip 0 is cleared later"
    );
}

#[test]
fn intermediate_compute_without_barrier_preserves_prior_render_store() {
    use super::apply_execute_discards;
    use crate::encoder::ComputeEncoderData;

    let make_uav_view = |pixel_format: u32| -> TextureViewRef {
        let info = WMTTextureInfo {
            pixel_format,
            width: 64,
            height: 64,
            depth: 1,
            array_length: 1,
            bits: (WMT_TEXTURE_TYPE2D & 0xff)
                | (1 << 8)
                | (1 << 16)
                | (winemetal_sys::wire::WMT_TEXTURE_USAGE_SHADER_WRITE << 24),
            options: 0,
            flags: 0,
            mach_port: 0,
            gpu_resource_id: 0,
        };
        // SAFETY: `crate::tests` stubs retain/release for test `Obj` handles.
        let obj = unsafe { Obj::adopt(1) }.expect("non-zero fake handle");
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
        TextureViewRef {
            descriptor: tex,
            allocation,
            key,
            texture: u64::from(pixel_format),
            gpu_resource_id: u64::from(pixel_format),
        }
    };

    // 1. UAV-capable RT must preserve STORE when Compute has writes_unknown = true.
    let rt_uav = make_uav_view(80);
    let mut pass_uav = List::empty_render_pass();
    init_color_pass(
        &mut pass_uav,
        &rt_uav,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_uav.base.position = 0;

    let mut comp = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: `WmtcmdComputeNop` is a `#[repr(C)]` POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp.base.position = 1;

    let mut clear_uav = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 2),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(rt_uav),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear_uav.base.position = 2;

    pass_uav.base.next = (&raw mut comp.base).cast();
    comp.base.next = (&raw mut clear_uav.base).cast();

    let sub_uav = Submission {
        entry: (&raw mut pass_uav.base).cast(),
        encoder_count: 3,
        ..Submission::default()
    };

    apply_execute_discards(&[&sub_uav]);
    assert_eq!(
        pass_uav.colors[0].store_action, WMT_STORE_ACTION_STORE,
        "Pass 1 must keep STORE on UAV-capable RT across writes_unknown Compute"
    );

    // 2. Non-UAV RT DOES downgrade STORE -> DONT_CARE across writes_unknown Compute -> Clear.
    let rt_ro = make_test_view(80);
    let mut pass_ro = List::empty_render_pass();
    init_color_pass(
        &mut pass_ro,
        &rt_ro,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_ro.base.position = 0;
    let mut comp_ro = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: `WmtcmdComputeNop` is a `#[repr(C)]` POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp_ro.base.position = 1;
    let mut clear_ro = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 2),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(rt_ro),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear_ro.base.position = 2;
    pass_ro.base.next = (&raw mut comp_ro.base).cast();
    comp_ro.base.next = (&raw mut clear_ro.base).cast();
    let sub_ro = Submission {
        entry: (&raw mut pass_ro.base).cast(),
        encoder_count: 3,
        ..Submission::default()
    };
    apply_execute_discards(&[&sub_ro]);
    assert_eq!(
        pass_ro.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE,
        "non-UAV, non-simultaneous RT must elide STORE -> DONT_CARE across intervening Compute"
    );
}

#[test]
fn cross_list_immediate_discard_and_clear_downgrade_boundary_render_store() {
    use super::apply_execute_discards;
    use crate::encoder::DiscardedSubresource;

    let rt_a = make_test_view(80);
    let rt_b = make_test_view(80);
    let dsv = make_test_view(260);

    // Case 1: List 0 ends with `pass0` (`trailing_discardable_render`), List 1 starts with
    // `leading_discards` on `rt_a` and immediate `Clear(rt_b)` (no hazard barrier) -> both
    // downgrade to DONT_CARE.
    let mut pass0 = List::empty_render_pass();
    init_color_pass(
        &mut pass0,
        &rt_a,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass0.colors[1].attachment = Some(rt_b.clone());
    pass0.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
    pass0.colors[1].store_action = WMT_STORE_ACTION_STORE;
    pass0.render_target_count = 2;

    let sub0 = Submission {
        entry: (&raw mut pass0.base).cast(),
        encoder_count: 1,
        trailing_discardable_render: &raw mut pass0,
        ..Submission::default()
    };

    let mut clear_b = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(rt_b),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    let mut sub1 = Submission {
        entry: (&raw mut clear_b.base).cast(),
        encoder_count: 1,
        ..Submission::default()
    };
    sub1.leading_discards.push(DiscardedSubresource {
        tex_ptr: rt_a.descriptor_ptr(),
        mip: 0,
        slice: 0,
        plane: 0,
        all: true,
        allow_uav: false,
    });

    apply_execute_discards(&[&sub0, &sub1]);
    assert_eq!(pass0.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass0.colors[1].store_action, WMT_STORE_ACTION_DONT_CARE);

    let mut pass_layered = List::empty_render_pass();
    init_color_pass(
        &mut pass_layered,
        &rt_a,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_layered.render_target_array_length = 4;

    let sub_l0 = Submission {
        entry: (&raw mut pass_layered.base).cast(),
        encoder_count: 1,
        trailing_discardable_render: &raw mut pass_layered,
        ..Submission::default()
    };

    let mut clear_slice0 = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(rt_a),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    let sub_l1 = Submission {
        entry: (&raw mut clear_slice0.base).cast(),
        encoder_count: 1,
        ..Submission::default()
    };

    apply_execute_discards(&[&sub_l0, &sub_l1]);
    assert_eq!(
        pass_layered.colors[0].store_action, WMT_STORE_ACTION_STORE,
        "partial Clear(array_length=1) must preserve STORE on layered/3D Render(array_length=4)"
    );

    // Case 2: If List 1 has a hazard barrier before `Clear(dsv)`, `pass_hazard` keeps STORE!
    let mut pass_hazard = List::empty_render_pass();
    pass_hazard.depth.attachment = Some(dsv.clone());
    pass_hazard.depth.load_action = WMT_LOAD_ACTION_CLEAR;
    pass_hazard.depth.store_action = WMT_STORE_ACTION_STORE;
    pass_hazard.dsv_planar_flags = 1;

    let sub_haz0 = Submission {
        entry: (&raw mut pass_hazard.base).cast(),
        encoder_count: 1,
        trailing_discardable_render: &raw mut pass_hazard,
        ..Submission::default()
    };

    let mut clear_dsv = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(dsv),
        clear_dsv: 1,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear_dsv.base.barriers = 1;
    clear_dsv.base.barriers_last = 1;
    let sub_haz1 = Submission {
        entry: (&raw mut clear_dsv.base).cast(),
        encoder_count: 1,
        barrier_count: 1,
        had_boundary_hazard_barrier: true,
        leading_hazard_before_first_pass: Some(1),
        ..Submission::default()
    };

    apply_execute_discards(&[&sub_haz0, &sub_haz1]);
    assert_eq!(
        pass_hazard.depth.store_action, WMT_STORE_ACTION_STORE,
        "hazard barrier before first encoder in List 1 must preserve pass_hazard STORE"
    );
}

#[test]
fn cross_list_trailing_discard_purged_by_transition_barrier() {
    use super::apply_execute_discards;
    use crate::encoder::{BarrierEvent, BarrierEventKind, DiscardedSubresource};

    let rt = make_test_view(80);
    let mut sub0 = Submission::default();
    sub0.trailing_discards.push(DiscardedSubresource {
        tex_ptr: rt.descriptor_ptr(),
        mip: 0,
        slice: 0,
        plane: 0,
        all: true,
        allow_uav: false,
    });

    let mut pass1 = List::empty_render_pass();
    init_color_pass(
        &mut pass1,
        &rt,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass1.base.barriers = 1;
    pass1.base.barriers_last = 1;

    let mut sub1 = Submission {
        entry: (&raw mut pass1.base).cast(),
        encoder_count: 1,
        barrier_count: 1,
        ..Submission::default()
    };
    sub1.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: rt.descriptor_ptr(),
            is_texture: true,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
        },
        compute_scope: WMT_BARRIER_SCOPE_TEXTURES,
    });

    apply_execute_discards(&[&sub0, &sub1]);
    assert_eq!(
        pass1.colors[0].load_action, WMT_LOAD_ACTION_LOAD,
        "Transition barrier on Tex in List 1 must purge trailing_discards and keep LOAD"
    );
}

#[test]
fn merge_plan_allows_pre_tail_when_not_order_precise_and_merges_compatible_visibility() {
    use winemetal_wire::{MemPtr, WmtcmdBase, WmtcmdComputeNop, WmtcmdRenderNop};

    use super::MergePlan;
    use crate::encoder::BlitEncoderData;

    let rt = make_test_view(80);
    let mut dummy_pre = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };

    // 1. `next` with `!pre_tail.is_null()` merges when `!ORDER_PRECISE`.
    let mut r0 = List::empty_render_pass();
    init_color_pass(&mut r0, &rt, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    let mut r1 = List::empty_render_pass();
    init_color_pass(&mut r1, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    r1.pre_tail = (&raw mut dummy_pre).cast::<WmtcmdBase>();
    r0.base.next = &raw mut r1.base;

    let sub = Submission {
        entry: &raw mut r0.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut plan = MergePlan::new(true, true, true);
    plan.order_precise = super::OrderPrecise::Off;
    let mut info = crate::queue::init_render_pass_info();
    // SAFETY: `r0` and `r1` are valid `RenderEncoderData` nodes in `sub`.
    unsafe { plan.plan_merge(&raw mut r0, 0, &[&sub], &mut info, false, false) };
    assert_eq!(
        plan.merged.len(),
        1,
        "pre_tail render pass must merge when !ORDER_PRECISE"
    );
    assert_eq!(plan.merged[0], &raw mut r1.base);

    // 2. Visibility buffer merging:
    //    (a) `vis = 0` -> `vis = V` (with non-null key, no deferred write) -> `vis = 0` merges!
    let vis_key = core::ptr::without_provenance::<c_void>(0x8800);
    let vis_key2 = core::ptr::without_provenance::<c_void>(0x9900);
    let mut v0 = List::empty_render_pass();
    init_color_pass(&mut v0, &rt, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    let mut v1 = List::empty_render_pass();
    init_color_pass(&mut v1, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    v1.visibility_buffer = 0x8800;
    v1.visibility_buffer_key = vis_key;
    let mut v2 = List::empty_render_pass();
    init_color_pass(&mut v2, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    let mut v3 = List::empty_render_pass();
    init_color_pass(&mut v3, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    v3.visibility_buffer = 0x9900;
    v3.visibility_buffer_key = vis_key2;
    v0.base.next = &raw mut v1.base;
    v1.base.next = &raw mut v2.base;
    v2.base.next = &raw mut v3.base;

    let vis_sub = Submission {
        entry: &raw mut v0.base,
        encoder_count: 4,
        ..Submission::default()
    };
    let mut vis_info = crate::queue::init_render_pass_info();
    // SAFETY: `v0..v3` are valid `RenderEncoderData` nodes in `vis_sub`.
    unsafe { plan.plan_merge(&raw mut v0, 0, &[&vis_sub], &mut vis_info, false, false) };
    assert_eq!(
        plan.merged,
        vec![&raw mut v1.base, &raw mut v2.base],
        "vis=0 -> vis=V -> vis=0 must merge, while distinct vis=V2 must split"
    );

    //    (b) Deferred timestamp write on `vis_key` blocks merging `v1`!
    let mut q_blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 0),
        // SAFETY: `WmtcmdBlitNop` is a `#[repr(C)]` plain-old-data wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: true,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    q_blit.base.query_resolve_only = true;
    q_blit.base.writes[0] = vis_key;
    q_blit.base.write_count = 1;
    v0.base.next = &raw mut q_blit.base;
    q_blit.base.next = &raw mut v1.base;
    v1.base.next = ptr::null_mut();
    let def_sub = Submission {
        entry: &raw mut v0.base,
        encoder_count: 3,
        ..Submission::default()
    };
    // SAFETY: `v0`, `q_blit`, and `v1` are valid encoder nodes in `def_sub`.
    unsafe { plan.plan_merge(&raw mut v0, 0, &[&def_sub], &mut vis_info, false, false) };
    assert!(
        !plan.merged.contains(&(&raw mut v1.base)),
        "deferred_write(visibility_buffer_key) must block merging v1"
    );
    let _ = core::mem::size_of::<WmtcmdRenderNop>();
}

#[test]
fn multisample_resolve_downgrades_when_overwritten_before_read_and_preserves_when_read() {
    use crate::encoder::BlitEncoderData;

    let msaa = make_test_view(87);
    let dst = make_test_view(87);
    let msaa_key = Arc::as_ptr(&msaa.descriptor).cast::<c_void>();

    // Case 1: Render0 followed by Resolve(msaa -> dst) followed by Clear(msaa) with no
    // intervening read/barrier -> folded resolve downgrades to MULTISAMPLE_RESOLVE.
    let mut r0 = List::empty_render_pass();
    init_color_pass(
        &mut r0,
        &msaa,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    let mut res0 = ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(msaa.clone()),
        dst: Some(dst.clone()),
    };
    let mut clear_msaa = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 2),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(msaa.clone()),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    r0.base.next = &raw mut res0.base;
    res0.base.next = &raw mut clear_msaa.base;
    let sub1 = Submission {
        entry: &raw mut r0.base,
        encoder_count: 3,
        ..Submission::default()
    };
    let mut plan = MergePlan::new(true, true, true);
    let mut info1 = crate::queue::init_render_pass_info();
    // SAFETY: `r0`, `res0`, and `clear_msaa` are valid encoder nodes in `sub1`.
    unsafe { plan.plan_merge(&raw mut r0, 0, &[&sub1], &mut info1, false, false) };
    assert_eq!(
        info1.colors[0].store_action, WMT_STORE_ACTION_MULTISAMPLE_RESOLVE,
        "MSAA resolve src cleared next without a read must downgrade STORE_AND_MULTISAMPLE_RESOLVE"
    );

    // Case 2: Intermediate Blit reading `msaa_key` before Clear(msaa) preserves STORE.
    let mut r1 = List::empty_render_pass();
    init_color_pass(
        &mut r1,
        &msaa,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    let mut res1 = ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(msaa.clone()),
        dst: Some(dst.clone()),
    };
    let mut read_blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 2),
        // SAFETY: `WmtcmdBlitNop` is a `#[repr(C)]` POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    read_blit.reads[0] = msaa_key;
    read_blit.read_count = 1;
    clear_msaa.base.id = 3;
    r1.base.next = &raw mut res1.base;
    res1.base.next = &raw mut read_blit.base;
    read_blit.base.next = &raw mut clear_msaa.base;
    let sub2 = Submission {
        entry: &raw mut r1.base,
        encoder_count: 4,
        ..Submission::default()
    };
    let mut info2 = crate::queue::init_render_pass_info();
    // SAFETY: `r1`, `res1`, `read_blit`, and `clear_msaa` are valid encoder nodes in `sub2`.
    unsafe { plan.plan_merge(&raw mut r1, 0, &[&sub2], &mut info2, false, false) };
    assert_eq!(
        info2.colors[0].store_action, WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE,
        "Blit reading MSAA src before Clear must preserve STORE_AND_MULTISAMPLE_RESOLVE"
    );

    // Case 3: Subsequent non-LOAD Render overwriting `msaa` downgrades STORE_AND_MULTISAMPLE_RESOLVE.
    let mut r2 = List::empty_render_pass();
    init_color_pass(
        &mut r2,
        &msaa,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    let mut res2 = ResolveEncoderData {
        base: EncoderData::new(EncoderType::Resolve, 1),
        src: Some(msaa.clone()),
        dst: Some(dst),
    };
    let mut r_overwrite = List::empty_render_pass();
    init_color_pass(
        &mut r_overwrite,
        &msaa,
        WMT_LOAD_ACTION_DONT_CARE,
        WMT_STORE_ACTION_STORE,
    );
    r_overwrite.base.id = 2;
    r2.base.next = &raw mut res2.base;
    res2.base.next = &raw mut r_overwrite.base;
    let sub3 = Submission {
        entry: &raw mut r2.base,
        encoder_count: 3,
        ..Submission::default()
    };
    let mut info3 = crate::queue::init_render_pass_info();
    // SAFETY: `r2`, `res2`, and `r_overwrite` are valid encoder nodes in `sub3`.
    unsafe { plan.plan_merge(&raw mut r2, 0, &[&sub3], &mut info3, false, false) };
    assert_eq!(
        info3.colors[0].store_action, WMT_STORE_ACTION_MULTISAMPLE_RESOLVE,
        "subsequent DONT_CARE Render overwriting MSAA src must downgrade resolve store"
    );
}

#[test]
fn clear_target_folds_across_non_conflicting_encoders_and_respects_barriers() {
    use super::clear_target;
    use crate::encoder::{BarrierEvent, BarrierEventKind, BlitEncoderData, ComputeEncoderData};

    let rt0 = make_test_view(80);
    let rt1 = make_test_view(87);
    let rt0_key = Arc::as_ptr(&rt0.descriptor).cast::<c_void>();
    let rt1_key = Arc::as_ptr(&rt1.descriptor).cast::<c_void>();

    let mut clear = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(rt0.clone()),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear.base.writes[0] = rt0_key;
    clear.base.write_count = 1;
    let mut comp = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: `WmtcmdComputeNop` is a `#[repr(C)]` POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp.base.writes_unknown = false;
    let mut blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 2),
        // SAFETY: `WmtcmdBlitNop` is a `#[repr(C)]` POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    blit.base.writes_unknown = false;
    let mut render_other = List::empty_render_pass();
    init_color_pass(
        &mut render_other,
        &rt1,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    render_other.base.id = 3;
    render_other.base.writes_unknown = false;
    render_other.base.writes[0] = rt1_key;
    render_other.base.write_count = 1;
    let mut render_target = List::empty_render_pass();
    init_color_pass(
        &mut render_target,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    render_target.base.id = 4;

    clear.base.next = &raw mut comp.base;
    comp.base.next = &raw mut blit.base;
    blit.base.next = &raw mut render_other.base;
    render_other.base.next = &raw mut render_target.base;

    let sub = Submission {
        entry: &raw mut clear.base,
        encoder_count: 5,
        ..Submission::default()
    };
    // 1. Non-conflicting Compute + Blit + unrelated Render(RT1) let Clear(RT0) fold into Render(RT0).
    // SAFETY: encoder chain and `sub` are valid for the duration of the call.
    let target = unsafe { clear_target(&raw const clear, 0, &[&sub]) };
    assert_eq!(
        target,
        Some((0, &raw mut render_target)),
        "Clear(RT0) must skip non-conflicting Compute, Blit, and Render(RT1)"
    );

    // 2. Intermediate BarrierEvent touching `rt0_key` blocks folding.
    comp.base.barriers = 1;
    let mut sub_barrier = Submission {
        entry: &raw mut clear.base,
        encoder_count: 5,
        barrier_count: 1,
        ..Submission::default()
    };
    sub_barrier.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: rt0_key,
            is_texture: true,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: false,
        },
        compute_scope: WMT_BARRIER_SCOPE_TEXTURES,
    });
    // SAFETY: encoder chain and `sub_barrier` are valid.
    let blocked_target = unsafe { clear_target(&raw const clear, 0, &[&sub_barrier]) };
    assert!(
        blocked_target.is_none(),
        "BarrierEvent touching Clear target must forbid folding"
    );

    // 3. Intermediate Render touching `rt0` (with LOAD) also stops folding.
    comp.base.barriers = 0;
    render_other.colors[0].attachment = Some(rt0);
    // SAFETY: encoder chain and `sub` are valid.
    let first_target = unsafe { clear_target(&raw const clear, 0, &[&sub]) };
    assert_eq!(
        first_target,
        Some((0, &raw mut render_other)),
        "Clear(RT0) folds into the first Render touching RT0, not across it"
    );
}

#[test]
fn boundary_resolve_downgrades_by_clear_and_render() {
    use super::{downgrade_boundary_render_by_clear, downgrade_boundary_render_by_render};

    let msaa = make_test_view(87);
    let _dst = make_test_view(87);

    let mut prev = List::empty_render_pass();
    init_color_pass(
        &mut prev,
        &msaa,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE,
    );

    let clear = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 1),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (1.0, 0),
        attachment: Some(msaa.clone()),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    downgrade_boundary_render_by_clear(&mut prev, &clear);
    assert_eq!(
        prev.colors[0].store_action, WMT_STORE_ACTION_MULTISAMPLE_RESOLVE,
        "subsequent full Clear(msaa) must downgrade boundary resolve store"
    );

    prev.colors[0].store_action = WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE;
    let mut next_render = List::empty_render_pass();
    init_color_pass(
        &mut next_render,
        &msaa,
        WMT_LOAD_ACTION_DONT_CARE,
        WMT_STORE_ACTION_STORE,
    );
    downgrade_boundary_render_by_render(&mut prev, &next_render);
    assert_eq!(
        prev.colors[0].store_action, WMT_STORE_ACTION_MULTISAMPLE_RESOLVE,
        "subsequent full-array non-LOAD Render(msaa) must downgrade boundary resolve store"
    );
}

#[test]
fn clear_fold_into_merged_render_applies_on_extended_and_blocks_non_extended() {
    use super::{ClearFold, clear_target};

    let rt_a = make_test_view(80);
    let rt_b = make_test_view(87);
    let rt_b_key = Arc::as_ptr(&rt_b.descriptor).cast::<c_void>();
    let clear_color = WMTClearColor {
        r: 0.25,
        g: 0.5,
        b: 0.75,
        a: 1.0,
    };

    // 1. `Clear0(RT_B) -> Render1(RT_A) -> Render2(RT_A, RT_B)` under `extended == true`:
    //    `clear_target` skips `Render1` and targets `Render2`. With superset merging enabled,
    //    `Render1` merges `Render2` (expanding `info1` to include `RT_B`) AND applies `Clear0` to
    //    `info1.colors[1]` so `Clear0` is never lost; when `has_non_adaptable_pso` prevents superset
    //    merging, `Render2` executes standalone and keeps `Clear0`.
    let mut clear0 = ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, 0),
        color: clear_color,
        depth_stencil: (1.0, 0),
        attachment: Some(rt_b.clone()),
        clear_dsv: 0,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    clear0.base.writes[0] = rt_b_key;
    clear0.base.write_count = 1;
    let mut render1_a = List::empty_render_pass();
    init_color_pass(
        &mut render1_a,
        &rt_a,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    render1_a.base.id = 1;
    render1_a.base.writes_unknown = false;
    let mut render2_ab = List::empty_render_pass();
    init_color_pass(
        &mut render2_ab,
        &rt_a,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    render2_ab.render_target_count = 2;
    render2_ab.colors[1].attachment = Some(rt_b.clone());
    render2_ab.colors[1].load_action = WMT_LOAD_ACTION_LOAD;
    render2_ab.colors[1].store_action = WMT_STORE_ACTION_STORE;
    render2_ab.base.id = 2;
    clear0.base.next = &raw mut render1_a.base;
    render1_a.base.next = &raw mut render2_ab.base;
    let sub1 = Submission {
        entry: &raw mut clear0.base,
        encoder_count: 3,
        ..Submission::default()
    };
    // SAFETY: encoder pointers and `sub1` are valid for the call.
    let folded_target = unsafe { clear_target(&raw const clear0, 0, &[&sub1]) };
    assert_eq!(folded_target, Some((0, &raw mut render2_ab)));
    let mut plan_ext = MergePlan::new(true, true, true).with_superset(true);
    plan_ext.clear_folds.push(ClearFold {
        clear_list: 0,
        list: 0,
        target: &raw mut render2_ab.base,
        clear: &raw const clear0,
    });
    let mut info1 = crate::queue::init_render_pass_info();
    // SAFETY: `render1_a`, `render2_ab`, and `sub1` are valid for `plan_merge`.
    unsafe { plan_ext.plan_merge(&raw mut render1_a, 0, &[&sub1], &mut info1, false, false) };
    assert_eq!(plan_ext.merged, vec![&raw mut render2_ab.base]);
    assert_eq!(
        info1.colors[1].load_action, WMT_LOAD_ACTION_CLEAR,
        "superset merge of Render2(RT_A, RT_B) into Render1(RT_A) must apply Clear0 to RT_B"
    );
    assert_eq!(
        info1.colors[1].clear_color.r.to_bits(),
        clear_color.r.to_bits()
    );

    render1_a.has_non_adaptable_pso = true;
    let mut info1_blocked = crate::queue::init_render_pass_info();
    // SAFETY: `render1_a`, `render2_ab`, and `sub1` are valid for `plan_merge`.
    unsafe {
        plan_ext.plan_merge(
            &raw mut render1_a,
            0,
            &[&sub1],
            &mut info1_blocked,
            false,
            false,
        );
    }
    assert_eq!(
        plan_ext.merged.len(),
        0,
        "non-adaptable PSO must still block superset merge cleanly"
    );

    // 2. When a `ClearFold` targets a merged pass (`Render1(RT_A, RT_B) -> Render2(RT_A, RT_B)`),
    //    `plan_merge` with `extended == true` merges `Render2` AND applies `Clear0` to slot 1,
    //    while `extended == false` refuses merging `Render2` so the clear is never dropped.
    let mut render1_ab = List::empty_render_pass();
    init_color_pass(
        &mut render1_ab,
        &rt_a,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    render1_ab.render_target_count = 2;
    render1_ab.colors[1].attachment = Some(rt_b);
    render1_ab.colors[1].load_action = WMT_LOAD_ACTION_LOAD;
    render1_ab.colors[1].store_action = WMT_STORE_ACTION_STORE;
    render1_ab.base.id = 1;
    render1_ab.base.next = &raw mut render2_ab.base;
    let sub2 = Submission {
        entry: &raw mut render1_ab.base,
        encoder_count: 2,
        ..Submission::default()
    };

    let mut plan_exact_ext = MergePlan::new(true, true, true);
    plan_exact_ext.clear_folds.push(ClearFold {
        clear_list: 0,
        list: 0,
        target: &raw mut render2_ab.base,
        clear: &raw const clear0,
    });
    let mut info2 = crate::queue::init_render_pass_info();
    info2.colors[1].load_action = WMT_LOAD_ACTION_LOAD;
    // SAFETY: `render1_ab`, `render2_ab`, `clear0`, and `sub2` are valid for `plan_merge`.
    unsafe {
        plan_exact_ext.plan_merge(&raw mut render1_ab, 0, &[&sub2], &mut info2, false, false);
    }
    assert_eq!(plan_exact_ext.merged, vec![&raw mut render2_ab.base]);
    assert_eq!(
        info2.colors[1].load_action, WMT_LOAD_ACTION_CLEAR,
        "extended merge of a ClearFold target must apply the folded clear load action"
    );
    assert_eq!(
        info2.colors[1].clear_color.r.to_bits(),
        clear_color.r.to_bits()
    );
    assert_eq!(
        info2.colors[1].clear_color.g.to_bits(),
        clear_color.g.to_bits()
    );
    assert_eq!(
        info2.colors[1].clear_color.b.to_bits(),
        clear_color.b.to_bits()
    );
    assert_eq!(
        info2.colors[1].clear_color.a.to_bits(),
        clear_color.a.to_bits()
    );

    let mut plan_non_ext = MergePlan::new(true, true, false);
    plan_non_ext.clear_folds.push(ClearFold {
        clear_list: 0,
        list: 0,
        target: &raw mut render2_ab.base,
        clear: &raw const clear0,
    });
    let mut info3 = crate::queue::init_render_pass_info();
    // SAFETY: `render1_ab`, `render2_ab`, `clear0`, and `sub2` are valid for `plan_merge`.
    unsafe { plan_non_ext.plan_merge(&raw mut render1_ab, 0, &[&sub2], &mut info3, false, false) };
    assert!(
        plan_non_ext.merged.is_empty(),
        "non-extended merge must refuse merging a pass that still carries a ClearFold"
    );
}

#[test]
fn plan_blit_and_compute_merge_cross_cl_and_respect_barriers() {
    use winemetal_sys::wire::{
        MemPtr, WMT_BLIT_COMMAND_NOP, WMT_COMPUTE_COMMAND_NOP, WmtcmdBase, WmtcmdComputeNop,
    };

    use crate::{
        abi::barrier::D3D12_RESOURCE_STATE_COPY_SOURCE,
        encoder::{AliasingBarrier, BlitEncoderData, ComputeEncoderData},
    };

    let rt_a = 0x5100usize as *const c_void;
    let rt_b = 0x5200usize as *const c_void;

    // 1. Blit1 (CL0) -> Null -> timestamp_only Blit -> non-COMMON Transition -> Blit2 (CL1)
    let mut noop_cmd1 = WmtcmdComputeNop {
        r#type: WMT_BLIT_COMMAND_NOP,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut noop_cmd2 = noop_cmd1;
    let mut blit1 = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 1),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut noop_cmd1).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    blit1.base.writes_unknown = false;
    blit1.base.writes[0] = rt_a;
    blit1.base.write_count = 1;
    let mut null_enc = EncoderData::new(EncoderType::Null, 2);
    let mut ts_blit = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 3),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    ts_blit.base.timestamp_only = true;
    ts_blit.base.writes_unknown = false;
    let mut blit2 = BlitEncoderData {
        base: EncoderData::new(EncoderType::Blit, 4),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut noop_cmd2).cast::<WmtcmdBase>(),
        reads: [ptr::null(); BLIT_READS_CAP],
        read_count: 0,
        reads_unknown: false,
        has_query_resolve: false,
        deferred_present_copy: None,
        retained_objs: Vec::new(),
    };
    blit2.base.barriers_last = 1;
    blit2.base.writes_unknown = false;
    blit1.base.next = &raw mut null_enc;
    null_enc.next = &raw mut ts_blit.base;

    let sub0 = Submission {
        entry: &raw mut blit1.base,
        encoder_count: 3,
        ..Submission::default()
    };
    let mut sub1 = Submission {
        entry: &raw mut blit2.base,
        encoder_count: 1,
        barrier_count: 1,
        ..Submission::default()
    };
    sub1.barrier_transitions.push((
        1,
        rt_a,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    ));
    let mut plan = MergePlan::new(true, true, true);
    // SAFETY: encoders and submissions are valid for the call.
    unsafe { plan.plan_blit_merge(&raw mut blit1, 0, &[&sub0, &sub1], true) };
    assert_eq!(
        plan.merged,
        vec![&raw mut ts_blit.base, &raw mut blit2.base]
    );

    // COMMON transition on a written resource stops Blit merge.
    sub1.barrier_transitions.clear();
    sub1.barrier_transitions.push((
        1,
        rt_a,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    ));
    // SAFETY: encoders and submissions are valid for the call.
    unsafe { plan.plan_blit_merge(&raw mut blit1, 0, &[&sub0, &sub1], true) };
    assert_eq!(plan.merged.len(), 0);

    // 2. Compute merging: same-CL disjoint writes -> no memory barrier needed;
    // overlapping writes / crossing barriers / cross-CL -> needs memory barrier.
    let mut c_cmd1 = WmtcmdComputeNop {
        r#type: WMT_COMPUTE_COMMAND_NOP,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut c_cmd2 = c_cmd1;
    let mut comp1 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 10),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd1).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp1.base.writes_unknown = false;
    comp1.base.writes[0] = rt_a;
    comp1.base.write_count = 1;
    let mut comp2 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 11),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd2).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp2.base.writes_unknown = false;
    comp2.base.writes[0] = rt_b;
    comp2.base.write_count = 1;
    comp1.base.next = &raw mut comp2.base;

    let c_sub_same = Submission {
        entry: &raw mut comp1.base,
        encoder_count: 2,
        ..Submission::default()
    };
    // SAFETY: encoders and submission are valid for the call.
    unsafe { plan.plan_compute_merge(&raw mut comp1, 0, &[&c_sub_same], true) };
    assert_eq!(plan.merged, vec![&raw mut comp2.base]);
    assert_eq!(plan.merge_step_barriers, vec![0]);

    // Overlapping write requires a Compute memory barrier between passes.
    comp2.base.writes[0] = rt_a;
    // SAFETY: encoders and submission are valid for the call.
    unsafe { plan.plan_compute_merge(&raw mut comp1, 0, &[&c_sub_same], true) };
    assert_eq!(plan.merged, vec![&raw mut comp2.base]);
    assert_eq!(
        plan.merge_step_barriers,
        vec![WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES]
    );

    // Cross-CL Compute merge also requires a Compute memory barrier.
    comp1.base.next = ptr::null_mut();
    comp2.base.writes[0] = rt_b;
    let c_sub0 = Submission {
        entry: &raw mut comp1.base,
        encoder_count: 1,
        ..Submission::default()
    };
    let mut c_sub1 = Submission {
        entry: &raw mut comp2.base,
        encoder_count: 1,
        ..Submission::default()
    };
    // SAFETY: encoders and submissions are valid for the call.
    unsafe { plan.plan_compute_merge(&raw mut comp1, 0, &[&c_sub0, &c_sub1], true) };
    assert_eq!(plan.merged, vec![&raw mut comp2.base]);
    assert_eq!(
        plan.merge_step_barriers,
        vec![WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES]
    );

    // Any Aliasing barrier (named or wildcard) between CLs stops Compute merge cleanly.
    c_sub1.barrier_count = 1;
    comp2.base.barriers_last = 1;
    c_sub1.barrier_aliasing.push(AliasingBarrier {
        call: 1,
        before: rt_a,
        before_range: PlacedRange::EMPTY,
        after: rt_b,
        after_range: PlacedRange::EMPTY,
    });
    // SAFETY: encoders and submissions are valid for the call.
    unsafe { plan.plan_compute_merge(&raw mut comp1, 0, &[&c_sub0, &c_sub1], true) };
    assert_eq!(plan.merged.len(), 0);

    // Wildcard Aliasing barrier (null before or after) also stops Compute merge cleanly.
    c_sub1.barrier_aliasing[0].before = ptr::null();
    // SAFETY: encoders and submissions are valid for the call.
    unsafe { plan.plan_compute_merge(&raw mut comp1, 0, &[&c_sub0, &c_sub1], true) };
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn superset_merge_expands_attachments_and_respects_hazards() {
    let rt0 = make_test_view(80);
    let rt1 = make_test_view(87);
    let ds = make_test_view(260);
    let rt1_key = Arc::as_ptr(&rt1.descriptor).cast::<c_void>();

    // Pass A: (rt0), Pass B: (rt0, rt1, ds), Pass C: (rt0, ds)
    let mut a = List::empty_render_pass();
    init_color_pass(&mut a, &rt0, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    a.base.id = 1;

    let mut b = List::empty_render_pass();
    init_color_pass(&mut b, &rt0, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    b.render_target_count = 2;
    b.colors[1].attachment = Some(rt1.clone());
    b.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
    b.colors[1].store_action = WMT_STORE_ACTION_STORE;
    b.dsv_planar_flags = 3;
    b.depth.attachment = Some(ds.clone());
    b.depth.load_action = WMT_LOAD_ACTION_LOAD;
    b.depth.store_action = WMT_STORE_ACTION_STORE;
    b.stencil.attachment = Some(ds.clone());
    b.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    b.stencil.store_action = WMT_STORE_ACTION_STORE;
    b.base.id = 2;

    let mut c = List::empty_render_pass();
    init_color_pass(&mut c, &rt0, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    c.dsv_planar_flags = 3;
    c.depth.attachment = Some(ds.clone());
    c.depth.load_action = WMT_LOAD_ACTION_LOAD;
    c.depth.store_action = WMT_STORE_ACTION_STORE;
    c.stencil.attachment = Some(ds);
    c.stencil.load_action = WMT_LOAD_ACTION_LOAD;
    c.stencil.store_action = WMT_STORE_ACTION_STORE;
    c.base.id = 3;

    a.base.next = &raw mut b.base;
    b.base.next = &raw mut c.base;
    let mut sub = Submission {
        entry: &raw mut a.base,
        encoder_count: 3,
        ..Submission::default()
    };
    let mut info = empty_render_pass_info();
    info.colors[0].texture = rt0.texture();
    info.colors[0].load_action = WMT_LOAD_ACTION_CLEAR;
    info.colors[0].store_action = WMT_STORE_ACTION_STORE;

    let mut plan = MergePlan::new(true, true, true).with_superset(true);
    // SAFETY: encoders and `sub` are valid for `plan_merge`.
    unsafe { plan.plan_merge(&raw mut a, 0, &[&sub], &mut info, false, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base, &raw mut c.base]);
    assert_eq!(info.colors[1].texture, rt1.texture());
    assert_eq!(info.colors[1].load_action, WMT_LOAD_ACTION_CLEAR);
    assert_ne!(info.depth.texture, 0);

    // Hazard 1: Transition barrier touching newly-added `rt1` blocks superset merge.
    b.base.barriers_last = 1;
    c.base.barriers_last = 1;
    sub.barrier_count = 1;
    sub.barrier_names.push((1, rt1_key));
    sub.barrier_transitions.push((
        1,
        rt1_key,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    ));
    let mut info_blocked = empty_render_pass_info();
    // SAFETY: encoders and `sub` are valid for `plan_merge`.
    unsafe { plan.plan_merge(&raw mut a, 0, &[&sub], &mut info_blocked, false, false) };
    assert_eq!(plan.merged.len(), 0);

    // Hazard 2: Omitting `rt1` while `c.uav_writes == true` merges B into A, then stops before C.
    sub.barrier_count = 0;
    sub.barrier_names.clear();
    sub.barrier_transitions.clear();
    b.base.barriers_last = 0;
    c.base.barriers_last = 0;
    c.uav_writes = true;
    let mut info_partial = empty_render_pass_info();
    info_partial.colors[0].texture = rt0.texture();
    info_partial.colors[0].load_action = a.colors[0].load_action;
    info_partial.colors[0].store_action = a.colors[0].store_action;
    // SAFETY: encoders and `sub` are valid for `plan_merge`.
    unsafe { plan.plan_merge(&raw mut a, 0, &[&sub], &mut info_partial, false, false) };
    assert_eq!(plan.merged, vec![&raw mut b.base]);
}

#[test]
fn clear_dsv_folds_into_ro_dsv_pass_and_intra_batch_elides_dead_stores() {
    use super::{apply_execute_discards, clear_target};
    use crate::encoder::{BarrierEvent, BarrierEventKind, BarrierOpacity};

    let rt0 = make_test_view(70);
    let rt1 = make_test_view(71);
    let ds = make_test_view(260);
    let key_b = core::ptr::without_provenance::<c_void>(0xBBBB_0010);
    let key_c = core::ptr::without_provenance::<c_void>(0xCCCC_0010);

    // 1. `Clear(DSV)` folds into a read-only DSV render pass (`ro = 1`) and promotes `store_action`
    //    to `WMT_STORE_ACTION_STORE` unless explicitly discarded (`dsv_explicit_discard & 1`).
    let mut r_ro = List::empty_render_pass();
    r_ro.render_target_width = 64;
    r_ro.render_target_height = 64;
    r_ro.render_target_array_length = 1;
    r_ro.dsv_planar_flags = 1;
    r_ro.dsv_readonly_flags = 1;
    r_ro.depth.attachment = Some(ds.clone());
    r_ro.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r_ro.depth.store_action = WMT_STORE_ACTION_DONT_CARE;

    let make_clear = |id: u64, att: TextureViewRef, clear_dsv: u32| ClearEncoderData {
        base: EncoderData::new(EncoderType::Clear, id),
        color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        depth_stencil: (0.25, 0),
        attachment: Some(att),
        clear_dsv,
        array_length: 1,
        width: 64,
        height: 64,
        depth_plane: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    };
    let clear_ds = make_clear(1, ds.clone(), 1);
    assert_eq!(clear_slot(&clear_ds, &r_ro), CLEAR_DEPTH_STENCIL);
    let mut info_ro = empty_render_pass_info();
    info_ro.depth.texture = ds.texture();
    info_ro.depth.load_action = WMT_LOAD_ACTION_LOAD;
    info_ro.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    apply_clear(&clear_ds, &r_ro, &mut info_ro);
    assert_eq!(info_ro.depth.load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info_ro.depth.store_action, WMT_STORE_ACTION_STORE);

    // Respect `dsv_explicit_discard` when depth was explicitly discarded.
    r_ro.dsv_explicit_discard = 1;
    let mut info_disc = empty_render_pass_info();
    info_disc.depth.texture = ds.texture();
    info_disc.depth.load_action = WMT_LOAD_ACTION_LOAD;
    info_disc.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    apply_clear(&clear_ds, &r_ro, &mut info_disc);
    assert_eq!(info_disc.depth.load_action, WMT_LOAD_ACTION_CLEAR);
    assert_eq!(info_disc.depth.store_action, WMT_STORE_ACTION_DONT_CARE);

    // 2. Extended scan (>32 passes, <=128) + committed Aliasing(B, C) still allows `Clear(T)` fold.
    let mut c_long = make_clear(1, rt0.clone(), 0);
    c_long.base.writes[0] = rt0.descriptor_ptr();
    c_long.base.write_count = 1;
    let mut mid_passes: Vec<RenderEncoderData> = (0..40u64)
        .map(|idx| {
            let mut m = List::empty_render_pass();
            init_color_pass(&mut m, &rt1, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
            m.base.id = 10 + idx;
            m.base.writes_unknown = false;
            m
        })
        .collect();
    mid_passes[20].base.barriers = 1;
    let mut target_long = List::empty_render_pass();
    init_color_pass(
        &mut target_long,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    target_long.base.barriers = 1;
    c_long.base.next = &raw mut mid_passes[0].base;
    for idx in 0..(mid_passes.len() - 1) {
        mid_passes[idx].base.next = &raw mut mid_passes[idx + 1].base;
    }
    mid_passes.last_mut().expect("non-empty").base.next = &raw mut target_long.base;
    let mut sub_long = Submission {
        entry: &raw mut c_long.base,
        encoder_count: 42,
        barrier_count: 1,
        ..Submission::default()
    };
    sub_long.barrier_aliasing.push(AliasingBarrier {
        call: 1,
        before: key_b,
        after: key_c,
        before_range: PlacedRange::EMPTY,
        after_range: PlacedRange::EMPTY,
    });
    sub_long.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Opaque {
            opacity: BarrierOpacity::Aliasing,
        },
        compute_scope: WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
    });
    // SAFETY: encoder chain and `sub_long` are live.
    let target_long_found = unsafe { clear_target(&raw const c_long, 0, &[&sub_long]) };
    assert_eq!(target_long_found, Some((0, &raw mut target_long)));

    // 3. Intra-batch dead-store elision: `Render_A(RT0, STORE) -> Render(RT1) -> Render_B(RT0, CLEAR)`
    //    downgrades `Render_A`'s `RT0` store_action to `DONT_CARE`.
    let mut pass_a = List::empty_render_pass();
    init_color_pass(
        &mut pass_a,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass_a.depth.attachment = Some(ds.clone());
    pass_a.depth.load_action = WMT_LOAD_ACTION_LOAD;
    pass_a.depth.store_action = WMT_STORE_ACTION_STORE;
    pass_a.base.writes_unknown = false;

    let mut pass_mid = List::empty_render_pass();
    init_color_pass(
        &mut pass_mid,
        &rt1,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass_mid.base.writes_unknown = false;

    let mut pass_b = List::empty_render_pass();
    init_color_pass(
        &mut pass_b,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_b.base.writes_unknown = false;

    let mut clear_d = make_clear(4, ds, 1);

    pass_a.base.next = &raw mut pass_mid.base;
    pass_mid.base.next = &raw mut pass_b.base;
    pass_b.base.next = &raw mut clear_d.base;
    let sub_elide = Submission {
        entry: &raw mut pass_a.base,
        encoder_count: 4,
        ..Submission::default()
    };
    apply_execute_discards(&[&sub_elide]);
    assert_eq!(pass_a.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass_a.depth.store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass_a.dsv_explicit_discard & 1, 1);
}

#[test]
fn superset_key_safe_rejects_opaque_transitions_aliasing_and_simultaneous() {
    use crate::{abi::barrier::D3D12_RESOURCE_STATE_DEPTH_READ, encoder::BarrierOpacity};

    let make_info_from_render = |r: &RenderEncoderData| -> WMTRenderPassInfo {
        let mut info = empty_render_pass_info();
        for i in 0..8 {
            if let Some(att) = r.colors[i].attachment.as_ref() {
                info.colors[i].texture = att.texture();
                info.colors[i].load_action = r.colors[i].load_action;
                info.colors[i].store_action = r.colors[i].store_action;
            }
        }
        if let Some(att) = r.depth.attachment.as_ref() {
            info.depth.texture = att.texture();
            info.depth.load_action = r.depth.load_action;
            info.depth.store_action = r.depth.store_action;
        }
        info
    };

    let rt0 = make_test_view(80);
    let rt1 = make_test_view(87);
    let ds = make_test_view(252);
    let ds_key = ds.descriptor_ptr();
    let rt1_key = rt1.descriptor_ptr();

    // 1. Any barrier naming/transitioning an omitted DSV rejects superset merge cleanly.
    let mut r_ds = List::empty_render_pass();
    init_color_pass(
        &mut r_ds,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    r_ds.depth.attachment = Some(ds.clone());
    r_ds.depth.load_action = WMT_LOAD_ACTION_LOAD;
    r_ds.depth.store_action = WMT_STORE_ACTION_DONT_CARE;
    r_ds.base.writes_unknown = false;
    r_ds.base.barriers_last = 0;

    let mut r_nods = List::empty_render_pass();
    init_color_pass(
        &mut r_nods,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    r_nods.base.writes_unknown = false;
    r_nods.base.barriers_last = 1;
    r_ds.base.next = &raw mut r_nods.base;

    let mut sub_omit = Submission {
        entry: &raw mut r_ds.base,
        encoder_count: 2,
        barrier_count: 1,
        ..Submission::default()
    };
    let mut plan = MergePlan::new(true, true, true).with_superset(true);
    let mut info_clean = make_info_from_render(&r_ds);
    // SAFETY: encoders and submission are valid.
    unsafe {
        plan.plan_merge(
            &raw mut r_ds,
            0,
            &[&sub_omit],
            &mut info_clean,
            false,
            false,
        );
    }
    assert_eq!(plan.merged, vec![&raw mut r_nods.base]);

    sub_omit.barrier_names.push((1, ds_key));
    sub_omit.barrier_transitions.push((
        1,
        ds_key,
        D3D12_RESOURCE_STATE_DEPTH_READ,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    ));
    let mut info_tr = make_info_from_render(&r_ds);
    // SAFETY: encoders and submission are valid.
    unsafe { plan.plan_merge(&raw mut r_ds, 0, &[&sub_omit], &mut info_tr, false, false) };
    assert_eq!(plan.merged.len(), 0);

    // 2. Any barrier_opaque (even UavBarrier < ALWAYS), Aliasing, or simultaneous attachment
    //    rejects superset merge cleanly.
    let mut base_depth = List::empty_render_pass();
    base_depth.render_target_width = 64;
    base_depth.render_target_height = 64;
    base_depth.render_target_array_length = 1;
    base_depth.depth.attachment = Some(ds.clone());
    base_depth.depth.load_action = WMT_LOAD_ACTION_CLEAR;
    base_depth.depth.store_action = WMT_STORE_ACTION_STORE;
    base_depth.base.writes_unknown = false;

    let mut next_rt = List::empty_render_pass();
    init_color_pass(
        &mut next_rt,
        &rt1,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    next_rt.depth.attachment = Some(ds);
    next_rt.depth.load_action = WMT_LOAD_ACTION_LOAD;
    next_rt.depth.store_action = WMT_STORE_ACTION_STORE;
    next_rt.base.writes_unknown = false;
    next_rt.base.barriers_last = 1;
    base_depth.base.next = &raw mut next_rt.base;

    let mut sub_add = Submission {
        entry: &raw mut base_depth.base,
        encoder_count: 2,
        barrier_count: 1,
        ..Submission::default()
    };
    let mut info_ok = make_info_from_render(&base_depth);
    // SAFETY: valid.
    unsafe {
        plan.plan_merge(
            &raw mut base_depth,
            0,
            &[&sub_add],
            &mut info_ok,
            false,
            false,
        );
    }
    assert_eq!(plan.merged, vec![&raw mut next_rt.base]);

    sub_add.barrier_opaque.push((1, BarrierOpacity::UavBarrier));
    let mut info_uav = make_info_from_render(&base_depth);
    // SAFETY: valid.
    unsafe {
        plan.plan_merge(
            &raw mut base_depth,
            0,
            &[&sub_add],
            &mut info_uav,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);
    sub_add.barrier_opaque.clear();

    sub_add.barrier_aliasing.push(AliasingBarrier {
        call: 1,
        before: ds_key,
        after: rt1_key,
        before_range: PlacedRange::EMPTY,
        after_range: PlacedRange::EMPTY,
    });
    let mut info_al = make_info_from_render(&base_depth);
    // SAFETY: valid.
    unsafe {
        plan.plan_merge(
            &raw mut base_depth,
            0,
            &[&sub_add],
            &mut info_al,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);
    sub_add.barrier_aliasing.clear();

    next_rt.simultaneous_color_mask = 1;
    let mut info_sim = make_info_from_render(&base_depth);
    // SAFETY: valid.
    unsafe {
        plan.plan_merge(
            &raw mut base_depth,
            0,
            &[&sub_add],
            &mut info_sim,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn superset_merge_rejects_expanding_into_wide_gbuffer_mrt() {
    let rt0 = make_test_view(70);
    let rt1 = make_test_view(71);
    let rt2 = make_test_view(80);
    let rt3 = make_test_view(87);
    let rts = [&rt0, &rt1, &rt2, &rt3];

    // 1. 1-RTV pass followed by 4-RTV GBuffer pass (`union_color_count == 4 > 2`,
    //    `added_color_count == 3`) must be rejected.
    let mut single = List::empty_render_pass();
    init_color_pass(
        &mut single,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    single.base.id = 1;

    let mut gbuffer = List::empty_render_pass();
    init_color_pass(
        &mut gbuffer,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    gbuffer.render_target_count = 4;
    for (idx, rt) in rts.iter().enumerate().skip(1) {
        gbuffer.colors[idx].attachment = Some((*rt).clone());
        gbuffer.colors[idx].load_action = WMT_LOAD_ACTION_CLEAR;
        gbuffer.colors[idx].store_action = WMT_STORE_ACTION_STORE;
    }
    gbuffer.base.id = 2;

    single.base.next = &raw mut gbuffer.base;
    let sub_reject = Submission {
        entry: &raw mut single.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info_reject = empty_render_pass_info();
    info_reject.colors[0].texture = rt0.texture();
    info_reject.colors[0].load_action = WMT_LOAD_ACTION_CLEAR;
    info_reject.colors[0].store_action = WMT_STORE_ACTION_STORE;

    let mut plan = MergePlan::new(true, true, true).with_superset(true);
    // SAFETY: encoders and `sub_reject` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(
            &raw mut single,
            0,
            &[&sub_reject],
            &mut info_reject,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);

    // 2. Two identical 4-RTV passes (`added_color_count == 0 && omitted_color_count == 0`) still merge.
    let mut gbuffer_a = List::empty_render_pass();
    init_color_pass(
        &mut gbuffer_a,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    gbuffer_a.render_target_count = 4;
    for (idx, rt) in rts.iter().enumerate().skip(1) {
        gbuffer_a.colors[idx].attachment = Some((*rt).clone());
        gbuffer_a.colors[idx].load_action = WMT_LOAD_ACTION_CLEAR;
        gbuffer_a.colors[idx].store_action = WMT_STORE_ACTION_STORE;
    }
    gbuffer_a.base.id = 3;

    let mut gbuffer_b = List::empty_render_pass();
    init_color_pass(
        &mut gbuffer_b,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    gbuffer_b.render_target_count = 4;
    for (idx, rt) in rts.iter().enumerate().skip(1) {
        gbuffer_b.colors[idx].attachment = Some((*rt).clone());
        gbuffer_b.colors[idx].load_action = WMT_LOAD_ACTION_LOAD;
        gbuffer_b.colors[idx].store_action = WMT_STORE_ACTION_STORE;
    }
    gbuffer_b.base.id = 4;

    gbuffer_a.base.next = &raw mut gbuffer_b.base;
    let sub_identical = Submission {
        entry: &raw mut gbuffer_a.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info_identical = empty_render_pass_info();
    for (idx, rt) in rts.iter().enumerate() {
        info_identical.colors[idx].texture = rt.texture();
        info_identical.colors[idx].load_action = gbuffer_a.colors[idx].load_action;
        info_identical.colors[idx].store_action = gbuffer_a.colors[idx].store_action;
    }

    // SAFETY: encoders and `sub_identical` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(
            &raw mut gbuffer_a,
            0,
            &[&sub_identical],
            &mut info_identical,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 1);
}

#[test]
fn exact_extended_merge_rejects_all_superset_expansions_by_default() {
    let rt0 = make_test_view(80);
    let rt1 = make_test_view(87);
    let ds = make_test_view(260);
    let mut plan = MergePlan::new(true, true, true);

    let set_dsv = |pass: &mut RenderEncoderData, load: u32, store: u32| {
        pass.render_target_width = 64;
        pass.render_target_height = 64;
        pass.render_target_array_length = 1;
        pass.dsv_planar_flags = 3;
        pass.depth.attachment = Some(ds.clone());
        pass.depth.load_action = load;
        pass.depth.store_action = store;
        pass.stencil.attachment = Some(ds.clone());
        pass.stencil.load_action = load;
        pass.stencil.store_action = store;
    };
    let make_info = |pass: &RenderEncoderData| -> WMTRenderPassInfo {
        let mut info = empty_render_pass_info();
        for i in 0..8 {
            if let Some(att) = pass.colors[i].attachment.as_ref() {
                info.colors[i].texture = att.texture();
                info.colors[i].load_action = pass.colors[i].load_action;
                info.colors[i].store_action = pass.colors[i].store_action;
            }
        }
        if let Some(att) = pass.depth.attachment.as_ref() {
            info.depth.texture = att.texture();
            info.depth.load_action = pass.depth.load_action;
            info.depth.store_action = pass.depth.store_action;
        }
        if let Some(att) = pass.stencil.attachment.as_ref() {
            info.stencil.texture = att.texture();
            info.stencil.load_action = pass.stencil.load_action;
            info.stencil.store_action = pass.stencil.store_action;
        }
        info
    };

    // 1. 0-RTV Depth Prepass (dsv=D32S8) -> 1-RTV Velocity (rt0, dsv=D32S8) with zero barriers -> REJECTED.
    let mut depth_prepass = List::empty_render_pass();
    set_dsv(
        &mut depth_prepass,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    depth_prepass.base.id = 1;
    depth_prepass.base.writes_unknown = false;

    let mut velocity = List::empty_render_pass();
    init_color_pass(
        &mut velocity,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    set_dsv(&mut velocity, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    velocity.base.id = 2;
    velocity.base.writes_unknown = false;

    depth_prepass.base.next = &raw mut velocity.base;
    let sub1 = Submission {
        entry: &raw mut depth_prepass.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info1 = make_info(&depth_prepass);
    // SAFETY: encoders and `sub1` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(
            &raw mut depth_prepass,
            0,
            &[&sub1],
            &mut info1,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);

    // 2. 1-RTV (rt0) -> 2-RTV (rt0, rt1) with zero barriers -> REJECTED.
    let mut pass_1rtv = List::empty_render_pass();
    init_color_pass(
        &mut pass_1rtv,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_1rtv.base.id = 3;
    pass_1rtv.base.writes_unknown = false;

    let mut pass_2rtv = List::empty_render_pass();
    init_color_pass(
        &mut pass_2rtv,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass_2rtv.render_target_count = 2;
    pass_2rtv.colors[1].attachment = Some(rt1);
    pass_2rtv.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
    pass_2rtv.colors[1].store_action = WMT_STORE_ACTION_STORE;
    pass_2rtv.base.id = 4;
    pass_2rtv.base.writes_unknown = false;

    pass_1rtv.base.next = &raw mut pass_2rtv.base;
    let sub2 = Submission {
        entry: &raw mut pass_1rtv.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info2 = make_info(&pass_1rtv);
    // SAFETY: encoders and `sub2` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(&raw mut pass_1rtv, 0, &[&sub2], &mut info2, false, false);
    }
    assert_eq!(plan.merged.len(), 0);

    // 3. 1-RTV + DSV (rt0, dsv=D32S8) -> 1-RTV no-DSV (rt0, dsv=None) with zero barriers -> REJECTED.
    let mut pass_rt0_dsv = List::empty_render_pass();
    init_color_pass(
        &mut pass_rt0_dsv,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    set_dsv(
        &mut pass_rt0_dsv,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass_rt0_dsv.base.id = 5;
    pass_rt0_dsv.base.writes_unknown = false;

    let mut pass_rt0_nodsv = List::empty_render_pass();
    init_color_pass(
        &mut pass_rt0_nodsv,
        &rt0,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    pass_rt0_nodsv.base.id = 6;
    pass_rt0_nodsv.base.writes_unknown = false;

    pass_rt0_dsv.base.next = &raw mut pass_rt0_nodsv.base;
    let sub3 = Submission {
        entry: &raw mut pass_rt0_dsv.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info3 = make_info(&pass_rt0_dsv);
    // SAFETY: encoders and `sub3` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(&raw mut pass_rt0_dsv, 0, &[&sub3], &mut info3, false, false);
    }
    assert_eq!(plan.merged.len(), 0);

    // 4. 1-RTV no-DSV (rt0, dsv=None) -> 1-RTV + DSV (rt0, dsv=D32S8) with zero barriers -> REJECTED.
    pass_rt0_nodsv.colors[0].load_action = WMT_LOAD_ACTION_CLEAR;
    pass_rt0_dsv.colors[0].load_action = WMT_LOAD_ACTION_LOAD;
    pass_rt0_nodsv.base.next = &raw mut pass_rt0_dsv.base;
    pass_rt0_dsv.base.next = ptr::null_mut();
    let sub4 = Submission {
        entry: &raw mut pass_rt0_nodsv.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info4 = make_info(&pass_rt0_nodsv);
    // SAFETY: encoders and `sub4` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(
            &raw mut pass_rt0_nodsv,
            0,
            &[&sub4],
            &mut info4,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);

    // 5. Exact-same-attachment (rt0, dsv=D32S8) -> (rt0, dsv=D32S8) with DONT_CARE load/store -> MERGES.
    let mut exact_a = List::empty_render_pass();
    init_color_pass(
        &mut exact_a,
        &rt0,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    set_dsv(&mut exact_a, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    exact_a.base.id = 7;
    exact_a.base.writes_unknown = false;

    let mut exact_b = List::empty_render_pass();
    init_color_pass(
        &mut exact_b,
        &rt0,
        WMT_LOAD_ACTION_DONT_CARE,
        WMT_STORE_ACTION_DONT_CARE,
    );
    set_dsv(
        &mut exact_b,
        WMT_LOAD_ACTION_DONT_CARE,
        WMT_STORE_ACTION_DONT_CARE,
    );
    exact_b.base.id = 8;
    exact_b.base.writes_unknown = false;

    exact_a.base.next = &raw mut exact_b.base;
    let sub5 = Submission {
        entry: &raw mut exact_a.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info5 = make_info(&exact_a);
    // SAFETY: encoders and `sub5` are valid for `plan_merge`.
    unsafe {
        plan.plan_merge(&raw mut exact_a, 0, &[&sub5], &mut info5, false, false);
    }
    assert_eq!(plan.merged.len(), 1);
}

#[test]
fn merge_plan_pre_tail_under_order_precise_merges_without_prior_uav_and_refuses_with_prior_uav() {
    use winemetal_wire::{MemPtr, WmtcmdBase, WmtcmdComputeNop};

    use super::OrderPrecise;

    let rt = make_test_view(80);
    let mut dummy_pre = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };

    let mut r0 = List::empty_render_pass();
    init_color_pass(&mut r0, &rt, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    let mut r1 = List::empty_render_pass();
    init_color_pass(&mut r1, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    r1.pre_tail = (&raw mut dummy_pre).cast::<WmtcmdBase>();
    r0.base.next = &raw mut r1.base;

    let sub = Submission {
        entry: &raw mut r0.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut plan = MergePlan::new(true, true, true);
    plan.order_precise = OrderPrecise::On;

    // 1. `!prior_uav_writes`: `pre_tail` pass merges under `OrderPrecise::On`.
    let mut info = crate::queue::init_render_pass_info();
    // SAFETY: `r0` and `r1` are valid `RenderEncoderData` nodes in `sub`.
    unsafe { plan.plan_merge(&raw mut r0, 0, &[&sub], &mut info, false, false) };
    assert_eq!(plan.merged, vec![&raw mut r1.base]);

    // 2. `r0.uav_writes == true`: `pre_tail` merge is refused cleanly.
    r0.uav_writes = true;
    let mut info2 = crate::queue::init_render_pass_info();
    // SAFETY: `r0` and `r1` are valid `RenderEncoderData` nodes in `sub`.
    unsafe { plan.plan_merge(&raw mut r0, 0, &[&sub], &mut info2, false, false) };
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn merge_plan_simultaneous_transition_allows_disjoint_render_and_compute_and_blocks_target() {
    use winemetal_wire::{MemPtr, WmtcmdBase, WmtcmdComputeNop};

    use crate::encoder::{BarrierEvent, BarrierEventKind, BarrierOpacity, ComputeEncoderData};

    let rt = make_test_view(80);
    let sim_tex = make_test_view(80);
    let sim_key = sim_tex.descriptor_ptr();

    // 1. Disjoint `SimultaneousTransition` between Render0 and Render1 merges across barrier.
    let mut r0 = List::empty_render_pass();
    init_color_pass(&mut r0, &rt, WMT_LOAD_ACTION_CLEAR, WMT_STORE_ACTION_STORE);
    r0.base.writes_unknown = false;
    r0.base.barriers_last = 0;

    let mut r1 = List::empty_render_pass();
    init_color_pass(&mut r1, &rt, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_STORE);
    r1.base.writes_unknown = false;
    r1.base.barriers_last = 1;
    r0.base.next = &raw mut r1.base;

    let mut sub = Submission {
        entry: &raw mut r0.base,
        encoder_count: 2,
        barrier_count: 1,
        ..Submission::default()
    };
    sub.barrier_opaque.push((1, BarrierOpacity::Simultaneous));
    sub.barrier_names.push((1, sim_key));
    sub.barrier_transitions.push((
        1,
        sim_key,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    ));
    sub.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::SimultaneousTransition {
            key: sim_key,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: 0,
    });

    let mut plan = MergePlan::new(true, true, true);
    let mut info = crate::queue::init_render_pass_info();
    // SAFETY: `r0` and `r1` are valid `RenderEncoderData` nodes in `sub`.
    unsafe { plan.plan_merge(&raw mut r0, 0, &[&sub], &mut info, false, false) };
    assert_eq!(plan.merged, vec![&raw mut r1.base]);

    // 2. Binding `sim_tex` in `base` or `next` blocks `crossable` on that `SimultaneousTransition`.
    let mut r1_bound = List::empty_render_pass();
    init_color_pass(
        &mut r1_bound,
        &sim_tex,
        WMT_LOAD_ACTION_LOAD,
        WMT_STORE_ACTION_STORE,
    );
    r1_bound.base.writes_unknown = false;
    r1_bound.base.barriers_last = 1;
    let mut r0_bound = List::empty_render_pass();
    init_color_pass(
        &mut r0_bound,
        &sim_tex,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    r0_bound.base.writes_unknown = false;
    r0_bound.base.next = &raw mut r1_bound.base;
    let sub_bound = Submission {
        entry: &raw mut r0_bound.base,
        encoder_count: 2,
        barrier_count: 1,
        barrier_opaque: sub.barrier_opaque.clone(),
        barrier_names: sub.barrier_names.clone(),
        barrier_transitions: sub.barrier_transitions.clone(),
        barrier_events: sub.barrier_events.clone(),
        ..Submission::default()
    };
    let mut info_bound = crate::queue::init_render_pass_info();
    // SAFETY: `r0_bound` and `r1_bound` are valid `RenderEncoderData` nodes in `sub_bound`.
    unsafe {
        plan.plan_merge(
            &raw mut r0_bound,
            0,
            &[&sub_bound],
            &mut info_bound,
            false,
            false,
        );
    }
    assert_eq!(plan.merged.len(), 0);

    // 3. `compute_crossings_ok`: `SimultaneousTransition` allows compute merge with barrier step.
    let mut c_cmd = WmtcmdComputeNop {
        r#type: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut comp0 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 0),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp0.base.writes_unknown = false;
    comp0.base.writes[0] = rt.descriptor_ptr();
    comp0.base.write_count = 1;
    let mut comp1 = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp1.base.writes_unknown = false;
    comp1.base.writes[0] = sim_key;
    comp1.base.write_count = 1;
    comp1.base.barriers_last = 1;
    comp0.base.next = &raw mut comp1.base;
    let c_sub = Submission {
        entry: &raw mut comp0.base,
        encoder_count: 2,
        barrier_count: 1,
        barrier_opaque: sub.barrier_opaque,
        barrier_names: sub.barrier_names,
        barrier_transitions: sub.barrier_transitions,
        barrier_events: sub.barrier_events,
        ..Submission::default()
    };
    // SAFETY: encoders and submission are valid for `plan_compute_merge`.
    unsafe { plan.plan_compute_merge(&raw mut comp0, 0, &[&c_sub], true) };
    assert_eq!(plan.merged, vec![&raw mut comp1.base]);
    assert_eq!(plan.merge_step_barriers, vec![0]);
}

#[test]
fn superset_merge_allows_wide_gbuffer_4_to_5_and_5_to_4_and_unblocks_uav_state() {
    use crate::encoder::{BarrierEvent, BarrierEventKind, BarrierOpacity};

    let rt0 = make_test_view(70);
    let rt1 = make_test_view(71);
    let rt2 = make_test_view(80);
    let rt3 = make_test_view(87);
    let rt4 = make_test_view(115);
    let uav_key = core::ptr::without_provenance::<c_void>(0xABCD_1234);

    let make_mrt = |count: usize, load: u32| {
        let rts = [&rt0, &rt1, &rt2, &rt3, &rt4];
        let mut p = List::empty_render_pass();
        p.render_target_count = u8::try_from(count).expect("<= 8");
        p.base.writes_unknown = false;
        for (i, rt) in rts[..count].iter().enumerate() {
            p.colors[i].attachment = Some((*rt).clone());
            p.colors[i].load_action = load;
            p.colors[i].store_action = WMT_STORE_ACTION_STORE;
        }
        p
    };
    let make_info_mrt = |p: &RenderEncoderData| {
        let mut info = empty_render_pass_info();
        for (i, c) in p.colors.iter().enumerate() {
            if let Some(att) = &c.attachment {
                info.colors[i].texture = att.texture();
                info.colors[i].load_action = c.load_action;
                info.colors[i].store_action = c.store_action;
            }
        }
        info
    };

    let mut plan = MergePlan::new(true, true, true).with_superset(true);

    // 1. 4-RTV -> 5-RTV across an unrelated `UavState` transition merges.
    let mut p4 = make_mrt(4, WMT_LOAD_ACTION_CLEAR);
    p4.base.barriers_last = 0;
    let mut p5 = make_mrt(5, WMT_LOAD_ACTION_LOAD);
    p5.colors[4].load_action = WMT_LOAD_ACTION_CLEAR;
    p5.base.barriers_last = 1;
    p4.base.next = &raw mut p5.base;
    let mut sub45 = Submission {
        entry: &raw mut p4.base,
        encoder_count: 2,
        barrier_count: 1,
        ..Submission::default()
    };
    sub45.barrier_opaque.push((1, BarrierOpacity::UavState));
    sub45.barrier_names.push((1, uav_key));
    sub45.barrier_transitions.push((
        1,
        uav_key,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    ));
    sub45.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: uav_key,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: false,
        },
        compute_scope: WMT_BARRIER_SCOPE_BUFFERS,
    });
    let mut info45 = make_info_mrt(&p4);
    // SAFETY: `p4` and `p5` are valid nodes in `sub45`.
    unsafe { plan.plan_merge(&raw mut p4, 0, &[&sub45], &mut info45, false, false) };
    assert_eq!(plan.merged, vec![&raw mut p5.base]);

    // 2. 5-RTV -> 4-RTV across an unrelated `UavState` transition also merges.
    let mut q5 = make_mrt(5, WMT_LOAD_ACTION_CLEAR);
    let mut q4 = make_mrt(4, WMT_LOAD_ACTION_LOAD);
    q4.base.barriers_last = 1;
    q5.base.next = &raw mut q4.base;
    let sub54 = Submission {
        entry: &raw mut q5.base,
        encoder_count: 2,
        barrier_count: 1,
        barrier_opaque: sub45.barrier_opaque,
        barrier_names: sub45.barrier_names,
        barrier_transitions: sub45.barrier_transitions,
        barrier_events: sub45.barrier_events,
        ..Submission::default()
    };
    let mut info54 = make_info_mrt(&q5);
    // SAFETY: `q5` and `q4` are valid nodes in `sub54`.
    unsafe { plan.plan_merge(&raw mut q5, 0, &[&sub54], &mut info54, false, false) };
    assert_eq!(plan.merged, vec![&raw mut q4.base]);

    // 3. 1-RTV -> 4-RTV and 4-RTV -> 1-RTV remain rejected (`min < 3`).
    let mut p1 = make_mrt(1, WMT_LOAD_ACTION_CLEAR);
    let mut p4_add = make_mrt(4, WMT_LOAD_ACTION_LOAD);
    p4_add.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
    p4_add.colors[2].load_action = WMT_LOAD_ACTION_CLEAR;
    p4_add.colors[3].load_action = WMT_LOAD_ACTION_CLEAR;
    p1.base.next = &raw mut p4_add.base;
    let sub14 = Submission {
        entry: &raw mut p1.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info14 = make_info_mrt(&p1);
    // SAFETY: `p1` and `p4_add` are valid nodes in `sub14`.
    unsafe { plan.plan_merge(&raw mut p1, 0, &[&sub14], &mut info14, false, false) };
    assert_eq!(plan.merged.len(), 0);

    let mut p4_base = make_mrt(4, WMT_LOAD_ACTION_CLEAR);
    let mut p1_omit = make_mrt(1, WMT_LOAD_ACTION_LOAD);
    p4_base.base.next = &raw mut p1_omit.base;
    let sub41 = Submission {
        entry: &raw mut p4_base.base,
        encoder_count: 2,
        ..Submission::default()
    };
    let mut info41 = make_info_mrt(&p4_base);
    // SAFETY: `p4_base` and `p1_omit` are valid nodes in `sub41`.
    unsafe { plan.plan_merge(&raw mut p4_base, 0, &[&sub41], &mut info41, false, false) };
    assert_eq!(plan.merged.len(), 0);
}

#[test]
fn apply_intra_batch_store_elision_elides_non_uav_non_sim_across_compute_and_preserves_uav_or_sim()
{
    use winemetal_sys::wire::WMT_TEXTURE_USAGE_SHADER_WRITE;

    use super::apply_execute_discards;
    use crate::encoder::ComputeEncoderData;

    let make_uav_view = |pixel_format: u32| {
        let info = WMTTextureInfo {
            pixel_format,
            width: 64,
            height: 64,
            depth: 1,
            array_length: 1,
            bits: (WMT_TEXTURE_TYPE2D & 0xff)
                | (1 << 8)
                | (1 << 16)
                | (WMT_TEXTURE_USAGE_SHADER_WRITE << 24),
            options: 0,
            flags: 0,
            mach_port: 0,
            gpu_resource_id: 0,
        };
        // SAFETY: `crate::tests` stubs retain/release for test `Obj` handles.
        let obj = unsafe { Obj::adopt(1) }.expect("non-zero fake handle");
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
        TextureViewRef {
            descriptor: tex,
            allocation,
            key,
            texture: u64::from(pixel_format),
            gpu_resource_id: u64::from(pixel_format),
        }
    };
    let make_clear = |pos: u32, att: &TextureViewRef, dsv: u32| {
        let mut c = ClearEncoderData {
            base: EncoderData::new(EncoderType::Clear, u64::from(pos)),
            color: WMTClearColor {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
            depth_stencil: (1.0, 0),
            attachment: Some(att.clone()),
            clear_dsv: dsv,
            array_length: 1,
            width: 64,
            height: 64,
            depth_plane: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        };
        c.base.position = pos;
        c
    };

    let rt_ro = make_test_view(80);
    let rt_sim = make_test_view(80);
    let rt_uav = make_uav_view(80);
    let dsv_ro = make_test_view(260);

    let mut pass = List::empty_render_pass();
    init_color_pass(
        &mut pass,
        &rt_ro,
        WMT_LOAD_ACTION_CLEAR,
        WMT_STORE_ACTION_STORE,
    );
    pass.colors[1].attachment = Some(rt_sim.clone());
    pass.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
    pass.colors[1].store_action = WMT_STORE_ACTION_STORE;
    pass.colors[2].attachment = Some(rt_uav.clone());
    pass.colors[2].load_action = WMT_LOAD_ACTION_CLEAR;
    pass.colors[2].store_action = WMT_STORE_ACTION_STORE;
    pass.simultaneous_color_mask = 1_u8 << 1;
    pass.depth.attachment = Some(dsv_ro.clone());
    pass.depth.load_action = WMT_LOAD_ACTION_CLEAR;
    pass.depth.store_action = WMT_STORE_ACTION_STORE;
    pass.base.position = 0;

    let mut comp = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: `WmtcmdComputeNop` is POD wire struct valid when zeroed.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: ptr::null_mut(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp.base.position = 1;

    let mut c_ro = make_clear(2, &rt_ro, 0);
    let mut c_sim = make_clear(3, &rt_sim, 0);
    let mut c_uav = make_clear(4, &rt_uav, 0);
    let mut c_dsv = make_clear(5, &dsv_ro, 1);

    pass.base.next = (&raw mut comp.base).cast();
    comp.base.next = (&raw mut c_ro.base).cast();
    c_ro.base.next = (&raw mut c_sim.base).cast();
    c_sim.base.next = (&raw mut c_uav.base).cast();
    c_uav.base.next = (&raw mut c_dsv.base).cast();

    let sub = Submission {
        entry: (&raw mut pass.base).cast(),
        encoder_count: 6,
        ..Submission::default()
    };
    apply_execute_discards(&[&sub]);
    assert_eq!(pass.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass.depth.store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass.colors[1].store_action, WMT_STORE_ACTION_STORE);
    assert_eq!(pass.colors[2].store_action, WMT_STORE_ACTION_STORE);
}

#[test]
fn plan_compute_merge_clamps_scope_to_buffer_writes_and_skips_read_only_cross_list_barriers() {
    use winemetal_sys::wire::{MemPtr, WMT_COMPUTE_COMMAND_NOP, WmtcmdBase, WmtcmdComputeNop};

    use crate::encoder::{BarrierEvent, BarrierEventKind, ComputeEncoderData};

    let buf_a = core::ptr::without_provenance::<c_void>(0xA101);
    let buf_b = core::ptr::without_provenance::<c_void>(0xA102);
    let tex_x = core::ptr::without_provenance::<c_void>(0xA103);

    let mut c_cmd1 = WmtcmdComputeNop {
        r#type: WMT_COMPUTE_COMMAND_NOP,
        reserved: [0; 3],
        next: MemPtr::NULL,
    };
    let mut c_cmd2 = c_cmd1;

    // 1. Buffer-only compute pass followed by a crossing with mixed buffer+texture scope
    //    clamps `merge_step_barriers` to `WMT_BARRIER_SCOPE_BUFFERS`.
    let mut comp_buf = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 1),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd1).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp_buf.base.clear_known_writes();
    comp_buf.base.writes[0] = buf_a;
    comp_buf.base.write_count = 1;
    comp_buf.base.write_scope = WMT_BARRIER_SCOPE_BUFFERS;

    let mut comp_next = ComputeEncoderData {
        base: EncoderData::new(EncoderType::Compute, 2),
        // SAFETY: POD wire struct.
        cmd_head: unsafe { core::mem::zeroed() },
        cmd_tail: (&raw mut c_cmd2).cast::<WmtcmdBase>(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    comp_next.base.clear_known_writes();
    comp_next.base.writes[0] = buf_b;
    comp_next.base.write_count = 1;
    comp_next.base.write_scope = WMT_BARRIER_SCOPE_BUFFERS;
    comp_next.base.barriers_last = 1;
    comp_buf.base.next = &raw mut comp_next.base;

    let mut sub_mixed = Submission {
        entry: &raw mut comp_buf.base,
        encoder_count: 2,
        barrier_count: 1,
        ..Submission::default()
    };
    sub_mixed.barrier_events.push(BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Uav {
            key: buf_a,
            simultaneous: false,
        },
        compute_scope: WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
    });

    let mut plan = MergePlan::new(true, true, true);
    // SAFETY: encoders and submission are valid for `plan_compute_merge`.
    unsafe { plan.plan_compute_merge(&raw mut comp_buf, 0, &[&sub_mixed], true) };
    assert_eq!(plan.merged, vec![&raw mut comp_next.base]);
    assert_eq!(plan.merge_step_barriers, vec![WMT_BARRIER_SCOPE_BUFFERS]);

    // Texture-only crossing after a buffer-only writer clamps to `0`.
    sub_mixed.barrier_events[0] = BarrierEvent {
        barrier_id: 1,
        kind: BarrierEventKind::Transition {
            key: tex_x,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        },
        compute_scope: WMT_BARRIER_SCOPE_TEXTURES,
    };
    // SAFETY: encoders and submission are valid for `plan_compute_merge`.
    unsafe { plan.plan_compute_merge(&raw mut comp_buf, 0, &[&sub_mixed], true) };
    assert_eq!(plan.merged, vec![&raw mut comp_next.base]);
    assert_eq!(plan.merge_step_barriers, vec![0]);

    // 2. Read-only cross-list compute merge (`write_scope == 0`, `write_count == 0`,
    //    `!writes_unknown`) emits `step_scope == 0`.
    comp_buf.base.next = ptr::null_mut();
    comp_buf.base.clear_known_writes();
    comp_next.base.barriers_last = 0;
    let sub_ro0 = Submission {
        entry: &raw mut comp_buf.base,
        encoder_count: 1,
        ..Submission::default()
    };
    let sub_ro1 = Submission {
        entry: &raw mut comp_next.base,
        encoder_count: 1,
        ..Submission::default()
    };
    // SAFETY: encoders and submissions are valid for `plan_compute_merge`.
    unsafe { plan.plan_compute_merge(&raw mut comp_buf, 0, &[&sub_ro0, &sub_ro1], true) };
    assert_eq!(plan.merged, vec![&raw mut comp_next.base]);
    assert_eq!(plan.merge_step_barriers, vec![0]);
}
