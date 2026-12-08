//! Slot 38: a PE render command list on a render command encoder.

#[cfg(target_arch = "aarch64")]
use core::cell::Cell;
use core::{ffi::c_void, mem::MaybeUninit};

#[cfg(target_arch = "aarch64")]
use objc2::runtime::{AnyClass, Sel};
use objc2::{
    extern_methods,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLBarrierScope, MTLBuffer, MTLCullMode, MTLDepthClipMode, MTLFence, MTLIndexType,
    MTLIndirectCommandBuffer, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPipelineState,
    MTLRenderStages, MTLResource, MTLResourceUsage, MTLScissorRect, MTLSize, MTLTriangleFillMode,
    MTLViewport, MTLVisibilityResultMode, MTLWinding,
};
use winemetal_wire::{
    MemPtr, SM50_BINDING_INDEX_DRAW_ARGUMENTS, SM50_BINDING_INDEX_INDEX_BUFFER,
    SM50_BINDING_INDEX_INDIRECT_ARGUMENTS, UnixcallGenericObjCmdNoret,
    WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE, WMT_RENDER_COMMAND_DRAW,
    WMT_RENDER_COMMAND_DRAW_INDEXED, WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT,
    WMT_RENDER_COMMAND_DRAW_INDIRECT, WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS,
    WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS_INDIRECT, WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW,
    WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED,
    WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED_INDIRECT,
    WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDIRECT, WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW,
    WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED,
    WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED_INDIRECT,
    WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDIRECT,
    WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_RENDER_COMMAND_MEMORY_BARRIER,
    WMT_RENDER_COMMAND_SET_BLEND_FACTOR, WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF,
    WMT_RENDER_COMMAND_SET_DEPTH_STENCIL_STATE, WMT_RENDER_COMMAND_SET_DSSO,
    WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER, WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER_OFFSET,
    WMT_RENDER_COMMAND_SET_FRAGMENT_BYTES, WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE,
    WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE, WMT_RENDER_COMMAND_SET_MESH_BUFFER,
    WMT_RENDER_COMMAND_SET_MESH_BUFFER_OFFSET, WMT_RENDER_COMMAND_SET_OBJECT_BUFFER,
    WMT_RENDER_COMMAND_SET_OBJECT_BUFFER_OFFSET, WMT_RENDER_COMMAND_SET_PSO,
    WMT_RENDER_COMMAND_SET_RASTERIZER_STATE, WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
    WMT_RENDER_COMMAND_SET_SCISSOR_RECTS, WMT_RENDER_COMMAND_SET_STENCIL_REF,
    WMT_RENDER_COMMAND_SET_VERTEX_BUFFER, WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET,
    WMT_RENDER_COMMAND_SET_VERTEX_BYTES, WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE,
    WMT_RENDER_COMMAND_SET_VERTEX_TEXTURE, WMT_RENDER_COMMAND_SET_VIEWPORT,
    WMT_RENDER_COMMAND_SET_VIEWPORTS, WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
    WMT_RENDER_COMMAND_UPDATE_FENCE, WMT_RENDER_COMMAND_USE_RESOURCE,
    WMT_RENDER_COMMAND_WAIT_FOR_FENCE, WMTScissorRect, WMTViewport, WmtcmdBase,
    WmtcmdRenderDispatchThreadsPerTile, WmtcmdRenderDraw, WmtcmdRenderDrawIndexed,
    WmtcmdRenderDrawIndexedIndirect, WmtcmdRenderDrawIndirect, WmtcmdRenderDrawMeshthreadgroups,
    WmtcmdRenderDrawMeshthreadgroupsIndirect, WmtcmdRenderDxmtGeometryDraw,
    WmtcmdRenderDxmtGeometryDrawIndexed, WmtcmdRenderDxmtGeometryDrawIndexedIndirect,
    WmtcmdRenderDxmtGeometryDrawIndirect, WmtcmdRenderDxmtTessellationMeshDraw,
    WmtcmdRenderDxmtTessellationMeshDrawIndexed,
    WmtcmdRenderDxmtTessellationMeshDrawIndexedIndirect,
    WmtcmdRenderDxmtTessellationMeshDrawIndirect, WmtcmdRenderExecutecommands, WmtcmdRenderFenceOp,
    WmtcmdRenderMemoryBarrier, WmtcmdRenderSetblendcolor, WmtcmdRenderSetbuffer,
    WmtcmdRenderSetbufferoffset, WmtcmdRenderSetbytes, WmtcmdRenderSetdepthstencilstate,
    WmtcmdRenderSetdsso, WmtcmdRenderSetpso, WmtcmdRenderSetrasterizerstate,
    WmtcmdRenderSetsampler, WmtcmdRenderSetscissorrect, WmtcmdRenderSetscissorrects,
    WmtcmdRenderSetstencilref, WmtcmdRenderSettexture, WmtcmdRenderSetviewport,
    WmtcmdRenderSetviewports, WmtcmdRenderSetvisibilitymode, WmtcmdRenderUseresource,
};

#[cfg(target_arch = "aarch64")]
use super::imp::{ClassImpCache, res_imp};
use super::{
    BufferAction, BufferCache, SamplerCache, TextureCache, UseResourceCache, body, imp::raw_obj,
    range, raw, size,
};
use crate::{
    ffi::{AbortOnPanic, STATUS_SUCCESS, mem_ref, params},
    float_cast::u64_to_usize,
    handle::obj,
    histogram::{self, Kind},
};

type Encoder = ProtocolObject<dyn MTLRenderCommandEncoder>;
type Buffer = ProtocolObject<dyn MTLBuffer>;
type Fence = ProtocolObject<dyn MTLFence>;

#[derive(Clone, Copy)]
enum BufferStage {
    Vertex,
    Fragment,
    Mesh,
    Object,
}

const fn viewport_bits(v: &WMTViewport) -> [u64; 6] {
    [
        v.origin_x.to_bits(),
        v.origin_y.to_bits(),
        v.width.to_bits(),
        v.height.to_bits(),
        v.znear.to_bits(),
        v.zfar.to_bits(),
    ]
}

const fn scissor_key(r: &WMTScissorRect) -> [u64; 4] {
    [r.x, r.y, r.width, r.height]
}

/// Cached encoder state across a render command list.
///
/// Elides redundant Objective-C sends and turns same-buffer rebinds into lightweight
/// `*BufferOffset:atIndex:` updates.
struct RenderState {
    vertex_buffers: BufferCache,
    fragment_buffers: BufferCache,
    mesh_buffers: BufferCache,
    object_buffers: BufferCache,
    use_resources: UseResourceCache,
    vertex_textures: TextureCache,
    fragment_textures: TextureCache,
    vertex_samplers: SamplerCache,
    fragment_samplers: SamplerCache,
    pso: u64,
    dss: u64,
    stencil_ref: u32,
    fill_mode: u8,
    cull_mode: u8,
    depth_clip_mode: u8,
    winding: u8,
    depth_bias_bits: [u32; 3],
    has_scissors: bool,
    scissor_count: usize,
    scissors: [MaybeUninit<[u64; 4]>; 16],
    has_viewports: bool,
    viewport_count: usize,
    viewports: [MaybeUninit<[u64; 6]>; 16],
    has_blend_color: bool,
    blend_color_bits: [u32; 4],
    applied_visibility: Option<(u8, usize)>,
    pending_visibility: Option<(u8, usize)>,
}

impl RenderState {
    const fn new() -> Self {
        Self {
            vertex_buffers: BufferCache::new(),
            fragment_buffers: BufferCache::new(),
            mesh_buffers: BufferCache::new(),
            object_buffers: BufferCache::new(),
            use_resources: UseResourceCache::new(),
            vertex_textures: TextureCache::new(),
            fragment_textures: TextureCache::new(),
            vertex_samplers: SamplerCache::new(),
            fragment_samplers: SamplerCache::new(),
            pso: u64::MAX,
            dss: u64::MAX,
            stencil_ref: u32::MAX,
            fill_mode: u8::MAX,
            cull_mode: u8::MAX,
            depth_clip_mode: u8::MAX,
            winding: u8::MAX,
            depth_bias_bits: [u32::MAX; 3],
            has_scissors: false,
            scissor_count: 0,
            scissors: [const { MaybeUninit::uninit() }; 16],
            has_viewports: false,
            viewport_count: 0,
            viewports: [const { MaybeUninit::uninit() }; 16],
            has_blend_color: false,
            blend_color_bits: [0; 4],
            applied_visibility: None,
            pending_visibility: None,
        }
    }

    const fn buffer_cache_mut(&mut self, stage: BufferStage) -> &mut BufferCache {
        match stage {
            BufferStage::Vertex => &mut self.vertex_buffers,
            BufferStage::Fragment => &mut self.fragment_buffers,
            BufferStage::Mesh => &mut self.mesh_buffers,
            BufferStage::Object => &mut self.object_buffers,
        }
    }

    /// # Safety
    ///
    /// If `count > 0 && !ptr.is_null()`, `ptr` must point to `count` readable [`WMTViewport`]s.
    unsafe fn should_send_viewports(&mut self, ptr: *const WMTViewport, count: usize) -> bool {
        if count > 16 || (count > 0 && ptr.is_null()) {
            self.has_viewports = false;
            return true;
        }
        let slice = if count == 0 {
            &[]
        } else {
            // SAFETY: caller's contract guarantees `count` readable `WMTViewport` elements.
            unsafe { core::slice::from_raw_parts(ptr, count) }
        };
        if self.has_viewports
            && self.viewport_count == count
            && slice.iter().enumerate().all(|(i, v)| {
                // SAFETY: `self.has_viewports` guarantees indices `< self.viewport_count` are initialized.
                unsafe { self.viewports[i].assume_init() == viewport_bits(v) }
            })
        {
            return false;
        }
        for (i, v) in slice.iter().enumerate() {
            self.viewports[i].write(viewport_bits(v));
        }
        self.viewport_count = count;
        self.has_viewports = true;
        true
    }

