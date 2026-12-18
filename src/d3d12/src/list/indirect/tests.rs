use core::{alloc::Layout, ffi::c_void, mem::ManuallyDrop, ptr};
use std::{alloc, sync::Arc};

use dxmt_core::{
    resource::{Buffer, BufferAllocationFlags},
    settings::{Flags, settings},
};
use dxmt_util::{
    com::{ComObject, S_OK},
    private_data::PrivateData,
};
use rustc_hash::FxHashMap;
use winemetal_sys::Obj;
use winemetal_wire::{
    WMT_BARRIER_SCOPE_BUFFERS, WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT,
    WMT_COMPUTE_COMMAND_DISPATCH_THREADS, WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
    WMT_COMPUTE_COMMAND_MEMORY_BARRIER, WMT_COMPUTE_COMMAND_SET_PSO, WMTSize, WmtcmdBase,
    WmtcmdComputeDispatch, WmtcmdComputeDispatchIndirect, WmtcmdComputeMemoryBarrier,
    WmtcmdComputeSetpso,
};

use super::*;
use crate::{
    abi::{
        barrier::{
            D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            ResourceBarrier, ResourceBarrierBody, ResourceTransitionBarrier, ResourceUavBarrier,
        },
        list_state::D3D12_COMMAND_LIST_TYPE_DIRECT,
        pipeline::SampleDesc,
        resource::{D3D12_RESOURCE_DIMENSION_BUFFER, HeapProperties, ResourceDesc},
        vtbl::{
            ID3D12CommandAllocatorVtbl, ID3D12CommandSignatureVtbl, ID3D12PipelineStateVtbl,
            ID3D12Resource2Vtbl,
        },
    },
    allocator::{Allocator, CPU_HEAP_SIZE, GPU_HEAP_SIZE},
    com::{IID_ID3D12_GRAPHICS_COMMAND_LIST, add_ref_com, release_com},
    command_signature::CommandSignature,
    encoder::{ComputeEncoderData, EncoderType},
    list::{
        LIST_VTBL, List,
        barrier::resource_barrier,
        state::{close, create_command_list},
    },
    pipeline::Compute,
    resource::Resource,
};

const CPU_ALIGN: usize = 4096;
const GPU_ALIGN: usize = 16384;

