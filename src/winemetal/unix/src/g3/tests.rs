use core::{cell::RefCell, ffi::c_void, ptr};

use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, NSObject, ProtocolObject},
};
use objc2_foundation::{NSArray, NSRange};
use objc2_metal::{
    MTLBarrierScope, MTLBlitCommandEncoder, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLCreateSystemDefaultDevice, MTLDevice, MTLPixelFormat,
    MTLResourceOptions, MTLResourceUsage, MTLSize, MTLTextureDescriptor, MTLTextureUsage,
};
use winemetal_wire::{
    MemPtr, UnixcallEnumerate, UnixcallGenericObjUint64ObjRet, UnixcallGenericObjUint64Uint64Ret,
    UnixcallMtlcommandbufferBlitcommandencoderwithsamplebuffers,
    UnixcallMtlcommandbufferComputecommandencoderwithsamplebuffers, WMT_BLIT_COMMAND_FILL_BUFFER,
    WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_COMPUTE_COMMAND_SET_BUFFER,
    WMT_COMPUTE_COMMAND_SET_PSO, WMT_COMPUTE_COMMAND_SET_TEXTURE, WMT_COMPUTE_COMMAND_USE_RESOURCE,
    WMTSampleBufferAttachmentInfo, WMTSize, WmtcmdBlitFillbuffer, WmtcmdComputeExecutecommands,
    WmtcmdComputeSetbuffer, WmtcmdComputeSetpso, WmtcmdComputeSettexture, WmtcmdComputeUseresource,
};

use super::*;

const FILL: u64 = 0xA5A5_A5A5_A5A5_A5A5;

fn handle<T>(p: *const T) -> u64 {
    p.expose_provenance() as u64
}

/// Slot 91 over `array` from `start`, `size` items, into a filled buffer of 4 (or none).
fn enumerate(array: &NSArray<NSObject>, start: u64, size: u64, buffer: bool) -> (u64, [u64; 4]) {
    let mut out = [FILL; 4];
    let mut p = UnixcallEnumerate {
        enumerable: handle(core::ptr::from_ref(array)),
        start,
        buffer_size: size,
        buffer: MemPtr {
            ptr: if buffer { handle(out.as_mut_ptr()) } else { 0 },
        },
        ret_read: FILL,
    };
    // SAFETY: a params block of slot 91's, over a live array and a buffer of 4.
    let status = unsafe { log_container_enumerate(core::ptr::from_mut(&mut p).cast()) };
    assert_eq!(status, STATUS_SUCCESS);
    (p.ret_read, out)
}

fn array_of(n: usize) -> (Retained<NSArray<NSObject>>, Vec<u64>) {
    let items: Vec<_> = (0..n).map(|_| NSObject::new()).collect();
    let handles = items.iter().map(|o| handle(Retained::as_ptr(o))).collect();
    (NSArray::from_retained_slice(&items), handles)
}

#[test]
fn enumerate_reads_the_window() {
    let (array, items) = array_of(5);
    assert_eq!(
        enumerate(&array, 1, 2, true),
        (2, [items[1], items[2], FILL, FILL])
    );
    assert_eq!(
        enumerate(&array, 4, 2, true),
        (1, [items[4], FILL, FILL, FILL])
    );
    assert_eq!(enumerate(&array, 5, 2, true), (0, [FILL; 4]));
}

#[test]
fn enumerate_window_end_wraps_as_the_c() {
    let (array, _) = array_of(5);
    // `start + buffer_size` wraps to 2: item 3 is past the window's end, so none is read.
    assert_eq!(enumerate(&array, 3, u64::MAX, true), (0, [FILL; 4]));
}

#[test]
fn enumerate_null_buffer_writes_nothing() {
    let (array, _) = array_of(5);
    assert_eq!(enumerate(&array, 0, 2, false), (2, [FILL; 4]));
}

