//! D3D12 command encoder records (`d3d12_command_encoder.hpp`) and submission contract.
//!
//! `CommandList` (`list`) and `CommandAllocator` (`allocator`) record passes as linked lists of
//! [`EncoderData`]-headed nodes in the allocator's arena, and `CommandQueue` (`queue`) orders,
//! merges, folds, and encodes them into Metal command encoders.

use core::{ffi::c_void, ptr};
use std::sync::Arc;

pub use dxmt_core::presenter::framegen::{CameraParams, FrameGenUi, TemporalScaler};
use dxmt_core::resource::{Texture, TextureAllocation, TextureViewKey};
use winemetal_sys::Obj;
use winemetal_wire::{
    WMT_BARRIER_SCOPE_BUFFERS, WMT_BARRIER_SCOPE_TEXTURES, WMT_LOAD_ACTION_LOAD,
    WMT_STORE_ACTION_DONT_CARE, WMT_STORE_ACTION_STORE, WMTClearColor,
    WMTFXTemporalDenoisedScalerProps, WMTFXTemporalScalerProps, WmtcmdBase, WmtcmdBlitNop,
    WmtcmdComputeMemoryBarrier, WmtcmdComputeNop, WmtcmdRenderNop, WmtcmdRenderSetpso,
};

/// Maximum per-encoder tracked resource writes before falling back to `writes_unknown`.
pub const ENCODER_WRITES_CAP: usize = 64;

/// Maximum per-blit tracked source reads before falling back to `reads_unknown`.
pub const BLIT_READS_CAP: usize = 32;

use crate::{pipeline::graphics::GraphicsIcbRecipe, query_heap::QueryValues};

/// Strong reference to a [`Texture`], its [`TextureAllocation`], and a cached view key.
///
/// Equality compares `(Arc::as_ptr(&allocation), key)`, matching C++ `TextureView *` pointer
/// identity (`allocation->cached_view_[key]`).
pub struct TextureViewRef {
    pub descriptor: Arc<Texture>,
    pub allocation: Arc<TextureAllocation>,
    pub key: TextureViewKey,
    pub texture: u64,
    pub gpu_resource_id: u64,
}

impl Clone for TextureViewRef {
    fn clone(&self) -> Self {
        Self {
            descriptor: Arc::clone(&self.descriptor),
            allocation: Arc::clone(&self.allocation),
            key: self.key,
            texture: self.texture,
            gpu_resource_id: self.gpu_resource_id,
        }
    }
}

impl TextureViewRef {
    /// Resolves `key` on `descriptor`'s current allocation.
    #[must_use]
    pub fn from_texture(descriptor: &Arc<Texture>, key: TextureViewKey) -> Option<Self> {
        let allocation = descriptor.current()?;
        let view = allocation.view(key);
        Some(Self {
            descriptor: Arc::clone(descriptor),
            allocation,
            key,
            texture: view.texture,
            gpu_resource_id: view.gpu_resource_id,
        })
    }

    /// The view's `MTLTexture` handle.
    #[must_use]
    pub const fn texture(&self) -> u64 {
        self.texture
    }

    /// Raw pointer to the parent [`Texture`] descriptor for [`EncoderData::writes`].
    #[must_use]
    pub fn descriptor_ptr(&self) -> *const c_void {
        Arc::as_ptr(&self.descriptor).cast::<c_void>()
    }
}

impl PartialEq for TextureViewRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.allocation, &other.allocation) && self.key == other.key
    }
}

impl Eq for TextureViewRef {}

/// Pass encoder kind (`dxmt::d3d12::EncoderType` in `d3d12_command_encoder.hpp:29`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EncoderType {
    Null = 0,
    Clear = 1,
    Render = 2,
    Blit = 3,
    Compute = 4,
    Resolve = 5,
    TemporalUpscale = 6,
    TemporalDenoisedScale = 7,
    FrameGenUi = 8,
}

