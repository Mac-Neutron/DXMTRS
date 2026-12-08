//! Slot 37: a PE compute command list on a compute command encoder.

#[cfg(target_arch = "aarch64")]
use core::cell::Cell;
use core::ffi::c_void;

#[cfg(target_arch = "aarch64")]
use objc2::runtime::{AnyClass, Sel};
use objc2::{
    extern_methods,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLBarrierScope, MTLBuffer, MTLComputeCommandEncoder, MTLComputePipelineState, MTLFence,
    MTLIndirectCommandBuffer, MTLResource, MTLResourceUsage, MTLSize,
};
use winemetal_wire::{
    MemPtr, UnixcallGenericObjCmdNoret, WMT_COMPUTE_COMMAND_DISPATCH,
    WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT, WMT_COMPUTE_COMMAND_DISPATCH_THREADS,
    WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_COMPUTE_COMMAND_MEMORY_BARRIER,
    WMT_COMPUTE_COMMAND_SET_BUFFER, WMT_COMPUTE_COMMAND_SET_BUFFER_OFFSET,
    WMT_COMPUTE_COMMAND_SET_BYTES, WMT_COMPUTE_COMMAND_SET_PSO, WMT_COMPUTE_COMMAND_SET_TEXTURE,
    WMT_COMPUTE_COMMAND_UPDATE_FENCE, WMT_COMPUTE_COMMAND_USE_RESOURCE,
    WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE, WmtcmdBase, WmtcmdComputeDispatch,
    WmtcmdComputeDispatchIndirect, WmtcmdComputeExecutecommands, WmtcmdComputeFenceOp,
    WmtcmdComputeMemoryBarrier, WmtcmdComputeSetbuffer, WmtcmdComputeSetbufferoffset,
    WmtcmdComputeSetbytes, WmtcmdComputeSetpso, WmtcmdComputeSettexture, WmtcmdComputeUseresource,
};

#[cfg(target_arch = "aarch64")]
use super::imp::{ClassImpCache, res_imp};
use super::{
    BufferAction, BufferCache, TextureCache, UseResourceCache, body, imp::raw_obj, range, raw, size,
};
use crate::{
    ffi::{AbortOnPanic, STATUS_SUCCESS, mem_ref, params},
    float_cast::u64_to_usize,
    handle::obj,
    histogram::{self, Kind},
};

type Encoder = ProtocolObject<dyn MTLComputeCommandEncoder>;
type Buffer = ProtocolObject<dyn MTLBuffer>;
type Fence = ProtocolObject<dyn MTLFence>;

/// Cached encoder state across a compute command list.
///
/// Elides redundant Objective-C sends and turns same-buffer rebinds into lightweight
/// `setBufferOffset:atIndex:` updates.
struct ComputeState {
    buffers: BufferCache,
    use_resources: UseResourceCache,
    textures: TextureCache,
    pso: u64,
    threadgroup: MTLSize,
}

impl ComputeState {
    const fn new() -> Self {
        Self {
            buffers: BufferCache::new(),
            use_resources: UseResourceCache::new(),
            textures: TextureCache::new(),
            pso: u64::MAX,
            threadgroup: MTLSize {
                width: 0,
                height: 0,
                depth: 0,
            },
        }
    }
}

/// Slot 37: each command of the list on the encoder, in order.
///
/// The threadgroup size of a dispatch is the last `SetPSO`'s of the same call, zero before one.
/// Nop and unknown types are skipped and the walk goes on. A nil encoder sends nothing, as the
/// C's sends to nil did.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// `cmd_head` is null or the first node of a list the PE built: each node live and of the
/// structure its type names, its handles 0 or live objects, its `next` null or the next node.
#[unsafe(export_name = "_MTLComputeCommandEncoder_encodeCommands")]
pub unsafe extern "C-unwind" fn encode_commands(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjCmdNoret>(args) };
    // SAFETY: as above.
    let Some(encoder) = (unsafe { obj::<Encoder>(p.encoder) }) else {
        return STATUS_SUCCESS;
    };
    let mut counted = histogram::list(Kind::Compute);
    // SAFETY: the caller's contract.
    unsafe { histogram::dump(&Kind::Compute, p.cmd_head) };
    let mut on_cmd = |ty| {
        if let Some(list) = counted.as_mut() {
            list.record(ty);
        }
    };
    if let Some(imps) = ComputeImps::for_encoder(encoder) {
        let direct = DirectCompute {
            raw: core::ptr::from_ref(encoder).cast::<AnyObject>().cast_mut(),
            fallback: encoder,
            imps,
        };
        // SAFETY: `direct` wraps the live `encoder` and the caller guarantees `p.cmd_head`.
        unsafe { encode_slice(&direct, p.cmd_head, &mut on_cmd) };
    } else {
        // SAFETY: as above.
        unsafe { encode_slice(encoder, p.cmd_head, &mut on_cmd) };
    }
    histogram::finish(counted);
    STATUS_SUCCESS
}

