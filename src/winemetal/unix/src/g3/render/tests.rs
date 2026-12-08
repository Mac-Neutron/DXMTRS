use core::{cell::RefCell, ffi::c_void, ptr};

use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLCullMode,
    MTLDepthClipMode, MTLDevice, MTLPixelFormat, MTLRenderStages, MTLResourceOptions,
    MTLResourceUsage, MTLScissorRect, MTLSize, MTLTextureDescriptor, MTLTextureUsage,
    MTLTriangleFillMode, MTLViewport, MTLVisibilityResultMode, MTLWinding,
};
use winemetal_wire::{
    MemPtr, UnixcallGenericObjUint64ObjRet, WMT_LOAD_ACTION_CLEAR,
    WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE, WMT_RENDER_COMMAND_DRAW,
    WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_RENDER_COMMAND_SET_BLEND_FACTOR,
    WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF, WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER,
    WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE, WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE,
    WMT_RENDER_COMMAND_SET_MESH_BUFFER, WMT_RENDER_COMMAND_SET_OBJECT_BUFFER,
    WMT_RENDER_COMMAND_SET_PSO, WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
    WMT_RENDER_COMMAND_SET_SCISSOR_RECTS, WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
    WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET, WMT_RENDER_COMMAND_SET_VERTEX_BYTES,
    WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE, WMT_RENDER_COMMAND_SET_VERTEX_TEXTURE,
    WMT_RENDER_COMMAND_SET_VIEWPORT, WMT_RENDER_COMMAND_SET_VIEWPORTS,
    WMT_RENDER_COMMAND_SET_VISIBILITY_MODE, WMT_RENDER_COMMAND_USE_RESOURCE,
    WMT_STORE_ACTION_DONT_CARE, WMT_STORE_ACTION_STORE, WMTClearColor, WMTColorAttachmentInfo,
    WMTDepthAttachmentInfo, WMTRenderPassInfo, WMTRenderPassSampleBufferInfo, WMTScissorRect,
    WMTStencilAttachmentInfo, WMTViewport, WmtcmdRenderDispatchThreadsPerTile, WmtcmdRenderDraw,
    WmtcmdRenderDrawIndexed, WmtcmdRenderDrawIndexedIndirect, WmtcmdRenderDrawIndirect,
    WmtcmdRenderDrawMeshthreadgroups, WmtcmdRenderDrawMeshthreadgroupsIndirect,
    WmtcmdRenderExecutecommands, WmtcmdRenderMemoryBarrier, WmtcmdRenderSetblendcolor,
    WmtcmdRenderSetbuffer, WmtcmdRenderSetbufferoffset, WmtcmdRenderSetbytes, WmtcmdRenderSetpso,
    WmtcmdRenderSetsampler, WmtcmdRenderSetscissorrect, WmtcmdRenderSetscissorrects,
    WmtcmdRenderSettexture, WmtcmdRenderSetviewport, WmtcmdRenderSetviewports,
    WmtcmdRenderSetvisibilitymode, WmtcmdRenderUseresource,
};

use super::{
    super::{UseResourceCache, command_buffer_render_command_encoder},
    *,
};

#[derive(Debug, PartialEq)]
enum Event {
    UseResource(u64, usize, usize),
    SetViewport([u64; 6]),
    SetViewports(Vec<[u64; 6]>),
    SetScissorRect([u64; 4]),
    SetScissorRects(Vec<[u64; 4]>),
    SetBlendColor([u32; 4]),
    SetStencilRef(u32),
    SetVisibilityMode(usize, usize),
    SetBuffer(u64, usize, usize),
    SetBufferOffset(usize, usize),
    SetBytes(usize),
    SetVertexTexture(u64, usize),
    SetFragmentTexture(u64, usize),
    SetVertexSampler(u64, usize),
    SetFragmentSampler(u64, usize),
    SetPso(u64),
    Draw,
    DispatchTile,
    ExecuteIcb,
}

#[derive(Default)]
struct MockRenderEncoder {
    events: RefCell<Vec<Event>>,
}

impl RenderSink for MockRenderEncoder {
    unsafe fn use_resource(&self, resource: u64, usage: MTLResourceUsage, stages: MTLRenderStages) {
        self.events
            .borrow_mut()
            .push(Event::UseResource(resource, usage.0, stages.0));
    }

    unsafe fn set_stage_buffer(
        &self,
        _stage: BufferStage,
        buffer: u64,
        offset: usize,
        index: usize,
    ) {
        self.events
            .borrow_mut()
            .push(Event::SetBuffer(buffer, offset, index));
    }

