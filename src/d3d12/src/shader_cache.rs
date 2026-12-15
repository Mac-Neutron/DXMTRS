//! D3D12 shader translation cache (`d3d12_shader_cache.{hpp,cpp}`): `CachedShader`,
//!
//! `HashCompileArgs`, `CompileFunction`, and `LogShaderCacheCounters`.

use core::{
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
use std::{
    ffi::CString,
    sync::{
        Arc, LazyLock, Mutex, Once, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
    },
};

use airconv_ir::container::Container;
use dxmt_core::{library, shader::Entry, shader_cache::Store};
use dxmt_util::{sha1::Sha1, sync::lock};
use rustc_hash::FxHashMap;
use winemetal_sys::{
    DispatchData_alloc_init, DispatchData_copyBytes, MTLBinaryArchive_serialize,
    MTLDevice_newBinaryArchive, Obj, WMTGetOSVersion,
    sm50::{
        AIRCONV_VERSION, MtlShaderReflection, SM50_SHADER_COMMON, SM50_SHADER_IA_INPUT_LAYOUT,
        SM50_SHADER_PSO_GEOMETRY_SHADER, SM50_SHADER_PSO_PIXEL_SHADER, SM50_SHADER_PSO_TESSELLATOR,
        SM50_SHADER_PSO_VERTEX_SHADER, SM50_SHADER_ROOT_SIGNATURE, SM50_SHADER_ROOT_SIGNATURE2,
        Sm50IaInputElement, Sm50ShaderCommonData, Sm50ShaderCompilationArgumentData,
        Sm50ShaderIaInputLayoutData, Sm50ShaderPsoGeometryShaderData, Sm50ShaderPsoPixelShaderData,
        Sm50ShaderPsoTessellatorData, Sm50ShaderPsoVertexShaderData, Sm50ShaderRootSignatureData,
    },
};

use crate::{
    com::{E_FAIL, Hresult, S_OK},
    shader::Sm50Shader,
};

static FUNCTION_HITS: AtomicU64 = AtomicU64::new(0);
static FUNCTION_MISSES: AtomicU64 = AtomicU64::new(0);
static REFLECTION_HITS: AtomicU64 = AtomicU64::new(0);
static REFLECTION_MISSES: AtomicU64 = AtomicU64::new(0);
static FUNCTION_LOOKUPS: AtomicU64 = AtomicU64::new(0);

/// 20-byte SHA-1 digest used for shader and root-signature cache keys (`dxmt::sha1_digest`).
pub type Sha1Digest = [u8; 20];

/// Stage compilation mode (`FunctionKind`, `d3d12_shader_cache.hpp:55`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FunctionKind {
    Shader,
    GeometryVertex,
    GeometryMesh,
    TessellationHull,
    TessellationDomain,
}

static REFLECTION_MEM_CACHE: LazyLock<Mutex<FxHashMap<Sha1Digest, MtlShaderReflection>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

const fn cache_version() -> u64 {
    let key = if env!("DXMT_TRANSLATOR_KEY").is_empty() {
        env!("DXMT_VERSION")
    } else {
        env!("DXMT_TRANSLATOR_KEY")
    };
    dxmt_core::shader_cache::version(key, AIRCONV_VERSION)
}

fn store(metal_version: u32) -> Arc<Store> {
    dxmt_core::shader_cache::instance(metal_version, cache_version())
}

fn count_function_lookup() {
    let n = FUNCTION_LOOKUPS
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    if n.is_multiple_of(1000) {
        log_counters();
    }
}

/// Computes the 20-byte SHA-1 digest of `bytes`.
#[must_use]
pub fn sha1(bytes: &[u8]) -> Sha1Digest {
    Sha1::compute(bytes).0
}

/// Computes the 40-byte reflection cache key (`d3d12_shader_cache.cpp:97`).
#[must_use]
pub fn reflection_key(digest: &Sha1Digest) -> [u8; 40] {
    static TAG: LazyLock<Sha1Digest> = LazyLock::new(|| sha1(b"d3d12-reflection 8"));
    let mut key = [0_u8; 40];
    key[..20].copy_from_slice(digest);
    key[20..].copy_from_slice(&*TAG);
    key
}

/// Encodes [`MtlShaderReflection`] to its 72-byte cache record.
#[must_use]
pub const fn encode_reflection(refl: &MtlShaderReflection) -> [u8; 72] {
    const _: () = assert!(size_of::<MtlShaderReflection>() == 72);
    let mut out = [0_u8; 72];
    // SAFETY: `MtlShaderReflection` is a 72-byte `#[repr(C)]` struct of plain integer fields.
    let bytes = unsafe { core::slice::from_raw_parts(ptr::from_ref(refl).cast::<u8>(), 72) };
    out.copy_from_slice(bytes);
    out
}

/// Decodes a 72-byte cache record into [`MtlShaderReflection`].
#[must_use]
pub const fn decode_reflection(bytes: &[u8]) -> Option<MtlShaderReflection> {
    if bytes.len() != size_of::<MtlShaderReflection>() {
        return None;
    }
    // SAFETY: `bytes` has exact length `size_of::<MtlShaderReflection>()` and `MtlShaderReflection` is all integers.
    Some(unsafe {
        bytes
            .as_ptr()
            .cast::<MtlShaderReflection>()
            .read_unaligned()
    })
}

