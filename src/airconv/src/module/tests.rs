//! Tests of module setup, the helpers, the pass pipeline and the writer's entry extraction.

use core::{ffi::CStr, ptr};
use std::ffi::CString;

use airconv_ir::{
    container::Container,
    dxil_part,
    metallib::{FunctionEntry, FunctionKind, Patch, VertexAttribute},
};

use super::{
    Layout, MSAD, PIPELINE, PIPELINE_WAVE3, SAMPLEPOS, TESSELLATION, initialize, link_helpers,
    optimize, parse, passes, wave3_opt_enabled,
};
use crate::{
    api::Error,
    llvm::{Builder, Context, FastMath, Module, sys},
    writer,
};

/// A helper's bitcode, a function of it, one its link leaves out, and `link_helpers`' flags.
type HelperRow = (
    &'static [u8],
    &'static CStr,
    Option<&'static CStr>,
    [bool; 3],
);

/// The value of `result`, or a panic showing the error's text (`Error` has no `Debug`).
fn ok<T>(result: Result<T, Error>) -> T {
    result.unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(e.text())))
}

fn function(m: &Module<'_>, name: &CStr) -> sys::ValueRef {
    // SAFETY: a live module; a NUL-terminated name.
    unsafe { sys::get_named_function(m.raw(), name.as_ptr()) }
}

/// The verifier's complaint about `m`, empty when it has none.
fn verify(m: &Module<'_>) -> String {
    let mut message = ptr::null_mut();
    // SAFETY: a live module; `message` is writable.
    let broken =
        unsafe { sys::verify_module(m.raw(), sys::RETURN_STATUS_ACTION, &raw mut message) };
    let text = if message.is_null() {
        String::new()
    } else {
        // SAFETY: the verifier's NUL-terminated message.
        let text = unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: the verifier's message, freed once.
        unsafe { sys::dispose_message(message) };
        text
    };
    if broken == 0 {
        String::new()
    } else {
        format!("broken: {text}")
    }
}

/// Appends the metadata node `node` to the named metadata `name`.
fn add_named(m: &Module<'_>, name: &CStr, node: sys::MetadataRef) {
    // SAFETY: the module's context is live and `node` its metadata.
    let value = unsafe { sys::metadata_as_value(m.cx().raw(), node) };
    // SAFETY: a live module; a NUL-terminated name; `value` wraps a node.
    unsafe { sys::add_named_metadata_operand(m.raw(), name.as_ptr(), value) };
}