/// Timestamp sample recorded at the end of an encoder (`d3d12_command_encoder.hpp:44`).
#[repr(C)]
pub struct EncoderSample {
    /// Query heap's Metal counter sample buffer handle (`0` when CPU-fallback only).
    pub buffer: u64,
    /// Query index inside the counter sample buffer.
    pub index: u32,
    /// Shared query-heap value store written by the queue when retiring ring samples.
    pub values: Option<Arc<QueryValues>>,
    /// Slot index inside `values`.
    pub value_slot: u32,
    /// Query heap's Metal results buffer (`STORAGE_MODE_SHARED`) for GPU timestamp scatter.
    pub results_obj: Option<Obj>,
    /// GPU virtual address of `results_obj`.
    pub results_gpu_address: u64,
    /// Resource key of `heap.results` for `OrderState` WAR dependencies.
    pub results_key: usize,
}

impl EncoderSample {
    /// An empty sample slot.
    pub const EMPTY: Self = Self {
        buffer: 0,
        index: 0,
        values: None,
        value_slot: 0,
        results_obj: None,
        results_gpu_address: 0,
        results_key: 0,
    };
}

impl Clone for EncoderSample {
    fn clone(&self) -> Self {
        Self {
            buffer: self.buffer,
            index: self.index,
            values: self.values.clone(),
            value_slot: self.value_slot,
            results_obj: self.results_obj.as_ref().and_then(|o| {
                // SAFETY: `o` is a live `MTLBuffer` whose retain count is incremented.
                unsafe { Obj::retain(o.handle()) }
            }),
            results_gpu_address: self.results_gpu_address,
            results_key: self.results_key,
        }
    }
}

impl Default for EncoderSample {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Common header at offset 0 of every encoder node (`d3d12_command_encoder.hpp:39`).
#[repr(C)]
pub struct EncoderData {
    pub kind: EncoderType,
    pub next: *mut Self,
    pub id: u64,
    pub samples: [EncoderSample; 4],
    pub extra_samples: Vec<EncoderSample>,
    pub num_samples: u8,
    pub barriers: u32,
    pub barriers_last: u32,
    pub position: u32,
    pub join: bool,
    pub writes_unknown: bool,
    pub write_count: u8,
    pub write_scope: u8,
    pub writes: [*const c_void; ENCODER_WRITES_CAP],
    pub dep_count: u32,
    pub deps: *const u32,
    pub timestamp_only: bool,
    pub query_resolve_only: bool,
}

impl EncoderData {
    /// Initializes an `EncoderData` header of `kind` with `id`.
    #[must_use]
    pub const fn new(kind: EncoderType, id: u64) -> Self {
        Self {
            kind,
            next: ptr::null_mut(),
            id,
            samples: [EncoderSample::EMPTY; 4],
            extra_samples: Vec::new(),
            num_samples: 0,
            barriers: 0,
            barriers_last: 0,
            position: 0,
            join: false,
            writes_unknown: true,
            write_count: 0,
            write_scope: WMT_BARRIER_SCOPE_BUFFERS | WMT_BARRIER_SCOPE_TEXTURES,
            writes: [ptr::null(); ENCODER_WRITES_CAP],
            dep_count: 0,
            deps: ptr::null(),
            timestamp_only: false,
            query_resolve_only: false,
        }
    }

    /// Clears `writes_unknown`, `write_count`, and `write_scope` for a freshly opened encoder.
    pub const fn clear_known_writes(&mut self) {
        self.writes_unknown = false;
        self.write_count = 0;
        self.write_scope = 0;
    }
}

/// Byte range of a placed resource within its backing [`HeapObject`](crate::heap::HeapObject).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct PlacedRange {
    pub heap: *const c_void,
    pub offset: u64,
    pub size: u64,
}

impl PlacedRange {
    /// Empty / committed-resource range (`heap = null`).
    pub const EMPTY: Self = Self {
        heap: ptr::null(),
        offset: 0,
        size: 0,
    };

    /// Returns `true` if `self` and `other` overlap on the same non-null placed heap.
    ///
    /// Byte ranges `[offset, offset + size)` intersect, or either `size == 0` (unknown extent).
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        if self.heap.is_null() || self.heap != other.heap {
            return false;
        }
        if self.size == 0 || other.size == 0 {
            return true;
        }
        let self_end = self.offset.saturating_add(self.size);
        let other_end = other.offset.saturating_add(other.size);
        self.offset < other_end && other.offset < self_end
    }
}

