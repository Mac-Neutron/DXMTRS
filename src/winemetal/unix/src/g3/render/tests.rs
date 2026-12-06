use core::{cell::RefCell, ffi::c_void, ptr};

use objc2_foundation::NSRange;
use objc2_metal::{
    MTLCullMode, MTLDepthClipMode, MTLRenderStages, MTLResourceUsage, MTLScissorRect, MTLSize,
    MTLTriangleFillMode, MTLViewport, MTLVisibilityResultMode, MTLWinding,
};
use winemetal_wire::{
    MemPtr, WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE, WMT_RENDER_COMMAND_DRAW,
    WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_RENDER_COMMAND_SET_BLEND_FACTOR,
    WMT_RENDER_COMMAND_SET_BLEND_FACTOR_AND_STENCIL_REF, WMT_RENDER_COMMAND_SET_SCISSOR_RECT,
    WMT_RENDER_COMMAND_SET_SCISSOR_RECTS, WMT_RENDER_COMMAND_SET_VERTEX_BUFFER,
    WMT_RENDER_COMMAND_SET_VERTEX_BUFFER_OFFSET, WMT_RENDER_COMMAND_SET_VERTEX_BYTES,
    WMT_RENDER_COMMAND_SET_VIEWPORT, WMT_RENDER_COMMAND_SET_VIEWPORTS,
    WMT_RENDER_COMMAND_SET_VISIBILITY_MODE, WMTScissorRect, WMTViewport,
    WmtcmdRenderDispatchThreadsPerTile, WmtcmdRenderDraw, WmtcmdRenderDrawIndexed,
    WmtcmdRenderDrawIndexedIndirect, WmtcmdRenderDrawIndirect, WmtcmdRenderDrawMeshthreadgroups,
    WmtcmdRenderDrawMeshthreadgroupsIndirect, WmtcmdRenderExecutecommands,
    WmtcmdRenderMemoryBarrier, WmtcmdRenderSetblendcolor, WmtcmdRenderSetbuffer,
    WmtcmdRenderSetbufferoffset, WmtcmdRenderSetbytes, WmtcmdRenderSetscissorrect,
    WmtcmdRenderSetscissorrects, WmtcmdRenderSetviewport, WmtcmdRenderSetviewports,
    WmtcmdRenderSetvisibilitymode,
};

use super::*;

#[derive(Debug, PartialEq)]
enum Event {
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
    Draw,
    DispatchTile,
    ExecuteIcb,
}

#[derive(Default)]
struct MockRenderEncoder {
    events: RefCell<Vec<Event>>,
}

impl RenderSink for MockRenderEncoder {
    unsafe fn use_resource(
        &self,
        _resource: u64,
        _usage: MTLResourceUsage,
        _stages: MTLRenderStages,
    ) {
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

    unsafe fn set_vertex_texture(&self, _texture: u64, _index: usize) {}
    unsafe fn set_vertex_sampler(&self, _sampler: u64, _index: usize) {}
    unsafe fn set_fragment_texture(&self, _texture: u64, _index: usize) {}
    unsafe fn set_fragment_sampler(&self, _sampler: u64, _index: usize) {}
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

    unsafe fn set_pso(&self, _pso: u64) {}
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
