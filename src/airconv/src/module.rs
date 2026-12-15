//! A module's setup, its Metal helpers and the pass pipeline.
//!
//! Ported from `airconv_context.cpp`: [`initialize`] (and [`set_up`], for a parsed module) gives a
//! module AIR's source name, triple, data layout, SDK version and module flags; [`link_helpers`]
//! links the Metal helpers a shader calls (msad, sample positions, tessellation), compiled to AIR
//! by `build.rs`; [`optimize`] runs airconv's pass pipeline, whose two own passes are [`passes`].
//! [`parse`] reads bitcode as the C++'s `parseBitcodeFile` calls did.

use core::{
    ffi::{CStr, c_char, c_void},
    ptr, slice,
};
use std::sync::LazyLock;

use crate::{
    api::Error,
    llvm::{Context, Module, sys},
};

pub mod passes;

/// The pass pipeline, as LLVM's `PassBuilder` parses it.
///
/// The passes DXMT's `runOptimizationPasses` picked from LLVM's default pipelines (an
/// unoptimized shader makes a pipeline state slow to compile, the full pipeline is too heavy),
/// written as LLVM prints that hand-built pipeline, so each pass parses with the options it was
/// built with: a bare `instcombine` would verify its fixpoint, a bare `simplifycfg` in the last
/// group would not turn switch ranges into compares. The last two names are [`passes`]' own.
const PIPELINE: &str = concat!(
    "annotation2metadata,forceattrs,inferattrs,",
    "function<eager-inv>(",
    "lower-expect,",
    "simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;no-switch-range-to-icmp;",
    "no-switch-to-arithmetic;no-switch-to-lookup;keep-loops;no-hoist-common-insts;",
    "no-hoist-loads-stores-with-cond-faulting;no-sink-common-insts;speculate-blocks;",
    "simplify-cond-branch;no-speculate-unpredictables>,",
    "sroa<modify-cfg>,",
    "early-cse<>",
    "),",
    "always-inline,ipsccp,globalopt,function(mem2reg),deadargelim,",
    "function<eager-inv>(",
    "instcombine<max-iterations=1;no-verify-fixpoint>,",
    "simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;",
    "no-switch-to-arithmetic;no-switch-to-lookup;keep-loops;no-hoist-common-insts;",
    "no-hoist-loads-stores-with-cond-faulting;no-sink-common-insts;speculate-blocks;",
    "simplify-cond-branch;no-speculate-unpredictables>,",
    "air::Lower16BitTexReadPass,air::SimdgroupImplicitMemBarrierPass",
    ")"
);

/// The Wave 3 pass pipeline (`gvn`, `licm`, 2-iter `instcombine`, `adce`, no `slp-vectorizer`).
const PIPELINE_WAVE3: &str = concat!(
    "annotation2metadata,forceattrs,inferattrs,",
    "function<eager-inv>(",
    "lower-expect,",
    "simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;no-switch-range-to-icmp;",
    "no-switch-to-arithmetic;no-switch-to-lookup;keep-loops;no-hoist-common-insts;",
    "no-hoist-loads-stores-with-cond-faulting;no-sink-common-insts;speculate-blocks;",
    "simplify-cond-branch;no-speculate-unpredictables>,",
    "sroa<modify-cfg>,",
    "early-cse<>",
    "),",
    "always-inline,ipsccp,globalopt,function(mem2reg),deadargelim,",
    "function<eager-inv>(",
    "instcombine<max-iterations=2;no-verify-fixpoint>,",
    "reassociate,",
    "gvn,",
    "loop-mssa(licm<allowspeculation>),",
    "loop(loop-deletion),",
    "loop-unroll<O2;upperbound>,",
    "air::PromoteSmallAllocaPass,",
    "sroa<modify-cfg>,",
    "instcombine<max-iterations=2;no-verify-fixpoint>,",
    "reassociate,",
    "correlated-propagation,",
    "gvn,",
    "adce,",
    "simplifycfg<bonus-inst-threshold=1;no-forward-switch-cond;switch-range-to-icmp;",
    "no-switch-to-arithmetic;no-switch-to-lookup;no-keep-loops;hoist-common-insts;",
    "no-hoist-loads-stores-with-cond-faulting;sink-common-insts;speculate-blocks;",
    "simplify-cond-branch;no-speculate-unpredictables>,",
    "instcombine<max-iterations=1;no-verify-fixpoint>,",
    "loop-mssa(licm<allowspeculation>),",
    "loop(loop-deletion),",
    "gvn,",
    "air::LowerFastMathIntrinsicsPass,",
    "adce,",
    "air::LegalizeI1VectorBitcastPass,air::Lower16BitTexReadPass,air::SimdgroupImplicitMemBarrierPass",
    ")"
);

