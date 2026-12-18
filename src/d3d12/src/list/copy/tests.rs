use core::ptr;

use dxmt_util::{com::ComObject, private_data::PrivateData};

use super::{begin_query, end_query};
use crate::{
    abi::{
        list_ops::{
            D3D12_QUERY_TYPE_BINARY_OCCLUSION, D3D12_QUERY_TYPE_OCCLUSION,
            D3D12_QUERY_TYPE_PIPELINE_STATISTICS,
        },
        vtbl::ID3D12QueryHeapVtbl,
    },
    com::{Hresult, S_OK},
    list::{DirtyFlags, List},
    query_heap::QueryHeap,
    slot,
};

static DUMMY_QUERY_HEAP_VTBL: ID3D12QueryHeapVtbl = ID3D12QueryHeapVtbl {
    query_interface: slot!((_this: *mut core::ffi::c_void, _riid: *const core::ffi::c_void, _ppv: *mut *mut core::ffi::c_void) -> Hresult => S_OK),
    add_ref: slot!((_this: *mut core::ffi::c_void) -> u32 => 1),
    release: slot!((_this: *mut core::ffi::c_void) -> u32 => 0),
    get_private_data: slot!((_this: *mut core::ffi::c_void, _guid: *const core::ffi::c_void, _size: *mut u32, _data: *mut core::ffi::c_void) -> Hresult => S_OK),
    set_private_data: slot!((_this: *mut core::ffi::c_void, _guid: *const core::ffi::c_void, _size: u32, _data: *const core::ffi::c_void) -> Hresult => S_OK),
    set_private_data_interface: slot!((_this: *mut core::ffi::c_void, _guid: *const core::ffi::c_void, _data: *const core::ffi::c_void) -> Hresult => S_OK),
    set_name: slot!((_this: *mut core::ffi::c_void, _name: *const core::ffi::c_void) -> Hresult => S_OK),
    get_device: slot!((_this: *mut core::ffi::c_void, _riid: *const core::ffi::c_void, _dev: *mut *mut core::ffi::c_void) -> Hresult => S_OK),
};

#[test]
fn query_begin_end_as_cpp() {
    let mut list = List::new_closed(ptr::null_mut());
    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        results: None,
        results_gpu_address: 0,
        count: 0,
        stride: 8,
        counters: Vec::new(),
        aliases: std::sync::Mutex::new(Vec::new()),
        values: crate::query_heap::QueryValues::new(0),
    };
    let list_ptr = (&raw mut *list).cast::<core::ffi::c_void>();
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();

    // Non-occlusion queries do not touch visibility state.
    // SAFETY: `list_ptr` and `heap_ptr` point to valid local objects.
    unsafe { begin_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_PIPELINE_STATISTICS, 5) };
    assert_eq!(list.active_visibility_offset, u64::MAX);
    assert!(!list.dirty_state.contains(DirtyFlags::VISIBILITY_BUFFER));

    // Counting occlusion query at index 3 -> byte offset 24, bit 0 = 0.
    // SAFETY: `list_ptr` and `heap_ptr` point to valid local objects.
    unsafe { begin_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_OCCLUSION, 3) };
    assert_eq!(list.active_visibility_offset, 24);
    assert!(list.dirty_state.contains(DirtyFlags::VISIBILITY_BUFFER));

    list.dirty_state.remove(DirtyFlags::VISIBILITY_BUFFER);

    // Binary occlusion query at index 4 -> byte offset 32 | 1.
    // SAFETY: `list_ptr` and `heap_ptr` point to valid local objects.
    unsafe { begin_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 4) };
    assert_eq!(list.active_visibility_offset, 33);
    assert!(list.dirty_state.contains(DirtyFlags::VISIBILITY_BUFFER));

    list.dirty_state.remove(DirtyFlags::VISIBILITY_BUFFER);

    // EndQuery resets active_visibility_offset to u64::MAX and marks VISIBILITY_BUFFER dirty.
    // SAFETY: `list_ptr` and `heap_ptr` point to valid local objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 4) };
    assert_eq!(list.active_visibility_offset, u64::MAX);
    assert!(list.dirty_state.contains(DirtyFlags::VISIBILITY_BUFFER));
}

struct CopyTestHarness {
    dev_ptr: *mut crate::device::Device,
    raw_alloc: *mut core::ffi::c_void,
    raw_list: *mut core::ffi::c_void,
    dst_res: Option<Box<crate::resource::Resource>>,
}