#[test]
fn helpers_parse_and_link() {
    let rows: [HelperRow; 3] = [
        (
            MSAD,
            c"dxmt.msad.i32",
            Some(c"dxmt.msad.v4i32"),
            [true, false, false],
        ),
        (
            SAMPLEPOS,
            c"dxmt.sample_pos.i32",
            None,
            [false, true, false],
        ),
        (
            TESSELLATION,
            c"dxmt.get_domain_patch_index",
            Some(c"dxmt.generate_workload.quad.even"),
            [false, false, true],
        ),
    ];
    for (air, symbol, left_out, [msad, samplepos, tessellation]) in rows {
        let cx = Context::new();
        let tcx = cx.tcx();
        let fn_ty = {
            let helper = ok(parse(&cx, air, b"", b"", Layout::Keep));
            let f = function(&helper, symbol);
            assert!(!f.is_null(), "{symbol:?}");
            // SAFETY: a function of the helper.
            let raw = unsafe { sys::global_get_value_type(f) };
            // SAFETY: a type of this context.
            unsafe { tcx.lift(raw) }.unwrap()
        };
        let m = initialize(&cx, c"shader.air");
        let user = ok(m.add_function(b"user", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(&cx);
        b.position_at_end(user.append_block(&cx, c"entry").unwrap());
        let helper_fn = ok(m.get_or_insert_function(symbol.to_bytes(), fn_ty, &[]));
        let args: Vec<_> = tcx
            .params(fn_ty)
            .unwrap()
            .iter()
            .map(|&p| cx.null(p))
            .collect();
        let _ = b.call(helper_fn, &args);
        b.ret_void();

        let refs = ok(link_helpers(&m, msad, samplepos, tessellation));
        assert_eq!(refs, vec![air]);
        // Silent, as the C++'s link was (the baseline's stderr is empty): the helper's module
        // flags, which would warn about its SDK version, are gone before it links.
        assert!(cx.printed().is_empty(), "{:?}", cx.printed());

        let linked = function(&m, symbol);
        // SAFETY: a function of the module (checked non-null first).
        assert!(!linked.is_null() && unsafe { sys::is_declaration(linked) } == 0);
        if let Some(left_out) = left_out {
            assert!(function(&m, left_out).is_null(), "{left_out:?} was linked");
        }
        // SAFETY: a live module; a NUL-terminated name.
        let flags =
            unsafe { sys::get_named_metadata_num_operands(m.raw(), c"llvm.module.flags".as_ptr()) };
        assert_eq!(flags, 10, "the helper's module flags were linked");
        for name in [
            &b"air.compile_options"[..],
            b"air.version",
            b"air.language_version",
            b"air.source_file_name",
            b"llvm.ident",
        ] {
            // SAFETY: a live module; `name` holds its length.
            let md = unsafe { sys::get_named_metadata(m.raw(), name.as_ptr().cast(), name.len()) };
            assert!(md.is_null(), "{}", String::from_utf8_lossy(name));
        }
        assert_eq!(verify(&m), "");
        // The pass pipeline runs on it and leaves it valid.
        ok(optimize(&m));
        assert_eq!(verify(&m), "");
        assert!(cx.take_error().is_none());
    }
}

#[test]
fn function_entries_reads_a_patch() {
    let cx = Context::new();
    let tcx = cx.tcx();
    let m = initialize(&cx, c"shader.air");
    let i32_ty = tcx.int(32);
    let int = |v: u64| cx.const_int(i32_ty, v, false).as_metadata();
    let s = |bytes: &[u8]| cx.md_string(bytes);
    let entry = |name: &[u8]| {
        ok(m.add_function(name, tcx.function(tcx.void(), &[], false)))
            .val()
            .as_metadata()
    };
    // An `air.vertex_input` at location 261 (the C++ kept its low byte) and another input.
    let inputs = cx.md_node(&[
        cx.md_node(&[
            int(0),
            s(b"air.vertex_input"),
            s(b"air.location_index"),
            int(261),
            int(1),
            s(b"air.arg_type_name"),
            s(b"float4"),
            s(b"air.arg_name"),
            s(b"in0"),
        ]),
        cx.md_node(&[
            int(1),
            s(b"air.vertex_id"),
            s(b"air.arg_type_name"),
            s(b"uint"),
        ]),
    ]);
    let patch = |kind: &[u8], count: u64| {
        cx.md_node(&[
            s(b"air.patch"),
            s(kind),
            s(b"air.patch_control_point"),
            int(count),
        ])
    };
    let empty = cx.md_node(&[]);
    // A fragment function listed first, with the same inputs and patch: it carries neither.
    add_named(
        &m,
        c"air.fragment",
        cx.md_node(&[entry(b"f"), empty, inputs, patch(b"triangle", 3)]),
    );
    add_named(
        &m,
        c"air.vertex",
        cx.md_node(&[entry(b"v"), empty, inputs, patch(b"triangle", 3)]),
    );
    add_named(
        &m,
        c"air.vertex",
        cx.md_node(&[entry(b"q"), empty, empty, patch(b"quad", 4)]),
    );
    // A three-operand tuple is no patch.
    let short = cx.md_node(&[s(b"air.patch"), s(b"triangle"), int(3)]);
    add_named(
        &m,
        c"air.vertex",
        cx.md_node(&[entry(b"n"), empty, empty, short]),
    );

    let vertex = |name: &[u8], vertex_attributes, patch| FunctionEntry {
        name: name.to_vec(),
        kind: FunctionKind::Vertex,
        vertex_attributes,
        patch,
    };
    let expected = vec![
        vertex(
            b"v",
            vec![VertexAttribute {
                attribute: 5,
                name: b"in0".to_vec(),
                data_type: 0x06,
            }],
            Some(Patch::Triangle),
        ),
        vertex(b"q", Vec::new(), Some(Patch::Quad)),
        vertex(b"n", Vec::new(), None),
        FunctionEntry {
            name: b"f".to_vec(),
            kind: FunctionKind::Fragment,
            vertex_attributes: Vec::new(),
            patch: None,
        },
    ];
    assert_eq!(writer::function_entries(&m), expected);
}

#[test]
fn fast_math_flags() {
    let cx = Context::new();
    let tcx = cx.tcx();
    let m = initialize(&cx, c"shader.air");
    let f = ok(m.add_function(b"f", tcx.function(tcx.float(), &[tcx.float()], false)));
    let b = Builder::new(&cx);
    b.position_at_end(f.append_block(&cx, c"entry").unwrap());
    let x = f.param(tcx, 0).unwrap();
    // `Converter::UseFastMath`'s pre-raster flags, set until the guard goes.
    let flags = FastMath::APPROX_FUNC.with(FastMath::NO_SIGNED_ZEROS);
    let sum = {
        let _guard = b.fast_math_guard(flags);
        b.fadd(x, x)
    };
    let plain = b.fadd(sum, x);
    let int = b.add(
        cx.const_int(tcx.int(32), 1, false),
        cx.const_int(tcx.int(32), 2, false),
    );
    let _ = b.ret(plain);
    let print = |v: crate::llvm::Val<'_>| String::from_utf8(v.print()).unwrap();
    assert!(
        print(sum).contains("fadd nsz afn float %0, %0"),
        "{}",
        print(sum)
    );
    assert!(print(plain).contains("= fadd float"), "{}", print(plain));
    // SAFETY: an instruction of this context.
    let sum_flags = unsafe { sys::get_fast_math_flags(sum.raw()) };
    assert_eq!(sum_flags, flags.bits());
    // SAFETY: as above.
    let plain_flags = unsafe { sys::get_fast_math_flags(plain.raw()) };
    assert_eq!(plain_flags, 0);
    // SAFETY: as above; the flags replace the instruction's.
    unsafe { sys::air_copy_fast_math_flags(sum.raw(), FastMath::NO_NANS.bits()) };
    assert!(print(sum).contains("fadd nnan float"), "{}", print(sum));
    // SAFETY: as above.
    unsafe { sys::air_copy_fast_math_flags(sum.raw(), 0x7f) };
    assert!(print(sum).contains("fadd fast float"), "{}", print(sum));
    // SAFETY: a value of this context.
    let sum_is_fp = unsafe { sys::can_value_use_fast_math_flags(sum.raw()) };
    assert_eq!(sum_is_fp, 1);
    // SAFETY: as above (a folded constant: not a floating-point operation).
    let int_is_fp = unsafe { sys::can_value_use_fast_math_flags(int.raw()) };
    assert_eq!(int_is_fp, 0);
}

#[test]
fn dxil_layout_override_drops_i8_32() {
    let dxbc = include_bytes!("../../ir/tests/data/cache.cs.dxil");
    let container = Container::parse(dxbc).unwrap();
    let part = dxil_part::find(&container).unwrap().unwrap();
    let bitcode = part.bitcode;

    let cx = Context::new();
    let err = parse(&cx, bitcode, b"", b"", Layout::Keep)
        .err()
        .expect("raw DXIL layout must be rejected by LLVM 23's reader");
    let text = String::from_utf8_lossy(err.text());
    assert!(text.contains("i8"), "{text}");

    let cx = Context::new();
    let m = ok(parse(&cx, bitcode, b"", b"", Layout::Dxil));
    let printed = String::from_utf8(m.print()).unwrap();
    assert!(!printed.contains("i8:32"), "{printed}");
}

/// The module pipeline `text` as LLVM prints it back, the two passes known by name.
fn printed_pipeline(text: &str) -> String {
    let passes = passes::table();
    let mut ptr: *mut std::ffi::c_char = std::ptr::null_mut();
    let mut len: usize = 0;
    // SAFETY: the text and the table hold their lengths; `ptr` and `len` are valid out-pointers.
    let failed = unsafe {
        sys::air_print_pipeline(
            text.as_ptr().cast(),
            text.len(),
            passes.as_ptr(),
            passes.len(),
            &raw mut ptr,
            &raw mut len,
        )
    };
    // SAFETY: the printer wrote `len` bytes at `ptr`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    let s = String::from_utf8(bytes.to_vec()).unwrap();
    // SAFETY: `ptr` was allocated by the printer as a message buffer.
    unsafe { sys::dispose_message(ptr) };
    assert_eq!(failed, 0, "{s}");
    s
}

/// The pipeline as LLVM prints it: the one [`optimize`] runs, or that one without its two passes.
fn pipeline_text(air_passes: i32) -> String {
    let both = format!(
        ",{},{}",
        passes::LOWER_16BIT_TEXREAD,
        passes::SIMDGROUP_IMPLICIT_MEMBARRIER
    );
    assert!(PIPELINE.contains(&both), "{PIPELINE}");
    if air_passes == 0 {
        printed_pipeline(&PIPELINE.replace(&both, ""))
    } else {
        printed_pipeline(PIPELINE)
    }
}

const WS_P15_OPT_PRINTED: &str = concat!(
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
    "simplify-cond-branch;no-speculate-unpredictables>",
    ")"
);

#[test]
fn pipeline_equals_ws_p15() {
    assert_eq!(pipeline_text(0), WS_P15_OPT_PRINTED);
}

#[test]
fn pipeline_places_the_two_passes() {
    let expected = format!(
        "{},air::Lower16BitTexReadPass,air::SimdgroupImplicitMemBarrierPass)",
        WS_P15_OPT_PRINTED.strip_suffix(')').unwrap()
    );
    assert_eq!(pipeline_text(1), expected);
    // The text parses to itself: every pass has the options it is written with.
    assert_eq!(PIPELINE, expected);
}

#[test]
fn a_pass_the_pipeline_does_not_know_is_an_error() {
    let passes = passes::table();
    let text = "function(no-such-pass)";
    let mut ptr: *mut std::ffi::c_char = std::ptr::null_mut();
    let mut len: usize = 0;
    // SAFETY: the text and the table hold their lengths; `ptr` and `len` are valid out-pointers.
    let failed = unsafe {
        sys::air_print_pipeline(
            text.as_ptr().cast(),
            text.len(),
            passes.as_ptr(),
            passes.len(),
            &raw mut ptr,
            &raw mut len,
        )
    };
    assert_eq!(failed, 1);
    // SAFETY: the parser wrote `len` bytes at `ptr`.
    let message = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }.to_vec();
    // SAFETY: the parser's message, freed once.
    unsafe { sys::dispose_message(ptr) };
    let message = String::from_utf8(message).unwrap();
    assert!(message.contains("no-such-pass"), "{message}");
}

/// Parses the textual IR `text` into a module of `cx`.
fn parse_ir<'cx>(cx: &'cx Context, text: &CStr) -> Module<'cx> {
    let mut out = ptr::null_mut();
    let mut message = ptr::null_mut();
    // SAFETY: `text` is NUL-terminated and outlives the buffer; the name is NUL-terminated.
    let buffer = unsafe {
        sys::create_memory_buffer_with_memory_range(
            text.as_ptr(),
            text.count_bytes(),
            c"ir".as_ptr(),
            1,
        )
    };
    // SAFETY: a live context and buffer; the two outputs are writable.
    let failed =
        unsafe { sys::parse_ir_in_context2(cx.raw(), buffer, &raw mut out, &raw mut message) };
    // SAFETY: the buffer made above, freed once; the reader did not take it.
    unsafe { sys::dispose_memory_buffer(buffer) };
    if failed != 0 {
        // SAFETY: the reader's NUL-terminated message.
        let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        panic!("{text}");
    }
    // SAFETY: the reader's module, of `cx`, handed over.
    unsafe { Module::from_raw(cx, out) }
}