    unsafe fn set_stage_buffer_offset(&self, _stage: BufferStage, offset: usize, index: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetBufferOffset(offset, index));
    }

    unsafe fn set_stage_bytes(
        &self,
        _stage: BufferStage,
        _bytes: *const c_void,
        _length: usize,
        index: usize,
    ) {
        self.events.borrow_mut().push(Event::SetBytes(index));
    }

    unsafe fn set_vertex_texture(&self, texture: u64, index: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetVertexTexture(texture, index));
    }

    unsafe fn set_vertex_sampler(&self, sampler: u64, index: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetVertexSampler(sampler, index));
    }

    unsafe fn set_fragment_texture(&self, texture: u64, index: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetFragmentTexture(texture, index));
    }

    unsafe fn set_fragment_sampler(&self, sampler: u64, index: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetFragmentSampler(sampler, index));
    }
    fn set_triangle_fill_mode(&self, _mode: MTLTriangleFillMode) {}
    fn set_cull_mode(&self, _mode: MTLCullMode) {}
    fn set_depth_clip_mode(&self, _mode: MTLDepthClipMode) {}
    fn set_depth_bias(&self, _depth_bias: f32, _slope_scale: f32, _clamp: f32) {}
    fn set_front_facing_winding(&self, _winding: MTLWinding) {}

    unsafe fn set_viewports(&self, viewports: *const MTLViewport, count: usize) {
        let slice = if count == 0 {
            &[]
        } else {
            // SAFETY: test passes valid slice backing `viewports` for `count` items.
            unsafe { core::slice::from_raw_parts(viewports.cast::<WMTViewport>(), count) }
        };
        let encoded = slice.iter().map(viewport_bits).collect();
        self.events.borrow_mut().push(Event::SetViewports(encoded));
    }

    fn set_viewport(&self, vp: MTLViewport) {
        self.events.borrow_mut().push(Event::SetViewport([
            vp.originX.to_bits(),
            vp.originY.to_bits(),
            vp.width.to_bits(),
            vp.height.to_bits(),
            vp.znear.to_bits(),
            vp.zfar.to_bits(),
        ]));
    }

    unsafe fn set_scissor_rects(&self, rects: *const MTLScissorRect, count: usize) {
        let slice = if count == 0 {
            &[]
        } else {
            // SAFETY: test passes valid slice backing `rects` for `count` items.
            unsafe { core::slice::from_raw_parts(rects.cast::<WMTScissorRect>(), count) }
        };
        let encoded = slice.iter().map(scissor_key).collect();
        self.events
            .borrow_mut()
            .push(Event::SetScissorRects(encoded));
    }

    fn set_scissor_rect(&self, rect: MTLScissorRect) {
        self.events.borrow_mut().push(Event::SetScissorRect([
            rect.x as u64,
            rect.y as u64,
            rect.width as u64,
            rect.height as u64,
        ]));
    }

    unsafe fn set_pso(&self, pso: u64) {
        self.events.borrow_mut().push(Event::SetPso(pso));
    }
    unsafe fn set_dss(&self, _dss: u64) {}

    fn set_stencil_ref(&self, sref: u32) {
        self.events.borrow_mut().push(Event::SetStencilRef(sref));
    }

    fn set_blend_color(&self, red: f32, green: f32, blue: f32, alpha: f32) {
        self.events.borrow_mut().push(Event::SetBlendColor([
            red.to_bits(),
            green.to_bits(),
            blue.to_bits(),
            alpha.to_bits(),
        ]));
    }

    fn set_visibility_mode(&self, mode: MTLVisibilityResultMode, offset: usize) {
        self.events
            .borrow_mut()
            .push(Event::SetVisibilityMode(mode.0, offset));
    }

    unsafe fn draw_primitives(&self, _c: &WmtcmdRenderDraw) {
        self.events.borrow_mut().push(Event::Draw);
    }

    unsafe fn draw_indexed_primitives(&self, _c: &WmtcmdRenderDrawIndexed) {
        self.events.borrow_mut().push(Event::Draw);
    }

    unsafe fn draw_indirect_primitives(&self, _c: &WmtcmdRenderDrawIndirect) {
        self.events.borrow_mut().push(Event::Draw);
    }

    unsafe fn draw_indexed_indirect_primitives(&self, _c: &WmtcmdRenderDrawIndexedIndirect) {
        self.events.borrow_mut().push(Event::Draw);
    }

    fn draw_mesh_tg(&self, _c: &WmtcmdRenderDrawMeshthreadgroups) {
        self.events.borrow_mut().push(Event::Draw);
    }

    unsafe fn draw_mesh_tg_indirect(&self, _c: &WmtcmdRenderDrawMeshthreadgroupsIndirect) {
        self.events.borrow_mut().push(Event::Draw);
    }

    fn draw_mesh_grid(&self, _grid: MTLSize, _object: MTLSize, _mesh: MTLSize) {
        self.events.borrow_mut().push(Event::Draw);
    }

    unsafe fn draw_mesh_grid_indirect(
        &self,
        _buffer: u64,
        _offset: u64,
        _object: MTLSize,
        _mesh_width: usize,
    ) {
        self.events.borrow_mut().push(Event::Draw);
    }

    fn memory_barrier(&self, _c: &WmtcmdRenderMemoryBarrier) {}
    unsafe fn wait_fence(&self, _fence: u64, _stages: MTLRenderStages) {}
    unsafe fn update_fence(&self, _fence: u64, _stages: MTLRenderStages) {}

    fn dispatch_tile(&self, _size: MTLSize) {
        self.events.borrow_mut().push(Event::DispatchTile);
    }

    unsafe fn execute_icb(&self, _icb: u64, _executed: NSRange) {
        self.events.borrow_mut().push(Event::ExecuteIcb);
    }
}