impl CopyTestHarness {
    fn new(dummy_fill: Option<u64>, dst_len: u64) -> Self {
        use crate::{
            abi::{
                pipeline::SampleDesc,
                resource::{D3D12_RESOURCE_DIMENSION_BUFFER, HeapProperties, ResourceDesc},
                vtbl::ID3D12Resource2Vtbl,
            },
            com::{IID_ID3D12_COMMAND_ALLOCATOR, IID_ID3D12_GRAPHICS_COMMAND_LIST, add_ref_com},
            device::Device,
            list::state::create_command_list,
            resource::Resource,
        };

        let mut dev = Device::new_dummy();
        // SAFETY: dummy non-zero `MTLDevice` handle for test.
        dev.mtl = unsafe { winemetal_sys::Obj::adopt(0x1001) };
        if let Some(handle) = dummy_fill {
            // SAFETY: dummy 16-byte scratch buffer handle for timestamp tests.
            let _ = dev
                .dummy_timestamp_fill
                .set(unsafe { winemetal_sys::Obj::adopt(handle) });
        }
        let dev_ptr = Box::into_raw(dev);
        // SAFETY: test retains one refcount for final `release_com::<Device>` alongside `alloc`,
        // `list`, and `dst_res`.
        unsafe { add_ref_com(dev_ptr) };

        let mut raw_alloc: *mut core::ffi::c_void = ptr::null_mut();
        let alloc_iid = IID_ID3D12_COMMAND_ALLOCATOR;
        // SAFETY: `dev_ptr` is live and `raw_alloc` is a valid out-pointer.
        let hr = unsafe {
            crate::allocator::create_command_allocator(
                dev_ptr.cast(),
                0,
                (&raw const alloc_iid).cast(),
                &raw mut raw_alloc,
            )
        };
        assert_eq!(hr, S_OK);
        let list_iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
        let mut raw_list: *mut core::ffi::c_void = ptr::null_mut();
        // SAFETY: `dev_ptr` and `raw_alloc` are live.
        let hr = unsafe {
            create_command_list(
                dev_ptr.cast(),
                0,
                0,
                raw_alloc,
                ptr::null_mut(),
                (&raw const list_iid).cast(),
                &raw mut raw_list,
            )
        };
        assert_eq!(hr, S_OK);

        let dst_buf = std::sync::Arc::new(dxmt_core::resource::Buffer::new(
            dst_len,
            // SAFETY: `dev_ptr` is live with valid `mtl`.
            unsafe { (*dev_ptr).mtl.as_ref() }.expect("mtl"),
        ));
        let dst_alloc = dst_buf.allocate(dxmt_core::resource::BufferAllocationFlags::GPU_READONLY);
        dst_buf.rename(dst_alloc);
        // SAFETY: `LIST_VTBL` is valid as a non-invoked vtable placeholder for test `Resource`.
        let res_vtbl =
            unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
        // SAFETY: `dst_res`'s `Drop` calls `release_com::<Device>(dev_ptr)`.
        unsafe { add_ref_com(dev_ptr) };
        let dst_res = Box::new(Resource {
            vtbl: res_vtbl,
            com: ComObject::new(),
            private_data: PrivateData::default(),
            device: dev_ptr,
            texture: None,
            buffer: Some(dst_buf),
            placed_heap: ptr::null_mut(),
            placed_offset: 0,
            placed_size: 0,
            swapchain_flip_discard_queue: None,
            desc: ResourceDesc {
                dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                alignment: 0,
                width: dst_len,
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
        });
        Self {
            dev_ptr,
            raw_alloc,
            raw_list,
            dst_res: Some(dst_res),
        }
    }

    fn dst_ptr(&mut self) -> *mut core::ffi::c_void {
        (&raw mut **self.dst_res.as_mut().expect("dst_res")).cast()
    }
}

impl Drop for CopyTestHarness {
    fn drop(&mut self) {
        self.dst_res.take();
        // SAFETY: `raw_list` holds one refcount.
        unsafe { crate::com::release_com::<List>(self.raw_list.cast()) };
        // SAFETY: `raw_alloc` holds one refcount.
        unsafe { crate::com::release_com::<crate::allocator::Allocator>(self.raw_alloc.cast()) };
        // SAFETY: harness retained one refcount on `dev_ptr`.
        unsafe { crate::com::release_com::<crate::device::Device>(self.dev_ptr.cast()) };
    }
}

#[test]
fn end_timestamp_uses_device_dummy_scratch_and_resolve_query_data_uses_flat_alias() {
    use winemetal_sys::{
        Obj,
        wire::{
            WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER, WMT_BLIT_COMMAND_FILL_BUFFER, WmtcmdBase,
            WmtcmdBlitCopyFromBufferToBuffer, WmtcmdBlitFillbuffer,
        },
    };

    use super::resolve_query_data_with_gpu_timestamps;
    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_TIMESTAMP, encoder::BlitEncoderData, list::state::close,
    };

    let mut harness = CopyTestHarness::new(Some(0xDD16), 65536);
    let raw_list = harness.raw_list;
    let list_ptr = raw_list.cast::<List>();