/// Encodes a compute command list slice onto `encoder` with fresh per-slice [`ComputeState`].
///
/// # Safety
///
/// `cmd_head` must be null or the head of a valid linked command list matching the PE wire
/// contract.
pub(super) unsafe fn encode_slice<E: ComputeSink>(
    encoder: &E,
    mut at: MemPtr,
    mut on_cmd: impl FnMut(u16),
) {
    let mut state = ComputeState::new();
    // SAFETY: the caller's contract guarantees `at` and each `cmd.next` are readable wire headers.
    while let Some(cmd) = unsafe { mem_ref::<WmtcmdBase>(at) } {
        on_cmd(cmd.r#type);
        // SAFETY: the caller's contract guarantees each command node matches its `cmd.r#type`.
        unsafe { encode(encoder, &mut state, cmd.r#type, at) };
        at = cmd.next;
    }
}

/// The compute sends a list's commands make, each object parameter nullable: 0 goes out as nil.
trait RawCompute {
    unsafe fn dispatch_threadgroups_indirect(
        &self,
        buffer: Option<&Buffer>,
        offset: usize,
        threads_per_threadgroup: MTLSize,
    );
    fn set_pipeline_state(&self, state: Option<&ProtocolObject<dyn MTLComputePipelineState>>);
    fn use_resource(
        &self,
        resource: Option<&ProtocolObject<dyn MTLResource>>,
        usage: MTLResourceUsage,
    );
    unsafe fn set_bytes(&self, bytes: *const c_void, length: usize, index: usize);
    fn update_fence(&self, fence: Option<&Fence>);
    fn wait_for_fence(&self, fence: Option<&Fence>);
    unsafe fn execute_commands(
        &self,
        buffer: Option<&ProtocolObject<dyn MTLIndirectCommandBuffer>>,
        range: NSRange,
    );
}

impl RawCompute for Encoder {
    extern_methods!(
        /// `-dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:`.
        #[unsafe(method(dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:))]
        #[unsafe(method_family = none)]
        unsafe fn dispatch_threadgroups_indirect(
            &self,
            buffer: Option<&Buffer>,
            offset: usize,
            threads_per_threadgroup: MTLSize,
        );

        /// `-setComputePipelineState:`.
        #[unsafe(method(setComputePipelineState:))]
        #[unsafe(method_family = none)]
        fn set_pipeline_state(&self, state: Option<&ProtocolObject<dyn MTLComputePipelineState>>);

        /// `-useResource:usage:`.
        #[unsafe(method(useResource:usage:))]
        #[unsafe(method_family = none)]
        fn use_resource(
            &self,
            resource: Option<&ProtocolObject<dyn MTLResource>>,
            usage: MTLResourceUsage,
        );

        /// `-setBytes:length:atIndex:`, the guest's address as it is.
        #[unsafe(method(setBytes:length:atIndex:))]
        #[unsafe(method_family = none)]
        unsafe fn set_bytes(&self, bytes: *const c_void, length: usize, index: usize);

        /// `-updateFence:`.
        #[unsafe(method(updateFence:))]
        #[unsafe(method_family = none)]
        fn update_fence(&self, fence: Option<&Fence>);

        /// `-waitForFence:`.
        #[unsafe(method(waitForFence:))]
        #[unsafe(method_family = none)]
        fn wait_for_fence(&self, fence: Option<&Fence>);

        /// `-executeCommandsInBuffer:withRange:`.
        #[unsafe(method(executeCommandsInBuffer:withRange:))]
        #[unsafe(method_family = none)]
        unsafe fn execute_commands(
            &self,
            buffer: Option<&ProtocolObject<dyn MTLIndirectCommandBuffer>>,
            range: NSRange,
        );
    );
}

/// Sink abstraction allowing unit mocks and cached-`IMP` dispatch to share [`encode_slice`].
pub(super) trait ComputeSink {
    fn dispatch_threadgroups(&self, grid: MTLSize, threads: MTLSize);
    fn dispatch_threads(&self, grid: MTLSize, threads: MTLSize);
    /// # Safety
    ///
    /// `buffer` is 0 or a live `MTLBuffer` and `offset` / `threads` satisfy Metal validation.
    unsafe fn dispatch_indirect(&self, buffer: u64, offset: usize, threads: MTLSize);
    /// # Safety
    ///
    /// `pso` is 0 or a live `MTLComputePipelineState`.
    unsafe fn set_pso(&self, pso: u64);
    /// # Safety
    ///
    /// `buffer` is 0 or a live `MTLBuffer`, and `offset` / `index` are valid.
    unsafe fn set_buffer(&self, buffer: u64, offset: usize, index: usize);
    /// # Safety
    ///
    /// `offset` / `index` are valid for the bound buffer.
    unsafe fn set_buffer_offset(&self, offset: usize, index: usize);
    /// # Safety
    ///
    /// `resource` is 0 or a live `MTLResource`.
    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage);
    /// # Safety
    ///
    /// `bytes` is readable for `length` bytes and `index` is valid.
    unsafe fn set_bytes(&self, bytes: *const c_void, length: usize, index: usize);
    /// # Safety
    ///
    /// `texture` is 0 or a live `MTLTexture` and `index` is valid.
    unsafe fn set_texture(&self, texture: u64, index: usize);
    /// # Safety
    ///
    /// `fence` is 0 or a live `MTLFence`.
    unsafe fn update_fence(&self, fence: u64);
    /// # Safety
    ///
    /// `fence` is 0 or a live `MTLFence`.
    unsafe fn wait_fence(&self, fence: u64);
    fn memory_barrier(&self, scope: MTLBarrierScope);
    /// # Safety
    ///
    /// `icb` is 0 or a live `MTLIndirectCommandBuffer` and `executed` is valid.
    unsafe fn execute_icb(&self, icb: u64, executed: NSRange);
}

impl ComputeSink for Encoder {
    fn dispatch_threadgroups(&self, grid: MTLSize, threads: MTLSize) {
        self.dispatchThreadgroups_threadsPerThreadgroup(grid, threads);
    }

    fn dispatch_threads(&self, grid: MTLSize, threads: MTLSize) {
        self.dispatchThreads_threadsPerThreadgroup(grid, threads);
    }

    unsafe fn dispatch_indirect(&self, buffer: u64, offset: usize, threads: MTLSize) {
        // SAFETY: caller contract guarantees `buffer` is 0 or a live `MTLBuffer`.
        let buf = unsafe { obj(buffer) };
        // SAFETY: caller contract guarantees valid indirect dispatch parameters.
        unsafe { self.dispatch_threadgroups_indirect(buf, offset, threads) };
    }

    unsafe fn set_pso(&self, pso: u64) {
        // SAFETY: caller contract guarantees `pso` is 0 or a live `MTLComputePipelineState`.
        self.set_pipeline_state(unsafe { obj(pso) });
    }

    unsafe fn set_buffer(&self, buffer: u64, offset: usize, index: usize) {
        // SAFETY: caller contract guarantees `buffer` is 0 or a live `MTLBuffer`.
        let buf = unsafe { obj(buffer) };
        // SAFETY: caller contract guarantees valid `offset` and `index`.
        unsafe { self.setBuffer_offset_atIndex(buf, offset, index) };
    }

    unsafe fn set_buffer_offset(&self, offset: usize, index: usize) {
        // SAFETY: caller contract guarantees valid `offset` and `index`.
        unsafe { self.setBufferOffset_atIndex(offset, index) };
    }

    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage) {
        // SAFETY: caller contract guarantees `resource` is 0 or a live `MTLResource`.
        RawCompute::use_resource(self, unsafe { obj(resource) }, usage);
    }

    unsafe fn set_bytes(&self, bytes: *const c_void, length: usize, index: usize) {
        // SAFETY: caller contract guarantees `bytes` is readable for `length` and valid `index`.
        unsafe { RawCompute::set_bytes(self, bytes, length, index) };
    }

    unsafe fn set_texture(&self, texture: u64, index: usize) {
        // SAFETY: caller contract guarantees `texture` is 0 or a live `MTLTexture`.
        let tex = unsafe { obj(texture) };
        // SAFETY: caller contract guarantees valid `index`.
        unsafe { self.setTexture_atIndex(tex, index) };
    }

    unsafe fn update_fence(&self, fence: u64) {
        // SAFETY: caller contract guarantees `fence` is 0 or a live `MTLFence`.
        RawCompute::update_fence(self, unsafe { obj(fence) });
    }

    unsafe fn wait_fence(&self, fence: u64) {
        // SAFETY: caller contract guarantees `fence` is 0 or a live `MTLFence`.
        RawCompute::wait_for_fence(self, unsafe { obj(fence) });
    }

    fn memory_barrier(&self, scope: MTLBarrierScope) {
        self.memoryBarrierWithScope(scope);
    }

    unsafe fn execute_icb(&self, icb: u64, executed: NSRange) {
        // SAFETY: caller contract guarantees `icb` is 0 or a live `MTLIndirectCommandBuffer`.
        let buf = unsafe { obj(icb) };
        // SAFETY: caller contract guarantees valid executed range.
        unsafe { RawCompute::execute_commands(self, buf, executed) };
    }
}

type ImpDispatch = unsafe extern "C" fn(*mut AnyObject, Sel, MTLSize, MTLSize);
type ImpDispatchIndirect =
    unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, usize, MTLSize);