/// Whether Wave 3 `airconv` optimizations are enabled (`DXMT_AIRCONV_WAVE3 != "0"`).
#[must_use]
pub fn wave3_opt_enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var("DXMT_AIRCONV_WAVE3").as_deref() != Ok("0"));
    *ENABLED
}

/// The Metal helpers as AIR bitcode, `shaders/*.metal` compiled by `build.rs`.
const MSAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/air_msad.air"));
const SAMPLEPOS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/air_samplepos.air"));
const TESSELLATION: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/air_tessellation.air"));

/// The named metadata a helper's module loses before it is linked (`linkShader`).
const HELPER_METADATA: [&[u8]; 6] = [
    b"air.compile_options",
    b"air.version",
    b"air.language_version",
    b"air.source_file_name",
    b"llvm.ident",
    b"llvm.module.flags",
];

const SOURCE_FILE_NAME: &[u8] = b"airconv_generated.metal";
const TRIPLE: &CStr = c"air64-apple-macosx14.0.0";
const DATA_LAYOUT: &CStr = c"e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32";

/// The module flag `Module::setSDKVersion` writes.
const SDK_VERSION: &[u8] = b"SDK Version";

/// `Module::ModFlagBehavior`'s `Error` and `Max` (LLVM's C enum has no `Max`).
const FLAG_ERROR: u64 = 1;
const FLAG_MAX: u64 = 7;

/// The module flags after the SDK version, in `initializeModule`'s order: behaviour, key, value.
const MODULE_FLAGS: [(u64, &[u8], u64); 9] = [
    (FLAG_ERROR, b"wchar_size", 4),
    (FLAG_MAX, b"frame-pointer", 2),
    (FLAG_MAX, b"air.max_device_buffers", 31),
    (FLAG_MAX, b"air.max_constant_buffers", 31),
    (FLAG_MAX, b"air.max_threadgroup_buffers", 31),
    (FLAG_MAX, b"air.max_textures", 128),
    (FLAG_MAX, b"air.max_read_write_textures", 8),
    (FLAG_MAX, b"air.max_samplers", 16),
    // Varyings of different widths link (DXIL's are at their signature's width): as Metal Shader
    // Converter's modules.
    (FLAG_MAX, b"agx.allow_mismatched_component_counts", 1),
];

/// An empty module named `name`, set up for AIR (`Module(name, context)`, then [`set_up`]).
#[must_use]
pub fn initialize<'cx>(cx: &'cx Context, name: &CStr) -> Module<'cx> {
    let m = Module::new(cx, name);
    set_up(&m);
    m
}

/// Set only the AIR target triple and data layout on `m`.
///
/// Used before linking a second DXIL module into `m` so target/layout match without adding
/// duplicate module flags.
pub fn set_target_and_layout(m: &Module<'_>) {
    // SAFETY: a live module; a NUL-terminated triple.
    unsafe { sys::set_target(m.raw(), TRIPLE.as_ptr()) };
    // SAFETY: a live module; a NUL-terminated data layout LLVM parses.
    unsafe { sys::set_data_layout(m.raw(), DATA_LAYOUT.as_ptr()) };
}