fn mptr<T>(r: &T) -> MemPtr {
    MemPtr {
        ptr: ptr::from_ref(r).expose_provenance() as u64,
    }
}

fn vp(x: f64, width: f64) -> WMTViewport {
    WMTViewport {
        origin_x: x,
        origin_y: 0.0,
        width,
        height: 720.0,
        znear: 0.0,
        zfar: 1.0,
    }
}

fn rect(x: u64, width: u64) -> WMTScissorRect {
    WMTScissorRect {
        x,
        y: 0,
        width,
        height: 720,
    }
}

fn run_chain(encoder: &MockRenderEncoder, next_ptrs: &[(&mut MemPtr, MemPtr)], head: MemPtr) {
    for (slot, target) in next_ptrs {
        let _ = (slot, target);
    }
    // SAFETY: test chains consist of live stack nodes matching each command type.
    unsafe { encode_slice(encoder, head, |_| {}) };
}

#[test]
fn viewports_and_scissors_dedup_across_single_and_slice_and_reset_per_slice() {
    let vp_pos = vp(0.0, 1280.0);
    let vp_neg_zero = vp(-0.0, 1280.0);
    let vp_pair = [vp_pos, vp(10.0, 640.0)];
    let sc_1 = rect(0, 1280);
    let sc_pair = [sc_1, rect(16, 640)];

    let mut c9 = WmtcmdRenderSetscissorrects {
        r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECTS,
        rect_count: 2,
        reserved: [0; 3],
        next: MemPtr::NULL,
        scissor_rects: mptr(&sc_pair[0]),
    };
    let mut c8 = WmtcmdRenderSetscissorrects {
        r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECTS,
        rect_count: 1,
        reserved: [0; 3],
        next: mptr(&c9),
        scissor_rects: mptr(&sc_1),
    };
    let mut c7 = WmtcmdRenderSetscissorrect {
        r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
        reserved: [0; 3],
        next: mptr(&c8),
        scissor_rect: sc_1,
    };
    let mut c6 = WmtcmdRenderSetscissorrect {
        r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
        reserved: [0; 3],
        next: mptr(&c7),
        scissor_rect: sc_1,
    };
    let mut c5 = WmtcmdRenderSetviewports {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORTS,
        viewport_count: 2,
        reserved: [0; 3],
        next: mptr(&c6),
        viewports: mptr(&vp_pair[0]),
    };
    let mut c4 = WmtcmdRenderSetviewports {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORTS,
        viewport_count: 2,
        reserved: [0; 3],
        next: mptr(&c5),
        viewports: mptr(&vp_pair[0]),
    };
    let mut c3 = WmtcmdRenderSetviewport {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORT,
        reserved: [0; 3],
        next: mptr(&c4),
        viewport: vp_neg_zero,
    };
    let mut c2 = WmtcmdRenderSetviewports {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORTS,
        viewport_count: 1,
        reserved: [0; 3],
        next: mptr(&c3),
        viewports: mptr(&vp_pos),
    };
    let mut c1 = WmtcmdRenderSetviewport {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORT,
        reserved: [0; 3],
        next: mptr(&c2),
        viewport: vp_pos,
    };
    let c0 = WmtcmdRenderSetviewport {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORT,
        reserved: [0; 3],
        next: mptr(&c1),
        viewport: vp_pos,
    };
    let _ = (
        &mut c1, &mut c2, &mut c3, &mut c4, &mut c5, &mut c6, &mut c7, &mut c8, &mut c9,
    );

    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&c0));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetViewport(viewport_bits(&vp_pos)),
            // `-0.0` has a different bit representation than `+0.0`, so it must emit.
            Event::SetViewport(viewport_bits(&vp_neg_zero)),
            Event::SetViewports(vec![viewport_bits(&vp_pair[0]), viewport_bits(&vp_pair[1])]),
            Event::SetScissorRect(scissor_key(&sc_1)),
            Event::SetScissorRects(vec![scissor_key(&sc_pair[0]), scissor_key(&sc_pair[1])]),
        ]
    );

    // Second `encode_slice` must start with `has_viewports = false` / `has_scissors = false`.
    enc.events.borrow_mut().clear();
    let single_sc = WmtcmdRenderSetscissorrect {
        r#type: WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
        reserved: [0; 3],
        next: MemPtr::NULL,
        scissor_rect: sc_pair[1],
    };
    let single_vp = WmtcmdRenderSetviewport {
        r#type: WMT_RENDER_COMMAND_SET_VIEWPORT,
        reserved: [0; 3],
        next: mptr(&single_sc),
        viewport: vp_pair[1],
    };
    run_chain(&enc, &[], mptr(&single_vp));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetViewport(viewport_bits(&vp_pair[1])),
            Event::SetScissorRect(scissor_key(&sc_pair[1])),
        ]
    );
}