/// Clear-only pass (`ClearEncoderData`, `d3d12_command_encoder.hpp:67`).
#[repr(C)]
pub struct ClearEncoderData {
    pub base: EncoderData,
    pub color: WMTClearColor,
    pub depth_stencil: (f32, u8),
    pub attachment: Option<TextureViewRef>,
    pub clear_dsv: u32,
    pub array_length: u32,
    pub width: u32,
    pub height: u32,
    pub depth_plane: u32,
    pub placed_heap: *const c_void,
    pub placed_offset: u64,
    pub placed_size: u64,
}

impl ClearEncoderData {
    /// Placed-heap byte range of this clear's target (`PlacedRange::EMPTY` for committed).
    #[must_use]
    pub const fn placed_range(&self) -> PlacedRange {
        PlacedRange {
            heap: self.placed_heap,
            offset: self.placed_offset,
            size: self.placed_size,
        }
    }
}

/// Color attachment state on a [`RenderEncoderData`] (`d3d12_command_encoder.hpp:82`).
pub struct RenderEncoderColorAttachmentData {
    pub attachment: Option<TextureViewRef>,
    pub load_action: u32,
    pub store_action: u32,
    pub level: u16,
    pub slice: u16,
    pub depth_plane: u32,
    pub clear_color: WMTClearColor,
    pub resolve_attachment: Option<TextureViewRef>,
    pub resolve_level: u16,
    pub resolve_slice: u16,
    pub resolve_depth_plane: u32,
}

impl Clone for RenderEncoderColorAttachmentData {
    fn clone(&self) -> Self {
        Self {
            attachment: self.attachment.clone(),
            load_action: self.load_action,
            store_action: self.store_action,
            level: self.level,
            slice: self.slice,
            depth_plane: self.depth_plane,
            clear_color: self.clear_color,
            resolve_attachment: self.resolve_attachment.clone(),
            resolve_level: self.resolve_level,
            resolve_slice: self.resolve_slice,
            resolve_depth_plane: self.resolve_depth_plane,
        }
    }
}