    // Disable folding by creating a timestamp heap (`results` handle = 0x7777, count = 6000 > 4096).
    // SAFETY: dummy non-zero Metal object handles.
    let results_obj = unsafe { Obj::adopt(0x7777) };
    // SAFETY: dummy non-zero Metal counter buffer handles.
    let csb0 = unsafe { Obj::adopt(0xC500) }.expect("csb0");
    // SAFETY: dummy non-zero Metal counter buffer handles.
    let csb1 = unsafe { Obj::adopt(0xC501) }.expect("csb1");
    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: harness.dev_ptr,
        results: results_obj,
        results_gpu_address: 0xDEAD_BEEF_0000,
        count: 6000,
        stride: 8,
        counters: vec![csb0, csb1],
        aliases: std::sync::Mutex::new(vec![u32::MAX, 5000, 7000, u32::MAX]),
        values: crate::query_heap::QueryValues::new(6000),
    };
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();

    // Force dummy fill via lone `EndQuery(TIMESTAMP)` before any open encoder.
    // SAFETY: `raw_list` and `heap_ptr` are valid.
    unsafe { end_query(raw_list, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 5) };

    let dst_ptr = harness.dst_ptr();

    // SAFETY: all pointers remain live for `resolve_query_data_with_gpu_timestamps`.
    unsafe {
        resolve_query_data_with_gpu_timestamps(
            raw_list,
            heap_ptr,
            D3D12_QUERY_TYPE_TIMESTAMP,
            (0, 4),
            dst_ptr,
            64,
            true,
        );
    }
    // SAFETY: `raw_list` is recording.
    assert_eq!(unsafe { close(raw_list) }, S_OK);

    // SAFETY: `list_ptr` is valid until `harness` drops.
    let list = unsafe { &*list_ptr };
    assert!(
        list.submission.timestamp_resolves.is_empty(),
        "GPU_TIMESTAMPS must skip CPU timestamp_resolves"
    );

    // Walk encoders to verify both the dummy fill blit and the `ResolveQueryData` blit.
    let mut cur = list.submission.entry;
    let mut found_dummy_fill = false;
    let mut found_resolve_blit = false;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid encoder header in `Allocator`.
        let cur_ref = unsafe { &*cur };
        if cur_ref.num_samples > 0 {
            assert_eq!(cur_ref.samples[0].results_gpu_address, 0xDEAD_BEEF_0000);
            assert_eq!(cur_ref.samples[0].results_key, 0x7777);
            assert!(cur_ref.samples[0].results_obj.is_some());
        }
        if cur_ref.kind == crate::encoder::EncoderType::Blit && cur_ref.timestamp_only {
            // SAFETY: `kind == Blit` guarantees `BlitEncoderData`.
            let blit = unsafe { &*cur.cast::<BlitEncoderData>() };
            assert!(blit.retained_objs.iter().any(|o| o.handle() == 0xDD16));
            let mut cmd = blit.cmd_head.next.ptr as *const WmtcmdBase;
            while !cmd.is_null() {
                // SAFETY: `cmd` points into the recorded command chain.
                let base = unsafe { *cmd };
                if base.r#type == WMT_BLIT_COMMAND_FILL_BUFFER {
                    // SAFETY: `r#type` selects `WmtcmdBlitFillbuffer`.
                    let fill = unsafe { &*cmd.cast::<WmtcmdBlitFillbuffer>() };
                    assert_ne!(fill.buffer, 0x7777, "must not fill heap.results[0]");
                    assert_eq!(fill.buffer, 0xDD16);
                    found_dummy_fill = true;
                }
                cmd = base.next.ptr as *const WmtcmdBase;
            }
        }
        if cur_ref.kind == crate::encoder::EncoderType::Blit && cur_ref.query_resolve_only {
            // SAFETY: `kind == Blit` guarantees `BlitEncoderData`.
            let blit = unsafe { &*cur.cast::<BlitEncoderData>() };
            assert!(blit.has_query_resolve);
            assert!(blit.retained_objs.iter().any(|o| o.handle() == 0x7777));
            let mut copy_src_offsets = Vec::new();
            let mut cmd = blit.cmd_head.next.ptr as *const WmtcmdBase;
            while !cmd.is_null() {
                // SAFETY: `cmd` points into the recorded command chain.
                let base = unsafe { *cmd };
                if base.r#type == WMT_BLIT_COMMAND_COPY_FROM_BUFFER_TO_BUFFER {
                    // SAFETY: `r#type` selects `WmtcmdBlitCopyFromBufferToBuffer`.
                    let cp = unsafe { &*cmd.cast::<WmtcmdBlitCopyFromBufferToBuffer>() };
                    copy_src_offsets.push((cp.src, cp.src_offset, cp.dst_offset, cp.copy_length));
                }
                cmd = base.next.ptr as *const WmtcmdBase;
            }
            // Bulk copy: src_offset=0, dst_offset=64, len=32; valid flat alias 5000 -> 40000;
            // out-of-bounds alias 7000 (>= heap.count=6000) skipped!
            assert_eq!(copy_src_offsets.len(), 2);
            assert_eq!(copy_src_offsets[0], (0x7777, 0, 64, 32));
            assert_eq!(copy_src_offsets[1], (0x7777, 5000 * 8, 64 + 8, 8));
            found_resolve_blit = true;
        }
        cur = cur_ref.next;
    }
    assert!(found_dummy_fill);
    assert!(found_resolve_blit);
}

#[test]
fn copy_reinterpret_records_arc_ptr_in_blit_reads() {
    use std::sync::Arc;

    use dxmt_core::{
        format::query_dxgi,
        resource::{Texture, TextureAllocationFlags},
    };
    use dxmt_util::dxgi_consts::DXGI_FORMAT_R8G8B8A8_UNORM;
    use winemetal_sys::{
        Obj,
        wire::{WMT_TEXTURE_TYPE2D, WMTOrigin, WMTSize, WMTTextureInfo},
    };

    use super::{CopyReinterpretSide, copy_reinterpret, pre_blit};
    use crate::{
        allocator::{Allocator, create_command_allocator},
        com::{IID_ID3D12_COMMAND_ALLOCATOR, release_com},
        encoder::BlitEncoderData,
    };

    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `raw_alloc` and `iid` are valid stack pointers.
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

    // SAFETY: nonzero test `MTLDevice` handle.
    let dev = unsafe { Obj::adopt(1) }.expect("nonzero fake handle");
    let info = WMTTextureInfo {
        pixel_format: 70,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(Texture::new(info, &dev));
    let src_alloc = src_tex.allocate(TextureAllocationFlags::GPU_PRIVATE);
    src_tex.rename(src_alloc);
    let dst_tex = Arc::new(Texture::new(info, &dev));
    let dst_alloc = dst_tex.allocate(TextureAllocationFlags::GPU_PRIVATE);
    dst_tex.rename(dst_alloc);
    let expected_src_key = Arc::as_ptr(&src_tex).cast::<core::ffi::c_void>();
    let dst_key = Arc::as_ptr(&dst_tex).cast::<core::ffi::c_void>();
    let (_, fmt) = query_dxgi(DXGI_FORMAT_R8G8B8A8_UNORM);

    // SAFETY: `alloc` is valid and recording.
    let alloc_mut = unsafe { &mut *alloc };
    let blit = pre_blit(alloc_mut, dst_key, false);
    copy_reinterpret(
        alloc_mut,
        &CopyReinterpretSide {
            texture: &src_tex,
            format: fmt,
            level: 0,
            slice: 0,
            origin: WMTOrigin { x: 0, y: 0, z: 0 },
        },
        WMTSize {
            width: 16,
            height: 16,
            depth: 1,
        },
        &CopyReinterpretSide {
            texture: &dst_tex,
            format: fmt,
            level: 0,
            slice: 0,
            origin: WMTOrigin { x: 0, y: 0, z: 0 },
        },
    );
    // SAFETY: `blit` points to the active `BlitEncoderData`.
    let blit_ref = unsafe { &*blit.cast::<BlitEncoderData>() };
    assert_eq!(blit_ref.read_count, 1);
    assert_eq!(
        blit_ref.reads[0], expected_src_key,
        "copy_reinterpret must record Arc::as_ptr(src.texture), not &Arc stack address"
    );

    alloc_mut.invalidate_current_pass();
    let _ = alloc_mut.end_record();
    // SAFETY: `alloc` has refcount 1.
    unsafe { release_com::<Allocator>(alloc) };
}

#[test]
fn end_timestamp_ignores_out_of_bounds_index() {
    use winemetal_sys::Obj;

    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_TIMESTAMP,
        allocator::{Allocator, create_command_allocator},
        com::{IID_ID3D12_COMMAND_ALLOCATOR, release_com},
        list::state::close,
    };

    let iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `raw_alloc` and `iid` are valid stack pointers.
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
    // SAFETY: `alloc` is idle.
    unsafe { (*alloc).start_record().expect("start_record") };

    let mut list = List::new_closed(ptr::null_mut());
    list.allocator = alloc;
    list.submission.encoder_count = usize::MAX;
    let list_ptr = (&raw mut *list).cast::<core::ffi::c_void>();

    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        // SAFETY: fake live handles.
        results: unsafe { Obj::adopt(0x7778) },
        results_gpu_address: 0,
        count: 4,
        stride: 8,
        // SAFETY: fake live CSB handle.
        counters: vec![unsafe { Obj::adopt(0xF101) }.expect("csb")],
        aliases: std::sync::Mutex::new(vec![u32::MAX; 4]),
        values: crate::query_heap::QueryValues::new(4),
    };
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();

    // Index 4 and index 100 are both `>= heap.count (4)` within chunk 0 and must be ignored!
    // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 4) };
    // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 100) };
    // SAFETY: `list_ptr` is open and valid.
    assert_eq!(unsafe { close(list_ptr) }, S_OK);
    assert!(
        !list.submission.timestamps,
        "OOB timestamp index >= heap.count must not record samples"
    );
    assert!(list.submission.entry.is_null());

    list.allocator = ptr::null_mut();
    drop(list);
    // SAFETY: `alloc` has refcount 1.
    unsafe { release_com::<Allocator>(alloc) };
}