/// One shader stage's bytecode, digest, reflection, and lazily-parsed `SM50Shader`
///
/// (`CachedShader`, `d3d12_shader_cache.hpp:31-50`).
pub struct CachedShader {
    pub bytecode: Vec<u8>,
    pub digest: Sha1Digest,
    pub shader: Option<Sm50Shader>,
    pub reflected: bool,
    pub reflection: MtlShaderReflection,
}

impl CachedShader {
    /// Checks the container and computes its SHA-1 digest (`Initialize`,
    ///
    /// `d3d12_shader_cache.cpp:63-71`).
    ///
    /// # Errors
    ///
    /// Returns `E_FAIL` when `bytecode` is not a valid DXBC/DXIL container.
    pub fn new(bytecode: &[u8]) -> Result<Arc<Self>, Hresult> {
        let declared = Container::declared_size(bytecode)
            .filter(|&n| n <= bytecode.len())
            .ok_or(E_FAIL)?;
        if Container::parse(&bytecode[..declared]).is_err() {
            return Err(E_FAIL);
        }
        let digest = sha1(bytecode);
        // SAFETY: `MtlShaderReflection` is a `#[repr(C)]` struct of integer fields.
        let reflection: MtlShaderReflection = unsafe { zeroed() };
        Ok(Arc::new(Self {
            bytecode: bytecode.to_vec(),
            digest,
            shader: None,
            reflected: false,
            reflection,
        }))
    }

    /// The SHA-1 digest of the shader bytecode.
    #[must_use]
    pub const fn digest(&self) -> &Sha1Digest {
        &self.digest
    }

    /// Reads (or computes and caches) the shader's [`MtlShaderReflection`] (`Reflection`,
    ///
    /// `d3d12_shader_cache.cpp:95-119`).
    pub fn reflection(&mut self, metal_version: u32, out: &mut MtlShaderReflection) -> Hresult {
        if !self.reflected {
            let mem_hit = lock(&REFLECTION_MEM_CACHE).get(&self.digest).copied();
            if let Some(mem_refl) = mem_hit {
                self.reflection = mem_refl;
                self.reflected = true;
                REFLECTION_HITS.fetch_add(1, Ordering::Relaxed);
                *out = self.reflection;
                return S_OK;
            }
            let cache = store(metal_version);
            let enabled = cache.has_reader();
            let key = reflection_key(&self.digest);
            let cached = if let Some(data) = cache.read(&key) {
                let want = size_of::<MtlShaderReflection>() as u64;
                // SAFETY: `self.reflection` is a 72-byte buffer and `data` is a live `DispatchData` handle.
                let copied = unsafe {
                    DispatchData_copyBytes(
                        data.handle(),
                        ptr::from_mut(&mut self.reflection).cast::<c_void>(),
                        want,
                    )
                };
                copied == want
            } else {
                false
            };
            if cached {
                self.reflected = true;
                REFLECTION_HITS.fetch_add(1, Ordering::Relaxed);
            } else {
                if enabled {
                    REFLECTION_MISSES.fetch_add(1, Ordering::Relaxed);
                }
                if let Err(hr) = self.parse() {
                    return hr;
                }
                if cache.has_writer() {
                    // SAFETY: `self.reflection` is a 72-byte `#[repr(C)]` struct valid for the call duration.
                    let raw_bytes = unsafe {
                        DispatchData_alloc_init(
                            ptr::from_ref(&self.reflection).addr() as u64,
                            size_of::<MtlShaderReflection>() as u64,
                        )
                    };
                    // SAFETY: `DispatchData_alloc_init` returns a +1 retained `DispatchData` handle.
                    if let Some(bytes) = unsafe { Obj::adopt(raw_bytes) } {
                        cache.write(&key, &bytes);
                    }
                }
            }
            lock(&REFLECTION_MEM_CACHE).insert(self.digest, self.reflection);
        }
        *out = self.reflection;
        S_OK
    }

    /// Lazily parses the `sm50_shader_t` handle (`Parse`, `d3d12_shader_cache.cpp:80-92`).
    ///
    /// # Errors
    ///
    /// Returns `E_FAIL` when `SM50Initialize` fails.
    pub fn parse(&mut self) -> Result<u64, Hresult> {
        if let Some(ref s) = self.shader {
            return Ok(s.0);
        }
        match dxmt_core::shader::initialize(&self.bytecode, &mut self.reflection) {
            Ok(shader) => {
                let handle = shader.0;
                self.shader = Some(shader);
                self.reflected = true;
                Ok(handle)
            }
            Err(error) => {
                crate::err!("Failed to initialize shader: {}", error.message());
                Err(E_FAIL)
            }
        }
    }
}