type ImpObj = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject);
type ImpObjUsizeUsize = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, usize, usize);
type ImpUsizeUsize = unsafe extern "C" fn(*mut AnyObject, Sel, usize, usize);
type ImpObjUsize = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, usize);
type ImpBytes = unsafe extern "C" fn(*mut AnyObject, Sel, *const c_void, usize, usize);
type ImpUsize = unsafe extern "C" fn(*mut AnyObject, Sel, usize);

/// Resolved Objective-C `(Sel, IMP)` pairs for hot `MTLComputeCommandEncoder` selectors.
pub(super) struct ComputeImps {
    dispatch_threadgroups: (Sel, ImpDispatch),
    dispatch_threads: (Sel, ImpDispatch),
    dispatch_indirect: (Sel, ImpDispatchIndirect),
    set_pso: (Sel, ImpObj),
    set_buffer: (Sel, ImpObjUsizeUsize),
    set_buffer_offset: (Sel, ImpUsizeUsize),
    use_resource: (Sel, ImpObjUsize),
    set_bytes: (Sel, ImpBytes),
    set_texture: (Sel, ImpObjUsize),
    update_fence: (Sel, ImpObj),
    wait_fence: (Sel, ImpObj),
    memory_barrier: (Sel, ImpUsize),
}

#[cfg(target_arch = "aarch64")]
static COMPUTE_IMPS_CACHE: ClassImpCache<ComputeImps> = ClassImpCache::new();