#[test]
fn property_of_nil_or_unknown_is_zero() {
    for arg in [0, 1, 2, 3, 99, u64::MAX] {
        let mut p = UnixcallGenericObjUint64Uint64Ret {
            handle: 0,
            arg,
            ret: FILL,
        };
        // SAFETY: a params block of slot 130's, with the null handle.
        unsafe { command_buffer_property(core::ptr::from_mut(&mut p).cast()) };
        assert_eq!(p.ret, 0, "arg {arg}");
    }
}

#[derive(Debug, PartialEq)]
enum ComputeEvent {
    SetPso(u64),
    SetBuffer(u64, usize, usize),
    SetBufferOffset(usize, usize),
    UseResource(u64, usize),
    SetTexture(u64, usize),
    ExecuteIcb,
}

#[derive(Default)]
struct MockComputeEncoder {
    events: RefCell<Vec<ComputeEvent>>,
}

impl compute::ComputeSink for MockComputeEncoder {
    fn dispatch_threadgroups(&self, _grid: MTLSize, _threads: MTLSize) {}
    fn dispatch_threads(&self, _grid: MTLSize, _threads: MTLSize) {}
    unsafe fn dispatch_indirect(&self, _buffer: u64, _offset: usize, _threads: MTLSize) {}

    unsafe fn set_pso(&self, pso: u64) {
        self.events.borrow_mut().push(ComputeEvent::SetPso(pso));
    }

    unsafe fn set_buffer(&self, buffer: u64, offset: usize, index: usize) {
        self.events
            .borrow_mut()
            .push(ComputeEvent::SetBuffer(buffer, offset, index));
    }

    unsafe fn set_buffer_offset(&self, offset: usize, index: usize) {
        self.events
            .borrow_mut()
            .push(ComputeEvent::SetBufferOffset(offset, index));
    }

    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage) {
        self.events
            .borrow_mut()
            .push(ComputeEvent::UseResource(resource, usage.0));
    }

    unsafe fn set_bytes(&self, _bytes: *const c_void, _length: usize, _index: usize) {}

    unsafe fn set_texture(&self, texture: u64, index: usize) {
        self.events
            .borrow_mut()
            .push(ComputeEvent::SetTexture(texture, index));
    }

    unsafe fn update_fence(&self, _fence: u64) {}
    unsafe fn wait_fence(&self, _fence: u64) {}
    fn memory_barrier(&self, _scope: MTLBarrierScope) {}

    unsafe fn execute_icb(&self, _icb: u64, _executed: NSRange) {
        self.events.borrow_mut().push(ComputeEvent::ExecuteIcb);
    }
}

fn c_mptr<T>(p: &T) -> MemPtr {
    MemPtr {
        ptr: ptr::from_ref(p).expose_provenance() as u64,
    }
}

