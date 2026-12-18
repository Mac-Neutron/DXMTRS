//! Fence ring and encoder ordering (`d3d12_command_queue.cpp:115-205, 448-466, 622-729`).

use core::{ffi::c_void, ptr};
use std::sync::Arc;

use dxmt_core::{presenter::framegen, resource::Texture};
use rustc_hash::FxHashMap;
use winemetal_sys::{
    MTLBlitCommandEncoder_encodeCommands, MTLComputeCommandEncoder_encodeCommands,
    MTLDevice_newBuffer, MTLRenderCommandEncoder_encodeCommands, Obj,
    wire::{
        MemPtr, WMT_BLIT_COMMAND_FILL_BUFFER, WMT_BLIT_COMMAND_UPDATE_FENCE,
        WMT_BLIT_COMMAND_WAIT_FOR_FENCE, WMT_COMPUTE_COMMAND_UPDATE_FENCE,
        WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE, WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE,
        WMT_RENDER_COMMAND_DRAW, WMT_RENDER_COMMAND_DRAW_INDEXED,
        WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT, WMT_RENDER_COMMAND_DRAW_INDIRECT,
        WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS,
        WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS_INDIRECT, WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW,
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED,
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED_INDIRECT,
        WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDIRECT,
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW,
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED,
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED_INDIRECT,
        WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDIRECT,
        WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER, WMT_RENDER_COMMAND_UPDATE_FENCE,
        WMT_RENDER_COMMAND_WAIT_FOR_FENCE, WMT_RENDER_STAGE_FRAGMENT,
        WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED, WMT_RESOURCE_STORAGE_MODE_PRIVATE,
        WMTBufferInfo, WmtcmdBase, WmtcmdBlitFenceOp, WmtcmdBlitFillbuffer, WmtcmdComputeFenceOp,
        WmtcmdRenderFenceOp,
    },
};

use crate::{
    abi::barrier::{
        D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_DEPTH_READ,
        D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_INDEX_BUFFER,
        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
        D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE, D3D12_RESOURCE_STATE_STREAM_OUT,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
    },
    encoder::{
        BarrierEvent, BarrierEventKind, BarrierOpacity, BlitEncoderData, EncoderData, EncoderType,
        RenderEncoderData, ResolveEncoderData, TemporalDenoisedUpscaleEncoderData,
        TemporalUpscaleEncoderData, TextureViewRef,
    },
};

const SHADER_READ_STATES: u32 = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
    | D3D12_RESOURCE_STATE_INDEX_BUFFER
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    | D3D12_RESOURCE_STATE_SHADING_RATE_SOURCE
    | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

const READ_STATES: u32 = SHADER_READ_STATES
    | D3D12_RESOURCE_STATE_DEPTH_READ
    | D3D12_RESOURCE_STATE_COPY_SOURCE
    | D3D12_RESOURCE_STATE_RESOLVE_SOURCE;

const WRITE_STATES: u32 = D3D12_RESOURCE_STATE_RENDER_TARGET
    | D3D12_RESOURCE_STATE_UNORDERED_ACCESS
    | D3D12_RESOURCE_STATE_DEPTH_WRITE
    | D3D12_RESOURCE_STATE_STREAM_OUT
    | D3D12_RESOURCE_STATE_COPY_DEST
    | D3D12_RESOURCE_STATE_RESOLVE_DEST;

const FRAG_ONLY_READ_STATES: u32 =
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_DEPTH_READ;

const RENDER_ATTACHMENT_WRITE_STATES: u32 = D3D12_RESOURCE_STATE_RENDER_TARGET
    | D3D12_RESOURCE_STATE_DEPTH_WRITE
    | D3D12_RESOURCE_STATE_RESOLVE_DEST;

/// Number of `MTLFence` objects in the queue's fence ring (`kFences = 512`).
pub const FENCE_COUNT: usize = 512;
const FENCE_COUNT_U16: u16 = 512;
/// Number of `MTLFence` objects allocated when `ORDER_PRECISE` is off (`kLegacyFences = 128`).
pub const LEGACY_FENCE_COUNT: usize = 128;
const LEGACY_FENCE_COUNT_U16: u16 = 128;
const _: () = assert!(FENCE_COUNT == FENCE_COUNT_U16 as usize);
const _: () = assert!(LEGACY_FENCE_COUNT == LEGACY_FENCE_COUNT_U16 as usize);

/// Fence slot index paired with its monotonic allocation sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FenceRef {
    pub fence: u16,
    pub seq: u64,
}

/// Queue-side scheduler class of an encoder for transitive DAG coverage tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EncoderClass {
    Render = 0,
    RenderUav = 1,
    Compute = 2,
    Blit = 3,
}

/// Active frontier node carrying transitive max sequence numbers per [`EncoderClass`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontierEntry {
    pub fence: u16,
    pub seq: u64,
    pub cov: [u64; 4],
}

/// Sentinel for an absent fence index (`kNoFence = 0xffff`).
pub const NO_FENCE: u16 = 0xffff;

/// Reads the strict-serial flag from `DXMT_D3D12_OVERLAP` and `DXMT_D3D12_SERIAL`
///
/// (`d3d12_command_queue.cpp:132`).
#[must_use]
pub fn serial_from_env(overlap: Option<&str>, serial: Option<&str>) -> bool {
    overlap == Some("0") || serial == Some("1")
}

/// Returns `true` when `data`'s command chain contains a draw, mesh dispatch, tile dispatch, or ICB
///
/// (`Draws`, `d3d12_command_queue.cpp:181-205`).
#[must_use]
pub const fn draws(data: &RenderEncoderData) -> bool {
    let mut cmd = data.cmd_head.next.ptr as *const WmtcmdBase;
    while !cmd.is_null() {
        // SAFETY: `cmd` points to a valid `WmtcmdBase` node in the render encoder's command chain.
        let base = unsafe { *cmd };
        match base.r#type {
            WMT_RENDER_COMMAND_DRAW
            | WMT_RENDER_COMMAND_DRAW_INDEXED
            | WMT_RENDER_COMMAND_DRAW_INDIRECT
            | WMT_RENDER_COMMAND_DRAW_INDEXED_INDIRECT
            | WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS
            | WMT_RENDER_COMMAND_DRAW_MESH_THREADGROUPS_INDIRECT
            | WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW
            | WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED
            | WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDIRECT
            | WMT_RENDER_COMMAND_DXMT_GEOMETRY_DRAW_INDEXED_INDIRECT
            | WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW
            | WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED
            | WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDIRECT
            | WMT_RENDER_COMMAND_DXMT_TESSELLATION_MESH_DRAW_INDEXED_INDIRECT
            | WMT_RENDER_COMMAND_DISPATCH_THREADS_PER_TILE
            | WMT_RENDER_COMMAND_EXECUTE_COMMANDS_IN_BUFFER => return true,
            _ => {}
        }
        cmd = base.next.ptr as *const WmtcmdBase;
    }
    false
}

/// Per-queue fence ring and encoder ordering state (`d3d12_command_queue.cpp:119-135`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent queue scheduler flags (`serial`, `pending_full_join`, `order_precise`, `stage_precise`) are mutated directly across queue and tests."
)]
pub struct OrderState {
    pub fences: [Option<Obj>; FENCE_COUNT],
    pub fence_handles: [u64; FENCE_COUNT],
    pub fence_group: [u64; FENCE_COUNT],
    pub group: u64,
    pub next_fence: u16,
    pub frontier: Vec<u16>,
    pub waits: Vec<u16>,
    pub group_wait: u16,
    pub early: u16,
    pub list_fences: Vec<u16>,
    pub list_join: u32,
    pub serial: bool,
    pub sample_scratch: Option<Obj>,
    pub render_ops: Vec<WmtcmdRenderFenceOp>,
    pub blit_ops: Vec<WmtcmdBlitFenceOp>,
    pub compute_ops: Vec<WmtcmdComputeFenceOp>,
    pub fence_seq: u64,
    pub last_join_seq: u64,
    pub last_join_fence: Option<FenceRef>,
    pub slot_seq: [u64; FENCE_COUNT],
    pub slot_cov: [[u64; 4]; FENCE_COUNT],
    pub slot_reach: Box<[[u64; 8]]>,
    pub slot_reach_epoch: [u64; FENCE_COUNT],
    pub reach_epoch: u64,
    pub frontier_dag: Vec<FrontierEntry>,
    pub prev_encoder_fence: u16,
    pub prev_encoder_ref: Option<FenceRef>,
    pub pending_full_join: bool,
    pub last_writer: FxHashMap<*const c_void, FenceRef>,
    pub last_blit_reader: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub last_render_reader: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub active_raw: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub active_raw_frag: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub active_raw_tex: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub active_uav_raw: Vec<FenceRef>,
    pub active_uav_barrier_raw: Vec<FenceRef>,
    pub active_uav_raw_frag: Vec<FenceRef>,
    pub active_uav_raw_tex: Vec<FenceRef>,
    pub uav_writers: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub active_uav_war: Vec<FenceRef>,
    pub decay_uav_writers: Vec<FenceRef>,
    pub decay_blit_war: Vec<FenceRef>,
    pub render_buffer_writers: Vec<FenceRef>,
    pub pending_war: FxHashMap<*const c_void, Vec<FenceRef>>,
    pub precise_waits: Vec<FenceRef>,
    pub wait_stages: Vec<u8>,
    pub order_precise: bool,
    pub stage_precise: bool,
    pub barrier_cursors: Vec<usize>,
    precise_reads: Vec<*const c_void>,
    precise_writes: Vec<*const c_void>,
    precise_vtx_waits: Vec<FenceRef>,
    precise_frag_waits: Vec<FenceRef>,
    decay_scratch: Vec<FenceRef>,
}

fn push_unique_ref(list: &mut Vec<FenceRef>, item: FenceRef) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn tex_ptr(t: Option<&Arc<Texture>>) -> *const c_void {
    t.map_or(ptr::null(), |arc| Arc::as_ptr(arc).cast::<c_void>())
}

fn view_ptr(v: Option<&TextureViewRef>) -> *const c_void {
    v.map_or(ptr::null(), TextureViewRef::descriptor_ptr)
}

impl OrderState {
    /// Creates a new [`OrderState`] with pre-allocated scratch buffers.
    #[must_use]
    pub fn new(serial: bool) -> Self {
        Self {
            fences: [const { None }; FENCE_COUNT],
            fence_handles: [0; FENCE_COUNT],
            fence_group: [0; FENCE_COUNT],
            group: 2,
            next_fence: 0,
            frontier: Vec::with_capacity(FENCE_COUNT),
            waits: Vec::with_capacity(FENCE_COUNT),
            group_wait: NO_FENCE,
            early: NO_FENCE,
            list_fences: Vec::with_capacity(64),
            list_join: 0,
            serial,
            sample_scratch: None,
            render_ops: Vec::with_capacity(FENCE_COUNT + 2),
            blit_ops: Vec::with_capacity(FENCE_COUNT + 2),
            compute_ops: Vec::with_capacity(FENCE_COUNT + 2),
            fence_seq: 0,
            last_join_seq: 0,
            last_join_fence: None,
            slot_seq: [0; FENCE_COUNT],
            slot_cov: [[0; 4]; FENCE_COUNT],
            slot_reach: vec![[0; 8]; FENCE_COUNT].into_boxed_slice(),
            slot_reach_epoch: [0; FENCE_COUNT],
            reach_epoch: 1,
            frontier_dag: Vec::with_capacity(FENCE_COUNT),
            prev_encoder_fence: NO_FENCE,
            prev_encoder_ref: None,
            pending_full_join: false,
            last_writer: FxHashMap::default(),
            last_blit_reader: FxHashMap::default(),
            last_render_reader: FxHashMap::default(),
            active_raw: FxHashMap::default(),
            active_raw_frag: FxHashMap::default(),
            active_raw_tex: FxHashMap::default(),
            active_uav_raw: Vec::with_capacity(FENCE_COUNT),
            active_uav_barrier_raw: Vec::new(),
            active_uav_raw_frag: Vec::new(),
            active_uav_raw_tex: Vec::new(),
            uav_writers: FxHashMap::default(),
            active_uav_war: Vec::with_capacity(FENCE_COUNT),
            decay_uav_writers: Vec::with_capacity(FENCE_COUNT),
            decay_blit_war: Vec::with_capacity(FENCE_COUNT),
            render_buffer_writers: Vec::with_capacity(FENCE_COUNT),
            pending_war: FxHashMap::default(),
            precise_waits: Vec::with_capacity(FENCE_COUNT),
            wait_stages: Vec::with_capacity(FENCE_COUNT),
            order_precise: dxmt_core::settings::settings()
                .enabled(dxmt_core::settings::Flags::ORDER_PRECISE),
            stage_precise: dxmt_core::settings::settings()
                .enabled(dxmt_core::settings::Flags::STAGE_PRECISE),
            barrier_cursors: Vec::with_capacity(64),
            precise_reads: Vec::with_capacity(16),
            precise_writes: Vec::with_capacity(16),
            precise_vtx_waits: Vec::with_capacity(FENCE_COUNT),
            precise_frag_waits: Vec::with_capacity(FENCE_COUNT),
            decay_scratch: Vec::with_capacity(FENCE_COUNT),
        }
    }