/// The module `text` after the pass pipeline, printed.
fn optimized(text: &CStr) -> String {
    let cx = Context::new();
    let m = parse_ir(&cx, text);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    String::from_utf8(m.print()).unwrap()
}

/// 16-bit reads of a 32-bit vector, each result kept alive by a store or a return.
///
/// Alive, so that no earlier pass of the pipeline removes it: three constant lanes (low half,
/// high half, the last lane), a constant lane beside a variable one (the cast must stay for the
/// variable one), and a cast nothing extracts from.
const READ16: &CStr = c"
define void @constant_lanes(<4 x i32> %v, ptr %out) {
  %c = bitcast <4 x i32> %v to <8 x i16>
  %e0 = extractelement <8 x i16> %c, i32 0
  %e1 = extractelement <8 x i16> %c, i32 1
  %e7 = extractelement <8 x i16> %c, i64 7
  store i16 %e0, ptr %out, align 2
  %p1 = getelementptr i16, ptr %out, i64 1
  store i16 %e1, ptr %p1, align 2
  %p2 = getelementptr i16, ptr %out, i64 2
  store i16 %e7, ptr %p2, align 2
  ret void
}

define i16 @variable_lane(<4 x i32> %v, i32 %i) {
  %c = bitcast <4 x i32> %v to <8 x i16>
  %e3 = extractelement <8 x i16> %c, i32 3
  %ev = extractelement <8 x i16> %c, i32 %i
  %s = add i16 %e3, %ev
  ret i16 %s
}

define <8 x i16> @cast_alone(<4 x i32> %v) {
  %c = bitcast <4 x i32> %v to <8 x i16>
  ret <8 x i16> %c
}
";

const READ16_OPTIMIZED: &str = r#"; ModuleID = 'ir'
source_filename = "ir"

define void @constant_lanes(<4 x i32> %v, ptr %out) local_unnamed_addr {
  %1 = extractelement <4 x i32> %v, i64 0
  %e0.trunc_to_i16 = trunc i32 %1 to i16
  %2 = extractelement <4 x i32> %v, i64 0
  %.lshr161 = lshr i32 %2, 16
  %e1.trunc_to_i16 = trunc i32 %.lshr161 to i16
  %3 = extractelement <4 x i32> %v, i64 3
  %.lshr16 = lshr i32 %3, 16
  %e7.trunc_to_i16 = trunc i32 %.lshr16 to i16
  store i16 %e0.trunc_to_i16, ptr %out, align 2
  %p1 = getelementptr i8, ptr %out, i64 2
  store i16 %e1.trunc_to_i16, ptr %p1, align 2
  %p2 = getelementptr i8, ptr %out, i64 4
  store i16 %e7.trunc_to_i16, ptr %p2, align 2
  ret void
}

define i16 @variable_lane(<4 x i32> %v, i32 %i) local_unnamed_addr {
  %c = bitcast <4 x i32> %v to <8 x i16>
  %1 = extractelement <4 x i32> %v, i64 1
  %.lshr16 = lshr i32 %1, 16
  %e3.trunc_to_i16 = trunc i32 %.lshr16 to i16
  %ev = extractelement <8 x i16> %c, i32 %i
  %s = add i16 %e3.trunc_to_i16, %ev
  ret i16 %s
}

define <8 x i16> @cast_alone(<4 x i32> %v) local_unnamed_addr {
  %c = bitcast <4 x i32> %v to <8 x i16>
  ret <8 x i16> %c
}
"#;

#[test]
fn the_pipeline_lowers_16_bit_reads_of_a_32_bit_vector() {
    assert_eq!(optimized(READ16), READ16_OPTIMIZED);
}

/// Threadgroup memory (address space 3) read after it is written.
///
/// Each load is from an address the pipeline cannot prove equal to the store's: two loads after
/// one store (one barrier, after the store), a second store and its load (a second barrier), a
/// load after a call, a load after a store to other memory, and a load of other memory after a
/// threadgroup store (none for the three).
const BARRIER: &str = "
declare void @opaque()

define void @two_loads_one_store(ptr addrspace(3) %a, ptr addrspace(3) %b, ptr addrspace(3) %c, ptr %out, i32 %x) {
  store i32 %x, ptr addrspace(3) %a, align 4
  %l1 = load i32, ptr addrspace(3) %b, align 4
  %l2 = load i32, ptr addrspace(3) %c, align 4
  %s = add i32 %l1, %l2
  store i32 %s, ptr addrspace(3) %a, align 4
  %l3 = load i32, ptr addrspace(3) %b, align 4
  store i32 %l3, ptr %out, align 4
  ret void
}

define i32 @load_after_a_call(ptr addrspace(3) %b) {
  call void @opaque()
  %l = load i32, ptr addrspace(3) %b, align 4
  ret i32 %l
}

define i32 @load_after_another_store(ptr %p, ptr addrspace(3) %b, i32 %x) {
  store i32 %x, ptr %p, align 4
  %l = load i32, ptr addrspace(3) %b, align 4
  ret i32 %l
}

define i32 @another_load_after_the_store(ptr %p, ptr addrspace(3) %b, i32 %x) {
  store i32 %x, ptr addrspace(3) %b, align 4
  %l = load i32, ptr %p, align 4
  ret i32 %l
}
";

const BARRIER_OPTIMIZED: &str = r#"; ModuleID = 'ir'
source_filename = "ir"

declare void @opaque() local_unnamed_addr

define void @two_loads_one_store(ptr addrspace(3) %a, ptr addrspace(3) %b, ptr addrspace(3) %c, ptr %out, i32 %x) local_unnamed_addr {
  store i32 %x, ptr addrspace(3) %a, align 4
  call void @air.simdgroup.barrier(i32 2, i32 1)
  %l1 = load i32, ptr addrspace(3) %b, align 4
  %l2 = load i32, ptr addrspace(3) %c, align 4
  %s = add i32 %l2, %l1
  store i32 %s, ptr addrspace(3) %a, align 4
  call void @air.simdgroup.barrier(i32 2, i32 1)
  %l3 = load i32, ptr addrspace(3) %b, align 4
  store i32 %l3, ptr %out, align 4
  ret void
}

define i32 @load_after_a_call(ptr addrspace(3) %b) local_unnamed_addr {
  call void @opaque()
  %l = load i32, ptr addrspace(3) %b, align 4
  ret i32 %l
}