/// `initializeModule`: AIR's source name, triple, data layout, SDK version 15.0 and nine flags.
///
/// The flags are added after any the module has, each as `Module::addModuleFlag` makes it.
pub fn set_up(m: &Module<'_>) {
    // SAFETY: a live module; the name holds its length.
    unsafe {
        sys::set_source_file_name(
            m.raw(),
            SOURCE_FILE_NAME.as_ptr().cast(),
            SOURCE_FILE_NAME.len(),
        );
    };
    set_target_and_layout(m);
    let cx = m.cx();
    // `Module::setSDKVersion(VersionTuple(15, 0))`: a `Warning` flag whose value is the version's
    // parts as a data array of `i32`.
    let version: [u32; 2] = [15, 0];
    // SAFETY: a live context.
    let i32_raw = unsafe { sys::int_type_in_context(cx.raw(), 32) };
    // SAFETY: an integer type of the context; the array is read for its eight bytes.
    let parts =
        unsafe { sys::const_data_array(i32_raw, version.as_ptr().cast(), size_of_val(&version)) };
    // SAFETY: a constant of the context.
    let parts = unsafe { sys::value_as_metadata(parts) };
    // SAFETY: a live module; the key holds its length; `parts` is metadata of its context.
    unsafe {
        sys::add_module_flag(
            m.raw(),
            sys::MODULE_FLAG_BEHAVIOR_WARNING,
            SDK_VERSION.as_ptr().cast(),
            SDK_VERSION.len(),
            parts,
        );
    };
    let i32_ty = cx.tcx().int(32);
    for (behavior, key, value) in MODULE_FLAGS {
        let flag = cx.md_node(&[
            cx.const_int(i32_ty, behavior, false).as_metadata(),
            cx.md_string(key),
            cx.const_int(i32_ty, value, false).as_metadata(),
        ]);
        // SAFETY: the context is live and `flag` its metadata.
        let flag = unsafe { sys::metadata_as_value(cx.raw(), flag) };
        // SAFETY: a live module; a NUL-terminated name; `flag` wraps a metadata node.
        unsafe { sys::add_named_metadata_operand(m.raw(), c"llvm.module.flags".as_ptr(), flag) };
    }
}

/// How [`parse`] handles the bitcode module's data layout.
#[derive(Clone, Copy)]
pub enum Layout {
    /// Keep the bitcode module's data layout as written.
    Keep,
    /// Remove DXIL's `i8:32` component so LLVM 23's reader accepts the layout (P5).
    Dxil,
}

/// Parses `bitcode` into a module of `cx` (`parseBitcodeFile`), its buffer named `name`.
///
/// # Errors
///
/// An error LLVM reported to the context while reading (P5's `LLVM error: …`, where the C++
/// exited), or else `prefix` followed by the reader's message (`toString` of its error).
pub fn parse<'cx>(
    cx: &'cx Context,
    bitcode: &[u8],
    name: &[u8],
    prefix: &[u8],
    layout: Layout,
) -> Result<Module<'cx>, Error> {
    let mut out = ptr::null_mut();
    let mut text = ptr::null_mut();
    let mut len = 0;
    // The layout the callback answers lives here until the parse ends.
    let mut kept = Vec::<u8>::new();
    let callback: Option<sys::AirDataLayoutCallback> = match layout {
        Layout::Keep => None,
        Layout::Dxil => Some(drop_i8_32),
    };
    // SAFETY: the context is live; `bitcode` and `name` hold their lengths; the three outputs are
    // writable; `kept` is the `Vec` the callback takes and outlives the call.
    let failed = unsafe {
        sys::air_parse_bitcode(
            cx.raw(),
            bitcode.as_ptr().cast(),
            bitcode.len(),
            name.as_ptr().cast(),
            name.len(),
            callback,
            (&raw mut kept).cast(),
            &raw mut out,
            &raw mut text,
            &raw mut len,
        )
    } != 0;
    // SAFETY: the reader answers null or a module of `cx` it hands over.
    let module = (!out.is_null()).then(|| unsafe { Module::from_raw(cx, out) });
    let message = if text.is_null() {
        Vec::new()
    } else {
        // SAFETY: the reader answers `len` bytes at `text`.
        let bytes = unsafe { slice::from_raw_parts(text.cast::<u8>(), len) }.to_vec();
        // SAFETY: the reader's message, freed once.
        unsafe { sys::dispose_message(text) };
        bytes
    };
    if let Some(error) = cx.take_error() {
        return Err(error);
    }
    match module {
        Some(module) if !failed => Ok(module),
        _ => Err(Error::new(&[prefix, &message].concat())),
    }
}