impl Default for RenderEncoderColorAttachmentData {
    fn default() -> Self {
        Self {
            attachment: None,
            load_action: WMT_LOAD_ACTION_LOAD,
            store_action: WMT_STORE_ACTION_STORE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_color: WMTClearColor {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
            resolve_attachment: None,
            resolve_level: 0,
            resolve_slice: 0,
            resolve_depth_plane: 0,
        }
    }
}

/// Depth attachment state on a [`RenderEncoderData`] (`d3d12_command_encoder.hpp:96`).
pub struct RenderEncoderDepthAttachmentData {
    pub attachment: Option<TextureViewRef>,
    pub load_action: u32,
    pub store_action: u32,
    pub level: u16,
    pub slice: u16,
    pub depth_plane: u32,
    pub clear_depth: f32,
}

impl Clone for RenderEncoderDepthAttachmentData {
    fn clone(&self) -> Self {
        Self {
            attachment: self.attachment.clone(),
            load_action: self.load_action,
            store_action: self.store_action,
            level: self.level,
            slice: self.slice,
            depth_plane: self.depth_plane,
            clear_depth: self.clear_depth,
        }
    }
}

impl Default for RenderEncoderDepthAttachmentData {
    fn default() -> Self {
        Self {
            attachment: None,
            load_action: WMT_LOAD_ACTION_LOAD,
            store_action: WMT_STORE_ACTION_DONT_CARE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_depth: 1.0,
        }
    }
}

/// Stencil attachment state on a [`RenderEncoderData`] (`d3d12_command_encoder.hpp:106`).
pub struct RenderEncoderStencilAttachmentData {
    pub attachment: Option<TextureViewRef>,
    pub load_action: u32,
    pub store_action: u32,
    pub level: u16,
    pub slice: u16,
    pub depth_plane: u32,
    pub clear_stencil: u8,
}

impl Clone for RenderEncoderStencilAttachmentData {
    fn clone(&self) -> Self {
        Self {
            attachment: self.attachment.clone(),
            load_action: self.load_action,
            store_action: self.store_action,
            level: self.level,
            slice: self.slice,
            depth_plane: self.depth_plane,
            clear_stencil: self.clear_stencil,
        }
    }
}

impl Default for RenderEncoderStencilAttachmentData {
    fn default() -> Self {
        Self {
            attachment: None,
            load_action: WMT_LOAD_ACTION_LOAD,
            store_action: WMT_STORE_ACTION_DONT_CARE,
            level: 0,
            slice: 0,
            depth_plane: 0,
            clear_stencil: 0,
        }
    }
}

/// Render pass encoder record (`RenderEncoderData`, `d3d12_command_encoder.hpp:116`).
#[repr(C)]
pub struct RenderEncoderData {
    pub base: EncoderData,
    pub colors: [RenderEncoderColorAttachmentData; 8],
    pub depth: RenderEncoderDepthAttachmentData,
    pub stencil: RenderEncoderStencilAttachmentData,
    pub default_raster_sample_count: u8,
    pub render_target_array_length: u16,
    pub render_target_height: u32,
    pub render_target_width: u32,
    pub cmd_head: WmtcmdRenderNop,
    pub cmd_tail: *mut WmtcmdBase,
    pub dsv_planar_flags: u8,
    pub dsv_readonly_flags: u8,
    pub dsv_explicit_discard: u8,
    pub render_target_count: u8,
    pub use_visibility_result: bool,
    pub visibility_active: bool,
    pub visibility_buffer: u64,
    pub visibility_buffer_key: *const c_void,
    pub use_tessellation: bool,
    pub use_geometry: bool,
    pub has_non_adaptable_pso: bool,
    pub has_ps: bool,
    pub color_written_mask: u8,
    pub simultaneous_color_mask: u8,
    pub simultaneous_dsv: bool,
    pub uav_writes: bool,
    pub pre_raster_reads_uav: bool,
    pub ps_reads_uav: bool,
    pub vs_reads_texture: bool,
    pub depth_read: bool,
    pub depth_written: bool,
    pub stencil_read: bool,
    pub stencil_written: bool,
    pub suspending_or_resuming: bool,
    pub dsv_read: *const c_void,
    pub pso_sets: Vec<(*mut WmtcmdRenderSetpso, Arc<GraphicsIcbRecipe>, bool)>,
    pub pre_head: WmtcmdComputeNop,
    pub pre_tail: *mut WmtcmdBase,
}

/// Return value of [`clear_slot`] when `c` clears the depth/stencil attachment of `r`.
pub const CLEAR_DEPTH_STENCIL: i32 = 8;

/// Checks whether a clear-only pass `c` can fold into render pass `r`'s load action.
///
/// Returns the color attachment index (`0..8`), [`CLEAR_DEPTH_STENCIL`] (`8`) for depth/stencil,
/// or `-1` when `c` cannot fold into `r`.
#[must_use]
pub fn clear_slot(c: &ClearEncoderData, r: &RenderEncoderData) -> i32 {
    if c.width != r.render_target_width
        || c.height != r.render_target_height
        || c.array_length != u32::from(r.render_target_array_length)
    {
        return -1;
    }
    if c.clear_dsv != 0 {
        let depth_mismatch = (c.clear_dsv & 1) != 0 && r.depth.attachment != c.attachment;
        let stencil_mismatch = (c.clear_dsv & 2) != 0 && r.stencil.attachment != c.attachment;
        return if depth_mismatch || stencil_mismatch {
            -1
        } else {
            CLEAR_DEPTH_STENCIL
        };
    }
    for (i, color) in r.colors.iter().enumerate() {
        if color.attachment.is_some()
            && color.attachment == c.attachment
            && color.depth_plane == c.depth_plane
        {
            return i32::try_from(i).unwrap_or(-1);
        }
    }
    -1
}

/// Standalone `CopyResource` into a `FLIP_DISCARD` non-UAV swapchain backbuffer.
pub struct DeferredPresentCopyDesc {
    pub queue_pool_id: usize,
    pub src_tex: Arc<Texture>,
    pub dst_tex: Arc<Texture>,
    pub src_handle: u64,
    pub dst_handle: u64,
    pub src_heap: Option<crate::device::PlacedHeapHold>,
}

impl Clone for DeferredPresentCopyDesc {
    fn clone(&self) -> Self {
        Self {
            queue_pool_id: self.queue_pool_id,
            src_tex: Arc::clone(&self.src_tex),
            dst_tex: Arc::clone(&self.dst_tex),
            src_handle: self.src_handle,
            dst_handle: self.dst_handle,
            src_heap: self.src_heap.clone(),
        }
    }
}

/// Blit pass encoder record (`BlitEncoderData`, `d3d12_command_encoder.hpp:160`).
#[repr(C)]
pub struct BlitEncoderData {
    pub base: EncoderData,
    pub cmd_head: WmtcmdBlitNop,
    pub cmd_tail: *mut WmtcmdBase,
    pub reads: [*const c_void; BLIT_READS_CAP],
    pub read_count: u8,
    pub reads_unknown: bool,
    pub has_query_resolve: bool,
    pub deferred_present_copy: Option<DeferredPresentCopyDesc>,
    pub retained_objs: Vec<Obj>,
}

impl BlitEncoderData {
    /// Records a source resource key read by this blit pass for `OrderState` WAR tracking.
    pub fn add_read(&mut self, key: *const c_void) {
        if key.is_null() {
            return;
        }
        let n = usize::from(self.read_count);
        if self.reads[..n].contains(&key) {
            return;
        }
        if n < self.reads.len() {
            self.reads[n] = key;
            self.read_count += 1;
        } else {
            self.reads_unknown = true;
        }
    }
}

/// Compute pass encoder record (`ComputeEncoderData`, `d3d12_command_encoder.hpp:165`).
#[repr(C)]
pub struct ComputeEncoderData {
    pub base: EncoderData,
    pub cmd_head: WmtcmdComputeNop,
    pub cmd_tail: *mut WmtcmdBase,
    pub emitted_barrier_scopes: u8,
    pub last_barrier_cmd: *mut WmtcmdComputeMemoryBarrier,
}

/// MSAA resolve pass encoder record (`ResolveEncoderData`, `d3d12_command_encoder.hpp:169`).
#[repr(C)]
pub struct ResolveEncoderData {
    pub base: EncoderData,
    pub src: Option<TextureViewRef>,
    pub dst: Option<TextureViewRef>,
}

/// `MetalFX` temporal upscale encoder record (`d3d12_command_encoder.hpp:178`).
#[repr(C)]
pub struct TemporalUpscaleEncoderData {
    pub base: EncoderData,
    pub scaler: Option<Arc<TemporalScaler>>,
    pub color: Option<TextureViewRef>,
    pub depth: Option<TextureViewRef>,
    pub motion: Option<TextureViewRef>,
    pub exposure: Option<TextureViewRef>,
    pub reactive: Option<TextureViewRef>,
    pub output: Option<TextureViewRef>,
    pub depth_scratch: Option<Arc<Texture>>,
    pub motion_scratch: Option<Arc<Texture>>,
    pub output_scratch: Option<Arc<Texture>>,
    pub props: WMTFXTemporalScalerProps,
    pub camera: CameraParams,
}

/// `MetalFX` temporal denoised upscale encoder record (`DLSSD`).
#[repr(C)]
pub struct TemporalDenoisedUpscaleEncoderData {
    pub base: EncoderData,
    pub scaler: Option<Arc<TemporalScaler>>,
    pub color: Option<TextureViewRef>,
    pub output: Option<TextureViewRef>,
    pub depth: Option<TextureViewRef>,
    pub motion: Option<TextureViewRef>,
    pub diffuse_albedo: Option<TextureViewRef>,
    pub specular_albedo: Option<TextureViewRef>,
    pub normal: Option<TextureViewRef>,
    pub roughness: Option<TextureViewRef>,
    pub specular_hit_distance: Option<TextureViewRef>,
    pub denoise_strength_mask: Option<TextureViewRef>,
    pub transparency_overlay: Option<TextureViewRef>,
    pub exposure: Option<TextureViewRef>,
    pub reactive: Option<TextureViewRef>,
    pub depth_scratch: Option<Arc<Texture>>,
    pub motion_scratch: Option<Arc<Texture>>,
    pub output_scratch: Option<Arc<Texture>>,
    pub diffuse_albedo_scratch: Option<Arc<Texture>>,
    pub specular_albedo_scratch: Option<Arc<Texture>>,
    pub normal_scratch: Option<Arc<Texture>>,
    pub roughness_scratch: Option<Arc<Texture>>,
    pub specular_hit_distance_scratch: Option<Arc<Texture>>,
    pub denoise_strength_mask_scratch: Option<Arc<Texture>>,
    pub transparency_overlay_scratch: Option<Arc<Texture>>,
    pub reactive_scratch: Option<Arc<Texture>>,
    pub props: WMTFXTemporalDenoisedScalerProps,
    pub camera: CameraParams,
}

/// Frame-generation UI and camera metadata encoder record (`SetFrameGenUI`).
#[repr(C)]
pub struct FrameGenUiEncoderData {
    pub base: EncoderData,
    pub ui_texture: Option<TextureViewRef>,
    pub ui_format: u32,
    pub ui_width: u32,
    pub ui_height: u32,
    pub ui: FrameGenUi,
    pub camera: Option<CameraParams>,
}

/// CPU-side timestamp resolve deferred until command-buffer completion (`d3d12_device.hpp:56-66`).
pub struct TimestampResolve {
    pub samples: u64,
    pub start: u32,
    pub count: u32,
    pub dst: *mut c_void,
    pub aliases: Vec<(u32, u32)>,
    pub values: Option<Arc<QueryValues>>,
    pub values_base: u32,
}

/// Reason a barrier call blocks render-pass merging (`d3d12_device.hpp:81-93`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum BarrierOpacity {
    UavState = 0,
    UavBarrier = 1,
    Aliasing = 2,
    SplitEnd = 3,
    Unknown = 4,
    Simultaneous = 5,
    Common = 6,
}