#[test]
fn blend_factor_dedups_without_skipping_stencil_ref() {
    let c4 = WmtcmdRenderSetblendcolor {
        r#type: WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF,
        stencil_ref: 7,
        reserved: [0; 3],
        next: MemPtr::NULL,
        red: 0.5,
        green: 0.25,
        blue: 0.0,
        alpha: 1.0,
    };
    let c3 = WmtcmdRenderSetblendcolor {
        r#type: WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF,
        stencil_ref: 7,
        reserved: [0; 3],
        next: mptr(&c4),
        red: 1.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    };
    let c2 = WmtcmdRenderSetblendcolor {
        r#type: WMT_RENDER_COMMAND_SET_BLEND_FACTOR,
        stencil_ref: 99,
        reserved: [0; 3],
        next: mptr(&c3),
        red: 1.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    };
    let c1 = WmtcmdRenderSetblendcolor {
        r#type: WMT_RENDER_COMMAND_SET_BLEND_FACTOR,
        stencil_ref: 0,
        reserved: [0; 3],
        next: mptr(&c2),
        red: 1.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    };

    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&c1));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetBlendColor([
                1.0_f32.to_bits(),
                0.0_f32.to_bits(),
                0.0_f32.to_bits(),
                1.0_f32.to_bits()
            ]),
            Event::SetStencilRef(7),
            Event::SetBlendColor([
                0.5_f32.to_bits(),
                0.25_f32.to_bits(),
                0.0_f32.to_bits(),
                1.0_f32.to_bits()
            ]),
        ]
    );
}

#[test]
fn visibility_mode_coalesces_toggles_flushes_at_draws_and_end_of_slice() {
    let trailing_vis = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 0,
        reserved: [0; 3],
        next: MemPtr::NULL,
        offset: 0,
    };
    let exec_icb = WmtcmdRenderExecutecommands {
        r#type: WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
        reserved: [0; 3],
        next: mptr(&trailing_vis),
        indirect_command_buffer: 1,
        location: 0,
        length: 1,
    };
    let vis_before_icb = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 2,
        reserved: [0; 3],
        next: mptr(&exec_icb),
        offset: 16,
    };
    let tile_dispatch = WmtcmdRenderDispatchThreadsPerTile {
        r#type: WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE,
        reserved: [0; 3],
        next: mptr(&vis_before_icb),
        width: 8,
        height: 8,
    };
    let draw2 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        primitive_type: 3,
        reserved: [0; 3],
        next: mptr(&tile_dispatch),
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    // Back-to-back toggle Disabled -> Boolean(8) should elide when applied is already Boolean(8).
    let vis_restore = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 1,
        reserved: [0; 3],
        next: mptr(&draw2),
        offset: 8,
    };
    let vis_disable = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 0,
        reserved: [0; 3],
        next: mptr(&vis_restore),
        offset: 0,
    };
    let draw1 = WmtcmdRenderDraw {
        r#type: WMT_RENDER_COMMAND_DRAW,
        primitive_type: 3,
        reserved: [0; 3],
        next: mptr(&vis_disable),
        vertex_start: 0,
        vertex_count: 3,
        instance_count: 1,
        base_instance: 0,
    };
    let vis_bool = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 1,
        reserved: [0; 3],
        next: mptr(&draw1),
        offset: 8,
    };
    let vis_init = WmtcmdRenderSetvisibilitymode {
        r#type: WMT_RENDER_COMMAND_SET_VISIBILITY_MODE,
        mode: 0,
        reserved: [0; 3],
        next: mptr(&vis_bool),
        offset: 0,
    };

    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&vis_init));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetVisibilityMode(1, 8),
            Event::Draw,
            Event::Draw,
            Event::DispatchTile,
            Event::SetVisibilityMode(2, 16),
            Event::ExecuteIcb,
            Event::SetVisibilityMode(0, 0),
        ]
    );
}

