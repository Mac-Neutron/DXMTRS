//! The shader cache: translated shaders stored per build and per executable.
//!
//! A [`Store`] is the pair of winemetal objects over one SQLite file: a writer that creates the
//! database and a reader of it. The C++ makes one per Metal version, owns it through the
//! `dxmt_shader_cache_*` functions its header `dxmt_shader_cache.hpp` declares, and frees it with
//! its own destructor. Each object is used under a mutex of its own.

mod abi;
mod instance;
mod version;

use core::{
    ffi::{c_char, c_void},
    mem::ManuallyDrop,
};
use std::{ffi::CString, sync::Mutex};

use dxmt_util::{env::cache_exe_name, sync::lock};
pub use instance::{close_all, instance, try_close_all};
pub use version::version;
use winemetal_sys::{
    CacheReader_alloc_init, CacheReader_get, CacheWriter_alloc_init, CacheWriter_set, Obj,
};

/// The translation cache of one Metal version: a writer and a reader, each there if it opened.
pub struct Store {
    // Fields drop in declaration order, and the C++ released the reader before the writer.
    reader: Mutex<Option<Obj>>,
    writer: Mutex<Option<Obj>>,
}

impl Store {
    /// The store the environment asks for.
    ///
    /// It reads `DXMT_SHADER_CACHE` (`0` turns the cache off), `DXMT_SHADER_CACHE_PATH` (an
    /// absolute folder) and `DXMT_CACHE_EXE`. `version` is the table version
    /// `ShaderCacheVersion` computes: a different one drops the table of another build when the
    /// cache opens.
    #[must_use]
    pub fn new(metal_version: u32, version: u64) -> Self {
        let cache = std::env::var("DXMT_SHADER_CACHE").ok();
        let folder = std::env::var("DXMT_SHADER_CACHE_PATH").ok();
        let file = path(
            cache.as_deref(),
            folder.as_deref(),
            &cache_exe_name(),
            metal_version,
        );
        Self::open(file.as_deref(), version)
    }

    /// Opens the database at `file`, or nothing when `None`.
    fn open(file: Option<&str>, version: u64) -> Self {
        let Some(file) = file.and_then(|file| CString::new(file).ok()) else {
            return Self {
                reader: Mutex::new(None),
                writer: Mutex::new(None),
            };
        };
        // The writer first: it creates the database and its table, and a read-only reader opened
        // on a cold cache would be null for the whole process.
        // SAFETY: `file` is a NUL-terminated path that outlives the call.
        let writer = unsafe { CacheWriter_alloc_init(file.as_ptr().cast::<c_char>(), version) };
        // SAFETY: as above.
        let reader = unsafe { CacheReader_alloc_init(file.as_ptr().cast::<c_char>(), version) };
        // SAFETY: an `alloc_init` handle is null or carries the one reference given here.
        let writer = unsafe { Obj::adopt(writer) };
        // SAFETY: as above.
        let reader = unsafe { Obj::adopt(reader) };
        Self {
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
        }
    }

    /// Whether the cache can be read.
    #[must_use]
    pub fn has_reader(&self) -> bool {
        lock(&self.reader).is_some()
    }

    /// Whether the cache can be written.
    #[must_use]
    pub fn has_writer(&self) -> bool {
        lock(&self.writer).is_some()
    }

    /// The data stored under `key`, if the cache can be read and holds it.
    #[must_use]
    pub fn read(&self, key: &[u8]) -> Option<Obj> {
        let guard = lock(&self.reader);
        let reader = guard.as_ref()?;
        // SAFETY: `reader` is a live reader handle, `key` is readable for its length.
        let data = unsafe {
            CacheReader_get(
                reader.handle(),
                key.as_ptr().cast::<c_void>(),
                key.len() as u64,
            )
        };
        drop(guard);
        // SAFETY: a `get` handle is null or carries the one reference given here.
        unsafe { Obj::adopt(data) }
    }

    /// Stores `data` under `key`, if the cache can be written.
    pub fn write(&self, key: &[u8], data: &Obj) {
        let guard = lock(&self.writer);
        let Some(writer) = guard.as_ref() else {
            return;
        };
        // SAFETY: `writer` is a live writer handle, `key` is readable for its length, `data` is live.
        unsafe {
            CacheWriter_set(
                writer.handle(),
                key.as_ptr().cast::<c_void>(),
                key.len() as u64,
                data.handle(),
            );
        }
        drop(guard);
    }

    /// Releases the reader and writer (reader first, then writer, as the C++ destructor did).
    ///
    /// Later [`Self::read`] and [`Self::write`] calls see the cache as closed even when an
    /// `Arc<Store>` outlives [`close_all`].
    pub fn close(&self) {
        let reader = lock(&self.reader).take();
        drop(reader);
        let writer = lock(&self.writer).take();
        drop(writer);
    }

    /// Non-blocking variant of [`Self::close`] for `DLL_PROCESS_DETACH`.
    ///
    /// Skips any lock already held (for example by a terminated worker thread under `ExitProcess`),
    /// avoiding loader-lock deadlocks.
    pub fn try_close(&self) {
        if let Ok(mut guard) = self.reader.try_lock() {
            let reader = guard.take();
            drop(guard);
            drop(reader);
        }
        if let Ok(mut guard) = self.writer.try_lock() {
            let writer = guard.take();
            drop(guard);
            drop(writer);
        }
    }
}