impl BarrierOpacity {
    /// Total number of opacity categories (`kOpaqueKinds`).
    pub const KINDS: usize = 7;
    /// First category that blocks merging regardless of whether passes write UAVs.
    pub const ALWAYS: Self = Self::SplitEnd;
}

/// Payload of an ordered `ResourceBarrier` event on [`Submission`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierEventKind {
    Transition {
        key: *const c_void,
        before: u32,
        after: u32,
        all_subresources: bool,
        is_texture: bool,
    },
    SimultaneousTransition {
        key: *const c_void,
        before: u32,
        after: u32,
        all_subresources: bool,
        is_texture: bool,
    },
    Uav {
        key: *const c_void,
        simultaneous: bool,
    },
    Aliasing {
        before_key: *const c_void,
        after_key: *const c_void,
        after_uav: bool,
    },
    Opaque {
        opacity: BarrierOpacity,
    },
}

/// Ordered barrier event emitted by `ResourceBarrier` (`submission.barrier_events`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarrierEvent {
    pub barrier_id: u32,
    pub kind: BarrierEventKind,
    pub compute_scope: u8,
}

/// Recorded aliasing barrier with resource keys and placed-heap byte ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AliasingBarrier {
    pub call: u32,
    pub before: *const c_void,
    pub after: *const c_void,
    pub before_range: PlacedRange,
    pub after_range: PlacedRange,
}