/// Hashes an `SM50_SHADER_COMPILATION_ARGUMENT_DATA` chain (`HashCompileArgs`,
///
/// `d3d12_shader_cache.cpp:121-171`).
///
/// # Safety
///
/// `args` must be null or a valid null-terminated `SM50_SHADER_COMPILATION_ARGUMENT_DATA` linked
/// list whose inner array pointers are valid for their declared counts.
#[must_use]
pub unsafe fn hash_compile_args(
    args: *const Sm50ShaderCompilationArgumentData,
) -> Option<Sha1Digest> {
    let mut h = Sha1::new();
    let mut cur = args;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the caller-supplied linked list.
        let node = unsafe { &*cur };
        h.update(&node.r#type.to_le_bytes());
        match node.r#type {
            SM50_SHADER_COMMON => {
                // SAFETY: `node.type` identifies a `Sm50ShaderCommonData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderCommonData>() };
                h.update(&d.flags.to_le_bytes());
                h.update(&d.metal_version.to_le_bytes());
            }
            SM50_SHADER_ROOT_SIGNATURE | SM50_SHADER_ROOT_SIGNATURE2 => {
                // SAFETY: `node.type` identifies a `Sm50ShaderRootSignatureData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderRootSignatureData>() };
                let length = d.bytecode_length as u64;
                h.update(&length.to_le_bytes());
                if d.bytecode_length > 0 && !d.bytecode.is_null() {
                    // SAFETY: `d.bytecode` holds `d.bytecode_length` readable bytes.
                    let bytes = unsafe {
                        core::slice::from_raw_parts(d.bytecode.cast::<u8>(), d.bytecode_length)
                    };
                    h.update(bytes);
                }
            }
            SM50_SHADER_IA_INPUT_LAYOUT => {
                // SAFETY: `node.type` identifies a `Sm50ShaderIaInputLayoutData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderIaInputLayoutData>() };
                h.update(&d.index_buffer_format.to_le_bytes());
                h.update(&d.slot_mask.to_le_bytes());
                h.update(&d.num_elements.to_le_bytes());
                let count = usize::try_from(d.num_elements).unwrap_or(0);
                if count > 0 && !d.elements.is_null() {
                    // SAFETY: `d.elements` holds `count` `Sm50IaInputElement` entries.
                    let elems: &[Sm50IaInputElement] =
                        unsafe { core::slice::from_raw_parts(d.elements, count) };
                    for e in elems {
                        let step_function = e.step_function();
                        let step_rate = e.step_rate();
                        h.update(&e.reg.to_le_bytes());
                        h.update(&e.slot.to_le_bytes());
                        h.update(&e.aligned_byte_offset.to_le_bytes());
                        h.update(&e.format.to_le_bytes());
                        h.update(&step_function.to_le_bytes());
                        h.update(&step_rate.to_le_bytes());
                    }
                }
            }
            SM50_SHADER_PSO_PIXEL_SHADER => {
                // SAFETY: `node.type` identifies a `Sm50ShaderPsoPixelShaderData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderPsoPixelShaderData>() };
                h.update(&d.sample_mask.to_le_bytes());
                h.update(&[d.dual_source_blending]);
                h.update(&[d.disable_depth_output]);
                h.update(&d.unorm_output_reg_mask.to_le_bytes());
                for fmt in d.pixel_formats {
                    h.update(&fmt.to_le_bytes());
                }
            }
            SM50_SHADER_PSO_GEOMETRY_SHADER => {
                // SAFETY: `node.type` identifies a `Sm50ShaderPsoGeometryShaderData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderPsoGeometryShaderData>() };
                h.update(&[d.strip_topology]);
            }
            SM50_SHADER_PSO_TESSELLATOR => {
                // SAFETY: `node.type` identifies a `Sm50ShaderPsoTessellatorData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderPsoTessellatorData>() };
                h.update(&d.max_potential_tess_factor.to_le_bytes());
            }
            SM50_SHADER_PSO_VERTEX_SHADER => {
                // SAFETY: `node.type` identifies a `Sm50ShaderPsoVertexShaderData` node.
                let d = unsafe { &*cur.cast::<Sm50ShaderPsoVertexShaderData>() };
                for word in d.live_output_scalars {
                    h.update(&word.to_le_bytes());
                }
            }
            _ => return None,
        }
        cur = node.next.cast::<Sm50ShaderCompilationArgumentData>();
    }
    Some(h.finalize().0)
}

fn function_key_inner(
    first: &Sha1Digest,
    second: Option<&Sha1Digest>,
    name: &str,
    variant: &Sha1Digest,
    bounds: &str,
    kind_tag: Option<&[u8]>,
) -> [u8; 40] {
    static TAG: LazyLock<Sha1Digest> = LazyLock::new(|| sha1(b"d3d12-function 4"));

    let mut shaders = Sha1::new();
    shaders.update(first);
    if let Some(sec) = second {
        shaders.update(sec);
    }
    let shaders_digest = shaders.finalize().0;

    let mut ver = Sha1::new();
    ver.update(&*TAG);
    if let Some(tag) = kind_tag {
        ver.update(tag);
    }
    ver.update(name.as_bytes());
    ver.update(variant);
    if !bounds.is_empty() {
        ver.update(bounds.as_bytes());
    }
    let ver_digest = ver.finalize().0;

    let mut key = [0_u8; 40];
    key[..20].copy_from_slice(&shaders_digest);
    key[20..].copy_from_slice(&ver_digest);
    key
}