    /// # Safety
    ///
    /// If `count > 0 && !ptr.is_null()`, `ptr` must point to `count` readable [`WMTScissorRect`]s.
    unsafe fn should_send_scissors(&mut self, ptr: *const WMTScissorRect, count: usize) -> bool {
        if count > 16 || (count > 0 && ptr.is_null()) {
            self.has_scissors = false;
            return true;
        }
        let slice = if count == 0 {
            &[]
        } else {
            // SAFETY: caller's contract guarantees `count` readable `WMTScissorRect` elements.
            unsafe { core::slice::from_raw_parts(ptr, count) }
        };
        if self.has_scissors
            && self.scissor_count == count
            && slice.iter().enumerate().all(|(i, r)| {
                // SAFETY: `self.has_scissors` guarantees indices `< self.scissor_count` are initialized.
                unsafe { self.scissors[i].assume_init() == scissor_key(r) }
            })
        {
            return false;
        }
        for (i, r) in slice.iter().enumerate() {
            self.scissors[i].write(scissor_key(r));
        }
        self.scissor_count = count;
        self.has_scissors = true;
        true
    }
}

/// Slot 38: each command of the list on the encoder, in order.
///
/// Nop and unknown types are skipped and the walk goes on. A nil encoder sends nothing, as the
/// C's sends to nil did.
///
/// # Safety
///
/// `args` points to the slot's params block, whose handles are 0 or live objects of their kinds;
/// `cmd_head` is null or the first node of a list the PE built: each node live and of the
/// structure its type names, its handles 0 or live objects, its `next` null or the next node.
#[unsafe(export_name = "_MTLRenderCommandEncoder_encodeCommands")]
pub unsafe extern "C-unwind" fn encode_commands(args: *mut c_void) -> i32 {
    let _guard = AbortOnPanic;
    // SAFETY: the caller's contract.
    let p = unsafe { params::<UnixcallGenericObjCmdNoret>(args) };
    // SAFETY: as above.
    let Some(encoder) = (unsafe { obj::<Encoder>(p.encoder) }) else {
        return STATUS_SUCCESS;
    };
    let mut counted = histogram::list(Kind::Render);
    // SAFETY: the caller's contract.
    unsafe { histogram::dump(&Kind::Render, p.cmd_head) };
    let mut on_cmd = |ty| {
        if let Some(list) = counted.as_mut() {
            list.record(ty);
        }
    };
    if let Some(imps) = RenderImps::for_encoder(encoder) {
        let direct = DirectRender {
            raw: core::ptr::from_ref(encoder).cast::<AnyObject>().cast_mut(),
            fallback: encoder,
            imps,
        };
        // SAFETY: `direct` wraps the live `encoder` and the caller guarantees `p.cmd_head`.
        unsafe { encode_slice(&direct, p.cmd_head, &mut on_cmd) };
    } else {
        // SAFETY: the caller's contract.
        unsafe { encode_slice(encoder, p.cmd_head, &mut on_cmd) };
    }
    histogram::finish(counted);
    STATUS_SUCCESS
}

/// Encodes a command list slice onto `encoder` with fresh per-slice [`RenderState`].
///
/// # Safety
///
/// `cmd_head` must be null or the head of a valid linked command list matching the PE wire
/// contract.
unsafe fn encode_slice<E: RenderSink>(encoder: &E, mut at: MemPtr, mut on_cmd: impl FnMut(u16)) {
    let mut state = RenderState::new();
    // SAFETY: the caller's contract guarantees `at` and each `cmd.next` are readable wire headers.
    while let Some(cmd) = unsafe { mem_ref::<WmtcmdBase>(at) } {
        on_cmd(cmd.r#type);
        // SAFETY: the caller's contract guarantees each command node matches its `cmd.r#type`.
        unsafe { encode(encoder, &mut state, cmd.r#type, at) };
        at = cmd.next;
    }
    flush_visibility(encoder, &mut state);
}

/// The render sends a list's commands make, each object parameter nullable: 0 goes out as nil.
trait RawRender {
    // allow: the class of CONVENTIONS' exception 4: Metal's selector takes these arguments one by
    // one, and a re-declaration must take them as the selector does.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_indexed(
        &self,
        primitive_type: MTLPrimitiveType,
        index_count: usize,
        index_type: MTLIndexType,
        index_buffer: Option<&Buffer>,
        index_buffer_offset: usize,
        instance_count: usize,
        base_vertex: isize,
        base_instance: usize,
    );
    unsafe fn draw_indirect(
        &self,
        primitive_type: MTLPrimitiveType,
        indirect_buffer: Option<&Buffer>,
        indirect_buffer_offset: usize,
    );
    unsafe fn draw_indexed_indirect(
        &self,
        primitive_type: MTLPrimitiveType,
        index_type: MTLIndexType,
        index_buffer: Option<&Buffer>,
        index_buffer_offset: usize,
        indirect_buffer: Option<&Buffer>,
        indirect_buffer_offset: usize,
    );
    unsafe fn draw_mesh_threadgroups_indirect(
        &self,
        indirect_buffer: Option<&Buffer>,
        indirect_buffer_offset: usize,
        threads_per_object_threadgroup: MTLSize,
        threads_per_mesh_threadgroup: MTLSize,
    );
    fn use_resource(
        &self,
        resource: Option<&ProtocolObject<dyn MTLResource>>,
        usage: MTLResourceUsage,
        stages: MTLRenderStages,
    );
    unsafe fn set_vertex_bytes(&self, bytes: *const c_void, length: usize, index: usize);
    unsafe fn set_fragment_bytes(&self, bytes: *const c_void, length: usize, index: usize);
    unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize);
    unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize);
    fn set_pipeline_state(&self, state: Option<&ProtocolObject<dyn MTLRenderPipelineState>>);
    fn update_fence(&self, fence: Option<&Fence>, stages: MTLRenderStages);
    fn wait_for_fence(&self, fence: Option<&Fence>, stages: MTLRenderStages);
    unsafe fn execute_commands(
        &self,
        buffer: Option<&ProtocolObject<dyn MTLIndirectCommandBuffer>>,
        range: NSRange,
    );
}

impl RawRender for Encoder {
    extern_methods!(
        /// `-drawIndexedPrimitives:indexCount:indexType:indexBuffer:…:baseInstance:`.
        #[unsafe(method(drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:))]
        #[unsafe(method_family = none)]
        unsafe fn draw_indexed(
            &self,
            primitive_type: MTLPrimitiveType,
            index_count: usize,
            index_type: MTLIndexType,
            index_buffer: Option<&Buffer>,
            index_buffer_offset: usize,
            instance_count: usize,
            base_vertex: isize,
            base_instance: usize,
        );

        /// `-drawPrimitives:indirectBuffer:indirectBufferOffset:`.
        #[unsafe(method(drawPrimitives:indirectBuffer:indirectBufferOffset:))]
        #[unsafe(method_family = none)]
        unsafe fn draw_indirect(
            &self,
            primitive_type: MTLPrimitiveType,
            indirect_buffer: Option<&Buffer>,
            indirect_buffer_offset: usize,
        );

        /// `-drawIndexedPrimitives:indexType:indexBuffer:…:indirectBufferOffset:`.
        #[unsafe(method(drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:))]
        #[unsafe(method_family = none)]
        unsafe fn draw_indexed_indirect(
            &self,
            primitive_type: MTLPrimitiveType,
            index_type: MTLIndexType,
            index_buffer: Option<&Buffer>,
            index_buffer_offset: usize,
            indirect_buffer: Option<&Buffer>,
            indirect_buffer_offset: usize,
        );

        /// `-drawMeshThreadgroupsWithIndirectBuffer:…:threadsPerMeshThreadgroup:`.
        #[unsafe(method(drawMeshThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerObjectThreadgroup:threadsPerMeshThreadgroup:))]
        #[unsafe(method_family = none)]
        unsafe fn draw_mesh_threadgroups_indirect(
            &self,
            indirect_buffer: Option<&Buffer>,
            indirect_buffer_offset: usize,
            threads_per_object_threadgroup: MTLSize,
            threads_per_mesh_threadgroup: MTLSize,
        );

        /// `-useResource:usage:stages:`.
        #[unsafe(method(useResource:usage:stages:))]
        #[unsafe(method_family = none)]
        fn use_resource(
            &self,
            resource: Option<&ProtocolObject<dyn MTLResource>>,
            usage: MTLResourceUsage,
            stages: MTLRenderStages,
        );

        /// `-setVertexBytes:length:atIndex:`, the guest's address as it is.
        #[unsafe(method(setVertexBytes:length:atIndex:))]
        #[unsafe(method_family = none)]
        unsafe fn set_vertex_bytes(&self, bytes: *const c_void, length: usize, index: usize);

        /// `-setFragmentBytes:length:atIndex:`, the guest's address as it is.
        #[unsafe(method(setFragmentBytes:length:atIndex:))]
        #[unsafe(method_family = none)]
        unsafe fn set_fragment_bytes(&self, bytes: *const c_void, length: usize, index: usize);

        /// `-setViewports:count:`, the guest's address as it is.
        #[unsafe(method(setViewports:count:))]
        #[unsafe(method_family = none)]
        unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize);

        /// `-setScissorRects:count:`, the guest's address as it is.
        #[unsafe(method(setScissorRects:count:))]
        #[unsafe(method_family = none)]
        unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize);

        /// `-setRenderPipelineState:`.
        #[unsafe(method(setRenderPipelineState:))]
        #[unsafe(method_family = none)]
        fn set_pipeline_state(&self, state: Option<&ProtocolObject<dyn MTLRenderPipelineState>>);

        /// `-updateFence:afterStages:`.
        #[unsafe(method(updateFence:afterStages:))]
        #[unsafe(method_family = none)]
        fn update_fence(&self, fence: Option<&Fence>, stages: MTLRenderStages);

        /// `-waitForFence:beforeStages:`.
        #[unsafe(method(waitForFence:beforeStages:))]
        #[unsafe(method_family = none)]
        fn wait_for_fence(&self, fence: Option<&Fence>, stages: MTLRenderStages);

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