#[test]
fn compute_state_caches_use_resource_texture_and_invalidates_after_icb() {
    let re_pso = WmtcmdComputeSetpso {
        r#type: WMT_COMPUTE_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr::NULL,
        pso: 0xDEAD,
        threadgroup_size: WMTSize {
            width: 8,
            height: 1,
            depth: 1,
        },
    };
    let re_buf = WmtcmdComputeSetbuffer {
        r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
        index: 1,
        reserved: [0; 3],
        next: c_mptr(&re_pso),
        buffer: 0x555,
        offset: 32,
    };
    let icb = WmtcmdComputeExecutecommands {
        r#type: WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
        reserved: [0; 3],
        next: c_mptr(&re_buf),
        indirect_command_buffer: 0x777,
        location: 0,
        length: 2,
    };
    let tex2 = WmtcmdComputeSettexture {
        r#type: WMT_COMPUTE_COMMAND_SET_TEXTURE,
        index: 3,
        reserved: [0; 3],
        next: c_mptr(&icb),
        texture: 0x333,
    };
    let tex1_dup = WmtcmdComputeSettexture {
        r#type: WMT_COMPUTE_COMMAND_SET_TEXTURE,
        index: 3,
        reserved: [0; 3],
        next: c_mptr(&tex2),
        texture: 0x222,
    };
    let tex1 = WmtcmdComputeSettexture {
        r#type: WMT_COMPUTE_COMMAND_SET_TEXTURE,
        index: 3,
        reserved: [0; 3],
        next: c_mptr(&tex1_dup),
        texture: 0x222,
    };
    let u_dup_both = WmtcmdComputeUseresource {
        r#type: WMT_COMPUTE_COMMAND_USE_RESOURCE,
        usage: 3,
        reserved: [0; 3],
        next: c_mptr(&tex1),
        resource: 0x111,
    };
    let u_write = WmtcmdComputeUseresource {
        r#type: WMT_COMPUTE_COMMAND_USE_RESOURCE,
        usage: 2,
        reserved: [0; 3],
        next: c_mptr(&u_dup_both),
        resource: 0x111,
    };
    let u_read_dup = WmtcmdComputeUseresource {
        r#type: WMT_COMPUTE_COMMAND_USE_RESOURCE,
        usage: 1,
        reserved: [0; 3],
        next: c_mptr(&u_write),
        resource: 0x111,
    };
    let u_read = WmtcmdComputeUseresource {
        r#type: WMT_COMPUTE_COMMAND_USE_RESOURCE,
        usage: 1,
        reserved: [0; 3],
        next: c_mptr(&u_read_dup),
        resource: 0x111,
    };
    let pso = WmtcmdComputeSetpso {
        r#type: WMT_COMPUTE_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: c_mptr(&u_read),
        pso: 0xDEAD,
        threadgroup_size: WMTSize {
            width: 8,
            height: 1,
            depth: 1,
        },
    };
    let buf = WmtcmdComputeSetbuffer {
        r#type: WMT_COMPUTE_COMMAND_SET_BUFFER,
        index: 1,
        reserved: [0; 3],
        next: c_mptr(&pso),
        buffer: 0x555,
        offset: 32,
    };

    let enc = MockComputeEncoder::default();
    // SAFETY: linked list of live stack wire commands.
    unsafe { compute::encode_slice(&enc, c_mptr(&buf), |_| {}) };
    assert_eq!(
        *enc.events.borrow(),
        vec![
            ComputeEvent::SetBuffer(0x555, 32, 1),
            ComputeEvent::SetPso(0xDEAD),
            ComputeEvent::UseResource(0x111, 1),
            ComputeEvent::UseResource(0x111, 2),
            ComputeEvent::SetTexture(0x222, 3),
            ComputeEvent::SetTexture(0x333, 3),
            ComputeEvent::ExecuteIcb,
            ComputeEvent::SetBuffer(0x555, 32, 1),
            ComputeEvent::SetPso(0xDEAD),
        ]
    );
}