/// Computes the 40-byte function cache key (`d3d12_shader_cache.cpp:180-190`).
#[must_use]
pub fn function_key_from_digests(
    first: &Sha1Digest,
    second: Option<&Sha1Digest>,
    name: &str,
    variant: &Sha1Digest,
    bounds: &str,
) -> [u8; 40] {
    function_key_inner(first, second, name, variant, bounds, None)
}

/// Computes the 40-byte function cache key scoped by [`FunctionKind`].
///
/// `Shader`, `GeometryVertex`, and `GeometryMesh` keep the legacy key encoding unchanged, while
/// `TessellationHull` and `TessellationDomain` include stage tags so both stay distinct.
#[must_use]
pub fn function_key_for_kind(
    kind: FunctionKind,
    first: &Sha1Digest,
    second: Option<&Sha1Digest>,
    name: &str,
    variant: &Sha1Digest,
    bounds: &str,
) -> [u8; 40] {
    let kind_tag = match kind {
        FunctionKind::Shader | FunctionKind::GeometryVertex | FunctionKind::GeometryMesh => None,
        FunctionKind::TessellationHull => Some(b"ts-hull".as_slice()),
        FunctionKind::TessellationDomain => Some(b"ts-domain".as_slice()),
    };
    function_key_inner(first, second, name, variant, bounds, kind_tag)
}

fn probe_on() -> bool {
    static PROBE: LazyLock<bool> =
        LazyLock::new(|| !std::env::var("DXMT_PROBE").unwrap_or_default().is_empty());
    *PROBE
}

fn bounds_env() -> &'static str {
    static BOUNDS: LazyLock<String> = LazyLock::new(|| {
        let mut s = std::env::var("DXMT_DXIL_BOUNDS").unwrap_or_default();
        if std::env::var("DXMT_AIRCONV_WAVE3").as_deref() == Ok("0") {
            s.push_str(";w3=0");
        }
        s
    });
    &BOUNDS
}

/// Per-device cache of compiled Metal functions.
///
/// A PSO names functions by shader digest, entry point and compile arguments, not by PSO. Games
/// create many PSOs from the same handful of shaders; the disk cache still has to build a Metal
/// library and function object for each use unless those objects are shared here.
#[derive(Default)]
pub struct ShaderFunctionCache {
    functions: Mutex<FxHashMap<[u8; 40], Obj>>,
}

impl ShaderFunctionCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the cached function for `key`, with a reference of its own.
    #[must_use]
    pub fn get(&self, key: &[u8; 40]) -> Option<Obj> {
        let handle = {
            let functions = lock(&self.functions);
            functions.get(key)?.handle()
        };
        // SAFETY: the handle belongs to a live cached object; the returned `Obj` owns its reference.
        unsafe { Obj::retain(handle) }
    }

    /// Drops every cached function, before the Metal device they belong to.
    pub fn clear(&self) {
        lock(&self.functions).clear();
    }

    /// Caches `function` under `key`, keeping a reference of its own.
    pub fn insert(&self, key: [u8; 40], function: &Obj) {
        // SAFETY: `function` is live; the cache owns the reference it takes.
        let Some(cached) = (unsafe { Obj::retain(function.handle()) }) else {
            return;
        };
        let evicted: Vec<Obj> = {
            let mut map = lock(&self.functions);
            let evicted = if map.len() >= 2048 && !map.contains_key(&key) {
                map.drain().map(|(_, v)| v).collect()
            } else {
                Vec::new()
            };
            map.insert(key, cached);
            evicted
        };
        drop(evicted);
    }
}

/// The entry point and Metal target a shader function is compiled under.
pub struct CompileTarget<'a> {
    /// Metal entry-point name.
    pub name: &'a str,
    /// Shader stage, for error messages.
    pub stage: &'a str,
    /// `SM50_SHADER_METAL_*` target version (`Device::metal_version`).
    pub metal_version: u32,
}

/// Environment overrides for [`compile_function_with_env`].
pub struct CompileEnv<'a> {
    pub name: &'a str,
    pub stage: &'a str,
    pub metal_version: u32,
    pub probe: bool,
    pub bounds: &'a str,
}