    fn resolve_live_fields(
        f: FenceRef,
        last_join_seq: u64,
        slot_seq: &[u64; FENCE_COUNT],
        last_join_fence: Option<FenceRef>,
    ) -> Option<FenceRef> {
        if f.seq > last_join_seq && slot_seq[usize::from(f.fence)] == f.seq {
            Some(f)
        } else {
            last_join_fence
        }
    }

    fn resolve_live(&self, f: FenceRef) -> Option<FenceRef> {
        Self::resolve_live_fields(f, self.last_join_seq, &self.slot_seq, self.last_join_fence)
    }

    fn clear_dag_maps(&mut self) {
        self.frontier_dag.clear();
        self.last_writer.clear();
        self.active_raw.clear();
        self.active_raw_frag.clear();
        self.active_raw_tex.clear();
        self.active_uav_raw.clear();
        self.active_uav_barrier_raw.clear();
        self.active_uav_raw_frag.clear();
        self.active_uav_raw_tex.clear();
        self.uav_writers.clear();
        self.active_uav_war.clear();
        self.decay_uav_writers.clear();
        self.decay_blit_war.clear();
        self.render_buffer_writers.clear();
        self.pending_war.clear();
        self.last_blit_reader.clear();
        self.last_render_reader.clear();
        self.pending_full_join = false;
        self.reach_epoch += 1;
    }

    /// Records D3D12 implicit-decay/promotion fences at an `ExecuteCommandLists` boundary.
    ///
    /// Keeps per-resource DAG state live across `ExecuteCommandLists` on the same queue so pure
    /// `Render` (`FRAGMENT`) passes overlap with next-batch `VERTEX` work, while fencing decayed
    /// buffer/UAV writers (RAW/WAW) and decayed readers before next-batch writers (WAR).
    pub fn advance_execute_boundary(&mut self) {
        let min_seq = self.last_join_fence.map_or(self.last_join_seq, |jf| jf.seq);
        let mut scratch = core::mem::take(&mut self.decay_scratch);
        scratch.clear();
        self.collect_frontier_classes_since(
            &[
                EncoderClass::Compute,
                EncoderClass::RenderUav,
                EncoderClass::Blit,
            ],
            min_seq,
            &mut scratch,
        );
        for i in 0..self.render_buffer_writers.len() {
            let f = self.render_buffer_writers[i];
            if let Some(live) = self.resolve_live(f)
                && live.seq > min_seq
            {
                push_unique_ref(&mut scratch, live);
            }
        }
        for &f in &scratch {
            push_unique_ref(&mut self.active_uav_raw, f);
            push_unique_ref(&mut self.decay_uav_writers, f);
        }

        scratch.clear();
        self.collect_frontier_classes_since(
            &[
                EncoderClass::Render,
                EncoderClass::RenderUav,
                EncoderClass::Compute,
                EncoderClass::Blit,
            ],
            min_seq,
            &mut scratch,
        );
        for &f in &scratch {
            push_unique_ref(&mut self.active_uav_war, f);
            push_unique_ref(&mut self.decay_blit_war, f);
        }
        self.decay_scratch = scratch;
    }

    fn collect_frontier_classes_since(
        &self,
        classes: &[EncoderClass],
        min_seq: u64,
        out: &mut Vec<FenceRef>,
    ) {
        for fe in &self.frontier_dag {
            let hit = classes.iter().any(|&c| fe.cov[c as usize] > min_seq);
            if hit {
                push_unique_ref(
                    out,
                    FenceRef {
                        fence: fe.fence,
                        seq: fe.seq,
                    },
                );
            }
        }
    }

    fn collect_frontier_classes(&self, classes: &[EncoderClass], out: &mut Vec<FenceRef>) {
        self.collect_frontier_classes_since(classes, self.last_join_seq, out);
    }

    fn push_war(&mut self, key: *const c_void, f: FenceRef, to_uav: bool) {
        push_unique_ref(self.pending_war.entry(key).or_default(), f);
        if to_uav {
            push_unique_ref(&mut self.active_uav_war, f);
        }
    }

    fn collect_frontier_war(&mut self, key: *const c_void, classes: &[EncoderClass], to_uav: bool) {
        for fe in &self.frontier_dag {
            let hit = classes
                .iter()
                .any(|&c| fe.cov[c as usize] > self.last_join_seq);
            if hit {
                let r = FenceRef {
                    fence: fe.fence,
                    seq: fe.seq,
                };
                push_unique_ref(self.pending_war.entry(key).or_default(), r);
                if to_uav {
                    push_unique_ref(&mut self.active_uav_war, r);
                }
            }
        }
    }

    /// Feeds one [`BarrierEvent`] from `submission.barrier_events` into the precise DAG state.
    pub fn advance_barriers(&mut self, event: &BarrierEvent) {
        self.advance_barriers_with_prune(event, true);
    }