fn new_test_allocator() -> *mut Allocator {
    let cpu_layout = Layout::from_size_align(CPU_HEAP_SIZE, CPU_ALIGN).expect("valid CPU layout");
    let gpu_layout = Layout::from_size_align(GPU_HEAP_SIZE, GPU_ALIGN).expect("valid GPU layout");
    // SAFETY: `cpu_layout` has non-zero size.
    let cpu_heap = unsafe { alloc::alloc(cpu_layout) };
    // SAFETY: `gpu_layout` has non-zero size.
    let gpu_heap = unsafe { alloc::alloc(gpu_layout) };
    assert!(!cpu_heap.is_null());
    assert!(!gpu_heap.is_null());

    // SAFETY: `LIST_VTBL` is larger than `ID3D12CommandAllocatorVtbl` and consists of non-null
    // function pointers; tests never dispatch through allocator vtable slots.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12CommandAllocatorVtbl>() };
    let raw = Box::into_raw(Box::new(Allocator {
        vtbl,
        com: ComObject::new(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        list_type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        spilled_cpu_heap: Vec::with_capacity(4),
        cpu_heap,
        cpu_heap_offset: 0,
        gpu_heap_buffer: None,
        gpu_heap,
        gpu_heap_offset: 0,
        gpu_heap_buffer_address: 0x1000_0000,
        recording: false,
        encoder_first: ptr::null_mut(),
        encoder_last: ptr::null_mut(),
        encoder_current: ptr::null_mut(),
        encoder_count: 0,
        barriers: 0,
        joins: Vec::with_capacity(16),
        group: Vec::with_capacity(16),
        deps: Vec::with_capacity(16),
        covered: Vec::with_capacity(16),
        transitions: Vec::with_capacity(16),
        clears_from: ptr::null_mut(),
        clears: Vec::with_capacity(8),
        kept: Vec::with_capacity(8),
        encoder_lists: Vec::with_capacity(4),
        icb: Vec::new(),
        icb_free: FxHashMap::default(),
        kept_textures: Vec::new(),
        kept_psos: Vec::new(),
        last_kept_pso: 0,
        kept_pso_filter: [0; 64],
        clear_uav: None,
        clear_rtv: None,
        copy_temp_allocator: None,
        copy_temp_version: 0,
        discard_tracking: false,
        discard_purges: Vec::new(),
        last_discardable_render: ptr::null_mut(),
        open_render_hazard: false,
    }));
    // SAFETY: `raw` is a freshly allocated `Allocator`; retain the test caller's public reference.
    unsafe { add_ref_com(raw) };
    raw
}

unsafe fn free_test_allocator(alloc_ptr: *mut Allocator) {
    // SAFETY: `alloc_ptr` was created by `new_test_allocator`.
    let alloc = unsafe { &mut *alloc_ptr };
    let cpu_layout = Layout::from_size_align(CPU_HEAP_SIZE, CPU_ALIGN).expect("valid CPU layout");
    let gpu_layout = Layout::from_size_align(GPU_HEAP_SIZE, GPU_ALIGN).expect("valid GPU layout");
    for spilled in alloc.spilled_cpu_heap.drain(..) {
        if !spilled.is_null() {
            // SAFETY: `spilled` was allocated with `cpu_layout`.
            unsafe { alloc::dealloc(spilled, cpu_layout) };
        }
    }
    if !alloc.cpu_heap.is_null() {
        // SAFETY: `alloc.cpu_heap` was allocated with `cpu_layout`.
        unsafe { alloc::dealloc(alloc.cpu_heap, cpu_layout) };
        alloc.cpu_heap = ptr::null_mut();
    }
    if !alloc.gpu_heap.is_null() {
        // SAFETY: `alloc.gpu_heap` was allocated with `gpu_layout`.
        unsafe { alloc::dealloc(alloc.gpu_heap, gpu_layout) };
        alloc.gpu_heap = ptr::null_mut();
    }
    alloc.encoder_lists.clear();
    // SAFETY: release the test caller's public reference acquired in `new_test_allocator`.
    unsafe { release_com(alloc_ptr) };
}

fn new_test_compute_pso() -> Compute {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12PipelineStateVtbl` and consists of non-null
    // function pointers; tests never dispatch through PSO vtable slots.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12PipelineStateVtbl>() };
    // SAFETY: `crate::tests` provides no-op `NSObject_retain`/`NSObject_release` stubs.
    let pso = unsafe { Obj::adopt(0x5500) };
    Compute {
        vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        is_compute: true,
        desc_hash: 0,
        cached_desc_hash: None,
        pso,
        threadgroup_size: WMTSize {
            width: 4,
            height: 1,
            depth: 1,
        },
        icb_recipe: None,
    }
}

fn new_test_dispatch_signature(byte_stride: u32, update_root_arguments: bool) -> CommandSignature {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12CommandSignatureVtbl` and consists of non-null
    // function pointers; tests never dispatch through command-signature vtable slots.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12CommandSignatureVtbl>() };
    CommandSignature {
        vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        command_type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
        update_root_arguments,
        update_vertex_buffers: false,
        update_index_buffer: false,
        byte_stride,
        render_resolver: None,
        compute_resolver: None,
    }
}

fn new_test_buffer_resource(dev: &Obj, len: u64) -> Box<Resource> {
    // SAFETY: `LIST_VTBL` is larger than `ID3D12Resource2Vtbl` and consists of non-null
    // function pointers; tests never dispatch through `Resource::vtbl`.
    let vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12Resource2Vtbl>() };
    let buf = Arc::new(Buffer::new(len, dev));
    let alloc = buf.allocate(BufferAllocationFlags::empty());
    let _ = buf.rename(alloc);
    Box::new(Resource {
        vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        texture: None,
        buffer: Some(buf),
        placed_heap: ptr::null_mut(),
        placed_offset: 0,
        placed_size: 0,
        swapchain_flip_discard_queue: None,
        desc: ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            alignment: 0,
            width: len,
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

struct RecordedComputeCmds {
    types: Vec<u16>,
    barrier_scopes: Vec<u8>,
    set_psos: Vec<(u64, WMTSize)>,
    indirects: Vec<(u64, u64)>,
    icb_execs: usize,
}

fn collect_compute_cmds(alloc: *mut Allocator) -> RecordedComputeCmds {
    // SAFETY: `alloc` is valid for the test's lifetime.
    let current = unsafe { (*alloc).encoder_current };
    assert!(!current.is_null());
    // SAFETY: `current` points to a live `EncoderData`.
    assert_eq!(unsafe { (*current).kind }, EncoderType::Compute);
    let compute_ptr = current.cast::<ComputeEncoderData>();
    // SAFETY: `kind == EncoderType::Compute` guarantees `ComputeEncoderData`.
    let head_next = unsafe { (*compute_ptr).cmd_head.next.ptr };
    let mut types = Vec::new();
    let mut barrier_scopes = Vec::new();
    let mut set_psos = Vec::new();
    let mut indirects = Vec::new();
    let mut icb_execs = 0usize;
    let mut cursor =
        ptr::with_exposed_provenance::<WmtcmdBase>(usize::try_from(head_next).unwrap_or(0));
    while !cursor.is_null() {
        // SAFETY: `cursor` walks valid command nodes in `alloc`'s CPU heap.
        let header = unsafe { *cursor };
        types.push(header.r#type);
        match header.r#type {
            WMT_COMPUTE_COMMAND_SET_PSO => {
                // SAFETY: `r#type` identifies `WmtcmdComputeSetpso`.
                let c = unsafe { &*cursor.cast::<WmtcmdComputeSetpso>() };
                set_psos.push((c.pso, c.threadgroup_size));
            }
            WMT_COMPUTE_COMMAND_MEMORY_BARRIER => {
                // SAFETY: `r#type` identifies `WmtcmdComputeMemoryBarrier`.
                let c = unsafe { &*cursor.cast::<WmtcmdComputeMemoryBarrier>() };
                barrier_scopes.push(c.scope);
            }
            WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT => {
                // SAFETY: `r#type` identifies `WmtcmdComputeDispatchIndirect`.
                let c = unsafe { &*cursor.cast::<WmtcmdComputeDispatchIndirect>() };
                indirects.push((c.indirect_args_buffer, c.indirect_args_offset));
            }
            WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER => {
                icb_execs += 1;
            }
            _ => {}
        }
        cursor = ptr::with_exposed_provenance::<WmtcmdBase>(
            usize::try_from(header.next.ptr).unwrap_or(0),
        );
    }
    RecordedComputeCmds {
        types,
        barrier_scopes,
        set_psos,
        indirects,
        icb_execs,
    }
}

#[test]
fn native_compute_dispatch_eligibility() {
    let sig = new_test_dispatch_signature(24, false);
    assert!(can_use_native_compute_dispatch(
        true, &sig, 4, 16, true, 100, 0x9000
    ));
    assert!(can_use_native_compute_dispatch(
        true, &sig, 1, 0, true, 12, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        false, &sig, 4, 16, true, 100, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        true, &sig, 4, 16, false, 100, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        true, &sig, 0, 16, true, 100, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        true, &sig, 4, 16, true, 100, 0
    ));
    assert!(!can_use_native_compute_dispatch(
        true, &sig, 4, 18, true, 128, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        true, &sig, 4, 16, true, 99, 0x9000
    ));
    assert!(!can_use_native_compute_dispatch(
        true,
        &sig,
        4,
        u64::MAX - 4,
        true,
        u64::MAX,
        0x9000
    ));

    let sig_unaligned_stride = new_test_dispatch_signature(14, false);
    assert!(!can_use_native_compute_dispatch(
        true,
        &sig_unaligned_stride,
        2,
        0,
        true,
        128,
        0x9000,
    ));

    let sig_root_args = new_test_dispatch_signature(16, true);
    assert!(!can_use_native_compute_dispatch(
        true,
        &sig_root_args,
        2,
        0,
        true,
        128,
        0x9000
    ));

    let mut sig_vb = new_test_dispatch_signature(16, false);
    sig_vb.update_vertex_buffers = true;
    assert!(!can_use_native_compute_dispatch(
        true, &sig_vb, 1, 0, true, 128, 0x9000
    ));

    let mut index_sig = new_test_dispatch_signature(16, false);
    index_sig.update_index_buffer = true;
    assert!(!can_use_native_compute_dispatch(
        true, &index_sig, 1, 0, true, 128, 0x9000
    ));

    let sig_small_stride = new_test_dispatch_signature(8, false);
    assert!(!can_use_native_compute_dispatch(
        true,
        &sig_small_stride,
        2,
        0,
        true,
        128,
        0x9000
    ));
    assert!(can_use_native_compute_dispatch(
        true,
        &sig_small_stride,
        1,
        0,
        true,
        128,
        0x9000
    ));
}

#[test]
fn native_compute_execute_indirect_encodes_dispatch_indirect_commands() {
    let alloc = new_test_allocator();
    let mut pso = Box::new(new_test_compute_pso());
    let pso_ptr: *mut c_void = (&raw mut *pso).cast();
    let iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_list: *mut c_void = ptr::null_mut();

    // SAFETY: `alloc`, `pso_ptr`, `iid`, and `raw_list` are valid test pointers.
    let hr = unsafe {
        create_command_list(
            ptr::null_mut(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            pso_ptr,
            (&raw const iid).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);

    // SAFETY: `crate::tests` provides no-op `NSObject_retain`/`NSObject_release` stubs.
    let dev = unsafe { Obj::adopt(1) }.expect("nonzero fake handle");
    let mut arg_res = new_test_buffer_resource(&dev, 4096);
    let expected_buf = arg_res
        .buffer
        .as_ref()
        .and_then(|b| b.current())
        .map_or(0, |a| a.buffer());
    assert_ne!(expected_buf, 0);

    let mut sig = Box::new(new_test_dispatch_signature(24, false));
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid for the duration of this call.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            4,
            (&raw mut *arg_res).cast(),
            16,
            ptr::null_mut(),
            0,
        );
    }

    let cmds = collect_compute_cmds(alloc);
    assert_eq!(cmds.set_psos.len(), 1);
    assert_eq!(cmds.set_psos[0].0, 0x5500);
    assert_eq!(cmds.set_psos[0].1.width, 4);
    assert_eq!(cmds.set_psos[0].1.height, 1);
    assert_eq!(cmds.set_psos[0].1.depth, 1);

    if settings().enabled(Flags::INDIRECT_WITHOUT_ICB) {
        assert_eq!(cmds.icb_execs, 0);
        assert_eq!(
            cmds.indirects,
            vec![
                (expected_buf, 16),
                (expected_buf, 40),
                (expected_buf, 64),
                (expected_buf, 88),
            ]
        );
    } else {
        assert_eq!(cmds.icb_execs, 1);
        assert_eq!(cmds.indirects, []);
    }

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
}

#[test]
fn compute_execute_indirect_falls_back_to_icb_when_unaligned_or_counted() {
    let alloc = new_test_allocator();
    let mut pso = Box::new(new_test_compute_pso());
    let pso_ptr: *mut c_void = (&raw mut *pso).cast();
    let iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_list: *mut c_void = ptr::null_mut();

    // SAFETY: `alloc`, `pso_ptr`, `iid`, and `raw_list` are valid test pointers.
    let hr = unsafe {
        create_command_list(
            ptr::null_mut(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            pso_ptr,
            (&raw const iid).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);

    // SAFETY: `crate::tests` provides no-op `NSObject_retain`/`NSObject_release` stubs.
    let dev = unsafe { Obj::adopt(1) }.expect("nonzero fake handle");
    let mut arg_res = new_test_buffer_resource(&dev, 4096);
    let mut cnt_res = new_test_buffer_resource(&dev, 16);
    let mut sig = Box::new(new_test_dispatch_signature(24, false));

    // Counted compute ExecuteIndirect must fall back to the ICB resolver path.
    // SAFETY: `raw_list`, `sig`, `arg_res`, and `cnt_res` are valid for the call.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            4,
            (&raw mut *arg_res).cast(),
            16,
            (&raw mut *cnt_res).cast(),
            0,
        );
    }
    // Unaligned offset must also fall back to the ICB resolver path.
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid for the call.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            2,
            (&raw mut *arg_res).cast(),
            18,
            ptr::null_mut(),
            0,
        );
    }

    let cmds = collect_compute_cmds(alloc);
    assert_eq!(cmds.indirects, []);
    assert_eq!(cmds.icb_execs, 2);
    let seq: Vec<u16> = cmds
        .types
        .iter()
        .copied()
        .filter(|&t| {
            t == WMT_COMPUTE_COMMAND_DISPATCH_THREADS
                || t == WMT_COMPUTE_COMMAND_MEMORY_BARRIER
                || t == WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER
        })
        .collect();
    assert_eq!(
        seq,
        vec![
            WMT_COMPUTE_COMMAND_DISPATCH_THREADS,
            WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
            WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
            WMT_COMPUTE_COMMAND_DISPATCH_THREADS,
            WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
            WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
        ]
    );
    assert_eq!(
        cmds.barrier_scopes,
        vec![WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_BUFFERS]
    );

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
}

#[test]
fn resolve_index_buffer_va_reads_cached_va_in_constant_time() {
    let mut list = List::new_closed(ptr::null_mut());
    assert_eq!(resolve_index_buffer_va(&list), 0);

    list.index_buffer = 0x1234;
    list.index_buffer_va = 0xDEAD_BEEF_0040;
    list.index_buffer_size = 128;
    assert_eq!(resolve_index_buffer_va(&list), 0xDEAD_BEEF_0040);

    list.index_buffer = 0;
    assert_eq!(resolve_index_buffer_va(&list), 0);
}

#[test]
fn compute_execute_indirect_zero_count_noops_and_splits_after_barrier() {
    let alloc = new_test_allocator();
    let mut pso = Box::new(new_test_compute_pso());
    let pso_ptr: *mut c_void = (&raw mut *pso).cast();
    let iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_list: *mut c_void = ptr::null_mut();

    // SAFETY: `alloc`, `pso_ptr`, `iid`, and `raw_list` are valid test pointers.
    let hr = unsafe {
        create_command_list(
            ptr::null_mut(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            pso_ptr,
            (&raw const iid).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);

    // SAFETY: `crate::tests` provides no-op `NSObject_retain`/`NSObject_release` stubs.
    let dev = unsafe { Obj::adopt(1) }.expect("nonzero fake handle");
    let mut arg_res = new_test_buffer_resource(&dev, 4096);
    let mut sig = Box::new(new_test_dispatch_signature(12, false));

    // `max_command_count == 0` must return before `pre_dispatch_with_options` opens an encoder.
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid for the call.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            0,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    assert!(unsafe { (*alloc).encoder_current }.is_null());

    // Open a compute encoder, record an intervening barrier, then run `execute_indirect`.
    // SAFETY: `raw_list` is valid for `Dispatch`.
    unsafe { crate::list::draw::dispatch(raw_list, 1, 1, 1) };
    // SAFETY: `alloc` is valid for the test's lifetime.
    let first_enc = unsafe { (*alloc).encoder_current };
    assert!(!first_enc.is_null());
    // SAFETY: `alloc` is valid; simulate `ResourceBarrier(UAV -> INDIRECT_ARGUMENT)`.
    unsafe { (*alloc).barrier(true, &[]) };

    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid for the call.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            1,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let second_enc = unsafe { (*alloc).encoder_current };
    assert!(!second_enc.is_null());
    assert_ne!(first_enc, second_enc);
    // SAFETY: `first_enc` remains valid in `alloc`'s CPU heap.
    let first_last = unsafe { (*first_enc).barriers_last };
    // SAFETY: `second_enc` remains valid in `alloc`'s CPU heap.
    let second_barriers = unsafe { (*second_enc).barriers };
    // SAFETY: `second_enc` remains valid in `alloc`'s CPU heap.
    let second_last = unsafe { (*second_enc).barriers_last };
    assert_eq!(first_last, 0);
    assert_eq!(second_barriers, 1);
    assert_eq!(second_last, 1);

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
}

#[test]
fn compute_execute_indirect_skips_split_for_unrelated_barrier_and_splits_when_relevant() {
    let alloc = new_test_allocator();
    let mut pso = Box::new(new_test_compute_pso());
    let pso_ptr: *mut c_void = (&raw mut *pso).cast();
    let iid = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    let mut raw_list: *mut c_void = ptr::null_mut();

    // SAFETY: `alloc`, `pso_ptr`, `iid`, and `raw_list` are valid test pointers.
    let hr = unsafe {
        create_command_list(
            ptr::null_mut(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            pso_ptr,
            (&raw const iid).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);

    // SAFETY: `crate::tests` provides no-op `NSObject_retain`/`NSObject_release` stubs.
    let dev = unsafe { Obj::adopt(1) }.expect("nonzero fake handle");
    let mut arg_res = new_test_buffer_resource(&dev, 4096);
    let mut unrelated_res = new_test_buffer_resource(&dev, 4096);
    let mut count_res = new_test_buffer_resource(&dev, 16);
    let mut sig = Box::new(new_test_dispatch_signature(12, false));

    // 1. Open compute encoder, record an unrelated transition barrier (`COPY_DEST -> NON_PIXEL_SR`),
    // and verify `ExecuteIndirect` reuses the SAME compute encoder.
    // SAFETY: `raw_list` is valid for `Dispatch`.
    unsafe { crate::list::draw::dispatch(raw_list, 1, 1, 1) };
    // SAFETY: `alloc` is valid for the test's lifetime.
    let enc_initial = unsafe { (*alloc).encoder_current };
    assert!(!enc_initial.is_null());

    let unrelated_barrier = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource: (&raw mut *unrelated_res).cast(),
                subresource: 0,
                state_before: D3D12_RESOURCE_STATE_COPY_DEST,
                state_after: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            }),
        },
    };
    // SAFETY: `raw_list` and `unrelated_barrier` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const unrelated_barrier).cast()) };
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            1,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let enc_after_unrelated = unsafe { (*alloc).encoder_current };
    assert_eq!(enc_after_unrelated, enc_initial);

    // 2. Barrier naming `argument_buffer` DOES split the compute encoder.
    let arg_barrier = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource: (&raw mut *arg_res).cast(),
                subresource: 0,
                state_before: D3D12_RESOURCE_STATE_COPY_DEST,
                state_after: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            }),
        },
    };
    // SAFETY: `raw_list` and `arg_barrier` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const arg_barrier).cast()) };
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            1,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let enc_after_arg = unsafe { (*alloc).encoder_current };
    assert_ne!(enc_after_arg, enc_after_unrelated);

    // 3. Barrier naming `count_buffer` DOES split the compute encoder.
    let count_barrier = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            transition: ManuallyDrop::new(ResourceTransitionBarrier {
                resource: (&raw mut *count_res).cast(),
                subresource: 0,
                state_before: D3D12_RESOURCE_STATE_COPY_DEST,
                state_after: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            }),
        },
    };
    // SAFETY: `raw_list` and `count_barrier` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const count_barrier).cast()) };
    // SAFETY: `raw_list`, `sig`, `arg_res`, and `count_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            1,
            (&raw mut *arg_res).cast(),
            0,
            (&raw mut *count_res).cast(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let enc_after_count = unsafe { (*alloc).encoder_current };
    assert_ne!(enc_after_count, enc_after_arg);

    // 4. Global UAV barrier (`resource == null`) DOES split the compute encoder.
    let global_uav = ResourceBarrier {
        r#type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        barrier: ResourceBarrierBody {
            uav: ManuallyDrop::new(ResourceUavBarrier {
                resource: ptr::null_mut(),
            }),
        },
    };
    // SAFETY: `raw_list` and `global_uav` are valid.
    unsafe { resource_barrier(raw_list, 1, (&raw const global_uav).cast()) };
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            1,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let enc_after_uav = unsafe { (*alloc).encoder_current };
    assert_ne!(enc_after_uav, enc_after_count);

    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
}