/// Internal entry point for [`compile_function`] taking explicit [`CompileEnv`] flags.
///
/// # Errors
///
/// Returns an `Hresult` error (`E_NOTIMPL` on `"DXIL:"`, else `E_FAIL`) if translation or Metal
/// compilation fails.
///
/// # Safety
///
/// `args` must be null or a valid `SM50_SHADER_COMPILATION_ARGUMENT_DATA` linked list.
pub unsafe fn compile_function_with_env(
    device: &Obj,
    cache: Option<&ShaderFunctionCache>,
    kind: FunctionKind,
    first: &mut CachedShader,
    second: Option<&mut CachedShader>,
    args: *mut Sm50ShaderCompilationArgumentData,
    env: &CompileEnv<'_>,
) -> Result<Obj, Hresult> {
    let CompileEnv {
        name,
        stage,
        metal_version,
        probe,
        bounds,
    } = *env;
    let c_name = CString::new(name).map_err(|_| E_FAIL)?;
    let key = if probe {
        None
    } else {
        // SAFETY: caller guarantees `args` is null or a valid argument chain.
        unsafe { hash_compile_args(args) }.map(|variant| {
            let sec_digest = second.as_deref().map(CachedShader::digest);
            function_key_for_kind(kind, first.digest(), sec_digest, name, &variant, bounds)
        })
    };

    if let Some(ref key) = key {
        if let Some(function) = cache.and_then(|cache| cache.get(key)) {
            FUNCTION_HITS.fetch_add(1, Ordering::Relaxed);
            count_function_lookup();
            return Ok(function);
        }
        let disk = store(metal_version);
        let enabled = disk.has_reader();
        if let Some(data) = disk.read(key) {
            static REJECTED_ONCE: Once = Once::new();
            if let Ok(func) = dxmt_core::shader::load_function(device, &data, &c_name) {
                FUNCTION_HITS.fetch_add(1, Ordering::Relaxed);
                count_function_lookup();
                if let Some(cache) = cache {
                    cache.insert(*key, &func);
                }
                return Ok(func);
            }
            REJECTED_ONCE.call_once(|| {
                crate::warn!("d3d12 shader cache: rejected a cached function, recompiling");
            });
        }
        if enabled {
            FUNCTION_MISSES.fetch_add(1, Ordering::Relaxed);
            count_function_lookup();
        }
    }

    let s0 = first.parse()?;
    let s1 = match second {
        Some(sec) => sec.parse()?,
        None => 0,
    };

    let entry = match kind {
        FunctionKind::Shader => Entry::Shader,
        FunctionKind::GeometryVertex => Entry::GeometryVertex,
        FunctionKind::GeometryMesh => Entry::Geometry,
        FunctionKind::TessellationHull => Entry::TessellationHull,
        FunctionKind::TessellationDomain => Entry::TessellationDomain,
    };
    // SAFETY: `s0` and `s1` are live shader handles (`s1` is unused for one shader); the caller
    // guarantees `args`.
    let bitcode = unsafe { dxmt_core::shader::compile(&entry, s0, s1, args, &c_name) }
        .map_err(|error| crate::shader::shader_compile_failed(stage, &error))?;
    let data = dxmt_core::shader::compiled_data(&bitcode).ok_or(E_FAIL)?;
    let func = dxmt_core::shader::load_function(device, &data, &c_name).map_err(|_| E_FAIL)?;

    if let Some(ref key) = key {
        let disk = store(metal_version);
        if disk.has_writer() {
            disk.write(key, &data);
        }
        if let Some(cache) = cache {
            cache.insert(*key, &func);
        }
    }

    Ok(func)
}

/// Translates or fetches a cached Metal function (`CompileFunction`,
///
/// `d3d12_shader_cache.cpp:173-245`).
///
/// # Errors
///
/// Returns an `Hresult` error (`E_NOTIMPL` on `"DXIL:"`, else `E_FAIL`) if translation or Metal
/// compilation fails.
///
/// # Safety
///
/// `args` must be null or a valid `SM50_SHADER_COMPILATION_ARGUMENT_DATA` linked list.
pub unsafe fn compile_function(
    device: &Obj,
    cache: &ShaderFunctionCache,
    kind: FunctionKind,
    first: &mut CachedShader,
    second: Option<&mut CachedShader>,
    args: *mut Sm50ShaderCompilationArgumentData,
    target: &CompileTarget<'_>,
) -> Result<Obj, Hresult> {
    // SAFETY: caller guarantees `args` is null or a valid compilation argument chain.
    unsafe {
        compile_function_with_env(
            device,
            Some(cache),
            kind,
            first,
            second,
            args,
            &CompileEnv {
                name: target.name,
                stage: target.stage,
                metal_version: target.metal_version,
                probe: probe_on(),
                bounds: bounds_env(),
            },
        )
    }
}

/// Lazy shader function reference backed by disk cache or an in-memory retained handle.
pub enum RecipeFunction {
    Disk {
        key: [u8; 40],
        metal_version: u32,
        entry: CString,
    },
    Retained(Obj),
}

impl RecipeFunction {
    /// Resolves this function reference to a retained Metal function handle.
    #[must_use]
    pub fn resolve(&self, device: &Obj) -> Option<Obj> {
        match self {
            Self::Disk {
                key,
                metal_version,
                entry,
            } => {
                let data = store(*metal_version).read(key)?;
                dxmt_core::shader::load_function(device, &data, entry).ok()
            }
            Self::Retained(obj) => {
                // SAFETY: `obj` is a live Metal function retained by `Self::Retained`.
                unsafe { Obj::retain(obj.handle()) }
            }
        }
    }
}