define i32 @load_after_another_store(ptr %p, ptr addrspace(3) %b, i32 %x) local_unnamed_addr {
  store i32 %x, ptr %p, align 4
  %l = load i32, ptr addrspace(3) %b, align 4
  ret i32 %l
}

define i32 @another_load_after_the_store(ptr %p, ptr addrspace(3) %b, i32 %x) local_unnamed_addr {
  store i32 %x, ptr addrspace(3) %b, align 4
  %l = load i32, ptr %p, align 4
  ret i32 %l
}

; Function Attrs: convergent nounwind willreturn
declare void @air.simdgroup.barrier(i32, i32) #0

attributes #0 = { convergent nounwind willreturn }

!air.kernel = !{!0}

!0 = !{}
"#;

#[test]
fn the_pipeline_fences_threadgroup_stores_a_kernel_reads_back() {
    let kernel = CString::new(format!("{BARRIER}\n!air.kernel = !{{!0}}\n!0 = !{{}}\n")).unwrap();
    assert_eq!(optimized(&kernel), BARRIER_OPTIMIZED);
}

#[test]
fn the_pipeline_fences_nothing_outside_a_kernel() {
    let plain = CString::new(BARRIER).unwrap();
    let printed = optimized(&plain);
    assert!(printed.contains("@two_loads_one_store"), "{printed}");
    assert!(!printed.contains("air.simdgroup.barrier"), "{printed}");
}

/// A kernel whose threadgroup load nothing wrote before is left alone.
///
/// The load's `MemorySSA` definition is the function's entry, which has no instruction. DXMT's
/// pass dereferenced that null and crashed; the load is skipped.
#[test]
fn the_pipeline_skips_a_threadgroup_load_nothing_wrote_before() {
    let printed = optimized(
        c"
define i32 @first_load(ptr addrspace(3) %b) {
  %l = load i32, ptr addrspace(3) %b, align 4
  ret i32 %l
}

!air.kernel = !{!0}
!0 = !{}
",
    );
    assert!(
        printed.contains("load i32, ptr addrspace(3) %b"),
        "{printed}"
    );
    assert!(!printed.contains("air.simdgroup.barrier"), "{printed}");
}

/// The first attribute group of `printed`, without its braces.
fn first_attribute_group(printed: &str) -> &str {
    let (_, rest) = printed.split_once("attributes #0 = { ").expect(printed);
    rest.split_once(" }").expect(printed).0
}

#[test]
fn memory_attributes_print_as_llvm_23_writes_them() {
    // Rows of four: the location mask's selector (all, argument memory, inaccessible memory, both),
    // each with `ModRefInfo` none, read, write, read-write.
    let expected = [
        "memory(none)",
        "memory(read)",
        "memory(write)",
        "memory(readwrite)",
        "memory(none)",
        "memory(argmem: read)",
        "memory(argmem: write)",
        "memory(argmem: readwrite)",
        "memory(none)",
        "memory(inaccessiblemem: read)",
        "memory(inaccessiblemem: write)",
        "memory(inaccessiblemem: readwrite)",
        "memory(none)",
        "memory(argmem: read, inaccessiblemem: read)",
        "memory(argmem: write, inaccessiblemem: write)",
        "memory(argmem: readwrite, inaccessiblemem: readwrite)",
    ];
    let printed: Vec<String> = (0..16)
        .map(|row: u32| {
            let cx = Context::new();
            let m = Module::new(&cx, c"m");
            let tcx = cx.tcx();
            let f = ok(m.add_function(b"f", tcx.function(tcx.void(), &[], false)));
            let attribute = ok(cx.memory_attribute(row / 4, row % 4));
            // SAFETY: a function of this context and an attribute of it.
            unsafe {
                sys::add_attribute_at_index(
                    f.val().raw(),
                    sys::ATTRIBUTE_FUNCTION_INDEX,
                    attribute,
                );
            };
            let text = String::from_utf8(m.print()).unwrap();
            first_attribute_group(&text).to_owned()
        })
        .collect();
    assert_eq!(printed, expected);
}

#[test]
fn a_set_up_module_carries_sdk_version_15_0() {
    let cx = Context::new();
    let m = initialize(&cx, c"m");
    let printed = String::from_utf8(m.print()).unwrap();
    assert!(
        printed.contains("!{i32 2, !\"SDK Version\", [2 x i32] [i32 15, i32 0]}"),
        "{printed}"
    );
}

#[test]
fn pipeline_wave3_parses_and_hoists_loop_invariant_load() {
    assert!(wave3_opt_enabled());
    let printed_pipe = printed_pipeline(PIPELINE_WAVE3);
    assert!(printed_pipe.contains("gvn"), "{printed_pipe}");
    assert!(printed_pipe.contains("licm"), "{printed_pipe}");
    assert!(printed_pipe.contains("adce"), "{printed_pipe}");

    let ir = c"
@const_buf = internal addrspace(2) constant i32 42, align 4

define i32 @hoist_loop_load(ptr addrspace(2) readonly %p, i32 %n) {
entry:
  br label %loop

loop:
  %i = phi i32 [ 0, %entry ], [ %next, %loop ]
  %acc = phi i32 [ 0, %entry ], [ %sum, %loop ]
  %inv = load i32, ptr addrspace(2) %p, align 4, !invariant.load !0
  %c = load i32, ptr addrspace(2) @const_buf, align 4
  %v = add i32 %inv, %c
  %sum = add i32 %acc, %v
  %next = add i32 %i, 1
  %cond = icmp slt i32 %next, %n
  br i1 %cond, label %loop, label %exit

exit:
  ret i32 %sum
}

!0 = !{}
";
    let printed = optimized(ir);
    let (_, body) = printed.split_once("define i32 @hoist_loop_load").unwrap();
    let (pre_loop, after_loop) = body.split_once("loop:").expect(body);
    assert!(
        pre_loop.contains("load i32, ptr addrspace(2) %p"),
        "expected invariant load hoisted to preheader:\n{printed}"
    );
    let (loop_body, _) = after_loop.split_once("exit:").expect(after_loop);
    assert!(
        !loop_body.contains("load i32"),
        "expected no load remaining inside loop body:\n{printed}"
    );
}

#[test]
fn pipeline_wave3_unrolls_bounded_loop_and_promotes_alloca() {
    assert!(wave3_opt_enabled());
    let printed_pipe = printed_pipeline(PIPELINE_WAVE3);
    assert!(printed_pipe.contains("loop-unroll"), "{printed_pipe}");
    assert!(printed_pipe.contains("sroa"), "{printed_pipe}");

    let ir = c"
define float @sum_arr(float %x) {
entry:
  %arr = alloca [8 x float], align 4
  br label %init

init:
  %i = phi i32 [ 0, %entry ], [ %i.next, %init ]
  %fi = sitofp i32 %i to float
  %v = fadd float %x, %fi
  %p0 = getelementptr [8 x float], ptr %arr, i32 0, i32 %i
  store float %v, ptr %p0, align 4
  %i.next = add nuw nsw i32 %i, 1
  %cond0 = icmp ult i32 %i.next, 8
  br i1 %cond0, label %init, label %sum_loop

sum_loop:
  %j = phi i32 [ 0, %init ], [ %j.next, %sum_loop ]
  %acc = phi float [ 0.0, %init ], [ %acc.next, %sum_loop ]
  %p1 = getelementptr [8 x float], ptr %arr, i32 0, i32 %j
  %el = load float, ptr %p1, align 4
  %acc.next = fadd float %acc, %el
  %j.next = add nuw nsw i32 %j, 1
  %cond1 = icmp ult i32 %j.next, 8
  br i1 %cond1, label %sum_loop, label %exit

exit:
  ret float %acc.next
}
";
    let printed = optimized(ir);
    let (_, body) = printed.split_once("define float @sum_arr").unwrap();
    assert!(
        !body.contains("alloca"),
        "expected bounded loop unroll + post-unroll sroa to eliminate stack alloca:\n{printed}"
    );
}