#[test]
fn render_indirect_preserves_dsv_flags_shares_vb_table_and_parallelizes_dispatch() {
    use crate::{
        abi::{
            list_state::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            objects::{
                CommandSignatureDesc, D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT,
                D3D12_INDIRECT_ARGUMENT_TYPE_DRAW, IndirectArgumentConstant, IndirectArgumentDesc,
                IndirectArgumentDescUnion,
            },
        },
        device::Device,
        encoder::RenderEncoderData,
        list::state::{ia_set_primitive_topology, om_set_render_targets},
        pipeline::{self, graphics::Graphics},
    };

    // SAFETY: fake non-zero Metal object handle for test resource/PSO.
    let dev_obj = unsafe { Obj::adopt(0x1001) }.expect("non-zero fake dev");
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero Metal object handle for device.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev_ptr = Box::into_raw(dev);

    let alloc = new_test_allocator();
    let mut raw_list: *mut c_void = ptr::null_mut();
    let iid_list = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    // SAFETY: `dev_ptr` and `alloc` are valid test objects.
    let hr = unsafe {
        create_command_list(
            dev_ptr.cast(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            ptr::null_mut(),
            (&raw const iid_list).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);
    // SAFETY: `raw_list` is a live `List`.
    let list = unsafe { &mut *raw_list.cast::<List>() };

    // SAFETY: `LIST_VTBL` is larger than `ID3D12PipelineStateVtbl`.
    let pso_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12PipelineStateVtbl>() };
    // SAFETY: fake non-zero Metal PSO handle.
    let normal_pso = unsafe { Obj::adopt(0xA100) };
    let mut gfx = Graphics::new_dummy(pso_vtbl, normal_pso);
    gfx.slot_mask = 1;
    gfx.depth_reads = true;
    // Point `pso_graphics` to a read-only-depth, no-stencil PSO.
    list.pso_graphics = (&raw mut *gfx).cast();
    // SAFETY: `raw_list` is recording.
    unsafe { ia_set_primitive_topology(raw_list, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST) };
    // SAFETY: `raw_list` is recording; empty RT + no DSV still opens a render encoder on draw.
    unsafe { om_set_render_targets(raw_list, 0, ptr::null(), 0, ptr::null()) };

    // Build a signature with `update_root_arguments = true`, `update_vertex_buffers = false`.
    // SAFETY: `LIST_VTBL` is larger than `ID3D12CommandSignatureVtbl`.
    let sig_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12CommandSignatureVtbl>() };
    let mut sig = Box::new(CommandSignature {
        vtbl: sig_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        command_type: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW,
        update_root_arguments: true,
        update_vertex_buffers: false,
        update_index_buffer: false,
        byte_stride: 20,
        render_resolver: None,
        compute_resolver: None,
    });
    let mut arg_res = new_test_buffer_resource(&dev_obj, 4096);

    // 1. `max_command_count == 0` returns early without opening an encoder.
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            0,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid.
    assert!(unsafe { (*alloc).encoder_current }.is_null());

    // 2. `max_command_count = 16` opens RenderEncoderData, preserves PSO DSV flags, sets
    //    `vertex_argbuf_stride == 0` (shared 1 VB table), and dispatches 16 threads.
    // SAFETY: `raw_list`, `sig`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig).cast(),
            16,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `alloc` is valid for the test's lifetime.
    let alloc_ref = unsafe { &*alloc };
    // SAFETY: `alloc_ref.encoder_current` is `RenderEncoderData`.
    let render = unsafe { &*alloc_ref.encoder_current.cast::<RenderEncoderData>() };
    assert!(render.depth_read);
    assert!(!render.depth_written);
    assert!(!render.stencil_read);
    assert!(!render.stencil_written);

    // Check pre_head chain has SET_PSO(tgsize=(16,1,1)), DISPATCH_THREADS(size=(16,1,1)),
    // and SET_BUFFER(offset) holding IndirectRenderCommandData with `vertex_argbuf_stride == 0`.
    let mut pre_cur = ptr::with_exposed_provenance::<WmtcmdBase>(
        usize::try_from(render.pre_head.next.ptr).unwrap_or(0),
    );
    let mut resolver_tg = None;
    let mut dispatch_threads = None;
    let mut cmd_data_offset = None;
    while !pre_cur.is_null() {
        // SAFETY: `pre_cur` walks valid nodes on `alloc`'s CPU heap.
        let hdr = unsafe { *pre_cur };
        match hdr.r#type {
            WMT_COMPUTE_COMMAND_SET_PSO => {
                // SAFETY: `r#type` selects `WmtcmdComputeSetpso`.
                let c = unsafe { &*pre_cur.cast::<WmtcmdComputeSetpso>() };
                resolver_tg = Some(c.threadgroup_size.width);
            }
            WMT_COMPUTE_COMMAND_DISPATCH_THREADS => {
                // SAFETY: `r#type` selects `WmtcmdComputeDispatch`.
                let c = unsafe { &*pre_cur.cast::<WmtcmdComputeDispatch>() };
                dispatch_threads = Some(c.size.width);
            }
            winemetal_wire::WMT_COMPUTE_COMMAND_SET_BUFFER => {
                // SAFETY: `r#type` selects `WmtcmdComputeSetbuffer`.
                let c = unsafe { &*pre_cur.cast::<winemetal_wire::WmtcmdComputeSetbuffer>() };
                if c.index == 30 {
                    cmd_data_offset = Some(c.offset);
                }
            }
            _ => {}
        }
        pre_cur =
            ptr::with_exposed_provenance::<WmtcmdBase>(usize::try_from(hdr.next.ptr).unwrap_or(0));
    }
    assert_eq!(resolver_tg, Some(16));
    assert_eq!(dispatch_threads, Some(16));
    let off = usize::try_from(cmd_data_offset.expect("buffer(30) indirect render command data"))
        .expect("offset fits in usize");
    // SAFETY: `off` was allocated within `alloc_ref.gpu_heap`.
    let cmd_ptr = unsafe { alloc_ref.gpu_heap.add(off) }
        .cast::<c_void>()
        .cast::<crate::allocator::IndirectRenderCommandData>();
    // SAFETY: `cmd_ptr` holds `IndirectRenderCommandData` in `alloc_ref.gpu_heap`.
    let cmd_data = unsafe { &*cmd_ptr };
    assert_eq!(cmd_data.vertex_argbuf_stride, 0);

    let _ = (
        size_of::<CommandSignatureDesc>(),
        size_of::<IndirectArgumentConstant>(),
        size_of::<IndirectArgumentDesc>(),
        size_of::<IndirectArgumentDescUnion>(),
        size_of::<pipeline::Compute>(),
    );
    let _ = D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT;
    list.pso_graphics = ptr::null();
    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
    // SAFETY: `dev_ptr` was allocated via `Box::into_raw`.
    unsafe { drop(Box::from_raw(dev_ptr)) };
}