#[test]
fn resolve_query_data_occlusion_pushes_always_opaque_barrier_event() {
    use super::resolve_query_data;
    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_OCCLUSION,
        encoder::{BarrierEvent, BarrierEventKind, BarrierOpacity},
        list::state::close,
    };

    let mut harness = CopyTestHarness::new(None, 256);
    let raw_list = harness.raw_list;
    let list_ptr = raw_list.cast::<List>();

    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: harness.dev_ptr,
        // SAFETY: dummy non-zero Metal buffer handle.
        results: unsafe { winemetal_sys::Obj::adopt(0x7779) },
        results_gpu_address: 0,
        count: 8,
        stride: 8,
        counters: Vec::new(),
        aliases: std::sync::Mutex::new(vec![u32::MAX; 8]),
        values: crate::query_heap::QueryValues::new(8),
    };
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();
    let dst_ptr = harness.dst_ptr();

    // SAFETY: all pointers remain live for `resolve_query_data`.
    unsafe {
        resolve_query_data(
            raw_list,
            heap_ptr,
            D3D12_QUERY_TYPE_OCCLUSION,
            0,
            1,
            dst_ptr,
            0,
        );
    }
    // SAFETY: `raw_list` is open and recording.
    assert_eq!(unsafe { close(raw_list) }, S_OK);

    // SAFETY: `list_ptr` is valid until `harness` drops.
    let list = unsafe { &*list_ptr };
    assert!(
        list.submission.barrier_events.contains(&BarrierEvent {
            barrier_id: 1,
            kind: BarrierEventKind::Opaque {
                opacity: BarrierOpacity::ALWAYS,
            },
            compute_scope: winemetal_wire::WMT_BARRIER_SCOPE_BUFFERS
                | winemetal_wire::WMT_BARRIER_SCOPE_TEXTURES,
        }),
        "ResolveQueryData(OCCLUSION) must push BarrierEventKind::Opaque(ALWAYS); events={:?}",
        list.submission.barrier_events
    );
}

#[test]
fn end_timestamp_records_extra_samples_without_splitting_or_aliasing() {
    use super::end_query;
    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_TIMESTAMP,
        allocator::{Allocator, create_command_allocator},
        com::release_com,
        encoder::{EncoderData, EncoderType, RenderEncoderData},
        list::{List, state::close},
        query_heap::QueryValues,
    };

    let iid = crate::com::IID_ID3D12_COMMAND_ALLOCATOR;
    let mut alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `create_command_allocator` writes into `alloc`.
    let alloc_hr = unsafe {
        create_command_allocator(ptr::null_mut(), 0, (&raw const iid).cast(), &raw mut alloc)
    };
    assert_eq!(alloc_hr, S_OK);
    let alloc_ptr = alloc.cast::<Allocator>();
    // SAFETY: `alloc_ptr` is uniquely held in test.
    unsafe { (*alloc_ptr).start_record() }.expect("start_record");

    let mut list = List::new_closed(ptr::null_mut());
    list.allocator = alloc_ptr;
    list.submission.encoder_count = usize::MAX;
    let list_ptr = (&raw mut *list).cast::<core::ffi::c_void>();

    // Open a Render pass on `alloc`.
    // SAFETY: `alloc_ptr` is recording.
    let render_raw = unsafe {
        (*alloc_ptr).allocate_cpu_heap(
            core::mem::size_of::<RenderEncoderData>(),
            core::mem::align_of::<RenderEncoderData>(),
        )
    }
    .cast::<core::ffi::c_void>()
    .cast::<RenderEncoderData>();
    let mut pass = List::empty_render_pass();
    pass.base.kind = EncoderType::Render;
    // SAFETY: `render_raw` points to aligned uninitialized CPU heap storage.
    unsafe { ptr::write(render_raw, pass) };
    // SAFETY: `render_raw` was just initialized above.
    let cmd_head_ptr = unsafe { &raw mut (*render_raw).cmd_head }.cast();
    // SAFETY: `render_raw` was just initialized above.
    unsafe { (*render_raw).cmd_tail = cmd_head_ptr };
    // SAFETY: `alloc_ptr` is uniquely held in test.
    unsafe { (*alloc_ptr).encoder_current = render_raw.cast::<EncoderData>() };

    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        // SAFETY: fake live handle.
        results: unsafe { winemetal_sys::Obj::adopt(0x7779) },
        results_gpu_address: 0,
        count: 8,
        stride: 8,
        // SAFETY: fake live CSB handle.
        counters: vec![unsafe { winemetal_sys::Obj::adopt(0xF102) }.expect("csb")],
        aliases: std::sync::Mutex::new(vec![u32::MAX; 8]),
        values: QueryValues::new(8),
    };
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();

    for idx in 0..6u32 {
        // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
        unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, idx) };
    }

    // Open Render pass must NOT have split!
    // SAFETY: `alloc_ptr` is uniquely held in test.
    assert_eq!(unsafe { (*alloc_ptr).encoder_count }, 0);
    // SAFETY: `list_ptr` is open and valid.
    assert_eq!(unsafe { close(list_ptr) }, S_OK);
    assert_eq!(list.submission.encoder_count, 1);

    // SAFETY: `render_raw` remains valid in `alloc`'s arena until allocator reset.
    let render = unsafe { &*render_raw };
    assert_eq!(render.base.num_samples, 1);
    assert_eq!(render.base.extra_samples.len(), 5);
    assert_eq!(render.base.samples[0].value_slot, 0);
    for (i, s) in render.base.extra_samples.iter().enumerate() {
        assert_eq!(s.value_slot, u32::try_from(i + 1).expect("idx"));
    }
    let aliases = dxmt_util::sync::lock(&heap.aliases);
    assert!(aliases[..6].iter().all(|&a| a == u32::MAX));
    drop(aliases);

    list.allocator = ptr::null_mut();
    drop(list);
    // SAFETY: `alloc_ptr` has refcount 1.
    unsafe { release_com(alloc_ptr) };
}

