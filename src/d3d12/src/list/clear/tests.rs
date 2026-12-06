//! Unit tests for `BeginRenderPass`, `EndRenderPass`, `DiscardResource`, and inline resolve.

use core::{
    ffi::c_void,
    mem::{ManuallyDrop, align_of, size_of},
    ptr,
    sync::atomic::AtomicBool,
};
use std::sync::{Arc, Mutex};

use dxmt_core::resource::{Texture, TextureAllocationFlags, TextureViewDescriptor};
use dxmt_util::{
    com::{ComObject, S_OK},
    dxgi_consts::DXGI_FORMAT_R8G8B8A8_UNORM,
    private_data::PrivateData,
};
use winemetal_sys::Obj;
use winemetal_wire::{
    WMT_LOAD_ACTION_DONT_CARE, WMT_LOAD_ACTION_LOAD, WMT_STORE_ACTION_DONT_CARE,
    WMT_STORE_ACTION_STORE, WMT_TEXTURE_TYPE2D, WMTTextureInfo,
};

use super::{begin_render_pass, clear_render_target_view, discard_resource, end_render_pass};
use crate::{
    abi::{
        list_ops::{
            D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD,
            D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_PRESERVE,
            D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD,
            D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_PRESERVE,
            D3D12_RENDER_PASS_FLAG_BIND_READ_ONLY_DEPTH, D3D12_RENDER_PASS_FLAG_RESUMING_PASS,
            D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS, DiscardRegion, RenderPassBeginningAccess,
            RenderPassBeginningAccessBody, RenderPassDepthStencilDesc, RenderPassEndingAccess,
            RenderPassEndingAccessBody, RenderPassRenderTargetDesc,
        },
        list_state::D3D12_COMMAND_LIST_TYPE_DIRECT,
        objects::D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, HeapProperties, ResourceDesc},
        vtbl::{D3d12CpuDescriptorHandle, ID3D12DescriptorHeapVtbl, ID3D12Resource2Vtbl},
    },
    allocator::{Allocator, cast_allocator, create_command_allocator},
    com::{IID_ID3D12_COMMAND_ALLOCATOR, IID_ID3D12_GRAPHICS_COMMAND_LIST, release_com},
    descriptor_heap::{EmbeddedDescriptorHandle, Heap, RenderTargetDesc},
    encoder::{EncoderData, EncoderType, RenderEncoderData, TextureViewRef},
    list::{
        DrawCallStatus, LIST_VTBL, List,
        state::{self, close, create_command_list},
    },
    resource::Resource,
};

fn make_test_texture(pixel_format: u32, sample_count: u32) -> Arc<Texture> {
    let info = WMTTextureInfo {
        pixel_format,
        width: 64,
        height: 64,
        depth: 1,
        array_length: 1,
        bits: (WMT_TEXTURE_TYPE2D & 0xff) | (1 << 8) | ((sample_count & 0xff) << 16),
        options: 0,
        flags: 0,
        mach_port: 0,
        gpu_resource_id: 0,
    };
    // SAFETY: `crate::tests` stubs `NSObject_retain`/`NSObject_release` for test `Obj` handles.
    let obj = unsafe { Obj::adopt(1) }.expect("non-zero fake handle");
    let tex = Arc::new(Texture::new(info, &obj));
    let alloc = tex.allocate(TextureAllocationFlags::SHARED);
    let _ = tex.rename(alloc);
    tex
}

fn make_test_texture_resource(
    tex: Arc<Texture>,
    array_size: u16,
    mip_levels: u16,
) -> Box<Resource> {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12Resource2Vtbl` and consists of non-null
    // function pointers; tests never dispatch through `Resource::vtbl`.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    Box::new(Resource {
        vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: Some(tex),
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
            depth_or_array_size: array_size,
            mip_levels,
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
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

fn make_rt_heap(entries: Vec<RenderTargetDesc>) -> Box<Heap> {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12DescriptorHeapVtbl` and consists of non-null
    // function pointers; tests never dispatch through heap vtable slots.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12DescriptorHeapVtbl>() };
    Box::new(Heap {
        vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        heap_type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        num_descriptors: u32::try_from(entries.len()).unwrap_or(0),
        flags: 0,
        gpu_buffer: None,
        gpu_mapped_ptr: ptr::null_mut(),
        gpu_base_address: 0,
        cpu_words_ptr: ptr::null_mut(),
        has_cpu_descriptors: AtomicBool::new(false),
        cpu_descriptors: Mutex::new(Vec::new()),
        samplers: Mutex::new(Vec::new()),
        render_targets: Mutex::new(entries),
    })
}