/// Discarded subresource entry awaiting its next render-pass load or store downgrade.
#[derive(Clone, Copy)]
pub struct DiscardedSubresource {
    pub tex_ptr: *const c_void,
    pub mip: u32,
    pub slice: u32,
    pub plane: u32,
    pub all: bool,
    pub allow_uav: bool,
}

/// Closed command-list fields read by the command queue (`d3d12_device.hpp:68-95`).
pub struct Submission {
    pub entry: *mut EncoderData,
    pub encoder_count: usize,
    pub barrier_count: u32,
    pub timestamp_resolves: Vec<TimestampResolve>,
    pub timestamps: bool,
    pub custom_resolves: bool,
    pub barrier_names: Vec<(u32, *const c_void)>,
    pub barrier_opaque: Vec<(u32, BarrierOpacity)>,
    pub barrier_transitions: Vec<(u32, *const c_void, u32, u32)>,
    pub barrier_aliasing: Vec<AliasingBarrier>,
    pub barrier_events: Vec<BarrierEvent>,
    pub leading_discards: Vec<DiscardedSubresource>,
    pub had_boundary_hazard_barrier: bool,
    pub leading_hazard_before_first_pass: Option<u32>,
    pub trailing_discardable_render: *mut RenderEncoderData,
    pub trailing_discards: Vec<DiscardedSubresource>,
}

