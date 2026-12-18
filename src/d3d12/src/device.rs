//! `MTLD3D12Device` (`d3d12_device.{hpp,cpp}`): the D3D12 device struct and shared state.

pub mod factory;
pub mod features;
pub mod null;
pub mod residency;
pub mod temporal;
pub mod vtbl;

use core::{
    ffi::c_void,
    mem::offset_of,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
use std::sync::{Arc, Mutex, OnceLock};

use dxmt_core::{
    fence::EventListener, library::Library, presenter::framegen::TemporalScaler, resource::Texture,
};
use dxmt_util::{com::ComObject, private_data::PrivateData};
use rustc_hash::FxHashMap;
use winemetal_sys::{
    MTLDevice_newBuffer, MTLDevice_newComputePipelineState, MTLDevice_newMeshRenderPipelineState,
    MTLDevice_newRenderPipelineState, MTLDevice_sampleTimestamps, Obj, sm50::SM50_SHADER_METAL_310,
};
use winemetal_wire::{
    MemPtr, WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED, WMT_RESOURCE_STORAGE_MODE_PRIVATE,
    WMTBufferInfo, WMTComputePipelineInfo, WMTFXTemporalDenoisedScalerInfo,
    WMTFXTemporalScalerInfo, WMTMeshRenderPipelineInfo, WMTRenderPipelineInfo, WMTSize,
};

use crate::{
    abi::{agility::ID3D12Device14Vtbl, ext::D3D12DeviceExt1Vtbl},
    com::ComRefCounted,
};

/// Retains a placed `ID3D12Heap` private COM reference.
///
/// Keeps its `MTLHeap` in device residency while a placed [`DeferredPresentCopy`] source texture
/// is still deferred or in flight.
pub struct PlacedHeapHold {
    ptr: core::ptr::NonNull<crate::heap::HeapObject>,
}

// SAFETY: `HeapObject` uses atomic COM refcounting and lives on the thread-safe device.
unsafe impl Send for PlacedHeapHold {}
// SAFETY: `HeapObject` uses atomic COM refcounting and exposes immutable heap handles here.
unsafe impl Sync for PlacedHeapHold {}

impl PlacedHeapHold {
    /// Retains a private COM reference to `heap` if non-null.
    ///
    /// # Safety
    ///
    /// `heap` must be null or a valid live `HeapObject` pointer.
    #[must_use]
    pub unsafe fn retain(heap: *mut crate::heap::HeapObject) -> Option<Self> {
        let ptr = core::ptr::NonNull::new(heap)?;
        // SAFETY: caller guarantees `heap` is a live `HeapObject`.
        unsafe { crate::com::add_ref_private_com(ptr.as_ptr()) };
        Some(Self { ptr })
    }

    /// Returns the underlying `MTLHeap` handle if backed by a Metal heap.
    #[must_use]
    pub fn mtl_heap_handle(&self) -> u64 {
        // SAFETY: `self.ptr` stays live for the lifetime of `PlacedHeapHold` via private refcount.
        let heap = unsafe { self.ptr.as_ref() };
        heap.heap.as_ref().map_or(0, winemetal_sys::Obj::handle)
    }
}

impl Clone for PlacedHeapHold {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` stays live via this hold's existing private COM reference.
        unsafe { crate::com::add_ref_private_com(self.ptr.as_ptr()) };
        Self { ptr: self.ptr }
    }
}

impl Drop for PlacedHeapHold {
    fn drop(&mut self) {
        // SAFETY: each `PlacedHeapHold` owns one private COM reference from `retain` or `clone`.
        unsafe { crate::com::release_private_com(self.ptr.as_ptr()) };
    }
}

/// Pending full-texture copy into a `FLIP_DISCARD` swapchain backbuffer deferred until `Present`.
pub struct DeferredPresentCopy {
    pub queue_pool_id: usize,
    pub src_tex: Arc<Texture>,
    pub dst_tex: Arc<Texture>,
    pub src_handle: u64,
    pub dst_handle: u64,
    pub src_heap: Option<PlacedHeapHold>,
}

/// `MTLD3D12Device` (`d3d12_device.cpp:341-370`).
///
/// Primary vtable pointer (`ID3D12Device14`) sits at offset 0; the companion `IMTLD3D12DeviceExt1`
/// vtable pointer sits at [`Device::EXT_OFFSET`].
#[repr(C)]
pub struct Device {
    pub vtbl: &'static ID3D12Device14Vtbl,
    pub ext_vtbl: &'static D3D12DeviceExt1Vtbl,
    pub com: ComObject,
    pub private_data: PrivateData,
    pub adapter: *mut c_void,
    pub mtl: Option<Obj>,
    pub min_feature_level: u32,
    pub advertise_numa: bool,
    pub temporal_supported: bool,
    pub metal_version: u32,
    pub residency: residency::Residency,
    pub null: null::NullResources,
    pub library: Option<Library>,
    pub formats: FxHashMap<u32, u32>,
    pub fence_helper: Option<Obj>,
    pub default_depth_stencil_state: Option<Obj>,
    pub depth_stencil_states: dxmt_core::library::DepthStencilCache,
    pub shader_functions: crate::shader_cache::ShaderFunctionCache,
    pub binary_archive: Option<Arc<crate::shader_cache::BinaryArchiveCache>>,
    pub graphics_psos: Mutex<FxHashMap<u64, crate::pipeline::graphics::CachedGraphicsPso>>,
    pub compute_psos: Mutex<FxHashMap<u64, crate::pipeline::compute::CachedComputePso>>,
    pub events: Option<EventListener>,
    pub upscalers: Mutex<Vec<(WMTFXTemporalScalerInfo, Arc<TemporalScaler>)>>,
    pub denoised_upscalers: Mutex<Vec<(WMTFXTemporalDenoisedScalerInfo, Arc<TemporalScaler>)>>,
    pub timestamp_frequency: OnceLock<u64>,
    pub min_gpu_ts: u64,
    pub last_gpu_ts: AtomicU64,
    pub scatter_timestamps_pso: OnceLock<Option<Obj>>,
    pub dummy_timestamp_fill: OnceLock<Option<Obj>>,
}

// SAFETY: `adapter` is a thread-safe COM `IMTLDXGIAdapter` pointer owned for the lifetime of `Device`.
unsafe impl Send for Device {}
// SAFETY: all interior mutation on `Device` goes through atomics, `Mutex`, or `OnceLock`.
unsafe impl Sync for Device {}

impl ComRefCounted for Device {
    fn com(&self) -> &ComObject {
        &self.com
    }
}

macro_rules! two_step_pso {
    ($ba_opt:expr, $shard_seed:expr, $info:expr, $err_out:expr, |$arg:ident, $err:ident| $call:expr) => {{
        let _compile_gate = crate::shader_cache::archive_compile_read_lock();
        if let Some(ba) = $ba_opt
            && !ba.shard($shard_seed).is_poisoned()
        {
            let shard = ba.shard($shard_seed);
            let (lookup_arr, lookup_len) = shard.lookup_handles();
            if lookup_len > 0 {
                let mut probe_info = *$info;
                probe_info.binary_archives_for_lookup = MemPtr::from_ptr(lookup_arr.as_ptr());
                probe_info.num_binary_archives_for_lookup = u8::try_from(lookup_len).unwrap_or(0);
                probe_info.fail_on_binary_archive_miss = 1;
                probe_info.binary_archive_for_serialization = 0;

                let r_guard = shard.read_lock();
                let mut probe_err = 0_u64;
                let probe_pso = {
                    let $arg = &raw const probe_info;
                    let $err = &raw mut probe_err;
                    $call
                };
                drop(r_guard);
                // SAFETY: adopts +1 reference returned via `probe_err`, if any.
                let _ = unsafe { Obj::adopt(probe_err) };
                if probe_pso != 0 {
                    *$err_out = 0;
                    return probe_pso;
                }
            }

            let w_guard = shard.write_lock();
            let (w_lookup_arr, w_lookup_len) = shard.lookup_handles();
            if w_lookup_len > 0 {
                let mut reprobe_info = *$info;
                reprobe_info.binary_archives_for_lookup = MemPtr::from_ptr(w_lookup_arr.as_ptr());
                reprobe_info.num_binary_archives_for_lookup =
                    u8::try_from(w_lookup_len).unwrap_or(0);
                reprobe_info.fail_on_binary_archive_miss = 1;
                reprobe_info.binary_archive_for_serialization = 0;

                let mut reprobe_err = 0_u64;
                let reprobe_pso = {
                    let $arg = &raw const reprobe_info;
                    let $err = &raw mut reprobe_err;
                    $call
                };
                // SAFETY: adopts +1 reference returned via `reprobe_err`, if any.
                let _ = unsafe { Obj::adopt(reprobe_err) };
                if reprobe_pso != 0 {
                    drop(w_guard);
                    *$err_out = 0;
                    return reprobe_pso;
                }
            }
            let mut compile_info = *$info;
            compile_info.binary_archives_for_lookup = MemPtr::NULL;
            compile_info.num_binary_archives_for_lookup = 0;
            compile_info.fail_on_binary_archive_miss = 0;
            compile_info.binary_archive_for_serialization = shard.staging_handle();
            let pso = {
                let $arg = &raw const compile_info;
                let $err = &raw mut *$err_out;
                $call
            };
            if pso != 0 {
                shard.note_added_unlocked();
            }
            drop(w_guard);
            pso
        } else {
            let $arg = &raw const *$info;
            let $err = &raw mut *$err_out;
            $call
        }
    }};
}

impl Device {
    /// Byte offset of `ext_vtbl` inside `Device` (`IMTLD3D12DeviceExt` companion pointer).
    pub const EXT_OFFSET: usize = offset_of!(Self, ext_vtbl);

    /// Allocates an uninitialized device header for stub and vtable tests.
    #[must_use]
    pub fn new_dummy() -> Box<Self> {
        Box::new(Self {
            vtbl: &vtbl::DEVICE_VTBL,
            ext_vtbl: &vtbl::DEVICE_EXT_VTBL,
            com: ComObject::with_initial_ref(),
            private_data: PrivateData::default(),
            adapter: ptr::null_mut(),
            mtl: None,
            min_feature_level: crate::D3D_FEATURE_LEVEL_11_0,
            advertise_numa: false,
            temporal_supported: false,
            metal_version: SM50_SHADER_METAL_310,
            residency: residency::Residency::new(),
            null: null::NullResources::new(),
            library: None,
            formats: FxHashMap::default(),
            fence_helper: None,
            default_depth_stencil_state: None,
            depth_stencil_states: dxmt_core::library::DepthStencilCache::default(),
            shader_functions: crate::shader_cache::ShaderFunctionCache::new(),
            binary_archive: None,
            graphics_psos: Mutex::new(FxHashMap::default()),
            compute_psos: Mutex::new(FxHashMap::default()),
            events: None,
            upscalers: Mutex::new(Vec::new()),
            denoised_upscalers: Mutex::new(Vec::new()),
            timestamp_frequency: OnceLock::new(),
            min_gpu_ts: 1,
            last_gpu_ts: AtomicU64::new(1),
            scatter_timestamps_pso: OnceLock::new(),
            dummy_timestamp_fill: OnceLock::new(),
        })
    }

    /// Samples the current Metal GPU timestamp monotonically against `self.last_gpu_ts`.
    #[must_use]
    pub fn sample_gpu_ts(&self) -> u64 {
        let mut ts = self.min_gpu_ts.max(1);
        if let Some(mtl) = self.mtl.as_ref() {
            let mut cpu_ts = 0u64;
            let mut gpu_ts = 0u64;
            // SAFETY: `mtl` is a live `MTLDevice` and `cpu_ts`/`gpu_ts` are stack locals.
            unsafe { MTLDevice_sampleTimestamps(mtl.handle(), &raw mut cpu_ts, &raw mut gpu_ts) };
            ts = ts.max(gpu_ts);
        }
        let prev = self.last_gpu_ts.fetch_max(ts, Ordering::Relaxed);
        ts.max(prev)
    }

    /// Returns the compute PSO for GPU `dxmt_scatter_timestamps`, lazily compiled once per device.
    #[must_use]
    pub fn scatter_timestamps_pso(&self) -> Option<&Obj> {
        self.scatter_timestamps_pso
            .get_or_init(|| {
                let mtl = self.mtl.as_ref()?;
                let lib = self.library.as_ref()?;
                let func = lib.function(c"dxmt_scatter_timestamps")?;
                // SAFETY: `WMTComputePipelineInfo` is a POD C ABI struct of plain integers/pointers.
                let mut info: WMTComputePipelineInfo = unsafe { core::mem::zeroed() };
                info.compute_function = func.handle();
                let mut err_raw = 0u64;
                // SAFETY: `mtl` is a live `MTLDevice` and `info` references a live `MTLFunction`.
                let pso = unsafe {
                    MTLDevice_newComputePipelineState(
                        mtl.handle(),
                        &raw const info,
                        &raw mut err_raw,
                    )
                };
                // SAFETY: adopts +1 reference returned via `err_raw`, if any.
                let _err = unsafe { Obj::adopt(err_raw) };
                // SAFETY: adopts +1 reference returned by `MTLDevice_newComputePipelineState`.
                unsafe { Obj::adopt(pso) }
            })
            .as_ref()
    }

    /// Returns the 16-byte private untracked scratch buffer for dummy end-of-encoder timestamps.
    #[must_use]
    pub fn dummy_timestamp_fill(&self) -> Option<&Obj> {
        self.dummy_timestamp_fill
            .get_or_init(|| {
                let mtl = self.mtl.as_ref()?;
                let mut info = WMTBufferInfo {
                    length: 16,
                    options: WMT_RESOURCE_STORAGE_MODE_PRIVATE
                        | WMT_RESOURCE_HAZARD_TRACKING_MODE_UNTRACKED,
                    memory: MemPtr::NULL,
                    gpu_address: 0,
                };
                // SAFETY: `mtl` is a live `MTLDevice` and `info` is valid for `newBuffer`.
                let handle = unsafe { MTLDevice_newBuffer(mtl.handle(), &raw mut info) };
                // SAFETY: adopts +1 reference returned by `MTLDevice_newBuffer`.
                unsafe { Obj::adopt(handle) }
            })
            .as_ref()
    }

    /// The 256 KiB device-wide atomic lock table GPU virtual address (`d3d12_device.cpp:1981`).
    #[must_use]
    pub fn lock_table(&self) -> u64 {
        null::atomic64_locks(self)
    }

    /// Format capability bits (`dxmt_core::format::CAP_*`) for `format` (`WMTPixelFormat`).
    #[must_use]
    pub fn format_capability(&self, format: u32) -> u32 {
        self.formats.get(&format).copied().unwrap_or(0)
    }

    /// Creates a `MTLRenderPipelineState`, probing `self.binary_archive` lock-free first.
    pub fn create_render_pso(
        &self,
        metal_handle: u64,
        info: &WMTRenderPipelineInfo,
        shard_seed: u64,
        err_out: &mut u64,
    ) -> u64 {
        let ba = if info.vertex_function != 0
            && info.fragment_function != 0
            && info.rasterization_enabled != 0
            && info.logic_operation_enabled == 0
            && info.support_indirect_command_buffers == 0
            && crate::pipeline::graphics::compute_color_writes_mask(
                &info.colors,
                info.rasterization_enabled,
            ) != 0
        {
            self.binary_archive.as_ref()
        } else {
            None::<&Arc<crate::shader_cache::BinaryArchiveCache>>
        };
        two_step_pso!(ba, shard_seed, info, err_out, |arg, err| {
            // SAFETY: `metal_handle` is a live `MTLDevice`; `arg` and `err` are valid pointers.
            unsafe { MTLDevice_newRenderPipelineState(metal_handle, arg, err) }
        })
    }

    /// Creates a `MTLRenderPipelineState` without probing or mutating `self.binary_archive`.
    ///
    /// Used for runtime-synthesized merged-render-pass superset variants.
    pub fn create_render_pso_unarchived(
        &self,
        metal_handle: u64,
        info: &WMTRenderPipelineInfo,
        err_out: &mut u64,
    ) -> u64 {
        let ba = None::<&Arc<crate::shader_cache::BinaryArchiveCache>>;
        two_step_pso!(ba, 0, info, err_out, |arg, err| {
            // SAFETY: `metal_handle` is a live `MTLDevice`; `arg` and `err` are valid pointers.
            unsafe { MTLDevice_newRenderPipelineState(metal_handle, arg, err) }
        })
    }

    /// Creates a mesh `MTLRenderPipelineState`, unconditionally bypassing `self.binary_archive`.
    ///
    /// All D3D12 mesh PSOs are `airconv`-emulated GS/tessellation pipelines whose descriptors trip
    /// macOS 27 `gpuarchiver` (`expecting 'mesh' stage`), aborting serialization of the entire
    /// archive shard.
    pub fn create_mesh_pso(
        &self,
        metal_handle: u64,
        info: &WMTMeshRenderPipelineInfo,
        shard_seed: u64,
        err_out: &mut u64,
    ) -> u64 {
        let ba = None::<&Arc<crate::shader_cache::BinaryArchiveCache>>;
        two_step_pso!(ba, shard_seed, info, err_out, |arg, err| {
            // SAFETY: `metal_handle` is a live `MTLDevice`; `arg` and `err` are valid pointers.
            unsafe { MTLDevice_newMeshRenderPipelineState(metal_handle, arg, err) }
        })
    }

    /// Creates a `MTLComputePipelineState`, probing `self.binary_archive` lock-free first.
    pub fn create_compute_pso(
        &self,
        metal_handle: u64,
        info: &WMTComputePipelineInfo,
        threadgroup_size: WMTSize,
        shard_seed: u64,
        err_out: &mut u64,
    ) -> u64 {
        let ba = if info.compute_function != 0 && info.support_indirect_command_buffers == 0 {
            self.binary_archive.as_ref()
        } else {
            None::<&Arc<crate::shader_cache::BinaryArchiveCache>>
        };
        two_step_pso!(ba, shard_seed, info, err_out, |arg, err| {
            // SAFETY: `metal_handle` is a live `MTLDevice`; `arg` and `err` are valid pointers.
            unsafe {
                crate::pipeline::compute::create_compute_pipeline_state_with_hint(
                    metal_handle,
                    arg,
                    threadgroup_size,
                    err,
                )
            }
        })
    }
}