/// Translates or fetches a Metal function along with a lazy [`RecipeFunction`] reference.
///
/// # Errors
///
/// Returns an `Hresult` error (`E_NOTIMPL` on `"DXIL:"`, else `E_FAIL`) if translation or Metal
/// compilation fails.
///
/// # Safety
///
/// `args` must be null or a valid `SM50_SHADER_COMPILATION_ARGUMENT_DATA` linked list.
pub unsafe fn compile_recipe_function(
    device: &Obj,
    cache: &ShaderFunctionCache,
    kind: FunctionKind,
    first: &mut CachedShader,
    second: Option<&mut CachedShader>,
    args: *mut Sm50ShaderCompilationArgumentData,
    target: &CompileTarget<'_>,
) -> Result<(Obj, RecipeFunction), Hresult> {
    let first_digest = *first.digest();
    let sec_digest = second.as_deref().map(CachedShader::digest).copied();
    // SAFETY: caller guarantees `args` is null or a valid compilation argument chain.
    let func = unsafe { compile_function(device, cache, kind, first, second, args, target) }?;
    if !probe_on() {
        // SAFETY: caller guarantees `args` is null or a valid compilation argument chain.
        let variant = unsafe { hash_compile_args(args) };
        if let Some(variant) = variant {
            let key = function_key_for_kind(
                kind,
                &first_digest,
                sec_digest.as_ref(),
                target.name,
                &variant,
                bounds_env(),
            );
            let disk = store(target.metal_version);
            if disk.has_reader()
                && disk.read(&key).is_some()
                && let Ok(entry) = CString::new(target.name)
            {
                return Ok((
                    func,
                    RecipeFunction::Disk {
                        key,
                        metal_version: target.metal_version,
                        entry,
                    },
                ));
            }
        }
    }
    // SAFETY: `func` is a live Metal function returned by `compile_function`.
    let retained = unsafe { Obj::retain(func.handle()) }.ok_or(E_FAIL)?;
    Ok((func, RecipeFunction::Retained(retained)))
}

/// Logs `"d3d12 shader cache: functions <h> hit <m> missed, reflections <h> hit <m> missed"` if any
///
/// lookup occurred (`LogShaderCacheCounters`, `d3d12_shader_cache.cpp:248-254`).
pub fn log_counters() {
    let fh = FUNCTION_HITS.load(Ordering::Relaxed);
    let fm = FUNCTION_MISSES.load(Ordering::Relaxed);
    let rh = REFLECTION_HITS.load(Ordering::Relaxed);
    let rm = REFLECTION_MISSES.load(Ordering::Relaxed);
    if fh + fm + rh + rm == 0 {
        return;
    }
    crate::info!(
        "d3d12 shader cache: functions {fh} hit {fm} missed, reflections {rh} hit {rm} missed"
    );
}

fn host_fs_path(path: &str) -> String {
    #[cfg(windows)]
    if path.starts_with('/') {
        return format!("Z:{path}");
    }
    path.to_owned()
}

/// Number of independent `MTLBinaryArchive` shards used to avoid Apple's LMDB ~221 MiB cap.
pub const ARCHIVE_SHARDS: usize = 16;

/// Maximum number of incremental delta files (`_d1.bin`..=`_d3.bin`) per shard.
pub const MAX_ARCHIVE_DELTAS: usize = 3;

/// Extracts a deterministic 64-bit seed from the first 8 bytes of a 20-byte SHA-1 digest.
#[must_use]
pub const fn digest_seed(d: &[u8; 20]) -> u64 {
    u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]])
}

fn shard_path(base_path: &str, shard: usize) -> String {
    let stem = base_path.strip_suffix(".bin").unwrap_or(base_path);
    format!("{stem}_s{shard:02}.bin")
}

fn delta_shard_path(shard_path: &str, delta_idx: usize) -> String {
    if delta_idx == 0 {
        shard_path.to_owned()
    } else {
        let stem = shard_path.strip_suffix(".bin").unwrap_or(shard_path);
        format!("{stem}_d{delta_idx}.bin")
    }
}

fn load_existing_archive(mtl_device_handle: u64, path: &str) -> Option<Obj> {
    let c_path = CString::new(path).ok()?;
    let fs_path = host_fs_path(path);
    if !std::path::Path::new(&fs_path).exists() {
        return None;
    }
    let mut err_handle = 0_u64;
    // SAFETY: `mtl_device_handle` is a live `MTLDevice`; `c_path` and `err_handle` are valid.
    let raw = unsafe {
        MTLDevice_newBinaryArchive(mtl_device_handle, c_path.as_ptr(), &raw mut err_handle)
    };
    // SAFETY: adopts +1 reference returned via `err_handle`, if any.
    let err_obj = unsafe { Obj::adopt(err_handle) };
    // SAFETY: adopts +1 reference returned by `MTLDevice_newBinaryArchive`, if any.
    if let Some(loaded) = unsafe { Obj::adopt(raw) } {
        return Some(loaded);
    }
    let msg = err_obj
        .as_ref()
        .map_or_else(String::new, library::description);
    crate::warn!("Failed to open MTLBinaryArchive at {path}: {msg}");
    let _ = std::fs::remove_file(&fs_path);
    None
}

fn create_empty_archive(mtl_device_handle: u64) -> Option<Obj> {
    let mut empty_err = 0_u64;
    // SAFETY: `mtl_device_handle` is a live `MTLDevice` and `empty_err` is a stack out-pointer.
    let raw_empty =
        unsafe { MTLDevice_newBinaryArchive(mtl_device_handle, ptr::null(), &raw mut empty_err) };
    // SAFETY: adopts +1 reference returned via `empty_err`, if any.
    let _ = unsafe { Obj::adopt(empty_err) };
    // SAFETY: adopts +1 reference returned by `MTLDevice_newBinaryArchive`, if any.
    unsafe { Obj::adopt(raw_empty) }
}