#[test]
fn end_timestamp_keeps_active_compute_and_blit_open_without_gpu_timestamps() {
    use dxmt_core::library::SimpleCommandContext;

    use super::end_query;
    use crate::{
        abi::list_ops::D3D12_QUERY_TYPE_TIMESTAMP,
        allocator::{Allocator, create_command_allocator},
        com::release_com,
        encoder::EncoderData,
        list::{List, state::close},
        query_heap::QueryValues,
    };

    assert!(!crate::settings().enabled(dxmt_core::settings::Flags::GPU_TIMESTAMPS));

    let iid = crate::com::IID_ID3D12_COMMAND_ALLOCATOR;
    let mut alloc: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `create_command_allocator` writes into `alloc`.
    let alloc_hr = unsafe {
        create_command_allocator(ptr::null_mut(), 0, (&raw const iid).cast(), &raw mut alloc)
    };
    assert_eq!(alloc_hr, S_OK);
    let alloc_ptr = alloc.cast::<Allocator>();
    // SAFETY: `alloc_ptr` is uniquely held in test.
    unsafe { (*alloc_ptr).start_record() }.expect("start_record");

    let mut list = List::new_closed(ptr::null_mut());
    list.allocator = alloc_ptr;
    list.submission.encoder_count = usize::MAX;
    let list_ptr = (&raw mut *list).cast::<core::ffi::c_void>();

    // Open a Compute encoder, then emit two EndQuery(TIMESTAMP) calls.
    // SAFETY: `alloc_ptr` is recording.
    unsafe { (*alloc_ptr).start_compute_pass() };
    // SAFETY: `alloc_ptr` has a live Compute encoder.
    let compute_ptr = unsafe { (*alloc_ptr).encoder_current };
    assert!(!compute_ptr.is_null());

    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        // SAFETY: fake live handle.
        results: unsafe { winemetal_sys::Obj::adopt(0x777A) },
        results_gpu_address: 0,
        count: 8,
        stride: 8,
        // SAFETY: fake live CSB handle.
        counters: vec![unsafe { winemetal_sys::Obj::adopt(0xF103) }.expect("csb")],
        aliases: std::sync::Mutex::new(vec![u32::MAX; 8]),
        values: QueryValues::new(8),
    };
    let heap_ptr = (&raw mut heap).cast::<core::ffi::c_void>();

    // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 0) };
    // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 1) };

    // SAFETY: `alloc_ptr` is uniquely held in test.
    assert_eq!(unsafe { (*alloc_ptr).encoder_current }, compute_ptr);
    // SAFETY: `alloc_ptr` is uniquely held in test.
    assert_eq!(unsafe { (*alloc_ptr).encoder_count }, 0);

    // Open a real Blit encoder next (closes Compute cleanly -> encoder_count == 1) and record a
    // timestamp without splitting the Blit encoder.
    // SAFETY: `alloc_ptr` is recording.
    let blit_ptr = crate::list::copy::pre_blit(unsafe { &mut *alloc_ptr }, ptr::null(), false)
        .cast::<EncoderData>();
    // SAFETY: `list_ptr` and `heap_ptr` are valid test objects.
    unsafe { end_query(list_ptr, heap_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 2) };
    // SAFETY: `alloc_ptr` is uniquely held in test.
    assert_eq!(unsafe { (*alloc_ptr).encoder_current }, blit_ptr);
    // SAFETY: `alloc_ptr` is uniquely held in test.
    assert_eq!(unsafe { (*alloc_ptr).encoder_count }, 1);

    // SAFETY: `list_ptr` is open and valid.
    assert_eq!(unsafe { close(list_ptr) }, S_OK);
    assert_eq!(list.submission.encoder_count, 2);

    // SAFETY: `compute_ptr` and `blit_ptr` stay valid until allocator reset.
    let compute = unsafe { &*compute_ptr };
    assert_eq!(compute.num_samples, 1);
    assert_eq!(compute.extra_samples.len(), 1);
    // SAFETY: `blit_ptr` stays valid until allocator reset.
    let blit = unsafe { &*blit_ptr };
    assert_eq!(blit.num_samples, 1);

    list.allocator = ptr::null_mut();
    drop(list);
    // SAFETY: `alloc_ptr` has refcount 1.
    unsafe { release_com(alloc_ptr) };
}