/// The reader's data-layout callback for DXIL: the module's layout without its `i8:32` component.
///
/// `ctx` is the `Vec<u8>` [`parse`] keeps the answer in. The parts are joined as `LoadModule`'s
/// loop joined them: a `-` goes before a part only once something is kept.
unsafe extern "C" fn drop_i8_32(
    ctx: *mut c_void,
    _triple: *const c_char,
    _triple_len: usize,
    layout: *const c_char,
    layout_len: usize,
    out_len: *mut usize,
) -> *const c_char {
    // SAFETY: `parse` passes its `Vec<u8>`, which nothing else touches during the parse.
    let kept = unsafe { &mut *ctx.cast::<Vec<u8>>() };
    let layout = if layout_len == 0 {
        &[][..]
    } else {
        // SAFETY: the reader passes `layout_len` bytes at `layout`.
        unsafe { slice::from_raw_parts(layout.cast::<u8>(), layout_len) }
    };
    kept.clear();
    for part in layout.split(|&byte| byte == b'-') {
        if part == b"i8:32" {
            continue;
        }
        if !kept.is_empty() {
            kept.push(b'-');
        }
        kept.extend_from_slice(part);
    }
    // SAFETY: the reader passes a writable length.
    unsafe { *out_len = kept.len() };
    kept.as_ptr().cast()
}

/// Links the Metal helpers the module calls, each only for what it uses (`linkShader`).
///
/// Answers the bitcode slices of the helpers linked (P6).
///
/// # Errors
///
/// P15's `LLVM error: …` when a helper does not parse or link (the C++ printed a parse failure
/// and went on without the helper, and exited on a link error).
pub fn link_helpers(
    m: &Module<'_>,
    msad: bool,
    samplepos: bool,
    tessellation: bool,
) -> Result<Vec<&'static [u8]>, Error> {
    let mut linked = Vec::new();
    for (wanted, air) in [
        (msad, MSAD),
        (samplepos, SAMPLEPOS),
        (tessellation, TESSELLATION),
    ] {
        if wanted {
            link_helper(m, air)?;
            linked.push(air);
        }
    }
    Ok(linked)
}

/// `runOptimizationPasses`: airconv's pass pipeline ([`PIPELINE`]), its two passes included.
///
/// # Errors
///
/// `LLVM error: …` if LLVM does not parse the pipeline's text, which its tests pin.
pub fn optimize(m: &Module<'_>) -> Result<(), Error> {
    let passes = passes::table();
    let pipeline = if wave3_opt_enabled() {
        PIPELINE_WAVE3
    } else {
        PIPELINE
    };
    let mut message = ptr::null_mut();
    let mut len = 0;
    // SAFETY: a live module; the text and the table hold their lengths, and the table's names
    // and callbacks outlive the call; the two outputs are writable.
    let failed = unsafe {
        sys::air_run_passes(
            m.raw(),
            pipeline.as_ptr().cast(),
            pipeline.len(),
            passes.as_ptr(),
            passes.len(),
            &raw mut message,
            &raw mut len,
        )
    } != 0;
    if !failed {
        strip_post_opt_hint_intrinsics(m);
        return Ok(());
    }
    let mut text = b"LLVM error: ".to_vec();
    if !message.is_null() {
        // SAFETY: the parser's message, `len` bytes.
        text.extend_from_slice(unsafe { slice::from_raw_parts(message.cast::<u8>(), len) });
        // SAFETY: the parser's message, freed once.
        unsafe { sys::dispose_message(message) };
    }
    Err(Error::new(&text))
}