#[test]
fn real_metal_compute_blit_imps_and_tls_sample_buffer_descriptors() {
    use compute::ComputeSink;

    let Some(device) = MTLCreateSystemDefaultDevice() else {
        return;
    };
    let Some(queue) = device.newCommandQueue() else {
        return;
    };
    let Some(buf) = device.newBufferWithLength_options(256, MTLResourceOptions::StorageModeShared)
    else {
        return;
    };
    // SAFETY: valid 2D RGBA8Unorm 4x4 texture descriptor parameters.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            4,
            4,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
    let Some(tex) = device.newTextureWithDescriptor(&desc) else {
        return;
    };
    let buf_handle = Retained::as_ptr(&buf).cast::<c_void>().expose_provenance() as u64;
    let tex_handle = Retained::as_ptr(&tex).cast::<c_void>().expose_provenance() as u64;
    let empty_sample = WMTSampleBufferAttachmentInfo {
        sample_buffer: 0,
        start_of_encoder_sample_index: MTLCounterDontSample as u64,
        end_of_encoder_sample_index: MTLCounterDontSample as u64,
    };

    autoreleasepool(|_| {
        let cb = queue.commandBuffer().expect("commandBuffer");
        let cb_handle = Retained::as_ptr(&cb).cast::<c_void>().expose_provenance() as u64;
        let samples = [empty_sample; 2];

        // 1. Compute pass with TLS descriptor (`attachments.len() <= 4`) + DirectCompute IMPs.
        let mut cp = UnixcallMtlcommandbufferComputecommandencoderwithsamplebuffers {
            cmdbuf: cb_handle,
            concurrent: 1,
            attachments: c_mptr(&samples[0]),
            num_attachments: samples.len() as u64,
            ret: 0,
        };
        // SAFETY: `cp` holds valid command buffer and sample attachment slice.
        unsafe {
            command_buffer_compute_command_encoder_with_sample_buffers(
                core::ptr::from_mut(&mut cp).cast(),
            );
        }
        assert_ne!(cp.ret, 0);
        let c_enc_ptr = core::ptr::with_exposed_provenance::<
            ProtocolObject<dyn MTLComputeCommandEncoder>,
        >(u64_to_usize(cp.ret));
        // SAFETY: `cp.ret` is a live `MTLComputeCommandEncoder`.
        let c_enc = unsafe { &*c_enc_ptr };
        let c_imps = compute::ComputeImps::for_encoder(c_enc);
        #[cfg(target_arch = "aarch64")]
        assert!(
            c_imps.is_some(),
            "real MTLComputeCommandEncoder must resolve IMPs"
        );
        if let Some(imps) = c_imps {
            let direct = compute::DirectCompute {
                raw: core::ptr::from_ref(c_enc).cast::<AnyObject>().cast_mut(),
                fallback: c_enc,
                imps,
            };
            // SAFETY: live `MTLBuffer` and valid slot index.
            unsafe { direct.set_buffer(buf_handle, 0, 0) };
            // SAFETY: valid buffer offset and slot index.
            unsafe { direct.set_buffer_offset(64, 0) };
            // SAFETY: live `MTLTexture` and valid slot index.
            unsafe { direct.set_texture(tex_handle, 0) };
            // SAFETY: live `MTLBuffer` and valid usage.
            unsafe { direct.use_resource(buf_handle, MTLResourceUsage::Read) };
            direct.memory_barrier(MTLBarrierScope::Buffers);
        }
        c_enc.endEncoding();

        // 2. Blit pass with TLS descriptor (`attachments.len() <= 4`) + BlitImps dispatch.
        let mut bp = UnixcallMtlcommandbufferBlitcommandencoderwithsamplebuffers {
            cmdbuf: cb_handle,
            attachments: c_mptr(&samples[0]),
            num_attachments: samples.len() as u64,
            ret: 0,
        };
        // SAFETY: `bp` holds valid command buffer and sample attachment slice.
        unsafe {
            command_buffer_blit_command_encoder_with_sample_buffers(
                core::ptr::from_mut(&mut bp).cast(),
            );
        }
        assert_ne!(bp.ret, 0);
        let b_enc_ptr = core::ptr::with_exposed_provenance::<
            ProtocolObject<dyn MTLBlitCommandEncoder>,
        >(u64_to_usize(bp.ret));
        // SAFETY: `bp.ret` is a live `MTLBlitCommandEncoder`.
        let b_enc = unsafe { &*b_enc_ptr };
        let b_imps = blit::BlitImps::for_encoder(b_enc);
        #[cfg(target_arch = "aarch64")]
        assert!(
            b_imps.is_some(),
            "real MTLBlitCommandEncoder must resolve IMPs"
        );
        let fill = WmtcmdBlitFillbuffer {
            r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer: buf_handle,
            offset: 0,
            length: 64,
            value: 0x5A,
        };
        // SAFETY: `fill` points to a live buffer within its 256-byte range.
        unsafe { blit::encode(b_enc, b_imps, WMT_BLIT_COMMAND_FILL_BUFFER, c_mptr(&fill)) };
        b_enc.endEncoding();

        // 3. Re-invoke both TLS slots with >4 attachments (fallback path).
        let many_samples = [empty_sample; 5];
        let mut bp_many = UnixcallMtlcommandbufferBlitcommandencoderwithsamplebuffers {
            cmdbuf: cb_handle,
            attachments: c_mptr(&many_samples[0]),
            num_attachments: many_samples.len() as u64,
            ret: 0,
        };
        // SAFETY: valid command buffer and 5-element attachment slice.
        unsafe {
            command_buffer_blit_command_encoder_with_sample_buffers(
                core::ptr::from_mut(&mut bp_many).cast(),
            );
        }
        assert_ne!(bp_many.ret, 0);
        let many_ptr = core::ptr::with_exposed_provenance::<
            ProtocolObject<dyn MTLBlitCommandEncoder>,
        >(u64_to_usize(bp_many.ret));
        // SAFETY: `bp_many.ret` is a live `MTLBlitCommandEncoder`.
        unsafe { (&*many_ptr).endEncoding() };
    });
}

