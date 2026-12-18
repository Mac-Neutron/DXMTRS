use core::{mem::ManuallyDrop, ptr};
use std::sync::Arc;

use dxmt_core::resource::{Buffer, Texture, TextureAllocationFlags};
use dxmt_util::{com::ComObject, private_data::PrivateData};
use winemetal_sys::{
    Obj,
    wire::{WMT_TEXTURE_TYPE2D, WMTTextureInfo},
};

use super::*;
use crate::{
    abi::{
        barrier::{
            BarrierGroup, BarrierGroupBarriers, BarrierSubresourceRange,
            D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_RENDER_TARGET,
            D3D12_BARRIER_LAYOUT_COMMON, D3D12_BARRIER_LAYOUT_RENDER_TARGET,
            D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_NONE, D3D12_BARRIER_TYPE_GLOBAL,
            D3D12_BARRIER_TYPE_TEXTURE, D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
            D3D12_RESOURCE_BARRIER_FLAG_END_ONLY, D3D12_RESOURCE_BARRIER_FLAG_NONE,
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS, GlobalBarrier, ResourceAliasingBarrier,
            ResourceBarrier, ResourceBarrierBody, ResourceTransitionBarrier, ResourceUavBarrier,
            TextureBarrier,
        },
        pipeline::SampleDesc,
        resource::{
            D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            HeapProperties, ResourceDesc,
        },
        vtbl::ID3D12Resource2Vtbl,
    },
    encoder::BarrierOpacity,
    list::{DiscardedSubresource, List},
    resource::Resource,
};

fn test_device() -> Obj {
    // SAFETY: `tests.rs` provides fake `NSObject_retain` and `NSObject_release` for test binaries.
    unsafe { Obj::adopt(1) }.expect("nonzero fake handle")
}

fn dummy_resource() -> Box<Resource> {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12Resource2Vtbl` and consists of non-null function
    // pointers; tests never dispatch through `Resource::vtbl`.
    let vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    Box::new(Resource {
        vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: None,
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            alignment: 0,
            width: 64,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_desc: SampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 1,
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

fn backed_resource(dev: &Obj, flags: u32) -> Box<Resource> {
    let mut res = dummy_resource();
    res.desc.flags = flags;
    res.buffer = Some(Arc::new(Buffer::new(64, dev)));
    res
}

fn transition_barrier(
    flags: u32,
    resource: *mut c_void,
    state_before: u32,
    state_after: u32,
) -> ResourceBarrier {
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

#[test]
fn barrier_classification_as_cpp() {
    let dev = test_device();
    let mut res_a = backed_resource(&dev, 0);
    let mut res_b = backed_resource(&dev, 0);
    let mut res_sim = backed_resource(&dev, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS);
    let mut res_unbacked = dummy_resource();

    let ptr_a = (&raw mut *res_a).cast::<c_void>();
    let ptr_b = (&raw mut *res_b).cast::<c_void>();
    let ptr_sim = (&raw mut *res_sim).cast::<c_void>();
    let ptr_unbacked = (&raw mut *res_unbacked).cast::<c_void>();
    let key_a = Arc::as_ptr(res_a.buffer.as_ref().expect("backed")).cast::<c_void>();
    let key_b = Arc::as_ptr(res_b.buffer.as_ref().expect("backed")).cast::<c_void>();

    // 1. BEGIN_ONLY skips opacity/join classification, still increments call count and names resource.
    let mut list = List::new_closed(ptr::null_mut());
    let b_begin = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
        ptr_a,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_begin` are valid for the call.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_begin).cast()) };
    assert_eq!(list.submission.barrier_opaque.len(), 0);
    assert_eq!(list.submission.barrier_names, vec![(1, key_a)]);
    assert_eq!(list.submission.barrier_count, 1);

    // 2. Under default `BARRIER_PRECISE=1`, `END_ONLY` lowers like an ordinary transition without
    //    `SplitEnd` opacity, emitting a `Transition` event for a non-simultaneous resource.
    let b_end = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
        ptr_a,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_end` are valid for the call.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_end).cast()) };
    assert_eq!(
        list.submission.barrier_opaque,
        [] as [(u32, BarrierOpacity); 0]
    );
    assert_eq!(list.submission.barrier_events.len(), 1);
    assert_eq!(
        list.submission.barrier_events[0].kind,
        crate::encoder::BarrierEventKind::Transition {
            key: key_a,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: false,
        }
    );
    assert_eq!(list.submission.barrier_count, 2);

    // 3. UAV barrier records UavBarrier and resource key in barrier_names.
    let b_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_a }),
        },
    };
    // SAFETY: `list` and `b_uav` are valid for the call.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_uav).cast()) };
    assert_eq!(
        list.submission.barrier_opaque[0],
        (3, BarrierOpacity::UavBarrier)
    );
    assert_eq!(list.submission.barrier_names[2], (3, key_a));
    assert_eq!(list.submission.barrier_count, 3);

    // 4. Aliasing with resource_after records Aliasing; without resource_after records Unknown.
    let b_alias_some = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            aliasing: ManuallyDrop::new(ResourceAliasingBarrier {
                resource_before: ptr_b,
                resource_after: ptr_a,
            }),
        },
    };
    let b_alias_null = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            aliasing: ManuallyDrop::new(ResourceAliasingBarrier {
                resource_before: ptr_a,
                resource_after: ptr::null_mut(),
            }),
        },
    };
    // SAFETY: `list` and `b_alias_some` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_alias_some).cast()) };
    // SAFETY: `list` and `b_alias_null` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_alias_null).cast()) };
    assert_eq!(
        list.submission.barrier_opaque[1],
        (4, BarrierOpacity::Aliasing)
    );
    assert_eq!(
        list.submission.barrier_opaque[2],
        (5, BarrierOpacity::Unknown)
    );

    // 5. Transitions: each call records its single strongest opacity (`Common` > `Simultaneous` > `Unknown` > `UavState`).
    let transitions = [
        transition_barrier(
            D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ptr_unbacked,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        transition_barrier(
            D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ptr_sim,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        transition_barrier(
            D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ptr_b,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        ),
        transition_barrier(
            D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ptr_b,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        ),
        transition_barrier(
            D3D12_RESOURCE_BARRIER_FLAG_NONE,
            ptr_b,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ),
    ];
    for t in &transitions {
        // SAFETY: `list` and `t` are valid.
        unsafe {
            resource_barrier((&raw mut *list).cast(), 1, ptr::from_ref(t).cast());
        }
    }
    assert_eq!(
        &list.submission.barrier_opaque[3..],
        &[
            (6, BarrierOpacity::Unknown),
            (7, BarrierOpacity::Simultaneous),
            (9, BarrierOpacity::UavState),
        ]
    );
    assert!(list.submission.barrier_transitions.contains(&(
        10,
        key_b,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_DEST
    )));
    assert_eq!(list.submission.barrier_count, 10);

    // 6. Pure write-ends transition (RENDER_TARGET -> PIXEL_SHADER_RESOURCE) on non-simultaneous
    // resource increments barrier count without adding an opaque entry.
    let b_write_ends = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_a,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_write_ends` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_write_ends).cast()) };
    assert_eq!(list.submission.barrier_opaque.len(), 6);
    assert_eq!(list.submission.barrier_count, 11);
}