trait RenderSink {
    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage, stages: MTLRenderStages);
    unsafe fn set_stage_buffer(&self, stage: BufferStage, buffer: u64, offset: usize, index: usize);
    unsafe fn set_stage_buffer_offset(&self, stage: BufferStage, offset: usize, index: usize);
    unsafe fn set_stage_bytes(
        &self,
        stage: BufferStage,
        bytes: *const c_void,
        length: usize,
        index: usize,
    );
    unsafe fn set_vertex_texture(&self, texture: u64, index: usize);
    unsafe fn set_vertex_sampler(&self, sampler: u64, index: usize);
    unsafe fn set_fragment_texture(&self, texture: u64, index: usize);
    unsafe fn set_fragment_sampler(&self, sampler: u64, index: usize);
    fn set_triangle_fill_mode(&self, mode: MTLTriangleFillMode);
    fn set_cull_mode(&self, mode: MTLCullMode);
    fn set_depth_clip_mode(&self, mode: MTLDepthClipMode);
    fn set_depth_bias(&self, depth_bias: f32, slope_scale: f32, clamp: f32);
    fn set_front_facing_winding(&self, winding: MTLWinding);
    unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize);
    fn set_viewport(&self, viewport: MTLViewport);
    unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize);
    fn set_scissor_rect(&self, rect: MTLScissorRect);
    unsafe fn set_pso(&self, pso: u64);
    unsafe fn set_dss(&self, dss: u64);
    fn set_stencil_ref(&self, sref: u32);
    fn set_blend_color(&self, red: f32, green: f32, blue: f32, alpha: f32);
    fn set_visibility_mode(&self, mode: MTLVisibilityResultMode, offset: usize);
    unsafe fn draw_primitives(&self, c: &WmtcmdRenderDraw);
    unsafe fn draw_indexed_primitives(&self, c: &WmtcmdRenderDrawIndexed);
    unsafe fn draw_indirect_primitives(&self, c: &WmtcmdRenderDrawIndirect);
    unsafe fn draw_indexed_indirect_primitives(&self, c: &WmtcmdRenderDrawIndexedIndirect);
    fn draw_mesh_tg(&self, c: &WmtcmdRenderDrawMeshthreadgroups);
    unsafe fn draw_mesh_tg_indirect(&self, c: &WmtcmdRenderDrawMeshthreadgroupsIndirect);
    fn draw_mesh_grid(&self, grid: MTLSize, object: MTLSize, mesh: MTLSize);
    unsafe fn draw_mesh_grid_indirect(
        &self,
        buffer: u64,
        offset: u64,
        object: MTLSize,
        mesh_width: usize,
    );
    fn memory_barrier(&self, c: &WmtcmdRenderMemoryBarrier);
    unsafe fn wait_fence(&self, fence: u64, stages: MTLRenderStages);
    unsafe fn update_fence(&self, fence: u64, stages: MTLRenderStages);
    fn dispatch_tile(&self, size: MTLSize);
    unsafe fn execute_icb(&self, icb: u64, executed: NSRange);
}

impl RenderSink for Encoder {
    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage, stages: MTLRenderStages) {
        // SAFETY: the caller's contract guarantees `resource` is 0 or a live `MTLResource`.
        let r = unsafe { obj(resource) };
        RawRender::use_resource(self, r, usage, stages);
    }

    unsafe fn set_stage_buffer(
        &self,
        stage: BufferStage,
        buffer: u64,
        offset: usize,
        index: usize,
    ) {
        // SAFETY: the caller's contract guarantees `buffer` is 0 or a live `MTLBuffer`.
        let buf = unsafe { obj(buffer) };
        match stage {
            BufferStage::Vertex => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setVertexBuffer_offset_atIndex(buf, offset, index) };
            }
            BufferStage::Fragment => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setFragmentBuffer_offset_atIndex(buf, offset, index) };
            }
            BufferStage::Mesh => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setMeshBuffer_offset_atIndex(buf, offset, index) };
            }
            BufferStage::Object => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setObjectBuffer_offset_atIndex(buf, offset, index) };
            }
        }
    }

    unsafe fn set_stage_buffer_offset(&self, stage: BufferStage, offset: usize, index: usize) {
        match stage {
            BufferStage::Vertex => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setVertexBufferOffset_atIndex(offset, index) };
            }
            BufferStage::Fragment => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setFragmentBufferOffset_atIndex(offset, index) };
            }
            BufferStage::Mesh => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setMeshBufferOffset_atIndex(offset, index) };
            }
            BufferStage::Object => {
                // SAFETY: caller guarantees valid `offset` and `index`.
                unsafe { self.setObjectBufferOffset_atIndex(offset, index) };
            }
        }
    }

    unsafe fn set_stage_bytes(
        &self,
        stage: BufferStage,
        bytes: *const c_void,
        length: usize,
        index: usize,
    ) {
        match stage {
            BufferStage::Vertex => {
                // SAFETY: caller guarantees `bytes` is readable for `length`.
                unsafe { RawRender::set_vertex_bytes(self, bytes, length, index) };
            }
            BufferStage::Fragment => {
                // SAFETY: caller guarantees `bytes` is readable for `length`.
                unsafe { RawRender::set_fragment_bytes(self, bytes, length, index) };
            }
            BufferStage::Mesh | BufferStage::Object => {}
        }
    }

    unsafe fn set_vertex_texture(&self, texture: u64, index: usize) {
        // SAFETY: caller guarantees `texture` is 0 or a live `MTLTexture`.
        let t = unsafe { obj(texture) };
        // SAFETY: caller guarantees valid `index`.
        unsafe { self.setVertexTexture_atIndex(t, index) };
    }

    unsafe fn set_vertex_sampler(&self, sampler: u64, index: usize) {
        // SAFETY: caller guarantees `sampler` is 0 or a live `MTLSamplerState`.
        let s = unsafe { obj(sampler) };
        // SAFETY: caller guarantees valid `index`.
        unsafe { self.setVertexSamplerState_atIndex(s, index) };
    }

    unsafe fn set_fragment_texture(&self, texture: u64, index: usize) {
        // SAFETY: caller guarantees `texture` is 0 or a live `MTLTexture`.
        let t = unsafe { obj(texture) };
        // SAFETY: caller guarantees valid `index`.
        unsafe { self.setFragmentTexture_atIndex(t, index) };
    }

    unsafe fn set_fragment_sampler(&self, sampler: u64, index: usize) {
        // SAFETY: caller guarantees `sampler` is 0 or a live `MTLSamplerState`.
        let s = unsafe { obj(sampler) };
        // SAFETY: caller guarantees valid `index`.
        unsafe { self.setFragmentSamplerState_atIndex(s, index) };
    }

    fn set_triangle_fill_mode(&self, mode: MTLTriangleFillMode) {
        self.setTriangleFillMode(mode);
    }

    fn set_cull_mode(&self, mode: MTLCullMode) {
        self.setCullMode(mode);
    }

    fn set_depth_clip_mode(&self, mode: MTLDepthClipMode) {
        self.setDepthClipMode(mode);
    }

    fn set_depth_bias(&self, depth_bias: f32, slope_scale: f32, clamp: f32) {
        self.setDepthBias_slopeScale_clamp(depth_bias, slope_scale, clamp);
    }

    fn set_front_facing_winding(&self, winding: MTLWinding) {
        self.setFrontFacingWinding(winding);
    }

    unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize) {
        // SAFETY: caller guarantees `viewports` holds `count` elements.
        unsafe { RawRender::set_viewports(self, viewports, count) };
    }

    fn set_viewport(&self, viewport: MTLViewport) {
        self.setViewport(viewport);
    }

    unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize) {
        // SAFETY: caller guarantees `rects` holds `count` elements.
        unsafe { RawRender::set_scissor_rects(self, rects, count) };
    }

    fn set_scissor_rect(&self, rect: MTLScissorRect) {
        self.setScissorRect(rect);
    }

    unsafe fn set_pso(&self, pso: u64) {
        // SAFETY: caller guarantees `pso` is 0 or a live `MTLRenderPipelineState`.
        let p = unsafe { obj(pso) };
        RawRender::set_pipeline_state(self, p);
    }

    unsafe fn set_dss(&self, dss: u64) {
        // SAFETY: caller guarantees `dss` is 0 or a live `MTLDepthStencilState`.
        let d = unsafe { obj(dss) };
        self.setDepthStencilState(d);
    }

    fn set_stencil_ref(&self, sref: u32) {
        self.setStencilReferenceValue(sref);
    }

    fn set_blend_color(&self, red: f32, green: f32, blue: f32, alpha: f32) {
        self.setBlendColorRed_green_blue_alpha(red, green, blue, alpha);
    }

    fn set_visibility_mode(&self, mode: MTLVisibilityResultMode, offset: usize) {
        self.setVisibilityResultMode_offset(mode, offset);
    }

    unsafe fn draw_primitives(&self, c: &WmtcmdRenderDraw) {
        let primitive = MTLPrimitiveType(usize::from(c.primitive_type));
        // SAFETY: caller's contract guarantees Metal draw arguments match the C call.
        unsafe {
            self.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                primitive,
                u64_to_usize(c.vertex_start),
                u64_to_usize(c.vertex_count),
                c.instance_count as usize,
                c.base_instance as usize,
            );
        }
    }

    unsafe fn draw_indexed_primitives(&self, c: &WmtcmdRenderDrawIndexed) {
        // SAFETY: caller guarantees `index_buffer` is 0 or a live `MTLBuffer`.
        let index_buffer = unsafe { obj(c.index_buffer) };
        // SAFETY: caller guarantees Metal draw arguments match the C call.
        unsafe {
            RawRender::draw_indexed(
                self,
                MTLPrimitiveType(usize::from(c.primitive_type)),
                u64_to_usize(c.index_count),
                MTLIndexType(usize::from(c.index_type)),
                index_buffer,
                u64_to_usize(c.index_buffer_offset),
                c.instance_count as usize,
                c.base_vertex as isize,
                c.base_instance as usize,
            );
        }
    }

    unsafe fn draw_indirect_primitives(&self, c: &WmtcmdRenderDrawIndirect) {
        // SAFETY: caller guarantees `indirect_args_buffer` is 0 or a live `MTLBuffer`.
        let buffer = unsafe { obj(c.indirect_args_buffer) };
        let primitive = MTLPrimitiveType(usize::from(c.primitive_type));
        let offset = u64_to_usize(c.indirect_args_offset);
        // SAFETY: caller guarantees valid indirect draw parameters.
        unsafe { RawRender::draw_indirect(self, primitive, buffer, offset) };
    }

    unsafe fn draw_indexed_indirect_primitives(&self, c: &WmtcmdRenderDrawIndexedIndirect) {
        // SAFETY: caller guarantees `index_buffer` is 0 or a live `MTLBuffer`.
        let index_buffer = unsafe { obj(c.index_buffer) };
        // SAFETY: caller guarantees `indirect_args_buffer` is 0 or a live `MTLBuffer`.
        let indirect_buffer = unsafe { obj(c.indirect_args_buffer) };
        // SAFETY: caller guarantees valid indirect indexed draw parameters.
        unsafe {
            RawRender::draw_indexed_indirect(
                self,
                MTLPrimitiveType(usize::from(c.primitive_type)),
                MTLIndexType(usize::from(c.index_type)),
                index_buffer,
                u64_to_usize(c.index_buffer_offset),
                indirect_buffer,
                u64_to_usize(c.indirect_args_offset),
            );
        }
    }

    fn draw_mesh_tg(&self, c: &WmtcmdRenderDrawMeshthreadgroups) {
        self.drawMeshThreadgroups_threadsPerObjectThreadgroup_threadsPerMeshThreadgroup(
            size(&c.threadgroup_per_grid),
            size(&c.object_threadgroup_size),
            size(&c.mesh_threadgroup_size),
        );
    }

    unsafe fn draw_mesh_tg_indirect(&self, c: &WmtcmdRenderDrawMeshthreadgroupsIndirect) {
        // SAFETY: caller guarantees `indirect_args_buffer` is 0 or a live `MTLBuffer`.
        let buffer = unsafe { obj(c.indirect_args_buffer) };
        // SAFETY: caller guarantees valid indirect mesh dispatch parameters.
        unsafe {
            RawRender::draw_mesh_threadgroups_indirect(
                self,
                buffer,
                u64_to_usize(c.indirect_args_offset),
                size(&c.object_threadgroup_size),
                size(&c.mesh_threadgroup_size),
            );
        }
    }

    fn draw_mesh_grid(&self, grid: MTLSize, object: MTLSize, mesh: MTLSize) {
        self.drawMeshThreadgroups_threadsPerObjectThreadgroup_threadsPerMeshThreadgroup(
            grid, object, mesh,
        );
    }

    unsafe fn draw_mesh_grid_indirect(
        &self,
        buffer: u64,
        offset: u64,
        object: MTLSize,
        mesh_width: usize,
    ) {
        // SAFETY: caller guarantees `buffer` is 0 or a live `MTLBuffer`.
        let dispatch = unsafe { obj(buffer) };
        let mesh = threads(mesh_width, 1);
        // SAFETY: caller guarantees valid indirect mesh dispatch parameters.
        unsafe {
            RawRender::draw_mesh_threadgroups_indirect(
                self,
                dispatch,
                u64_to_usize(offset),
                object,
                mesh,
            );
        }
    }

    fn memory_barrier(&self, c: &WmtcmdRenderMemoryBarrier) {
        self.memoryBarrierWithScope_afterStages_beforeStages(
            MTLBarrierScope(usize::from(c.scope)),
            MTLRenderStages(usize::from(c.stages_after)),
            MTLRenderStages(usize::from(c.stages_before)),
        );
    }

    unsafe fn wait_fence(&self, fence: u64, stages: MTLRenderStages) {
        // SAFETY: caller guarantees `fence` is 0 or a live `MTLFence`.
        let f = unsafe { obj(fence) };
        RawRender::wait_for_fence(self, f, stages);
    }

    unsafe fn update_fence(&self, fence: u64, stages: MTLRenderStages) {
        // SAFETY: caller guarantees `fence` is 0 or a live `MTLFence`.
        let f = unsafe { obj(fence) };
        RawRender::update_fence(self, f, stages);
    }

    fn dispatch_tile(&self, sz: MTLSize) {
        self.dispatchThreadsPerTile(sz);
    }

    unsafe fn execute_icb(&self, icb: u64, executed: NSRange) {
        // SAFETY: caller guarantees `icb` is 0 or a live `MTLIndirectCommandBuffer`.
        let buffer = unsafe { obj(icb) };
        // SAFETY: caller guarantees valid executed range.
        unsafe { RawRender::execute_commands(self, buffer, executed) };
    }
}

