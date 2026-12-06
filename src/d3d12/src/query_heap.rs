//! `ID3D12QueryHeap` (`d3d12_query_heap.cpp`): occlusion, timestamp, and statistics query heaps.

use core::{
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use dxmt_core::settings::{Flags, settings};
use dxmt_util::{
    com::ComObject,
    private_data::{self, HasPrivateData, PrivateData},
    sync::lock,
};
use winemetal_sys::{
    MTLCounterSampleBuffer_newTimestampBuffer, MTLDevice_newBuffer, Obj,
    wire::{MemPtr, WMT_RESOURCE_STORAGE_MODE_SHARED, WMTBufferInfo},
};

use crate::{
    abi::{
        objects::{
            D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP, D3D12_QUERY_HEAP_TYPE_OCCLUSION,
            D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS, D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1,
            D3D12_QUERY_HEAP_TYPE_SO_STATISTICS, D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            D3D12_QUERY_HEAP_TYPE_VIDEO_DECODE_STATISTICS, QueryDataPipelineStatistics,
            QueryDataSoStatistics, QueryHeapDesc,
        },
        vtbl::{ID3D12QueryHeapVtbl, IUnknownVtbl},
    },
    com::{
        self, ComRefCounted, E_INVALIDARG, E_OUTOFMEMORY, Hresult, IID_ID3D12_DEVICE_CHILD,
        IID_ID3D12_OBJECT, IID_ID3D12_PAGEABLE, IID_ID3D12_QUERY_HEAP, IID_IUNKNOWN, S_FALSE,
    },
    device::Device,
    slot,
};

/// Metal counter sample buffer capacity (`kTimestampsPerBuffer`, `d3d12_device.hpp:238`).
pub const TIMESTAMPS_PER_BUFFER: u32 = 4096;

const MULTI_POOL: usize = usize::MAX;

/// Thread-safe timestamp store shared between query heaps and in-flight command buffers.
pub struct QueryValues {
    slots: Box<[AtomicU64]>,
    first_pool: AtomicUsize,
    writers: Mutex<Vec<(usize, u64, u64)>>,
    cv: Condvar,
}

impl QueryValues {
    /// Allocates `len` zero-initialized atomic timestamp slots.
    #[must_use]
    pub fn new(len: usize) -> Arc<Self> {
        let slots = (0..len)
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Arc::new(Self {
            slots,
            first_pool: AtomicUsize::new(0),
            writers: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        })
    }

    /// Number of timestamp slots in this heap store.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.slots.len()
    }

    /// Returns whether this store has zero timestamp slots.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Stores resolved timestamp `value` at `index` with release ordering.
    pub fn store(&self, index: usize, value: u64) {
        if let Some(slot) = self.slots.get(index) {
            slot.store(value, Ordering::Release);
        }
    }

    /// Loads resolved timestamp at `index` with acquire ordering.
    #[must_use]
    pub fn load(&self, index: usize) -> u64 {
        self.slots
            .get(index)
            .map_or(0, |slot| slot.load(Ordering::Acquire))
    }

    /// Records that `pool_id` submitted ring-sampled command buffer `seq` writing this store.
    pub fn mark_submitted(&self, pool_id: usize, seq: u64) {
        let mut writers = lock(&self.writers);
        if let Some((_, sub, _)) = writers.iter_mut().find(|(pid, _, _)| *pid == pool_id) {
            *sub = (*sub).max(seq);
        } else {
            writers.push((pool_id, seq, 0));
        }
        match self
            .first_pool
            .compare_exchange(0, pool_id, Ordering::Release, Ordering::Acquire)
        {
            Ok(_) => {}
            Err(existing) if existing == pool_id || existing == MULTI_POOL => {}
            Err(_) => {
                self.first_pool.store(MULTI_POOL, Ordering::Release);
            }
        }
        drop(writers);
    }

    /// Marks `pool_id` sequence `seq` retired and wakes any waiting cross-queue resolver.
    pub fn mark_retired(&self, pool_id: usize, seq: u64) {
        {
            let mut writers = lock(&self.writers);
            if let Some((_, _, ret)) = writers.iter_mut().find(|(pid, _, _)| *pid == pool_id) {
                *ret = (*ret).max(seq);
            } else {
                writers.push((pool_id, seq, seq));
            }
        }
        self.cv.notify_all();
    }

    /// Snapshots `(pool_id, submitted_seq)` for other queues with unretired writes.
    #[must_use]
    pub fn snapshot_other_queues(&self, my_pool_id: usize) -> Vec<(usize, u64)> {
        let fp = self.first_pool.load(Ordering::Acquire);
        if fp == 0 || fp == my_pool_id {
            return Vec::new();
        }
        let writers = lock(&self.writers);
        writers
            .iter()
            .filter_map(|&(pid, sub_seq, ret_seq)| {
                (pid != my_pool_id && sub_seq > ret_seq).then_some((pid, sub_seq))
            })
            .collect()
    }

    /// Blocks until every `(pool_id, target_seq)` dependency in `deps` has retired.
    pub fn wait_retired(&self, deps: &[(usize, u64)]) {
        if deps.is_empty() {
            return;
        }
        let mut writers = lock(&self.writers);
        while !deps.iter().all(|&(pid, target)| {
            writers
                .iter()
                .any(|&(wpid, _, ret_seq)| wpid == pid && ret_seq >= target)
        }) {
            writers = self
                .cv
                .wait(writers)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(writers);
    }
}

/// `MTLD3D12QueryHeapImpl` (`d3d12_query_heap.cpp:28`, `d3d12_device.hpp:222-236`).
#[repr(C)]
pub struct QueryHeap {
    pub vtbl: &'static ID3D12QueryHeapVtbl,
    pub com: ComObject,
    pub private_data: PrivateData,
    pub device: *mut Device,
    pub results: Option<Obj>,
    pub results_gpu_address: u64,
    pub count: u32,
    pub stride: u32,
    pub counters: Vec<Obj>,
    pub aliases: Mutex<Vec<u32>>,
    pub values: Arc<QueryValues>,
}

impl ComRefCounted for QueryHeap {
    fn com(&self) -> &ComObject {
        &self.com
    }
}

impl Drop for QueryHeap {
    fn drop(&mut self) {
        if !self.device.is_null() {
            // SAFETY: `self.device` was retained with `add_ref_com` when `self` was created.
            unsafe { com::release_com(self.device) };
        }
    }
}

impl QueryHeap {
    /// Allocates a timestamp sample slot for `target` (`AllocateTimestamp`,
    ///
    /// `d3d12_query_heap.cpp:117`).
    #[must_use]
    pub fn allocate_timestamp(&self, target: u32) -> (Option<Obj>, u32) {
        let mut aliases = lock(&self.aliases);
        let t = target as usize;
        if let Some(slot) = aliases.get_mut(t) {
            *slot += 1;
            if *slot == 2 {
                crate::warn!("D3D12 QueryHeap: Timestamp slot {target} overwritten before resolve");
            }
        }
        let index = u32::try_from(aliases.len()).unwrap_or(0);
        aliases.push(target);
        drop(aliases);
        let buf_idx = (index / TIMESTAMPS_PER_BUFFER) as usize;
        let counter = self
            .counters
            .get(buf_idx)
            // SAFETY: `o` is a live `MTLCounterSampleBuffer` owned by `self.counters`.
            .and_then(|o| unsafe { Obj::retain(o.handle()) });
        (counter, index % TIMESTAMPS_PER_BUFFER)
    }
}

const PIPELINE_STATS_STRIDE: u32 = 88;
const SO_STATS_STRIDE: u32 = 16;
const U64_STRIDE: u32 = 8;
const _: [(); size_of::<QueryDataPipelineStatistics>()] = [(); PIPELINE_STATS_STRIDE as usize];
const _: [(); size_of::<QueryDataSoStatistics>()] = [(); SO_STATS_STRIDE as usize];
const _: [(); size_of::<u64>()] = [(); U64_STRIDE as usize];

/// Returns the byte stride per query element for `heap_type`, or `None` if unsupported.
#[must_use]
pub const fn query_stride(heap_type: u32) -> Option<u32> {
    match heap_type {
        D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS | D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1 => {
            Some(PIPELINE_STATS_STRIDE)
        }
        D3D12_QUERY_HEAP_TYPE_SO_STATISTICS => Some(SO_STATS_STRIDE),
        D3D12_QUERY_HEAP_TYPE_OCCLUSION
        | D3D12_QUERY_HEAP_TYPE_TIMESTAMP
        | D3D12_QUERY_HEAP_TYPE_VIDEO_DECODE_STATISTICS
        | D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP => Some(U64_STRIDE),
        _ => None,
    }
}

/// Returns whether `DXMT_D3D12_TIMESTAMP_BLITS=1` is set (`TimestampBlits`,
///
/// `d3d12_device.hpp:242`).
#[must_use]
pub fn timestamp_blits() -> bool {
    settings().enabled(Flags::TIMESTAMP_BLITS)
}

impl HasPrivateData for QueryHeap {
    unsafe fn private_data<'a>(this: *mut c_void) -> &'a PrivateData {
        // SAFETY: `this` is a live `QueryHeap`.
        &unsafe { &*this.cast::<Self>() }.private_data
    }
}

static QUERY_HEAP_VTBL: ID3D12QueryHeapVtbl = ID3D12QueryHeapVtbl {
    query_interface: slot!("queryheap.QueryInterface", (this: *mut c_void, riid: *const c_void, ppv_object: *mut *mut c_void) -> Hresult => {
        let qi = com::Qi {
            null_riid: E_INVALIDARG,
            silent: &[],
            log: &crate::LOG,
            miss: com::QiMiss::Once {
                object: &IID_ID3D12_QUERY_HEAP,
                name: "ID3D12QueryHeap::QueryInterface",
            },
        };
        let add_ref = || {
            // SAFETY: `this` is a live `QueryHeap`.
            unsafe { com::add_ref_com(this.cast::<QueryHeap>()) };
        };
        // SAFETY: the application's `riid` and `ppv_object`, null or valid; `this` is a live `QueryHeap`.
        unsafe {
            com::qi_table(
                riid,
                ppv_object,
                &[(
                    &[
                        IID_IUNKNOWN,
                        IID_ID3D12_OBJECT,
                        IID_ID3D12_DEVICE_CHILD,
                        IID_ID3D12_PAGEABLE,
                        IID_ID3D12_QUERY_HEAP,
                    ],
                    this,
                )],
                add_ref,
                &qi,
            )
        }
    }),
    add_ref: slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `QueryHeap`.
        unsafe { com::add_ref_com(this.cast::<QueryHeap>()) }
    }),
    release: slot!((this: *mut c_void) -> u32 => {
        // SAFETY: `this` is a live `QueryHeap`.
        unsafe { com::release_com(this.cast::<QueryHeap>()) }
    }),
    get_private_data: private_data::get_private_data::<QueryHeap>,
    set_private_data: private_data::set_private_data::<QueryHeap>,
    set_private_data_interface: private_data::set_private_data_interface::<QueryHeap>,
    set_name: private_data::set_name::<QueryHeap>,
    get_device: slot!((this: *mut c_void, riid: *const c_void, ppv_device: *mut *mut c_void) -> Hresult => {
        // SAFETY: `this` is a live `QueryHeap`.
        let dev = unsafe { (*this.cast::<QueryHeap>()).device }.cast::<c_void>();
        if dev.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `dev` is a live `Device` whose vtable starts with `IUnknownVtbl`.
        let unk = unsafe { com::vtbl::<IUnknownVtbl>(dev) };
        // SAFETY: `dev` is live and `riid`/`ppv_device` are forwarded from the caller.
        unsafe { (unk.query_interface)(dev, riid, ppv_device) }
    }),
};