#[test]
fn barrier_purges_and_clears_discarded_resources() {
    let dev = test_device();
    let info = WMTTextureInfo {
        pixel_format: 70,
        width: 32,
        height: 32,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let tex_a = Arc::new(Texture::new(info, &dev));
    let alloc_a = tex_a.allocate(TextureAllocationFlags::SHARED);
    let _ = tex_a.rename(alloc_a);
    let tex_b = Arc::new(Texture::new(info, &dev));
    let alloc_b = tex_b.allocate(TextureAllocationFlags::SHARED);
    let _ = tex_b.rename(alloc_b);
    let tex_c = Arc::new(Texture::new(info, &dev));
    let alloc_c = tex_c.allocate(TextureAllocationFlags::SHARED);
    let _ = tex_c.rename(alloc_c);

    let key_a = Arc::as_ptr(&tex_a).cast::<c_void>();
    let key_b = Arc::as_ptr(&tex_b).cast::<c_void>();
    let key_c = Arc::as_ptr(&tex_c).cast::<c_void>();

    let mut res_a = dummy_resource();
    res_a.texture = Some(tex_a);
    let mut res_b = dummy_resource();
    res_b.texture = Some(tex_b);
    let mut res_c = dummy_resource();
    res_c.texture = Some(tex_c);
    let ptr_a = (&raw mut *res_a).cast::<c_void>();
    let ptr_b = (&raw mut *res_b).cast::<c_void>();
    let _keep_c = &res_c;

    let mut list = List::new_closed(ptr::null_mut());
    list.discarded_resources = vec![
        DiscardedSubresource {
            tex_ptr: key_a,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
        DiscardedSubresource {
            tex_ptr: key_b,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
    ];

    // Transition on `res_a` purges `key_a` even when `Flags::DISCARD_STORE` is enabled.
    let b_tr_a = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_a,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    // SAFETY: `list` and `b_tr_a` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_tr_a).cast()) };
    assert_eq!(list.discarded_resources.len(), 1);
    assert_eq!(list.discarded_resources[0].tex_ptr, key_b);

    // Keyed UAV barrier on `ptr_b` purges `key_b`.
    let b_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_b }),
        },
    };
    // SAFETY: `list` and `b_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_uav).cast()) };
    assert!(list.discarded_resources.is_empty());

    // Global null UAV barrier (`resource == null`) clears all discarded resources.
    list.discarded_resources = vec![
        DiscardedSubresource {
            tex_ptr: key_a,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
        DiscardedSubresource {
            tex_ptr: key_b,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
    ];
    let b_uav_null = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier {
                resource: ptr::null_mut(),
            }),
        },
    };
    // SAFETY: `list` and `b_uav_null` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_uav_null).cast()) };
    assert!(list.discarded_resources.is_empty());

    // Aliasing barrier purges matching `before_key` / `after_key`, leaving unrelated `key_c`.
    list.discarded_resources = vec![
        DiscardedSubresource {
            tex_ptr: key_a,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
        DiscardedSubresource {
            tex_ptr: key_b,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
        DiscardedSubresource {
            tex_ptr: key_c,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
    ];
    let b_alias = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            aliasing: ManuallyDrop::new(ResourceAliasingBarrier {
                resource_before: ptr_a,
                resource_after: ptr_b,
            }),
        },
    };
    // SAFETY: `list` and `b_alias` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_alias).cast()) };
    assert_eq!(list.discarded_resources.len(), 1);
    assert_eq!(list.discarded_resources[0].tex_ptr, key_c);

    // Null aliasing barrier clears all remaining discard entries (even unrelated `key_c`).
    let b_alias_null = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            aliasing: ManuallyDrop::new(ResourceAliasingBarrier {
                resource_before: ptr_a,
                resource_after: ptr::null_mut(),
            }),
        },
    };
    // SAFETY: `list` and `b_alias_null` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_alias_null).cast()) };
    assert!(list.discarded_resources.is_empty());

    // Enhanced `Barrier` texture barrier purges `key_a` even under `DISCARD_STORE`.
    list.discarded_resources = vec![
        DiscardedSubresource {
            tex_ptr: key_a,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
        DiscardedSubresource {
            tex_ptr: key_b,
            mip: 0,
            slice: 0,
            plane: 0,
            all: true,
            allow_uav: false,
        },
    ];
    let tex_bar = TextureBarrier {
        sync_before: D3D12_BARRIER_SYNC_NONE,
        sync_after: D3D12_BARRIER_SYNC_ALL,
        access_before: D3D12_BARRIER_ACCESS_COMMON,
        access_after: D3D12_BARRIER_ACCESS_RENDER_TARGET,
        layout_before: D3D12_BARRIER_LAYOUT_COMMON,
        layout_after: D3D12_BARRIER_LAYOUT_RENDER_TARGET,
        resource: ptr_a,
        subresources: BarrierSubresourceRange {
            index_or_first_mip_level: 0,
            num_mip_levels: 1,
            first_array_slice: 0,
            num_array_slices: 1,
            first_plane: 0,
            num_planes: 1,
        },
        flags: 0,
    };
    let tex_group = BarrierGroup {
        r#type: D3D12_BARRIER_TYPE_TEXTURE,
        num_barriers: 1,
        barriers: BarrierGroupBarriers {
            texture_barriers: &raw const tex_bar,
        },
    };
    // SAFETY: `list` and `tex_group` are valid.
    unsafe { barrier((&raw mut *list).cast(), 1, (&raw const tex_group).cast()) };
    assert_eq!(list.discarded_resources.len(), 1);
    assert_eq!(list.discarded_resources[0].tex_ptr, key_b);

    // Enhanced `Barrier` global barrier clears all remaining discard entries.
    let global_bar = GlobalBarrier {
        sync_before: D3D12_BARRIER_SYNC_NONE,
        sync_after: D3D12_BARRIER_SYNC_ALL,
        access_before: D3D12_BARRIER_ACCESS_COMMON,
        access_after: D3D12_BARRIER_ACCESS_COMMON,
    };
    let global_group = BarrierGroup {
        r#type: D3D12_BARRIER_TYPE_GLOBAL,
        num_barriers: 1,
        barriers: BarrierGroupBarriers {
            global_barriers: &raw const global_bar,
        },
    };
    // SAFETY: `list` and `global_group` are valid.
    unsafe { barrier((&raw mut *list).cast(), 1, (&raw const global_group).cast()) };
    assert!(list.discarded_resources.is_empty());
}