#[test]
fn buffer_valid_mask_handles_offset_and_set_bytes_invalidation() {
    let rebind_buf = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
        index: 2,
        reserved: [0; 3],
        next: MemPtr::NULL,
        buffer: 0xAA,
        offset: 64,
    };
    let set_bytes = WmtcmdRenderSetbytes {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BYTES,
        index: 2,
        reserved: [0; 3],
        next: mptr(&rebind_buf),
        bytes: MemPtr::NULL,
        length: 0,
    };
    let dup_off = WmtcmdRenderSetbufferoffset {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET,
        index: 2,
        reserved: [0; 3],
        next: mptr(&set_bytes),
        offset: 64,
    };
    let new_off = WmtcmdRenderSetbufferoffset {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET,
        index: 2,
        reserved: [0; 3],
        next: mptr(&dup_off),
        offset: 64,
    };
    let dup_buf = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
        index: 2,
        reserved: [0; 3],
        next: mptr(&new_off),
        buffer: 0xAA,
        offset: 16,
    };
    let bind_buf = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
        index: 2,
        reserved: [0; 3],
        next: mptr(&dup_buf),
        buffer: 0xAA,
        offset: 16,
    };

    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&bind_buf));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetBuffer(0xAA, 16, 2),
            Event::SetBufferOffset(64, 2),
            Event::SetBytes(2),
            // Must rebind full buffer after `SET_VERTEX_BYTES` cleared bit 2.
            Event::SetBuffer(0xAA, 64, 2),
        ]
    );
}

#[test]
fn use_resource_cache_dedups_stages_and_handles_collisions() {
    let mut cache = UseResourceCache::new();
    assert!(cache.should_send(0x1000, 1, 1));
    assert!(!cache.should_send(0x1000, 1, 1));
    assert!(cache.should_send(0x1000, 1, 2));
    assert!(!cache.should_send(0x1000, 1, 3));
    assert!(cache.should_send(0x1000, 2, 1));
    assert!(!cache.should_send(0x1000, 3, 1));
    // Null/invalid usage or stages never get elided.
    assert!(cache.should_send(0, 1, 1));
    assert!(cache.should_send(0x1000, 8, 1));
    assert!(cache.should_send(0x1000, 1, 0));
    // Direct-mapped collision evicts slot `idx`.
    let collided = 0x1000 ^ (1_u64 << 10);
    assert!(cache.should_send(collided, 1, 1));
    assert!(cache.should_send(0x1000, 1, 1));

    let u_dup_stages = WmtcmdRenderUseresource {
        r#type: WMT_RENDER_COMMAND_USE_RESOURCE,
        usage: 3,
        stages: 1,
        reserved: [0; 3],
        next: MemPtr::NULL,
        resource: 0x2000,
    };
    let u_write = WmtcmdRenderUseresource {
        r#type: WMT_RENDER_COMMAND_USE_RESOURCE,
        usage: 2,
        stages: 1,
        reserved: [0; 3],
        next: mptr(&u_dup_stages),
        resource: 0x2000,
    };
    let u_dup = WmtcmdRenderUseresource {
        r#type: WMT_RENDER_COMMAND_USE_RESOURCE,
        usage: 1,
        stages: 1,
        reserved: [0; 3],
        next: mptr(&u_write),
        resource: 0x2000,
    };
    let u_first = WmtcmdRenderUseresource {
        r#type: WMT_RENDER_COMMAND_USE_RESOURCE,
        usage: 1,
        stages: 1,
        reserved: [0; 3],
        next: mptr(&u_dup),
        resource: 0x2000,
    };
    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&u_first));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::UseResource(0x2000, 1, 1),
            Event::UseResource(0x2000, 2, 1),
        ]
    );
}