#[test]
fn pipeline_wave3_cse_invariant_addrspace2_load_across_uav_store() {
    let ir = c"
define float @cse_across_uav_store(ptr addrspace(2) readonly %cb, ptr addrspace(1) %uav) {
entry:
  %a = load float, ptr addrspace(2) %cb, align 4, !invariant.load !0
  store float %a, ptr addrspace(1) %uav, align 4
  %b = load float, ptr addrspace(2) %cb, align 4, !invariant.load !0
  %sum = fadd float %a, %b
  ret float %sum
}

!0 = !{}
";
    let printed = optimized(ir);
    let (_, body) = printed
        .split_once("define float @cse_across_uav_store")
        .unwrap();
    assert_eq!(
        body.matches("load float, ptr addrspace(2) %cb").count(),
        1,
        "expected GVN to deduplicate !invariant.load across addrspace(1) store:\n{printed}"
    );
}

#[test]
fn optimize_strips_post_opt_hint_intrinsics_and_passes_air_writer() {
    let cx = Context::new();
    let ir = c"
declare void @llvm.assume(i1 noundef)
declare void @llvm.experimental.noalias.scope.decl(metadata)
declare void @llvm.unused.hint()

define float @unrolled_with_unreachable_exit(ptr addrspace(1) %buf, i32 %n) {
entry:
  br label %loop

loop:
  %i = phi i32 [ 0, %entry ], [ %next, %cont ]
  %acc = phi float [ 0.0, %entry ], [ %sum, %cont ]
  call void @llvm.experimental.noalias.scope.decl(metadata !0)
  %ok = icmp ult i32 %i, %n
  br i1 %ok, label %cont, label %dead

cont:
  %p = getelementptr float, ptr addrspace(1) %buf, i32 %i
  %v = load float, ptr addrspace(1) %p, align 4
  %sum = fadd float %acc, %v
  %next = add nuw nsw i32 %i, 1
  %more = icmp ult i32 %next, 4
  br i1 %more, label %loop, label %exit

dead:
  unreachable

exit:
  ret float %sum
}

!0 = !{!1}
!1 = distinct !{!1, !2}
!2 = distinct !{!2}
";
    let m = parse_ir(&cx, ir);
    super::set_up(&m);
    ok(optimize(&m));
    let printed = String::from_utf8(m.print()).unwrap();
    assert!(!printed.contains("llvm.assume"), "{printed}");
    assert!(
        !printed.contains("llvm.experimental.noalias.scope.decl"),
        "{printed}"
    );
    assert!(!printed.contains("llvm.unused.hint"), "{printed}");
    let _written = ok(crate::writer::write(&m, &[]));
}

#[test]
fn pipeline_wave3_promotes_small_alloca_with_byte_gep_loop_and_dynamic_store() {
    assert!(wave3_opt_enabled());
    let printed_pipe = printed_pipeline(PIPELINE_WAVE3);
    assert!(
        printed_pipe.contains("air::PromoteSmallAllocaPass"),
        "{printed_pipe}"
    );

    let ir = c"
define float @loop_byte_gep_5_floats(float %a0, float %a1, float %a2, float %a3, float %a4, i64 %n) {
entry:
  %a = alloca [5 x float], align 4
  store float %a0, ptr %a, align 4
  %p1 = getelementptr [5 x float], ptr %a, i64 0, i64 1
  store float %a1, ptr %p1, align 4
  %p2 = getelementptr [5 x float], ptr %a, i64 0, i64 2
  store float %a2, ptr %p2, align 4
  %p3 = getelementptr [5 x float], ptr %a, i64 0, i64 3
  store float %a3, ptr %p3, align 4
  %p4 = getelementptr [5 x float], ptr %a, i64 0, i64 4
  store float %a4, ptr %p4, align 4
  %has = icmp ugt i64 %n, 0
  br i1 %has, label %loop, label %exit

loop:
  %idx = phi i64 [ 0, %entry ], [ %next, %loop ]
  %acc = phi float [ 0.0, %entry ], [ %sum, %loop ]
  %elem_ptr = getelementptr [4 x i8], ptr %a, i64 %idx
  %val = load float, ptr %elem_ptr, align 4
  %sum = fadd float %acc, %val
  %next = add nuw i64 %idx, 1
  %cond = icmp ult i64 %next, %n
  br i1 %cond, label %loop, label %exit

exit:
  %res = phi float [ 0.0, %entry ], [ %sum, %loop ]
  ret float %res
}

define i32 @dyn_store_and_load_4_i32(i32 %a0, i32 %a1, i32 %a2, i32 %a3, i32 %v, i64 %wi, i64 %ri) {
entry:
  %arr = alloca [4 x i32], align 4
  store i32 %a0, ptr %arr, align 4
  %p1 = getelementptr [4 x i32], ptr %arr, i64 0, i64 1
  store i32 %a1, ptr %p1, align 4
  %p2 = getelementptr [4 x i32], ptr %arr, i64 0, i64 2
  store i32 %a2, ptr %p2, align 4
  %p3 = getelementptr [4 x i32], ptr %arr, i64 0, i64 3
  store i32 %a3, ptr %p3, align 4
  %wp = getelementptr [4 x i32], ptr %arr, i64 0, i64 %wi
  store i32 %v, ptr %wp, align 4
  %rp = getelementptr [4 x i32], ptr %arr, i64 0, i64 %ri
  %out = load i32, ptr %rp, align 4
  ret i32 %out
}
";
    let cx = Context::new();
    let m = parse_ir(&cx, ir);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    let printed = String::from_utf8(m.print()).unwrap();
    assert!(
        !printed.contains("alloca"),
        "expected PromoteSmallAllocaPass + SROA to eliminate all allocas:\n{printed}"
    );
}