#[cfg(target_arch = "aarch64")]
type ComputeTlsSlot = Cell<(usize, Option<&'static ComputeImps>)>;

#[cfg(target_arch = "aarch64")]
thread_local! {
    static COMPUTE_IMPS_TLS: ComputeTlsSlot = const { Cell::new((0, None)) };
}

impl ComputeImps {
    pub(super) fn for_encoder(encoder: &Encoder) -> Option<&'static Self> {
        #[cfg(target_arch = "aarch64")]
        {
            COMPUTE_IMPS_CACHE.get(&COMPUTE_IMPS_TLS, encoder, Self::resolve)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = encoder;
            None
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn resolve(cls: &AnyClass) -> Option<Self> {
        Some(Self {
            dispatch_threadgroups: res_imp!(cls, c"dispatchThreadgroups:threadsPerThreadgroup:")?,
            dispatch_threads: res_imp!(cls, c"dispatchThreads:threadsPerThreadgroup:")?,
            dispatch_indirect: res_imp!(
                cls,
                c"dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:"
            )?,
            set_pso: res_imp!(cls, c"setComputePipelineState:")?,
            set_buffer: res_imp!(cls, c"setBuffer:offset:atIndex:")?,
            set_buffer_offset: res_imp!(cls, c"setBufferOffset:atIndex:")?,
            use_resource: res_imp!(cls, c"useResource:usage:")?,
            set_bytes: res_imp!(cls, c"setBytes:length:atIndex:")?,
            set_texture: res_imp!(cls, c"setTexture:atIndex:")?,
            update_fence: res_imp!(cls, c"updateFence:")?,
            wait_fence: res_imp!(cls, c"waitForFence:")?,
            memory_barrier: res_imp!(cls, c"memoryBarrierWithScope:")?,
        })
    }
}

/// Compute encoder sink dispatching hot methods directly through cached `(Sel, IMP)` pairs.
pub(super) struct DirectCompute<'a> {
    pub(super) raw: *mut AnyObject,
    pub(super) fallback: &'a Encoder,
    pub(super) imps: &'a ComputeImps,
}

impl ComputeSink for DirectCompute<'_> {
    fn dispatch_threadgroups(&self, grid: MTLSize, threads: MTLSize) {
        let (sel, imp) = self.imps.dispatch_threadgroups;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, grid, threads) };
    }

    fn dispatch_threads(&self, grid: MTLSize, threads: MTLSize) {
        let (sel, imp) = self.imps.dispatch_threads;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, grid, threads) };
    }

    unsafe fn dispatch_indirect(&self, buffer: u64, offset: usize, threads: MTLSize) {
        let (sel, imp) = self.imps.dispatch_indirect;
        // SAFETY: caller contract guarantees `buffer` is 0 or live and valid parameters.
        unsafe { imp(self.raw, sel, raw_obj(buffer), offset, threads) };
    }

    unsafe fn set_pso(&self, pso: u64) {
        let (sel, imp) = self.imps.set_pso;
        // SAFETY: caller contract guarantees `pso` is 0 or a live `MTLComputePipelineState`.
        unsafe { imp(self.raw, sel, raw_obj(pso)) };
    }

    unsafe fn set_buffer(&self, buffer: u64, offset: usize, index: usize) {
        let (sel, imp) = self.imps.set_buffer;
        // SAFETY: caller contract guarantees live encoder, buffer (or 0), offset, and index.
        unsafe { imp(self.raw, sel, raw_obj(buffer), offset, index) };
    }

    unsafe fn set_buffer_offset(&self, offset: usize, index: usize) {
        let (sel, imp) = self.imps.set_buffer_offset;
        // SAFETY: caller contract guarantees live encoder, offset, and index.
        unsafe { imp(self.raw, sel, offset, index) };
    }

    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage) {
        let (sel, imp) = self.imps.use_resource;
        // SAFETY: caller contract guarantees `resource` is 0 or a live `MTLResource`.
        unsafe { imp(self.raw, sel, raw_obj(resource), usage.0) };
    }

    unsafe fn set_bytes(&self, bytes: *const c_void, length: usize, index: usize) {
        let (sel, imp) = self.imps.set_bytes;
        // SAFETY: caller contract guarantees `bytes` is readable for `length` and valid `index`.
        unsafe { imp(self.raw, sel, bytes, length, index) };
    }

    unsafe fn set_texture(&self, texture: u64, index: usize) {
        let (sel, imp) = self.imps.set_texture;
        // SAFETY: caller contract guarantees `texture` is 0 or a live `MTLTexture`.
        unsafe { imp(self.raw, sel, raw_obj(texture), index) };
    }

    unsafe fn update_fence(&self, fence: u64) {
        let (sel, imp) = self.imps.update_fence;
        // SAFETY: caller contract guarantees `fence` is 0 or a live `MTLFence`.
        unsafe { imp(self.raw, sel, raw_obj(fence)) };
    }

    unsafe fn wait_fence(&self, fence: u64) {
        let (sel, imp) = self.imps.wait_fence;
        // SAFETY: caller contract guarantees `fence` is 0 or a live `MTLFence`.
        unsafe { imp(self.raw, sel, raw_obj(fence)) };
    }

    fn memory_barrier(&self, scope: MTLBarrierScope) {
        let (sel, imp) = self.imps.memory_barrier;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, scope.0) };
    }

    unsafe fn execute_icb(&self, icb: u64, executed: NSRange) {
        // SAFETY: caller contract guarantees valid ICB handle and range.
        unsafe { self.fallback.execute_icb(icb, executed) };
    }
}