#[test]
fn texture_and_sampler_caches_elide_duplicates_and_rebind_on_change() {
    let fs2 = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE,
        index: 1,
        reserved: [0; 3],
        next: MemPtr::NULL,
        sampler: 0xD2,
    };
    let fs1_dup = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE,
        index: 1,
        reserved: [0; 3],
        next: mptr(&fs2),
        sampler: 0xD1,
    };
    let fs1 = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_SAMPLER_STATE,
        index: 1,
        reserved: [0; 3],
        next: mptr(&fs1_dup),
        sampler: 0xD1,
    };
    let vs_oob = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE,
        index: 16,
        reserved: [0; 3],
        next: mptr(&fs1),
        sampler: 0xC1,
    };
    let vs1_dup = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE,
        index: 3,
        reserved: [0; 3],
        next: mptr(&vs_oob),
        sampler: 0xC0,
    };
    let vs1 = WmtcmdRenderSetsampler {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_SAMPLER_STATE,
        index: 3,
        reserved: [0; 3],
        next: mptr(&vs1_dup),
        sampler: 0xC0,
    };
    let ft2 = WmtcmdRenderSettexture {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE,
        index: 4,
        reserved: [0; 3],
        next: mptr(&vs1),
        texture: 0xB2,
    };
    let frag_tex_dup = WmtcmdRenderSettexture {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE,
        index: 4,
        reserved: [0; 3],
        next: mptr(&ft2),
        texture: 0xB1,
    };
    let ft1 = WmtcmdRenderSettexture {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE,
        index: 4,
        reserved: [0; 3],
        next: mptr(&frag_tex_dup),
        texture: 0xB1,
    };
    let vert_tex_dup = WmtcmdRenderSettexture {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_TEXTURE,
        index: 2,
        reserved: [0; 3],
        next: mptr(&ft1),
        texture: 0xA1,
    };
    let vt1 = WmtcmdRenderSettexture {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_TEXTURE,
        index: 2,
        reserved: [0; 3],
        next: mptr(&vert_tex_dup),
        texture: 0xA1,
    };
    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&vt1));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetVertexTexture(0xA1, 2),
            Event::SetFragmentTexture(0xB1, 4),
            Event::SetFragmentTexture(0xB2, 4),
            Event::SetVertexSampler(0xC0, 3),
            Event::SetVertexSampler(0xC1, 16),
            Event::SetFragmentSampler(0xD1, 1),
            Event::SetFragmentSampler(0xD2, 1),
        ]
    );
}

#[test]
fn execute_icb_invalidates_all_stage_buffers_and_pso() {
    let re_pso = WmtcmdRenderSetpso {
        r#type: WMT_RENDER_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: MemPtr::NULL,
        pso: 0xBEEF,
    };
    let rebind_obj = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_OBJECT_BUFFER,
        index: 4,
        reserved: [0; 3],
        next: mptr(&re_pso),
        buffer: 0x44,
        offset: 40,
    };
    let rebind_mesh = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_MESH_BUFFER,
        index: 3,
        reserved: [0; 3],
        next: mptr(&rebind_obj),
        buffer: 0x33,
        offset: 30,
    };
    let rebind_frag = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER,
        index: 2,
        reserved: [0; 3],
        next: mptr(&rebind_mesh),
        buffer: 0x22,
        offset: 20,
    };
    let rebind_vert = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
        index: 1,
        reserved: [0; 3],
        next: mptr(&rebind_frag),
        buffer: 0x11,
        offset: 10,
    };
    let icb = WmtcmdRenderExecutecommands {
        r#type: WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER,
        reserved: [0; 3],
        next: mptr(&rebind_vert),
        indirect_command_buffer: 0x9999,
        location: 0,
        length: 1,
    };
    let pso = WmtcmdRenderSetpso {
        r#type: WMT_RENDER_COMMAND_SET_PSO,
        reserved: [0; 3],
        next: mptr(&icb),
        pso: 0xBEEF,
    };
    let ob = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_OBJECT_BUFFER,
        index: 4,
        reserved: [0; 3],
        next: mptr(&pso),
        buffer: 0x44,
        offset: 40,
    };
    let mb = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_MESH_BUFFER,
        index: 3,
        reserved: [0; 3],
        next: mptr(&ob),
        buffer: 0x33,
        offset: 30,
    };
    let fb = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_FRAGMENT_BUFFER,
        index: 2,
        reserved: [0; 3],
        next: mptr(&mb),
        buffer: 0x22,
        offset: 20,
    };
    let vb = WmtcmdRenderSetbuffer {
        r#type: WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
        index: 1,
        reserved: [0; 3],
        next: mptr(&fb),
        buffer: 0x11,
        offset: 10,
    };
    let enc = MockRenderEncoder::default();
    run_chain(&enc, &[], mptr(&vb));
    assert_eq!(
        *enc.events.borrow(),
        vec![
            Event::SetBuffer(0x11, 10, 1),
            Event::SetBuffer(0x22, 20, 2),
            Event::SetBuffer(0x33, 30, 3),
            Event::SetBuffer(0x44, 40, 4),
            Event::SetPso(0xBEEF),
            Event::ExecuteIcb,
            Event::SetBuffer(0x11, 10, 1),
            Event::SetBuffer(0x22, 20, 2),
            Event::SetBuffer(0x33, 30, 3),
            Event::SetBuffer(0x44, 40, 4),
            Event::SetPso(0xBEEF),
        ]
    );
}