type ImpObjUsizeUsize = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, usize, usize);
type ImpUsizeUsize = unsafe extern "C" fn(*mut AnyObject, Sel, usize, usize);
type ImpBytes = unsafe extern "C" fn(*mut AnyObject, Sel, *const c_void, usize, usize);
type ImpObjUsize = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, usize);
type ImpUsize = unsafe extern "C" fn(*mut AnyObject, Sel, usize);
type ImpF32x3 = unsafe extern "C" fn(*mut AnyObject, Sel, f32, f32, f32);
type ImpViewports = unsafe extern "C" fn(*mut AnyObject, Sel, *const MTLViewport, usize);
type ImpViewport = unsafe extern "C" fn(*mut AnyObject, Sel, MTLViewport);
type ImpScissors = unsafe extern "C" fn(*mut AnyObject, Sel, *const MTLScissorRect, usize);
type ImpScissor = unsafe extern "C" fn(*mut AnyObject, Sel, MTLScissorRect);
type ImpObj = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject);
type ImpU32 = unsafe extern "C" fn(*mut AnyObject, Sel, u32);
type ImpF32x4 = unsafe extern "C" fn(*mut AnyObject, Sel, f32, f32, f32, f32);
type ImpDraw = unsafe extern "C" fn(*mut AnyObject, Sel, usize, usize, usize, usize, usize);
type ImpDrawIndexed = unsafe extern "C" fn(
    *mut AnyObject,
    Sel,
    usize,
    usize,
    usize,
    *mut AnyObject,
    usize,
    usize,
    isize,
    usize,
);
type ImpDrawIndirect = unsafe extern "C" fn(*mut AnyObject, Sel, usize, *mut AnyObject, usize);
type ImpDrawIndexedIndirect = unsafe extern "C" fn(
    *mut AnyObject,
    Sel,
    usize,
    usize,
    *mut AnyObject,
    usize,
    *mut AnyObject,
    usize,
);
type ImpBarrier = unsafe extern "C" fn(*mut AnyObject, Sel, usize, usize, usize);

/// Resolved Objective-C `(Sel, IMP)` pairs for hot `MTLRenderCommandEncoder` selectors.
struct RenderImps {
    use_resource: (Sel, ImpObjUsizeUsize),
    set_vertex_buffer: (Sel, ImpObjUsizeUsize),
    set_fragment_buffer: (Sel, ImpObjUsizeUsize),
    set_vertex_buffer_offset: (Sel, ImpUsizeUsize),
    set_fragment_buffer_offset: (Sel, ImpUsizeUsize),
    set_vertex_bytes: (Sel, ImpBytes),
    set_fragment_bytes: (Sel, ImpBytes),
    set_vertex_texture: (Sel, ImpObjUsize),
    set_fragment_texture: (Sel, ImpObjUsize),
    set_vertex_sampler: (Sel, ImpObjUsize),
    set_fragment_sampler: (Sel, ImpObjUsize),
    set_triangle_fill_mode: (Sel, ImpUsize),
    set_cull_mode: (Sel, ImpUsize),
    set_depth_clip_mode: (Sel, ImpUsize),
    set_depth_bias: (Sel, ImpF32x3),
    set_front_facing_winding: (Sel, ImpUsize),
    set_viewports: (Sel, ImpViewports),
    set_viewport: (Sel, ImpViewport),
    set_scissor_rects: (Sel, ImpScissors),
    set_scissor_rect: (Sel, ImpScissor),
    set_pso: (Sel, ImpObj),
    set_dss: (Sel, ImpObj),
    set_stencil_ref: (Sel, ImpU32),
    set_blend_color: (Sel, ImpF32x4),
    set_visibility_mode: (Sel, ImpUsizeUsize),
    draw_primitives: (Sel, ImpDraw),
    draw_indexed_primitives: (Sel, ImpDrawIndexed),
    draw_indirect_primitives: (Sel, ImpDrawIndirect),
    draw_indexed_indirect_primitives: (Sel, ImpDrawIndexedIndirect),
    memory_barrier: (Sel, ImpBarrier),
    wait_for_fence: (Sel, ImpObjUsize),
    update_fence: (Sel, ImpObjUsize),
    set_mesh_buffer: Option<(Sel, ImpObjUsizeUsize)>,
    set_object_buffer: Option<(Sel, ImpObjUsizeUsize)>,
    set_mesh_buffer_offset: Option<(Sel, ImpUsizeUsize)>,
    set_object_buffer_offset: Option<(Sel, ImpUsizeUsize)>,
}

#[cfg(target_arch = "aarch64")]
static RENDER_IMPS_CACHE: ClassImpCache<RenderImps> = ClassImpCache::new();