/// The cache file's name for the environment's three values, or `None` when `cache` is `0`.
///
/// `cache` is `DXMT_SHADER_CACHE`, `folder` is `DXMT_SHADER_CACHE_PATH` and `cache_exe` is the
/// executable's cache name; unset and empty values are the same. The text is the C++'s: built
/// with `/` and not with `Path::join`, which would put a `\` in a path on Windows and so name
/// another file than the Mac's.
#[must_use]
pub fn path(
    cache: Option<&str>,
    folder: Option<&str>,
    cache_exe: &str,
    metal_version: u32,
) -> Option<String> {
    if cache == Some("0") {
        return None;
    }
    let mut folder = match folder {
        Some(folder) if folder.starts_with('/') => folder.to_owned(),
        _ => format!("dxmt/{cache_exe}/"),
    };
    if !folder.ends_with('/') {
        folder.push('/');
    }
    Some(format!("{folder}shaders_{metal_version}.db"))
}

/// Persistent `MTLBinaryArchive` path for `metal_version`, translator `version`, and `os_version`.
///
/// Returns `None` when `DXMT_SHADER_CACHE == "0"` or `DXMT_BINARY_ARCHIVE == "0"`.
#[must_use]
pub fn binary_archive_path(
    metal_version: u32,
    version: u64,
    os_version: (u64, u64, u64),
) -> Option<String> {
    if std::env::var("DXMT_SHADER_CACHE").ok().as_deref() == Some("0")
        || std::env::var("DXMT_BINARY_ARCHIVE").ok().as_deref() == Some("0")
    {
        return None;
    }
    let env_folder = std::env::var("DXMT_SHADER_CACHE_PATH").ok();
    let cache_exe = cache_exe_name();
    let mut folder = match env_folder.as_deref() {
        Some(folder) if folder.starts_with('/') => folder.to_owned(),
        _ => format!("dxmt/{cache_exe}/"),
    };
    while folder.len() > 1 && folder.ends_with('/') {
        folder.pop();
    }
    #[cfg(windows)]
    let fs_folder = if folder.starts_with('/') {
        format!("Z:{folder}")
    } else {
        folder.clone()
    };
    #[cfg(not(windows))]
    let fs_folder = folder.clone();
    let _ = std::fs::create_dir_all(&fs_folder);
    let (major, minor, patch) = os_version;
    let sep = if folder == "/" { "" } else { "/" };
    Some(format!(
        "{folder}{sep}pipelines_{metal_version}_{version:016x}_{major}_{minor}_{patch}.bin"
    ))
}

crate::seam_export! {
    /// A store for `metal_version`, writer opened first, then reader.
    ///
    /// [`dxmt_shader_cache_destroy`] frees it.
    fn dxmt_shader_cache_create(metal_version: u32, version: u64) -> *mut c_void {
        Box::into_raw(Box::new(Store::new(metal_version, version))).cast::<c_void>()
    }
}

crate::seam_export! {
    /// Releases the reader, then the writer, and frees the store.
    ///
    /// # Safety
    ///
    /// `store` is a store [`dxmt_shader_cache_create`] returned and nothing has destroyed.
    unsafe fn dxmt_shader_cache_destroy(store: *mut c_void) {
        // SAFETY: the caller's promise: a live box, given back here.
        drop(unsafe { Box::from_raw(store.cast::<Store>()) });
    }
}

crate::seam_export! {
    /// Whether the cache can be read.
    ///
    /// # Safety
    ///
    /// `store` is a live store from [`dxmt_shader_cache_create`].
    unsafe fn dxmt_shader_cache_has_reader(store: *mut c_void) -> bool {
        // SAFETY: the caller's promise.
        unsafe { &*store.cast::<Store>() }.has_reader()
    }
}

crate::seam_export! {
    /// Whether the cache can be written.
    ///
    /// # Safety
    ///
    /// `store` is a live store from [`dxmt_shader_cache_create`].
    unsafe fn dxmt_shader_cache_has_writer(store: *mut c_void) -> bool {
        // SAFETY: the caller's promise.
        unsafe { &*store.cast::<Store>() }.has_writer()
    }
}

crate::seam_export! {
    /// The data stored under the `len` bytes at `key` as a handle with its own reference, or 0.
    ///
    /// # Safety
    ///
    /// `store` is a live store from [`dxmt_shader_cache_create`]; `key` is readable for `len`
    /// bytes.
    unsafe fn dxmt_shader_cache_read(store: *mut c_void, key: *const c_void, len: u64) -> u64 {
        let Ok(len) = usize::try_from(len) else {
            return 0;
        };
        // SAFETY: the caller's promise.
        let store = unsafe { &*store.cast::<Store>() };
        // SAFETY: the caller's promise.
        let key = unsafe { core::slice::from_raw_parts(key.cast::<u8>(), len) };
        // The reference goes to the caller, so the `Obj` must not release it.
        store
            .read(key)
            .map_or(0, |data| ManuallyDrop::new(data).handle())
    }
}

crate::seam_export! {
    /// Stores `data` under the `len` bytes at `key`; the caller keeps its reference to `data`.
    ///
    /// # Safety
    ///
    /// `store` is a live store from [`dxmt_shader_cache_create`]; `key` is readable for `len`
    /// bytes; `data` is a live object's handle.
    unsafe fn dxmt_shader_cache_write(store: *mut c_void, key: *const c_void, len: u64, data: u64) {
        let Ok(len) = usize::try_from(len) else {
            return;
        };
        // SAFETY: the caller's promise.
        let store = unsafe { &*store.cast::<Store>() };
        // SAFETY: the caller's promise.
        let key = unsafe { core::slice::from_raw_parts(key.cast::<u8>(), len) };
        // SAFETY: the caller's promise; the caller's reference is not ours, so it is never dropped.
        let data = ManuallyDrop::new(unsafe { Obj::adopt(data) });
        if let Some(data) = data.as_ref() {
            store.write(key, data);
        }
    }
}

#[cfg(test)]
mod tests;