fn new_recording_list() -> (*mut c_void, *mut Allocator, *mut c_void, *mut List) {
    let alloc_iid = IID_ID3D12_COMMAND_ALLOCATOR;
    let mut raw_alloc: *mut c_void = ptr::null_mut();
    // SAFETY: `alloc_iid` and `raw_alloc` are valid out-parameters for test creation.
    let hr = unsafe {
        create_command_allocator(
            ptr::null_mut(),
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            (&raw const alloc_iid).cast(),
            &raw mut raw_alloc,
        )
    };
    assert_eq!(hr, S_OK);
    // SAFETY: `raw_alloc` was created by `create_command_allocator`.
    let alloc = unsafe { cast_allocator(raw_alloc) }.expect("valid Allocator pointer");

    let list_iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_list: *mut c_void = ptr::null_mut();
    // SAFETY: `raw_alloc`, `list_iid`, and `raw_list` are valid test pointers.
    let hr = unsafe {
        create_command_list(
            ptr::null_mut(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            raw_alloc,
            ptr::null_mut(),
            (&raw const list_iid).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);
    let list_ptr = raw_list.cast::<List>();
    (raw_alloc, alloc, raw_list, list_ptr)
}

fn begin_access(access_type: u32) -> RenderPassBeginningAccess {
    RenderPassBeginningAccess {
        r#type: access_type,
        access: RenderPassBeginningAccessBody {
            // SAFETY: `RenderPassBeginningAccessBody` is a C union; zeroed storage is valid
            // when `r#type != CLEAR`.
            clear: ManuallyDrop::new(unsafe { core::mem::zeroed() }),
        },
    }
}

fn end_access(access_type: u32) -> RenderPassEndingAccess {
    RenderPassEndingAccess {
        r#type: access_type,
        access: RenderPassEndingAccessBody {
            // SAFETY: `RenderPassEndingAccessBody` is a C union; zeroed storage is valid when
            // `r#type != RESOLVE`.
            resolve: ManuallyDrop::new(unsafe { core::mem::zeroed() }),
        },
    }
}

#[test]
fn begin_and_end_render_pass_handle_discard_and_ro_dsv() {
    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    let rtv_tex = make_test_texture(70, 1);
    let dsv_tex = make_test_texture(260, 1);
    let dsv_ptr = Arc::as_ptr(&dsv_tex).cast::<c_void>();

    let rtv_key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let dsv_key = TextureViewDescriptor {
        format: 260,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();

    let heap = make_rt_heap(vec![
        RenderTargetDesc {
            texture: Some(Arc::clone(&rtv_tex)),
            view: rtv_key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(Arc::clone(&dsv_tex)),
            view: dsv_key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
    ]);
    let rtv_handle: D3d12CpuDescriptorHandle = EmbeddedDescriptorHandle::pack(&raw const *heap, 0);
    let dsv_handle: D3d12CpuDescriptorHandle = EmbeddedDescriptorHandle::pack(&raw const *heap, 1);

    let rt_desc = RenderPassRenderTargetDesc {
        cpu_descriptor: rtv_handle,
        beginning_access: begin_access(D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD),
        ending_access: end_access(D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD),
    };
    let ds_desc = RenderPassDepthStencilDesc {
        cpu_descriptor: dsv_handle,
        depth_beginning_access: begin_access(D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD),
        stencil_beginning_access: begin_access(D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_PRESERVE),
        depth_ending_access: end_access(D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD),
        stencil_ending_access: end_access(D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_PRESERVE),
    };

    // Pass 1: RESUMING | SUSPENDING | BIND_READ_ONLY_DEPTH suppresses both beginning and ending
    // DISCARD while marking depth read-only.
    // SAFETY: `raw_list`, `&rt_desc`, and `&ds_desc` are valid test pointers.
    unsafe {
        begin_render_pass(
            raw_list,
            1,
            (&raw const rt_desc).cast(),
            (&raw const ds_desc).cast(),
            D3D12_RENDER_PASS_FLAG_RESUMING_PASS
                | D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS
                | D3D12_RENDER_PASS_FLAG_BIND_READ_ONLY_DEPTH,
        );
    }
    // SAFETY: `list_ptr` is live until `release_com`.
    let list = unsafe { &*list_ptr };
    assert!(list.render_pass_state.active);
    assert_eq!(
        list.render_pass_state.color_load_override[0],
        WMT_LOAD_ACTION_LOAD
    );
    assert_eq!(
        list.render_pass_state.depth_load_override,
        WMT_LOAD_ACTION_LOAD
    );
    assert_eq!(list.render_pass_state.color_ending_discard, 0);
    assert_eq!(list.render_pass_state.dsv_ending_discard, 0);
    assert_eq!(
        list.render_pass.depth.store_action,
        WMT_STORE_ACTION_DONT_CARE
    );
    assert_eq!(list.render_pass.dsv_readonly_flags & 1, 1);
    let ro_writes = &list.render_pass.base.writes[..usize::from(list.render_pass.base.write_count)];
    assert!(!ro_writes.contains(&dsv_ptr));
    assert_eq!(list.render_pass.dsv_read, dsv_ptr);

    // SAFETY: `raw_list` is valid for ending the active render pass.
    unsafe { end_render_pass(raw_list) };

    // Pass 2: normal flags enable beginning and ending DISCARD; simulate an active draw pass.
    // SAFETY: `raw_list`, `&rt_desc`, and `&ds_desc` are valid test pointers.
    unsafe {
        begin_render_pass(
            raw_list,
            1,
            (&raw const rt_desc).cast(),
            (&raw const ds_desc).cast(),
            0,
        );
    }
    // SAFETY: `list_ptr` and `alloc_ptr` are valid until closed/released.
    let list_mut = unsafe { &mut *list_ptr };
    // SAFETY: `alloc_ptr` is valid for the duration of recording.
    let alloc = unsafe { &mut *alloc_ptr };
    assert_eq!(
        list_mut.render_pass_state.color_load_override[0],
        WMT_LOAD_ACTION_DONT_CARE
    );
    assert_eq!(
        list_mut.render_pass_state.depth_load_override,
        WMT_LOAD_ACTION_DONT_CARE
    );
    assert_eq!(
        list_mut.render_pass_state.stencil_load_override,
        WMT_LOAD_ACTION_LOAD
    );
    assert_eq!(list_mut.render_pass_state.color_ending_discard, 1);
    assert_eq!(list_mut.render_pass_state.dsv_ending_discard, 1);

    let r_ptr = alloc
        .allocate_cpu_heap(
            size_of::<RenderEncoderData>(),
            align_of::<RenderEncoderData>(),
        )
        .cast::<c_void>()
        .cast::<RenderEncoderData>();
    assert!(!r_ptr.is_null());
    let mut r_pass = List::empty_render_pass();
    r_pass.base = EncoderData::new(EncoderType::Render, 0);
    r_pass.colors[0].attachment = TextureViewRef::from_texture(&rtv_tex, rtv_key);
    r_pass.colors[0].store_action = WMT_STORE_ACTION_STORE;
    r_pass.depth.attachment = TextureViewRef::from_texture(&dsv_tex, dsv_key);
    r_pass.depth.store_action = WMT_STORE_ACTION_STORE;
    r_pass.stencil.attachment = TextureViewRef::from_texture(&dsv_tex, dsv_key);
    r_pass.stencil.store_action = WMT_STORE_ACTION_STORE;
    // SAFETY: `r_ptr` points to aligned writable CPU heap memory.
    unsafe { ptr::write(r_ptr, r_pass) };
    alloc.encoder_current = r_ptr.cast::<EncoderData>();
    list_mut.inside_render_pass = true;

    // SAFETY: `raw_list` is valid for ending the active render pass.
    unsafe { end_render_pass(raw_list) };
    // SAFETY: `r_ptr` remains valid in `alloc`'s CPU heap.
    let r_after = unsafe { &*r_ptr };
    assert_eq!(r_after.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(r_after.depth.store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(r_after.stencil.store_action, WMT_STORE_ACTION_STORE);
    // SAFETY: `list_ptr` remains valid.
    let list_after = unsafe { &*list_ptr };
    assert!(!list_after.render_pass_state.active);
    assert!(!list_after.inside_render_pass);
    // SAFETY: `alloc_ptr` remains valid.
    assert!(unsafe { &*alloc_ptr }.encoder_current.is_null());

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn discard_resource_records_and_purges_on_clear() {
    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    let tex = make_test_texture(70, 1);
    let tex_ptr = Arc::as_ptr(&tex).cast::<c_void>();
    let mut res = make_test_texture_resource(Arc::clone(&tex), 2, 2);

    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let heap = make_rt_heap(vec![RenderTargetDesc {
        texture: Some(Arc::clone(&tex)),
        view: key,
        width: 64,
        height: 64,
        depth_plane: 0,
        render_target_array_length: 1,
        flags: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    }]);
    let rtv_handle: D3d12CpuDescriptorHandle = EmbeddedDescriptorHandle::pack(&raw const *heap, 0);

    // Partial rect region (`num_rects != 0`) must be ignored.
    let bad_region = DiscardRegion {
        num_rects: 1,
        rects: ptr::null(),
        first_subresource: 0,
        num_subresources: 1,
    };
    let res_ptr: *mut c_void = (&raw mut *res).cast();
    // SAFETY: `raw_list`, `res_ptr`, and `&bad_region` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, (&raw const bad_region).cast()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());

    // Subresource range (mip 1 slice 1 = index 3 for mip_levels=2) is expanded cleanly.
    let good_region = DiscardRegion {
        num_rects: 0,
        rects: ptr::null(),
        first_subresource: 3,
        num_subresources: 1,
    };
    // SAFETY: `raw_list`, `res_ptr`, and `&good_region` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, (&raw const good_region).cast()) };
    // SAFETY: `list_ptr` and `alloc_ptr` are live for the test.
    let list = unsafe { &*list_ptr };
    assert_eq!(list.discarded_resources.len(), 1);
    assert_eq!(list.discarded_resources[0].tex_ptr, tex_ptr);
    assert_eq!(list.discarded_resources[0].mip, 1);
    assert_eq!(list.discarded_resources[0].slice, 1);
    assert!(!list.discarded_resources[0].all);
    // SAFETY: `alloc_ptr` is valid while recording.
    assert!(unsafe { &*alloc_ptr }.discard_tracking);

    // Clearing the resource purges its pending discarded entries so the clear is not lost.
    let clear_color = [0.25_f32, 0.5, 0.75, 1.0];
    // SAFETY: `raw_list` and `clear_color.as_ptr()` are valid test pointers.
    unsafe { clear_render_target_view(raw_list, rtv_handle, clear_color.as_ptr(), 0, ptr::null()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn discard_resource_region_respects_subresource_bounds_and_open_pass() {
    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    let tex = make_test_texture(70, 1);
    let tex_ptr = Arc::as_ptr(&tex).cast::<c_void>();
    // 1 mip x 128 slices = 128 total subresources.
    let mut res = make_test_texture_resource(Arc::clone(&tex), 128, 1);
    let res_ptr: *mut c_void = (&raw mut *res).cast();

    // Partial region (> 64 subresources, < total) must NOT widen to `all: true`.
    let partial_large = DiscardRegion {
        num_rects: 0,
        rects: ptr::null(),
        first_subresource: 0,
        num_subresources: 65,
    };
    // SAFETY: `raw_list`, `res_ptr`, and `&partial_large` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, (&raw const partial_large).cast()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());
    // SAFETY: `alloc_ptr` is valid while recording.
    assert!(!unsafe { &*alloc_ptr }.discard_tracking);

    // Non-zero `first_subresource` (> 64 subresources) also must NOT widen to `all: true`.
    let offset_large = DiscardRegion {
        num_rects: 0,
        rects: ptr::null(),
        first_subresource: 1,
        num_subresources: 127,
    };
    // SAFETY: `raw_list`, `res_ptr`, and `&offset_large` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, (&raw const offset_large).cast()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());

    // Planar format (D24_UNORM_S8_UINT = 45, 2 planes x 64 slices = 128 total) counts planes too.
    let mut dsv_res = make_test_texture_resource(Arc::clone(&tex), 64, 1);
    dsv_res.desc.format = 45;
    let dsv_res_ptr: *mut c_void = (&raw mut *dsv_res).cast();
    // SAFETY: `raw_list`, `dsv_res_ptr`, and `&partial_large` are valid test pointers.
    unsafe { discard_resource(raw_list, dsv_res_ptr, (&raw const partial_large).cast()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());

    // Full range (`first == 0 && count >= total`) sets `all: true`.
    let full_large = DiscardRegion {
        num_rects: 0,
        rects: ptr::null(),
        first_subresource: 0,
        num_subresources: 128,
    };
    // SAFETY: `raw_list`, `res_ptr`, and `&full_large` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, (&raw const full_large).cast()) };
    // SAFETY: `list_ptr` is live for the test.
    let entries = &unsafe { &*list_ptr }.discarded_resources;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tex_ptr, tex_ptr);
    assert!(entries[0].all);

    // Discarding a resource currently bound in an active open render pass must skip recording.
    // SAFETY: `list_ptr` is mutable and exclusive to this test.
    let list_mut = unsafe { &mut *list_ptr };
    list_mut.discarded_resources.clear();
    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    list_mut.render_pass_state.active = true;
    list_mut.render_pass.colors[0].attachment = TextureViewRef::from_texture(&tex, key);
    list_mut.inside_render_pass = true;
    // SAFETY: `alloc_ptr` is valid while recording.
    let alloc = unsafe { &mut *alloc_ptr };
    let r_ptr = alloc
        .allocate_cpu_heap(
            size_of::<RenderEncoderData>(),
            align_of::<RenderEncoderData>(),
        )
        .cast::<c_void>()
        .cast::<RenderEncoderData>();
    assert!(!r_ptr.is_null());
    let mut r_pass = List::empty_render_pass();
    r_pass.base = EncoderData::new(EncoderType::Render, 0);
    r_pass.colors[0].attachment = TextureViewRef::from_texture(&tex, key);
    // SAFETY: `r_ptr` points to aligned writable CPU heap memory.
    unsafe { ptr::write(r_ptr, r_pass) };
    alloc.encoder_current = r_ptr.cast::<EncoderData>();

    // SAFETY: `raw_list` and `res_ptr` are valid test pointers.
    unsafe { discard_resource(raw_list, res_ptr, ptr::null()) };
    // SAFETY: `list_ptr` is live for the test.
    assert!(unsafe { &*list_ptr }.discarded_resources.is_empty());
    // SAFETY: `list_ptr` is mutable and exclusive to this test.
    unsafe { &mut *list_ptr }.render_pass_state.active = false;

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

fn bind_dummy_graphics_pso(raw_list: *mut c_void) {
    use crate::{abi::vtbl::ID3D12PipelineStateVtbl, pipeline::graphics::Graphics};

    // SAFETY: `LIST_VTBL` is larger than `ID3D12PipelineStateVtbl`.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12PipelineStateVtbl>() };
    // SAFETY: fake non-zero `MTLRenderPipelineState` handle (`NSObject_release` is stubbed).
    let pso = unsafe { Obj::adopt(1) };
    let leaked = Box::leak(Graphics::new_dummy(vtbl, pso));
    // SAFETY: `raw_list` is a live `List`.
    unsafe { (*raw_list.cast::<List>()).pso_graphics = (&raw const *leaked).cast() };
}

#[test]
fn discard_resource_downgrades_closed_encoder_last_store_to_dont_care() {
    use winemetal_wire::WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE;

    use crate::list::draw::pre_draw_with_options;

    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    bind_dummy_graphics_pso(raw_list);
    let tex_a = make_test_texture(70, 1);
    let tex_b = make_test_texture(70, 1);
    let dsv_tex = make_test_texture(260, 1);
    let res_a = make_test_texture_resource(Arc::clone(&tex_a), 1, 1);
    let res_b = make_test_texture_resource(Arc::clone(&tex_b), 1, 1);
    let dsv_res = make_test_texture_resource(Arc::clone(&dsv_tex), 1, 1);

    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let dsv_key = TextureViewDescriptor {
        format: 260,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let rtv_heap = make_rt_heap(vec![
        RenderTargetDesc {
            texture: Some(tex_a),
            view: key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(tex_b),
            view: key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(dsv_tex),
            view: dsv_key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
    ]);
    let rtv_a = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 0);
    let rtv_b = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 1);
    let dsv_handle = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 2);

    // 1. OMSetRenderTargets(A, DSV) -> Draw -> OMSetRenderTargets(B) (closes pass1 into encoder_last).
    // SAFETY: `raw_list`, `rtv_a`, and `dsv_handle` are valid.
    unsafe {
        state::om_set_render_targets(
            raw_list,
            1,
            (&raw const rtv_a).cast(),
            0,
            (&raw const dsv_handle).cast(),
        );
    }
    // SAFETY: `list_ptr` is live.
    let list = unsafe { &mut *list_ptr };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 1.
    let pass1 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass1.is_null());
    // SAFETY: `pass1` is valid in CPU heap.
    unsafe { (*pass1).dsv_planar_flags = 3 };
    // SAFETY: `pass1` is valid in CPU heap.
    unsafe { (*pass1).depth.store_action = WMT_STORE_ACTION_STORE };
    // SAFETY: `pass1` is valid in CPU heap.
    unsafe { (*pass1).stencil.store_action = WMT_STORE_ACTION_STORE };
    // SAFETY: `raw_list` and `rtv_b` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_b).cast(), 0, ptr::null()) };
    // SAFETY: `alloc_ptr` has `encoder_last == pass1`.
    assert!(unsafe { (*alloc_ptr).encoder_current }.is_null());

    // 2. DiscardResource(A) and DiscardResource(DSV) downgrade closed pass1 store_actions -> DONT_CARE
    //    and set `dsv_explicit_discard` for both depth and stencil.
    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };
    // SAFETY: `raw_list` and `dsv_res` are valid.
    unsafe {
        discard_resource(
            raw_list,
            (&raw const *dsv_res).cast_mut().cast(),
            ptr::null(),
        );
    }
    // SAFETY: `pass1` remains valid in CPU heap.
    let pass1_ref = unsafe { &*pass1 };
    assert_eq!(pass1_ref.colors[0].store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass1_ref.depth.store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass1_ref.stencil.store_action, WMT_STORE_ACTION_DONT_CARE);
    assert_eq!(pass1_ref.dsv_explicit_discard & 3, 3);

    // 3. STORE_AND_MULTISAMPLE_RESOLVE downgrades to MULTISAMPLE_RESOLVE (dropping MSAA store while
    //    preserving the resolve), and plain MULTISAMPLE_RESOLVE is left untouched.
    // SAFETY: `list_ptr` is live.
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 2.
    let pass2 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    // SAFETY: `pass2` is valid.
    unsafe { (*pass2).colors[0].store_action = WMT_STORE_ACTION_STORE_AND_MULTISAMPLE_RESOLVE };
    // SAFETY: `alloc_ptr` is valid.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    // SAFETY: `raw_list` and `res_b` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_b).cast_mut().cast(), ptr::null()) };
    // SAFETY: `pass2` remains valid in CPU heap.
    let pass2_store = unsafe { (*pass2).colors[0].store_action };
    assert_eq!(
        pass2_store,
        winemetal_wire::WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
    );
    // SAFETY: `raw_list` and `res_b` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_b).cast_mut().cast(), ptr::null()) };
    // SAFETY: `pass2` remains valid in CPU heap.
    let pass2_store_after = unsafe { (*pass2).colors[0].store_action };
    assert_eq!(
        pass2_store_after,
        winemetal_wire::WMT_STORE_ACTION_MULTISAMPLE_RESOLVE
    );

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn clear_uav_2d_uses_8x8x1_threadgroup_and_batches_in_concurrent_compute() {
    use core::ffi::CStr;

    use dxmt_core::{
        library::{ClearUav, Library, ResourceAccess, SimpleCommandContext},
        resource::{Buffer, BufferViewKey, TextureViewKey},
    };
    use winemetal_wire::{
        WMT_COMPUTE_COMMAND_DISPATCH_THREADS, WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
        WMT_COMPUTE_COMMAND_SET_PSO, WMTScissorRect, WMTSize, WMTViewport, WmtcmdBase,
        WmtcmdComputeSetpso,
    };

    use super::clear_unordered_access_view_float;
    use crate::{
        abi::{objects::D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, vtbl::D3d12GpuDescriptorHandle},
        descriptor_heap::ShaderVisibleDescriptor,
        encoder::ComputeEncoderData,
    };

    struct DummyCtx;
    impl SimpleCommandContext for DummyCtx {
        fn compute_pipeline(&mut self, _name: &CStr) -> Option<Obj> {
            // SAFETY: fake non-zero `MTLComputePipelineState` handle (`NSObject_release` is stubbed).
            unsafe { Obj::adopt(1) }
        }
        fn start_compute_pass(&mut self) {}
        fn end_pass(&mut self) {}
        fn set_compute_pso(&mut self, _pso: &Obj, _threadgroup_size: WMTSize) {}
        fn dispatch(&mut self, _size: WMTSize) {}
        fn set_compute_texture(
            &mut self,
            _index: u32,
            _texture: &Arc<Texture>,
            _view: TextureViewKey,
            _access: ResourceAccess,
        ) {
        }
        fn set_compute_texel_buffer(
            &mut self,
            _index: u32,
            _buffer: &Arc<Buffer>,
            _view: BufferViewKey,
            _access: ResourceAccess,
        ) {
        }
        fn set_compute_buffer(
            &mut self,
            _index: u32,
            _buffer: &Arc<Buffer>,
            _offset: u32,
            _length: u32,
            _access: ResourceAccess,
        ) {
        }
        fn set_compute_bytes(&mut self, _index: u32, _bytes: &[u8]) {}
        fn default_library(&self) -> &Library {
            unreachable!("DummyCtx does not provide a default library")
        }
        fn start_render_pass(&mut self) {}
        fn set_color_attachment(
            &mut self,
            _index: u32,
            _texture: &Arc<Texture>,
            _view: TextureViewKey,
            _depth_plane: u32,
        ) {
        }
        fn set_depth_stencil_attachment(
            &mut self,
            _texture: &Arc<Texture>,
            _view: TextureViewKey,
            _dsv_flag: u32,
        ) {
        }
        fn set_render_pso(&mut self, _pso: &Obj) {}
        fn set_viewport(&mut self, _viewport: WMTViewport) {}
        fn set_depth_stencil_state(&mut self, _state: &Obj) {}
        fn set_scissor_rect(&mut self, _rect: WMTScissorRect) {}
        fn set_stencil_reference(&mut self, _stencil_ref: u8) {}
        fn set_fragment_bytes(&mut self, _index: u32, _bytes: &[u8]) {}
        fn draw(
            &mut self,
            _primitive: u8,
            _vertex_start: u32,
            _vertex_count: u32,
            _base_instance: i32,
            _instance_count: u32,
        ) {
        }
    }

    let (raw_alloc, alloc_ptr, raw_list, _list_ptr) = new_recording_list();
    // SAFETY: `alloc_ptr` is live.
    unsafe { (*alloc_ptr).clear_uav = Some(ClearUav::new(&mut DummyCtx)) };

    let tex_a = make_test_texture(70, 1);
    let tex_b = make_test_texture(70, 1);
    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    // SAFETY: `LIST_VTBL` is larger than `ID3D12DescriptorHeapVtbl`.
    let heap_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12DescriptorHeapVtbl>() };
    let uav_heap = Box::new(Heap {
        vtbl: heap_vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        heap_type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        num_descriptors: 2,
        flags: 0,
        gpu_buffer: None,
        gpu_mapped_ptr: ptr::null_mut(),
        gpu_base_address: 0,
        cpu_words_ptr: ptr::null_mut(),
        has_cpu_descriptors: AtomicBool::new(false),
        cpu_descriptors: Mutex::new(vec![
            ShaderVisibleDescriptor::UavTexture {
                texture: Some(Arc::clone(&tex_a)),
                view: key,
            },
            ShaderVisibleDescriptor::UavTexture {
                texture: Some(Arc::clone(&tex_b)),
                view: key,
            },
        ]),
        samplers: Mutex::new(Vec::new()),
        render_targets: Mutex::new(Vec::new()),
    });
    let h_a = EmbeddedDescriptorHandle::pack(&raw const *uav_heap, 0);
    let h_b = EmbeddedDescriptorHandle::pack(&raw const *uav_heap, 1);
    let dummy_gpu = D3d12GpuDescriptorHandle { ptr: 0 };
    let color = [1.0f32, 0.25, 0.5, 1.0];

    // SAFETY: pointers are live test objects.
    unsafe {
        clear_unordered_access_view_float(
            raw_list,
            dummy_gpu,
            h_a,
            ptr::null_mut(),
            color.as_ptr(),
            0,
            ptr::null(),
        );
    }
    // SAFETY: pointers are live test objects.
    unsafe {
        clear_unordered_access_view_float(
            raw_list,
            dummy_gpu,
            h_b,
            ptr::null_mut(),
            color.as_ptr(),
            0,
            ptr::null(),
        );
    }
    // SAFETY: `alloc_ptr` is live.
    let enc_ptr = unsafe { (*alloc_ptr).encoder_current };
    assert!(!enc_ptr.is_null());
    // SAFETY: `enc_ptr` is an active `ComputeEncoderData`.
    let compute = unsafe { &*enc_ptr.cast::<ComputeEncoderData>() };
    let mut dispatches = 0usize;
    let mut barriers = 0usize;
    let mut psos = Vec::new();
    let mut cur = compute.cmd_head.next.ptr as *const WmtcmdBase;
    while !cur.is_null() {
        // SAFETY: `cur` is allocated in `alloc_ptr` CPU heap.
        let base = unsafe { *cur };
        match base.r#type {
            WMT_COMPUTE_COMMAND_SET_PSO => {
                // SAFETY: `r#type == SET_PSO`.
                let set = unsafe { &*cur.cast::<WmtcmdComputeSetpso>() };
                psos.push(set.threadgroup_size);
            }
            WMT_COMPUTE_COMMAND_DISPATCH_THREADS => dispatches += 1,
            WMT_COMPUTE_COMMAND_MEMORY_BARRIER => barriers += 1,
            _ => {}
        }
        cur = base.next.ptr as *const WmtcmdBase;
    }
    assert_eq!(dispatches, 2);
    assert_eq!(barriers, 0);
    assert_eq!(psos.len(), 2);
    for tg in psos {
        assert_eq!(tg.width, 8);
        assert_eq!(tg.height, 8);
        assert_eq!(tg.depth, 1);
    }

    // A third clear targeting `tex_a` (already written in this encoder) must emit a memory barrier
    // while still staying in the same compute encoder.
    // SAFETY: pointers are live test objects.
    unsafe {
        clear_unordered_access_view_float(
            raw_list,
            dummy_gpu,
            h_a,
            ptr::null_mut(),
            color.as_ptr(),
            0,
            ptr::null(),
        );
    }
    // SAFETY: `alloc_ptr` is live.
    let current_enc = unsafe { (*alloc_ptr).encoder_current };
    assert_eq!(current_enc, enc_ptr);
    let mut barriers_after = 0usize;
    let mut cur = compute.cmd_head.next.ptr as *const WmtcmdBase;
    while !cur.is_null() {
        // SAFETY: `cur` is allocated in `alloc_ptr` CPU heap.
        let base = unsafe { *cur };
        if base.r#type == WMT_COMPUTE_COMMAND_MEMORY_BARRIER {
            barriers_after += 1;
        }
        cur = base.next.ptr as *const WmtcmdBase;
    }
    assert_eq!(
        barriers_after, 1,
        "clearing same texture again in reused compute encoder must emit compute_memory_barrier"
    );

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn discard_resource_inside_active_om_render_pass_is_noop() {
    use crate::list::draw::pre_draw_with_options;

    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    bind_dummy_graphics_pso(raw_list);
    let tex_a = make_test_texture(70, 1);
    let tex_b = make_test_texture(70, 1);
    let res_a = make_test_texture_resource(Arc::clone(&tex_a), 1, 1);

    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let rtv_heap = make_rt_heap(vec![
        RenderTargetDesc {
            texture: Some(tex_a),
            view: key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(tex_b),
            view: key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
    ]);
    let rtvs = [
        EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 0),
        EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 1),
    ];

    // 1. Open an active multi-RT render pass binding [rtv_a, rtv_b].
    // SAFETY: `raw_list` and `rtvs` are valid.
    unsafe { state::om_set_render_targets(raw_list, 2, rtvs.as_ptr().cast(), 0, ptr::null()) };
    // SAFETY: `list_ptr` is live.
    let list = unsafe { &mut *list_ptr };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 1 as open `encoder_current`.
    let pass1 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass1.is_null());

    assert!(!list.render_pass_state.active);
    assert!(list.inside_render_pass);

    // 2. DiscardResource(A) while pass1 is still active (`inside_render_pass == true`,
    //    `encoder_current == pass1`) must be a no-op: keep STORE, keep pass1 open, and do not
    //    push into `list.discarded_resources`.
    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };

    // SAFETY: `pass1` remains valid in CPU heap.
    let pass1_ref = unsafe { &*pass1 };
    assert_eq!(
        pass1_ref.colors[0].store_action, WMT_STORE_ACTION_STORE,
        "RT0 (res_a) store_action must stay STORE inside active OMSetRenderTargets pass"
    );
    assert_eq!(pass1_ref.colors[1].store_action, WMT_STORE_ACTION_STORE);
    // SAFETY: `alloc_ptr` is live.
    assert_eq!(unsafe { (*alloc_ptr).encoder_current }, pass1.cast());
    assert!(list.inside_render_pass);
    assert!(list.discarded_resources.is_empty());

    // 3. Subsequent draw continues in pass1 rather than opening a split pass with DONT_CARE.
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` still holds pass1.
    assert_eq!(unsafe { (*alloc_ptr).encoder_current }, pass1.cast());

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` holds one refcount.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn allocator_drops_null_sentinel_folds_leading_clear_and_clears_writes_unknown() {
    use crate::encoder::EncoderType;

    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    let rtv_tex = make_test_texture(87, 1);
    let dsv_tex = make_test_texture(45, 1);
    let rtv_key = TextureViewDescriptor {
        format: 87,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let dsv_key = TextureViewDescriptor {
        format: 45,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let heap = make_rt_heap(vec![
        RenderTargetDesc {
            texture: Some(Arc::clone(&rtv_tex)),
            view: rtv_key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(Arc::clone(&dsv_tex)),
            view: dsv_key,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
    ]);
    let rtv_handle = EmbeddedDescriptorHandle::pack(&raw const *heap, 0);

    // 1. Leading clear at index 0 (no Null sentinel precedes it) folds cleanly into draw pass
    //    and updates `submission.entry` to point directly to `Render`.
    bind_dummy_graphics_pso(raw_list);
    let color = [0.25f32, 0.5, 0.75, 1.0];
    // SAFETY: `raw_list`, `rtv_handle`, and `color` are valid test pointers.
    unsafe {
        clear_render_target_view(raw_list, rtv_handle, color.as_ptr(), 0, ptr::null());
    }
    // SAFETY: `raw_list` and `rtv_handle` are valid test pointers.
    unsafe {
        state::om_set_render_targets(raw_list, 1, (&raw const rtv_handle).cast(), 0, ptr::null());
    }
    // SAFETY: `list_ptr` is live and recording.
    let list_mut = unsafe { &mut *list_ptr };
    assert_eq!(
        crate::list::draw::pre_draw_with_options(list_mut, true, false),
        crate::list::DrawCallStatus::Valid
    );
    // SAFETY: `raw_list` is recording.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `list_ptr` is valid.
    let list = unsafe { &*list_ptr };
    let first = list.submission.entry;
    assert!(!first.is_null(), "submission entry must point to Render");
    // SAFETY: `first` points to the live `RenderEncoderData` in `Allocator`.
    let first_ref = unsafe { &*first };
    assert_eq!(first_ref.kind, EncoderType::Render);
    assert!(
        first_ref.next.is_null(),
        "leading Clear must be folded with no Null sentinel"
    );
    // SAFETY: `first_ref.kind == Render` guarantees `RenderEncoderData`.
    let first_render = unsafe { &*first.cast::<crate::encoder::RenderEncoderData>() };
    assert_eq!(
        first_render.colors[0].load_action,
        winemetal_wire::WMT_LOAD_ACTION_CLEAR
    );

    // 2. Reset list and test `SimpleCommandContext` (`start_render_pass` + RTV + DSV),
    //    verifying no `Null` sentinel and `writes_unknown = false` with RTV + DSV recorded.
    assert_eq!(
        // SAFETY: `raw_list` and `raw_alloc` are live.
        unsafe { state::reset(raw_list, raw_alloc, ptr::null_mut()) },
        S_OK
    );
    // SAFETY: `alloc_ptr` is live and recording on `raw_list`.
    let alloc = unsafe { &mut *alloc_ptr };
    assert!(
        alloc.encoder_first.is_null(),
        "reset must not push Null sentinel"
    );
    dxmt_core::library::SimpleCommandContext::start_render_pass(alloc);
    dxmt_core::library::SimpleCommandContext::set_color_attachment(alloc, 0, &rtv_tex, rtv_key, 0);
    dxmt_core::library::SimpleCommandContext::set_depth_stencil_attachment(
        alloc, &dsv_tex, dsv_key, 1,
    );
    dxmt_core::library::SimpleCommandContext::end_pass(alloc);
    // SAFETY: `raw_list` is recording.
    assert_eq!(unsafe { close(raw_list) }, S_OK);

    // SAFETY: `list_ptr` is valid until released below.
    let list = unsafe { &*list_ptr };
    let rp_entry = list.submission.entry;
    assert!(!rp_entry.is_null(), "submission entry must point to Render");
    // SAFETY: `rp_entry` points to the live `RenderEncoderData` in `Allocator`.
    let rp_ref = unsafe { &*rp_entry };
    assert_eq!(rp_ref.kind, EncoderType::Render);
    assert!(!rp_ref.writes_unknown);
    assert!(rp_ref.write_count >= 2);
    assert!(rp_ref.next.is_null());

    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn discard_store_walks_past_timestamp_only_blit_but_stops_on_real_blit() {
    use crate::{
        abi::{
            barrier::{
                D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
                ResourceBarrier, ResourceBarrierBody, ResourceTransitionBarrier,
            },
            list_ops::{
                D3D12_QUERY_TYPE_TIMESTAMP, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                TextureCopyLocation, TextureCopyLocationBody,
            },
            vtbl::ID3D12QueryHeapVtbl,
        },
        list::{barrier::resource_barrier, copy, draw::pre_draw_with_options},
        query_heap::{QueryHeap, QueryValues},
    };

    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    bind_dummy_graphics_pso(raw_list);

    let tex_a = make_test_texture(70, 1);
    let tex_dst = make_test_texture(70, 1);
    let res_a = make_test_texture_resource(Arc::clone(&tex_a), 1, 1);
    let res_dst = make_test_texture_resource(Arc::clone(&tex_dst), 1, 1);

    let key = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let rtv_heap = make_rt_heap(vec![RenderTargetDesc {
        texture: Some(tex_a),
        view: key,
        width: 64,
        height: 64,
        depth_plane: 0,
        render_target_array_length: 1,
        flags: 0,
        placed_heap: ptr::null(),
        placed_offset: 0,
        placed_size: 0,
    }]);
    let rtv_a = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 0);

    // SAFETY: `LIST_VTBL` is larger than `ID3D12QueryHeapVtbl`; test never dispatches query slots.
    let qh_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12QueryHeapVtbl>() };
    // SAFETY: dummy non-zero Metal counter sample buffer handle (`NSObject_release` is stubbed).
    let csb = unsafe { Obj::adopt(0xC500) }.expect("csb");
    let mut query_heap = QueryHeap {
        vtbl: qh_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        results: None,
        results_gpu_address: 0,
        count: 8,
        stride: 8,
        counters: vec![csb],
        aliases: Mutex::new(vec![u32::MAX; 8]),
        values: QueryValues::new(8),
    };
    let qh_ptr = (&raw mut query_heap).cast::<c_void>();

    // Case 1: Render(RT0) -> close -> EndQuery(TIMESTAMP) (timestamp_only blit) -> DiscardResource(RT0)
    // must walk past the non-reading timestamp_only blit and downgrade RT0 store_action to DONT_CARE.
    // SAFETY: `raw_list` and `rtv_a` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_a).cast(), 0, ptr::null()) };
    // SAFETY: `list_ptr` is live.
    let list = unsafe { &mut *list_ptr };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 1.
    let pass1 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass1.is_null());
    // SAFETY: `alloc_ptr` is valid.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    list.inside_render_pass = false;

    // SAFETY: `raw_list` and `qh_ptr` are valid.
    unsafe { copy::end_query(raw_list, qh_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 0) };
    // SAFETY: `alloc_ptr` is valid.
    let last_enc_ptr = unsafe { (*alloc_ptr).encoder_last };
    // SAFETY: `last_enc_ptr` points to the `timestamp_only` Blit in CPU heap.
    let last_enc = unsafe { &*last_enc_ptr };
    assert_eq!(last_enc.kind, EncoderType::Blit);
    assert!(last_enc.timestamp_only);

    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };
    let pass1_store =
        // SAFETY: `pass1` remains valid in CPU heap.
        unsafe { (*pass1).colors[0].store_action };
    assert_eq!(
        pass1_store, WMT_STORE_ACTION_DONT_CARE,
        "DiscardResource after EndQuery(TIMESTAMP) must downgrade pass1 store_action to DONT_CARE"
    );

    // Case 2: Render(RT0) -> close -> CopyTextureRegion (real blit) -> DiscardResource(RT0)
    // must keep STORE both while the real blit is open and after it closes.
    list.discarded_resources.clear();
    // SAFETY: `raw_list` and `rtv_a` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_a).cast(), 0, ptr::null()) };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 2.
    let pass2 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass2.is_null());
    assert_ne!(pass2, pass1);
    // SAFETY: `alloc_ptr` is valid.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    list.inside_render_pass = false;

    let src_loc = TextureCopyLocation {
        resource: (&raw const *res_a).cast_mut().cast(),
        r#type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        location: TextureCopyLocationBody {
            subresource_index: 0,
        },
    };
    let dst_loc = TextureCopyLocation {
        resource: (&raw const *res_dst).cast_mut().cast(),
        r#type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        location: TextureCopyLocationBody {
            subresource_index: 0,
        },
    };
    // SAFETY: `raw_list`, `dst_loc`, and `src_loc` are valid.
    unsafe {
        copy::copy_texture_region(
            raw_list,
            (&raw const dst_loc).cast(),
            0,
            0,
            0,
            (&raw const src_loc).cast(),
            ptr::null(),
        );
    }
    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };
    let pass2_open_store =
        // SAFETY: `pass2` remains valid in CPU heap.
        unsafe { (*pass2).colors[0].store_action };
    assert_eq!(
        pass2_open_store, WMT_STORE_ACTION_STORE,
        "DiscardResource after CopyTextureRegion (open blit) must keep STORE"
    );
    // SAFETY: `alloc_ptr` closes the real blit.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };
    let pass2_closed_store =
        // SAFETY: `pass2` remains valid in CPU heap.
        unsafe { (*pass2).colors[0].store_action };
    assert_eq!(
        pass2_closed_store, WMT_STORE_ACTION_STORE,
        "DiscardResource after CopyTextureRegion (closed blit) must keep STORE"
    );

    // Case 3: Render(RT0) -> close -> RT -> SRV barrier -> EndQuery(TIMESTAMP) -> DiscardResource(RT0)
    // must keep STORE because the readable barrier invalidates `last_discardable_render`.
    list.discarded_resources.clear();
    // SAFETY: `raw_list` and `rtv_a` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_a).cast(), 0, ptr::null()) };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 3.
    let pass3 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass3.is_null());
    // SAFETY: `alloc_ptr` is valid.
    unsafe { (*alloc_ptr).invalidate_current_pass() };
    list.inside_render_pass = false;

    let rt_to_srv = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource: (&raw const *res_a).cast_mut().cast(),
                subresource: 0,
                state_before: D3D12_RESOURCE_STATE_RENDER_TARGET,
                state_after: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            }),
        },
    };
    // SAFETY: `raw_list` and `rt_to_srv` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const rt_to_srv).cast()) };
    // SAFETY: `raw_list` and `qh_ptr` are valid.
    unsafe { copy::end_query(raw_list, qh_ptr, D3D12_QUERY_TYPE_TIMESTAMP, 1) };
    // SAFETY: `raw_list` and `res_a` are valid.
    unsafe { discard_resource(raw_list, (&raw const *res_a).cast_mut().cast(), ptr::null()) };
    let pass3_store =
        // SAFETY: `pass3` remains valid in CPU heap.
        unsafe { (*pass3).colors[0].store_action };
    assert_eq!(
        pass3_store, WMT_STORE_ACTION_STORE,
        "DiscardResource after RT->SRV barrier must keep STORE"
    );

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` and `raw_alloc` hold one refcount each.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}

#[test]
fn non_render_invalidation_clears_inside_render_pass_for_discard_resource() {
    use super::clear_depth_stencil_view;
    use crate::list::draw::pre_draw_with_options;

    let (raw_alloc, alloc_ptr, raw_list, list_ptr) = new_recording_list();
    bind_dummy_graphics_pso(raw_list);
    let tex_rt = make_test_texture(70, 1);
    let tex_dsv = make_test_texture(260, 1);
    let res_rt = make_test_texture_resource(Arc::clone(&tex_rt), 1, 1);
    let key_rt = TextureViewDescriptor {
        format: 70,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let key_dsv = TextureViewDescriptor {
        format: 260,
        texture_type: WMT_TEXTURE_TYPE2D,
        first_mip: 0,
        mip_count: 1,
        first_slice: 0,
        array_size: 1,
    }
    .key();
    let rtv_heap = make_rt_heap(vec![
        RenderTargetDesc {
            texture: Some(Arc::clone(&tex_rt)),
            view: key_rt,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
        RenderTargetDesc {
            texture: Some(Arc::clone(&tex_dsv)),
            view: key_dsv,
            width: 64,
            height: 64,
            depth_plane: 0,
            render_target_array_length: 1,
            flags: 0,
            placed_heap: ptr::null(),
            placed_offset: 0,
            placed_size: 0,
        },
    ]);
    let rtv_h = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 0);
    let dsv_h = EmbeddedDescriptorHandle::pack(&raw const *rtv_heap, 1);

    // 1. Open render pass on RT0 (`inside_render_pass == true`), then interrupt with
    //    `ClearDepthStencilView` (unrelated DSV) and verify `inside_render_pass` resets to `false`
    //    so `DiscardResource(RT0)` is NOT skipped by stale `list.render_pass` state.
    // SAFETY: `raw_list` and `rtv_h` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_h).cast(), 0, ptr::null()) };
    // SAFETY: `list_ptr` is live.
    let list = unsafe { &mut *list_ptr };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    assert!(list.inside_render_pass);
    // SAFETY: `alloc_ptr` is recording.
    let pass1 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass1.is_null());

    // SAFETY: `raw_list` and `dsv_h` are valid.
    unsafe { clear_depth_stencil_view(raw_list, dsv_h, 1, 1.0, 0, 0, ptr::null()) };
    assert!(
        !list.inside_render_pass,
        "ClearDepthStencilView must clear stale inside_render_pass"
    );

    // SAFETY: `raw_list` and `res_rt` are valid.
    unsafe {
        discard_resource(
            raw_list,
            (&raw const *res_rt).cast_mut().cast(),
            ptr::null(),
        );
    }
    assert_eq!(
        list.discarded_resources.len(),
        1,
        "DiscardResource(RT0) after ClearDepthStencilView must record discard instead of bailing on stale inside_render_pass"
    );
    // SAFETY: `raw_list` and `rtv_h` are valid.
    unsafe { state::om_set_render_targets(raw_list, 1, (&raw const rtv_h).cast(), 0, ptr::null()) };
    assert_eq!(
        pre_draw_with_options(list, false, false),
        DrawCallStatus::Valid
    );
    // SAFETY: `alloc_ptr` holds pass 2.
    let pass2 = unsafe { (*alloc_ptr).encoder_current.cast::<RenderEncoderData>() };
    assert!(!pass2.is_null());
    assert_ne!(pass2, pass1);
    assert_eq!(
        // SAFETY: `pass2` remains live in `alloc`'s CPU heap.
        unsafe { (*pass2).colors[0].load_action },
        WMT_LOAD_ACTION_DONT_CARE,
        "Subsequent pass after ClearDepthStencilView + DiscardResource must use LOAD_DONT_CARE"
    );

    // SAFETY: `raw_list` is recording.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` holds one refcount.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `raw_alloc` holds one refcount.
    unsafe { release_com::<Allocator>(raw_alloc.cast()) };
}