/// Drops post-optimization LLVM hint intrinsics and unused `llvm.*` declarations.
///
/// LLVM 23's `LoopUnroll` + `SimplifyCFG` can synthesize `@llvm.assume` (and leave unused
/// `llvm.*` declarations behind), which `LLVMWriteAIRBitcode`'s LLVM 15 intrinsic table rejects.
fn strip_post_opt_hint_intrinsics(m: &Module<'_>) {
    // SAFETY: `m` is a live module.
    let mut cur = unsafe { sys::get_first_function(m.raw()) };
    while !cur.is_null() {
        // SAFETY: `cur` is a live function of `m`; advance before deleting `cur`.
        let next = unsafe { sys::get_next_function(cur) };
        // SAFETY: `cur` is a live function of `m`.
        if unsafe { sys::is_declaration(cur) } != 0 {
            let mut len = 0;
            // SAFETY: `cur` is a live value and `len` is writable.
            let ptr = unsafe { sys::get_value_name2(cur, &raw mut len) };
            let name = if ptr.is_null() || len == 0 {
                b""
            } else {
                // SAFETY: `get_value_name2` returns `len` valid bytes of the function's name.
                unsafe { slice::from_raw_parts(ptr.cast::<u8>(), len) }
            };
            if name.starts_with(b"llvm.") {
                if name.starts_with(b"llvm.assume")
                    || name.starts_with(b"llvm.experimental.noalias.scope.decl")
                {
                    let mut calls = Vec::new();
                    // SAFETY: `cur` is a live value.
                    let mut u = unsafe { sys::get_first_use(cur) };
                    while !u.is_null() {
                        // SAFETY: `u` is a live use of `cur`.
                        let user = unsafe { sys::get_user(u) };
                        // SAFETY: `u` is a live use of `cur`; advance before mutating uses.
                        u = unsafe { sys::get_next_use(u) };
                        // SAFETY: `user` is a live value.
                        if !unsafe { sys::is_a_call_inst(user) }.is_null() {
                            calls.push(user);
                        }
                    }
                    for call in calls {
                        // SAFETY: `call` is a dead `void` hint-intrinsic `CallInst`.
                        unsafe { sys::instruction_erase_from_parent(call) };
                    }
                }
                // SAFETY: `cur` is a declaration in `m`.
                if unsafe { sys::get_first_use(cur) }.is_null() {
                    // SAFETY: `cur` is an unused declaration in `m`.
                    unsafe { sys::delete_function(cur) };
                }
            }
        }
        cur = next;
    }
}

fn link_helper(m: &Module<'_>, air: &[u8]) -> Result<(), Error> {
    let cx = m.cx();
    let helper = parse(cx, air, b"", b"LLVM error: ", Layout::Keep)?;
    for name in HELPER_METADATA {
        // SAFETY: a live module; `name` holds its length.
        unsafe {
            sys::air_erase_named_metadata(helper.raw(), name.as_ptr().cast(), name.len());
        }
    }
    // SAFETY: both modules are live and of `cx`; the link takes the helper.
    let failed =
        unsafe { sys::air_link_modules(m.raw(), helper.into_raw(), sys::AIR_LINK_ONLY_NEEDED) }
            != 0;
    match cx.take_error() {
        Some(error) => Err(error),
        None if failed => Err(Error::new(b"LLVM error: a Metal helper does not link")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