impl Submission {
    /// Creates an empty submission in the closed state (`encoder_count = 0`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entry: ptr::null_mut(),
            encoder_count: 0,
            barrier_count: 0,
            timestamp_resolves: Vec::new(),
            timestamps: false,
            custom_resolves: false,
            barrier_names: Vec::new(),
            barrier_opaque: Vec::new(),
            barrier_transitions: Vec::new(),
            barrier_aliasing: Vec::new(),
            barrier_events: Vec::new(),
            leading_discards: Vec::new(),
            had_boundary_hazard_barrier: false,
            leading_hazard_before_first_pass: None,
            trailing_discardable_render: ptr::null_mut(),
            trailing_discards: Vec::new(),
        }
    }
}

impl Default for Submission {
    fn default() -> Self {
        Self::new()
    }
}

/// Drops the concrete encoder struct headed by `encoder` in place (`CommandAllocator::Reset`).
///
/// # Safety
///
/// `encoder` must point to a live encoder node initialized with the concrete struct matching
/// `(*encoder).kind`, and must not be accessed after this call.
pub unsafe fn drop_encoder_in_place(encoder: *mut EncoderData) {
    // SAFETY: `encoder` is a valid header pointer.
    let kind = unsafe { (*encoder).kind };
    match kind {
        EncoderType::Null => {
            // SAFETY: `encoder` is a `EncoderData`.
            unsafe { ptr::drop_in_place(encoder) };
        }
        EncoderType::Clear => {
            // SAFETY: `kind == Clear` guarantees `encoder` heads a `ClearEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<ClearEncoderData>()) };
        }
        EncoderType::Render => {
            // SAFETY: `kind == Render` guarantees `encoder` heads a `RenderEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<RenderEncoderData>()) };
        }
        EncoderType::Blit => {
            // SAFETY: `kind == Blit` guarantees `encoder` heads a `BlitEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<BlitEncoderData>()) };
        }
        EncoderType::Compute => {
            // SAFETY: `kind == Compute` guarantees `encoder` heads a `ComputeEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<ComputeEncoderData>()) };
        }
        EncoderType::Resolve => {
            // SAFETY: `kind == Resolve` guarantees `encoder` heads a `ResolveEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<ResolveEncoderData>()) };
        }
        EncoderType::TemporalUpscale => {
            // SAFETY: `kind == TemporalUpscale` guarantees `encoder` heads a
            // `TemporalUpscaleEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<TemporalUpscaleEncoderData>()) };
        }
        EncoderType::TemporalDenoisedScale => {
            // SAFETY: `kind == TemporalDenoisedScale` guarantees `encoder` heads a
            // `TemporalDenoisedUpscaleEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<TemporalDenoisedUpscaleEncoderData>()) };
        }
        EncoderType::FrameGenUi => {
            // SAFETY: `kind == FrameGenUi` guarantees `encoder` heads a `FrameGenUiEncoderData`.
            unsafe { ptr::drop_in_place(encoder.cast::<FrameGenUiEncoderData>()) };
        }
    }
}