#[cfg(target_arch = "aarch64")]
type RenderTlsSlot = Cell<(usize, Option<&'static RenderImps>)>;

#[cfg(target_arch = "aarch64")]
thread_local! {
    static RENDER_IMPS_TLS: RenderTlsSlot = const { Cell::new((0, None)) };
}

impl RenderImps {
    fn for_encoder(encoder: &Encoder) -> Option<&'static Self> {
        #[cfg(target_arch = "aarch64")]
        {
            RENDER_IMPS_CACHE.get(&RENDER_IMPS_TLS, encoder, Self::resolve)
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
            use_resource: res_imp!(cls, c"useResource:usage:stages:")?,
            set_vertex_buffer: res_imp!(cls, c"setVertexBuffer:offset:atIndex:")?,
            set_fragment_buffer: res_imp!(cls, c"setFragmentBuffer:offset:atIndex:")?,
            set_vertex_buffer_offset: res_imp!(cls, c"setVertexBufferOffset:atIndex:")?,
            set_fragment_buffer_offset: res_imp!(cls, c"setFragmentBufferOffset:atIndex:")?,
            set_vertex_bytes: res_imp!(cls, c"setVertexBytes:length:atIndex:")?,
            set_fragment_bytes: res_imp!(cls, c"setFragmentBytes:length:atIndex:")?,
            set_vertex_texture: res_imp!(cls, c"setVertexTexture:atIndex:")?,
            set_fragment_texture: res_imp!(cls, c"setFragmentTexture:atIndex:")?,
            set_vertex_sampler: res_imp!(cls, c"setVertexSamplerState:atIndex:")?,
            set_fragment_sampler: res_imp!(cls, c"setFragmentSamplerState:atIndex:")?,
            set_triangle_fill_mode: res_imp!(cls, c"setTriangleFillMode:")?,
            set_cull_mode: res_imp!(cls, c"setCullMode:")?,
            set_depth_clip_mode: res_imp!(cls, c"setDepthClipMode:")?,
            set_depth_bias: res_imp!(cls, c"setDepthBias:slopeScale:clamp:")?,
            set_front_facing_winding: res_imp!(cls, c"setFrontFacingWinding:")?,
            set_viewports: res_imp!(cls, c"setViewports:count:")?,
            set_viewport: res_imp!(cls, c"setViewport:")?,
            set_scissor_rects: res_imp!(cls, c"setScissorRects:count:")?,
            set_scissor_rect: res_imp!(cls, c"setScissorRect:")?,
            set_pso: res_imp!(cls, c"setRenderPipelineState:")?,
            set_dss: res_imp!(cls, c"setDepthStencilState:")?,
            set_stencil_ref: res_imp!(cls, c"setStencilReferenceValue:")?,
            set_blend_color: res_imp!(cls, c"setBlendColorRed:green:blue:alpha:")?,
            set_visibility_mode: res_imp!(cls, c"setVisibilityResultMode:offset:")?,
            draw_primitives: res_imp!(
                cls,
                c"drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:"
            )?,
            draw_indexed_primitives: res_imp!(
                cls,
                c"drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:"
            )?,
            draw_indirect_primitives: res_imp!(
                cls,
                c"drawPrimitives:indirectBuffer:indirectBufferOffset:"
            )?,
            draw_indexed_indirect_primitives: res_imp!(
                cls,
                c"drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:"
            )?,
            memory_barrier: res_imp!(
                cls,
                c"memoryBarrierWithScope:afterStages:beforeStages:"
            )?,
            wait_for_fence: res_imp!(cls, c"waitForFence:beforeStages:")?,
            update_fence: res_imp!(cls, c"updateFence:afterStages:")?,
            set_mesh_buffer: res_imp!(cls, c"setMeshBuffer:offset:atIndex:"),
            set_object_buffer: res_imp!(cls, c"setObjectBuffer:offset:atIndex:"),
            set_mesh_buffer_offset: res_imp!(cls, c"setMeshBufferOffset:atIndex:"),
            set_object_buffer_offset: res_imp!(cls, c"setObjectBufferOffset:atIndex:"),
        })
    }
}

/// Render encoder sink dispatching hot methods directly through cached `(Sel, IMP)` pairs.
struct DirectRender<'a> {
    raw: *mut AnyObject,
    fallback: &'a Encoder,
    imps: &'a RenderImps,
}