static ARCHIVE_SERIALIZE_GATE: RwLock<()> = RwLock::new(());

/// Shared guard held across Metal PSO creation and archive probe/add calls.
///
/// Ensures `MTLBinaryArchive_serialize` never races `MTLCompilerService`'s per-process LMDB.
pub fn archive_compile_read_lock() -> RwLockReadGuard<'static, ()> {
    ARCHIVE_SERIALIZE_GATE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
}

fn archive_serialize_write_lock() -> RwLockWriteGuard<'static, ()> {
    ARCHIVE_SERIALIZE_GATE
        .write()
        .unwrap_or_else(PoisonError::into_inner)
}

type ArchiveRegistryMap = FxHashMap<(u64, String), Weak<BinaryArchiveCache>>;

static ARCHIVE_REGISTRY: LazyLock<Mutex<ArchiveRegistryMap>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

/// One `RwLock`-protected shard of [`BinaryArchiveCache`].
pub struct ArchiveShard {
    loaded: Vec<Obj>,
    staging: Obj,
    write_path: String,
    rw: RwLock<()>,
    dirty_entries: AtomicU32,
    serialize_poisoned: AtomicBool,
    flush_meta: Mutex<(u64, std::time::Instant)>,
}

impl ArchiveShard {
    /// Raw handle of the fresh writable staging `MTLBinaryArchive` used for serialization.
    #[must_use]
    pub const fn staging_handle(&self) -> u64 {
        self.staging.handle()
    }

    /// Raw handle of the shard's writable `MTLBinaryArchive` (alias for [`Self::staging_handle`]).
    #[must_use]
    pub const fn archive_handle(&self) -> u64 {
        self.staging.handle()
    }

    /// Returns the `MTLBinaryArchive` lookup handles and active length for this shard.
    ///
    /// Includes `staging` first when `dirty_entries > 0`, followed by all immutable loaded
    /// disk archives.
    #[must_use]
    pub fn lookup_handles(&self) -> ([u64; MAX_ARCHIVE_DELTAS + 2], usize) {
        let mut arr = [0_u64; MAX_ARCHIVE_DELTAS + 2];
        let mut len = 0_usize;
        if self.dirty_entries.load(Ordering::Acquire) > 0 {
            arr[len] = self.staging.handle();
            len += 1;
        }
        for obj in &self.loaded {
            if len < arr.len() {
                arr[len] = obj.handle();
                len += 1;
            }
        }
        (arr, len)
    }

    /// Returns `true` if `MTLBinaryArchive_serialize` previously failed on this shard.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.serialize_poisoned.load(Ordering::Acquire)
    }

    /// Acquires the shard's read lock for concurrent Step 1 archive probes.
    pub fn read_lock(&self) -> RwLockReadGuard<'_, ()> {
        self.rw.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquires the shard's exclusive write lock for Step 2 mutation or serialization.
    pub fn write_lock(&self) -> RwLockWriteGuard<'_, ()> {
        self.rw.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Increments `dirty_entries` to record a newly added pipeline in this shard.
    pub fn note_added_unlocked(&self) {
        self.dirty_entries.fetch_add(1, Ordering::Relaxed);
    }

    /// Serializes pending additions atomically to disk under `flush_meta` + exclusive `write_lock`.
    pub fn flush_if_dirty(&self, blocking: bool) {
        if self.is_poisoned() || self.dirty_entries.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut meta = if blocking {
            self.flush_meta
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        } else if let Ok(g) = self.flush_meta.try_lock() {
            g
        } else {
            return;
        };
        if self.is_poisoned() || self.dirty_entries.load(Ordering::Acquire) == 0 {
            return;
        }
        if !blocking && meta.1.elapsed() < std::time::Duration::from_secs(90) {
            return;
        }
        let gate = archive_serialize_write_lock();
        let w = self.write_lock();
        let dirty = self.dirty_entries.swap(0, Ordering::AcqRel);
        if dirty == 0 {
            drop(w);
            drop(gate);
            return;
        }
        let seq = meta.0;
        meta.0 = seq.wrapping_add(1);
        let tmp_path = format!("{}.tmp.{}.{}", self.write_path, std::process::id(), seq);
        if let Ok(c_tmp) = CString::new(tmp_path.as_str()) {
            let mut err_handle = 0_u64;
            // SAFETY: `self.staging` is a live `MTLBinaryArchive`; `c_tmp` and `err_handle` are
            // valid.
            unsafe {
                MTLBinaryArchive_serialize(
                    self.staging.handle(),
                    c_tmp.as_ptr(),
                    &raw mut err_handle,
                );
            }
            // SAFETY: adopts +1 reference returned via `err_handle`, if any.
            let err_obj = unsafe { Obj::adopt(err_handle) };
            let tmp_fs = host_fs_path(&tmp_path);
            let dst_fs = host_fs_path(&self.write_path);
            if let Some(err) = err_obj {
                crate::warn!(
                    "Failed to serialize MTLBinaryArchive: {}",
                    library::description(&err)
                );
                let _ = std::fs::remove_file(&tmp_fs);
                self.serialize_poisoned.store(true, Ordering::Release);
            } else if let Err(err) = std::fs::rename(&tmp_fs, &dst_fs) {
                crate::warn!("Failed to commit serialized MTLBinaryArchive: {err}");
                let _ = std::fs::remove_file(&tmp_fs);
                self.dirty_entries.fetch_add(dirty, Ordering::Relaxed);
            }
            drop(w);
            drop(gate);
            meta.1 = std::time::Instant::now();
        } else {
            self.dirty_entries.fetch_add(dirty, Ordering::Relaxed);
            drop(w);
            drop(gate);
        }
        drop(meta);
    }
}