#[test]
fn copy_resource_defers_committed_and_placed_src_backbuffer_copy_and_end_timestamp_keeps_dpc() {
    use std::sync::Arc;

    use dxmt_core::resource::{Texture, TextureAllocationFlags};
    use winemetal_sys::Obj;
    use winemetal_wire::{WMT_TEXTURE_TYPE2D, WMTTextureInfo};

    use super::end_query;
    use crate::{
        abi::{
            list_ops::D3D12_QUERY_TYPE_TIMESTAMP,
            pipeline::SampleDesc,
            resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
            vtbl::{ID3D12HeapVtbl, ID3D12Resource2Vtbl},
        },
        allocator::Allocator,
        encoder::BlitEncoderData,
        heap::HeapObject,
        list::{copy::copy_resource, state::close},
        query_heap::QueryValues,
        resource::Resource,
    };

    let harness = CopyTestHarness::new(Some(0xDD16), 64);
    let raw_list = harness.raw_list;
    let alloc_ptr = harness.raw_alloc.cast::<Allocator>();
    // SAFETY: `harness.dev_ptr` is live with valid `mtl`.
    let dev = unsafe { (*harness.dev_ptr).mtl.as_ref() }.expect("mtl");
    let info = WMTTextureInfo {
        pixel_format: 70,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(Texture::new(info, dev));
    let _ = src_tex.rename(src_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));
    let dst_tex = Arc::new(Texture::new(info, dev));
    let _ = dst_tex.rename(dst_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));

    // SAFETY: placeholder vtable for test `Resource`s and `HeapObject`s.
    let res_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    // SAFETY: placeholder vtable for test `HeapObject`.
    let heap_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12HeapVtbl>() };
    let mut placed_heap_obj = HeapObject {
        vtbl: heap_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        // SAFETY: fake `MTLHeap` handle.
        heap: unsafe { Obj::adopt(0xBEEF_0001) },
        cpu_buffer: None,
        cpu_memory: ptr::null_mut(),
    };
    let make_desc = || ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        alignment: 0,
        width: 16,
        height: 16,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 28,
        sample_desc: SampleDesc {
            count: 1,
            quality: 0,
        },
        layout: 0,
        flags: 0,
    };
    let make_heap = || HeapProperties {
        r#type: 1,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    };
    let mut src_committed = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(Arc::clone(&src_tex)),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: make_desc(),
        heap_props: make_heap(),
    });
    // Retain one private ref for `src_placed` just as `create_placed_resource` does.
    placed_heap_obj.com.add_ref_private();
    let mut src_placed = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(src_tex),
        buffer: None,
        placed_heap: &raw mut placed_heap_obj,
        placed_offset: 0,
        placed_size: 4096,
        swapchain_flip_discard_queue: None,
        desc: make_desc(),
        heap_props: make_heap(),
    });
    let mut dst_res = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(dst_tex),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: Some(7),
        desc: make_desc(),
        heap_props: make_heap(),
    });

    // 1. CopyResource(backbuffer, committed_src) sets `deferred_present_copy = Some(...)`.
    // SAFETY: `raw_list`, `dst_res`, and `src_committed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_committed).cast(),
        );
    }
    // SAFETY: `alloc_ptr` has active Blit encoder.
    let dpc_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!dpc_blit_ptr.is_null());
    // SAFETY: `dpc_blit_ptr` points to active `BlitEncoderData`.
    let has_dpc = unsafe { &*dpc_blit_ptr }.deferred_present_copy.is_some();
    assert!(has_dpc);

    // 2. Immediately calling EndQuery(TIMESTAMP) must NOT reuse `dpc_blit_ptr`!
    let mut heap = QueryHeap {
        vtbl: &DUMMY_QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: harness.dev_ptr,
        // SAFETY: fake live handle.
        results: unsafe { Obj::adopt(0x777B) },
        results_gpu_address: 0,
        count: 4,
        stride: 8,
        // SAFETY: fake live CSB handle.
        counters: vec![unsafe { Obj::adopt(0xF104) }.expect("csb")],
        aliases: std::sync::Mutex::new(vec![u32::MAX; 4]),
        values: QueryValues::new(4),
    };
    // SAFETY: valid test objects.
    unsafe {
        end_query(
            raw_list,
            (&raw mut heap).cast(),
            D3D12_QUERY_TYPE_TIMESTAMP,
            0,
        );
    }
    // SAFETY: `dpc_blit_ptr` stays valid until allocator reset.
    let dpc_blit = unsafe { &*dpc_blit_ptr };
    assert!(dpc_blit.deferred_present_copy.is_some());
    assert_eq!(dpc_blit.base.num_samples, 0);
    // SAFETY: `dummy_opened` closed the new `timestamp_only` Blit encoder (`encoder_current` null),
    // chaining it onto `dpc_blit.base.next`.
    assert!(unsafe { (*alloc_ptr).encoder_current }.is_null());
    let next_enc = dpc_blit.base.next;
    assert!(!next_enc.is_null());
    // SAFETY: `next_enc` is the newly opened trailing timestamp_only Blit encoder.
    assert!(unsafe { (*next_enc).timestamp_only });
    // SAFETY: `next_enc` holds the single timestamp sample (`num_samples == 1`).
    assert_eq!(unsafe { (*next_enc).num_samples }, 1);

    // 3. CopyResource(backbuffer, placed_src) with GPU_PRIVATE DOES defer and retains `placed_heap_obj`!
    // SAFETY: `raw_list`, `dst_res`, and `src_placed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_placed).cast(),
        );
    }
    // SAFETY: `alloc_ptr` has active Blit encoder for the deferred placed-src copy.
    let placed_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!placed_blit_ptr.is_null());
    // SAFETY: `placed_blit_ptr` points to active `BlitEncoderData`.
    let placed_has_dpc = unsafe { &*placed_blit_ptr }.deferred_present_copy.is_some();
    assert!(
        placed_has_dpc,
        "placed-heap GPU_PRIVATE source must defer into deferred_present_copy"
    );
    assert_eq!(placed_heap_obj.com.private_count(), 3);

    // 4. Placed backbuffer destination and non-PRIVATE source must NOT defer.
    // SAFETY: `alloc_ptr` is uniquely held during test recording.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    dst_res.placed_heap = ptr::without_provenance_mut::<HeapObject>(0xDEAD_1000);
    // SAFETY: `raw_list`, `dst_res`, and `src_committed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_committed).cast(),
        );
    }
    dst_res.placed_heap = ptr::null_mut();
    // SAFETY: `alloc_ptr` has active Blit encoder for the non-deferred placed-dst copy.
    let dst_placed_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!dst_placed_blit_ptr.is_null());
    // SAFETY: `dst_placed_blit_ptr` points to active `BlitEncoderData`.
    let dst_placed_has_dpc = unsafe { &*dst_placed_blit_ptr }
        .deferred_present_copy
        .is_some();
    assert!(
        !dst_placed_has_dpc,
        "placed-heap destination must NOT be deferred"
    );

    // SAFETY: `alloc_ptr` is uniquely held during test recording.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    let shared_src_tex = Arc::new(Texture::new(info, dev));
    let _ = shared_src_tex.rename(shared_src_tex.allocate(TextureAllocationFlags::SHARED));
    src_committed.heap_props.r#type = 1; // D3D12_HEAP_TYPE_DEFAULT
    src_committed.texture = Some(shared_src_tex);
    // SAFETY: `raw_list`, `dst_res`, and `src_committed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_committed).cast(),
        );
    }
    // SAFETY: `alloc_ptr` has active Blit encoder for the non-deferred shared-storage copy.
    let shared_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!shared_blit_ptr.is_null());
    // SAFETY: `shared_blit_ptr` points to active `BlitEncoderData`.
    let shared_has_dpc = unsafe { &*shared_blit_ptr }.deferred_present_copy.is_some();
    assert!(!shared_has_dpc, "non-PRIVATE source must NOT be deferred");

    // SAFETY: `raw_list` is open.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    drop(src_placed);
    drop(harness);
    assert_eq!(placed_heap_obj.com.private_count(), 1);
}