#[test]
fn pipeline_wave3_promotes_up_to_16_elements_and_respects_expansion_cap() {
    use core::fmt::Write as _;

    assert!(wave3_opt_enabled());

    let mut ir_text = String::from(
        "
define float @dyn_9_floats(i64 %idx) {
entry:
  %a = alloca [9 x float], align 4
",
    );
    for i in 0..9 {
        let _ = write!(
            ir_text,
            "  %p{i} = getelementptr [9 x float], ptr %a, i64 0, i64 {i}\n\
             \x20 store float 1.0, ptr %p{i}, align 4\n"
        );
    }
    ir_text.push_str(
        "  %dp = getelementptr [9 x float], ptr %a, i64 0, i64 %idx
  %v = load float, ptr %dp, align 4
  ret float %v
}

define i32 @dyn_16_i32(i32 %v, i64 %wi, i64 %ri) {
entry:
  %arr = alloca [16 x i32], align 4
",
    );
    for i in 0..16 {
        let _ = write!(
            ir_text,
            "  %q{i} = getelementptr [16 x i32], ptr %arr, i64 0, i64 {i}\n\
             \x20 store i32 {i}, ptr %q{i}, align 4\n"
        );
    }
    ir_text.push_str(
        "  %wp = getelementptr [16 x i32], ptr %arr, i64 0, i64 %wi
  store i32 %v, ptr %wp, align 4
  %rp = getelementptr [16 x i32], ptr %arr, i64 0, i64 %ri
  %out = load i32, ptr %rp, align 4
  ret i32 %out
}

define float @too_large_17_floats(i64 %idx) {
entry:
  %big = alloca [17 x float], align 4
  %p0 = getelementptr [17 x float], ptr %big, i64 0, i64 0
  store float 1.0, ptr %p0, align 4
  %dp = getelementptr [17 x float], ptr %big, i64 0, i64 %idx
  %v = load float, ptr %dp, align 4
  ret float %v
}

define float @expansion_cap_9_floats(i64 %wi, i64 %ri) {
entry:
  %cap = alloca [9 x float], align 4
  %p0 = getelementptr [9 x float], ptr %cap, i64 0, i64 0
  store float 1.0, ptr %p0, align 4
",
    );
    let mut sum_acc = String::from("1.0");
    for i in 0..15 {
        let _ = write!(
            ir_text,
            "  %wp{i} = getelementptr [9 x float], ptr %cap, i64 0, i64 %wi\n\
             \x20 store float {sum_acc}, ptr %wp{i}, align 4\n"
        );
        if i < 14 {
            let _ = write!(
                ir_text,
                "  %rp{i} = getelementptr [9 x float], ptr %cap, i64 0, i64 %ri\n\
                 \x20 %v{i} = load float, ptr %rp{i}, align 4\n\
                 \x20 %s{i} = fadd float {sum_acc}, %v{i}\n"
            );
            sum_acc = format!("%s{i}");
        }
    }
    let _ = writeln!(ir_text, "  ret float {sum_acc}\n}}");

    let c_ir = std::ffi::CString::new(ir_text).unwrap();
    let cx = Context::new();
    let m = parse_ir(&cx, &c_ir);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");

    let printed = String::from_utf8(m.print()).unwrap();
    let fn_body = |name: &str| -> &str {
        let start = printed.find(name).unwrap();
        let rest = &printed[start..];
        let end = rest.find("\n}\n").unwrap();
        &rest[..end]
    };

    assert!(!fn_body("@dyn_9_floats").contains("alloca"), "{printed}");
    assert!(!fn_body("@dyn_16_i32").contains("alloca"), "{printed}");
    assert!(
        fn_body("@too_large_17_floats").contains("alloca [17 x float]"),
        "{printed}"
    );
    assert!(
        fn_body("@expansion_cap_9_floats").contains("alloca [9 x float]"),
        "{printed}"
    );
}

#[test]
fn pipeline_wave3_legalizes_i1_vector_bitcasts() {
    assert!(wave3_opt_enabled());
    let printed_pipe = printed_pipeline(PIPELINE_WAVE3);
    assert!(
        printed_pipe.contains("air::LegalizeI1VectorBitcastPass"),
        "{printed_pipe}"
    );

    let ir = c"
define i32 @vec_float_i1_extracts(<4 x float> %v, i32 %lane) {
entry:
  %bits = bitcast <4 x float> %v to <128 x i1>
  %c = extractelement <128 x i1> %bits, i32 37
  %d = extractelement <128 x i1> %bits, i32 %lane
  %cz = zext i1 %c to i32
  %dz = zext i1 %d to i32
  %sum = add i32 %cz, %dz
  ret i32 %sum
}

define i32 @scalar_i32_and_f32_i1_extracts(i32 %s, float %f, i32 %lane) {
entry:
  %sbits = bitcast i32 %s to <32 x i1>
  %sc = extractelement <32 x i1> %sbits, i32 7
  %sd = extractelement <32 x i1> %sbits, i32 %lane
  %fbits = bitcast float %f to <32 x i1>
  %fc = extractelement <32 x i1> %fbits, i32 31
  %fd = extractelement <32 x i1> %fbits, i32 %lane
  %s0 = zext i1 %sc to i32
  %s1 = zext i1 %sd to i32
  %f0 = zext i1 %fc to i32
  %f1 = zext i1 %fd to i32
  %a = add i32 %s0, %s1
  %b = add i32 %f0, %f1
  %total = add i32 %a, %b
  ret i32 %total
}
";
    let cx = Context::new();
    let m = parse_ir(&cx, ir);
    super::set_up(&m);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    let printed = String::from_utf8(m.print()).unwrap();
    assert!(!printed.contains("to <128 x i1>"), "{printed}");
    assert!(!printed.contains("to <32 x i1>"), "{printed}");
    let _written = ok(writer::write(&m, &[]));
}

#[test]
fn pipeline_wave3_lowers_fast_math_intrinsics() {
    assert!(wave3_opt_enabled());
    let printed_pipe = printed_pipeline(PIPELINE_WAVE3);
    assert!(
        printed_pipe.contains("air::LowerFastMathIntrinsicsPass"),
        "{printed_pipe}"
    );
    assert!(
        printed_pipe.contains("instcombine<max-iterations=2;no-verify-fixpoint>,reassociate,"),
        "{printed_pipe}"
    );

    let ir = c"
define float @fast_div_f32(float %a, float %b) {
  %q = fdiv nsz arcp float %a, %b
  ret float %q
}

define <4 x float> @fast_div_v4f32(<4 x float> %a, <4 x float> %b) {
  %q = fdiv nsz arcp <4 x float> %a, %b
  ret <4 x float> %q
}

define half @half_div_untouched(half %a, half %b) {
  %q = fdiv nsz arcp half %a, %b
  ret half %q
}

define float @precise_div_untouched(float %a, float %b) {
  %q = fdiv nsz float %a, %b
  ret float %q
}

define float @fma_fadd_lhs_rhs(float %x, float %y, float %z, float %w) {
  %m0 = fmul contract float %x, %y
  %a0 = fadd contract float %m0, %z
  %m1 = fmul contract float %a0, %w
  %a1 = fadd contract float %z, %m1
  ret float %a1
}

define float @fma_fsub_both(float %x, float %y, float %z, float %w) {
  %m0 = fmul contract float %x, %y
  %s0 = fsub contract float %m0, %z
  %m1 = fmul contract float %x, %w
  %s1 = fsub contract float %s0, %m1
  ret float %s1
}

define half @fma_f16(half %x, half %y, half %z) {
  %m = fmul contract half %x, %y
  %a = fadd contract half %m, %z
  ret half %a
}

define float @precise_and_multiuse_untouched(float %x, float %y, float %z) {
  %m_multi = fmul contract float %x, %y
  %a_multi = fadd contract float %m_multi, %z
  %m_no_contract = fmul float %x, %z
  %a_no_contract = fadd contract float %m_no_contract, %y
  %m_add_precise = fmul contract float %y, %z
  %a_add_precise = fadd float %m_add_precise, %x
  %sum0 = fadd float %m_multi, %a_multi
  %sum1 = fadd float %a_no_contract, %a_add_precise
  %out = fadd float %sum0, %sum1
  ret float %out
}
";
    let cx = Context::new();
    let m = parse_ir(&cx, ir);
    super::set_up(&m);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    let printed = String::from_utf8(m.print()).unwrap();
    let fn_body = |name: &str| -> &str {
        let start = printed.find(name).unwrap();
        let rest = &printed[start..];
        let end = rest.find("\n}\n").unwrap();
        &rest[..end]
    };

    assert!(
        fn_body("@fast_div_f32").contains("fdiv nsz arcp float %a, %b"),
        "{printed}"
    );
    assert!(
        fn_body("@fast_div_v4f32").contains("fdiv nsz arcp <4 x float> %a, %b"),
        "{printed}"
    );
    assert!(
        fn_body("@half_div_untouched").contains("fdiv nsz arcp half %a, %b"),
        "{printed}"
    );
    assert!(!printed.contains("air.fast_divide"), "{printed}");
    assert!(
        fn_body("@precise_div_untouched").contains("fdiv nsz float %a, %b"),
        "{printed}"
    );

    let fma_add = fn_body("@fma_fadd_lhs_rhs");
    assert_eq!(fma_add.matches("@air.fma.f32(").count(), 2, "{fma_add}");
    assert!(!fma_add.contains("fmul "), "{fma_add}");
    assert!(!fma_add.contains("fadd "), "{fma_add}");

    let fma_sub = fn_body("@fma_fsub_both");
    assert_eq!(fma_sub.matches("@air.fma.f32(").count(), 2, "{fma_sub}");
    assert!(!fma_sub.contains("fmul "), "{fma_sub}");
    assert!(!fma_sub.contains("fsub "), "{fma_sub}");
    assert!(fma_sub.contains("fneg contract float"), "{fma_sub}");

    assert!(
        fn_body("@fma_f16").contains("call contract half @air.fma.f16(half %x, half %y, half %z)"),
        "{printed}"
    );

    let untouched = fn_body("@precise_and_multiuse_untouched");
    assert!(!untouched.contains("@air.fma"), "{untouched}");
    assert_eq!(untouched.matches("fmul ").count(), 3, "{untouched}");

    let _written = ok(writer::write(&m, &[]));
}

#[test]
fn pipeline_wave3_lowers_position_nsz_afn_deterministically_and_fdiv_reciprocals() {
    assert!(wave3_opt_enabled());
    let ir = c"
define float @pos_single_use_fma(float %x, float %y, float %z) {
  %m = fmul nsz afn float %x, %y
  %a = fadd nsz afn float %m, %z
  ret float %a
}

define { float, float } @pos_multi_use_fma(float %x, float %y, float %z, float %w) {
  %m = fmul nsz afn float %x, %y
  %a = fadd nsz afn float %m, %z
  %v = fadd reassoc nsz arcp contract afn float %m, %w
  %r0 = insertvalue { float, float } poison, float %a, 0
  %r1 = insertvalue { float, float } %r0, float %v, 1
  ret { float, float } %r1
}

define float @pos_fsub_multi_use(float %x, float %y, float %z) {
  %m = fmul nsz afn float %x, %y
  %s = fsub nsz afn float %z, %m
  %r = fadd float %m, %s
  ret float %r
}

define half @pos_f16_multi_use(half %x, half %y, half %z) {
  %m = fmul nsz afn half %x, %y
  %a = fadd nsz afn half %m, %z
  %r = fadd half %m, %a
  ret half %r
}

define float @pos_fdiv_const_into_fma(float %x, float %z) {
  %d = fdiv nsz afn float %x, 65535.0
  %a = fadd nsz afn float %d, %z
  ret float %a
}

define <4 x float> @pos_fdiv_const_vec(<4 x float> %x) {
  %d = fdiv nsz afn <4 x float> %x, <float 2.0, float 4.0, float -8.0, float 16.0>
  ret <4 x float> %d
}

define <2 x half> @pos_fdiv_const_v2f16(<2 x half> %x) {
  %d = fdiv nsz afn <2 x half> %x, <half 2.0, half 4.0>
  ret <2 x half> %d
}

define float @pos_fdiv_dynamic_gains_arcp(float %x, float %y) {
  %d = fdiv nsz afn float %x, %y
  ret float %d
}

define float @pos_fdiv_zero_and_subnormal_recip_no_fmul(float %x, float %y) {
  %d0 = fdiv nsz afn float %x, 0.0
  %d1 = fdiv nsz afn float %y, 0x47EFFFFFE0000000
  %s = fadd float %d0, %d1
  ret float %s
}

define half @pos_fdiv_f16_subnormal_recip_no_fmul(half %x) {
  %d = fdiv nsz afn half %x, 0xH7BFF
  ret half %d
}

define float @precise_all_untouched(float %x, float %y, float %z) {
  %d0 = fdiv float %x, 65535.0
  %d1 = fdiv float %d0, %y
  %m = fmul float %d1, %y
  %a = fadd float %m, %z
  ret float %a
}
";
    let cx = Context::new();
    let m = parse_ir(&cx, ir);
    super::set_up(&m);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    let printed = String::from_utf8(m.print()).unwrap();
    let fn_body = |name: &str| -> &str {
        let start = printed.find(name).unwrap();
        let rest = &printed[start..];
        let end = rest.find("\n}\n").unwrap();
        &rest[..end]
    };

    // 1. Single-use and multi-use `nsz afn` both fuse the position output identically via `@air.fma.f32`.
    let single = fn_body("@pos_single_use_fma");
    assert!(
        single.contains("call nsz afn float @air.fma.f32(float %x, float %y, float %z)"),
        "{single}"
    );
    assert!(!single.contains("fmul "), "{single}");
    let multi = fn_body("@pos_multi_use_fma");
    assert!(
        multi.contains("call nsz afn float @air.fma.f32(float %x, float %y, float %z)"),
        "{multi}"
    );
    assert!(
        multi.contains("fmul nsz afn float %x, %y"),
        "shared fmul must remain alive for varying user:\n{multi}"
    );

    // 2. `fsub` and `half` multi-use `nsz afn` also fuse.
    let fsub_multi = fn_body("@pos_fsub_multi_use");
    assert!(fsub_multi.contains("@air.fma.f32("), "{fsub_multi}");
    assert!(fsub_multi.contains("fneg nsz afn float %x"), "{fsub_multi}");
    let f16_multi = fn_body("@pos_f16_multi_use");
    assert!(
        f16_multi.contains("call nsz afn half @air.fma.f16(half %x, half %y, half %z)"),
        "{f16_multi}"
    );

    // 3. `fdiv nsz afn` by 65535.0 turns into reciprocal `fmul` and fuses into `@air.fma.f32`.
    let div_fma = fn_body("@pos_fdiv_const_into_fma");
    assert!(!div_fma.contains("fdiv "), "{div_fma}");
    assert!(
        div_fma.contains("call nsz afn float @air.fma.f32(float %x, float "),
        "{div_fma}"
    );

    // 4. Constant vector divisors convert to `fmul` with reciprocals.
    let div_vec = fn_body("@pos_fdiv_const_vec");
    assert!(!div_vec.contains("fdiv "), "{div_vec}");
    assert!(
        div_vec.contains("fmul nsz afn <4 x float> %x, <float 5.000000e-01, float 2.500000e-01, float -1.250000e-01, float 6.250000e-02>"),
        "{div_vec}"
    );
    let div_v2f16 = fn_body("@pos_fdiv_const_v2f16");
    assert!(!div_v2f16.contains("fdiv "), "{div_v2f16}");
    assert!(
        div_v2f16.contains("fmul nsz afn <2 x half> %x, <half 5.000000e-01, half 2.500000e-01>"),
        "{div_v2f16}"
    );

    // 5. Dynamic `fdiv nsz afn` gains `arcp` only (no `reassoc`, no `contract`).
    let dyn_div = fn_body("@pos_fdiv_dynamic_gains_arcp");
    assert!(
        dyn_div.contains("fdiv nsz arcp afn float %x, %y"),
        "{dyn_div}"
    );
    assert!(!dyn_div.contains("reassoc"), "{dyn_div}");
    assert!(!dyn_div.contains("contract"), "{dyn_div}");

    // 6. Zero / subnormal-reciprocal constants stay `fdiv` and gain `arcp` (never `fmul`).
    let subn = fn_body("@pos_fdiv_zero_and_subnormal_recip_no_fmul");
    assert!(!subn.contains("fmul "), "{subn}");
    assert_eq!(subn.matches("fdiv nsz arcp afn float").count(), 2, "{subn}");
    let f16_subn = fn_body("@pos_fdiv_f16_subnormal_recip_no_fmul");
    assert!(!f16_subn.contains("fmul "), "{f16_subn}");
    assert!(
        f16_subn.contains("fdiv nsz arcp afn half %x,"),
        "{f16_subn}"
    );

    // 7. Precise (`fmf == 0`) ops remain untouched.
    let prec = fn_body("@precise_all_untouched");
    assert!(!prec.contains("@air.fma"), "{prec}");
    assert!(!prec.contains("arcp"), "{prec}");
    assert_eq!(prec.matches("fdiv float").count(), 2, "{prec}");

    let _written = ok(writer::write(&m, &[]));
}

#[test]
fn lower_fast_math_hoists_shared_arcp_fdiv_and_contracts_all_add_sub_multi_use() {
    let ir = c"
define <3 x float> @hoist_shared_arcp_vec3(float %a, float %b, float %c, float %d, float %e) {
  %da = fdiv nsz arcp afn float %a, %d
  %db = fdiv arcp afn float %b, %d
  %dc = fdiv nsz arcp float %c, %d
  %add_fma = fadd contract float %dc, %e
  %v0 = insertelement <3 x float> poison, float %da, i64 0
  %v1 = insertelement <3 x float> %v0, float %db, i64 1
  %v2 = insertelement <3 x float> %v1, float %add_fma, i64 2
  ret <3 x float> %v2
}

define { <2 x half>, <2 x half> } @hoist_shared_arcp_v2f16(<2 x half> %x, <2 x half> %y, <2 x half> %d) {
  %dx = fdiv nsz arcp afn <2 x half> %x, %d
  %dy = fdiv arcp <2 x half> %y, %d
  %r0 = insertvalue { <2 x half>, <2 x half> } poison, <2 x half> %dx, 0
  %r1 = insertvalue { <2 x half>, <2 x half> } %r0, <2 x half> %dy, 1
  ret { <2 x half>, <2 x half> } %r1
}

define float @hoist_skips_one_num_and_precise_fdiv(float %a, float %b, float %d) {
  %rcp_already = fdiv arcp float 1.0, %d
  %prec = fdiv arcp float %a, %d, !dx.precise !0
  %only_one = fdiv arcp float %b, %d
  %s0 = fadd float %rcp_already, %prec
  %s1 = fadd float %s0, %only_one
  ret float %s1
}

define float @multi_use_2_to_4_all_add_sub_contract(float %x, float %y, float %c0, float %c1, float %c2, float %c3) {
  %m = fmul contract float %x, %y
  %u0 = fadd contract float %m, %c0
  %u1 = fsub contract float %m, %c1
  %u2 = fsub contract float %c2, %m
  %u3 = fadd contract float %c3, %m
  %s0 = fadd float %u0, %u1
  %s1 = fadd float %u2, %u3
  %out = fadd float %s0, %s1
  ret float %out
}

define float @multi_use_mixed_or_over4_or_self_stays_fmul(float %x, float %y, float %c0, float %c1, float %c2, float %c3, float %c4) {
  %m_mixed = fmul contract float %x, %y
  %ma = fadd contract float %m_mixed, %c0
  %mb = fmul contract float %m_mixed, %c1
  %msum = fadd float %ma, %mb

  %m5 = fmul contract float %x, %c0
  %a0 = fadd contract float %m5, %c0
  %a1 = fadd contract float %m5, %c1
  %a2 = fadd contract float %m5, %c2
  %a3 = fadd contract float %m5, %c3
  %a4 = fadd contract float %m5, %c4
  %s5a = fadd float %a0, %a1
  %s5b = fadd float %a2, %a3
  %s5c = fadd float %s5a, %s5b
  %s5d = fadd float %s5c, %a4

  %m_self = fmul contract float %y, %c1
  %self_add = fadd contract float %m_self, %m_self

  %m_prec = fmul contract float %x, %c2
  %p0 = fadd contract float %m_prec, %c0
  %p1 = fadd contract float %m_prec, %c1, !dx.precise !0
  %sp = fadd float %p0, %p1

  %t0 = fadd float %msum, %s5d
  %t1 = fadd float %self_add, %sp
  %out = fadd float %t0, %t1
  ret float %out
}

!0 = !{}
";
    let cx = Context::new();
    let m = parse_ir(&cx, ir);
    super::set_up(&m);
    ok(optimize(&m));
    assert_eq!(verify(&m), "");
    let printed = String::from_utf8(m.print()).unwrap();
    let fn_body = |name: &str| -> &str {
        let start = printed.find(name).unwrap();
        let rest = &printed[start..];
        let end = rest.find("\n}\n").unwrap();
        &rest[..end]
    };

    assert!(!printed.contains("air.fast_divide"), "{printed}");

    // 1. Shared dynamic denominator hoists 1.0/%d with intersected FMF | arcp + 3 fmuls.
    let vec3 = fn_body("@hoist_shared_arcp_vec3");
    assert_eq!(vec3.matches("fdiv ").count(), 1, "{vec3}");
    assert!(
        vec3.contains("fdiv arcp float 1.000000e+00, %d"),
        "intersected FMF across {{nsz arcp afn, arcp afn, nsz arcp}} must be arcp:\n{vec3}"
    );
    assert_eq!(vec3.matches("fmul ").count(), 3, "{vec3}");

    // 2. Half vector shared denominator hoists cleanly.
    let v2f16 = fn_body("@hoist_shared_arcp_v2f16");
    assert_eq!(v2f16.matches("fdiv ").count(), 1, "{v2f16}");
    assert!(
        v2f16.contains("fdiv arcp <2 x half> splat (half 1.000000e+00), %d")
            || v2f16.contains("fdiv arcp <2 x half> <half 1.000000e+00, half 1.000000e+00>, %d"),
        "{v2f16}"
    );
    assert_eq!(v2f16.matches("fmul ").count(), 2, "{v2f16}");

    // 3. 1.0 numerator and !dx.precise ops do not participate, leaving K=1 dynamic fdiv untouched.
    let skips = fn_body("@hoist_skips_one_num_and_precise_fdiv");
    assert_eq!(skips.matches("fdiv ").count(), 3, "{skips}");
    assert!(!skips.contains("fmul "), "{skips}");

    // 4. 4-use all-add/sub contractable fmul contracts all 4 uses to @air.fma.f32 and erases fmul.
    let multi4 = fn_body("@multi_use_2_to_4_all_add_sub_contract");
    assert_eq!(multi4.matches("@air.fma.f32(").count(), 4, "{multi4}");
    assert!(
        !multi4.contains("fmul "),
        "dead fmul must be erased:\n{multi4}"
    );

    // 5. Mixed non-add/sub user, >4 uses, self-add (m+m), and !dx.precise user never contract.
    let untouched = fn_body("@multi_use_mixed_or_over4_or_self_stays_fmul");
    assert!(!untouched.contains("@air.fma"), "{untouched}");
    assert_eq!(untouched.matches("fmul ").count(), 5, "{untouched}");

    let _written = ok(writer::write(&m, &[]));
}