fn query_gpu_priority(obj: *mut AnyObject) -> usize {
    type GetGpuPriorityFn =
        unsafe extern "C-unwind" fn(*mut AnyObject, objc2::runtime::Sel) -> usize;
    assert!(!obj.is_null());
    // SAFETY: `obj` is a live `MTLCommandQueue`.
    let any = unsafe { &*obj };
    let sel = objc2::runtime::Sel::register(c"getGPUPriority");
    let method = any
        .class()
        .instance_method(sel)
        .expect("MTLCommandQueue must expose getGPUPriority");
    let imp = method.implementation();
    assert_eq!(
        core::mem::size_of::<GetGpuPriorityFn>(),
        core::mem::size_of::<objc2::runtime::Imp>()
    );
    // SAFETY: `GetGpuPriorityFn` matches `-[MTLCommandQueue getGPUPriority]`.
    let func = unsafe { core::mem::transmute_copy::<objc2::runtime::Imp, GetGpuPriorityFn>(&imp) };
    // SAFETY: `obj` responds to `getGPUPriority`.
    unsafe { func(obj, sel) }
}

#[test]
fn device_new_command_queue_promotes_gpu_priority_to_high() {
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        return;
    };
    let dev_handle = Retained::as_ptr(&device)
        .cast::<c_void>()
        .expose_provenance() as u64;
    let mut p = UnixcallGenericObjUint64ObjRet {
        handle: dev_handle,
        arg: 64,
        ret: 0,
    };
    // SAFETY: `p` is a valid slot 9 params block with a live `MTLDevice`.
    let status = unsafe { device_new_command_queue(core::ptr::from_mut(&mut p).cast()) };
    assert_eq!(status, STATUS_SUCCESS);
    assert_ne!(p.ret, 0);
    let queue_ptr = core::ptr::with_exposed_provenance_mut::<AnyObject>(u64_to_usize(p.ret));
    let priority = query_gpu_priority(queue_ptr);
    // SAFETY: slot 9 returned a +1 retained `MTLCommandQueue`.
    let _owned = unsafe { Retained::<AnyObject>::from_raw(queue_ptr) };
    assert_eq!(priority, 0);
}

#[test]
fn promote_queue_priority_respects_flag_and_ignores_plain_nsobject() {
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        return;
    };
    let Some(queue) = device.newCommandQueue() else {
        return;
    };
    let raw_queue_ptr = Retained::as_ptr(&queue).cast::<AnyObject>().cast_mut();
    assert_eq!(query_gpu_priority(raw_queue_ptr), 1);
    // SAFETY: `raw_queue_ptr` is a live `MTLCommandQueue`.
    assert!(!unsafe { promote_queue_priority_raw(raw_queue_ptr, false) });
    assert_eq!(query_gpu_priority(raw_queue_ptr), 1);
    // SAFETY: `raw_queue_ptr` is a live `MTLCommandQueue`.
    assert!(unsafe { promote_queue_priority_raw(raw_queue_ptr, true) });
    assert_eq!(query_gpu_priority(raw_queue_ptr), 0);

    let plain = NSObject::new();
    let plain_ptr = Retained::as_ptr(&plain).cast::<AnyObject>().cast_mut();
    // SAFETY: `plain_ptr` is a live `NSObject` without `setGPUPriority:`.
    assert!(!unsafe { promote_queue_priority_raw(plain_ptr, true) });
    // SAFETY: null pointer is a safe no-op.
    assert!(!unsafe { promote_queue_priority_raw(core::ptr::null_mut(), true) });
}