/// One command on the encoder; Nop and unknown types send nothing.
///
/// # Safety
///
/// `at` points to a live node of type `ty`, of the structure the type names, whose handles are 0
/// or live objects of their kinds.
unsafe fn encode<E: ComputeSink>(encoder: &E, state: &mut ComputeState, ty: u16, at: MemPtr) {
    match ty {
        WMT_COMPUTE_COMMAND_DISPATCH => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeDispatch>(at) };
            encoder.dispatch_threadgroups(size(&c.size), state.threadgroup);
        }
        WMT_COMPUTE_COMMAND_DISPATCH_THREADS => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeDispatch>(at) };
            encoder.dispatch_threads(size(&c.size), state.threadgroup);
        }
        WMT_COMPUTE_COMMAND_DISPATCH_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeDispatchIndirect>(at) };
            let offset = u64_to_usize(c.indirect_args_offset);
            // SAFETY: the C's send of the guest's values: Metal takes them as the C's.
            unsafe {
                encoder.dispatch_indirect(c.indirect_args_buffer, offset, state.threadgroup);
            };
        }
        WMT_COMPUTE_COMMAND_SET_PSO => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeSetpso>(at) };
            if state.pso != c.pso {
                state.pso = c.pso;
                // SAFETY: as above.
                unsafe { encoder.set_pso(c.pso) };
            }
            state.threadgroup = size(&c.threadgroup_size);
        }
        WMT_COMPUTE_COMMAND_SET_BUFFER => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeSetbuffer>(at) };
            let (offset, index) = (u64_to_usize(c.offset), usize::from(c.index));
            match state.buffers.set_buffer(index, c.buffer, offset) {
                BufferAction::Skip => return,
                BufferAction::SetOffset => {
                    // SAFETY: the C's send of the guest's values, as above.
                    unsafe { encoder.set_buffer_offset(offset, index) };
                    return;
                }
                BufferAction::SetBuffer => {}
            }
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.set_buffer(c.buffer, offset, index) };
        }
        WMT_COMPUTE_COMMAND_SET_BUFFER_OFFSET => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeSetbufferoffset>(at) };
            let (offset, index) = (u64_to_usize(c.offset), usize::from(c.index));
            if !state.buffers.set_offset(index, offset) {
                return;
            }
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.set_buffer_offset(offset, index) };
        }
        WMT_COMPUTE_COMMAND_USE_RESOURCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeUseresource>(at) };
            let usage = MTLResourceUsage(c.usage as usize);
            if state.use_resources.should_send(c.resource, usage.0, 1) {
                // SAFETY: as above.
                unsafe { encoder.use_resource(c.resource, usage) };
            }
        }
        WMT_COMPUTE_COMMAND_SET_BYTES => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeSetbytes>(at) };
            let (length, index) = (u64_to_usize(c.length), usize::from(c.index));
            state.buffers.invalidate(index);
            // SAFETY: the guest's `length` bytes at `bytes`, as the C passed them.
            unsafe { encoder.set_bytes(raw(c.bytes), length, index) };
        }
        WMT_COMPUTE_COMMAND_SET_TEXTURE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeSettexture>(at) };
            let index = usize::from(c.index);
            if state.textures.bind(index, c.texture) {
                // SAFETY: the C's send of the guest's values, as above.
                unsafe { encoder.set_texture(c.texture, index) };
            }
        }
        WMT_COMPUTE_COMMAND_UPDATE_FENCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeFenceOp>(at) };
            // SAFETY: as above.
            unsafe { encoder.update_fence(c.fence) };
        }
        WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeFenceOp>(at) };
            // SAFETY: as above.
            unsafe { encoder.wait_fence(c.fence) };
        }
        WMT_COMPUTE_COMMAND_MEMORY_BARRIER => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeMemoryBarrier>(at) };
            encoder.memory_barrier(MTLBarrierScope(usize::from(c.scope)));
        }
        WMT_COMPUTE_COMMAND_EXECUTE_COMMANDS_IN_BUFFER => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdComputeExecutecommands>(at) };
            let executed = range(c.location as usize, c.length as usize);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.execute_icb(c.indirect_command_buffer, executed) };
            state.buffers.clear();
            state.pso = u64::MAX;
        }
        _ => {}
    }
}