#[test]
fn compute_indirect_needs_split_splits_on_any_opaque_barrier_after_barriers_last() {
    let aliasing_only = [(2, BarrierOpacity::Aliasing)];
    assert!(
        compute_indirect_needs_split(1, 2, &[], &aliasing_only, &[], ptr::null(), ptr::null()),
        "any opaque barrier after barriers_last must split compute indirect ICB batches"
    );
    let split_end = [(2, BarrierOpacity::SplitEnd)];
    assert!(compute_indirect_needs_split(
        1,
        2,
        &[],
        &split_end,
        &[],
        ptr::null(),
        ptr::null()
    ));
    let earlier_split = [(1, BarrierOpacity::Common)];
    assert!(!compute_indirect_needs_split(
        1,
        2,
        &[],
        &earlier_split,
        &[],
        ptr::null(),
        ptr::null()
    ));
}

#[test]
fn compute_indirect_needs_split_splits_on_any_opaque_or_uav_barrier() {
    let arg_key = ptr::without_provenance::<c_void>(0x1000);
    let count_key = ptr::without_provenance::<c_void>(0x2000);
    let unrelated_key = ptr::without_provenance::<c_void>(0x3000);

    // Any `UavState`, named `UavBarrier`, or global `UavBarrier` recorded after `barriers_last`
    // must split so AGX CDM indirect grid prefetch cannot race intra-encoder UAV writes.
    let uav_state = [(2, BarrierOpacity::UavState)];
    let uav_named = [(2, BarrierOpacity::UavBarrier)];
    let unrelated_names = [(2, unrelated_key)];
    assert!(compute_indirect_needs_split(
        1,
        2,
        &[0, 0, 0],
        &uav_state,
        &unrelated_names,
        arg_key,
        count_key,
    ));
    assert!(compute_indirect_needs_split(
        1,
        2,
        &[0, 0, 1],
        &uav_named,
        &unrelated_names,
        arg_key,
        count_key,
    ));
    assert!(compute_indirect_needs_split(
        1,
        2,
        &[0, 0, 1],
        &uav_named,
        &[],
        arg_key,
        count_key,
    ));
}