impl RenderSink for DirectRender<'_> {
    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage, stages: MTLRenderStages) {
        let (sel, imp) = self.imps.use_resource;
        // SAFETY: `self.raw` is a live encoder of the cached class and `resource` is 0 or live.
        unsafe { imp(self.raw, sel, raw_obj(resource), usage.0, stages.0) };
    }

    unsafe fn set_stage_buffer(
        &self,
        stage: BufferStage,
        buffer: u64,
        offset: usize,
        index: usize,
    ) {
        match stage {
            BufferStage::Vertex => {
                let (sel, imp) = self.imps.set_vertex_buffer;
                // SAFETY: caller contract guarantees live encoder, buffer, offset, and index.
                unsafe { imp(self.raw, sel, raw_obj(buffer), offset, index) };
            }
            BufferStage::Fragment => {
                let (sel, imp) = self.imps.set_fragment_buffer;
                // SAFETY: caller contract guarantees live encoder, buffer, offset, and index.
                unsafe { imp(self.raw, sel, raw_obj(buffer), offset, index) };
            }
            BufferStage::Mesh => {
                if let Some((sel, imp)) = self.imps.set_mesh_buffer {
                    // SAFETY: caller contract guarantees live encoder, buffer, offset, and index.
                    unsafe { imp(self.raw, sel, raw_obj(buffer), offset, index) };
                } else {
                    // SAFETY: fallback to typed `objc_msgSend` when mesh selector is absent.
                    unsafe { self.fallback.set_stage_buffer(stage, buffer, offset, index) };
                }
            }
            BufferStage::Object => {
                if let Some((sel, imp)) = self.imps.set_object_buffer {
                    // SAFETY: caller contract guarantees live encoder, buffer, offset, and index.
                    unsafe { imp(self.raw, sel, raw_obj(buffer), offset, index) };
                } else {
                    // SAFETY: fallback to typed `objc_msgSend` when object selector is absent.
                    unsafe { self.fallback.set_stage_buffer(stage, buffer, offset, index) };
                }
            }
        }
    }

    unsafe fn set_stage_buffer_offset(&self, stage: BufferStage, offset: usize, index: usize) {
        match stage {
            BufferStage::Vertex => {
                let (sel, imp) = self.imps.set_vertex_buffer_offset;
                // SAFETY: caller contract guarantees live encoder, offset, and index.
                unsafe { imp(self.raw, sel, offset, index) };
            }
            BufferStage::Fragment => {
                let (sel, imp) = self.imps.set_fragment_buffer_offset;
                // SAFETY: caller contract guarantees live encoder, offset, and index.
                unsafe { imp(self.raw, sel, offset, index) };
            }
            BufferStage::Mesh => {
                if let Some((sel, imp)) = self.imps.set_mesh_buffer_offset {
                    // SAFETY: caller contract guarantees live encoder, offset, and index.
                    unsafe { imp(self.raw, sel, offset, index) };
                } else {
                    // SAFETY: fallback to typed `objc_msgSend`.
                    unsafe { self.fallback.set_stage_buffer_offset(stage, offset, index) };
                }
            }
            BufferStage::Object => {
                if let Some((sel, imp)) = self.imps.set_object_buffer_offset {
                    // SAFETY: caller contract guarantees live encoder, offset, and index.
                    unsafe { imp(self.raw, sel, offset, index) };
                } else {
                    // SAFETY: fallback to typed `objc_msgSend`.
                    unsafe { self.fallback.set_stage_buffer_offset(stage, offset, index) };
                }
            }
        }
    }

    unsafe fn set_stage_bytes(
        &self,
        stage: BufferStage,
        bytes: *const c_void,
        length: usize,
        index: usize,
    ) {
        match stage {
            BufferStage::Vertex => {
                let (sel, imp) = self.imps.set_vertex_bytes;
                // SAFETY: caller guarantees `bytes` is readable for `length` and valid `index`.
                unsafe { imp(self.raw, sel, bytes, length, index) };
            }
            BufferStage::Fragment => {
                let (sel, imp) = self.imps.set_fragment_bytes;
                // SAFETY: caller guarantees `bytes` is readable for `length` and valid `index`.
                unsafe { imp(self.raw, sel, bytes, length, index) };
            }
            BufferStage::Mesh | BufferStage::Object => {}
        }
    }

    unsafe fn set_vertex_texture(&self, texture: u64, index: usize) {
        let (sel, imp) = self.imps.set_vertex_texture;
        // SAFETY: caller guarantees live encoder, texture handle (or 0), and index.
        unsafe { imp(self.raw, sel, raw_obj(texture), index) };
    }

    unsafe fn set_vertex_sampler(&self, sampler: u64, index: usize) {
        let (sel, imp) = self.imps.set_vertex_sampler;
        // SAFETY: caller guarantees live encoder, sampler handle (or 0), and index.
        unsafe { imp(self.raw, sel, raw_obj(sampler), index) };
    }

    unsafe fn set_fragment_texture(&self, texture: u64, index: usize) {
        let (sel, imp) = self.imps.set_fragment_texture;
        // SAFETY: caller guarantees live encoder, texture handle (or 0), and index.
        unsafe { imp(self.raw, sel, raw_obj(texture), index) };
    }

    unsafe fn set_fragment_sampler(&self, sampler: u64, index: usize) {
        let (sel, imp) = self.imps.set_fragment_sampler;
        // SAFETY: caller guarantees live encoder, sampler handle (or 0), and index.
        unsafe { imp(self.raw, sel, raw_obj(sampler), index) };
    }

    fn set_triangle_fill_mode(&self, mode: MTLTriangleFillMode) {
        let (sel, imp) = self.imps.set_triangle_fill_mode;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, mode.0) };
    }

    fn set_cull_mode(&self, mode: MTLCullMode) {
        let (sel, imp) = self.imps.set_cull_mode;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, mode.0) };
    }

    fn set_depth_clip_mode(&self, mode: MTLDepthClipMode) {
        let (sel, imp) = self.imps.set_depth_clip_mode;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, mode.0) };
    }

    fn set_depth_bias(&self, depth_bias: f32, slope_scale: f32, clamp: f32) {
        let (sel, imp) = self.imps.set_depth_bias;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, depth_bias, slope_scale, clamp) };
    }

    fn set_front_facing_winding(&self, winding: MTLWinding) {
        let (sel, imp) = self.imps.set_front_facing_winding;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, winding.0) };
    }

    unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize) {
        let (sel, imp) = self.imps.set_viewports;
        // SAFETY: caller guarantees `viewports` points to `count` `MTLViewport` entries.
        unsafe { imp(self.raw, sel, viewports, count) };
    }

    fn set_viewport(&self, viewport: MTLViewport) {
        let (sel, imp) = self.imps.set_viewport;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, viewport) };
    }

    unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize) {
        let (sel, imp) = self.imps.set_scissor_rects;
        // SAFETY: caller guarantees `rects` points to `count` `MTLScissorRect` entries.
        unsafe { imp(self.raw, sel, rects, count) };
    }

    fn set_scissor_rect(&self, rect: MTLScissorRect) {
        let (sel, imp) = self.imps.set_scissor_rect;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, rect) };
    }

    unsafe fn set_pso(&self, pso: u64) {
        let (sel, imp) = self.imps.set_pso;
        // SAFETY: caller guarantees `pso` is 0 or a live `MTLRenderPipelineState`.
        unsafe { imp(self.raw, sel, raw_obj(pso)) };
    }

    unsafe fn set_dss(&self, dss: u64) {
        let (sel, imp) = self.imps.set_dss;
        // SAFETY: caller guarantees `dss` is 0 or a live `MTLDepthStencilState`.
        unsafe { imp(self.raw, sel, raw_obj(dss)) };
    }

    fn set_stencil_ref(&self, sref: u32) {
        let (sel, imp) = self.imps.set_stencil_ref;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, sref) };
    }

    fn set_blend_color(&self, red: f32, green: f32, blue: f32, alpha: f32) {
        let (sel, imp) = self.imps.set_blend_color;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, red, green, blue, alpha) };
    }

    fn set_visibility_mode(&self, mode: MTLVisibilityResultMode, offset: usize) {
        let (sel, imp) = self.imps.set_visibility_mode;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe { imp(self.raw, sel, mode.0, offset) };
    }

    unsafe fn draw_primitives(&self, c: &WmtcmdRenderDraw) {
        let (sel, imp) = self.imps.draw_primitives;
        // SAFETY: caller guarantees valid draw arguments matching the C call.
        unsafe {
            imp(
                self.raw,
                sel,
                usize::from(c.primitive_type),
                u64_to_usize(c.vertex_start),
                u64_to_usize(c.vertex_count),
                c.instance_count as usize,
                c.base_instance as usize,
            );
        }
    }

    unsafe fn draw_indexed_primitives(&self, c: &WmtcmdRenderDrawIndexed) {
        let (sel, imp) = self.imps.draw_indexed_primitives;
        // SAFETY: caller guarantees valid indexed draw arguments and live `index_buffer`.
        unsafe {
            imp(
                self.raw,
                sel,
                usize::from(c.primitive_type),
                u64_to_usize(c.index_count),
                usize::from(c.index_type),
                raw_obj(c.index_buffer),
                u64_to_usize(c.index_buffer_offset),
                c.instance_count as usize,
                c.base_vertex as isize,
                c.base_instance as usize,
            );
        }
    }

    unsafe fn draw_indirect_primitives(&self, c: &WmtcmdRenderDrawIndirect) {
        let (sel, imp) = self.imps.draw_indirect_primitives;
        // SAFETY: caller guarantees valid indirect draw arguments and live buffer.
        unsafe {
            imp(
                self.raw,
                sel,
                usize::from(c.primitive_type),
                raw_obj(c.indirect_args_buffer),
                u64_to_usize(c.indirect_args_offset),
            );
        }
    }

    unsafe fn draw_indexed_indirect_primitives(&self, c: &WmtcmdRenderDrawIndexedIndirect) {
        let (sel, imp) = self.imps.draw_indexed_indirect_primitives;
        // SAFETY: caller guarantees valid indirect indexed draw arguments and live buffers.
        unsafe {
            imp(
                self.raw,
                sel,
                usize::from(c.primitive_type),
                usize::from(c.index_type),
                raw_obj(c.index_buffer),
                u64_to_usize(c.index_buffer_offset),
                raw_obj(c.indirect_args_buffer),
                u64_to_usize(c.indirect_args_offset),
            );
        }
    }

    fn draw_mesh_tg(&self, c: &WmtcmdRenderDrawMeshthreadgroups) {
        self.fallback.draw_mesh_tg(c);
    }

    unsafe fn draw_mesh_tg_indirect(&self, c: &WmtcmdRenderDrawMeshthreadgroupsIndirect) {
        // SAFETY: caller guarantees valid indirect mesh dispatch arguments.
        unsafe { self.fallback.draw_mesh_tg_indirect(c) };
    }

    fn draw_mesh_grid(&self, grid: MTLSize, object: MTLSize, mesh: MTLSize) {
        self.fallback.draw_mesh_grid(grid, object, mesh);
    }

    unsafe fn draw_mesh_grid_indirect(
        &self,
        buffer: u64,
        offset: u64,
        object: MTLSize,
        mesh_width: usize,
    ) {
        // SAFETY: caller guarantees valid indirect mesh grid dispatch arguments.
        unsafe {
            self.fallback
                .draw_mesh_grid_indirect(buffer, offset, object, mesh_width);
        }
    }

    fn memory_barrier(&self, c: &WmtcmdRenderMemoryBarrier) {
        let (sel, imp) = self.imps.memory_barrier;
        // SAFETY: `self.raw` is a live encoder of the cached class.
        unsafe {
            imp(
                self.raw,
                sel,
                usize::from(c.scope),
                usize::from(c.stages_after),
                usize::from(c.stages_before),
            );
        }
    }

    unsafe fn wait_fence(&self, fence: u64, stages: MTLRenderStages) {
        let (sel, imp) = self.imps.wait_for_fence;
        // SAFETY: caller guarantees `fence` is 0 or a live `MTLFence`.
        unsafe { imp(self.raw, sel, raw_obj(fence), stages.0) };
    }

    unsafe fn update_fence(&self, fence: u64, stages: MTLRenderStages) {
        let (sel, imp) = self.imps.update_fence;
        // SAFETY: caller guarantees `fence` is 0 or a live `MTLFence`.
        unsafe { imp(self.raw, sel, raw_obj(fence), stages.0) };
    }

    fn dispatch_tile(&self, sz: MTLSize) {
        self.fallback.dispatch_tile(sz);
    }

    unsafe fn execute_icb(&self, icb: u64, executed: NSRange) {
        // SAFETY: caller guarantees `icb` is 0 or a live `MTLIndirectCommandBuffer`.
        unsafe { self.fallback.execute_icb(icb, executed) };
    }
}