#[test]
fn copy_resource_defers_committed_and_placed_gpu_private_src_with_custom_heap_type() {
    use std::sync::Arc;

    use dxmt_core::resource::{Texture, TextureAllocationFlags};
    use winemetal_sys::Obj;
    use winemetal_wire::{WMT_TEXTURE_TYPE2D, WMTTextureInfo};

    use crate::{
        abi::{
            pipeline::SampleDesc,
            resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
            vtbl::{ID3D12HeapVtbl, ID3D12Resource2Vtbl},
        },
        allocator::Allocator,
        encoder::BlitEncoderData,
        heap::HeapObject,
        list::{copy::copy_resource, state::close},
        resource::Resource,
    };

    let harness = CopyTestHarness::new(None, 64);
    let raw_list = harness.raw_list;
    let alloc_ptr = harness.raw_alloc.cast::<Allocator>();
    // SAFETY: `harness.dev_ptr` is live with valid `mtl`.
    let dev = unsafe { (*harness.dev_ptr).mtl.as_ref() }.expect("mtl");
    let info = WMTTextureInfo {
        pixel_format: 70,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(Texture::new(info, dev));
    let _ = src_tex.rename(src_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));
    let dst_tex = Arc::new(Texture::new(info, dev));
    let _ = dst_tex.rename(dst_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));

    // SAFETY: placeholder vtable for test `Resource`s and `HeapObject`.
    let res_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    // SAFETY: placeholder vtable for test `HeapObject`.
    let heap_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12HeapVtbl>() };
    let mut placed_heap_obj = HeapObject {
        vtbl: heap_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        // SAFETY: fake `MTLHeap` handle.
        heap: unsafe { Obj::adopt(0xBEEF_0002) },
        cpu_buffer: None,
        cpu_memory: ptr::null_mut(),
    };
    let make_desc = || ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        alignment: 0,
        width: 16,
        height: 16,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 28,
        sample_desc: SampleDesc {
            count: 1,
            quality: 0,
        },
        layout: 0,
        flags: 0,
    };
    let make_custom_heap = || HeapProperties {
        r#type: 0,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    };
    let mut src_committed = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(Arc::clone(&src_tex)),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: make_desc(),
        heap_props: make_custom_heap(),
    });
    placed_heap_obj.com.add_ref_private();
    let mut src_placed = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(src_tex),
        buffer: None,
        placed_heap: &raw mut placed_heap_obj,
        placed_offset: 0,
        placed_size: 4096,
        swapchain_flip_discard_queue: None,
        desc: make_desc(),
        heap_props: make_custom_heap(),
    });
    let mut dst_res = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(dst_tex),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: Some(7),
        desc: make_desc(),
        heap_props: HeapProperties {
            r#type: 1,
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        },
    });

    // 1. Committed GPU_PRIVATE source with `heap_props.r#type == 0` defers.
    // SAFETY: `raw_list`, `dst_res`, and `src_committed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_committed).cast(),
        );
    }

    // SAFETY: `alloc_ptr` has an active `BlitEncoderData`.
    let blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!blit_ptr.is_null());
    // SAFETY: `blit_ptr` points to the active `BlitEncoderData`.
    let blit = unsafe { &*blit_ptr };
    let dpc = blit.deferred_present_copy.as_ref().expect(
        "committed GPU_PRIVATE source with heap_props.type==0 must populate deferred_present_copy",
    );
    assert_eq!(dpc.queue_pool_id, 7);
    assert_ne!(dpc.src_handle, 0);
    assert_ne!(dpc.dst_handle, 0);

    // 2. Placed GPU_PRIVATE source ALSO defers.
    // SAFETY: `alloc_ptr` is uniquely held during test recording.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    // SAFETY: `raw_list`, `dst_res`, and `src_placed` are valid test objects.
    unsafe {
        copy_resource(
            raw_list,
            (&raw mut *dst_res).cast(),
            (&raw mut *src_placed).cast(),
        );
    }

    // SAFETY: `alloc_ptr` has an active `BlitEncoderData` for the deferred placed-src copy.
    let placed_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!placed_blit_ptr.is_null());
    // SAFETY: `placed_blit_ptr` points to the active `BlitEncoderData`.
    let placed_blit = unsafe { &*placed_blit_ptr };
    assert!(
        placed_blit.deferred_present_copy.is_some(),
        "placed GPU_PRIVATE source must populate deferred_present_copy"
    );

    // SAFETY: `raw_list` is open.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    drop(src_placed);
    drop(harness);
    assert_eq!(placed_heap_obj.com.private_count(), 1);
}