    /// Feeds one [`BarrierEvent`] into the precise DAG state, optionally pruning `active_raw`.
    pub fn advance_barriers_with_prune(&mut self, event: &BarrierEvent, prune_raw: bool) {
        match event.kind {
            BarrierEventKind::Opaque { opacity } => {
                if opacity >= BarrierOpacity::ALWAYS || opacity == BarrierOpacity::Aliasing {
                    self.pending_full_join = true;
                }
            }
            BarrierEventKind::Uav { key, simultaneous } => {
                let mut uav_fences = Vec::new();
                self.collect_frontier_classes(
                    &[EncoderClass::Compute, EncoderClass::RenderUav],
                    &mut uav_fences,
                );
                if !key.is_null()
                    && let Some(w) = self
                        .last_writer
                        .get(&key)
                        .copied()
                        .and_then(|f| self.resolve_live(f))
                {
                    push_unique_ref(&mut uav_fences, w);
                }
                for &f in &uav_fences {
                    if key.is_null() || simultaneous {
                        push_unique_ref(&mut self.active_uav_raw, f);
                    } else {
                        push_unique_ref(&mut self.active_uav_barrier_raw, f);
                    }
                    push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                    if !key.is_null() {
                        self.push_war(key, f, true);
                    }
                }
                let mut war_tmp = core::mem::take(&mut self.active_uav_war);
                self.collect_frontier_classes(
                    &[
                        EncoderClass::Render,
                        EncoderClass::RenderUav,
                        EncoderClass::Compute,
                    ],
                    &mut war_tmp,
                );
                self.active_uav_war = war_tmp;
            }
            BarrierEventKind::Aliasing { .. } => {
                self.pending_full_join = true;
            }
            BarrierEventKind::Transition {
                key,
                before,
                after,
                all_subresources,
                is_texture,
            }
            | BarrierEventKind::SimultaneousTransition {
                key,
                before,
                after,
                all_subresources,
                is_texture,
            } => {
                let simultaneous =
                    matches!(event.kind, BarrierEventKind::SimultaneousTransition { .. });
                let from_write = (before & WRITE_STATES) != 0;
                let from_read = (before & READ_STATES) != 0;
                let to_write = (after & WRITE_STATES) != 0;
                let to_read = (after & READ_STATES) != 0;
                let to_common = after == D3D12_RESOURCE_STATE_COMMON;
                let to_uav = to_write && (after & D3D12_RESOURCE_STATE_UNORDERED_ACCESS) != 0;
                let to_frag_only_shader_read = to_read
                    && !to_common
                    && (after & FRAG_ONLY_READ_STATES) != 0
                    && (after
                        & !(FRAG_ONLY_READ_STATES
                            | D3D12_RESOURCE_STATE_COPY_SOURCE
                            | D3D12_RESOURCE_STATE_RESOLVE_SOURCE))
                        == 0;
                let to_copy_only_read = to_read
                    && !to_common
                    && (after
                        & !(D3D12_RESOURCE_STATE_COPY_SOURCE
                            | D3D12_RESOURCE_STATE_RESOLVE_SOURCE))
                        == 0;
                let to_vtx_read =
                    to_common || (to_read && !to_frag_only_shader_read && !to_copy_only_read);
                let to_tex_vtx_shader_read = self.stage_precise
                    && is_texture
                    && !to_common
                    && to_read
                    && !to_frag_only_shader_read
                    && !to_copy_only_read
                    && (after
                        & !(D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                            | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                            | D3D12_RESOURCE_STATE_DEPTH_READ
                            | D3D12_RESOURCE_STATE_COPY_SOURCE
                            | D3D12_RESOURCE_STATE_RESOLVE_SOURCE
                            | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
                            | D3D12_RESOURCE_STATE_INDEX_BUFFER
                            | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT))
                        == 0;
                let to_pure_tracked_write = to_write
                    && after != 0
                    && (after & !(RENDER_ATTACHMENT_WRITE_STATES | D3D12_RESOURCE_STATE_COPY_DEST))
                        == 0;
                let to_pure_uav_write = after == D3D12_RESOURCE_STATE_UNORDERED_ACCESS;

                if before == D3D12_RESOURCE_STATE_COMMON {
                    if to_write {
                        if self.stage_precise && !simultaneous && to_pure_tracked_write {
                            self.collect_frontier_war(
                                key,
                                &[
                                    EncoderClass::Render,
                                    EncoderClass::RenderUav,
                                    EncoderClass::Compute,
                                    EncoderClass::Blit,
                                ],
                                false,
                            );
                            if let Some(w) = self
                                .last_writer
                                .get(&key)
                                .copied()
                                .and_then(|f| self.resolve_live(f))
                            {
                                self.push_war(key, w, false);
                            }
                            if let Some(uav_w) = self.uav_writers.get(&key) {
                                let live_uav_w: Vec<FenceRef> = uav_w
                                    .iter()
                                    .copied()
                                    .filter_map(|f| {
                                        Self::resolve_live_fields(
                                            f,
                                            self.last_join_seq,
                                            &self.slot_seq,
                                            self.last_join_fence,
                                        )
                                    })
                                    .collect();
                                for uw in live_uav_w {
                                    self.push_war(key, uw, false);
                                }
                            }
                            if prune_raw && all_subresources {
                                self.active_raw.remove(&key);
                                self.active_raw_frag.remove(&key);
                                self.active_raw_tex.remove(&key);
                            }
                        } else if self.stage_precise && !simultaneous && to_pure_uav_write {
                            let mut common_fences = Vec::new();
                            self.collect_frontier_classes(
                                &[
                                    EncoderClass::Render,
                                    EncoderClass::RenderUav,
                                    EncoderClass::Compute,
                                    EncoderClass::Blit,
                                ],
                                &mut common_fences,
                            );
                            if let Some(w) = self
                                .last_writer
                                .get(&key)
                                .copied()
                                .and_then(|f| self.resolve_live(f))
                            {
                                push_unique_ref(&mut common_fences, w);
                            }
                            if let Some(uav_w) = self.uav_writers.get(&key) {
                                for &f in uav_w {
                                    if let Some(uw) = Self::resolve_live_fields(
                                        f,
                                        self.last_join_seq,
                                        &self.slot_seq,
                                        self.last_join_fence,
                                    ) {
                                        push_unique_ref(&mut common_fences, uw);
                                    }
                                }
                            }
                            for f in common_fences {
                                self.push_war(key, f, true);
                                push_unique_ref(&mut self.active_uav_barrier_raw, f);
                            }
                            if prune_raw && all_subresources {
                                self.active_raw.remove(&key);
                                self.active_raw_frag.remove(&key);
                                self.active_raw_tex.remove(&key);
                            }
                        } else {
                            self.pending_full_join = true;
                        }
                    } else if to_read {
                        let writer = self
                            .last_writer
                            .get(&key)
                            .copied()
                            .and_then(|f| self.resolve_live(f));
                        if let Some(w) = writer {
                            push_unique_ref(self.uav_writers.entry(key).or_default(), w);
                            if self.stage_precise && to_frag_only_shader_read {
                                push_unique_ref(self.active_raw_frag.entry(key).or_default(), w);
                            } else if to_tex_vtx_shader_read {
                                push_unique_ref(self.active_raw_tex.entry(key).or_default(), w);
                            } else if !(self.stage_precise && to_copy_only_read) {
                                push_unique_ref(self.active_raw.entry(key).or_default(), w);
                            }
                        }
                        if (writer.is_none() || simultaneous)
                            && self
                                .frontier_dag
                                .iter()
                                .any(|fe| fe.cov[EncoderClass::Blit as usize] > self.last_join_seq)
                        {
                            if self.stage_precise && to_frag_only_shader_read {
                                let mut blit_fences = Vec::new();
                                self.collect_frontier_classes(
                                    &[EncoderClass::Blit],
                                    &mut blit_fences,
                                );
                                for &f in &blit_fences {
                                    push_unique_ref(
                                        self.active_raw_frag.entry(key).or_default(),
                                        f,
                                    );
                                    push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                                }
                            } else if to_tex_vtx_shader_read {
                                let mut blit_fences = Vec::new();
                                self.collect_frontier_classes(
                                    &[EncoderClass::Blit],
                                    &mut blit_fences,
                                );
                                for &f in &blit_fences {
                                    push_unique_ref(self.active_raw_tex.entry(key).or_default(), f);
                                    push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                                }
                            } else if simultaneous && !(self.stage_precise && to_copy_only_read) {
                                let mut blit_fences = Vec::new();
                                self.collect_frontier_classes(
                                    &[EncoderClass::Blit],
                                    &mut blit_fences,
                                );
                                for &f in &blit_fences {
                                    push_unique_ref(self.active_raw.entry(key).or_default(), f);
                                    push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                                }
                            } else if writer.is_none() {
                                self.pending_full_join = true;
                            }
                        }
                        let mut uav_fences = Vec::new();
                        self.collect_frontier_classes(
                            &[EncoderClass::Compute, EncoderClass::RenderUav],
                            &mut uav_fences,
                        );
                        for &f in &uav_fences {
                            push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                            if self.stage_precise && to_frag_only_shader_read {
                                push_unique_ref(&mut self.active_uav_raw_frag, f);
                            } else if to_tex_vtx_shader_read {
                                push_unique_ref(&mut self.active_uav_raw_tex, f);
                            } else if !(self.stage_precise && to_copy_only_read) {
                                push_unique_ref(&mut self.active_uav_raw, f);
                            }
                        }
                    }
                }

                if (from_write || (simultaneous && before != D3D12_RESOURCE_STATE_COMMON))
                    && (to_read || to_common || to_write)
                {
                    let writer = self
                        .last_writer
                        .get(&key)
                        .copied()
                        .and_then(|f| self.resolve_live(f));
                    if (before & D3D12_RESOURCE_STATE_UNORDERED_ACCESS) != 0 || simultaneous {
                        let mut uav_fences = Vec::new();
                        self.collect_frontier_classes(
                            &[EncoderClass::Compute, EncoderClass::RenderUav],
                            &mut uav_fences,
                        );
                        if let Some(w) = writer {
                            push_unique_ref(&mut uav_fences, w);
                        }
                        for &f in &uav_fences {
                            if to_read || to_common {
                                push_unique_ref(self.uav_writers.entry(key).or_default(), f);
                                if self.stage_precise && to_frag_only_shader_read {
                                    push_unique_ref(&mut self.active_uav_raw_frag, f);
                                } else if to_tex_vtx_shader_read {
                                    push_unique_ref(&mut self.active_uav_raw_tex, f);
                                } else if !(self.stage_precise && to_copy_only_read) {
                                    push_unique_ref(&mut self.active_uav_raw, f);
                                }
                            }
                            if to_write || to_common {
                                self.push_war(key, f, to_uav);
                            }
                        }
                    }
                    if let Some(w) = writer {
                        if to_read || to_common {
                            if self.stage_precise && to_frag_only_shader_read {
                                push_unique_ref(self.active_raw_frag.entry(key).or_default(), w);
                            } else if to_tex_vtx_shader_read {
                                push_unique_ref(self.active_raw_tex.entry(key).or_default(), w);
                            } else if !(self.stage_precise && to_copy_only_read) {
                                push_unique_ref(self.active_raw.entry(key).or_default(), w);
                            }
                        }
                        if to_common || to_write {
                            self.push_war(key, w, to_uav);
                        }
                    }
                }
                if from_read && !from_write && (to_read || to_common) && self.stage_precise {
                    if to_tex_vtx_shader_read {
                        if let Some(frag_fences) = self.active_raw_frag.remove(&key) {
                            for f in frag_fences {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(
                                        self.active_raw_tex.entry(key).or_default(),
                                        live,
                                    );
                                }
                            }
                        }
                        if let Some(w) = self
                            .last_writer
                            .get(&key)
                            .copied()
                            .and_then(|f| self.resolve_live(f))
                        {
                            push_unique_ref(self.active_raw_tex.entry(key).or_default(), w);
                        }
                        if let Some(uav_w) = self.uav_writers.get(&key) {
                            for &f in uav_w {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(&mut self.active_uav_raw_tex, live);
                                }
                            }
                        }
                    } else if to_vtx_read {
                        if let Some(frag_fences) = self.active_raw_frag.remove(&key) {
                            for f in frag_fences {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(self.active_raw.entry(key).or_default(), live);
                                }
                            }
                        }
                        if let Some(tex_fences) = self.active_raw_tex.remove(&key) {
                            for f in tex_fences {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(self.active_raw.entry(key).or_default(), live);
                                }
                            }
                        }
                        if let Some(w) = self
                            .last_writer
                            .get(&key)
                            .copied()
                            .and_then(|f| self.resolve_live(f))
                        {
                            push_unique_ref(self.active_raw.entry(key).or_default(), w);
                        }
                        if let Some(uav_w) = self.uav_writers.get(&key) {
                            for &f in uav_w {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(&mut self.active_uav_raw, live);
                                }
                            }
                        }
                    } else if to_frag_only_shader_read {
                        if let Some(w) = self
                            .last_writer
                            .get(&key)
                            .copied()
                            .and_then(|f| self.resolve_live(f))
                        {
                            push_unique_ref(self.active_raw_frag.entry(key).or_default(), w);
                        }
                        if let Some(uav_w) = self.uav_writers.get(&key) {
                            for &f in uav_w {
                                if let Some(live) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(&mut self.active_uav_raw_frag, live);
                                }
                            }
                        }
                    }
                }
                if (to_read || to_common)
                    && let Some(wars) = self.pending_war.get(&key)
                {
                    let live_wars: Vec<FenceRef> = wars
                        .iter()
                        .copied()
                        .filter_map(|f| {
                            Self::resolve_live_fields(
                                f,
                                self.last_join_seq,
                                &self.slot_seq,
                                self.last_join_fence,
                            )
                        })
                        .collect();
                    for f in live_wars {
                        if self.stage_precise && to_frag_only_shader_read {
                            push_unique_ref(self.active_raw_frag.entry(key).or_default(), f);
                        } else if to_tex_vtx_shader_read {
                            push_unique_ref(self.active_raw_tex.entry(key).or_default(), f);
                        } else if !(self.stage_precise && to_copy_only_read) {
                            push_unique_ref(self.active_raw.entry(key).or_default(), f);
                        }
                    }
                }
                if (from_read || (simultaneous && before != D3D12_RESOURCE_STATE_COMMON))
                    && (to_write || to_common)
                {
                    if prune_raw && to_write && all_subresources {
                        self.active_raw.remove(&key);
                        self.active_raw_frag.remove(&key);
                        self.active_raw_tex.remove(&key);
                    }
                    if to_write && to_uav {
                        if let Some(w) = self
                            .last_writer
                            .get(&key)
                            .copied()
                            .and_then(|f| self.resolve_live(f))
                        {
                            self.push_war(key, w, true);
                        }
                        if let Some(uav_w) = self.uav_writers.get(&key) {
                            let live_uav_w: Vec<FenceRef> = uav_w
                                .iter()
                                .copied()
                                .filter_map(|f| {
                                    Self::resolve_live_fields(
                                        f,
                                        self.last_join_seq,
                                        &self.slot_seq,
                                        self.last_join_fence,
                                    )
                                })
                                .collect();
                            for uw in live_uav_w {
                                self.push_war(key, uw, true);
                            }
                        }
                    }
                    if simultaneous {
                        self.collect_frontier_war(
                            key,
                            &[
                                EncoderClass::Render,
                                EncoderClass::RenderUav,
                                EncoderClass::Compute,
                                EncoderClass::Blit,
                            ],
                            to_uav,
                        );
                    } else if (before & SHADER_READ_STATES) != 0 {
                        self.collect_frontier_war(
                            key,
                            &[
                                EncoderClass::Render,
                                EncoderClass::RenderUav,
                                EncoderClass::Compute,
                            ],
                            to_uav,
                        );
                    }
                    if (before & D3D12_RESOURCE_STATE_DEPTH_READ) != 0
                        && let Some(readers) = self.last_render_reader.get(&key)
                    {
                        let war_entry = self.pending_war.entry(key).or_default();
                        for &f in readers {
                            if let Some(r) = Self::resolve_live_fields(
                                f,
                                self.last_join_seq,
                                &self.slot_seq,
                                self.last_join_fence,
                            ) {
                                push_unique_ref(war_entry, r);
                                if to_uav {
                                    push_unique_ref(&mut self.active_uav_war, r);
                                }
                            }
                        }
                    }
                    if (before
                        & (D3D12_RESOURCE_STATE_COPY_SOURCE | D3D12_RESOURCE_STATE_RESOLVE_SOURCE))
                        != 0
                    {
                        if let Some(readers) = self.last_blit_reader.get(&key) {
                            let war_entry = self.pending_war.entry(key).or_default();
                            for &f in readers {
                                if let Some(r) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(war_entry, r);
                                    if to_uav {
                                        push_unique_ref(&mut self.active_uav_war, r);
                                    }
                                }
                            }
                        }
                        if (before & D3D12_RESOURCE_STATE_RESOLVE_SOURCE) != 0
                            && let Some(readers) = self.last_render_reader.get(&key)
                        {
                            let war_entry = self.pending_war.entry(key).or_default();
                            for &f in readers {
                                if let Some(r) = Self::resolve_live_fields(
                                    f,
                                    self.last_join_seq,
                                    &self.slot_seq,
                                    self.last_join_fence,
                                ) {
                                    push_unique_ref(war_entry, r);
                                    if to_uav {
                                        push_unique_ref(&mut self.active_uav_war, r);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn record_legacy_dag_sync(&mut self, fence: u16, join: bool, early: u16) {
        self.fence_seq += 1;
        let seq = self.fence_seq;
        let f_ref = FenceRef { fence, seq };
        let mut cov = [0u64; 4];
        cov[EncoderClass::Render as usize] = seq;
        cov[EncoderClass::RenderUav as usize] = seq;
        cov[EncoderClass::Compute as usize] = seq;
        cov[EncoderClass::Blit as usize] = seq;
        for &w in &self.waits {
            if self.slot_seq[usize::from(w)] > self.last_join_seq {
                let c = self.slot_cov[usize::from(w)];
                for k in 0..4 {
                    cov[k] = cov[k].max(c[k]);
                }
            }
        }
        if join {
            self.last_join_seq = seq - 1;
            self.last_join_fence = Some(f_ref);
            self.clear_dag_maps();
            self.slot_reach[usize::from(fence)] = [0; 8];
            self.slot_reach_epoch[usize::from(fence)] = self.reach_epoch;
        } else {
            let mut reach = [0u64; 8];
            for &w in &self.waits {
                let wf = usize::from(w);
                if self.slot_seq[wf] > self.last_join_seq
                    && self.slot_reach_epoch[wf] == self.reach_epoch
                {
                    for (dst, &src) in reach.iter_mut().zip(&self.slot_reach[wf]) {
                        *dst |= src;
                    }
                }
                reach[wf / 64] |= 1u64 << (wf % 64);
            }
            self.slot_reach[usize::from(fence)] = reach;
            self.slot_reach_epoch[usize::from(fence)] = self.reach_epoch;
            self.frontier_dag
                .retain(|fe| !self.waits.contains(&fe.fence));
        }
        self.frontier_dag.push(FrontierEntry { fence, seq, cov });
        self.slot_seq[usize::from(fence)] = seq;
        self.slot_cov[usize::from(fence)] = cov;
        if early != NO_FENCE {
            self.fence_seq += 1;
            let e_seq = self.fence_seq;
            self.slot_seq[usize::from(early)] = e_seq;
            self.slot_cov[usize::from(early)] = cov;
            if join {
                self.slot_reach[usize::from(early)] = [0; 8];
                self.slot_reach_epoch[usize::from(early)] = self.reach_epoch;
            }
        }
        self.prev_encoder_fence = fence;
        self.prev_encoder_ref = Some(f_ref);
    }

    /// Number of active `MTLFence` slots used by this scheduler (`512` if precise, else `128`).
    #[must_use]
    pub const fn fence_wrap_count(&self) -> u16 {
        if self.order_precise {
            FENCE_COUNT_U16
        } else {
            LEGACY_FENCE_COUNT_U16
        }
    }

    const fn alloc_precise_slot(&mut self) -> (u16, u64) {
        let fence = self.next_fence;
        self.next_fence = (self.next_fence + 1) % self.fence_wrap_count();
        self.fence_seq += 1;
        let seq = self.fence_seq;
        (fence, seq)
    }

    fn commit_precise_dag(
        &mut self,
        class: EncoderClass,
        fence: u16,
        seq: u64,
        full_join: bool,
        early: u16,
    ) {
        let mut new_cov = [0u64; 4];
        new_cov[class as usize] = seq;
        for &w in &self.precise_waits {
            if self.slot_seq[usize::from(w.fence)] == w.seq {
                let c = self.slot_cov[usize::from(w.fence)];
                for k in 0..4 {
                    new_cov[k] = new_cov[k].max(c[k]);
                }
            }
        }
        let f_ref = FenceRef { fence, seq };
        self.slot_seq[usize::from(fence)] = seq;
        self.slot_cov[usize::from(fence)] = new_cov;
        let early_ref = if early == NO_FENCE {
            None
        } else {
            self.fence_seq += 1;
            let e_seq = self.fence_seq;
            self.slot_seq[usize::from(early)] = e_seq;
            self.slot_cov[usize::from(early)] = new_cov;
            Some(FenceRef {
                fence: early,
                seq: e_seq,
            })
        };
        self.waits.clear();
        for &w in &self.precise_waits {
            if !self.waits.contains(&w.fence) {
                self.waits.push(w.fence);
            }
        }
        if full_join {
            self.last_join_seq = seq - 1;
            self.last_join_fence = Some(early_ref.unwrap_or(f_ref));
            self.clear_dag_maps();
            self.slot_reach[usize::from(fence)] = [0; 8];
            self.slot_reach_epoch[usize::from(fence)] = self.reach_epoch;
            if early != NO_FENCE {
                self.slot_reach[usize::from(early)] = [0; 8];
                self.slot_reach_epoch[usize::from(early)] = self.reach_epoch;
            }
            self.frontier_dag.push(FrontierEntry {
                fence,
                seq,
                cov: new_cov,
            });
            self.frontier.clear();
        } else {
            let mut reach = [0u64; 8];
            for &w in &self.precise_waits {
                let wf = usize::from(w.fence);
                if self.slot_seq[wf] == w.seq && self.slot_reach_epoch[wf] == self.reach_epoch {
                    for (dst, &src) in reach.iter_mut().zip(&self.slot_reach[wf]) {
                        *dst |= src;
                    }
                }
                reach[wf / 64] |= 1u64 << (wf % 64);
            }
            self.slot_reach[usize::from(fence)] = reach;
            self.slot_reach_epoch[usize::from(fence)] = self.reach_epoch;
            self.frontier_dag.retain(|fe| {
                !self.precise_waits.contains(&FenceRef {
                    fence: fe.fence,
                    seq: fe.seq,
                })
            });
            self.frontier_dag.push(FrontierEntry {
                fence,
                seq,
                cov: new_cov,
            });
            self.frontier.retain(|f| !self.waits.contains(f));
        }
        self.frontier.push(fence);
        self.prev_encoder_fence = fence;
        self.prev_encoder_ref = Some(f_ref);
    }

    fn collect_live_dep(&self, f: FenceRef, out: &mut Vec<FenceRef>) {
        if let Some(live) = self.resolve_live(f) {
            push_unique_ref(out, live);
        }
    }

    fn push_read_key(key: *const c_void, reads_out: &mut Vec<*const c_void>) {
        if !key.is_null() && !reads_out.contains(&key) {
            reads_out.push(key);
        }
    }

    fn push_write_key(key: *const c_void, writes_out: &mut Vec<*const c_void>) {
        if !key.is_null() && !writes_out.contains(&key) {
            writes_out.push(key);
        }
    }

    fn prune_dominated(&self, waits: &mut Vec<FenceRef>) {
        if waits.len() <= 1 {
            return;
        }
        let epoch = self.reach_epoch;
        let mut write_idx = 0usize;
        for i in 0..waits.len() {
            let a = waits[i];
            let af = usize::from(a.fence);
            let word = af / 64;
            let mask = 1u64 << (af % 64);
            let dominated = waits.iter().enumerate().any(|(j, &b)| {
                j != i
                    && self.slot_reach_epoch[usize::from(b.fence)] == epoch
                    && (self.slot_reach[usize::from(b.fence)][word] & mask) != 0
            });
            if !dominated {
                waits[write_idx] = a;
                write_idx += 1;
            }
        }
        waits.truncate(write_idx);
    }

    /// Assigns the next fence and populates `self.waits` using the cross-list transitive DAG.
    pub fn order_precise(
        &mut self,
        e: &EncoderData,
        merged: &[*mut EncoderData],
        strict: bool,
        wait_prev: bool,
        allow_early: bool,
    ) -> u16 {
        self.wait_stages.clear();
        let mut has_uav = false;
        let mut writes_render_buffer = false;
        let mut has_pre_raster = false;
        let mut has_vs_tex_reads = false;
        let mut has_pre_raster_uav_reads = false;
        let mut has_ps_uav_reads = false;
        let mut has_shader_reads = false;
        let mut writes_unknown = e.writes_unknown;
        let mut reads_unknown = false;

        let mut reads = core::mem::take(&mut self.precise_reads);
        reads.clear();
        let mut writes = core::mem::take(&mut self.precise_writes);
        writes.clear();

        let e_write_cnt = usize::from(e.write_count);
        for &w in &e.writes[..e_write_cnt] {
            Self::push_write_key(w, &mut writes);
        }

        let class = match e.kind {
            EncoderType::Clear | EncoderType::Null => EncoderClass::Render,
            EncoderType::Render => {
                has_shader_reads = true;
                // SAFETY: `e.kind == EncoderType::Render` guarantees `RenderEncoderData`.
                let r = unsafe { &*ptr::from_ref(e).cast::<RenderEncoderData>() };
                has_uav |= r.uav_writes;
                writes_render_buffer |= r.visibility_buffer != 0;
                has_pre_raster |= r.use_geometry || r.use_tessellation;
                has_vs_tex_reads |= r.vs_reads_texture;
                has_pre_raster_uav_reads |= r.pre_raster_reads_uav;
                has_ps_uav_reads |= r.ps_reads_uav;
                Self::push_read_key(r.dsv_read, &mut reads);
                for &m in merged {
                    // SAFETY: `m` points to a valid `EncoderData` in the submission.
                    let m_ref = unsafe { &*m };
                    writes_unknown |= m_ref.writes_unknown;
                    let mc = usize::from(m_ref.write_count);
                    for &w in &m_ref.writes[..mc] {
                        Self::push_write_key(w, &mut writes);
                    }
                    if m_ref.kind == EncoderType::Render {
                        // SAFETY: `m_ref.kind == EncoderType::Render`.
                        let mr = unsafe { &*m.cast::<RenderEncoderData>() };
                        has_uav |= mr.uav_writes;
                        writes_render_buffer |= mr.visibility_buffer != 0;
                        has_pre_raster |= mr.use_geometry || mr.use_tessellation;
                        has_vs_tex_reads |= mr.vs_reads_texture;
                        has_pre_raster_uav_reads |= mr.pre_raster_reads_uav;
                        has_ps_uav_reads |= mr.ps_reads_uav;
                        Self::push_read_key(mr.dsv_read, &mut reads);
                    } else if m_ref.kind == EncoderType::Resolve {
                        // SAFETY: `m_ref.kind == EncoderType::Resolve`.
                        let res = unsafe { &*m.cast::<ResolveEncoderData>() };
                        Self::push_read_key(view_ptr(res.src.as_ref()), &mut reads);
                        Self::push_write_key(view_ptr(res.dst.as_ref()), &mut writes);
                    }
                }
                if has_uav {
                    EncoderClass::RenderUav
                } else {
                    EncoderClass::Render
                }
            }
            EncoderType::Compute => {
                has_shader_reads = true;
                has_uav = true;
                EncoderClass::Compute
            }
            EncoderType::Blit => {
                // SAFETY: `e.kind == EncoderType::Blit` guarantees `BlitEncoderData`.
                let b = unsafe { &*ptr::from_ref(e).cast::<BlitEncoderData>() };
                reads_unknown |= b.reads_unknown;
                for &r in &b.reads[..usize::from(b.read_count)] {
                    Self::push_read_key(r, &mut reads);
                }
                EncoderClass::Blit
            }
            EncoderType::Resolve => {
                // SAFETY: `e.kind == EncoderType::Resolve` guarantees `ResolveEncoderData`.
                let res = unsafe { &*ptr::from_ref(e).cast::<ResolveEncoderData>() };
                Self::push_read_key(view_ptr(res.src.as_ref()), &mut reads);
                Self::push_write_key(view_ptr(res.dst.as_ref()), &mut writes);
                EncoderClass::Render
            }
            EncoderType::TemporalUpscale | EncoderType::TemporalDenoisedScale => {
                Self::collect_upscale_io(e, &mut reads, &mut writes);
                EncoderClass::Compute
            }
            EncoderType::FrameGenUi => EncoderClass::Compute,
        };

        let f0 = self.next_fence;
        let full_join = self.pending_full_join
            || strict
            || self.serial
            || writes_unknown
            || reads_unknown
            || self.frontier_dag.is_empty()
            || self.slot_seq[usize::from(f0)] > self.last_join_seq;
        let use_stage_split = self.stage_precise
            && !full_join
            && e.kind == EncoderType::Render
            && !has_uav
            && !has_pre_raster;

        let mut waits = core::mem::take(&mut self.precise_waits);
        waits.clear();
        let mut dag_waits = 0usize;
        if full_join {
            for fe in &self.frontier_dag {
                push_unique_ref(
                    &mut waits,
                    FenceRef {
                        fence: fe.fence,
                        seq: fe.seq,
                    },
                );
            }
        } else if !use_stage_split {
            if wait_prev && let Some(prev) = self.prev_encoder_ref {
                self.collect_live_dep(prev, &mut waits);
            }
            if has_shader_reads {
                let render_reads = e.kind == EncoderType::Render;
                for raw_list in self.active_raw.values() {
                    for &f in raw_list {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                if render_reads {
                    for raw_list in self.active_raw_frag.values() {
                        for &f in raw_list {
                            self.collect_live_dep(f, &mut waits);
                        }
                    }
                }
                for raw_list in self.active_raw_tex.values() {
                    for &f in raw_list {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                for &f in &self.active_uav_raw {
                    self.collect_live_dep(f, &mut waits);
                }
                if render_reads {
                    for &f in &self.active_uav_raw_frag {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                for &f in &self.active_uav_raw_tex {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if has_uav || has_pre_raster_uav_reads || has_ps_uav_reads {
                for &f in &self.active_uav_barrier_raw {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if has_uav {
                for &f in &self.active_uav_war {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if class == EncoderClass::Blit && (!writes.is_empty() || writes_unknown) {
                for &f in &self.decay_blit_war {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if let Some(global_uav) = self.uav_writers.get(&ptr::null()) {
                for &f in global_uav {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            for &f in &self.decay_uav_writers {
                self.collect_live_dep(f, &mut waits);
            }
            for &r in &reads {
                if let Some(&w) = self.last_writer.get(&r) {
                    self.collect_live_dep(w, &mut waits);
                }
                if let Some(uav_w) = self.uav_writers.get(&r) {
                    for &f in uav_w {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                if let Some(war_list) = self.pending_war.get(&r) {
                    for &f in war_list {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
            }
            for &w in &writes {
                if let Some(&prev_w) = self.last_writer.get(&w) {
                    self.collect_live_dep(prev_w, &mut waits);
                }
                if let Some(uav_w) = self.uav_writers.remove(&w) {
                    for f in uav_w {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                if let Some(prev_brs) = self.last_blit_reader.get(&w) {
                    for &f in prev_brs {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                if let Some(prev_rrs) = self.last_render_reader.get(&w) {
                    for &f in prev_rrs {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
                if let Some(war_list) = self.pending_war.remove(&w) {
                    for f in war_list {
                        self.collect_live_dep(f, &mut waits);
                    }
                }
            }
            self.prune_dominated(&mut waits);
            dag_waits = waits.len();
            if waits.is_empty()
                && let Some(jf) = self.last_join_fence
            {
                push_unique_ref(&mut waits, jf);
            }
        } else {
            let mut vtx_waits = core::mem::take(&mut self.precise_vtx_waits);
            vtx_waits.clear();
            let mut frag_waits = core::mem::take(&mut self.precise_frag_waits);
            frag_waits.clear();

            if wait_prev && let Some(prev) = self.prev_encoder_ref {
                self.collect_live_dep(prev, &mut vtx_waits);
            }
            if has_shader_reads {
                for raw_list in self.active_raw.values() {
                    for &f in raw_list {
                        self.collect_live_dep(f, &mut vtx_waits);
                    }
                }
                for &f in &self.active_uav_raw {
                    self.collect_live_dep(f, &mut vtx_waits);
                }
                for raw_list in self.active_raw_frag.values() {
                    for &f in raw_list {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
                for &f in &self.active_uav_raw_frag {
                    self.collect_live_dep(f, &mut frag_waits);
                }
                let tex_dst = if has_vs_tex_reads {
                    &mut vtx_waits
                } else {
                    &mut frag_waits
                };
                for raw_list in self.active_raw_tex.values() {
                    for &f in raw_list {
                        self.collect_live_dep(f, tex_dst);
                    }
                }
                for &f in &self.active_uav_raw_tex {
                    self.collect_live_dep(f, tex_dst);
                }
                if has_pre_raster_uav_reads {
                    for &f in &self.active_uav_barrier_raw {
                        self.collect_live_dep(f, &mut vtx_waits);
                    }
                } else if has_ps_uav_reads || has_uav {
                    for &f in &self.active_uav_barrier_raw {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
            }
            if let Some(global_uav) = self.uav_writers.get(&ptr::null()) {
                for &f in global_uav {
                    self.collect_live_dep(f, &mut vtx_waits);
                }
            }
            for &f in &self.decay_uav_writers {
                self.collect_live_dep(f, &mut vtx_waits);
            }
            for &r in &reads {
                if let Some(&w) = self.last_writer.get(&r) {
                    self.collect_live_dep(w, &mut frag_waits);
                }
                if let Some(uav_w) = self.uav_writers.get(&r) {
                    for &f in uav_w {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
                if let Some(war_list) = self.pending_war.get(&r) {
                    for &f in war_list {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
            }
            for &w in &writes {
                if let Some(&prev_w) = self.last_writer.get(&w) {
                    self.collect_live_dep(prev_w, &mut frag_waits);
                }
                if let Some(uav_w) = self.uav_writers.remove(&w) {
                    for f in uav_w {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
                if let Some(prev_brs) = self.last_blit_reader.get(&w) {
                    for &f in prev_brs {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
                if let Some(prev_rrs) = self.last_render_reader.get(&w) {
                    for &f in prev_rrs {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
                if let Some(war_list) = self.pending_war.remove(&w) {
                    for f in war_list {
                        self.collect_live_dep(f, &mut frag_waits);
                    }
                }
            }

            self.prune_dominated(&mut vtx_waits);
            let dag_vtx_waits = vtx_waits.len();
            if vtx_waits.is_empty()
                && let Some(jf) = self.last_join_fence
            {
                push_unique_ref(&mut vtx_waits, jf);
            }
            if !frag_waits.is_empty() {
                let epoch = self.reach_epoch;
                frag_waits.retain(|&a| {
                    if vtx_waits.contains(&a) {
                        return false;
                    }
                    let af = usize::from(a.fence);
                    let word = af / 64;
                    let mask = 1u64 << (af % 64);
                    !vtx_waits.iter().any(|&v| {
                        self.slot_reach_epoch[usize::from(v.fence)] == epoch
                            && (self.slot_reach[usize::from(v.fence)][word] & mask) != 0
                    })
                });
                self.prune_dominated(&mut frag_waits);
            }
            dag_waits = dag_vtx_waits + frag_waits.len();

            for &v in &vtx_waits {
                push_unique_ref(&mut waits, v);
            }
            for &f in &frag_waits {
                push_unique_ref(&mut waits, f);
            }
            self.precise_vtx_waits = vtx_waits;
            self.precise_frag_waits = frag_waits;
        }
        self.precise_waits = waits;

        let (fence, seq) = self.alloc_precise_slot();
        let mut early = NO_FENCE;
        if full_join
            && !self.serial
            && !strict
            && allow_early
            && !has_uav
            && e.kind == EncoderType::Render
        {
            // SAFETY: `e.kind == EncoderType::Render` guarantees `RenderEncoderData`.
            let render = unsafe { &*ptr::from_ref(e).cast::<RenderEncoderData>() };
            if draws(render) && self.slot_seq[usize::from(self.next_fence)] < seq {
                crate::count!("#encoder early fences", 1);
                early = self.next_fence;
                self.next_fence = (self.next_fence + 1) % self.fence_wrap_count();
            }
        }
        self.early = early;
        if full_join {
            self.group += 1;
            self.list_join = e.position;
            self.group_wait = if early == NO_FENCE { fence } else { early };
        } else if self.list_join == u32::MAX {
            self.list_join = e.position;
        }
        self.fence_group[usize::from(fence)] = self.group;
        if early != NO_FENCE {
            self.fence_group[usize::from(early)] = self.group;
        }
        self.commit_precise_dag(class, fence, seq, full_join, early);
        if use_stage_split {
            for &f in &self.waits {
                let stage = if self.precise_vtx_waits.iter().any(|w| w.fence == f) {
                    0
                } else {
                    WMT_RENDER_STAGE_FRAGMENT
                };
                self.wait_stages.push(stage);
            }
        }
        if writes_unknown || reads_unknown {
            self.pending_full_join = true;
        }

        let f_ref = FenceRef { fence, seq };
        if class == EncoderClass::Render && writes_render_buffer {
            push_unique_ref(&mut self.render_buffer_writers, f_ref);
        }
        for &r in &reads {
            if matches!(class, EncoderClass::Blit) {
                push_unique_ref(self.last_blit_reader.entry(r).or_default(), f_ref);
            } else {
                push_unique_ref(self.last_render_reader.entry(r).or_default(), f_ref);
            }
        }
        for &w in &writes {
            self.last_writer.insert(w, f_ref);
            self.last_blit_reader.remove(&w);
            self.last_render_reader.remove(&w);
        }
        self.precise_reads = reads;
        self.precise_writes = writes;
        let pos = e.position as usize;
        if pos >= self.list_fences.len() {
            self.list_fences.resize(pos + 1, NO_FENCE);
        }
        self.list_fences[pos] = fence;
        if crate::stats::on() {
            self.count_order(e, full_join, dag_waits);
        }
        fence
    }

    /// Suppresses `self.early` when a sampled fragment attachment requires end-of-fragment fences.
    pub fn suppress_early(&mut self, main_fence: u16) {
        if self.early != NO_FENCE {
            if self.group_wait == self.early {
                self.group_wait = main_fence;
            }
            if let Some(jf) = self.last_join_fence
                && jf.fence == self.early
            {
                self.last_join_fence = Some(FenceRef {
                    fence: main_fence,
                    seq: self.slot_seq[usize::from(main_fence)],
                });
            }
            self.early = NO_FENCE;
        }
    }

    /// Ensures `prev` (`prev_encoder_fence` captured prior to `order`) is in `self.waits`.
    pub fn append_prev_wait(&mut self, prev: u16) {
        if prev != NO_FENCE && !self.waits.contains(&prev) {
            self.waits.push(prev);
        }
    }

    fn collect_write_deps(&mut self, key: *const c_void, waits: &mut Vec<FenceRef>) {
        if let Some(&prev_w) = self.last_writer.get(&key) {
            self.collect_live_dep(prev_w, waits);
        }
        if let Some(uav_w) = self.uav_writers.remove(&key) {
            for f in uav_w {
                self.collect_live_dep(f, waits);
            }
        }
        if let Some(prev_brs) = self.last_blit_reader.get(&key) {
            for &f in prev_brs {
                if let Some(live) = Self::resolve_live_fields(
                    f,
                    self.last_join_seq,
                    &self.slot_seq,
                    self.last_join_fence,
                ) {
                    push_unique_ref(waits, live);
                }
            }
        }
        if let Some(prev_rrs) = self.last_render_reader.get(&key) {
            for &f in prev_rrs {
                if let Some(live) = Self::resolve_live_fields(
                    f,
                    self.last_join_seq,
                    &self.slot_seq,
                    self.last_join_fence,
                ) {
                    push_unique_ref(waits, live);
                }
            }
        }
        if let Some(war_list) = self.pending_war.remove(&key) {
            for f in war_list {
                self.collect_live_dep(f, waits);
            }
        }
    }

    fn record_write_key(&mut self, key: *const c_void, f_ref: FenceRef) {
        self.last_writer.insert(key, f_ref);
        self.last_blit_reader.remove(&key);
        self.last_render_reader.remove(&key);
    }

    /// Orders a GPU timestamp counter-resolve blit pass waiting on `sample_fences`.
    pub fn order_scatter_blit(
        &mut self,
        sample_fences: &[u16],
        ring_resolved_key: *const c_void,
    ) -> u16 {
        self.wait_stages.clear();
        let mut waits = core::mem::take(&mut self.precise_waits);
        waits.clear();
        for &sf in sample_fences {
            if sf != NO_FENCE {
                let seq = self.slot_seq[usize::from(sf)];
                if seq > self.last_join_seq {
                    push_unique_ref(&mut waits, FenceRef { fence: sf, seq });
                } else if let Some(jf) = self.last_join_fence {
                    push_unique_ref(&mut waits, jf);
                }
            }
        }
        if let Some(prev) = self.prev_encoder_ref {
            self.collect_live_dep(prev, &mut waits);
        }
        let f0 = self.next_fence;
        let full_join = !self.order_precise
            || self.pending_full_join
            || self.serial
            || self.slot_seq[usize::from(f0)] > self.last_join_seq;
        if full_join {
            for fe in &self.frontier_dag {
                push_unique_ref(
                    &mut waits,
                    FenceRef {
                        fence: fe.fence,
                        seq: fe.seq,
                    },
                );
            }
            if !self.order_precise {
                for &f in &self.frontier {
                    let seq = self.slot_seq[usize::from(f)];
                    push_unique_ref(&mut waits, FenceRef { fence: f, seq });
                }
            }
        } else {
            if let Some(global_uav) = self.uav_writers.get(&ptr::null()) {
                for &f in global_uav {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            for &f in &self.decay_uav_writers {
                self.collect_live_dep(f, &mut waits);
            }
            if !ring_resolved_key.is_null() {
                self.collect_write_deps(ring_resolved_key, &mut waits);
            }
            if waits.is_empty()
                && let Some(jf) = self.last_join_fence
            {
                push_unique_ref(&mut waits, jf);
            }
        }
        self.precise_waits = waits;
        let (fence, seq) = self.alloc_precise_slot();
        self.early = NO_FENCE;
        if full_join {
            self.group += 1;
            self.group_wait = fence;
        }
        self.fence_group[usize::from(fence)] = self.group;
        self.commit_precise_dag(EncoderClass::Blit, fence, seq, full_join, NO_FENCE);
        if !ring_resolved_key.is_null() {
            self.record_write_key(ring_resolved_key, FenceRef { fence, seq });
        }
        fence
    }

    /// Orders a GPU timestamp compute scatter pass writing `result_keys` after `blit_fence`.
    pub fn order_scatter_compute(
        &mut self,
        blit_fence: u16,
        result_keys: &[*const c_void],
        ring_resolved_key: *const c_void,
    ) -> u16 {
        self.wait_stages.clear();
        let mut waits = core::mem::take(&mut self.precise_waits);
        waits.clear();
        if blit_fence != NO_FENCE {
            let b_seq = self.slot_seq[usize::from(blit_fence)];
            if b_seq > self.last_join_seq {
                push_unique_ref(
                    &mut waits,
                    FenceRef {
                        fence: blit_fence,
                        seq: b_seq,
                    },
                );
            } else if let Some(jf) = self.last_join_fence {
                push_unique_ref(&mut waits, jf);
            }
        }
        let f0 = self.next_fence;
        let full_join = !self.order_precise
            || self.pending_full_join
            || self.serial
            || self.slot_seq[usize::from(f0)] > self.last_join_seq;
        if full_join {
            for fe in &self.frontier_dag {
                push_unique_ref(
                    &mut waits,
                    FenceRef {
                        fence: fe.fence,
                        seq: fe.seq,
                    },
                );
            }
            if !self.order_precise {
                for &f in &self.frontier {
                    let seq = self.slot_seq[usize::from(f)];
                    push_unique_ref(&mut waits, FenceRef { fence: f, seq });
                }
            }
        } else {
            if let Some(global_uav) = self.uav_writers.get(&ptr::null()) {
                for &f in global_uav {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            for &f in &self.decay_uav_writers {
                self.collect_live_dep(f, &mut waits);
            }
            if !ring_resolved_key.is_null() {
                self.collect_write_deps(ring_resolved_key, &mut waits);
            }
            for &rk in result_keys {
                if !rk.is_null() {
                    self.collect_write_deps(rk, &mut waits);
                }
            }
            if waits.is_empty()
                && let Some(jf) = self.last_join_fence
            {
                push_unique_ref(&mut waits, jf);
            }
        }
        self.precise_waits = waits;
        let (fence, seq) = self.alloc_precise_slot();
        self.early = NO_FENCE;
        if full_join {
            self.group += 1;
            self.group_wait = fence;
        }
        self.fence_group[usize::from(fence)] = self.group;
        self.commit_precise_dag(EncoderClass::Compute, fence, seq, full_join, NO_FENCE);
        let f_ref = FenceRef { fence, seq };
        if !ring_resolved_key.is_null() {
            self.record_write_key(ring_resolved_key, f_ref);
        }
        for &rk in result_keys {
            if !rk.is_null() {
                self.record_write_key(rk, f_ref);
            }
        }
        fence
    }

    /// Assigns the fence `e` updates and populates `self.waits` (`Order`,
    ///
    /// `d3d12_command_queue.cpp:141-177`).
    pub fn order(&mut self, e: Option<&EncoderData>, force_join: bool, allow_early: bool) -> u16 {
        let wrap = self.fence_wrap_count();
        let fence = self.next_fence;
        self.next_fence = (self.next_fence + 1) % wrap;
        let join = e.is_none_or(|enc| enc.join)
            || force_join
            || self.serial
            || self.pending_full_join
            || self.group_wait == NO_FENCE
            || self.fence_group[usize::from(fence)] + 1 >= self.group;
        self.waits.clear();
        self.wait_stages.clear();
        self.early = NO_FENCE;
        let mut matched_deps = 0usize;
        if join {
            self.waits.extend_from_slice(&self.frontier);
            self.frontier.clear();
            self.group += 1;
            self.list_join = e.map_or(u32::MAX, |enc| enc.position);
            self.group_wait = fence;
            if !force_join
                && !self.serial
                && allow_early
                && let Some(enc) = e
                && enc.kind == EncoderType::Render
            {
                let render_ptr = ptr::from_ref(enc).cast::<RenderEncoderData>();
                // SAFETY: `enc.kind == EncoderType::Render` guarantees `enc` is the base header of
                // a `RenderEncoderData`.
                let render = unsafe { &*render_ptr };
                if draws(render) {
                    crate::count!("#encoder early fences", 1);
                    self.early = self.next_fence;
                    self.group_wait = self.early;
                    self.next_fence = (self.next_fence + 1) % wrap;
                    self.fence_group[usize::from(self.early)] = self.group;
                }
            }
        } else if let Some(enc) = e {
            if self.list_join == u32::MAX {
                self.list_join = enc.position;
            }
            self.waits.push(self.group_wait);
            if !enc.deps.is_null() {
                for i in 0..(enc.dep_count as usize) {
                    // SAFETY: `i < enc.dep_count` is within `enc.deps`.
                    let dep_ptr = unsafe { enc.deps.add(i) };
                    // SAFETY: `dep_ptr` points to a valid `u32` dependency index.
                    let dep = unsafe { *dep_ptr };
                    if dep >= self.list_join {
                        let dep_fence = self
                            .list_fences
                            .get(dep as usize)
                            .copied()
                            .unwrap_or(NO_FENCE);
                        if dep_fence != NO_FENCE {
                            matched_deps += 1;
                            if !self.waits.contains(&dep_fence) {
                                self.waits.push(dep_fence);
                            }
                        }
                    }
                }
            }
        }
        if let Some(enc) = e
            && crate::stats::on()
        {
            self.count_order(enc, join, matched_deps);
        }
        self.fence_group[usize::from(fence)] = self.group;
        self.frontier.push(fence);
        let early = self.early;
        if self.order_precise {
            self.record_legacy_dag_sync(fence, join, early);
        }
        if let Some(enc) = e {
            let pos = enc.position as usize;
            if pos >= self.list_fences.len() {
                self.list_fences.resize(pos + 1, NO_FENCE);
            }
            self.list_fences[pos] = fence;
        }
        fence
    }

    /// Allocates a distinct fence for a render pass's `pre_tail` indirect-draw resolve pass.
    ///
    /// Drains any prior frontier entries (excluding `render_fence`) into `self.waits` if the
    /// fence ring wraps around.
    pub fn alloc_pre_fence(&mut self, render_fence: u16, pos: u32) -> u16 {
        let fence = self.next_fence;
        self.next_fence = (self.next_fence + 1) % self.fence_wrap_count();
        let slot_live = if self.order_precise {
            self.slot_seq[usize::from(fence)] > self.last_join_seq
        } else {
            self.slot_seq[usize::from(fence)] > self.last_join_seq
                || self.fence_group[usize::from(fence)] + 1 >= self.group
        };
        if slot_live {
            for idx in 0..self.frontier.len() {
                let f = self.frontier[idx];
                if f != render_fence && !self.waits.contains(&f) {
                    self.waits.push(f);
                }
            }
            for fe in &self.frontier_dag {
                if fe.fence != render_fence && !self.waits.contains(&fe.fence) {
                    self.waits.push(fe.fence);
                }
            }
            self.frontier.clear();
            self.frontier.push(render_fence);
            self.group += 1;
            self.fence_group[usize::from(render_fence)] = self.group;
            if self.early != NO_FENCE {
                self.fence_group[usize::from(self.early)] = self.group;
            }
            self.group_wait = if self.early == NO_FENCE {
                render_fence
            } else {
                self.early
            };
            self.list_join = pos;
            self.fence_seq += 1;
            let new_render_seq = self.fence_seq;
            let old_render_seq = self.slot_seq[usize::from(render_fence)];
            let mut render_cov = self.slot_cov[usize::from(render_fence)];
            for c in &mut render_cov {
                if *c == old_render_seq && old_render_seq != 0 {
                    *c = new_render_seq;
                }
            }
            self.last_join_seq = new_render_seq - 1;
            let render_ref = FenceRef {
                fence: render_fence,
                seq: new_render_seq,
            };
            self.last_join_fence = Some(render_ref);
            self.slot_seq[usize::from(render_fence)] = new_render_seq;
            self.slot_cov[usize::from(render_fence)] = render_cov;
            self.clear_dag_maps();
            self.slot_reach[usize::from(render_fence)] = [0; 8];
            self.slot_reach_epoch[usize::from(render_fence)] = self.reach_epoch;
            self.frontier_dag.push(FrontierEntry {
                fence: render_fence,
                seq: new_render_seq,
                cov: render_cov,
            });
            self.prev_encoder_ref = Some(render_ref);
            self.wait_stages.clear();
        }
        self.fence_group[usize::from(fence)] = self.group;
        self.fence_seq += 1;
        let pre_seq = self.fence_seq;
        self.slot_seq[usize::from(fence)] = pre_seq;
        self.slot_cov[usize::from(fence)] = self.slot_cov[usize::from(render_fence)];
        self.slot_reach[usize::from(fence)] = self.slot_reach[usize::from(render_fence)];
        self.slot_reach_epoch[usize::from(fence)] =
            self.slot_reach_epoch[usize::from(render_fence)];
        fence
    }

    /// Passes through the sole frontier fence when `e` does a full join with 1 frontier entry.
    ///
    /// Returns `None` when `self.order_precise`, `!e.join && !strict && !self.serial`, or
    /// `self.frontier.len() != 1`.
    pub fn try_order_single_fence_passthrough(
        &mut self,
        e: &EncoderData,
        strict: bool,
    ) -> Option<u16> {
        if self.order_precise || !(e.join || strict || self.serial) || self.frontier.len() != 1 {
            return None;
        }
        let wait_idx = self.frontier[0];
        self.waits.clear();
        self.wait_stages.clear();
        self.early = NO_FENCE;
        self.group += 1;
        self.list_join = e.position;
        self.group_wait = wait_idx;
        self.fence_group[usize::from(wait_idx)] = self.group;
        if crate::stats::on() {
            self.count_order(e, true, 0);
        }
        let pos = e.position as usize;
        if pos >= self.list_fences.len() {
            self.list_fences.resize(pos + 1, NO_FENCE);
        }
        self.list_fences[pos] = wait_idx;
        self.prev_encoder_fence = wait_idx;
        let w_seq = self.slot_seq[usize::from(wait_idx)];
        self.prev_encoder_ref = Some(FenceRef {
            fence: wait_idx,
            seq: w_seq,
        });
        Some(wait_idx)
    }

    fn collect_upscale_io(
        e: &EncoderData,
        reads: &mut Vec<*const c_void>,
        writes: &mut Vec<*const c_void>,
    ) {
        match e.kind {
            EncoderType::TemporalUpscale => {
                // SAFETY: `e.kind == EncoderType::TemporalUpscale`.
                let up = unsafe { &*ptr::from_ref(e).cast::<TemporalUpscaleEncoderData>() };
                Self::push_read_key(view_ptr(up.color.as_ref()), reads);
                Self::push_read_key(view_ptr(up.depth.as_ref()), reads);
                Self::push_read_key(view_ptr(up.motion.as_ref()), reads);
                Self::push_read_key(view_ptr(up.exposure.as_ref()), reads);
                Self::push_read_key(view_ptr(up.reactive.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.depth_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.motion_scratch.as_ref()), reads);
                Self::push_write_key(view_ptr(up.output.as_ref()), writes);
                if let Some(s) = up.scaler.as_ref() {
                    Self::push_write_key(Arc::as_ptr(s).cast(), writes);
                }
            }
            EncoderType::TemporalDenoisedScale => {
                // SAFETY: `e.kind == EncoderType::TemporalDenoisedScale`.
                let up = unsafe { &*ptr::from_ref(e).cast::<TemporalDenoisedUpscaleEncoderData>() };
                Self::push_read_key(view_ptr(up.color.as_ref()), reads);
                Self::push_read_key(view_ptr(up.depth.as_ref()), reads);
                Self::push_read_key(view_ptr(up.motion.as_ref()), reads);
                Self::push_read_key(view_ptr(up.diffuse_albedo.as_ref()), reads);
                Self::push_read_key(view_ptr(up.specular_albedo.as_ref()), reads);
                Self::push_read_key(view_ptr(up.normal.as_ref()), reads);
                Self::push_read_key(view_ptr(up.roughness.as_ref()), reads);
                Self::push_read_key(view_ptr(up.specular_hit_distance.as_ref()), reads);
                Self::push_read_key(view_ptr(up.denoise_strength_mask.as_ref()), reads);
                Self::push_read_key(view_ptr(up.transparency_overlay.as_ref()), reads);
                Self::push_read_key(view_ptr(up.exposure.as_ref()), reads);
                Self::push_read_key(view_ptr(up.reactive.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.depth_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.motion_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.diffuse_albedo_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.specular_albedo_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.normal_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.roughness_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.specular_hit_distance_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.denoise_strength_mask_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.transparency_overlay_scratch.as_ref()), reads);
                Self::push_read_key(tex_ptr(up.reactive_scratch.as_ref()), reads);
                Self::push_write_key(view_ptr(up.output.as_ref()), writes);
                if let Some(s) = up.scaler.as_ref() {
                    Self::push_write_key(Arc::as_ptr(s).cast(), writes);
                }
            }
            _ => {}
        }
    }

    fn rewrite_fence_ref(&mut self, old: FenceRef, new: FenceRef) {
        let replace_vec = |vec: &mut Vec<FenceRef>| {
            for f in vec.iter_mut() {
                if *f == old {
                    *f = new;
                }
            }
        };
        if self.last_join_fence == Some(old) {
            self.last_join_fence = Some(new);
        }
        for f in self.last_writer.values_mut() {
            if *f == old {
                *f = new;
            }
        }
        for v in self.last_blit_reader.values_mut() {
            replace_vec(v);
        }
        for v in self.last_render_reader.values_mut() {
            replace_vec(v);
        }
        for v in self.active_raw.values_mut() {
            replace_vec(v);
        }
        for v in self.active_raw_frag.values_mut() {
            replace_vec(v);
        }
        for v in self.active_raw_tex.values_mut() {
            replace_vec(v);
        }
        for v in self.uav_writers.values_mut() {
            replace_vec(v);
        }
        for v in self.pending_war.values_mut() {
            replace_vec(v);
        }
        replace_vec(&mut self.active_uav_raw);
        replace_vec(&mut self.active_uav_barrier_raw);
        replace_vec(&mut self.active_uav_raw_frag);
        replace_vec(&mut self.active_uav_raw_tex);
        replace_vec(&mut self.active_uav_war);
        replace_vec(&mut self.decay_uav_writers);
        replace_vec(&mut self.decay_blit_war);
        replace_vec(&mut self.render_buffer_writers);
    }

    /// Reuses a sole live frontier (or sole pruned dependency) fence for `MetalFX` upscale.
    pub fn try_order_precise_upscale_passthrough(&mut self, e: &EncoderData) -> Option<u16> {
        if !self.order_precise
            || self.serial
            || e.writes_unknown
            || !matches!(
                e.kind,
                EncoderType::TemporalUpscale | EncoderType::TemporalDenoisedScale
            )
            || self.frontier_dag.is_empty()
        {
            return None;
        }
        if self.frontier_dag.len() == 1 {
            let fe = self.frontier_dag[0];
            let wait_idx = fe.fence;
            if fe.seq == 0 || self.slot_seq[usize::from(wait_idx)] != fe.seq {
                return None;
            }

            let mut reads = core::mem::take(&mut self.precise_reads);
            reads.clear();
            let mut writes = core::mem::take(&mut self.precise_writes);
            writes.clear();
            for &w in &e.writes[..usize::from(e.write_count)] {
                Self::push_write_key(w, &mut writes);
            }
            Self::collect_upscale_io(e, &mut reads, &mut writes);

            self.fence_seq += 1;
            let seq = self.fence_seq;
            let mut new_cov = fe.cov;
            new_cov[EncoderClass::Compute as usize] = seq;
            let f_ref = FenceRef {
                fence: wait_idx,
                seq,
            };
            self.waits.clear();
            self.wait_stages.clear();
            self.early = NO_FENCE;
            self.group += 1;
            self.list_join = e.position;
            self.group_wait = wait_idx;
            self.fence_group[usize::from(wait_idx)] = self.group;
            self.last_join_seq = seq - 1;
            self.last_join_fence = Some(f_ref);
            self.clear_dag_maps();
            self.slot_seq[usize::from(wait_idx)] = seq;
            self.slot_cov[usize::from(wait_idx)] = new_cov;
            self.slot_reach[usize::from(wait_idx)] = [0; 8];
            self.slot_reach_epoch[usize::from(wait_idx)] = self.reach_epoch;
            self.frontier_dag.clear();
            self.frontier_dag.push(FrontierEntry {
                fence: wait_idx,
                seq,
                cov: new_cov,
            });
            self.frontier.clear();
            self.frontier.push(wait_idx);

            for &r in &reads {
                push_unique_ref(self.last_render_reader.entry(r).or_default(), f_ref);
            }
            for &w in &writes {
                self.last_writer.insert(w, f_ref);
                self.last_blit_reader.remove(&w);
                self.last_render_reader.remove(&w);
            }
            self.precise_reads = reads;
            self.precise_writes = writes;

            let pos = e.position as usize;
            if pos >= self.list_fences.len() {
                self.list_fences.resize(pos + 1, NO_FENCE);
            }
            self.list_fences[pos] = wait_idx;
            self.prev_encoder_fence = wait_idx;
            self.prev_encoder_ref = Some(f_ref);
            if crate::stats::on() {
                self.count_order(e, true, 0);
            }
            return Some(wait_idx);
        }

        if self.pending_full_join
            || self.slot_seq[usize::from(self.next_fence)] > self.last_join_seq
        {
            return None;
        }
        let mut reads = core::mem::take(&mut self.precise_reads);
        reads.clear();
        let mut writes = core::mem::take(&mut self.precise_writes);
        writes.clear();
        for &w in &e.writes[..usize::from(e.write_count)] {
            Self::push_write_key(w, &mut writes);
        }
        Self::collect_upscale_io(e, &mut reads, &mut writes);

        let mut waits = core::mem::take(&mut self.precise_waits);
        waits.clear();
        if let Some(global_uav) = self.uav_writers.get(&ptr::null()) {
            for &f in global_uav {
                self.collect_live_dep(f, &mut waits);
            }
        }
        for &r in &reads {
            if let Some(&w) = self.last_writer.get(&r) {
                self.collect_live_dep(w, &mut waits);
            }
            if let Some(uav_w) = self.uav_writers.get(&r) {
                for &f in uav_w {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if let Some(war_list) = self.pending_war.get(&r) {
                for &f in war_list {
                    self.collect_live_dep(f, &mut waits);
                }
            }
        }
        for &w in &writes {
            if let Some(&prev_w) = self.last_writer.get(&w) {
                self.collect_live_dep(prev_w, &mut waits);
            }
            if let Some(uav_w) = self.uav_writers.get(&w) {
                for &f in uav_w {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if let Some(prev_brs) = self.last_blit_reader.get(&w) {
                for &f in prev_brs {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if let Some(prev_rrs) = self.last_render_reader.get(&w) {
                for &f in prev_rrs {
                    self.collect_live_dep(f, &mut waits);
                }
            }
            if let Some(war_list) = self.pending_war.get(&w) {
                for &f in war_list {
                    self.collect_live_dep(f, &mut waits);
                }
            }
        }
        self.prune_dominated(&mut waits);

        let matched = (waits.len() == 1).then(|| waits[0]).and_then(|wait_ref| {
            self.frontier_dag
                .iter()
                .position(|fe| fe.fence == wait_ref.fence && fe.seq == wait_ref.seq)
                .map(|fe_pos| (wait_ref, fe_pos))
        });
        let Some((wait_ref, fe_pos)) = matched else {
            self.precise_reads = reads;
            self.precise_writes = writes;
            self.precise_waits = waits;
            return None;
        };

        let wait_idx = wait_ref.fence;
        let wf = usize::from(wait_idx);
        let word = wf / 64;
        let mask = 1u64 << (wf % 64);
        let reached_by_other = self.frontier_dag.iter().enumerate().any(|(idx, fe)| {
            idx != fe_pos
                && self.slot_reach_epoch[usize::from(fe.fence)] == self.reach_epoch
                && (self.slot_reach[usize::from(fe.fence)][word] & mask) != 0
        });
        if reached_by_other {
            self.precise_reads = reads;
            self.precise_writes = writes;
            self.precise_waits = waits;
            return None;
        }

        self.fence_seq += 1;
        let seq = self.fence_seq;
        let f_ref = FenceRef {
            fence: wait_idx,
            seq,
        };
        self.frontier_dag[fe_pos].seq = seq;
        self.frontier_dag[fe_pos].cov[EncoderClass::Compute as usize] = seq;
        self.slot_seq[usize::from(wait_idx)] = seq;
        self.slot_cov[usize::from(wait_idx)] = self.frontier_dag[fe_pos].cov;
        self.waits.clear();
        self.wait_stages.clear();
        self.early = NO_FENCE;
        self.rewrite_fence_ref(wait_ref, f_ref);

        for &r in &reads {
            push_unique_ref(self.last_render_reader.entry(r).or_default(), f_ref);
        }
        for &w in &writes {
            self.uav_writers.remove(&w);
            self.pending_war.remove(&w);
            self.last_writer.insert(w, f_ref);
            self.last_blit_reader.remove(&w);
            self.last_render_reader.remove(&w);
        }
        self.precise_reads = reads;
        self.precise_writes = writes;
        self.precise_waits = waits;

        let pos = e.position as usize;
        if pos >= self.list_fences.len() {
            self.list_fences.resize(pos + 1, NO_FENCE);
        }
        self.list_fences[pos] = wait_idx;
        self.prev_encoder_fence = wait_idx;
        self.prev_encoder_ref = Some(f_ref);
        if crate::stats::on() {
            self.count_order(e, false, 1);
        }
        Some(wait_idx)
    }

    #[cfg(not(feature = "perf-build"))]
    fn order_dep_counts(
        &self,
        e: &EncoderData,
        join: bool,
        dep_count: usize,
    ) -> (u64, u64, u64, u64, u64) {
        let fence_waits = self.waits.len() as u64;
        if join {
            return (1, 0, 0, fence_waits, 0);
        }
        let (listed, dep_waits) = if dep_count > 0 {
            (1, dep_count as u64)
        } else {
            (0, 0)
        };
        let mut free = 0;
        let pos = e.position as usize;
        if pos > 0 && pos - 1 < self.list_fences.len() {
            let prev_fence = self.list_fences[pos - 1];
            if !self.waits.contains(&prev_fence) {
                free = 1;
            }
        }
        (0, listed, dep_waits, fence_waits, free)
    }

    fn count_order(&self, e: &EncoderData, join: bool, dep_count: usize) {
        #[cfg(not(feature = "perf-build"))]
        {
            static IDS: std::sync::LazyLock<[crate::stats::StatId; 5]> =
                std::sync::LazyLock::new(|| {
                    [
                        crate::stats::id("#encoder full joins"),
                        crate::stats::id("#encoders with a dependency list"),
                        crate::stats::id("#encoder dependency waits"),
                        crate::stats::id("#encoder fence waits"),
                        crate::stats::id("#encoder boundaries free to overlap"),
                    ]
                });
            let [joins, listed, dep_waits, fence_waits, free] = *IDS;
            let (j, l, dw, fw, fr) = self.order_dep_counts(e, join, dep_count);
            crate::stats::count_id(fence_waits, fw);
            if j > 0 {
                crate::stats::count_id(joins, j);
                return;
            }
            if l > 0 {
                crate::stats::count_id(listed, l);
                crate::stats::count_id(dep_waits, dw);
            }
            if fr > 0 {
                crate::stats::count_id(free, fr);
            }
        }
        #[cfg(feature = "perf-build")]
        let _ = (self, e, join, dep_count, Option::from(()));
    }

    /// Returns a 4-byte fill command for the queue's scratch buffer (`ScratchFill`,
    ///
    /// `d3d12_command_queue.cpp:622-637`).
    pub fn scratch_fill(&mut self, mtl_device: u64) -> WmtcmdBlitFillbuffer {
        if self.sample_scratch.is_none() && mtl_device != 0 {
            let mut info = WMTBufferInfo {
                length: 16,
                options: WMT_RESOURCE_STORAGE_MODE_PRIVATE
                    | WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED,
                memory: MemPtr::NULL,
                gpu_address: 0,
            };
            // SAFETY: `mtl_device` is a live `MTLDevice` handle (or faked in tests) and `info` is
            // valid on the stack.
            let raw = unsafe { MTLDevice_newBuffer(mtl_device, &raw mut info) };
            // SAFETY: `MTLDevice_newBuffer` returns a +1 object handle or 0.
            self.sample_scratch = unsafe { Obj::adopt(raw) };
        }
        let buffer = self.sample_scratch.as_ref().map_or(0, Obj::handle);
        WmtcmdBlitFillbuffer {
            r#type: WMT_BLIT_COMMAND_FILL_BUFFER,
            reserved: [0; 3],
            next: MemPtr::NULL,
            buffer,
            offset: 0,
            length: 4,
            value: 0,
        }
    }

    /// Joins the queue's frontier on a blit command encoder (`Join`,
    ///
    /// `d3d12_command_queue.cpp:676-682`).
    ///
    /// # Safety
    ///
    /// `encoder` must be a valid `MTLBlitCommandEncoder` handle.
    pub unsafe fn join_blit(&mut self, encoder: u64) -> u16 {
        let fence = self.order(None, true, false);
        for i in 0..self.waits.len() {
            let wait = self.waits[i];
            let op = WmtcmdBlitFenceOp {
                r#type: WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: self.fence_handles[usize::from(wait)],
            };
            // SAFETY: `encoder` is a valid `MTLBlitCommandEncoder` and `op` is live on the stack.
            unsafe {
                MTLBlitCommandEncoder_encodeCommands(
                    encoder,
                    ptr::from_ref(&op).cast::<WmtcmdBase>(),
                );
            }
        }
        fence
    }

    /// Joins the queue's frontier on a render command encoder before `before` (`Join`,
    ///
    /// `d3d12_command_queue.cpp:676-682`).
    ///
    /// # Safety
    ///
    /// `encoder` must be a valid `MTLRenderCommandEncoder` handle.
    pub unsafe fn join_render(&mut self, encoder: u64, before: u8) -> u16 {
        let fence = self.order(None, true, false);
        for i in 0..self.waits.len() {
            let wait = self.waits[i];
            let op = WmtcmdRenderFenceOp {
                r#type: WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: self.fence_handles[usize::from(wait)],
                stages: before,
            };
            // SAFETY: `encoder` is a valid `MTLRenderCommandEncoder` and `op` is live on the stack.
            unsafe {
                MTLRenderCommandEncoder_encodeCommands(
                    encoder,
                    ptr::from_ref(&op).cast::<WmtcmdBase>(),
                );
            }
        }
        fence
    }

    /// Encodes `self.waits`, the render pass commands `[head..tail]`, and the fence update(s)
    ///
    /// (`EncodeOrdered`, `d3d12_command_queue.cpp:690-717`).
    ///
    /// # Safety
    ///
    /// `encoder` must be a valid `MTLRenderCommandEncoder` handle; `head` and `tail` must be null
    /// or valid command chain nodes.
    pub unsafe fn encode_render(
        &mut self,
        encoder: u64,
        fence: u16,
        before: u8,
        head: *mut WmtcmdBase,
        tail: *mut WmtcmdBase,
        early: u16,
    ) {
        let n = self.waits.len();
        let all = n + if early == NO_FENCE { 1 } else { 2 };
        self.render_ops.clear();
        self.render_ops.resize(
            all,
            WmtcmdRenderFenceOp {
                r#type: 0,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: 0,
                stages: 0,
            },
        );
        for i in 0..all {
            let fence_idx = match i.cmp(&n) {
                core::cmp::Ordering::Less => self.waits[i],
                core::cmp::Ordering::Equal => fence,
                core::cmp::Ordering::Greater => early,
            };
            let next_ptr = if i + 1 < all && i + 1 != n {
                ptr::from_ref(&self.render_ops[i + 1]).cast::<u8>()
            } else {
                ptr::null()
            };
            self.render_ops[i] = WmtcmdRenderFenceOp {
                r#type: if i < n {
                    WMT_RENDER_COMMAND_WAIT_FOR_FENCE
                } else {
                    WMT_RENDER_COMMAND_UPDATE_FENCE
                },
                reserved: [0; 3],
                next: MemPtr::from_ptr(next_ptr),
                fence: self.fence_handles[usize::from(fence_idx)],
                stages: match i.cmp(&n) {
                    core::cmp::Ordering::Less => {
                        let ws = self.wait_stages.get(i).copied().unwrap_or(0);
                        if ws != 0 { ws } else { before }
                    }
                    core::cmp::Ordering::Equal => WMT_RENDER_STAGE_FRAGMENT,
                    core::cmp::Ordering::Greater => before,
                },
            };
        }
        let update_ptr = ptr::from_mut(&mut self.render_ops[n]).cast::<WmtcmdBase>();
        let body = if head.is_null() { update_ptr } else { head };
        if n > 0 {
            self.render_ops[n - 1].next = MemPtr::from_ptr(body.cast::<u8>());
        }
        if !tail.is_null() {
            // SAFETY: `tail` is a valid command node in the caller's render command list.
            unsafe { (*tail).next = MemPtr::from_ptr(update_ptr.cast::<u8>()) };
        }
        let start = if n > 0 {
            self.render_ops.as_ptr().cast::<WmtcmdBase>()
        } else {
            body.cast_const()
        };
        // SAFETY: `encoder` is a valid `MTLRenderCommandEncoder` and `start` is the head of a
        // valid command chain.
        unsafe { MTLRenderCommandEncoder_encodeCommands(encoder, start) };
        if !tail.is_null() {
            // SAFETY: `tail` is restored to a null `next` pointer after encoding.
            unsafe { (*tail).next = MemPtr::NULL };
        }
    }

    /// Encodes `self.waits`, the blit pass commands `[head..tail]`, and `fence` update
    ///
    /// (`EncodeOrdered`, `d3d12_command_queue.cpp:690-723`).
    ///
    /// # Safety
    ///
    /// `encoder` must be a valid `MTLBlitCommandEncoder` handle; `head` and `tail` must be null or
    /// valid command chain nodes.
    pub unsafe fn encode_blit(
        &mut self,
        encoder: u64,
        fence: u16,
        head: *mut WmtcmdBase,
        tail: *mut WmtcmdBase,
    ) {
        let n = self.waits.len();
        let all = n + 1;
        self.blit_ops.clear();
        self.blit_ops.resize(
            all,
            WmtcmdBlitFenceOp {
                r#type: 0,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: 0,
            },
        );
        for i in 0..all {
            let fence_idx = if i < n { self.waits[i] } else { fence };
            let next_ptr = if i + 1 < all && i + 1 != n {
                ptr::from_ref(&self.blit_ops[i + 1]).cast::<u8>()
            } else {
                ptr::null()
            };
            self.blit_ops[i] = WmtcmdBlitFenceOp {
                r#type: if i < n {
                    WMT_BLIT_COMMAND_WAIT_FOR_FENCE
                } else {
                    WMT_BLIT_COMMAND_UPDATE_FENCE
                },
                reserved: [0; 3],
                next: MemPtr::from_ptr(next_ptr),
                fence: self.fence_handles[usize::from(fence_idx)],
            };
        }
        let update_ptr = ptr::from_mut(&mut self.blit_ops[n]).cast::<WmtcmdBase>();
        let body = if head.is_null() { update_ptr } else { head };
        if n > 0 {
            self.blit_ops[n - 1].next = MemPtr::from_ptr(body.cast::<u8>());
        }
        if !tail.is_null() {
            // SAFETY: `tail` is a valid command node in the caller's blit command list.
            unsafe { (*tail).next = MemPtr::from_ptr(update_ptr.cast::<u8>()) };
        }
        let start = if n > 0 {
            self.blit_ops.as_ptr().cast::<WmtcmdBase>()
        } else {
            body.cast_const()
        };
        // SAFETY: `encoder` is a valid `MTLBlitCommandEncoder` and `start` is the head of a valid
        // command chain.
        unsafe { MTLBlitCommandEncoder_encodeCommands(encoder, start) };
        if !tail.is_null() {
            // SAFETY: `tail` is restored to a null `next` pointer after encoding.
            unsafe { (*tail).next = MemPtr::NULL };
        }
    }

    /// Encodes `self.waits`, the compute pass commands `[head..tail]`, and `fence` update
    ///
    /// (`EncodeOrdered`, `d3d12_command_queue.cpp:690-729`).
    ///
    /// # Safety
    ///
    /// `encoder` must be a valid `MTLComputeCommandEncoder` handle; `head` and `tail` must be null
    /// or valid command chain nodes.
    pub unsafe fn encode_compute(
        &mut self,
        encoder: u64,
        fence: u16,
        head: *mut WmtcmdBase,
        tail: *mut WmtcmdBase,
    ) {
        let n = self.waits.len();
        let all = n + 1;
        self.compute_ops.clear();
        self.compute_ops.resize(
            all,
            WmtcmdComputeFenceOp {
                r#type: 0,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: 0,
            },
        );
        for i in 0..all {
            let fence_idx = if i < n { self.waits[i] } else { fence };
            let next_ptr = if i + 1 < all && i + 1 != n {
                ptr::from_ref(&self.compute_ops[i + 1]).cast::<u8>()
            } else {
                ptr::null()
            };
            self.compute_ops[i] = WmtcmdComputeFenceOp {
                r#type: if i < n {
                    WMT_COMPUTE_COMMAND_WAIT_FOR_FENCE
                } else {
                    WMT_COMPUTE_COMMAND_UPDATE_FENCE
                },
                reserved: [0; 3],
                next: MemPtr::from_ptr(next_ptr),
                fence: self.fence_handles[usize::from(fence_idx)],
            };
        }
        let update_ptr = ptr::from_mut(&mut self.compute_ops[n]).cast::<WmtcmdBase>();
        let body = if head.is_null() { update_ptr } else { head };
        if n > 0 {
            self.compute_ops[n - 1].next = MemPtr::from_ptr(body.cast::<u8>());
        }
        if !tail.is_null() {
            // SAFETY: `tail` is a valid command node in the caller's compute command list.
            unsafe { (*tail).next = MemPtr::from_ptr(update_ptr.cast::<u8>()) };
        }
        let start = if n > 0 {
            self.compute_ops.as_ptr().cast::<WmtcmdBase>()
        } else {
            body.cast_const()
        };
        // SAFETY: `encoder` is a valid `MTLComputeCommandEncoder` and `start` is the head of a
        // valid command chain.
        unsafe { MTLComputeCommandEncoder_encodeCommands(encoder, start) };
        if !tail.is_null() {
            // SAFETY: `tail` is restored to a null `next` pointer after encoding.
            unsafe { (*tail).next = MemPtr::NULL };
        }
    }
}

impl super::dump::PixelHistoryFences for OrderState {
    fn join_blit(&mut self, blit_encoder: u64) -> usize {
        // SAFETY: `blit_encoder` is a valid `MTLBlitCommandEncoder` supplied by `dump`.
        usize::from(unsafe { Self::join_blit(self, blit_encoder) })
    }

    fn update_blit(&mut self, blit_encoder: u64, fence_slot: usize) {
        let op = WmtcmdBlitFenceOp {
            r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
            reserved: [0; 3],
            next: MemPtr::NULL,
            fence: self.fence_handles.get(fence_slot).copied().unwrap_or(0),
        };
        // SAFETY: `blit_encoder` is a valid `MTLBlitCommandEncoder` and `op` is live on the stack.
        unsafe {
            MTLBlitCommandEncoder_encodeCommands(
                blit_encoder,
                ptr::from_ref(&op).cast::<WmtcmdBase>(),
            );
        }
    }

    fn join_render(&mut self, render_encoder: u64, stage: u8) -> usize {
        // SAFETY: `render_encoder` is a valid `MTLRenderCommandEncoder` supplied by `dump`.
        usize::from(unsafe { Self::join_render(self, render_encoder, stage) })
    }

    fn update_render(&mut self, render_encoder: u64, fence_slot: usize, stage: u8) {
        let op = WmtcmdRenderFenceOp {
            r#type: WMT_RENDER_COMMAND_UPDATE_FENCE,
            reserved: [0; 3],
            next: MemPtr::NULL,
            fence: self.fence_handles.get(fence_slot).copied().unwrap_or(0),
            stages: stage,
        };
        // SAFETY: `render_encoder` is a valid `MTLRenderCommandEncoder` and `op` is live on the stack.
        unsafe {
            MTLRenderCommandEncoder_encodeCommands(
                render_encoder,
                ptr::from_ref(&op).cast::<WmtcmdBase>(),
            );
        }
    }
}

/// Adapter implementing [`framegen::Order`] over [`OrderState`]
///
/// (`d3d12_command_queue.cpp:2430-2466`).
pub struct FrameGenOrder<'a> {
    pub state: &'a mut OrderState,
    pub mtl_device: u64,
    pub done: u16,
}

impl<'a> FrameGenOrder<'a> {
    /// Creates a new [`FrameGenOrder`] over `state`.
    #[must_use]
    pub const fn new(state: &'a mut OrderState, mtl_device: u64) -> Self {
        Self {
            state,
            mtl_device,
            done: NO_FENCE,
        }
    }
}

impl framegen::Order for FrameGenOrder<'_> {
    fn wait(&mut self, begin: &Obj) {
        self.done = self.state.order(None, true, false);
        let fill = self.state.scratch_fill(self.mtl_device);
        for i in 0..self.state.waits.len() {
            let wait = self.state.waits[i];
            let op = WmtcmdBlitFenceOp {
                r#type: WMT_BLIT_COMMAND_WAIT_FOR_FENCE,
                reserved: [0; 3],
                next: MemPtr::NULL,
                fence: self.state.fence_handles[usize::from(wait)],
            };
            // SAFETY: `begin` is a valid `MTLBlitCommandEncoder` and `op` is live on the stack.
            unsafe {
                MTLBlitCommandEncoder_encodeCommands(
                    begin.handle(),
                    ptr::from_ref(&op).cast::<WmtcmdBase>(),
                );
            }
        }
        // SAFETY: `begin` is a valid `MTLBlitCommandEncoder` and `fill` is live on the stack.
        unsafe {
            MTLBlitCommandEncoder_encodeCommands(
                begin.handle(),
                ptr::from_ref(&fill).cast::<WmtcmdBase>(),
            );
        }
    }

    fn update(&mut self, end: &Obj) {
        let op = WmtcmdBlitFenceOp {
            r#type: WMT_BLIT_COMMAND_UPDATE_FENCE,
            reserved: [0; 3],
            next: MemPtr::NULL,
            fence: self.state.fence_handles[usize::from(self.done)],
        };
        // SAFETY: `end` is a valid `MTLBlitCommandEncoder` and `op` is live on the stack.
        unsafe {
            MTLBlitCommandEncoder_encodeCommands(
                end.handle(),
                ptr::from_ref(&op).cast::<WmtcmdBase>(),
            );
        }
    }
}