/// One command on the encoder; Nop and unknown types send nothing.
///
/// # Safety
///
/// `at` points to a live node of type `ty`, of the structure the type names, whose handles are 0
/// or live objects of their kinds.
unsafe fn encode<E: RenderSink>(encoder: &E, state: &mut RenderState, ty: u16, at: MemPtr) {
    match ty {
        WMT_RENDER_COMMAND_USE_RESOURCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderUseresource>(at) };
            let usage = MTLResourceUsage(c.usage as usize);
            let stages = MTLRenderStages(usize::from(c.stages));
            if state
                .use_resources
                .should_send(c.resource, usage.0, stages.0)
            {
                // SAFETY: as above.
                unsafe { encoder.use_resource(c.resource, usage, stages) };
            }
        }
        WMT_RENDER_COMMAND_SET_VERTEX_BUFFER => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_cmd(encoder, state, BufferStage::Vertex, at) };
        }
        WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_offset_cmd(encoder, state, BufferStage::Vertex, at) };
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_cmd(encoder, state, BufferStage::Fragment, at) };
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER_OFFSET => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_offset_cmd(encoder, state, BufferStage::Fragment, at) };
        }
        WMT_RENDER_COMMAND_SET_MESH_BUFFER => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_cmd(encoder, state, BufferStage::Mesh, at) };
        }
        WMT_RENDER_COMMAND_SET_MESH_BUFFER_OFFSET => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_offset_cmd(encoder, state, BufferStage::Mesh, at) };
        }
        WMT_RENDER_COMMAND_SET_OBJECT_BUFFER => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_cmd(encoder, state, BufferStage::Object, at) };
        }
        WMT_RENDER_COMMAND_SET_OBJECT_BUFFER_OFFSET => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_buffer_offset_cmd(encoder, state, BufferStage::Object, at) };
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_BYTES => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_bytes_cmd(encoder, state, BufferStage::Fragment, at) };
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSettexture>(at) };
            let index = usize::from(c.index);
            if state.fragment_textures.bind(index, c.texture) {
                // SAFETY: the C's send of the guest's values, as above.
                unsafe { encoder.set_fragment_texture(c.texture, index) };
            }
        }
        WMT_RENDER_COMMAND_SET_RASTERIZER_STATE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetrasterizerstate>(at) };
            if state.fill_mode != c.fill_mode {
                state.fill_mode = c.fill_mode;
                encoder.set_triangle_fill_mode(MTLTriangleFillMode(usize::from(c.fill_mode)));
            }
            if state.cull_mode != c.cull_mode {
                state.cull_mode = c.cull_mode;
                encoder.set_cull_mode(MTLCullMode(usize::from(c.cull_mode)));
            }
            if state.depth_clip_mode != c.depth_clip_mode {
                state.depth_clip_mode = c.depth_clip_mode;
                encoder.set_depth_clip_mode(MTLDepthClipMode(usize::from(c.depth_clip_mode)));
            }
            let bias_bits = [
                c.depth_bias.to_bits(),
                c.scole_scale.to_bits(),
                c.depth_bias_clamp.to_bits(),
            ];
            if state.depth_bias_bits != bias_bits {
                state.depth_bias_bits = bias_bits;
                encoder.set_depth_bias(c.depth_bias, c.scole_scale, c.depth_bias_clamp);
            }
            if state.winding != c.winding {
                state.winding = c.winding;
                encoder.set_front_facing_winding(MTLWinding(usize::from(c.winding)));
            }
        }
        WMT_RENDER_COMMAND_SET_VIEWPORTS => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetviewports>(at) };
            let ptr = raw::<WMTViewport>(c.viewports);
            let count = usize::from(c.viewport_count);
            // SAFETY: the caller's contract guarantees `ptr` holds `count` `WMTViewport`s.
            if unsafe { state.should_send_viewports(ptr, count) } {
                // SAFETY: the guest's `viewport_count` viewports, the C's `MTLViewport` layout.
                unsafe { encoder.set_viewports(ptr.cast::<MTLViewport>(), count) };
            }
        }
        WMT_RENDER_COMMAND_SET_SCISSOR_RECTS => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetscissorrects>(at) };
            let ptr = raw::<WMTScissorRect>(c.scissor_rects);
            let count = usize::from(c.rect_count);
            // SAFETY: the caller's contract guarantees `ptr` holds `count` `WMTScissorRect`s.
            if unsafe { state.should_send_scissors(ptr, count) } {
                // SAFETY: the guest's `rect_count` rectangles, the C's `MTLScissorRect` layout.
                unsafe { encoder.set_scissor_rects(ptr.cast::<MTLScissorRect>(), count) };
            }
        }
        WMT_RENDER_COMMAND_SET_PSO => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetpso>(at) };
            if state.pso != c.pso {
                state.pso = c.pso;
                // SAFETY: as above.
                unsafe { encoder.set_pso(c.pso) };
            }
        }
        WMT_RENDER_COMMAND_SET_DSSO => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetdsso>(at) };
            if state.dss != c.dsso {
                state.dss = c.dsso;
                // SAFETY: as above.
                unsafe { encoder.set_dss(c.dsso) };
            }
            let sref = u32::from(c.stencil_ref);
            if state.stencil_ref != sref {
                state.stencil_ref = sref;
                encoder.set_stencil_ref(sref);
            }
        }
        WMT_RENDER_COMMAND_SET_DEPTH_STENCIL_STATE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetdepthstencilstate>(at) };
            if state.dss != c.depth_stencil_state {
                state.dss = c.depth_stencil_state;
                // SAFETY: as above.
                unsafe { encoder.set_dss(c.depth_stencil_state) };
            }
        }
        WMT_RENDER_COMMAND_SET_VERTEX_BYTES => {
            // SAFETY: the caller's contract.
            unsafe { set_stage_bytes_cmd(encoder, state, BufferStage::Vertex, at) };
        }
        WMT_RENDER_COMMAND_SET_VERTEX_TEXTURE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSettexture>(at) };
            let index = usize::from(c.index);
            if state.vertex_textures.bind(index, c.texture) {
                // SAFETY: the C's send of the guest's values, as above.
                unsafe { encoder.set_vertex_texture(c.texture, index) };
            }
        }
        WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetsampler>(at) };
            let index = usize::from(c.index);
            if state.vertex_samplers.bind(index, c.sampler) {
                // SAFETY: the C's send of the guest's values, as above.
                unsafe { encoder.set_vertex_sampler(c.sampler, index) };
            }
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetsampler>(at) };
            let index = usize::from(c.index);
            if state.fragment_samplers.bind(index, c.sampler) {
                // SAFETY: the C's send of the guest's values, as above.
                unsafe { encoder.set_fragment_sampler(c.sampler, index) };
            }
        }
        WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetblendcolor>(at) };
            set_blend_color_cached(encoder, state, c);
            let sref = u32::from(c.stencil_ref);
            if state.stencil_ref != sref {
                state.stencil_ref = sref;
                encoder.set_stencil_ref(sref);
            }
        }
        WMT_RENDER_COMMAND_SET_BLEND_FACTOR => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetblendcolor>(at) };
            set_blend_color_cached(encoder, state, c);
        }
        WMT_RENDER_COMMAND_SET_STENCIL_REF => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetstencilref>(at) };
            let sref = u32::from(c.stencil_ref);
            if state.stencil_ref != sref {
                state.stencil_ref = sref;
                encoder.set_stencil_ref(sref);
            }
        }
        WMT_RENDER_COMMAND_SET_VISIBILITY_MODE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetvisibilitymode>(at) };
            state.pending_visibility = Some((c.mode, u64_to_usize(c.offset)));
        }
        WMT_RENDER_COMMAND_DRAW => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDraw>(at) };
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.draw_primitives(c) };
        }
        WMT_RENDER_COMMAND_DRAW_INDEXED => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDrawIndexed>(at) };
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.draw_indexed_primitives(c) };
        }
        WMT_RENDER_COMMAND_DRAW_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDrawIndirect>(at) };
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.draw_indirect_primitives(c) };
        }
        WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDrawIndexedIndirect>(at) };
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.draw_indexed_indirect_primitives(c) };
        }
        WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDrawMeshthreadgroups>(at) };
            flush_visibility(encoder, state);
            encoder.draw_mesh_tg(c);
        }
        WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDrawMeshthreadgroupsIndirect>(at) };
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.draw_mesh_tg_indirect(c) };
        }
        WMT_RENDER_COMMAND_MEMORY_BARRIER => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderMemoryBarrier>(at) };
            encoder.memory_barrier(c);
        }
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtGeometryDraw>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { set_draw_arguments_offset(encoder, state, c.draw_arguments_offset) };
            flush_visibility(encoder, state);
            geometry_draw(encoder, c.warp_count, c.instance_count, c.vertex_per_warp);
        }
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtGeometryDrawIndexed>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { set_index_buffer(encoder, state, c.index_buffer, c.index_buffer_offset) };
            // SAFETY: as above.
            unsafe { set_draw_arguments_offset(encoder, state, c.draw_arguments_offset) };
            flush_visibility(encoder, state);
            geometry_draw(encoder, c.warp_count, c.instance_count, c.vertex_per_warp);
        }
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtGeometryDrawIndirect>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe {
                set_indirect_arguments(
                    encoder,
                    state,
                    c.indirect_args_buffer,
                    c.indirect_args_offset,
                );
            }
            flush_visibility(encoder, state);
            let object = threads(c.vertex_per_warp as usize, 1);
            // SAFETY: as above.
            unsafe {
                encoder.draw_mesh_grid_indirect(
                    c.dispatch_args_buffer,
                    c.dispatch_args_offset,
                    object,
                    1,
                );
            };
            // SAFETY: as above.
            unsafe { set_draw_arguments(encoder, state, c.imm_draw_arguments) };
        }
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtGeometryDrawIndexedIndirect>(at) };
            // SAFETY: as above.
            unsafe { set_index_buffer(encoder, state, c.index_buffer, c.index_buffer_offset) };
            // SAFETY: as above.
            unsafe {
                set_indirect_arguments(
                    encoder,
                    state,
                    c.indirect_args_buffer,
                    c.indirect_args_offset,
                );
            }
            flush_visibility(encoder, state);
            let object = threads(c.vertex_per_warp as usize, 1);
            // SAFETY: as above.
            unsafe {
                encoder.draw_mesh_grid_indirect(
                    c.dispatch_args_buffer,
                    c.dispatch_args_offset,
                    object,
                    1,
                );
            };
            // SAFETY: as above.
            unsafe { set_draw_arguments(encoder, state, c.imm_draw_arguments) };
        }
        WMT_RENDER_COMMAND_WAIT_FOR_FENCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderFenceOp>(at) };
            let stages = MTLRenderStages(usize::from(c.stages));
            // SAFETY: as above.
            unsafe { encoder.wait_fence(c.fence, stages) };
        }
        WMT_RENDER_COMMAND_UPDATE_FENCE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderFenceOp>(at) };
            let stages = MTLRenderStages(usize::from(c.stages));
            // SAFETY: as above.
            unsafe { encoder.update_fence(c.fence, stages) };
        }
        WMT_RENDER_COMMAND_SET_VIEWPORT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetviewport>(at) };
            let v = &c.viewport;
            // SAFETY: `v` points to a single valid `WMTViewport` on the stack/command body.
            if unsafe { state.should_send_viewports(core::ptr::from_ref(v), 1) } {
                encoder.set_viewport(MTLViewport {
                    originX: v.origin_x,
                    originY: v.origin_y,
                    width: v.width,
                    height: v.height,
                    znear: v.znear,
                    zfar: v.zfar,
                });
            }
        }
        WMT_RENDER_COMMAND_SET_SCISSOR_RECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderSetscissorrect>(at) };
            let r = &c.scissor_rect;
            // SAFETY: `r` points to a single valid `WMTScissorRect` on the command body.
            if unsafe { state.should_send_scissors(core::ptr::from_ref(r), 1) } {
                encoder.set_scissor_rect(MTLScissorRect {
                    x: u64_to_usize(r.x),
                    y: u64_to_usize(r.y),
                    width: u64_to_usize(r.width),
                    height: u64_to_usize(r.height),
                });
            }
        }
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtTessellationMeshDraw>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { set_draw_arguments_offset(encoder, state, c.draw_arguments_offset) };
            flush_visibility(encoder, state);
            tessellation_draw(
                encoder,
                c.patch_per_mesh_instance,
                c.instance_count,
                c.threads_per_patch,
                c.patch_per_group,
            );
        }
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtTessellationMeshDrawIndexed>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { set_index_buffer(encoder, state, c.index_buffer, c.index_buffer_offset) };
            // SAFETY: as above.
            unsafe { set_draw_arguments_offset(encoder, state, c.draw_arguments_offset) };
            flush_visibility(encoder, state);
            tessellation_draw(
                encoder,
                c.patch_per_mesh_instance,
                c.instance_count,
                c.threads_per_patch,
                c.patch_per_group,
            );
        }
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtTessellationMeshDrawIndirect>(at) };
            // SAFETY: the C's send of the guest's values, as above.
            unsafe {
                set_indirect_arguments(
                    encoder,
                    state,
                    c.indirect_args_buffer,
                    c.indirect_args_offset,
                );
            }
            flush_visibility(encoder, state);
            let object = threads(c.threads_per_patch as usize, c.patch_per_group as usize);
            // SAFETY: as above.
            unsafe {
                encoder.draw_mesh_grid_indirect(
                    c.dispatch_args_buffer,
                    c.dispatch_args_offset,
                    object,
                    32,
                );
            };
            // SAFETY: as above.
            unsafe { set_draw_arguments(encoder, state, c.imm_draw_arguments) };
        }
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED_INDIRECT => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDxmtTessellationMeshDrawIndexedIndirect>(at) };
            // SAFETY: as above.
            unsafe { set_index_buffer(encoder, state, c.index_buffer, c.index_buffer_offset) };
            // SAFETY: as above.
            unsafe {
                set_indirect_arguments(
                    encoder,
                    state,
                    c.indirect_args_buffer,
                    c.indirect_args_offset,
                );
            }
            flush_visibility(encoder, state);
            let object = threads(c.threads_per_patch as usize, c.patch_per_group as usize);
            // SAFETY: as above.
            unsafe {
                encoder.draw_mesh_grid_indirect(
                    c.dispatch_args_buffer,
                    c.dispatch_args_offset,
                    object,
                    32,
                );
            };
            // SAFETY: as above.
            unsafe { set_draw_arguments(encoder, state, c.imm_draw_arguments) };
        }
        WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderDispatchThreadsPerTile>(at) };
            flush_visibility(encoder, state);
            encoder.dispatch_tile(threads(c.width as usize, c.height as usize));
        }
        WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER => {
            // SAFETY: the caller's contract.
            let c = unsafe { body::<WmtcmdRenderExecutecommands>(at) };
            let executed = range(c.location as usize, c.length as usize);
            flush_visibility(encoder, state);
            // SAFETY: the C's send of the guest's values, as above.
            unsafe { encoder.execute_icb(c.indirect_command_buffer, executed) };
            state.vertex_buffers.clear();
            state.fragment_buffers.clear();
            state.mesh_buffers.clear();
            state.object_buffers.clear();
            state.pso = u64::MAX;
        }
        _ => {}
    }
}