unsafe fn attach_compute_encoder_for_barrier_test(
    list: &mut List,
) -> *mut crate::allocator::Allocator {
    use winemetal_wire::{MemPtr, WMT_COMPUTE_COMMAND_NOP, WmtcmdBase, WmtcmdComputeNop};

    use crate::{
        allocator::{Allocator, create_command_allocator},
        com::IID_ID3D12_COMMAND_ALLOCATOR,
        encoder::{ComputeEncoderData, EncoderData, EncoderType},
    };

    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut c_void = ptr::null_mut();
    // SAFETY: `iid` and `raw_alloc` are valid stack locals.
    let hr = unsafe {
        create_command_allocator(
            ptr::null_mut(),
            0,
            (&raw const iid).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(hr, crate::com::S_OK);
    let alloc = raw_alloc.cast::<Allocator>();
    // SAFETY: `alloc` is newly created and idle.
    unsafe { (*alloc).start_record().expect("start_record") };
    // SAFETY: `alloc` is valid and recording.
    let compute_ptr = unsafe {
        (*alloc)
            .allocate_cpu_heap(
                size_of::<ComputeEncoderData>(),
                align_of::<ComputeEncoderData>(),
            )
            .cast::<c_void>()
            .cast::<ComputeEncoderData>()
    };
    assert!(!compute_ptr.is_null());
    let mut base = EncoderData::new(EncoderType::Compute, 0);
    // SAFETY: `alloc` is valid.
    base.barriers = unsafe { (*alloc).barrier_calls() };
    base.barriers_last = base.barriers;
    base.writes_unknown = false;
    let init = ComputeEncoderData {
        base,
        cmd_head: WmtcmdComputeNop {
            r#type: WMT_COMPUTE_COMMAND_NOP,
            reserved: [0; 3],
            next: MemPtr::NULL,
        },
        cmd_tail: ptr::null_mut(),
        emitted_barrier_scopes: 0xFF,
        last_barrier_cmd: ptr::null_mut(),
    };
    // SAFETY: `compute_ptr` points to aligned CPU heap storage.
    unsafe { ptr::write(compute_ptr, init) };
    // SAFETY: `compute_ptr` was just initialized.
    let head_ptr = unsafe { &raw mut (*compute_ptr).cmd_head }.cast::<WmtcmdBase>();
    // SAFETY: `compute_ptr` is valid for writes.
    unsafe { (*compute_ptr).cmd_tail = head_ptr };
    // SAFETY: `alloc` is valid for the test's lifetime.
    unsafe { (*alloc).encoder_current = compute_ptr.cast::<EncoderData>() };
    list.allocator = alloc;
    alloc
}

fn collect_compute_memory_barriers(alloc: *mut crate::allocator::Allocator) -> Vec<u8> {
    use winemetal_wire::{
        WMT_COMPUTE_COMMAND_MEMORY_BARRIER, WmtcmdBase, WmtcmdComputeMemoryBarrier,
    };

    // SAFETY: `alloc` is valid for the test's lifetime.
    let current = unsafe { (*alloc).encoder_current };
    assert!(!current.is_null());
    // SAFETY: `current` points to `ComputeEncoderData`.
    let compute = unsafe { &*current.cast::<crate::encoder::ComputeEncoderData>() };
    let mut scopes = Vec::new();
    let mut cur = ptr::with_exposed_provenance::<WmtcmdBase>(
        usize::try_from(compute.cmd_head.next.ptr).unwrap_or(0),
    );
    while !cur.is_null() {
        // SAFETY: `cur` walks valid command nodes in `alloc`'s CPU heap.
        let hdr = unsafe { *cur };
        if hdr.r#type == WMT_COMPUTE_COMMAND_MEMORY_BARRIER {
            // SAFETY: `r#type == MEMORY_BARRIER` identifies `WmtcmdComputeMemoryBarrier`.
            let mb = unsafe { &*cur.cast::<WmtcmdComputeMemoryBarrier>() };
            scopes.push(mb.scope);
        }
        cur =
            ptr::with_exposed_provenance::<WmtcmdBase>(usize::try_from(hdr.next.ptr).unwrap_or(0));
    }
    scopes
}

fn encode_test_compute_dispatch(alloc: *mut crate::allocator::Allocator) {
    use winemetal_wire::{MemPtr, WMT_COMPUTE_COMMAND_DISPATCH, WMTSize, WmtcmdComputeDispatch};

    // SAFETY: `alloc` is valid and has an open `ComputeEncoderData`.
    unsafe {
        crate::list::draw::encode_compute_cmd(
            &mut *alloc,
            WmtcmdComputeDispatch {
                r#type: WMT_COMPUTE_COMMAND_DISPATCH,
                reserved: [0; 3],
                next: MemPtr::NULL,
                size: WMTSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            },
        );
    }
}

#[test]
fn compute_barrier_skipped_on_readonly_transition_and_coalesced_across_enhanced_barriers() {
    use winemetal_wire::{WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES};

    use crate::abi::barrier::{
        BufferBarrier, D3D12_BARRIER_ACCESS_SHADER_RESOURCE, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        D3D12_BARRIER_LAYOUT_SHADER_RESOURCE, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
        D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_TYPE_BUFFER,
    };

    let dev = test_device();
    let mut res = backed_resource(&dev, 0);
    let mut tex = backed_texture_resource(&dev, 0);
    let ptr_res = (&raw mut *res).cast::<c_void>();
    let ptr_tex = (&raw mut *tex).cast::<c_void>();
    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };

    // 1. Compute-relevant read-only to read-only transition does NOT emit a compute memory barrier.
    encode_test_compute_dispatch(alloc);
    let b_ro = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_res,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    // SAFETY: `list` and `b_ro` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_ro).cast()) };
    assert_eq!(collect_compute_memory_barriers(alloc).len(), 0);

    // 2. Enhanced Barrier() with texture sub-barriers before a buffer sub-barrier unions scope to
    //    `BUFFERS | TEXTURES` and batches all 3 legacy sub-barriers into 1 `resource_barrier` call.
    let tex_bars = [
        TextureBarrier {
            sync_before: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            sync_after: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            access_before: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            access_after: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            layout_before: D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            layout_after: D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
            resource: ptr_tex,
            subresources: BarrierSubresourceRange {
                index_or_first_mip_level: 0,
                num_mip_levels: 1,
                first_array_slice: 0,
                num_array_slices: 1,
                first_plane: 0,
                num_planes: 1,
            },
            flags: 0,
        },
        TextureBarrier {
            sync_before: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            sync_after: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            access_before: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            access_after: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            layout_before: D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            layout_after: D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            resource: ptr_tex,
            subresources: BarrierSubresourceRange {
                index_or_first_mip_level: 0,
                num_mip_levels: 1,
                first_array_slice: 0,
                num_array_slices: 1,
                first_plane: 0,
                num_planes: 1,
            },
            flags: 0,
        },
    ];
    let buf_bar = BufferBarrier {
        sync_before: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        sync_after: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        access_before: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        access_after: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
        resource: ptr_res,
        offset: 0,
        size: u64::MAX,
    };
    let groups = [
        BarrierGroup {
            r#type: D3D12_BARRIER_TYPE_TEXTURE,
            num_barriers: 2,
            barriers: BarrierGroupBarriers {
                texture_barriers: tex_bars.as_ptr(),
            },
        },
        BarrierGroup {
            r#type: D3D12_BARRIER_TYPE_BUFFER,
            num_barriers: 1,
            barriers: BarrierGroupBarriers {
                buffer_barriers: &raw const buf_bar,
            },
        },
    ];
    // SAFETY: `list` and `groups` are valid.
    unsafe { barrier((&raw mut *list).cast(), 2, groups.as_ptr().cast()) };
    // SAFETY: `alloc` is valid (`b_ro` = call 1, batched enhanced `barrier` = call 2).
    assert_eq!(unsafe { (*alloc).barrier_calls() }, 2);
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES]
    );

    // 3. Second UAV ResourceBarrier with no intervening dispatch does NOT emit another barrier.
    let b_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_res }),
        },
    };
    // SAFETY: `list` and `b_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_uav).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES]
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is valid and owned by this test.
    unsafe { (*alloc).invalidate_current_pass() };
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` is owned by this test with refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

fn backed_texture_resource(dev: &Obj, flags: u32) -> Box<Resource> {
    let mut res = dummy_resource();
    res.desc.dimension = crate::abi::resource::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    res.desc.flags = flags;
    let info = WMTTextureInfo {
        pixel_format: 70,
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
    res.texture = Some(Arc::new(Texture::new(info, dev)));
    res
}

#[test]
fn write_ends_to_common_records_key_dep_without_global_join() {
    let dev = test_device();
    let mut tex = backed_texture_resource(&dev, 0);
    let ptr_tex = (&raw mut *tex).cast::<c_void>();
    let key_tex = Arc::as_ptr(tex.texture.as_ref().expect("tex")).cast::<c_void>();
    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };

    let b = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_tex,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COMMON,
    );
    // SAFETY: `list` and `b` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b).cast()) };

    // SAFETY: `alloc` is valid and owned by this test.
    let joins = unsafe { (*alloc).joins.clone() };
    // SAFETY: `alloc` is valid and owned by this test.
    let transitions = unsafe { (*alloc).transitions.clone() };
    assert_eq!(
        joins.last().copied().unwrap_or(0),
        0,
        "write_ends -> COMMON must not force a global join"
    );
    assert_eq!(transitions, vec![(key_tex, 1)]);

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is valid and owned by this test.
    unsafe { (*alloc).invalidate_current_pass() };
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` is owned by this test with refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn compute_barrier_scopes_buffer_vs_texture_and_skips_rt_to_ps_srv() {
    use winemetal_wire::{WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES};

    let dev = test_device();
    let mut buf = backed_resource(&dev, 0);
    let mut tex = backed_texture_resource(&dev, 0);
    let ptr_buf = (&raw mut *buf).cast::<c_void>();
    let ptr_tex = (&raw mut *tex).cast::<c_void>();
    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };

    // 1. Buffer UAV barrier -> WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES (typed buffer views).
    encode_test_compute_dispatch(alloc);
    let b_buf_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_buf }),
        },
    };
    // SAFETY: `list` and `b_buf_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_buf_uav).cast()) };

    // 2. Texture UAV barrier -> WMT_BARRIER_SCOPE_TEXTURES only.
    encode_test_compute_dispatch(alloc);
    let b_tex_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_tex }),
        },
    };
    // SAFETY: `list` and `b_tex_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_tex_uav).cast()) };

    // 3. Pure RENDER_TARGET -> PIXEL_SHADER_RESOURCE emits no compute memory barrier.
    encode_test_compute_dispatch(alloc);
    let b_rt_srv = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_tex,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_rt_srv` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_rt_srv).cast()) };

    // 4. Buffer UAV -> PIXEL_SHADER_RESOURCE write-exit transition emits BUFFERS | TEXTURES.
    encode_test_compute_dispatch(alloc);
    let b_buf_write = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_buf,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_buf_write` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_buf_write).cast()) };

    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![
            WMT_BARRIER_SCOPE_BUFFERS,
            WMT_BARRIER_SCOPE_TEXTURES,
            WMT_BARRIER_SCOPE_BUFFERS,
        ]
    );

    // 5. Creating a texel buffer view enables WMT_BARRIER_SCOPE_TEXTURES on subsequent buffer writes.
    let buf_ref = buf.buffer.as_ref().expect("backed buffer");
    buf_ref.mark_texel_view();
    encode_test_compute_dispatch(alloc);
    // SAFETY: `list` and `b_buf_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_buf_uav).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc).last().copied(),
        Some(WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES)
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is valid and owned by this test.
    unsafe { (*alloc).invalidate_current_pass() };
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` is owned by this test with refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn barrier_events_emit_opaque_for_end_only_simultaneous_null_and_track_all_subresources() {
    use crate::{abi::barrier::D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, encoder::BarrierEventKind};

    let dev = test_device();
    let mut res_normal = backed_resource(&dev, 0);
    let mut res_sim = backed_resource(&dev, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS);
    let mut res_unbacked = dummy_resource();

    let ptr_normal = (&raw mut *res_normal).cast::<c_void>();
    let ptr_sim = (&raw mut *res_sim).cast::<c_void>();
    let ptr_unbacked = (&raw mut *res_unbacked).cast::<c_void>();
    let key_normal = Arc::as_ptr(res_normal.buffer.as_ref().expect("backed")).cast::<c_void>();
    let key_sim = Arc::as_ptr(res_sim.buffer.as_ref().expect("backed")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());

    let b_end_only = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
        ptr_normal,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let b_sim = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_sim,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let b_null = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_unbacked,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let b_sub0 = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_normal,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    let b_all = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource: ptr_normal,
                subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                state_before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                state_after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            }),
        },
    };
    let bars = [b_end_only, b_sim, b_null, b_sub0, b_all];
    // SAFETY: `list` and `bars` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 5, bars.as_ptr().cast()) };

    assert_eq!(list.submission.barrier_events.len(), 5);
    assert!(
        !list
            .submission
            .barrier_opaque
            .iter()
            .any(|&(_, o)| o == BarrierOpacity::SplitEnd)
    );
    assert_eq!(
        list.submission.barrier_events[0].kind,
        BarrierEventKind::Transition {
            key: key_normal,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: false,
        }
    );
    assert_eq!(
        list.submission.barrier_events[1].kind,
        BarrierEventKind::SimultaneousTransition {
            key: key_sim,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: false,
        }
    );
    assert_eq!(
        list.submission.barrier_events[2].kind,
        BarrierEventKind::Opaque {
            opacity: BarrierOpacity::Unknown,
        }
    );
    assert_eq!(
        list.submission.barrier_events[3].kind,
        BarrierEventKind::Transition {
            key: key_normal,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: false,
            is_texture: false,
        }
    );
    assert_eq!(
        list.submission.barrier_events[4].kind,
        BarrierEventKind::Transition {
            key: key_normal,
            before: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: false,
        }
    );
}

#[test]
fn intra_compute_barrier_skips_non_compute_write_transitions_unless_written_in_open_encoder() {
    use winemetal_wire::WMT_BARRIER_SCOPE_TEXTURES;

    use crate::abi::barrier::{
        D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    };

    let dev = test_device();
    let mut tex_rt = backed_texture_resource(&dev, 0);
    let mut tex_copy = backed_texture_resource(&dev, 0);
    let mut tex_uav = backed_texture_resource(&dev, 0);
    let ptr_rt = (&raw mut *tex_rt).cast::<c_void>();
    let ptr_copy = (&raw mut *tex_copy).cast::<c_void>();
    let ptr_uav = (&raw mut *tex_uav).cast::<c_void>();
    let key_copy = Arc::as_ptr(tex_copy.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };

    // 1. RENDER_TARGET -> NON_PIXEL_SHADER_RESOURCE and DEPTH_WRITE -> NON_PIXEL_SHADER_RESOURCE
    //    and COPY_DEST -> NON_PIXEL_SHADER_RESOURCE (when NOT written by the open compute encoder)
    //    must NOT emit an intra-compute memory barrier.
    encode_test_compute_dispatch(alloc);
    let b_rt = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_rt,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    let b_dsv = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_rt,
        D3D12_RESOURCE_STATE_DEPTH_WRITE,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    let b_copy = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_copy,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_rt` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_rt).cast()) };
    // SAFETY: `list` and `b_dsv` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_dsv).cast()) };
    // SAFETY: `list` and `b_copy` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_copy).cast()) };
    assert!(
        collect_compute_memory_barriers(alloc).is_empty(),
        "prior non-compute writes must not emit mid-compute memory barriers"
    );

    // 2. If the open compute encoder wrote `key_copy`, COPY_DEST -> NON_PIXEL_SHADER_RESOURCE emits it.
    // SAFETY: `alloc` is valid and has an open `ComputeEncoderData`.
    unsafe { (*alloc).writes(key_copy) };
    // SAFETY: `list` and `b_copy` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_copy).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_TEXTURES]
    );

    // 3. UNORDERED_ACCESS -> NON_PIXEL_SHADER_RESOURCE always emits an intra-compute barrier.
    encode_test_compute_dispatch(alloc);
    let b_uav = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_uav,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_uav` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_uav).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_TEXTURES, WMT_BARRIER_SCOPE_TEXTURES]
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is valid and owned by this test.
    unsafe { (*alloc).invalidate_current_pass() };
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` is owned by this test with refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn read_only_transition_records_submission_barriers_and_clears_discarded_render() {
    use crate::abi::barrier::D3D12_RESOURCE_STATE_DEPTH_READ;

    let dev = test_device();
    let mut tex = backed_texture_resource(&dev, 0);
    let ptr_tex = (&raw mut *tex).cast::<c_void>();
    let key_tex = Arc::as_ptr(tex.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };
    // Close active encoder so `last_discardable_render` can be seeded.
    // SAFETY: `alloc` is valid.
    unsafe { (*alloc).invalidate_current_pass() };
    let mut fake_render = List::empty_render_pass();
    // SAFETY: `alloc` is valid and `fake_render` outlives the barrier call.
    unsafe { (*alloc).last_discardable_render = (&raw mut fake_render).cast() };
    list.discarded_resources.push(DiscardedSubresource {
        tex_ptr: key_tex,
        mip: 0,
        slice: 0,
        plane: 0,
        all: true,
        allow_uav: false,
    });

    // READ -> READ transitions must still record barrier_names / transitions / events so
    // `apply_intra_batch_store_elision` observes every read barrier, and must clear
    // `last_discardable_render` and purge `list.discarded_resources`.
    let b_ro = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_tex,
        D3D12_RESOURCE_STATE_DEPTH_READ | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and `b_ro` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_ro).cast()) };
    assert_eq!(list.submission.barrier_names.len(), 1);
    assert_eq!(list.submission.barrier_transitions.len(), 1);
    assert_eq!(list.submission.barrier_events.len(), 1);
    assert_eq!(list.discarded_resources.len(), 0);
    // SAFETY: `alloc` is valid.
    let last_discardable = unsafe { (*alloc).last_discardable_render };
    assert!(last_discardable.is_null());

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` has refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn split_end_only_rt_and_uav_to_pixel_srv_avoid_split_end_and_join() {
    use crate::encoder::BarrierEventKind;

    let dev = test_device();
    let mut tex_rt = backed_texture_resource(&dev, 0);
    let mut tex_uav = backed_texture_resource(&dev, 0);
    let ptr_rt = (&raw mut *tex_rt).cast::<c_void>();
    let ptr_uav = (&raw mut *tex_uav).cast::<c_void>();
    let key_rt = Arc::as_ptr(tex_rt.texture.as_ref().expect("tex")).cast::<c_void>();
    let key_uav = Arc::as_ptr(tex_uav.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };
    // SAFETY: `alloc` is valid.
    unsafe { (*alloc).invalidate_current_pass() };

    // 1. Split BEGIN_ONLY + END_ONLY for `RENDER_TARGET -> PIXEL_SHADER_RESOURCE`:
    //    no `barrier_opaque` entry (`SplitEnd` avoided) and `Transition` event emitted.
    let rt_begin = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
        ptr_rt,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let rt_end = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
        ptr_rt,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const rt_begin).cast()) };
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const rt_end).cast()) };
    assert_eq!(
        list.submission.barrier_opaque,
        [] as [(u32, BarrierOpacity); 0]
    );
    assert_eq!(list.submission.barrier_events.len(), 1);
    assert_eq!(
        list.submission.barrier_events[0].kind,
        BarrierEventKind::Transition {
            key: key_rt,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: true,
        }
    );

    // 2. Split BEGIN_ONLY + END_ONLY for `UNORDERED_ACCESS -> PIXEL_SHADER_RESOURCE`:
    //    emits `BarrierOpacity::UavState` (< `ALWAYS`, never `SplitEnd`) and `Transition` event.
    let uav_begin = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
        ptr_uav,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let uav_end = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
        ptr_uav,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const uav_begin).cast()) };
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const uav_end).cast()) };
    assert_eq!(
        list.submission.barrier_opaque,
        vec![(4, BarrierOpacity::UavState)]
    );
    assert_eq!(list.submission.barrier_events.len(), 2);
    assert_eq!(
        list.submission.barrier_events[1].kind,
        BarrierEventKind::Transition {
            key: key_uav,
            before: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: true,
        }
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` has refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn split_end_only_simultaneous_resource_emits_simultaneous_opacity_and_event() {
    use crate::encoder::BarrierEventKind;

    let dev = test_device();
    let mut tex_sim = backed_texture_resource(&dev, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS);
    let ptr_sim = (&raw mut *tex_sim).cast::<c_void>();
    let key_sim = Arc::as_ptr(tex_sim.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    let b_begin = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_BEGIN_ONLY,
        ptr_sim,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    let b_end = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_END_ONLY,
        ptr_sim,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_begin).cast()) };
    // SAFETY: `list` and barriers are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_end).cast()) };

    assert_eq!(
        list.submission.barrier_opaque,
        vec![(2, BarrierOpacity::Simultaneous)]
    );
    assert_eq!(list.submission.barrier_events.len(), 1);
    assert_eq!(
        list.submission.barrier_events[0].kind,
        BarrierEventKind::SimultaneousTransition {
            key: key_sim,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: false,
            is_texture: true,
        }
    );
}