#[test]
fn copy_texture_region_defers_full_texture_and_skips_partial_sub_box() {
    use std::sync::Arc;

    use dxmt_core::resource::{Texture, TextureAllocationFlags};
    use winemetal_wire::{WMT_TEXTURE_TYPE2D, WMTTextureInfo};

    use super::copy_texture_region;
    use crate::{
        abi::{
            list_ops::{
                D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, TextureCopyLocation,
                TextureCopyLocationBody,
            },
            pipeline::SampleDesc,
            resource::{
                D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3d12Box, HeapProperties, ResourceDesc,
            },
            vtbl::ID3D12Resource2Vtbl,
        },
        allocator::Allocator,
        encoder::BlitEncoderData,
        list::state::close,
        resource::Resource,
    };

    let harness = CopyTestHarness::new(None, 64);
    let raw_list = harness.raw_list;
    let alloc_ptr = harness.raw_alloc.cast::<Allocator>();
    // SAFETY: `harness.dev_ptr` is live with valid `mtl`.
    let dev = unsafe { (*harness.dev_ptr).mtl.as_ref() }.expect("mtl");
    let info = WMTTextureInfo {
        pixel_format: 70,
        width: 16,
        height: 16,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | (1 << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    let src_tex = Arc::new(Texture::new(info, dev));
    let _ = src_tex.rename(src_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));
    let dst_tex = Arc::new(Texture::new(info, dev));
    let _ = dst_tex.rename(dst_tex.allocate(TextureAllocationFlags::GPU_PRIVATE));

    // SAFETY: placeholder vtable for test `Resource`s.
    let res_vtbl = unsafe { &*(&raw const crate::list::LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    let make_desc = || ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        alignment: 0,
        width: 16,
        height: 16,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 28,
        sample_desc: SampleDesc {
            count: 1,
            quality: 0,
        },
        layout: 0,
        flags: 0,
    };
    let make_heap = || HeapProperties {
        r#type: 1,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    };
    let mut src_res = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(src_tex),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: make_desc(),
        heap_props: make_heap(),
    });
    let mut dst_res = Box::new(Resource {
        vtbl: res_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(dst_tex),
        buffer: None,
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: Some(7),
        desc: make_desc(),
        heap_props: make_heap(),
    });

    let dst_loc = TextureCopyLocation {
        resource: (&raw mut *dst_res).cast(),
        r#type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        location: TextureCopyLocationBody {
            subresource_index: 0,
        },
    };
    let src_loc = TextureCopyLocation {
        resource: (&raw mut *src_res).cast(),
        r#type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        location: TextureCopyLocationBody {
            subresource_index: 0,
        },
    };

    // 1. Full-texture CopyTextureRegion populates `deferred_present_copy`.
    // SAFETY: `raw_list`, `dst_loc`, and `src_loc` are valid test objects.
    unsafe {
        copy_texture_region(
            raw_list,
            (&raw const dst_loc).cast(),
            0,
            0,
            0,
            (&raw const src_loc).cast(),
            ptr::null(),
        );
    }
    // SAFETY: `alloc_ptr` has an active `BlitEncoderData`.
    let full_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!full_blit_ptr.is_null());
    // SAFETY: `full_blit_ptr` points to the active `BlitEncoderData`.
    let full_blit = unsafe { &*full_blit_ptr };
    let dpc = full_blit
        .deferred_present_copy
        .as_ref()
        .expect("full-texture CopyTextureRegion must populate deferred_present_copy");
    assert_eq!(dpc.queue_pool_id, 7);
    assert_ne!(dpc.src_handle, 0);
    assert_ne!(dpc.dst_handle, 0);

    // 2. Partial sub-box CopyTextureRegion on a fresh BlitEncoderData leaves `deferred_present_copy == None`.
    // SAFETY: `alloc_ptr` is uniquely held during test recording.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    let partial_box = D3d12Box {
        left: 0,
        top: 0,
        front: 0,
        right: 8,
        bottom: 16,
        back: 1,
    };
    // SAFETY: `raw_list`, `dst_loc`, `src_loc`, and `partial_box` are valid test objects.
    unsafe {
        copy_texture_region(
            raw_list,
            (&raw const dst_loc).cast(),
            0,
            0,
            0,
            (&raw const src_loc).cast(),
            (&raw const partial_box).cast(),
        );
    }
    // SAFETY: `alloc_ptr` has an active `BlitEncoderData`.
    let partial_blit_ptr = unsafe { (*alloc_ptr).encoder_current }.cast::<BlitEncoderData>();
    assert!(!partial_blit_ptr.is_null());
    // SAFETY: `partial_blit_ptr` points to the active `BlitEncoderData`.
    let partial_blit = unsafe { &*partial_blit_ptr };
    assert!(
        partial_blit.deferred_present_copy.is_none(),
        "partial sub-box CopyTextureRegion must NOT populate deferred_present_copy"
    );

    // SAFETY: `raw_list` is open.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
}