fn flush_visibility<E: RenderSink>(encoder: &E, state: &mut RenderState) {
    if let Some((mode, offset)) = state.pending_visibility.take()
        && state.applied_visibility != Some((mode, offset))
    {
        state.applied_visibility = Some((mode, offset));
        encoder.set_visibility_mode(MTLVisibilityResultMode(usize::from(mode)), offset);
    }
}

fn set_blend_color_cached<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    c: &WmtcmdRenderSetblendcolor,
) {
    let bits = [
        c.red.to_bits(),
        c.green.to_bits(),
        c.blue.to_bits(),
        c.alpha.to_bits(),
    ];
    if !state.has_blend_color || state.blend_color_bits != bits {
        state.has_blend_color = true;
        state.blend_color_bits = bits;
        encoder.set_blend_color(c.red, c.green, c.blue, c.alpha);
    }
}

/// # Safety
///
/// `at` points to a readable `WmtcmdRenderSetbuffer` whose handles are 0 or live `MTLBuffer`s.
unsafe fn set_stage_buffer_cmd<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    target_stage: BufferStage,
    at: MemPtr,
) {
    // SAFETY: caller guarantees `at` holds `WmtcmdRenderSetbuffer`.
    let c = unsafe { body::<WmtcmdRenderSetbuffer>(at) };
    // SAFETY: caller guarantees `c.buffer` is 0 or live `MTLBuffer`.
    unsafe {
        set_stage_buffer_cached(
            encoder,
            state,
            target_stage,
            c.buffer,
            u64_to_usize(c.offset),
            usize::from(c.index),
        );
    }
}

/// # Safety
///
/// `at` points to a readable `WmtcmdRenderSetbufferoffset`.
unsafe fn set_stage_buffer_offset_cmd<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    target_stage: BufferStage,
    at: MemPtr,
) {
    // SAFETY: caller guarantees `at` holds `WmtcmdRenderSetbufferoffset`.
    let c = unsafe { body::<WmtcmdRenderSetbufferoffset>(at) };
    // SAFETY: caller guarantees valid `offset` and `index`.
    unsafe {
        set_stage_buffer_offset_cached(
            encoder,
            state,
            target_stage,
            u64_to_usize(c.offset),
            usize::from(c.index),
        );
    }
}

/// # Safety
///
/// `at` points to a readable `WmtcmdRenderSetbytes` with readable `bytes`.
unsafe fn set_stage_bytes_cmd<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    target_stage: BufferStage,
    at: MemPtr,
) {
    // SAFETY: caller guarantees `at` holds `WmtcmdRenderSetbytes`.
    let c = unsafe { body::<WmtcmdRenderSetbytes>(at) };
    let (length, index) = (u64_to_usize(c.length), usize::from(c.index));
    state.buffer_cache_mut(target_stage).invalidate(index);
    // SAFETY: caller guarantees `c.bytes` is readable for `length` bytes.
    unsafe { encoder.set_stage_bytes(target_stage, raw(c.bytes), length, index) };
}

/// Binds a stage buffer at `index` with `(buffer, offset)` state deduplication.
///
/// # Safety
///
/// `buffer` is 0 or a live `MTLBuffer` handle; Metal takes `offset` and `index` as C's send did.
unsafe fn set_stage_buffer_cached<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    target_stage: BufferStage,
    buffer: u64,
    offset: usize,
    index: usize,
) {
    match state
        .buffer_cache_mut(target_stage)
        .set_buffer(index, buffer, offset)
    {
        BufferAction::Skip => return,
        BufferAction::SetOffset => {
            // SAFETY: the caller's contract.
            unsafe { encoder.set_stage_buffer_offset(target_stage, offset, index) };
            return;
        }
        BufferAction::SetBuffer => {}
    }
    // SAFETY: the caller's contract.
    unsafe { encoder.set_stage_buffer(target_stage, buffer, offset, index) };
}

/// Updates a stage buffer offset at `index` with state deduplication.
///
/// # Safety
///
/// Metal takes `offset` and `index` as the C's send did.
unsafe fn set_stage_buffer_offset_cached<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    target_stage: BufferStage,
    offset: usize,
    index: usize,
) {
    if !state
        .buffer_cache_mut(target_stage)
        .set_offset(index, offset)
    {
        return;
    }
    // SAFETY: the caller's contract.
    unsafe { encoder.set_stage_buffer_offset(target_stage, offset, index) };
}

/// The geometry draws' object buffer at `SM50_BINDING_INDEX_INDEX_BUFFER`: the index buffer.
///
/// # Safety
///
/// `buffer` is 0 or a live `MTLBuffer` handle; Metal takes `offset` as the C's send did.
unsafe fn set_index_buffer<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    buffer: u64,
    offset: u64,
) {
    let index = SM50_BINDING_INDEX_INDEX_BUFFER as usize;
    // SAFETY: the caller's contract.
    unsafe {
        set_stage_buffer_cached(
            encoder,
            state,
            BufferStage::Object,
            buffer,
            u64_to_usize(offset),
            index,
        );
    }
}

/// The draw arguments' offset at `SM50_BINDING_INDEX_DRAW_ARGUMENTS`.
///
/// # Safety
///
/// Metal takes `offset` as the C's send did.
unsafe fn set_draw_arguments_offset<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    offset: u64,
) {
    let index = SM50_BINDING_INDEX_DRAW_ARGUMENTS as usize;
    // SAFETY: the caller's contract.
    unsafe {
        set_stage_buffer_offset_cached(
            encoder,
            state,
            BufferStage::Object,
            u64_to_usize(offset),
            index,
        );
    }
}

/// The indirect arguments at `SM50_BINDING_INDEX_INDIRECT_ARGUMENTS`.
///
/// # Safety
///
/// `buffer` is 0 or a live `MTLBuffer` handle; Metal takes `offset` as the C's send did.
unsafe fn set_indirect_arguments<E: RenderSink>(
    encoder: &E,
    state: &mut RenderState,
    buffer: u64,
    offset: u64,
) {
    let index = SM50_BINDING_INDEX_INDIRECT_ARGUMENTS as usize;
    // SAFETY: the caller's contract.
    unsafe {
        set_stage_buffer_cached(
            encoder,
            state,
            BufferStage::Object,
            buffer,
            u64_to_usize(offset),
            index,
        );
    }
}

/// The immediate draw arguments at `SM50_BINDING_INDEX_DRAW_ARGUMENTS`, offset 0.
///
/// # Safety
///
/// `buffer` is 0 or a live `MTLBuffer` handle.
unsafe fn set_draw_arguments<E: RenderSink>(encoder: &E, state: &mut RenderState, buffer: u64) {
    let index = SM50_BINDING_INDEX_DRAW_ARGUMENTS as usize;
    // SAFETY: the caller's contract.
    unsafe { set_stage_buffer_cached(encoder, state, BufferStage::Object, buffer, 0, index) };
}

/// A geometry draw: `warp_count` by `instance_count` threadgroups of `vertex_per_warp` threads.
fn geometry_draw<E: RenderSink>(
    encoder: &E,
    warp_count: u32,
    instance_count: u32,
    vertex_per_warp: u32,
) {
    encoder.draw_mesh_grid(
        threads(warp_count as usize, instance_count as usize),
        threads(vertex_per_warp as usize, 1),
        threads(1, 1),
    );
}

/// A tessellation draw: patches by instances, `threads_per_patch` by `patch_per_group` threads.
fn tessellation_draw<E: RenderSink>(
    encoder: &E,
    patch_per_mesh_instance: u32,
    instance_count: u32,
    threads_per_patch: u32,
    patch_per_group: u32,
) {
    encoder.draw_mesh_grid(
        threads(patch_per_mesh_instance as usize, instance_count as usize),
        threads(threads_per_patch as usize, patch_per_group as usize),
        threads(32, 1),
    );
}

/// A `width` by `height` by 1 size.
const fn threads(width: usize, height: usize) -> MTLSize {
    MTLSize {
        width,
        height,
        depth: 1,
    }
}

#[cfg(test)]
mod tests;