#[test]
fn leading_uav_to_srv_transition_sets_boundary_hazard_only_for_textures() {
    let dev = test_device();
    let mut buf = backed_resource(&dev, 0);
    let mut tex = backed_texture_resource(&dev, 0);

    let mut buf_list = List::new_closed(ptr::null_mut());
    let b_buf = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        (&raw mut *buf).cast::<c_void>(),
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `buf_list` and `b_buf` are valid.
    unsafe { resource_barrier((&raw mut *buf_list).cast(), 1, (&raw const b_buf).cast()) };
    assert!(!buf_list.submission.had_boundary_hazard_barrier);
    assert_eq!(buf_list.submission.leading_hazard_before_first_pass, None);

    let mut tex_list = List::new_closed(ptr::null_mut());
    let b_tex = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        (&raw mut *tex).cast::<c_void>(),
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    );
    // SAFETY: `tex_list` and `b_tex` are valid.
    unsafe { resource_barrier((&raw mut *tex_list).cast(), 1, (&raw const b_tex).cast()) };
    assert!(tex_list.submission.had_boundary_hazard_barrier);
    assert_eq!(
        tex_list.submission.leading_hazard_before_first_pass,
        Some(1)
    );
}

#[test]
fn uav_barrier_preserves_discardable_render_for_buffers_and_clears_for_textures_and_null() {
    let dev = test_device();
    let mut buf = backed_resource(&dev, 0);
    let mut tex = backed_texture_resource(&dev, 0);
    let key_buf = Arc::as_ptr(buf.buffer.as_ref().expect("buf")).cast::<c_void>();
    let key_tex = Arc::as_ptr(tex.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };
    // SAFETY: `alloc` is valid.
    unsafe { (*alloc).invalidate_current_pass() };

    let mut fake_render = List::empty_render_pass();
    let fake_ptr = (&raw mut fake_render).cast::<crate::encoder::RenderEncoderData>();
    // SAFETY: `alloc` is valid and `fake_render` outlives the barrier calls.
    unsafe { (*alloc).last_discardable_render = fake_ptr };

    let uav_for = |resource: *mut c_void| ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource }),
        },
    };

    // 1. Buffer UAV barrier preserves `last_discardable_render` and records non-simultaneous event.
    let b_buf = uav_for((&raw mut *buf).cast::<c_void>());
    // SAFETY: `list` and `b_buf` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_buf).cast()) };
    // SAFETY: `alloc` is valid.
    assert_eq!(unsafe { (*alloc).last_discardable_render }, fake_ptr);
    assert_eq!(
        list.submission.barrier_events[0].kind,
        crate::encoder::BarrierEventKind::Uav {
            key: key_buf,
            simultaneous: false,
        }
    );

    // 2. Texture UAV barrier clears `last_discardable_render`.
    let b_tex = uav_for((&raw mut *tex).cast::<c_void>());
    // SAFETY: `list` and `b_tex` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_tex).cast()) };
    // SAFETY: `alloc` is valid.
    assert!(unsafe { (*alloc).last_discardable_render }.is_null());
    assert_eq!(
        list.submission.barrier_events[1].kind,
        crate::encoder::BarrierEventKind::Uav {
            key: key_tex,
            simultaneous: false,
        }
    );

    // 3. Null UAV barrier clears `last_discardable_render` and marks `simultaneous = true`.
    // SAFETY: `alloc` is valid.
    unsafe { (*alloc).last_discardable_render = fake_ptr };
    let b_null = uav_for(ptr::null_mut());
    // SAFETY: `list` and `b_null` are valid.
    unsafe { resource_barrier((&raw mut *list).cast(), 1, (&raw const b_null).cast()) };
    // SAFETY: `alloc` is valid.
    assert!(unsafe { (*alloc).last_discardable_render }.is_null());
    assert_eq!(
        list.submission.barrier_events[2].kind,
        crate::encoder::BarrierEventKind::Uav {
            key: ptr::null(),
            simultaneous: true,
        }
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` has refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn compute_barrier_after_game_dispatch_emits_uav_and_war_barriers_without_write_scope() {
    use dxmt_util::private_data::PrivateData;
    use winemetal_sys::Obj;
    use winemetal_wire::{WMT_BARRIER_SCOPE_BUFFERS, WMTSize};

    use crate::{
        abi::{
            barrier::D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, vtbl::ID3D12PipelineStateVtbl,
        },
        allocator::{Allocator, create_command_allocator},
        com::{ComObject, IID_ID3D12_COMMAND_ALLOCATOR, S_OK},
        encoder::EncoderType,
        list::LIST_VTBL,
        pipeline::Compute,
    };

    let dev = test_device();
    let mut buf = backed_resource(&dev, 0);
    let ptr_buf = (&raw mut *buf).cast::<c_void>();

    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut c_void = ptr::null_mut();
    // SAFETY: `iid` and `raw_alloc` are valid stack locals.
    let hr = unsafe {
        create_command_allocator(
            ptr::null_mut(),
            0,
            (&raw const iid).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(hr, S_OK);
    let alloc = raw_alloc.cast::<Allocator>();
    // SAFETY: `alloc` is newly created and idle.
    unsafe { (*alloc).start_record().expect("start_record") };

    let mut list = List::new_closed(ptr::null_mut());
    list.allocator = alloc;

    // SAFETY: `LIST_VTBL` is larger than `ID3D12PipelineStateVtbl` and has valid pointers.
    let pso_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12PipelineStateVtbl>() };
    // SAFETY: `crate::tests` installs no-op retain/release for unit test `Obj` handles.
    let pso_obj = unsafe { Obj::adopt(1) };
    let mut compute_pso = Compute {
        vtbl: pso_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        is_compute: true,
        desc_hash: 0,
        cached_desc_hash: None,
        pso: pso_obj,
        threadgroup_size: WMTSize {
            width: 1,
            height: 1,
            depth: 1,
        },
        icb_recipe: None,
    };
    list.pso_compute = &raw mut compute_pso;

    let raw_list = (&raw mut *list).cast::<c_void>();
    // SAFETY: `list` has a live recording `Allocator` and valid `pso_compute`.
    unsafe { crate::list::draw::dispatch(raw_list, 1, 1, 1) };

    // Verify `dispatch` opened `ComputeEncoderData` with `clear_known_writes()`.
    // SAFETY: `alloc` is valid and `dispatch` opened a `ComputeEncoderData`.
    let enc_ptr = unsafe { (*alloc).encoder_current };
    // SAFETY: `enc_ptr` is non-null and points to the active `ComputeEncoderData`.
    let enc = unsafe { &*enc_ptr };
    assert_eq!(enc.kind, EncoderType::Compute);
    assert!(!enc.writes_unknown);
    assert_eq!(enc.write_count, 0);
    assert_eq!(enc.write_scope, 0);

    // 1. UAV barrier on buffer emits `WMT_BARRIER_SCOPE_BUFFERS` (never suppressed to 0).
    let b_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier { resource: ptr_buf }),
        },
    };
    // SAFETY: `raw_list` and `b_uav` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const b_uav).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_BUFFERS]
    );

    // 2. WAR transition `NON_PIXEL_SHADER_RESOURCE -> UNORDERED_ACCESS` on buffer also emits
    //    `WMT_BARRIER_SCOPE_BUFFERS`.
    // SAFETY: `list` still has a live recording `Allocator` and valid `pso_compute`.
    unsafe { crate::list::draw::dispatch(raw_list, 1, 1, 1) };
    let b_war = transition_barrier(
        D3D12_RESOURCE_BARRIER_FLAG_NONE,
        ptr_buf,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    // SAFETY: `raw_list` and `b_war` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const b_war).cast()) };
    assert_eq!(
        collect_compute_memory_barriers(alloc),
        vec![WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_BUFFERS]
    );

    list.pso_compute = ptr::null();
    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is valid and owned by this test.
    unsafe { (*alloc).invalidate_current_pass() };
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` has refcount 1.
    unsafe { crate::com::release_com(alloc) };
}