#[test]
fn real_metal_render_pass_tls_and_direct_render_imp() {
    unsafe extern "C" {
        fn CFGetRetainCount(cf: *const c_void) -> isize;
    }

    let Some(device) = MTLCreateSystemDefaultDevice() else {
        return;
    };
    let Some(queue) = device.newCommandQueue() else {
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
    desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    let Some(tex_a) = device.newTextureWithDescriptor(&desc) else {
        return;
    };
    let Some(tex_b) = device.newTextureWithDescriptor(&desc) else {
        return;
    };
    let Some(buf) = device.newBufferWithLength_options(256, MTLResourceOptions::StorageModeShared)
    else {
        return;
    };
    let tex_a_handle = Retained::as_ptr(&tex_a)
        .cast::<c_void>()
        .expose_provenance() as u64;
    let handle_tex_b = Retained::as_ptr(&tex_b)
        .cast::<c_void>()
        .expose_provenance() as u64;
    let buf_handle = Retained::as_ptr(&buf).cast::<c_void>().expose_provenance() as u64;

    let empty_color = WMTColorAttachmentInfo {
        texture: 0,
        level: 0,
        slice: 0,
        depth_plane: 0,
        load_action: 0,
        store_action: 0,
        clear_color: WMTClearColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        },
        resolve_texture: 0,
        resolve_level: 0,
        resolve_slice: 0,
        resolve_depth_plane: 0,
    };
    let empty_ds = WMTDepthAttachmentInfo {
        texture: 0,
        level: 0,
        slice: 0,
        depth_plane: 0,
        load_action: 0,
        store_action: 0,
        clear_depth: 0.0,
    };
    let empty_stencil = WMTStencilAttachmentInfo {
        texture: 0,
        level: 0,
        slice: 0,
        depth_plane: 0,
        load_action: 0,
        store_action: 0,
        clear_stencil: 0,
    };
    let empty_sample = WMTRenderPassSampleBufferInfo {
        sample_buffer: 0,
        start_of_vertex_sample_index: 0,
        end_of_fragment_sample_index: 0,
    };

    // Pass 1: slot 32 with `tex_a`, plus `DirectRender` IMP encoding on real encoder.
    autoreleasepool(|_| {
        let cb = queue.commandBuffer().expect("commandBuffer");
        let mut info = WMTRenderPassInfo {
            colors: [empty_color; 8],
            depth: empty_ds,
            stencil: empty_stencil,
            default_raster_sample_count: 0,
            render_target_array_length: 0,
            render_target_height: 4,
            render_target_width: 4,
            visibility_buffer: 0,
            sample_buffers: [empty_sample; 4],
            visibility_accumulate: 0,
            tile_width: 0,
            tile_height: 0,
        };
        info.colors[0].texture = tex_a_handle;
        info.colors[0].load_action = WMT_LOAD_ACTION_CLEAR;
        info.colors[0].store_action = WMT_STORE_ACTION_STORE;

        let mut p = UnixcallGenericObjUint64ObjRet {
            handle: Retained::as_ptr(&cb).cast::<c_void>().expose_provenance() as u64,
            arg: core::ptr::from_ref(&info).expose_provenance() as u64,
            ret: 0,
        };
        // SAFETY: `p` points to live `MTLCommandBuffer` and `WMTRenderPassInfo`.
        unsafe { command_buffer_render_command_encoder(core::ptr::from_mut(&mut p).cast()) };
        assert_ne!(p.ret, 0);

        let enc_ptr = core::ptr::with_exposed_provenance::<Encoder>(u64_to_usize(p.ret));
        // SAFETY: `p.ret` is a live `MTLRenderCommandEncoder`.
        let enc = unsafe { &*enc_ptr };
        let imps = RenderImps::for_encoder(enc);
        #[cfg(target_arch = "aarch64")]
        assert!(
            imps.is_some(),
            "real MTLRenderCommandEncoder must resolve IMPs"
        );

        if let Some(imps) = imps {
            let direct = DirectRender {
                raw: core::ptr::from_ref(enc).cast::<AnyObject>().cast_mut(),
                fallback: enc,
                imps,
            };
            direct.set_viewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: 4.0,
                height: 4.0,
                znear: 0.0,
                zfar: 1.0,
            });
            direct.set_scissor_rect(MTLScissorRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            });
            // SAFETY: live `MTLBuffer` and valid encoder slot.
            unsafe { direct.set_stage_buffer(BufferStage::Vertex, buf_handle, 0, 0) };
            // SAFETY: live `MTLBuffer` and valid encoder offset/slot.
            unsafe { direct.set_stage_buffer_offset(BufferStage::Vertex, 64, 0) };
            // SAFETY: live `MTLTexture` and valid encoder slot.
            unsafe { direct.set_fragment_texture(handle_tex_b, 0) };
            // SAFETY: live `MTLBuffer` and valid usage/stages.
            unsafe {
                direct.use_resource(buf_handle, MTLResourceUsage::Read, MTLRenderStages::Vertex);
            }
            direct.set_triangle_fill_mode(MTLTriangleFillMode::Fill);
            direct.set_cull_mode(MTLCullMode::None);
            direct.set_depth_clip_mode(MTLDepthClipMode::Clip);
            direct.set_front_facing_winding(MTLWinding::Clockwise);
            direct.set_depth_bias(0.0, 0.0, 0.0);
            direct.set_stencil_ref(0);
            direct.set_blend_color(0.0, 0.0, 0.0, 1.0);
        }
        enc.endEncoding();
    });
    // TLS cleared `setTexture(None)` right after creating the encoder, so `tex_a` drops back to 1.
    let refs_a_pass1 =
        // SAFETY: `tex_a` is a live `MTLTexture`.
        unsafe { CFGetRetainCount(Retained::as_ptr(&tex_a).cast()) };
    assert_eq!(refs_a_pass1, 1);

    // Pass 2 on the same thread reuses `RenderPassTls` with `tex_b` and clears color[0].
    autoreleasepool(|_| {
        let cb = queue.commandBuffer().expect("commandBuffer");
        let mut info = WMTRenderPassInfo {
            colors: [empty_color; 8],
            depth: empty_ds,
            stencil: empty_stencil,
            default_raster_sample_count: 0,
            render_target_array_length: 0,
            render_target_height: 4,
            render_target_width: 4,
            visibility_buffer: 0,
            sample_buffers: [empty_sample; 4],
            visibility_accumulate: 0,
            tile_width: 0,
            tile_height: 0,
        };
        info.colors[1].texture = handle_tex_b;
        info.colors[1].load_action = WMT_LOAD_ACTION_CLEAR;
        info.colors[1].store_action = WMT_STORE_ACTION_DONT_CARE;

        let mut p = UnixcallGenericObjUint64ObjRet {
            handle: Retained::as_ptr(&cb).cast::<c_void>().expose_provenance() as u64,
            arg: core::ptr::from_ref(&info).expose_provenance() as u64,
            ret: 0,
        };
        // SAFETY: `p` points to live `MTLCommandBuffer` and `WMTRenderPassInfo`.
        unsafe { command_buffer_render_command_encoder(core::ptr::from_mut(&mut p).cast()) };
        assert_ne!(p.ret, 0);
        let enc_ptr = core::ptr::with_exposed_provenance::<Encoder>(u64_to_usize(p.ret));
        // SAFETY: `p.ret` is a live `MTLRenderCommandEncoder`.
        unsafe { (&*enc_ptr).endEncoding() };
    });
    let a_retain_count =
        // SAFETY: `tex_a` is a live `MTLTexture`.
        unsafe { CFGetRetainCount(Retained::as_ptr(&tex_a).cast()) };
    assert_eq!(a_retain_count, 1);
    let b_retain_count =
        // SAFETY: `tex_b` is a live `MTLTexture`.
        unsafe { CFGetRetainCount(Retained::as_ptr(&tex_b).cast()) };
    assert_eq!(b_retain_count, 1);
}