/// Casts a non-null `ID3D12QueryHeap` pointer if its vtable matches [`QueryHeap`].
///
/// # Safety
///
/// If non-null, `raw` must point to a readable COM object pointer.
#[must_use]
pub unsafe fn cast_query_heap<'a>(raw: *mut c_void) -> Option<&'a QueryHeap> {
    // SAFETY: forwarded from caller; `QUERY_HEAP_VTBL` uniquely identifies `QueryHeap`.
    unsafe { com::cast_com::<QueryHeap, ID3D12QueryHeapVtbl>(raw, &QUERY_HEAP_VTBL) }
}

/// `ID3D12Device::CreateQueryHeap` (`d3d12_device.cpp:1443`).
///
/// # Safety
///
/// `this`, `desc`, `riid`, and `heap` are caller-supplied COM pointers.
pub unsafe fn create_query_heap(
    this: *mut c_void,
    desc: *const c_void,
    riid: *const c_void,
    heap: *mut *mut c_void,
) -> Hresult {
    crate::scope!("device.CreateQueryHeap");
    // SAFETY: `heap` is null or writable.
    unsafe { com::init_out_ptr(heap) };
    if desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `desc` is non-null and points to a caller-supplied `D3D12_QUERY_HEAP_DESC`.
    let d = unsafe { desc.cast::<QueryHeapDesc>().read_unaligned() };
    let Some(stride) = query_stride(d.r#type) else {
        return E_INVALIDARG;
    };
    if heap.is_null() {
        return S_FALSE;
    }

    let device = this.cast::<Device>();
    // SAFETY: if `device` is non-null, it points to a live `Device`.
    let mtl = unsafe { device.as_ref().and_then(|dev| dev.mtl.as_ref()) };

    let mut results = None;
    let mut results_gpu_address = 0u64;
    let mut counters = Vec::new();
    let mut aliases = Vec::new();
    let mut values_len = 0usize;

    if let Some(mtl_dev) = mtl {
        let byte_len = u64::from(d.count.max(1)) * u64::from(stride);
        let mut info = WMTBufferInfo {
            length: byte_len,
            options: WMT_RESOURCE_STORAGE_MODE_SHARED,
            memory: MemPtr::NULL,
            gpu_address: 0,
        };
        // SAFETY: `mtl_dev` is a live `MTLDevice` and `info` is a valid buffer descriptor.
        let buf_handle = unsafe { MTLDevice_newBuffer(mtl_dev.handle(), &raw mut info) };
        // SAFETY: `newBuffer` returns a +1 object handle or 0.
        let Some(buf_obj) = (unsafe { Obj::adopt(buf_handle) }) else {
            return E_OUTOFMEMORY;
        };
        let mapped = info.memory.as_ptr::<u8>();
        if !mapped.is_null()
            && let Ok(len) = usize::try_from(byte_len)
        {
            // SAFETY: `mapped` points to `len` writable bytes owned by `buf_obj`.
            unsafe { ptr::write_bytes(mapped, 0, len) };
        }
        results_gpu_address = info.gpu_address;
        results = Some(buf_obj);

        if d.r#type == D3D12_QUERY_HEAP_TYPE_TIMESTAMP {
            if timestamp_blits() {
                let mut first = 0u32;
                while first < d.count {
                    let sample_count = TIMESTAMPS_PER_BUFFER.min(d.count - first);
                    // SAFETY: `mtl_dev` is a live `MTLDevice`.
                    let csb_handle = unsafe {
                        MTLCounterSampleBuffer_newTimestampBuffer(
                            mtl_dev.handle(),
                            sample_count,
                            true,
                        )
                    };
                    // SAFETY: `newTimestampBuffer` returns a +1 handle or 0.
                    let Some(csb_obj) = (unsafe { Obj::adopt(csb_handle) }) else {
                        counters.clear();
                        break;
                    };
                    counters.push(csb_obj);
                    first += TIMESTAMPS_PER_BUFFER;
                }
            } else {
                values_len = d.count as usize;
            }
            aliases = vec![u32::MAX; d.count as usize];
        }
    }
    let values = QueryValues::new(values_len);

    if !device.is_null() {
        // SAFETY: `device` is a live `Device`.
        unsafe { com::add_ref_com(device) };
    }
    let obj = Box::into_raw(Box::new(QueryHeap {
        vtbl: &QUERY_HEAP_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device,
        results,
        results_gpu_address,
        count: d.count,
        stride,
        counters,
        aliases: Mutex::new(aliases),
        values,
    }));
    // SAFETY: `obj` is a newly allocated `QueryHeap`; `riid` and `heap` are caller-supplied.
    let hr = unsafe { (QUERY_HEAP_VTBL.query_interface)(obj.cast(), riid, heap) };
    // SAFETY: Release the initial creation reference (`query_interface` added one on `S_OK`).
    unsafe { com::release_com(obj) };
    hr
}

#[cfg(test)]
mod tests;