#[test]
fn enhanced_barrier_uses_precise_stages_no_access_writes_and_discard_load_hints() {
    use crate::{
        abi::barrier::{
            D3D12_BARRIER_ACCESS_NO_ACCESS, D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_SYNC_PIXEL_SHADING, D3D12_BARRIER_SYNC_RENDER_TARGET,
            D3D12_TEXTURE_BARRIER_FLAG_DISCARD, D3D12_TEXTURE_BARRIER_FLAG_NONE,
        },
        encoder::BarrierEventKind,
    };

    let dev = test_device();
    let mut tex_ps = backed_texture_resource(&dev, 0);
    let mut tex_discard = backed_texture_resource(&dev, 0);
    let mut tex_partial = backed_texture_resource(&dev, 0);
    tex_partial.desc.mip_levels = 2;

    let ptr_ps = (&raw mut *tex_ps).cast::<c_void>();
    let ptr_discard = (&raw mut *tex_discard).cast::<c_void>();
    let ptr_partial = (&raw mut *tex_partial).cast::<c_void>();
    let key_ps = Arc::as_ptr(tex_ps.texture.as_ref().expect("tex")).cast::<c_void>();
    let key_discard = Arc::as_ptr(tex_discard.texture.as_ref().expect("tex")).cast::<c_void>();

    let mut list = List::new_closed(ptr::null_mut());
    // SAFETY: `list` is valid.
    let alloc = unsafe { attach_compute_encoder_for_barrier_test(&mut list) };
    // SAFETY: `alloc` is valid.
    unsafe { (*alloc).invalidate_current_pass() };

    // 1. `RENDER_TARGET -> SHADER_RESOURCE` with `sync_after = PIXEL_SHADING` emits `PIXEL_SHADER_RESOURCE` only.
    // 2. `NO_ACCESS -> RENDER_TARGET` with `FLAG_DISCARD` (all subresources) emits `COMMON -> RENDER_TARGET`
    //    without `BarrierOpacity::Unknown` AND records `tex_discard` in `list.discarded_resources`.
    // 3. `FLAG_DISCARD` on partial subresource range does NOT record into `list.discarded_resources`.
    let barriers = [
        TextureBarrier {
            sync_before: D3D12_BARRIER_SYNC_RENDER_TARGET,
            sync_after: D3D12_BARRIER_SYNC_PIXEL_SHADING,
            access_before: D3D12_BARRIER_ACCESS_RENDER_TARGET,
            access_after: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            layout_before: D3D12_BARRIER_LAYOUT_RENDER_TARGET,
            layout_after: D3D12_BARRIER_LAYOUT_COMMON,
            resource: ptr_ps,
            subresources: BarrierSubresourceRange {
                index_or_first_mip_level: 0xffff_ffff,
                num_mip_levels: 0,
                first_array_slice: 0,
                num_array_slices: 0,
                first_plane: 0,
                num_planes: 0,
            },
            flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        },
        TextureBarrier {
            sync_before: D3D12_BARRIER_SYNC_ALL,
            sync_after: D3D12_BARRIER_SYNC_RENDER_TARGET,
            access_before: D3D12_BARRIER_ACCESS_NO_ACCESS,
            access_after: D3D12_BARRIER_ACCESS_RENDER_TARGET,
            layout_before: D3D12_BARRIER_LAYOUT_COMMON,
            layout_after: D3D12_BARRIER_LAYOUT_RENDER_TARGET,
            resource: ptr_discard,
            subresources: BarrierSubresourceRange {
                index_or_first_mip_level: 0xffff_ffff,
                num_mip_levels: 0,
                first_array_slice: 0,
                num_array_slices: 0,
                first_plane: 0,
                num_planes: 0,
            },
            flags: D3D12_TEXTURE_BARRIER_FLAG_DISCARD,
        },
        TextureBarrier {
            sync_before: D3D12_BARRIER_SYNC_NONE,
            sync_after: D3D12_BARRIER_SYNC_RENDER_TARGET,
            access_before: D3D12_BARRIER_ACCESS_NO_ACCESS,
            access_after: D3D12_BARRIER_ACCESS_RENDER_TARGET,
            layout_before: D3D12_BARRIER_LAYOUT_COMMON,
            layout_after: D3D12_BARRIER_LAYOUT_RENDER_TARGET,
            resource: ptr_partial,
            subresources: BarrierSubresourceRange {
                index_or_first_mip_level: 0,
                num_mip_levels: 1,
                first_array_slice: 0,
                num_array_slices: 1,
                first_plane: 0,
                num_planes: 1,
            },
            flags: D3D12_TEXTURE_BARRIER_FLAG_DISCARD,
        },
    ];
    let group = BarrierGroup {
        r#type: D3D12_BARRIER_TYPE_TEXTURE,
        num_barriers: u32::try_from(barriers.len()).expect("len"),
        barriers: BarrierGroupBarriers {
            texture_barriers: barriers.as_ptr(),
        },
    };
    // SAFETY: `list` and `group` are valid.
    unsafe { barrier((&raw mut *list).cast(), 1, (&raw const group).cast()) };

    assert!(
        list.submission.barrier_opaque.is_empty(),
        "precise enhanced barriers must avoid Unknown opacity on NO_ACCESS -> RENDER_TARGET: {:?}",
        list.submission.barrier_opaque
    );
    assert_eq!(list.submission.barrier_events.len(), 2);
    assert_eq!(
        list.submission.barrier_events[0].kind,
        BarrierEventKind::Transition {
            key: key_ps,
            before: D3D12_RESOURCE_STATE_RENDER_TARGET,
            after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            all_subresources: true,
            is_texture: true,
        }
    );
    assert_eq!(
        list.submission.barrier_events[1].kind,
        BarrierEventKind::Transition {
            key: key_discard,
            before: D3D12_RESOURCE_STATE_COMMON,
            after: D3D12_RESOURCE_STATE_RENDER_TARGET,
            all_subresources: true,
            is_texture: true,
        }
    );
    assert_eq!(list.discarded_resources.len(), 1);
    assert_eq!(list.discarded_resources[0].tex_ptr, key_discard);
    assert!(list.discarded_resources[0].all);
    // SAFETY: `alloc` is valid.
    assert!(unsafe { (*alloc).discard_tracking });

    // Also verify explicit full-range subresources with `SYNC_NONE` + `FLAG_DISCARD` records load hint.
    let explicit_full = TextureBarrier {
        sync_before: D3D12_BARRIER_SYNC_NONE,
        sync_after: D3D12_BARRIER_SYNC_RENDER_TARGET,
        access_before: D3D12_BARRIER_ACCESS_NO_ACCESS,
        access_after: D3D12_BARRIER_ACCESS_RENDER_TARGET,
        layout_before: D3D12_BARRIER_LAYOUT_COMMON,
        layout_after: D3D12_BARRIER_LAYOUT_RENDER_TARGET,
        resource: ptr_ps,
        subresources: BarrierSubresourceRange {
            index_or_first_mip_level: 0,
            num_mip_levels: 1,
            first_array_slice: 0,
            num_array_slices: 1,
            first_plane: 0,
            num_planes: 1,
        },
        flags: D3D12_TEXTURE_BARRIER_FLAG_DISCARD,
    };
    let explicit_group = BarrierGroup {
        r#type: D3D12_BARRIER_TYPE_TEXTURE,
        num_barriers: 1,
        barriers: BarrierGroupBarriers {
            texture_barriers: &raw const explicit_full,
        },
    };
    // SAFETY: `list` and `explicit_group` are valid.
    unsafe {
        barrier(
            (&raw mut *list).cast(),
            1,
            (&raw const explicit_group).cast(),
        );
    };
    assert!(
        list.discarded_resources
            .iter()
            .any(|d| d.tex_ptr == key_ps && d.all),
        "explicit full-range FLAG_DISCARD must record load-side discard hint"
    );

    list.allocator = ptr::null_mut();
    // SAFETY: `alloc` is recording for this test.
    let _ = unsafe { (*alloc).end_record() };
    // SAFETY: `alloc` has refcount 1.
    unsafe { crate::com::release_com(alloc) };
}