/// Sharded persistent `MTLBinaryArchive` cache storing compiled AGX machine-code PSOs across runs.
pub struct BinaryArchiveCache {
    mtl_device_handle: u64,
    base_path: String,
    active_devices: AtomicUsize,
    shards: Box<[ArchiveShard; ARCHIVE_SHARDS]>,
}

impl BinaryArchiveCache {
    /// Opens an existing 16-shard persistent `MTLBinaryArchive` cache or creates empty shards.
    #[must_use]
    pub fn open(mtl_device_handle: u64, metal_version: u32) -> Option<Arc<Self>> {
        let (mut major, mut minor, mut patch) = (0_u64, 0_u64, 0_u64);
        // SAFETY: all three pointers reference valid stack locals.
        unsafe { WMTGetOSVersion(&raw mut major, &raw mut minor, &raw mut patch) };
        let base_path = dxmt_core::shader_cache::binary_archive_path(
            metal_version,
            cache_version(),
            (major, minor, patch),
        )?;
        Self::open_shared_at_path(mtl_device_handle, &base_path)
    }

    /// Opens or reuses a process-wide shared [`BinaryArchiveCache`].
    ///
    /// Deduplicates caches across `ID3D12Device`s sharing `(mtl_device_handle, base_path)`.
    #[must_use]
    pub fn open_shared_at_path(mtl_device_handle: u64, base_path: &str) -> Option<Arc<Self>> {
        let mut registry = ARCHIVE_REGISTRY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (mtl_device_handle, base_path.to_owned());
        if let Some(existing) = registry.get(&key).and_then(Weak::upgrade)
            && existing.active_devices.load(Ordering::Acquire) > 0
        {
            existing.active_devices.fetch_add(1, Ordering::AcqRel);
            return Some(existing);
        }
        let ba = Self::open_at_path(mtl_device_handle, base_path)?;
        ba.active_devices.store(1, Ordering::Release);
        registry.insert(key, Arc::downgrade(&ba));
        drop(registry);
        Some(ba)
    }

    /// Opens or creates all 16 shards rooted at `base_path` (explicit path entry for tests).
    #[must_use]
    pub fn open_at_path(mtl_device_handle: u64, base_path: &str) -> Option<Arc<Self>> {
        let mut shards = Vec::with_capacity(ARCHIVE_SHARDS);
        let now = std::time::Instant::now();
        for s in 0..ARCHIVE_SHARDS {
            let base_shard = shard_path(base_path, s);
            let mut loaded = Vec::new();
            let mut write_path: Option<String> = None;
            for delta_idx in 0..=MAX_ARCHIVE_DELTAS {
                let p = delta_shard_path(&base_shard, delta_idx);
                if let Some(obj) = load_existing_archive(mtl_device_handle, &p) {
                    loaded.push(obj);
                } else if write_path.is_none() {
                    write_path = Some(p);
                }
            }
            let write_path =
                write_path.unwrap_or_else(|| delta_shard_path(&base_shard, MAX_ARCHIVE_DELTAS));
            let staging = create_empty_archive(mtl_device_handle)?;
            shards.push(ArchiveShard {
                loaded,
                staging,
                write_path,
                rw: RwLock::new(()),
                dirty_entries: AtomicU32::new(0),
                serialize_poisoned: AtomicBool::new(false),
                flush_meta: Mutex::new((0, now)),
            });
        }
        let shards: Box<[ArchiveShard; ARCHIVE_SHARDS]> =
            shards.into_boxed_slice().try_into().ok()?;
        Some(Arc::new(Self {
            mtl_device_handle,
            base_path: base_path.to_owned(),
            active_devices: AtomicUsize::new(0),
            shards,
        }))
    }

    /// Decrements the active-device refcount and flushes when the last device drops.
    pub fn release_device(&self) {
        let mut registry = ARCHIVE_REGISTRY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let prev = self.active_devices.load(Ordering::Acquire);
        if prev <= 1 {
            if prev == 1 {
                self.active_devices.store(0, Ordering::Release);
                registry.remove(&(self.mtl_device_handle, self.base_path.clone()));
            }
            drop(registry);
            self.flush_all(true);
        } else {
            self.active_devices.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Returns the deterministic shard for `seed`.
    #[must_use]
    pub fn shard(&self, seed: u64) -> &ArchiveShard {
        let mixed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let idx = usize::try_from(mixed % (ARCHIVE_SHARDS as u64)).unwrap_or(0);
        &self.shards[idx]
    }

    /// Flushes all 16 shards with dirty entries to disk.
    pub fn flush_all(&self, blocking: bool) {
        for shard in &*self.shards {
            shard.flush_if_dirty(blocking);
        }
    }
}

#[cfg(test)]
mod tests;