#[test]
fn indirect_root_arg_uses_single_template_and_adaptable_icb_pso_populates_pso_sets() {
    use core::mem::zeroed;
    use std::sync::OnceLock;

    use crate::{
        abi::{
            list_state::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            objects::{
                D3D12_INDIRECT_ARGUMENT_TYPE_DRAW, D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW,
            },
            vtbl::ID3D12RootSignatureVtbl,
        },
        device::Device,
        encoder::RenderEncoderData,
        list::state::{ia_set_primitive_topology, om_set_render_targets},
        pipeline::graphics::{Graphics, GraphicsIcbRecipe},
        root_signature::{QwordOffsets, object::RootSignature},
        shader_cache::RecipeFunction,
    };

    // SAFETY: fake non-zero Metal object handle for test resource/PSO.
    let dev_obj = unsafe { Obj::adopt(0x1001) }.expect("non-zero fake dev");
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero Metal object handle for device.
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev_ptr = Box::into_raw(dev);

    let alloc = new_test_allocator();
    let mut raw_list: *mut c_void = ptr::null_mut();
    let iid_list = IID_ID3D12_GRAPHICS_COMMAND_LIST;
    // SAFETY: `dev_ptr` and `alloc` are valid test objects.
    let hr = unsafe {
        create_command_list(
            dev_ptr.cast(),
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            alloc.cast(),
            ptr::null_mut(),
            (&raw const iid_list).cast(),
            &raw mut raw_list,
        )
    };
    assert_eq!(hr, S_OK);
    // SAFETY: `raw_list` is a live `List`.
    let list = unsafe { &mut *raw_list.cast::<List>() };

    // SAFETY: `LIST_VTBL` is larger than `ID3D12PipelineStateVtbl` and `ID3D12RootSignatureVtbl`.
    let pso_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12PipelineStateVtbl>() };
    // SAFETY: `LIST_VTBL` is larger than `ID3D12RootSignatureVtbl`.
    let rs_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12RootSignatureVtbl>() };
    let icb_lock = OnceLock::new();
    // SAFETY: fake non-zero Metal PSO handles.
    let _ = icb_lock.set(unsafe { Obj::adopt(0xA200) });
    // SAFETY: `WMTRenderPipelineInfo` is POD when zeroed.
    let info = unsafe { zeroed() };
    // SAFETY: fake non-zero Metal PSO handle.
    let mut gfx = Graphics::new_dummy(pso_vtbl, unsafe { Obj::adopt(0xA100) });
    gfx.device = dev_ptr;
    gfx.icb_recipe = Some(Arc::new(GraphicsIcbRecipe {
        info,
        // SAFETY: fake non-zero Metal function handle for test recipe.
        vs_func: RecipeFunction::Retained(unsafe { Obj::adopt(0xA300) }.expect("non-zero vs")),
        ps_func: None,
        dual_source_blending: false,
        capture_line: String::new(),
        shard_seed: 0,
        icb_pso: icb_lock,
        superset_variants: std::sync::Mutex::new(Vec::new()),
    }));
    let mut root_sig = Box::new(RootSignature {
        vtbl: rs_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        blob: Box::new([]),
        qword_offsets: QwordOffsets {
            parameters: vec![0],
            total: 2,
            heaps: u32::MAX,
            lock: 1,
        },
        static_samplers: Box::new([0x1234]),
        flags: 0,
        sha1: [0; 20],
    });
    list.pso_graphics = (&raw mut *gfx).cast();
    list.root_sig_graphics = (&raw mut *root_sig).cast();
    list.root_args_graphics[0] = 0xDEAD_BEEF_CAFE_BABEu64;
    // SAFETY: `raw_list` is recording.
    unsafe { ia_set_primitive_topology(raw_list, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST) };
    // SAFETY: `raw_list` is recording.
    unsafe { om_set_render_targets(raw_list, 0, ptr::null(), 0, ptr::null()) };

    // SAFETY: `LIST_VTBL` is larger than `ID3D12CommandSignatureVtbl`.
    let sig_vtbl = unsafe { &*(&raw const LIST_VTBL).cast::<ID3D12CommandSignatureVtbl>() };
    let mut sig_vb_only = Box::new(CommandSignature {
        vtbl: sig_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        command_type: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW,
        update_root_arguments: false,
        update_vertex_buffers: true,
        update_index_buffer: false,
        byte_stride: 32,
        render_resolver: None,
        compute_resolver: None,
    });
    let mut sig_root = Box::new(CommandSignature {
        vtbl: sig_vtbl,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: ptr::null_mut(),
        command_type: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW,
        update_root_arguments: true,
        update_vertex_buffers: false,
        update_index_buffer: false,
        byte_stride: 24,
        render_resolver: None,
        compute_resolver: None,
    });
    let _ = D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW;
    let mut arg_res = new_test_buffer_resource(&dev_obj, 4096);

    // SAFETY: `raw_list`, `sig_vb_only`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig_vb_only).cast(),
            8,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }
    // SAFETY: `raw_list`, `sig_root`, and `arg_res` are valid.
    unsafe {
        execute_indirect(
            raw_list,
            (&raw mut *sig_root).cast(),
            8,
            (&raw mut *arg_res).cast(),
            0,
            ptr::null_mut(),
            0,
        );
    }

    // SAFETY: `alloc` is valid.
    let alloc_ref = unsafe { &*alloc };
    // SAFETY: `alloc_ref.encoder_current` is `RenderEncoderData`.
    let render = unsafe { &*alloc_ref.encoder_current.cast::<RenderEncoderData>() };
    assert!(
        !render.has_non_adaptable_pso,
        "adaptable ICB PSOs must allow MERGE_SUPERSET adaptation"
    );
    assert!(
        render.pso_sets.iter().any(|&(_, _, icb)| icb),
        "icb_pso SET_PSO must be tracked with support_icb=true"
    );
    assert!(
        render.pso_sets.iter().any(|&(_, _, icb)| !icb),
        "restored normal_pso SET_PSO must be tracked with support_icb=false"
    );

    let mut pre_cur = ptr::with_exposed_provenance::<WmtcmdBase>(
        usize::try_from(render.pre_head.next.ptr).unwrap_or(0),
    );
    let mut cmd_datas = Vec::new();
    while !pre_cur.is_null() {
        // SAFETY: `pre_cur` walks valid nodes on `alloc`'s CPU heap.
        let hdr = unsafe { *pre_cur };
        if hdr.r#type == winemetal_wire::WMT_COMPUTE_COMMAND_SET_BUFFER {
            // SAFETY: `r#type` selects `WmtcmdComputeSetbuffer`.
            let c = unsafe { &*pre_cur.cast::<winemetal_wire::WmtcmdComputeSetbuffer>() };
            if c.index == 30 {
                let off = usize::try_from(c.offset).expect("offset fits");
                // SAFETY: `off` was allocated within `alloc_ref.gpu_heap`.
                let ptr = unsafe { alloc_ref.gpu_heap.add(off) }
                    .cast::<c_void>()
                    .cast::<crate::allocator::IndirectRenderCommandData>();
                // SAFETY: `ptr` holds `IndirectRenderCommandData`.
                cmd_datas.push(unsafe { &*ptr });
            }
        }
        pre_cur =
            ptr::with_exposed_provenance::<WmtcmdBase>(usize::try_from(hdr.next.ptr).unwrap_or(0));
    }
    assert_eq!(cmd_datas.len(), 2);
    // VB-only draw shares single template with stride = 0.
    assert_eq!(cmd_datas[0].rootsig_qwords_stride, 0);
    assert_eq!(cmd_datas[0].rootsig_qwords, cmd_datas[0].rootsig_template);
    // Root-arg draw uploads single template and allocates separate per-command output buffer.
    assert_eq!(cmd_datas[1].rootsig_qwords_stride, root_sig.upload_qwords());
    assert_ne!(cmd_datas[1].rootsig_qwords, cmd_datas[1].rootsig_template);
    assert_ne!(cmd_datas[1].rootsig_template, 0);

    list.pso_graphics = ptr::null();
    list.root_sig_graphics = ptr::null();
    gfx.device = ptr::null_mut();
    // SAFETY: `raw_list` is recording on `alloc`.
    assert_eq!(unsafe { close(raw_list) }, S_OK);
    // SAFETY: `raw_list` is a valid `List` COM pointer.
    unsafe { release_com::<List>(raw_list.cast()) };
    // SAFETY: `alloc` was created by `new_test_allocator`.
    unsafe { free_test_allocator(alloc) };
    // SAFETY: `dev_ptr` was allocated via `Box::into_raw`.
    unsafe { drop(Box::from_raw(dev_ptr)) };
}
