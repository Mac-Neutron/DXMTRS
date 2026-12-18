//! The DXIL converter: concurrent compiles, a static global's name and the 64-bit atomics.
//!
//! The corpus itself is compared with the C++'s by the lane runs of `dxil-translate` (C1, C2,
//! C3, C8, C11, with the root signatures the tool gives them); these pin what a lane run cannot
//! see.

use airconv_ir::{
    container::{self, Container, fourcc},
    dxil_part, metallib,
};

use super::{convert, move_constants_to_constant_space, rebuilt};
use crate::{
    abi::ArgChain,
    api::Error,
    entry::{compile, initialize},
    llvm::{Builder, Context, sys},
    module,
    shader::Shader,
    writer,
};

/// The value of `result`, or a panic showing the error's text (`Error` has no `Debug`).
fn ok<T>(result: Result<T, Error>) -> T {
    result.unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(e.text())))
}

/// `cache.cs.dxil` initialized once and compiled on eight threads at once (Review Focus 2).
///
/// D3D12's workers may compile one shader handle concurrently: every metallib equals the one a
/// single compile makes.
#[test]
fn compile_on_eight_threads_matches_one() {
    let bytes = include_bytes!("../../../ir/tests/data/cache.cs.dxil");
    // SAFETY: no reflection is asked for.
    let shader = ok(unsafe { initialize(bytes, core::ptr::null_mut()) });
    let compile_once = || {
        // SAFETY: a null chain is the empty one.
        let args = unsafe { ArgChain::walk(core::ptr::null()) };
        ok(compile(&shader, &args, c"main"))
    };
    let single = compile_once();
    let shared = std::thread::scope(|s| {
        let mut threads = Vec::new();
        for _ in 0..8 {
            threads.push(s.spawn(compile_once));
        }
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(shared.iter().all(|metallib| *metallib == single));
    // A compute function, its bindings (none without a root signature) in a metallib.
    let (bitcode, entries) = metallib::parse(&single).unwrap();
    assert_eq!(entries.len(), 1);
    let cx = Context::new();
    let text =
        String::from_utf8(ok(module::parse(&cx, &bitcode, b"", b"", module::Layout::Keep)).print())
            .unwrap();
    assert!(text.contains("!air.kernel"));
}

/// A mutable static's name reaches the error as its bytes, not as UTF-8 (P15).
#[test]
fn static_global_name_keeps_its_bytes() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"shader.air");
    let i32_ty = cx.tcx().int(32);
    // SAFETY: a live module, a type of its context and a NUL-terminated name.
    let global = unsafe {
        sys::add_global_in_address_space(m.raw(), cx.tcx().lower(i32_ty), c"".as_ptr(), 0)
    };
    let name = b"g\xff";
    // SAFETY: the global just made; the name holds its length.
    unsafe { sys::set_value_name2(global, name.as_ptr().cast(), name.len()) };
    // SAFETY: as above; a constant of its value type.
    unsafe { sys::set_initializer(global, cx.const_int(i32_ty, 7, false).raw()) };
    let Err(error) = move_constants_to_constant_space(&m) else {
        panic!("a mutable static moved");
    };
    assert_eq!(
        error.text(),
        b"DXIL: static (non-const) global g\xff not supported"
    );
}

/// 64-bit groupshared atomics (`gsatomic64.dxil`) lower on LLVM 23's opaque pointers (P4).
#[test]
fn groupshared64_atomics_lower_on_opaque_pointers() {
    let bytes = include_bytes!("../../../ir/tests/data/gsatomic64.dxil");
    // SAFETY: no reflection is asked for.
    let shader = ok(unsafe { initialize(bytes, core::ptr::null_mut()) });
    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    let metallib = ok(compile(&shader, &args, c"main"));
    let (bitcode, entries) = metallib::parse(&metallib).unwrap();
    assert_eq!(entries.len(), 1);
    let cx = Context::new();
    let text =
        String::from_utf8(ok(module::parse(&cx, &bitcode, b"", b"", module::Layout::Keep)).print())
            .unwrap();
    assert!(text.contains("!air.kernel"), "{text}");
    assert!(!text.contains("atomicrmw"), "{text}");
    assert!(
        !text
            .lines()
            .any(|l| l.contains("cmpxchg") && l.contains("i64")),
        "{text}"
    );
}

/// Every 64-bit texel atomic's write (`atomic64typed.dxil`) is built on its section's read.
///
/// So the write can't overtake the read: an Exchange's value doesn't depend on the read, Metal's
/// texture fence orders only a write before a later read, and a read before a later write to the
/// same texel was measured unordered (its old came back as its own new value about once in 50
/// dispatches). The read is of the write's texel, and no lock acquire (a `cmpxchg`) lies between.
#[test]
fn texel64_atomic_writes_depend_on_their_read() {
    let bytes = include_bytes!("../../../ir/tests/data/atomic64typed.dxil");
    // SAFETY: no reflection is asked for.
    let shader = ok(unsafe { initialize(bytes, core::ptr::null_mut()) });
    // The lock table comes with a root signature: RTS0 1.0, one table of t0-t6, u0-u14 and b0
    // (range type, count, base, space, offset).
    let mut rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 3, 44];
    rts0.extend([0, 7, 0, 0, 0, 1, 15, 0, 0, 7, 2, 1, 0, 0, 22]);
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let container = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = crate::abi::Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: crate::abi::SM50_SHADER_ROOT_SIGNATURE,
        bytecode: container.as_ptr().cast(),
        bytecode_length: container.len(),
    };
    // SAFETY: a chain of one node, which outlives it, as is its bytecode.
    // SAFETY: a chain of one node, which outlives it, as is its bytecode.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let metallib = ok(compile(&shader, &args, c"main"));
    let (bitcode, _) = metallib::parse(&metallib).unwrap();
    let cx = Context::new();
    let text =
        String::from_utf8(ok(module::parse(&cx, &bitcode, b"", b"", module::Layout::Keep)).print())
            .unwrap();
    let lines: Vec<&str> = text.lines().collect();
    // `%name` -> (its line, its definition).
    let defs: rustc_hash::FxHashMap<&str, (usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| l.trim_start().split_once(" = ").map(|(n, d)| (n, (i, d))))
        .filter(|(name, _)| name.starts_with('%'))
        .collect();
    let writes: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i].contains("call void @air.write_texture_2d"))
        .collect();
    assert!(!writes.is_empty(), "{text}");
    for at in writes {
        let write = lines[at];
        // (handle, coordinate, texel, ...)
        let wargs = call_args(write);
        // The texel's lane .z (which an R32G32 write ignores), traced back through
        // insertelement, shufflevector and extractvalue: it must be a texture read's.
        let (mut value, mut lane) = (last(wargs[2]), 2);
        let (read_at, read) = loop {
            let &(_, def) = defs
                .get(value)
                .unwrap_or_else(|| panic!("{write}: lane {lane} is the constant {value}"));
            let ops = operands(def);
            if def.starts_with("insertelement") {
                let index: usize = last(ops[2])
                    .parse()
                    .unwrap_or_else(|_| panic!("{write}: {def} inserts at a variable index"));
                assert_ne!(index, lane, "{write}: lane {lane} inserted by {def}");
                value = last(ops[0]);
            } else if def.starts_with("shufflevector") {
                let mask: Vec<u32> = ops[2]
                    .trim_start_matches("<4 x i32> <")
                    .trim_end_matches('>')
                    .split(", ")
                    .map(|m| last(m).parse().unwrap())
                    .collect();
                let m = mask[lane];
                (value, lane) = (last(ops[usize::from(m >= 4)]), (m % 4) as usize);
            } else if def.starts_with("extractvalue") {
                break defs.get(last(ops[0])).copied().unwrap_or((0, ""));
            } else {
                panic!("{write}: lane {lane} comes from {value} = {def}");
            }
        };
        assert!(read.contains("@air.read_texture_2d"), "{write}: {read}");
        assert_eq!(
            call_args(read)[1],
            wargs[1],
            "{write} reads another texel: {read}"
        );
        assert!(
            read_at < at && !lines[read_at..at].iter().any(|l| l.contains("cmpxchg")),
            "{write}: its read {read} is of another lock section"
        );
    }
}

/// An instruction's operands, split at the commas outside `<>`, `{}` and `()`.
fn operands(def: &str) -> Vec<&str> {
    split_top(def.split_once(' ').map_or("", |(_, b)| b))
}

/// A call's arguments: inside the parentheses after its callee.
fn call_args(call: &str) -> Vec<&str> {
    let after = &call[call.find('@').unwrap_or(0)..];
    let open = after.find('(').unwrap_or_else(|| panic!("{call}"));
    let mut depth = 0i32;
    let close = after[open..]
        .char_indices()
        .find(|&(_, c)| {
            depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            depth == 0
        })
        .map_or(after.len(), |(i, _)| open + i);
    split_top(&after[open + 1..close])
}

/// `s` split at the commas outside `<>`, `{}` and `()`, each part trimmed.
fn split_top(s: &str) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (Vec::new(), 0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '<' | '{' | '(' => depth += 1,
            '>' | '}' | ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[from..].trim());
    out
}

/// An operand's last token: its value without its type.
fn last(operand: &str) -> &str {
    operand.rsplit(' ').next().unwrap_or(operand)
}

/// DXC's `.hca` pattern (`buffers.dxil`) retargets and erases a no-op bitcast.
#[test]
fn hca_noop_bitcast_is_retargeted_not_rebuilt() {
    let bytes = include_bytes!("../../../ir/tests/data/buffers.dxil");
    let container = Container::parse(bytes).unwrap();
    let part = dxil_part::find(&container).unwrap().unwrap();
    let raw_cx = Context::new();
    let raw_m = ok(module::parse(
        &raw_cx,
        part.bitcode,
        b"dxil",
        b"DXIL: can't read the bitcode: ",
        module::Layout::Dxil,
    ));
    // SAFETY: a live module and NUL-terminated names.
    let hca0 = unsafe { sys::get_named_global(raw_m.raw(), c"kNeighbor.i.0.hca".as_ptr()) };
    assert!(!hca0.is_null());
    // SAFETY: as above.
    let main_fn = unsafe { sys::get_named_function(raw_m.raw(), c"main".as_ptr()) };
    // Slot 125 of `@main` is the reader's dead `bitcast ptr %10 to ptr` instruction from
    // `llvm.lifetime.start.p0i8`; point it at `@kNeighbor.i.0.hca` so `retarget` sees
    // `bitcast ptr @kNeighbor.i.0.hca to ptr`.
    let dead_cast = crate::dxil::probe::local_slot(main_fn, 125);
    assert!(!dead_cast.is_null());
    // SAFETY: `dead_cast` is a `BitCastInst` of the module.
    assert!(!unsafe { sys::is_a_bit_cast_inst(dead_cast) }.is_null());
    // SAFETY: `dead_cast` has operand 0 of type `ptr`, matching `hca0`.
    unsafe { sys::set_operand(dead_cast, 0, hca0) };
    let before_text = String::from_utf8(raw_m.print()).unwrap();
    assert!(
        before_text.contains("bitcast ptr @kNeighbor.i.0.hca to ptr"),
        "{before_text}"
    );
    ok(move_constants_to_constant_space(&raw_m));
    let moved_text = String::from_utf8(raw_m.print()).unwrap();
    assert!(
        moved_text.contains("@kNeighbor.i.0.hca = internal addrspace(2) constant [4 x i32]"),
        "{moved_text}"
    );
    assert!(
        moved_text.contains("@kNeighbor.i.1.hca = internal addrspace(2) constant [4 x i32]"),
        "{moved_text}"
    );
    assert!(
        !moved_text.contains("bitcast ptr @kNeighbor"),
        "{moved_text}"
    );
    assert_eq!(
        moved_text
            .lines()
            .filter(|l| l.contains(" = load ") && l.contains(", ptr addrspace(2) "))
            .count(),
        4,
        "{moved_text}"
    );

    // SAFETY: no reflection is asked for.
    let shader = ok(unsafe { initialize(bytes, core::ptr::null_mut()) });
    let Shader::Dxil(dxil) = &shader else {
        panic!("expected a DXIL shader");
    };
    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    let conv_cx = Context::new();
    let conv_m = ok(convert(&dxil.ir, b"main", &conv_cx, &args));
    let metallib = ok(writer::write(&conv_m, &[]));
    let (bitcode, entries) = metallib::parse(&metallib).unwrap();
    assert_eq!(entries.len(), 1);
    let out_cx = Context::new();
    let out_text = String::from_utf8(
        ok(module::parse(
            &out_cx,
            &bitcode,
            b"",
            b"",
            module::Layout::Keep,
        ))
        .print(),
    )
    .unwrap();
    assert!(
        out_text.contains("@kNeighbor.i.0.hca = internal addrspace(2) constant [4 x i32]"),
        "{out_text}"
    );
    assert!(
        out_text.contains("@kNeighbor.i.1.hca = internal addrspace(2) constant [4 x i32]"),
        "{out_text}"
    );
    assert_eq!(
        out_text
            .lines()
            .filter(|l| l.contains(" = load ") && l.contains(", ptr addrspace(2) "))
            .count(),
        4,
        "{out_text}"
    );
}

/// `rebuilt` refuses a builder closure that folds to its `freeze` placeholder.
#[test]
fn rebuilt_refuses_a_folded_cast() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"shader.air");
    let tcx = cx.tcx();
    let i32_ty = tcx.int(32);
    let fn_ty = tcx.function(tcx.void(), &[], false);
    let f = ok(m.add_function(b"f", fn_ty));
    let bb = f.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);
    let old = b.ret_void();
    let to = cx.const_int(i32_ty, 7, false);
    let Err(err) = rebuilt(&cx, old.raw(), to.raw(), |_, placeholder| placeholder) else {
        panic!("a folded cast was accepted");
    };
    assert!(
        String::from_utf8_lossy(err.text()).contains("placeholder"),
        "{}",
        String::from_utf8_lossy(err.text())
    );
    let text = String::from_utf8(m.print()).unwrap();
    assert!(text.contains("freeze i32 7"), "{text}");
    assert!(text.contains("ret void"), "{text}");
}

#[test]
fn standalone_convert_rejects_hull_and_domain() {
    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::dxil::{
        initialize::DxilShader,
        signature::Io,
        types::{EntryInfo, shader_kind},
    };

    let cx = Context::new();
    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    for kind in [shader_kind::HULL, shader_kind::DOMAIN] {
        let shader = DxilShader {
            program_type: kind,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io: Io::default(),
            bitcode: Vec::new(),
            entry: EntryInfo {
                kind,
                ..EntryInfo::default()
            },
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        };
        let Err(err) = convert(&shader, b"main", &cx, &args) else {
            panic!("expected linked-stage refusal for kind {kind}");
        };
        assert_eq!(
            err.text(),
            b"DXIL: geometry, hull and domain shaders compile only with their linked stage"
        );
    }
}

#[test]
fn tessellation_hull_and_domain_compile_end_to_end() {
    use std::collections::BTreeSet;

    use airconv_ir::{
        metallib::FunctionKind,
        shader_info::{Declarations, ShaderFlags, ShaderInfo},
        tokens::tessellator,
    };

    use super::{convert_tessellation_domain, convert_tessellation_hull};
    use crate::{
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, op, semantic_kind, shader_kind},
        },
        entry::{compile_domain, compile_hull},
        llvm::Module,
        shader::{Dxil, EntryView},
    };

    let empty_view = |stage| EntryView {
        is_dxil: true,
        stage,
        inputs: Vec::new(),
        outputs: Vec::new(),
        resources: Vec::new(),
        _names: Vec::new(),
        _semantic_indices: Box::new([]),
    };

    let build_bitcode = |build: &dyn Fn(&Context, &Module<'_>)| -> Vec<u8> {
        let cx = Context::new();
        let m = Module::new(&cx, c"dxil_src");
        build(&cx, &m);
        let ml = ok(writer::write(&m, &[]));
        metallib::parse(&ml).unwrap().0
    };

    let sig_el = |id, name: &[u8], kind, rows, cols, start: (i32, i32)| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: (0..rows).collect(),
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows,
        cols,
        start_row: start.0,
        start_col: start.1,
    };

    // Vertex shader writing SV_Position.x at output 0.
    let vertex_bc = build_bitcode(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let bb = vs_fn.append_block(cx, c"entry").unwrap();
        let b = Builder::new(cx);
        b.position_at_end(bb);
        let _ = b.call(
            store_out,
            &[
                cx.const_int(i32_ty, u64::from(op::STORE_OUTPUT), false),
                cx.const_int(i32_ty, 0, false),
                cx.const_int(i32_ty, 0, false),
                cx.const_int(i8_ty, 0, false),
                cx.const_real(f32_ty, 1.0),
            ],
        );
        b.ret_void();
    });
    let vertex_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        outputs: vec![sig_el(
            0,
            b"SV_Position",
            semantic_kind::POSITION,
            1,
            4,
            (0, 0),
        )],
        ..EntryInfo::default()
    };
    let mut vertex_io = Io::default();
    ok(vertex_io.add_signature_handlers(
        &vertex_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let vertex_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::VERTEX,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io: vertex_io,
            bitcode: vertex_bc,
            entry: vertex_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::VERTEX),
    });

    // Helper for building both non-passthrough and passthrough DXIL hull shaders.
    let make_hs = |with_cp: bool| -> Shader {
        let hull_bc = build_bitcode(&|cx, m| {
            let tcx = cx.tcx();
            let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
            let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
            let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
            let store_pc = ok(m.add_function(
                b"dx.op.storePatchConstant.f32",
                tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
            ));
            let b = Builder::new(cx);
            if with_cp {
                let store_out = ok(m.add_function(
                    b"dx.op.storeOutput.f32",
                    tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
                ));
                let cp_fn = ok(m.add_function(b"hsmain", tcx.function(tcx.void(), &[], false)));
                b.position_at_end(cp_fn.append_block(cx, c"entry").unwrap());
                let _ = b.call(
                    store_out,
                    &[
                        c32(op::STORE_OUTPUT),
                        c32(0),
                        c32(0),
                        c8(0),
                        cx.const_real(f32_ty, 2.0),
                    ],
                );
                b.ret_void();
            }
            let pcf_fn = ok(m.add_function(b"pcf", tcx.function(tcx.void(), &[], false)));
            b.position_at_end(pcf_fn.append_block(cx, c"entry").unwrap());
            for row in 0..3 {
                let _ = b.call(
                    store_pc,
                    &[
                        c32(op::STORE_PATCH_CONSTANT),
                        c32(0),
                        c32(row),
                        c8(0),
                        cx.const_real(f32_ty, 4.0),
                    ],
                );
            }
            b.ret_void();
        });
        let hull_entry = EntryInfo {
            kind: shader_kind::HULL,
            sm_major: 6,
            sm_minor: 0,
            name: if with_cp {
                b"hsmain".to_vec()
            } else {
                Vec::new()
            },
            hs_patch_constant_name: b"pcf".to_vec(),
            hs_input_control_point_count: 3,
            hs_output_control_point_count: 3,
            tess_domain: tessellator::DOMAIN_TRI,
            hs_partitioning: tessellator::PARTITIONING_INTEGER,
            hs_output_primitive: tessellator::OUTPUT_TRIANGLE_CW,
            hs_max_tess_factor: 16.0,
            inputs: vec![sig_el(
                0,
                b"SV_Position",
                semantic_kind::POSITION,
                1,
                4,
                (0, 0),
            )],
            outputs: vec![sig_el(
                0,
                b"SV_Position",
                semantic_kind::POSITION,
                1,
                4,
                (0, 0),
            )],
            patch_constants: vec![sig_el(
                0,
                b"SV_TessFactor",
                semantic_kind::TESS_FACTOR,
                3,
                1,
                (0, 0),
            )],
            ..EntryInfo::default()
        };
        let mut hull_io = Io::default();
        ok(hull_io.add_signature_handlers(
            &hull_entry,
            &BTreeSet::new(),
            &BTreeSet::new(),
            false,
            false,
        ));
        let mut hull_info = ShaderInfo::default();
        hull_info
            .flags
            .insert(ShaderFlags::NO_CONTROL_POINT_PHASE_PASSTHROUGH);
        let hull_decls = Declarations {
            tessellation_domain: tessellator::DOMAIN_TRI,
            tessellation_partition: tessellator::PARTITIONING_INTEGER,
            tessellator_output_primitive: tessellator::OUTPUT_TRIANGLE_CW,
            max_tessellation_factor: 16.0,
            input_control_point_count: 3,
            output_control_point_count: 3,
            hull_maximum_threads_per_patch: 3,
            ..Declarations::default()
        };
        Shader::Dxil(Dxil {
            ir: DxilShader {
                program_type: shader_kind::HULL,
                info: hull_info,
                decls: hull_decls,
                io: hull_io,
                bitcode: hull_bc,
                entry: hull_entry,
                lane_index_arg: u32::MAX,
                lane_count_arg: u32::MAX,
                include_helper_lanes: false,
                quads_2d: false,
                gs_locks: 0,
                capture_hash: 0,
                writes_uav: false,
                writes_buffer_uav: false,
                vs_reads_texture_bit: 0,
                ps_non_target_effect_bit: 0,
                ps_row_effect_deps: 0,
            },
            entry: empty_view(shader_kind::HULL),
        })
    };

    let hs_cp = make_hs(true);
    let hs_passthrough = make_hs(false);

    // Domain shader reading domainLocation.x + patch constant, writing SV_Position + SV_ClipDistance.
    let domain_bc = build_bitcode(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let dom_loc = ok(m.add_function(
            b"dx.op.domainLocation.f32",
            tcx.function(f32_ty, &[i32_ty, i8_ty], false),
        ));
        let load_pc = ok(m.add_function(
            b"dx.op.loadPatchConstant.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty], false),
        ));
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let ds_fn = ok(m.add_function(b"dsmain", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);
        b.position_at_end(ds_fn.append_block(cx, c"entry").unwrap());
        let u = b.call(dom_loc, &[c32(op::DOMAIN_LOCATION), c8(0)]);
        let pc = b.call(
            load_pc,
            &[c32(op::LOAD_PATCH_CONSTANT), c32(0), c32(0), c8(0)],
        );
        let sum = b.fadd(u, pc);
        let _ = b.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), sum],
        );
        let _ = b.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(1), c32(0), c8(0), u],
        );
        b.ret_void();
    });
    let domain_entry = EntryInfo {
        kind: shader_kind::DOMAIN,
        sm_major: 6,
        sm_minor: 0,
        name: b"dsmain".to_vec(),
        tess_domain: tessellator::DOMAIN_TRI,
        ds_input_control_point_count: 3,
        outputs: vec![
            sig_el(0, b"SV_Position", semantic_kind::POSITION, 1, 4, (0, 0)),
            sig_el(
                1,
                b"SV_ClipDistance",
                semantic_kind::CLIP_DISTANCE,
                1,
                1,
                (1, 0),
            ),
        ],
        patch_constants: vec![sig_el(
            0,
            b"SV_TessFactor",
            semantic_kind::TESS_FACTOR,
            3,
            1,
            (0, 0),
        )],
        ..EntryInfo::default()
    };
    let mut domain_io = Io::default();
    ok(domain_io.add_signature_handlers(
        &domain_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let domain_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::DOMAIN,
            info: ShaderInfo::default(),
            decls: Declarations {
                tessellation_domain: tessellator::DOMAIN_TRI,
                ..Declarations::default()
            },
            io: domain_io,
            bitcode: domain_bc,
            entry: domain_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::DOMAIN),
    });

    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };

    // Non-passthrough HS emits cp_start guard, pcf_start guard, and threadgroup barriers.
    let hull_cx = Context::new();
    let hull_m = ok(convert_tessellation_hull(
        &vertex_shader,
        &hs_cp,
        b"hull_obj",
        &hull_cx,
        &args,
    ));
    let hull_ir = String::from_utf8(hull_m.print()).unwrap();
    assert!(hull_ir.contains("hs_cp_start:"), "{hull_ir}");
    assert!(hull_ir.contains("hs_pcf_start:"), "{hull_ir}");
    assert!(hull_ir.contains("call void @air.wg.barrier("), "{hull_ir}");
    assert!(hull_ir.contains("!air.object"), "{hull_ir}");
    assert!(hull_ir.contains("%payload = type <{"), "{hull_ir}");
    assert!(
        hull_ir.contains("air.max_mesh_work_groups\", i32 96"),
        "{hull_ir}"
    );

    // Passthrough HS still emits hs_cp_start guard + semantic copy before hs_pcf_start.
    let pass_cx = Context::new();
    let pass_m = ok(convert_tessellation_hull(
        &vertex_shader,
        &hs_passthrough,
        b"hull_pass",
        &pass_cx,
        &args,
    ));
    let pass_ir = String::from_utf8(pass_m.print()).unwrap();
    assert!(pass_ir.contains("hs_cp_start:"), "{pass_ir}");
    assert!(pass_ir.contains("hs_cp_copy:"), "{pass_ir}");
    assert!(pass_ir.contains("hs_pcf_start:"), "{pass_ir}");

    // Domain converter emits air.mesh and clip-distance/vertex outputs.
    let dom_cx = Context::new();
    let dom_m = ok(convert_tessellation_domain(
        &domain_shader,
        &hs_cp,
        b"dom_mesh",
        &dom_cx,
        &args,
    ));
    let dom_ir = String::from_utf8(dom_m.print()).unwrap();
    assert!(dom_ir.contains("!air.mesh"), "{dom_ir}");
    assert!(dom_ir.contains("@air.set_clip_distance_mesh("), "{dom_ir}");
    assert!(
        dom_ir.contains("@air.set_vertex_data_mesh.v4f32("),
        "{dom_ir}"
    );

    // Full entry compile_hull / compile_domain round-trip into valid metallibs.
    let hull_ml = ok(compile_hull(&vertex_shader, &hs_cp, &args, c"hull_obj"));
    let (_, hull_entries) = metallib::parse(&hull_ml).unwrap();
    assert_eq!(hull_entries.len(), 1);
    assert!(matches!(hull_entries[0].kind, FunctionKind::Object));

    let dom_ml = ok(compile_domain(&hs_cp, &domain_shader, &args, c"dom_mesh"));
    let (_, dom_entries) = metallib::parse(&dom_ml).unwrap();
    assert_eq!(dom_entries.len(), 1);
    assert!(matches!(dom_entries[0].kind, FunctionKind::Mesh));
}

#[test]
fn tessellation_relinks_custom_patch_constant_passthrough_and_wave_inputs() {
    use std::collections::BTreeSet;

    use airconv_ir::{
        shader_info::{Declarations, ShaderFlags, ShaderInfo},
        tokens::tessellator,
    };

    use super::{convert_tessellation_domain, convert_tessellation_hull};
    use crate::{
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, op, semantic_kind, shader_kind},
        },
        llvm::Module,
        shader::{Dxil, EntryView},
    };

    let empty_view = |stage| EntryView {
        is_dxil: true,
        stage,
        inputs: Vec::new(),
        outputs: Vec::new(),
        resources: Vec::new(),
        _names: Vec::new(),
        _semantic_indices: Box::new([]),
    };
    let build_bc = |build: &dyn Fn(&Context, &Module<'_>)| -> Vec<u8> {
        let cx = Context::new();
        let m = Module::new(&cx, c"dxil_src");
        build(&cx, &m);
        let ml = ok(writer::write(&m, &[]));
        metallib::parse(&ml).unwrap().0
    };
    let sig_el = |id, name: &[u8], kind, rows, cols, start: (i32, i32)| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: (0..rows).collect(),
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows,
        cols,
        start_row: start.0,
        start_col: start.1,
    };

    // 1) VS uses WaveGetLaneIndex (index 0 in VS) and outputs SV_Position at row 0 only
    //    (max_vertex_output = 1 < max_hull_output = 2).
    let vertex_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let lane_fn = ok(m.add_function(
            b"dx.op.waveGetLaneIndex.i32",
            tcx.function(i32_ty, &[i32_ty], false),
        ));
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);
        b.position_at_end(vs_fn.append_block(cx, c"entry").unwrap());
        let lane = b.call(
            lane_fn,
            &[cx.const_int(i32_ty, u64::from(op::WAVE_GET_LANE_INDEX), false)],
        );
        let lane_f = b.uitofp(lane, f32_ty);
        let _ = b.call(
            store_out,
            &[
                cx.const_int(i32_ty, u64::from(op::STORE_OUTPUT), false),
                cx.const_int(i32_ty, 0, false),
                cx.const_int(i32_ty, 0, false),
                cx.const_int(i8_ty, 0, false),
                lane_f,
            ],
        );
        b.ret_void();
    });
    let vertex_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        outputs: vec![sig_el(
            0,
            b"SV_Position",
            semantic_kind::POSITION,
            1,
            4,
            (0, 0),
        )],
        ..EntryInfo::default()
    };
    let mut vertex_io = Io::default();
    ok(vertex_io.add_signature_handlers(
        &vertex_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let vs_ops = BTreeSet::from([op::WAVE_GET_LANE_INDEX]);
    let (vs_lane_idx, vs_lane_cnt) = vertex_io.add_wave_inputs(&vs_ops, shader_kind::VERTEX);
    let vertex_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::VERTEX,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io: vertex_io,
            bitcode: vertex_bc,
            entry: vertex_entry,
            lane_index_arg: vs_lane_idx,
            lane_count_arg: vs_lane_cnt,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::VERTEX),
    });

    // 2) Pass-through HS places SV_Position at output row 1 (max_hull_output = 2 > max_vertex_output),
    //    uses WaveGetLaneCount in PCF, reads output control point via LOAD_OUTPUT_CONTROL_POINT,
    //    and writes custom patch constant PATCHDATA at row 4.
    let hull_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let cnt_fn = ok(m.add_function(
            b"dx.op.waveGetLaneCount.i32",
            tcx.function(i32_ty, &[i32_ty], false),
        ));
        let load_ocp = ok(m.add_function(
            b"dx.op.loadOutputControlPoint.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        ));
        let store_pc = ok(m.add_function(
            b"dx.op.storePatchConstant.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let pcf_fn = ok(m.add_function(b"pcf", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);
        b.position_at_end(pcf_fn.append_block(cx, c"entry").unwrap());
        let lane_cnt = b.call(cnt_fn, &[c32(op::WAVE_GET_LANE_COUNT)]);
        let ocp_val = b.call(
            load_ocp,
            &[
                c32(op::LOAD_OUTPUT_CONTROL_POINT),
                c32(0),
                c32(0),
                c8(0),
                c32(1),
            ],
        );
        let combined = b.fadd(ocp_val, b.uitofp(lane_cnt, f32_ty));
        for row in 0..3 {
            let _ = b.call(
                store_pc,
                &[
                    c32(op::STORE_PATCH_CONSTANT),
                    c32(0),
                    c32(row),
                    c8(0),
                    cx.const_real(f32_ty, 4.0),
                ],
            );
        }
        let _ = b.call(
            store_pc,
            &[
                c32(op::STORE_PATCH_CONSTANT),
                c32(1),
                c32(0),
                c8(0),
                combined,
            ],
        );
        b.ret_void();
    });
    let hull_entry = EntryInfo {
        kind: shader_kind::HULL,
        sm_major: 6,
        sm_minor: 0,
        name: Vec::new(),
        hs_patch_constant_name: b"pcf".to_vec(),
        hs_input_control_point_count: 3,
        hs_output_control_point_count: 3,
        tess_domain: tessellator::DOMAIN_TRI,
        hs_partitioning: tessellator::PARTITIONING_INTEGER,
        hs_output_primitive: tessellator::OUTPUT_TRIANGLE_CW,
        hs_max_tess_factor: 16.0,
        inputs: vec![sig_el(
            0,
            b"SV_Position",
            semantic_kind::POSITION,
            1,
            4,
            (0, 0),
        )],
        outputs: vec![sig_el(
            0,
            b"SV_Position",
            semantic_kind::POSITION,
            1,
            4,
            (1, 0),
        )],
        patch_constants: vec![
            sig_el(
                0,
                b"SV_TessFactor",
                semantic_kind::TESS_FACTOR,
                3,
                1,
                (0, 0),
            ),
            sig_el(1, b"PATCHDATA", semantic_kind::ARBITRARY, 1, 1, (4, 0)),
        ],
        ..EntryInfo::default()
    };
    let mut hull_io = Io::default();
    ok(hull_io.add_signature_handlers(
        &hull_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    // Reverse wave input order in HS alone (ThreadsPerSimdgroup first) to verify remapping.
    let hs_lane_cnt = hull_io
        .func_signature
        .define_input(airconv_ir::binding::FunctionInput::ThreadsPerSimdgroup);
    let mut hull_info = ShaderInfo::default();
    hull_info
        .flags
        .insert(ShaderFlags::NO_CONTROL_POINT_PHASE_PASSTHROUGH);
    hull_info
        .flags
        .insert(ShaderFlags::OUTPUT_CONTROL_POINT_READ);
    let hull_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::HULL,
            info: hull_info,
            decls: Declarations {
                tessellation_domain: tessellator::DOMAIN_TRI,
                tessellation_partition: tessellator::PARTITIONING_INTEGER,
                tessellator_output_primitive: tessellator::OUTPUT_TRIANGLE_CW,
                max_tessellation_factor: 16.0,
                input_control_point_count: 3,
                output_control_point_count: 3,
                hull_maximum_threads_per_patch: 3,
                ..Declarations::default()
            },
            io: hull_io,
            bitcode: hull_bc,
            entry: hull_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: hs_lane_cnt,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::HULL),
    });

    // 3) DS declares ONLY PATCHDATA at row 0 (differing PSG1 from HS row 4).
    let domain_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let load_pc = ok(m.add_function(
            b"dx.op.loadPatchConstant.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty], false),
        ));
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let ds_fn = ok(m.add_function(b"dsmain", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);
        b.position_at_end(ds_fn.append_block(cx, c"entry").unwrap());
        let pc = b.call(
            load_pc,
            &[c32(op::LOAD_PATCH_CONSTANT), c32(0), c32(0), c8(0)],
        );
        let _ = b.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), pc],
        );
        b.ret_void();
    });
    let domain_entry = EntryInfo {
        kind: shader_kind::DOMAIN,
        sm_major: 6,
        sm_minor: 0,
        name: b"dsmain".to_vec(),
        tess_domain: tessellator::DOMAIN_TRI,
        ds_input_control_point_count: 3,
        outputs: vec![sig_el(
            0,
            b"SV_Position",
            semantic_kind::POSITION,
            1,
            4,
            (0, 0),
        )],
        patch_constants: vec![sig_el(
            0,
            b"PATCHDATA",
            semantic_kind::ARBITRARY,
            1,
            1,
            (0, 0),
        )],
        ..EntryInfo::default()
    };
    let mut domain_io = Io::default();
    ok(domain_io.add_signature_handlers(
        &domain_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let domain_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::DOMAIN,
            info: ShaderInfo::default(),
            decls: Declarations {
                tessellation_domain: tessellator::DOMAIN_TRI,
                ..Declarations::default()
            },
            io: domain_io,
            bitcode: domain_bc,
            entry: domain_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::DOMAIN),
    });

    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };

    let hull_cx = Context::new();
    let hull_m = ok(convert_tessellation_hull(
        &vertex_shader,
        &hull_shader,
        b"hull_relink",
        &hull_cx,
        &args,
    ));
    let hull_text = String::from_utf8(hull_m.print()).unwrap();
    // Pass-through copy stores VS row 0 -> HS output row 1, and PCF loads HS output row 1.
    assert!(hull_text.contains("hs_cp_copy:"), "{hull_text}");
    assert!(
        hull_text.contains("@hull_control_point_phase_out"),
        "{hull_text}"
    );
    assert!(
        hull_text.contains("getelementptr [3 x [2 x <4 x i32>]], ptr addrspace(3)"),
        "{hull_text}"
    );
    // VS WaveGetLaneIndex and HS WaveGetLaneCount must bind to distinct merged parameters.
    let uitofp_sources: Vec<_> = hull_text
        .lines()
        .filter_map(|line| line.split_once("uitofp i32 ").map(|(_, rhs)| rhs.trim()))
        .collect();
    assert_eq!(uitofp_sources.len(), 2, "{hull_text}");
    assert_ne!(uitofp_sources[0], uitofp_sources[1], "{hull_text}");

    let dom_cx = Context::new();
    let dom_m = ok(convert_tessellation_domain(
        &domain_shader,
        &hull_shader,
        b"dom_relink",
        &dom_cx,
        &args,
    ));
    let dom_ir = String::from_utf8(dom_m.print()).unwrap();
    // DS allocates 5 patch-constant rows and relinks PATCHDATA from DS row 0 to HS row 4.
    assert!(dom_ir.contains("alloca [5 x <4 x i32>]"), "{dom_ir}");
    assert!(
        dom_ir
            .lines()
            .any(|l| l.contains("getelementptr [5 x <4 x i32>], ptr %")
                && l.contains(", i32 0, i32 4, i32 0")),
        "{dom_ir}"
    );
}

#[test]
fn vs_fast_math_strips_position_slice_and_keeps_uv_fma() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::{
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, op, semantic_kind, shader_kind},
        },
        llvm::{FastMath, Module},
    };

    let fast_all = FastMath::ALLOW_REASSOC
        .with(FastMath::NO_NANS)
        .with(FastMath::NO_INFS)
        .with(FastMath::NO_SIGNED_ZEROS)
        .with(FastMath::ALLOW_RECIPROCAL)
        .with(FastMath::ALLOW_CONTRACT)
        .with(FastMath::APPROX_FUNC);

    let compile_vs = |nested: bool| -> String {
        let mod_name = if nested { c"vs_fm_nested" } else { c"vs_fm" };
        let cx = Context::new();
        let m = Module::new(&cx, mod_name);
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let load_in = ok(m.add_function(
            b"dx.op.loadInput.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        ));
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let entry_bb = vs_fn.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);

        b.position_at_end(entry_bb);
        let in_pos = b.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(0), cx.undef(i32_ty)],
        );
        let in_uv = b.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(1), c32(0), c8(0), cx.undef(i32_ty)],
        );
        let cond_val = {
            let _fm = b.fast_math_guard(fast_all);
            b.fadd(in_pos, cx.const_real(f32_ty, 1.0))
        };
        let cmp = {
            let _fm = b.fast_math_guard(fast_all);
            b.fcmp(sys::REAL_OGT, cond_val, cx.const_real(f32_ty, 0.0))
        };

        if nested {
            let inner_bb = vs_fn.append_block(&cx, c"inner").unwrap();
            let pos_bb = vs_fn.append_block(&cx, c"pos_leaf").unwrap();
            let exit_bb = vs_fn.append_block(&cx, c"exit").unwrap();
            b.cond_br(cmp, inner_bb, exit_bb);

            b.position_at_end(inner_bb);
            let inner_fp = {
                let _fm = b.fast_math_guard(fast_all);
                b.fmul(in_pos, cx.const_real(f32_ty, 2.0))
            };
            let inner_cmp = {
                let _fm = b.fast_math_guard(fast_all);
                b.fcmp(sys::REAL_OGT, inner_fp, cx.const_real(f32_ty, 0.0))
            };
            b.cond_br(inner_cmp, pos_bb, exit_bb);

            b.position_at_end(pos_bb);
            let pos_val = {
                let _fm = b.fast_math_guard(fast_all);
                b.fadd(in_pos, cx.const_real(f32_ty, 3.0))
            };
            let _ = b.call(
                store_out,
                &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), pos_val],
            );
            b.br(exit_bb);

            b.position_at_end(exit_bb);
            let uv_scaled = {
                let _fm = b.fast_math_guard(fast_all);
                b.fdiv(in_uv, cx.const_real(f32_ty, 4.0))
            };
            let _ = b.call(
                store_out,
                &[c32(op::STORE_OUTPUT), c32(1), c32(0), c8(0), uv_scaled],
            );
        } else {
            let then_bb = vs_fn.append_block(&cx, c"then").unwrap();
            let else_bb = vs_fn.append_block(&cx, c"else").unwrap();
            let merge_bb = vs_fn.append_block(&cx, c"merge").unwrap();
            b.cond_br(cmp, then_bb, else_bb);

            b.position_at_end(then_bb);
            let pos_a = {
                let _fm = b.fast_math_guard(fast_all);
                b.fmul(in_pos, cx.const_real(f32_ty, 2.0))
            };
            b.br(merge_bb);

            b.position_at_end(else_bb);
            let pos_b = {
                let _fm = b.fast_math_guard(fast_all);
                b.fdiv(in_pos, cx.const_real(f32_ty, 2.0))
            };
            b.br(merge_bb);

            b.position_at_end(merge_bb);
            let pos_phi = b.phi(f32_ty);
            b.add_incoming(pos_phi, pos_a, then_bb);
            b.add_incoming(pos_phi, pos_b, else_bb);
            let pos_out = {
                let _fm = b.fast_math_guard(fast_all);
                b.fadd(pos_phi, cx.const_real(f32_ty, 3.0))
            };
            let _ = b.call(
                store_out,
                &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), pos_out],
            );
            let uv_scaled = {
                let _fm = b.fast_math_guard(fast_all);
                b.fdiv(in_uv, cx.const_real(f32_ty, 4.0))
            };
            let uv_out = {
                let _fm = b.fast_math_guard(fast_all);
                b.fadd(uv_scaled, cx.const_real(f32_ty, 0.5))
            };
            let _ = b.call(
                store_out,
                &[c32(op::STORE_OUTPUT), c32(1), c32(0), c8(0), uv_out],
            );
        }
        b.ret_void();

        let ml = ok(writer::write(&m, &[]));
        let vs_bc = metallib::parse(&ml).unwrap().0;
        let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
            id,
            name: name.to_vec(),
            semantic_indices: vec![0],
            ty: component_type::F32,
            kind,
            interpolation: 1,
            rows: 1,
            cols: 4,
            start_row,
            start_col: 0,
        };
        let vs_entry = EntryInfo {
            kind: shader_kind::VERTEX,
            sm_major: 6,
            sm_minor: 0,
            name: b"vsmain".to_vec(),
            inputs: vec![
                sig_el(0, b"POSITION", semantic_kind::ARBITRARY, 0),
                sig_el(1, b"TEXCOORD", semantic_kind::ARBITRARY, 1),
            ],
            outputs: vec![
                sig_el(0, b"SV_Position", semantic_kind::POSITION, 0),
                sig_el(1, b"TEXCOORD", semantic_kind::ARBITRARY, 1),
            ],
            ..EntryInfo::default()
        };
        let mut vs_io = Io::default();
        ok(vs_io.add_signature_handlers(
            &vs_entry,
            &BTreeSet::new(),
            &BTreeSet::new(),
            false,
            false,
        ));
        let vs_shader = DxilShader {
            program_type: shader_kind::VERTEX,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io: vs_io,
            bitcode: vs_bc,
            entry: vs_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        };
        // SAFETY: a null chain is the empty one.
        let args = unsafe { ArgChain::walk(core::ptr::null()) };
        let out_cx = Context::new();
        let out_m = ok(convert(&vs_shader, b"vsmain", &out_cx, &args));
        String::from_utf8(out_m.print()).unwrap()
    };

    let assert_uv_div_kept = |ir: &str| {
        // Unrelated TEXCOORD0 math must retain contract + arcp (while stripping nnan/ninf).
        let uv_div_line = ir
            .lines()
            .find(|l| l.contains("fdiv ") && l.contains("4.000000e+00"))
            .expect(ir);
        assert!(uv_div_line.contains("arcp"), "{uv_div_line}");
        assert!(uv_div_line.contains("contract"), "{uv_div_line}");
        assert!(!uv_div_line.contains("nnan"), "{uv_div_line}");
        assert!(!uv_div_line.contains("ninf"), "{uv_div_line}");
    };

    // 1. 1-level diamond + phi + fcmp.
    let ir = compile_vs(false);

    // Position slice (including control-dependent cond_val = fadd ... 1.0) must strip contract/reassoc/arcp.
    let pos_cond_line = ir
        .lines()
        .find(|l| l.contains("fadd ") && l.contains("1.000000e+00"))
        .expect(&ir);
    assert!(!pos_cond_line.contains("contract"), "{pos_cond_line}");
    assert!(!pos_cond_line.contains("reassoc"), "{pos_cond_line}");

    let pos_div_line = ir
        .lines()
        .find(|l| l.contains("fdiv ") && l.contains("2.000000e+00"))
        .expect(&ir);
    assert!(!pos_div_line.contains("arcp"), "{pos_div_line}");
    assert!(!pos_div_line.contains("contract"), "{pos_div_line}");

    // Compare must strip all fast-math flags.
    let fcmp_line = ir.lines().find(|l| l.contains("fcmp ")).expect(&ir);
    assert!(fcmp_line.contains("fcmp ogt float"), "{fcmp_line}");

    assert_uv_div_kept(&ir);

    let uv_add_line = ir
        .lines()
        .find(|l| l.contains("fadd ") && l.contains("5.000000e-01"))
        .expect(&ir);
    assert!(uv_add_line.contains("contract"), "{uv_add_line}");

    // 2. 2-level nested branch: outer and inner control-dependent float ops must both strip reassoc/contract/arcp.
    let nested_ir = compile_vs(true);

    let outer_line = nested_ir
        .lines()
        .find(|l| l.contains("fadd ") && l.contains("1.000000e+00"))
        .expect(&nested_ir);
    assert!(!outer_line.contains("reassoc"), "{outer_line}");
    assert!(!outer_line.contains("contract"), "{outer_line}");
    assert!(!outer_line.contains("arcp"), "{outer_line}");

    let inner_line = nested_ir
        .lines()
        .find(|l| l.contains("fmul ") && l.contains("2.000000e+00"))
        .expect(&nested_ir);
    assert!(!inner_line.contains("reassoc"), "{inner_line}");
    assert!(!inner_line.contains("contract"), "{inner_line}");
    assert!(!inner_line.contains("arcp"), "{inner_line}");

    assert_uv_div_kept(&nested_ir);
}

#[test]
fn vs_without_sv_position_and_non_standalone_vs_strip_all_pre_raster_fast_math() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use super::convert_geometry_pipeline;
    use crate::{
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, op, semantic_kind, shader_kind},
        },
        llvm::{FastMath, Module},
        shader::{Dxil, EntryView, Shader},
    };

    let empty_view = |stage| EntryView {
        is_dxil: true,
        stage,
        inputs: Vec::new(),
        outputs: Vec::new(),
        resources: Vec::new(),
        _names: Vec::new(),
        _semantic_indices: Box::new([]),
    };

    let build_bc = |build: &dyn Fn(&Context, &Module<'_>)| -> Vec<u8> {
        let cx = Context::new();
        let m = Module::new(&cx, c"vs_full_strip");
        build(&cx, &m);
        let ml = ok(writer::write(&m, &[]));
        metallib::parse(&ml).unwrap().0
    };
    let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let fast_all = FastMath::ALLOW_REASSOC
        .with(FastMath::NO_NANS)
        .with(FastMath::NO_INFS)
        .with(FastMath::NO_SIGNED_ZEROS)
        .with(FastMath::ALLOW_RECIPROCAL)
        .with(FastMath::ALLOW_CONTRACT)
        .with(FastMath::APPROX_FUNC);

    let vs_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let load_in = ok(m.add_function(
            b"dx.op.loadInput.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        ));
        let store_out = ok(m.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let bb = vs_fn.append_block(cx, c"entry").unwrap();
        let b = Builder::new(cx);
        b.position_at_end(bb);
        let in_val = b.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(0), cx.undef(i32_ty)],
        );
        let scaled = {
            let _fm = b.fast_math_guard(fast_all);
            b.fdiv(in_val, cx.const_real(f32_ty, 4.0))
        };
        let _ = b.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), scaled],
        );
        b.ret_void();
    });

    // 1. Standalone VS without SV_Position output falls back to full pre-raster strip.
    let no_pos_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0)],
        ..EntryInfo::default()
    };
    let mut no_pos_io = Io::default();
    ok(no_pos_io.add_signature_handlers(
        &no_pos_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let no_pos_shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: no_pos_io,
        bitcode: vs_bc.clone(),
        entry: no_pos_entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };
    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    let cx = Context::new();
    let m = ok(convert(&no_pos_shader, b"vsmain", &cx, &args));
    let ir = String::from_utf8(m.print()).unwrap();
    let div_line = ir
        .lines()
        .find(|l| l.contains("fdiv ") && l.contains("4.000000e+00"))
        .expect(&ir);
    assert!(!div_line.contains("arcp"), "{div_line}");
    assert!(!div_line.contains("contract"), "{div_line}");
    assert!(!div_line.contains("reassoc"), "{div_line}");

    // 2. Non-standalone VS in geometry pipeline (`object = true`) strips full pre-raster even
    // when SV_Position is present in outputs.
    let gs_vs_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![sig_el(0, b"POSITION", semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"SV_Position", semantic_kind::POSITION, 0)],
        ..EntryInfo::default()
    };
    let mut gs_vs_io = Io::default();
    ok(gs_vs_io.add_signature_handlers(
        &gs_vs_entry,
        &BTreeSet::new(),
        &BTreeSet::new(),
        false,
        false,
    ));
    let gs_vs_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::VERTEX,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io: gs_vs_io,
            bitcode: vs_bc,
            entry: gs_vs_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::VERTEX),
    });
    let gs_entry = EntryInfo {
        kind: shader_kind::GEOMETRY,
        sm_major: 6,
        sm_minor: 0,
        name: b"gsmain".to_vec(),
        gs_input_primitive: 1,
        gs_output_topology: 1,
        gs_max_vertex_count: 1,
        inputs: vec![sig_el(0, b"SV_Position", semantic_kind::POSITION, 0)],
        outputs: vec![sig_el(0, b"SV_Position", semantic_kind::POSITION, 0)],
        ..EntryInfo::default()
    };
    let mut gs_io = Io::default();
    ok(gs_io.add_signature_handlers(&gs_entry, &BTreeSet::new(), &BTreeSet::new(), false, false));
    let gs_shader = Shader::Dxil(Dxil {
        ir: DxilShader {
            program_type: shader_kind::GEOMETRY,
            info: ShaderInfo::default(),
            decls: Declarations {
                gs_input_primitive: 1,
                gs_output_topology: 1,
                gs_max_vertex_output: 1,
                ..Declarations::default()
            },
            io: gs_io,
            bitcode: Vec::new(),
            entry: gs_entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        },
        entry: empty_view(shader_kind::GEOMETRY),
    });
    let gs_cx = Context::new();
    let gs_m = ok(convert_geometry_pipeline(
        true,
        &gs_vs_shader,
        &gs_shader,
        b"vs_obj",
        &gs_cx,
        &args,
    ));
    let gs_printed = String::from_utf8(gs_m.print()).unwrap();
    let gs_div = gs_printed
        .lines()
        .find(|l| l.contains("fdiv ") && l.contains("4.000000e+00"))
        .expect(&gs_printed);
    assert!(!gs_div.contains("arcp"), "{gs_div}");
    assert!(!gs_div.contains("contract"), "{gs_div}");
    assert!(!gs_div.contains("reassoc"), "{gs_div}");
}

#[test]
fn non_exiting_branch_component_propagates_control_dependence() {
    use super::position_fast_math_slice;
    use crate::{
        dxil::{lower::walk_blocks, types::op},
        llvm::Module,
    };

    let cx = Context::new();
    let m = Module::new(&cx, c"non_exit_cd");
    let tcx = cx.tcx();
    let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let store_out = ok(m.add_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
    ));
    let f = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[f32_ty], false)));
    let entry_bb = f.append_block(&cx, c"entry").unwrap();
    let loop_a = f.append_block(&cx, c"loop_a").unwrap();
    let loop_b = f.append_block(&cx, c"loop_b").unwrap();
    let exit_bb = f.append_block(&cx, c"exit").unwrap();
    let b = Builder::new(&cx);

    b.position_at_end(entry_bb);
    let p = f.param(tcx, 0).unwrap();
    let cond = b.fcmp(sys::REAL_OGT, p, cx.const_real(f32_ty, 0.0));
    b.cond_br(cond, loop_a, exit_bb);

    b.position_at_end(loop_a);
    b.br(loop_b);

    b.position_at_end(loop_b);
    let _ = b.call(
        store_out,
        &[
            c32(op::STORE_OUTPUT),
            c32(0),
            c32(0),
            c8(0),
            cx.const_real(f32_ty, 1.0),
        ],
    );
    b.br(loop_a);

    b.position_at_end(exit_bb);
    b.ret_void();

    // SAFETY: `f` is a defined function of `m`.
    let blocks: Vec<_> =
        walk_blocks(unsafe { sys::get_first_basic_block(f.val().raw()) }).collect();
    let mut pos_ids = rustc_hash::FxHashSet::default();
    pos_ids.insert(0);
    let slice = position_fast_math_slice(&blocks, &pos_ids);
    assert!(
        slice.contains(&cond.raw()),
        "entry branch condition must be control-dependent for non-exiting loop_b"
    );
}

#[test]
fn compiled_air_sets_denorms_disable_unless_module_uses_f64() {
    use crate::air::metadata::set_denorms_disable;

    let bytes = include_bytes!("../../../ir/tests/data/cache.cs.dxil");
    // SAFETY: no reflection is asked for.
    let shader = ok(unsafe { initialize(bytes, core::ptr::null_mut()) });
    // SAFETY: a null chain is the empty one.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    let compiled = ok(compile(&shader, &args, c"main"));
    let (bitcode, _) = metallib::parse(&compiled).unwrap();
    let cx = Context::new();
    let m = ok(module::parse(
        &cx,
        &bitcode,
        b"compiled.air",
        b"dxil:",
        module::Layout::Keep,
    ));
    let ir = String::from_utf8(m.print()).unwrap();
    assert!(
        ir.contains("air.compile_options") && ir.contains("air.compile.denorms_disable"),
        "expected !air.compile_options denorms_disable in compiled FP32 metallib:\n{ir}"
    );
    assert!(
        !ir.contains("air.compile.fast_math_enable"),
        "must never enable fast_math_enable:\n{ir}"
    );

    // Modules containing double (f64) must not receive denorms_disable.
    let f64_mod = module::initialize(&cx, c"with_f64.air");
    let f64_ty = cx.tcx().double();
    let _ = ok(f64_mod.add_function(b"use_f64", cx.tcx().function(f64_ty, &[f64_ty], false)));
    set_denorms_disable(&f64_mod);
    let f64_ir = String::from_utf8(f64_mod.print()).unwrap();
    assert!(
        !f64_ir.contains("air.compile.denorms_disable"),
        "modules with f64 must not set denorms_disable:\n{f64_ir}"
    );
}

#[test]
fn convert_pixel_strips_dead_inputs_sets_early_depth_stencil_and_cse_loads() {
    use airconv_ir::shader_info::{
        ConstantBufferInfo, Declarations, ResourceRange, ShaderInfo, UnorderedAccessViewInfo,
    };

    use crate::{
        abi::{SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            initialize::DxilShader,
            metadata::{self, read_entry},
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    let cx = Context::new();
    let tcx = cx.tcx();
    let i32_ty = tcx.int(32);
    let i8_ty = tcx.int(8);
    let i1_ty = tcx.int(1);
    let f32_ty = tcx.float();
    let handle_ty = tcx.ptr(i8_ty, 0);
    let cb_ret = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty], false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);

    let dxil_mod = crate::llvm::Module::new(&cx, c"ps_opt");
    let main_fn = ok(dxil_mod.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let bb = main_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);

    let decl = |name: &[u8], ret, params: &[_]| {
        ok(dxil_mod.add_function(name, tcx.function(ret, params, false)))
    };
    let create_handle = decl(
        b"dx.op.createHandle",
        handle_ty,
        &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty],
    );
    let load_in = decl(
        b"dx.op.loadInput.f32",
        f32_ty,
        &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty],
    );
    let cb_load = decl(
        b"dx.op.cbufferLoadLegacy.f32",
        cb_ret,
        &[i32_ty, handle_ty, i32_ty],
    );
    let uav_store = decl(
        b"dx.op.bufferStore.i32",
        tcx.void(),
        &[
            i32_ty, handle_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i8_ty,
        ],
    );
    let store_out = decl(
        b"dx.op.storeOutput.f32",
        tcx.void(),
        &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty],
    );

    let cb = b.call(create_handle, &[c32(57), c8(2), c32(0), c32(0), c1(false)]);
    let uav = b.call(create_handle, &[c32(57), c8(1), c32(0), c32(0), c1(false)]);
    // Input id 0 (TEXCOORD0) is unread; only input id 1 (TEXCOORD1) is loaded.
    let uv1 = b.call(load_in, &[c32(4), c32(1), c32(0), c8(0), cx.undef(i32_ty)]);
    let cb0 = b.extract_value(b.call(cb_load, &[c32(59), cb, c32(0)]), 0);
    let _ = b.call(
        uav_store,
        &[
            c32(69),
            uav,
            c32(0),
            c32(0),
            c32(1),
            c32(0),
            c32(0),
            c32(0),
            c8(1),
        ],
    );
    // Same CBV load repeated after UAV store: GVN should eliminate it with !invariant.load.
    let cb1 = b.extract_value(b.call(cb_load, &[c32(59), cb, c32(0)]), 0);
    let out = b.fadd(uv1, b.fadd(cb0, cb1));
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), out]);
    b.ret_void();

    let ml = ok(writer::write(&dxil_mod, &[]));
    let ps_bc = metallib::parse(&ml).unwrap().0;
    let _ = read_entry;
    let mut info = ShaderInfo::default();
    info.cbuffer_map.insert(
        0,
        ConstantBufferInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            size_in_vec4: 1,
            arg_index: 0,
        },
    );
    info.uav_map.insert(
        0,
        UnorderedAccessViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: airconv_ir::shader_info::ResourceType::TextureBuffer,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Uint,
            flags: airconv_ir::shader_info::UavFlags::default(),
            structure_stride: 0,
            arg_index: 1,
            arg_counter_index: u32::MAX,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        shader_flags: 0x8, // ForceEarlyDepthStencil
        name: b"psmain".to_vec(),
        inputs: vec![
            SignatureElement {
                id: 0,
                name: b"TEXCOORD".to_vec(),
                semantic_indices: vec![0],
                ty: component_type::F32,
                kind: semantic_kind::ARBITRARY,
                interpolation: 2,
                rows: 1,
                cols: 4,
                start_row: 0,
                start_col: 0,
            },
            SignatureElement {
                id: 1,
                name: b"TEXCOORD".to_vec(),
                semantic_indices: vec![1],
                ty: component_type::F32,
                kind: semantic_kind::ARBITRARY,
                interpolation: 2,
                rows: 1,
                cols: 2,
                start_row: 1,
                start_col: 0,
            },
        ],
        outputs: vec![SignatureElement {
            id: 0,
            name: b"SV_Target".to_vec(),
            semantic_indices: vec![0],
            ty: component_type::F32,
            kind: semantic_kind::TARGET,
            interpolation: 0,
            rows: 1,
            cols: 1,
            start_row: 0,
            start_col: 0,
        }],
        resources: vec![
            Resource {
                id: 0,
                cls: resource_class::CBUFFER,
                kind: resource_kind::CBUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 16,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
            Resource {
                id: 0,
                cls: resource_class::UAV,
                kind: resource_kind::RAW_BUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
        ],
        ..EntryInfo::default()
    };

    let tmp_cx = Context::new();
    let parsed_dxil = ok(module::parse(
        &tmp_cx,
        &ps_bc,
        b"tmp_dxil",
        b"dxil:",
        module::Layout::Keep,
    ));
    let used = crate::dxil::initialize::used_pixel_inputs(&parsed_dxil);
    assert_eq!(
        used.as_ref().map(|s| s.iter().copied().collect::<Vec<_>>()),
        Some(vec![1])
    );
    let mut io = Io::default();
    let ops = [4, 5, 57, 59, 69].into_iter().collect();
    ok(io.add_signature_handlers_with_used_inputs(
        &entry,
        &ops,
        &std::collections::BTreeSet::new(),
        used.as_ref(),
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info,
        decls: Declarations::default(),
        io,
        bitcode: ps_bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: true,
        writes_buffer_uav: true,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    // RTS0 1.0: 1 descriptor table with CBV(b0 @ offset 0) + UAV(u0 @ offset 1).
    let rts0: Vec<u32> = vec![
        1, 1, 24, 0, 0, 0, 0, 0, 36, 2, 44, 2, 1, 0, 0, 0, 1, 1, 0, 0, 1,
    ];
    let _ = metadata::read_entry;
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let container = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: container.as_ptr().cast(),
        bytecode_length: container.len(),
    };
    // SAFETY: a chain of one node, which outlives it, as is its bytecode.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let m = ok(convert(&shader, b"psmain", &cx, &args));
    ok(module::optimize(&m));
    crate::air::metadata::set_denorms_disable(&m);
    let ir = String::from_utf8(m.print()).unwrap();
    assert!(
        !ir.contains("TEXCOORD0"),
        "dead TEXCOORD0 must be stripped:\n{ir}"
    );
    assert!(
        ir.contains("TEXCOORD1"),
        "live TEXCOORD1 must remain:\n{ir}"
    );
    assert!(
        ir.contains("early_fragment_tests"),
        "ForceEarlyDepthStencil must emit early_fragment_tests:\n{ir}"
    );
    assert!(ir.contains("air.compile.denorms_disable"), "{ir}");
    let const_loads = ir
        .lines()
        .filter(|l| {
            l.contains("load ")
                && l.contains(", ptr addrspace(2) ")
                && l.contains("!invariant.load")
        })
        .count();
    assert_eq!(
        const_loads, 3,
        "expected exactly 3 invariant addrspace(2) loads (table, cbv ptr, cbv vec4) with duplicate CBV load CSE'd:\n{ir}"
    );
    assert_eq!(
        ir.matches("load <4 x float>, ptr addrspace(2)").count(),
        1,
        "{ir}"
    );
}

#[test]
fn dxil_vs_prunes_dead_arbitrary_outputs_and_dead_branches() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo,
    };

    use crate::{
        abi::{
            SM50_SHADER_PSO_VERTEX_SHADER, SM50_SHADER_ROOT_SIGNATURE,
            Sm50ShaderPsoVertexShaderData, Sm50ShaderRootSignatureData,
        },
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"vs_prune");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let handle_ty = tcx.ptr(i8_ty, 0);
    let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = vs_fn.append_block(&cx, c"entry").unwrap();
    let then_bb = vs_fn.append_block(&cx, c"then").unwrap();
    let merge_bb = vs_fn.append_block(&cx, c"merge").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);

    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let create_handle = ok(m.get_or_insert_function(
        b"dx.op.createHandle",
        tcx.function(handle_ty, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], false),
        &[],
    ));
    let raw_load = ok(m.get_or_insert_function(
        b"dx.op.rawBufferLoad.f32",
        tcx.function(
            resret_f32,
            &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
            false,
        ),
        &[],
    ));

    let pos_x = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let uv_x = b.call(load_in, &[c32(4), c32(1), c32(0), c8(0), cx.undef(i32_ty)]);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), pos_x]);
    let _ = b.call(store_out, &[c32(5), c32(1), c32(0), c8(0), uv_x]);

    let cmp = b.fcmp(sys::REAL_OGT, pos_x, cx.const_real(f32_ty, 0.0));
    b.cond_br(cmp, then_bb, merge_bb);

    b.position_at_end(then_bb);
    let srv = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let loaded = b.call(
        raw_load,
        &[c32(139), srv, c32(16), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let loaded_x = b.extract_value(loaded, 0);
    b.br(merge_bb);

    b.position_at_end(merge_bb);
    let tex1 = b.phi(f32_ty);
    b.add_incoming(tex1, cx.const_real(f32_ty, 0.0), entry_bb);
    b.add_incoming(tex1, loaded_x, then_bb);
    let _ = b.call(store_out, &[c32(5), c32(2), c32(0), c8(0), tex1]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let vs_bc = metallib::parse(&ml).unwrap().0;

    let sig_el = |id, name: &[u8], idx: u32, kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![idx],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        0,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: ResourceType::NonApplicable,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: true,
            sampled: false,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![
            sig_el(0, b"POSITION", 0, semantic_kind::ARBITRARY, 0),
            sig_el(1, b"TEXCOORD", 0, semantic_kind::ARBITRARY, 1),
        ],
        outputs: vec![
            sig_el(0, b"SV_Position", 0, semantic_kind::POSITION, 0),
            sig_el(1, b"TEXCOORD", 0, semantic_kind::ARBITRARY, 1),
            sig_el(2, b"TEXCOORD", 1, semantic_kind::ARBITRARY, 2),
        ],
        resources: vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::RAW_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let mut io = Io::default();
    let ops = [4, 5, 57, 139].into_iter().collect();
    ok(io.add_signature_handlers_with_used_inputs(
        &entry,
        &ops,
        &BTreeSet::new(),
        None,
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info,
        decls: Declarations::default(),
        io,
        bitcode: vs_bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    // RTS0 1.0: 1 descriptor table with SRV(t0 @ offset 0).
    let rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 0, 1, 0, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let container = container::build(&[(fourcc::RTS0, &part)]).unwrap();

    let compile_with_mask = |mask: Option<[u32; 4]>| -> String {
        let mut vertex_node = mask.map(|live_output_scalars| Sm50ShaderPsoVertexShaderData {
            next: core::ptr::null_mut(),
            r#type: SM50_SHADER_PSO_VERTEX_SHADER,
            live_output_scalars,
        });
        let root = Sm50ShaderRootSignatureData {
            next: vertex_node
                .as_mut()
                .map_or(core::ptr::null_mut(), |v| (&raw mut *v).cast()),
            r#type: SM50_SHADER_ROOT_SIGNATURE,
            bytecode: container.as_ptr().cast(),
            bytecode_length: container.len(),
        };
        // SAFETY: valid chain whose nodes outlive `args`.
        let args = unsafe { ArgChain::walk((&raw const root).cast()) };
        let compiled = ok(convert(&shader, b"vsmain", &cx, &args));
        ok(module::optimize(&compiled));
        String::from_utf8(compiled.print()).unwrap()
    };

    let full_ir = compile_with_mask(None);
    assert!(full_ir.contains("user(TEXCOORD0)"), "{full_ir}");
    assert!(full_ir.contains("user(TEXCOORD1)"), "{full_ir}");
    assert!(full_ir.contains("air.position"), "{full_ir}");
    assert!(full_ir.contains("air.invariant"), "{full_ir}");
    assert!(full_ir.contains("addrspace(1)"), "{full_ir}");

    let masked_ir = compile_with_mask(Some([0xf << 4, 0, 0, 0]));
    assert!(masked_ir.contains("user(TEXCOORD0)"), "{masked_ir}");
    assert!(!masked_ir.contains("user(TEXCOORD1)"), "{masked_ir}");
    assert!(masked_ir.contains("air.position"), "{masked_ir}");
    assert!(masked_ir.contains("air.invariant"), "{masked_ir}");
    if module::wave3_opt_enabled() {
        assert!(!masked_ir.contains("br i1"), "{masked_ir}");
        assert!(!masked_ir.contains("addrspace(1)"), "{masked_ir}");
    }

    let pos_only_ir = compile_with_mask(Some([0; 4]));
    assert!(!pos_only_ir.contains("air.vertex_output"), "{pos_only_ir}");
    assert!(!pos_only_ir.contains("user(TEXCOORD0)"), "{pos_only_ir}");
    assert!(!pos_only_ir.contains("user(TEXCOORD1)"), "{pos_only_ir}");
    assert!(
        pos_only_ir.contains("define <{ <4 x float> }> @vsmain"),
        "{pos_only_ir}"
    );
    assert!(pos_only_ir.contains("air.position"), "{pos_only_ir}");
    assert!(pos_only_ir.contains("air.invariant"), "{pos_only_ir}");
}

#[test]
fn dxil_ps_used_input_mask_reflects_live_arbitrary_inputs() {
    use core::{mem::MaybeUninit, ptr};

    use crate::abi::MtlShaderReflection;

    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"ps_used_mask");
    let tcx = cx.tcx();
    let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
    let int_md = |v: u64| cx.const_int(i32_ty, v, false).as_metadata();
    let add_md = |name: &core::ffi::CStr, node: sys::MetadataRef| {
        // SAFETY: `m`'s context is live and `node` belongs to it.
        let val = unsafe { sys::metadata_as_value(cx.raw(), node) };
        // SAFETY: `m` is live, `name` is NUL-terminated, `val` wraps a metadata node.
        unsafe { sys::add_named_metadata_operand(m.raw(), name.as_ptr(), val) };
    };

    let ps_fn = ok(m.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let bb = ps_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);
    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let uv0 = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), uv0]);
    b.ret_void();

    let sig_el = |id: u64, name: &[u8], idx: u64, kind: u64, row: u64| {
        cx.md_node(&[
            int_md(id),
            cx.md_string(name),
            int_md(9),
            int_md(kind),
            cx.md_node(&[int_md(idx)]),
            int_md(2),
            int_md(1),
            int_md(4),
            int_md(row),
            int_md(0),
            ptr::null_mut(),
        ])
    };
    let inputs = cx.md_node(&[
        sig_el(0, b"TEXCOORD", 0, 0, 0),
        sig_el(1, b"TEXCOORD", 1, 0, 1),
    ]);
    let outputs = cx.md_node(&[sig_el(0, b"SV_Target", 0, 16, 0)]);
    let sigs = cx.md_node(&[inputs, outputs, ptr::null_mut()]);
    let point = cx.md_node(&[
        ps_fn.val().as_metadata(),
        cx.md_string(b"psmain"),
        sigs,
        ptr::null_mut(),
        ptr::null_mut(),
    ]);
    add_md(
        c"dx.shaderModel",
        cx.md_node(&[cx.md_string(b"ps"), int_md(6), int_md(0)]),
    );
    add_md(c"dx.entryPoints", point);

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;
    let mut part = Vec::with_capacity(24 + bc.len());
    part.extend_from_slice(&0u32.to_le_bytes());
    part.extend_from_slice(&0u32.to_le_bytes());
    part.extend_from_slice(b"DXIL");
    part.extend_from_slice(&0x0100u32.to_le_bytes());
    part.extend_from_slice(&16u32.to_le_bytes());
    part.extend_from_slice(&u32::try_from(bc.len()).unwrap().to_le_bytes());
    part.extend_from_slice(&bc);
    let dxbc_bytes = container::build(&[(fourcc::DXIL, &part)]).unwrap();

    let mut shader_handle = ptr::null_mut();
    let mut refl = MaybeUninit::<MtlShaderReflection>::zeroed();
    let mut err_handle = ptr::null_mut();
    // SAFETY: `dxbc_bytes` is live; output pointers are valid and writable.
    let rc = unsafe {
        crate::sm50_initialize(
            dxbc_bytes.as_ptr().cast(),
            dxbc_bytes.len(),
            &raw mut shader_handle,
            refl.as_mut_ptr(),
            &raw mut err_handle,
        )
    };
    if !err_handle.is_null() {
        let mut buf = [0u8; 256];
        // SAFETY: `err_handle` was allocated by `sm50_initialize` and `buf` is writable.
        let n = unsafe {
            crate::sm50_get_error_message(err_handle, buf.as_mut_ptr().cast(), buf.len())
        };
        // SAFETY: `err_handle` is live and freed once.
        unsafe { crate::sm50_free_error(err_handle) };
        let text = String::from_utf8_lossy(&buf[..n.min(buf.len())]).into_owned();
        panic!("sm50_initialize failed: {text}");
    }
    assert_eq!(rc, 0);
    // SAFETY: `shader_handle` was initialized by `sm50_initialize`.
    unsafe { crate::sm50_destroy(shader_handle) };
    // SAFETY: `sm50_initialize` wrote all reflection fields for the pixel shader.
    let refl = unsafe { refl.assume_init() };
    // SAFETY: `pixel_shader` is the active union variant for a pixel shader.
    let used_mask = unsafe { refl.u.pixel_shader.used_input_mask };
    assert_eq!(used_mask, 0b1);
}

#[test]
fn wave3_dxil_fast_math_promotes_unflagged_fp_and_respects_guards() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::dxil::{
        initialize::DxilShader,
        signature::Io,
        types::{EntryInfo, SignatureElement, component_type, semantic_kind, shader_kind},
    };

    assert!(module::wave3_opt_enabled());
    let sig_el = |id, name: &[u8], idx: u32, kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![idx],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };

    let cx = Context::new();
    let tcx = cx.tcx();
    let (i8_ty, i32_ty, f32_ty, f64_ty) = (tcx.int(8), tcx.int(32), tcx.float(), tcx.double());
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    // Vertex shader with unflagged (FastMath::NONE) FP ops across:
    // - position_slice (`SV_Position`: fadd %in_pos, 0.0 -> fmul 2.0)
    // - general VS chain (`TEXCOORD0`: fadd, fmul, fdiv, fneg, fcmp)
    // - `!dx.precise` guarded chain (`TEXCOORD1`)
    // - `f64` guarded chain (`TEXCOORD2`)
    let vs_mod = crate::llvm::Module::new(&cx, c"fp_wave3_vs");
    let vs_fn = ok(vs_mod.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
    let vs_bb = vs_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(vs_bb);

    let load_in_vs = ok(vs_mod.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out_vs = ok(vs_mod.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));

    let in_pos = b.call(
        load_in_vs,
        &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)],
    );
    let in_uv = b.call(
        load_in_vs,
        &[c32(4), c32(1), c32(0), c8(0), cx.undef(i32_ty)],
    );

    // Position slice: gets `nsz afn` only; `fadd %x, 0.0` folds in optimize(), keeping invariant.
    let pos_zero = b.fadd(in_pos, cx.const_real(f32_ty, 0.0));
    let pos_mul = b.fmul(pos_zero, cx.const_real(f32_ty, 2.0));
    let _ = b.call(store_out_vs, &[c32(5), c32(0), c32(0), c8(0), pos_mul]);

    // Non-position VS ops: gain `reassoc nsz arcp contract afn` (never `nnan`/`ninf`); `fcmp` stays clean.
    let uv_add = b.fadd(in_uv, cx.const_real(f32_ty, 1.5));
    let uv_mul = b.fmul(uv_add, cx.const_real(f32_ty, 2.5));
    let uv_div = b.fdiv(uv_mul, in_pos);
    let uv_neg = b.fneg(uv_div);
    let uv_cmp = b.fcmp(sys::REAL_OGT, uv_neg, cx.const_real(f32_ty, 0.0));
    let uv_sel = b.select(uv_cmp, uv_neg, cx.const_real(f32_ty, 1.0));
    let _ = b.call(store_out_vs, &[c32(5), c32(1), c32(0), c8(0), uv_sel]);

    // `!dx.precise` guarded op: keeps zero fast-math flags.
    let prec_add = b.fadd(in_uv, cx.const_real(f32_ty, 4.5));
    let precise_name = b"dx.precise";
    // SAFETY: `cx` is live and `precise_name` has length 10.
    let precise_kind =
        unsafe { sys::get_md_kind_id_in_context(cx.raw(), precise_name.as_ptr().cast(), 10) };
    let empty_md = cx.md_node(&[]);
    // SAFETY: `cx` is live and `empty_md` belongs to it.
    let precise_val = unsafe { sys::metadata_as_value(cx.raw(), empty_md) };
    // SAFETY: `prec_add` is an instruction and `precise_val` wraps an empty metadata node of `cx`.
    unsafe { sys::set_metadata(prec_add.raw(), precise_kind, precise_val) };
    let _ = b.call(store_out_vs, &[c32(5), c32(2), c32(0), c8(0), prec_add]);

    // `f64` guarded op: keeps zero fast-math flags.
    let d_ext = b.fpext(in_uv, f64_ty);
    let d_add = b.fadd(d_ext, cx.const_real(f64_ty, 1.25));
    let d_trunc = b.fptrunc(d_add, f32_ty);
    let _ = b.call(store_out_vs, &[c32(5), c32(3), c32(0), c8(0), d_trunc]);
    b.ret_void();

    let vs_ml = ok(writer::write(&vs_mod, &[]));
    let vertex_bitcode = metallib::parse(&vs_ml).unwrap().0;
    let vs_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![
            sig_el(0, b"POSITION", 0, semantic_kind::ARBITRARY, 0),
            sig_el(1, b"TEXCOORD", 0, semantic_kind::ARBITRARY, 1),
        ],
        outputs: vec![
            sig_el(0, b"SV_Position", 0, semantic_kind::POSITION, 0),
            sig_el(1, b"TEXCOORD", 0, semantic_kind::ARBITRARY, 1),
            sig_el(2, b"TEXCOORD", 1, semantic_kind::ARBITRARY, 2),
            sig_el(3, b"TEXCOORD", 2, semantic_kind::ARBITRARY, 3),
        ],
        ..EntryInfo::default()
    };
    let mut vs_io = Io::default();
    let io_ops = [4, 5].into_iter().collect();
    ok(vs_io.add_signature_handlers(&vs_entry, &io_ops, &BTreeSet::new(), false, false));
    let vs_shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: vs_io,
        bitcode: vertex_bitcode,
        entry: vs_entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    // SAFETY: a null chain is empty.
    let args = unsafe { ArgChain::walk(core::ptr::null()) };
    let compiled_vs = ok(convert(&vs_shader, b"vsmain", &cx, &args));
    let pre_vs_ir = String::from_utf8(compiled_vs.print()).unwrap();
    assert!(!pre_vs_ir.contains(" nnan"), "{pre_vs_ir}");
    assert!(!pre_vs_ir.contains(" ninf"), "{pre_vs_ir}");
    assert!(pre_vs_ir.contains("fadd nsz afn float"), "{pre_vs_ir}");
    assert!(pre_vs_ir.contains("fmul nsz afn float"), "{pre_vs_ir}");
    assert!(
        pre_vs_ir.contains("fadd reassoc nsz arcp contract afn float"),
        "{pre_vs_ir}"
    );
    assert!(
        pre_vs_ir.contains("fmul reassoc nsz arcp contract afn float"),
        "{pre_vs_ir}"
    );
    assert!(
        pre_vs_ir.contains("fdiv reassoc nsz arcp contract afn float"),
        "{pre_vs_ir}"
    );
    assert!(
        pre_vs_ir.contains("fneg reassoc nsz arcp contract afn float"),
        "{pre_vs_ir}"
    );
    let fcmp_line = pre_vs_ir
        .lines()
        .find(|l| l.contains("fcmp "))
        .expect("fcmp instruction present");
    assert!(fcmp_line.contains("fcmp ogt float"), "{fcmp_line}");
    let prec_line = pre_vs_ir
        .lines()
        .find(|l| l.contains("4.500000e+00"))
        .expect("!dx.precise fadd present");
    assert!(prec_line.contains("fadd float "), "{prec_line}");
    let f64_line = pre_vs_ir
        .lines()
        .find(|l| l.contains("fadd ") && l.contains("double"))
        .expect("f64 fadd present");
    assert!(f64_line.contains("fadd double "), "{f64_line}");

    ok(module::optimize(&compiled_vs));
    let opt_vs_ir = String::from_utf8(compiled_vs.print()).unwrap();
    assert!(!opt_vs_ir.contains("fadd nsz afn float"), "{opt_vs_ir}");
    assert!(opt_vs_ir.contains("air.invariant"), "{opt_vs_ir}");

    // `SHADER_FLAG_DISABLE_MATH_REFACTORING` (`0x2`) prevents any fast-math promotion.
    let mut disabled_vs = vs_shader;
    disabled_vs.entry.shader_flags |= 0x2;
    let compiled_disabled = ok(convert(&disabled_vs, b"vsmain", &cx, &args));
    let disabled_ir = String::from_utf8(compiled_disabled.print()).unwrap();
    for forbidden in [
        " reassoc",
        " nsz",
        " arcp",
        " contract",
        " afn",
        " nnan",
        " ninf",
    ] {
        assert!(
            !disabled_ir.contains(forbidden),
            "{forbidden} in {disabled_ir}"
        );
    }

    // Pixel shader: unflagged FP ops promote to `reassoc nsz arcp contract afn`; `fcmp` untouched.
    let ps_mod = crate::llvm::Module::new(&cx, c"fp_wave3_ps");
    let ps_fn = ok(ps_mod.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let ps_bb = ps_fn.append_block(&cx, c"entry").unwrap();
    b.position_at_end(ps_bb);
    let pixel_load_input = ok(ps_mod.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let pixel_store_output = ok(ps_mod.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let pixel_uv = b.call(
        pixel_load_input,
        &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)],
    );
    let pixel_sum = b.fadd(pixel_uv, cx.const_real(f32_ty, 1.5));
    let pixel_prod = b.fmul(pixel_sum, cx.const_real(f32_ty, 2.5));
    let pixel_quot = b.fdiv(pixel_prod, pixel_uv);
    let pixel_neg = b.fneg(pixel_quot);
    let pixel_cmp = b.fcmp(sys::REAL_OGT, pixel_neg, cx.const_real(f32_ty, 0.0));
    let pixel_sel = b.select(pixel_cmp, pixel_neg, cx.const_real(f32_ty, 1.0));
    let _ = b.call(
        pixel_store_output,
        &[c32(5), c32(0), c32(0), c8(0), pixel_sel],
    );
    b.ret_void();

    let ps_ml = ok(writer::write(&ps_mod, &[]));
    let pixel_bitcode = metallib::parse(&ps_ml).unwrap().0;
    let ps_entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![sig_el(0, b"TEXCOORD", 0, semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"SV_Target", 0, semantic_kind::TARGET, 0)],
        ..EntryInfo::default()
    };
    let mut ps_io = Io::default();
    ok(ps_io.add_signature_handlers(&ps_entry, &io_ops, &BTreeSet::new(), false, false));
    let ps_shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: ps_io,
        bitcode: pixel_bitcode,
        entry: ps_entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };
    let pixel_compiled = ok(convert(&ps_shader, b"psmain", &cx, &args));
    let pixel_ir_text = String::from_utf8(pixel_compiled.print()).unwrap();
    assert!(!pixel_ir_text.contains(" nnan"), "{pixel_ir_text}");
    assert!(!pixel_ir_text.contains(" ninf"), "{pixel_ir_text}");
    assert!(
        pixel_ir_text.contains("fadd reassoc nsz arcp contract afn float"),
        "{pixel_ir_text}"
    );
    assert!(
        pixel_ir_text.contains("fmul reassoc nsz arcp contract afn float"),
        "{pixel_ir_text}"
    );
    assert!(
        pixel_ir_text.contains("fdiv reassoc nsz arcp contract afn float"),
        "{pixel_ir_text}"
    );
    assert!(
        pixel_ir_text.contains("fneg reassoc nsz arcp contract afn float"),
        "{pixel_ir_text}"
    );
    let pixel_cmp_line = pixel_ir_text
        .lines()
        .find(|l| l.contains("fcmp "))
        .expect("ps fcmp instruction present");
    assert!(
        pixel_cmp_line.contains("fcmp ogt float"),
        "{pixel_cmp_line}"
    );
}

#[test]
fn wave3_bounded_srv_buffer_load_emits_invariant_and_csees() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo, UavFlags,
        UnorderedAccessViewInfo,
    };

    use crate::{
        abi::{SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    assert!(module::wave3_opt_enabled());
    let sig_el = |id, name: &[u8], idx: u32, kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![idx],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };

    let build_shader = |res_class: u32, writes_uav: bool| -> DxilShader {
        let cx = Context::new();
        let m = crate::llvm::Module::new(&cx, c"srv_inv_vs");
        let tcx = cx.tcx();
        let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
        let handle_ty = tcx.ptr(i8_ty, 0);
        let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
        let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

        let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let bb = vs_fn.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(bb);

        let store_out = ok(m.get_or_insert_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
            &[],
        ));
        let create_handle = ok(m.get_or_insert_function(
            b"dx.op.createHandle",
            tcx.function(handle_ty, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], false),
            &[],
        ));
        let raw_load = ok(m.get_or_insert_function(
            b"dx.op.rawBufferLoad.f32",
            tcx.function(
                resret_f32,
                &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
                false,
            ),
            &[],
        ));

        let class_byte = u8::try_from(res_class).unwrap();
        let handle = b.call(
            create_handle,
            &[c32(57), c8(class_byte), c32(0), c32(0), c1(false)],
        );
        let load1 = b.call(
            raw_load,
            &[c32(139), handle, c32(16), cx.undef(i32_ty), c8(1), c32(4)],
        );
        let load2 = b.call(
            raw_load,
            &[c32(139), handle, c32(16), cx.undef(i32_ty), c8(1), c32(4)],
        );
        let sum = b.fadd(b.extract_value(load1, 0), b.extract_value(load2, 0));
        let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), sum]);
        b.ret_void();

        let ml = ok(writer::write(&m, &[]));
        let bc = metallib::parse(&ml).unwrap().0;

        let mut info = ShaderInfo::default();
        if res_class == resource_class::SRV {
            info.srv_map.insert(
                0,
                ShaderResourceViewInfo {
                    range: ResourceRange {
                        range_id: 0,
                        lower_bound: 0,
                        size: 1,
                        space: 0,
                    },
                    resource_type: ResourceType::NonApplicable,
                    scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
                    read: true,
                    sampled: false,
                    compared: false,
                    structure_stride: 0,
                    arg_index: 0,
                    arg_metadata_index: u32::MAX,
                },
            );
        } else {
            info.uav_map.insert(
                0,
                UnorderedAccessViewInfo {
                    range: ResourceRange {
                        range_id: 0,
                        lower_bound: 0,
                        size: 1,
                        space: 0,
                    },
                    resource_type: ResourceType::NonApplicable,
                    scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
                    flags: UavFlags::READ,
                    structure_stride: 0,
                    arg_index: 0,
                    arg_metadata_index: u32::MAX,
                    arg_counter_index: u32::MAX,
                },
            );
        }

        let entry = EntryInfo {
            kind: shader_kind::VERTEX,
            sm_major: 6,
            sm_minor: 0,
            name: b"vsmain".to_vec(),
            outputs: vec![sig_el(0, b"SV_Position", 0, semantic_kind::POSITION, 0)],
            resources: vec![Resource {
                id: 0,
                cls: res_class,
                kind: resource_kind::RAW_BUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            }],
            ..EntryInfo::default()
        };
        let mut io = Io::default();
        let ops = [5, 57, 139].into_iter().collect();
        ok(io.add_signature_handlers(&entry, &ops, &BTreeSet::new(), false, false));
        DxilShader {
            program_type: shader_kind::VERTEX,
            info,
            decls: Declarations::default(),
            io,
            bitcode: bc,
            entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav,
            writes_buffer_uav: writes_uav,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        }
    };

    let build_rts0_container = |words: &[u32]| -> Vec<u8> {
        let part: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        container::build(&[(fourcc::RTS0, &part)]).unwrap()
    };

    // RTS0 1.0: descriptor table with SRV(t0) / UAV(u0), and root SRV(t0).
    let srv_table = build_rts0_container(&[1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 0, 1, 0, 0, 0, 0]);
    let uav_table = build_rts0_container(&[1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 1, 1, 0, 0, 0, 0]);
    let root_srv = build_rts0_container(&[1, 1, 24, 0, 0, 0, 3, 0, 36, 0, 0]);

    let run_case = |shader: &DxilShader, rs: &[u8], do_opt: bool| -> String {
        let cx = Context::new();
        let root = Sm50ShaderRootSignatureData {
            next: core::ptr::null_mut(),
            r#type: SM50_SHADER_ROOT_SIGNATURE,
            bytecode: rs.as_ptr().cast(),
            bytecode_length: rs.len(),
        };
        // SAFETY: `root` is a valid root-signature argument node with null `next`.
        let args = unsafe { ArgChain::walk((&raw const root).cast()) };
        let compiled = ok(convert(shader, b"vsmain", &cx, &args));
        if do_opt {
            ok(module::optimize(&compiled));
        }
        String::from_utf8(compiled.print()).unwrap()
    };

    let count_addr1_loads = |ir: &str| -> (usize, usize) {
        let loads: Vec<&str> = ir
            .lines()
            .filter(|l| l.contains("= load float, ptr addrspace(1)"))
            .collect();
        let inv = loads
            .iter()
            .filter(|l| l.contains("!invariant.load"))
            .count();
        (loads.len(), inv)
    };

    // Bounded descriptor-table SRV in non-`writes_uav` shader: `!invariant.load` emitted and CSE'd.
    let srv_readonly = build_shader(resource_class::SRV, false);
    let pre_srv_ir = run_case(&srv_readonly, &srv_table, false);
    let (pre_loads, pre_inv) = count_addr1_loads(&pre_srv_ir);
    assert_eq!(pre_loads, 2, "{pre_srv_ir}");
    assert_eq!(pre_inv, 2, "{pre_srv_ir}");

    let opt_srv_ir = run_case(&srv_readonly, &srv_table, true);
    let (opt_loads, opt_inv) = count_addr1_loads(&opt_srv_ir);
    assert_eq!(opt_loads, 1, "{opt_srv_ir}");
    assert_eq!(opt_inv, 1, "{opt_srv_ir}");

    // `writes_uav: true` contrast: SRV buffer loads do NOT get `!invariant.load`.
    let srv_with_uav = build_shader(resource_class::SRV, true);
    let rw_ir = run_case(&srv_with_uav, &srv_table, false);
    let (rw_loads, rw_inv) = count_addr1_loads(&rw_ir);
    assert_eq!(rw_loads, 2, "{rw_ir}");
    assert_eq!(rw_inv, 0, "{rw_ir}");

    // UAV buffer load contrast: does NOT get `!invariant.load`.
    let uav_shader = build_shader(resource_class::UAV, false);
    let uav_ir = run_case(&uav_shader, &uav_table, false);
    let (uav_loads, uav_inv) = count_addr1_loads(&uav_ir);
    assert_eq!(uav_loads, 2, "{uav_ir}");
    assert_eq!(uav_inv, 0, "{uav_ir}");

    // Root SRV (`metadata == 0xffff_ffff`): gets `!invariant.load` and CSEs post-opt.
    let root_ir = run_case(&srv_readonly, &root_srv, false);
    let (root_loads, root_inv) = count_addr1_loads(&root_ir);
    assert_eq!(root_loads, 2, "{root_ir}");
    assert_eq!(root_inv, 2, "{root_ir}");
    let opt_root_ir = run_case(&srv_readonly, &root_srv, true);
    let (opt_root_loads, opt_root_inv) = count_addr1_loads(&opt_root_ir);
    assert_eq!(opt_root_loads, 1, "{opt_root_ir}");
    assert_eq!(opt_root_inv, 1, "{opt_root_ir}");
}

#[test]
fn wave3_dynamic_bindless_ssa_descriptor_caching() {
    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo,
    };

    use crate::{
        abi::{SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, HEAP_RANGE_BASE, HEAP_SPACE, Resource, ResourceFlags, SignatureElement,
                component_type, resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"bindless_ssa_cache");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let handle_ty = tcx.ptr(i8_ty, 0);
    let props_ty = tcx.literal_struct(&[i32_ty, i32_ty], false);
    let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = vs_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);

    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let create_from_heap = ok(m.get_or_insert_function(
        b"dx.op.createHandleFromHeap",
        tcx.function(handle_ty, &[i32_ty, i32_ty, i1_ty, i1_ty], false),
        &[],
    ));
    let annotate = ok(m.get_or_insert_function(
        b"dx.op.annotateHandle",
        tcx.function(handle_ty, &[i32_ty, handle_ty, props_ty], false),
        &[],
    ));
    let raw_load = ok(m.get_or_insert_function(
        b"dx.op.rawBufferLoad.f32",
        tcx.function(
            resret_f32,
            &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
            false,
        ),
        &[],
    ));

    let raw_idx = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let dyn_idx = b.bitcast(raw_idx, i32_ty);
    let props = b.insert_value(
        b.insert_value(cx.undef(props_ty), c32(resource_kind::RAW_BUFFER), 0),
        c32(0),
        1,
    );
    let heap_handle = b.call(create_from_heap, &[c32(218), dyn_idx, c1(false), c1(false)]);
    let srv_handle = b.call(annotate, &[c32(216), heap_handle, props]);

    let first = b.call(
        raw_load,
        &[
            c32(139),
            srv_handle,
            c32(0),
            cx.undef(i32_ty),
            c8(1),
            c32(4),
        ],
    );
    let second = b.call(
        raw_load,
        &[
            c32(139),
            srv_handle,
            c32(16),
            cx.undef(i32_ty),
            c8(1),
            c32(4),
        ],
    );
    let sum = b.fadd(b.extract_value(first, 0), b.extract_value(second, 0));
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), sum]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;

    let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        HEAP_RANGE_BASE,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: HEAP_RANGE_BASE,
                lower_bound: 0,
                size: u32::MAX,
                space: HEAP_SPACE,
            },
            resource_type: ResourceType::NonApplicable,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: true,
            sampled: false,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 6,
        name: b"vsmain".to_vec(),
        inputs: vec![sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"SV_Position", semantic_kind::POSITION, 0)],
        resources: vec![Resource {
            id: HEAP_RANGE_BASE,
            cls: resource_class::SRV,
            kind: resource_kind::RAW_BUFFER,
            space: HEAP_SPACE,
            lower_bound: 0,
            size: u32::MAX,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::HEAP,
            heap_props: [resource_kind::RAW_BUFFER, 0],
        }],
        ..EntryInfo::default()
    };
    let mut io = Io::default();
    let ops = [4, 5, 139, 216, 218].into_iter().collect();
    ok(io.add_signature_handlers(
        &entry,
        &ops,
        &std::collections::BTreeSet::new(),
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info,
        decls: Declarations::default(),
        io,
        bitcode: bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    // RTS0 1.0: 0 root params, flags = 0x400 (`CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`).
    let rts0: [u32; 6] = [1, 0, 24, 0, 24, 0x400];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let rs = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: rs.as_ptr().cast(),
        bytecode_length: rs.len(),
    };
    // SAFETY: `root` is a valid root-signature argument node with null `next`.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let compiled = ok(convert(&shader, b"vsmain", &cx, &args));
    let pre_ir = String::from_utf8(compiled.print()).unwrap();
    assert_eq!(
        pre_ir
            .matches("= load ptr addrspace(1), ptr addrspace(2)")
            .count(),
        1,
        "expected single descriptor pointer load for dynamic SSA heap handle:\n{pre_ir}"
    );
}

#[test]
fn wave3_loop_diamond_sinks_buffer_read_and_hoists_descriptor_to_preheader() {
    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo,
    };

    use crate::{
        abi::{SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"loop_diamond_sink_licm");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let handle_ty = tcx.ptr(i8_ty, 0);
    let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let vs_fn = ok(m.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = vs_fn.append_block(&cx, c"entry").unwrap();
    let loop_hdr = vs_fn.append_block(&cx, c"loop_hdr").unwrap();
    let left_bb = vs_fn.append_block(&cx, c"left").unwrap();
    let right_bb = vs_fn.append_block(&cx, c"right").unwrap();
    let loop_latch = vs_fn.append_block(&cx, c"loop_latch").unwrap();
    let loop_exit = vs_fn.append_block(&cx, c"loop_exit").unwrap();

    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let create_handle = ok(m.get_or_insert_function(
        b"dx.op.createHandle",
        tcx.function(handle_ty, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], false),
        &[],
    ));
    let raw_load = ok(m.get_or_insert_function(
        b"dx.op.rawBufferLoad.f32",
        tcx.function(
            resret_f32,
            &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
            false,
        ),
        &[],
    ));

    let in_count = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let trip_limit = b.bitcast(in_count, i32_ty);
    b.br(loop_hdr);

    b.position_at_end(loop_hdr);
    let idx_phi = b.phi(i32_ty);
    let acc_phi = b.phi(f32_ty);
    let odd_bit = b.and(idx_phi, c32(1));
    let is_even = b.icmp(sys::INT_EQ, odd_bit, c32(0));
    b.cond_br(is_even, left_bb, right_bb);

    b.position_at_end(left_bb);
    let left_srv = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let left_off = b.shl(idx_phi, c32(2));
    let left_read = b.call(
        raw_load,
        &[
            c32(139),
            left_srv,
            left_off,
            cx.undef(i32_ty),
            c8(1),
            c32(4),
        ],
    );
    let left_val = b.fmul(b.extract_value(left_read, 0), cx.const_real(f32_ty, 2.0));
    b.br(loop_latch);

    b.position_at_end(right_bb);
    let right_srv = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let right_off = b.shl(idx_phi, c32(2));
    let right_read = b.call(
        raw_load,
        &[
            c32(139),
            right_srv,
            right_off,
            cx.undef(i32_ty),
            c8(1),
            c32(4),
        ],
    );
    let right_val = b.fmul(b.extract_value(right_read, 0), cx.const_real(f32_ty, 3.0));
    b.br(loop_latch);

    b.position_at_end(loop_latch);
    let branch_val = b.phi(f32_ty);
    b.add_incoming(branch_val, left_val, left_bb);
    b.add_incoming(branch_val, right_val, right_bb);
    let next_acc = b.fadd(acc_phi, branch_val);
    let next_idx = b.add(idx_phi, c32(1));
    b.add_incoming(idx_phi, c32(0), entry_bb);
    b.add_incoming(idx_phi, next_idx, loop_latch);
    b.add_incoming(acc_phi, cx.const_real(f32_ty, 0.0), entry_bb);
    b.add_incoming(acc_phi, next_acc, loop_latch);
    let keep_going = b.icmp(sys::INT_SLT, next_idx, trip_limit);
    b.cond_br(keep_going, loop_hdr, loop_exit);

    b.position_at_end(loop_exit);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), next_acc]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;

    let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        0,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: ResourceType::NonApplicable,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: true,
            sampled: false,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"SV_Position", semantic_kind::POSITION, 0)],
        resources: vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::RAW_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let mut io = Io::default();
    let ops = [4, 5, 57, 139].into_iter().collect();
    ok(io.add_signature_handlers(
        &entry,
        &ops,
        &std::collections::BTreeSet::new(),
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info,
        decls: Declarations::default(),
        io,
        bitcode: bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    let rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 0, 1, 0, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let rs = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: rs.as_ptr().cast(),
        bytecode_length: rs.len(),
    };
    // SAFETY: `root` is a valid root-signature argument node with null `next`.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let compiled = ok(convert(&shader, b"vsmain", &cx, &args));
    ok(module::optimize(&compiled));
    let opt_ir = String::from_utf8(compiled.print()).unwrap();

    // The duplicate buffer read from the two branches sinks into a single load.
    assert_eq!(
        opt_ir.matches("= load float, ptr addrspace(1)").count(),
        1,
        "expected diamond buffer read to sink to one load:\n{opt_ir}"
    );
    // The loop remains, and every `addrspace(2)` `!invariant.load` sits before the loop header.
    let loop_hdr_pos = opt_ir
        .find("\nloop_hdr:")
        .expect("expected dynamic loop header to survive optimization");
    let body_prefix = &opt_ir[..loop_hdr_pos];
    let body_suffix = &opt_ir[loop_hdr_pos..];
    assert!(
        body_prefix.contains("ptr addrspace(2)") && body_prefix.contains("!invariant.load"),
        "expected hoisted invariant descriptor loads in preheader:\n{opt_ir}"
    );
    assert_eq!(
        body_suffix
            .lines()
            .filter(|l| l.contains("= load ") && l.contains("ptr addrspace(2)"))
            .count(),
        0,
        "expected zero addrspace(2) descriptor loads remaining inside loop:\n{opt_ir}"
    );
}

#[test]
fn wave3_dead_sv_target_and_discard_prune_dead_loads_and_loops() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo,
    };

    use crate::{
        abi::{
            SM50_SHADER_PSO_PIXEL_SHADER, SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderPsoPixelShaderData,
            Sm50ShaderRootSignatureData,
        },
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"dead_rt_discard");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let handle_ty = tcx.ptr(i8_ty, 0);
    let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let ps_fn = ok(m.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = ps_fn.append_block(&cx, c"entry").unwrap();
    let loop_bb = ps_fn.append_block(&cx, c"loop_bb").unwrap();
    let exit_bb = ps_fn.append_block(&cx, c"exit_bb").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);

    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let discard_op = ok(m.get_or_insert_function(
        b"dx.op.discard",
        tcx.function(tcx.void(), &[i32_ty, i1_ty], false),
        &[],
    ));
    let create_handle = ok(m.get_or_insert_function(
        b"dx.op.createHandle",
        tcx.function(handle_ty, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], false),
        &[],
    ));
    let raw_load = ok(m.get_or_insert_function(
        b"dx.op.rawBufferLoad.f32",
        tcx.function(
            resret_f32,
            &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
            false,
        ),
        &[],
    ));

    let disc_in = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let disc_cond = b.fcmp(sys::REAL_OLT, disc_in, cx.const_real(f32_ty, 0.0));
    let _ = b.call(discard_op, &[c32(82), disc_cond]);
    let trip_in = b.call(load_in, &[c32(4), c32(1), c32(0), c8(0), cx.undef(i32_ty)]);
    let trip_limit = b.bitcast(trip_in, i32_ty);
    b.br(loop_bb);

    b.position_at_end(loop_bb);
    let idx = b.phi(i32_ty);
    let acc = b.phi(f32_ty);
    let srv_h = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let byte_off = b.shl(idx, c32(2));
    let loaded = b.call(
        raw_load,
        &[c32(139), srv_h, byte_off, cx.undef(i32_ty), c8(1), c32(4)],
    );
    let next_acc = b.fadd(acc, b.extract_value(loaded, 0));
    let next_idx = b.add(idx, c32(1));
    b.add_incoming(idx, c32(0), entry_bb);
    b.add_incoming(idx, next_idx, loop_bb);
    b.add_incoming(acc, cx.const_real(f32_ty, 0.0), entry_bb);
    b.add_incoming(acc, next_acc, loop_bb);
    let more = b.icmp(sys::INT_SLT, next_idx, trip_limit);
    b.cond_br(more, loop_bb, exit_bb);

    b.position_at_end(exit_bb);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), next_acc]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;
    let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        0,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: ResourceType::NonApplicable,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: true,
            sampled: false,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![
            sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0),
            sig_el(1, b"TEXCOORD", semantic_kind::ARBITRARY, 1),
        ],
        outputs: vec![sig_el(0, b"SV_Target", semantic_kind::TARGET, 0)],
        resources: vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::RAW_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let mut io = Io::default();
    let ops = [4, 5, 57, 82, 139].into_iter().collect();
    ok(io.add_signature_handlers(&entry, &ops, &BTreeSet::new(), false, false));
    let shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info,
        decls: Declarations::default(),
        io,
        bitcode: bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 4,
        ps_row_effect_deps: 0,
    };
    assert_eq!(shader.reflection().writes_uav & 4, 4);

    let rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 0, 1, 0, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let rs = container::build(&[(fourcc::RTS0, &part)]).unwrap();

    let compile_ps = |pixel_formats: [u32; 8]| -> String {
        let mut ps_node = Sm50ShaderPsoPixelShaderData {
            next: core::ptr::null_mut(),
            r#type: SM50_SHADER_PSO_PIXEL_SHADER,
            sample_mask: u32::MAX,
            dual_source_blending: 0,
            disable_depth_output: 1,
            unorm_output_reg_mask: 0,
            pixel_formats,
        };
        let root = Sm50ShaderRootSignatureData {
            next: (&raw mut ps_node).cast(),
            r#type: SM50_SHADER_ROOT_SIGNATURE,
            bytecode: rs.as_ptr().cast(),
            bytecode_length: rs.len(),
        };
        // SAFETY: `root` and `ps_node` form a valid null-terminated chain.
        let args = unsafe { ArgChain::walk((&raw const root).cast()) };
        let compiled = ok(convert(&shader, b"psmain", &cx, &args));
        ok(module::optimize(&compiled));
        let _written = ok(writer::write(&compiled, &[]));
        String::from_utf8(compiled.print()).unwrap()
    };

    let live_ir = compile_ps([0; 8]);
    assert!(live_ir.contains("air.render_target"), "{live_ir}");
    assert!(live_ir.contains("ptr addrspace(1)"), "{live_ir}");
    assert!(live_ir.contains("air.discard_fragment"), "{live_ir}");

    let dead_ir = compile_ps([u32::MAX; 8]);
    assert!(!dead_ir.contains("air.render_target"), "{dead_ir}");
    assert!(!dead_ir.contains("ptr addrspace(1)"), "{dead_ir}");
    assert!(!dead_ir.contains("loop_bb:"), "{dead_ir}");
    assert!(dead_ir.contains("air.discard_fragment"), "{dead_ir}");
}

#[test]
fn wave3_per_component_varying_pruning_and_shifted_start_col_trimming() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::{
        abi::{SM50_SHADER_PSO_VERTEX_SHADER, Sm50ShaderPsoVertexShaderData},
        dxil::{
            initialize::{DxilShader, used_pixel_input_components},
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, semantic_kind, shader_kind},
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let tcx = cx.tcx();
    let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
    let make_el = |id, name: &[u8], kind, start_row, start_col, cols| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols,
        start_row,
        start_col,
    };

    // Pixel shader reads only TEXCOORD0.xy (`cols = 4` -> trimmed to 2) and COLOR0 relative col 1
    // (`start_col = 1, cols = 3` -> trimmed to 2; abs col = 2).
    let ps_mod = crate::llvm::Module::new(&cx, c"ps_trim");
    let ps_fn = ok(ps_mod.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let ps_bb = ps_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(ps_bb);
    let ps_load = ok(ps_mod.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let ps_store = ok(ps_mod.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let tx = b.call(ps_load, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let ty = b.call(ps_load, &[c32(4), c32(0), c32(0), c8(1), cx.undef(i32_ty)]);
    let c_rel1 = b.call(ps_load, &[c32(4), c32(1), c32(0), c8(1), cx.undef(i32_ty)]);
    let out_val = b.fadd(b.fadd(tx, ty), c_rel1);
    let _ = b.call(ps_store, &[c32(5), c32(0), c32(0), c8(0), out_val]);
    b.ret_void();

    let ps_ml = ok(writer::write(&ps_mod, &[]));
    let ps_bitcode = metallib::parse(&ps_ml).unwrap().0;
    let ps_entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![
            make_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0, 0, 4),
            make_el(1, b"COLOR", semantic_kind::ARBITRARY, 1, 1, 3),
        ],
        outputs: vec![make_el(0, b"SV_Target", semantic_kind::TARGET, 0, 0, 4)],
        ..EntryInfo::default()
    };
    let parsed_ps = ok(module::parse(
        &cx,
        &ps_bitcode,
        b"parsed_ps",
        b"dxil:",
        module::Layout::Keep,
    ));
    let used_comp = used_pixel_input_components(&ps_entry, &parsed_ps).expect("component map");
    let mut ps_io = Io::default();
    let ops = [4, 5].into_iter().collect();
    ok(ps_io.add_signature_handlers_with_used_components(
        &ps_entry,
        &ops,
        &BTreeSet::new(),
        Some(&used_comp),
        false,
        false,
    ));
    let ps_shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: ps_io,
        bitcode: ps_bitcode,
        entry: ps_entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };
    let ps_refl = ps_shader.reflection();
    // reg 0: cols 0,1 (bits 0,1); reg 1: start_col=1 + rel 1 => abs col 2 (bit 6).
    let expected_scalars_lo = u64::from((1u32 << 0) | (1u32 << 1) | (1u32 << 6));
    assert_eq!(ps_refl.srv_slot_mask_lo, expected_scalars_lo);
    assert_eq!(ps_refl.srv_slot_mask_hi, 0);

    // SAFETY: a null chain is empty.
    let empty_args = unsafe { ArgChain::walk(core::ptr::null()) };
    let compiled_ps = ok(convert(&ps_shader, b"psmain", &cx, &empty_args));
    ok(module::optimize(&compiled_ps));
    let ps_ir_text = String::from_utf8(compiled_ps.print()).unwrap();
    assert!(
        ps_ir_text.contains("@psmain(<2 x float> %0, <2 x float> %1)"),
        "{ps_ir_text}"
    );
    assert!(
        ps_ir_text
            .contains("\"user(TEXCOORD0)\", !\"air.flat\", !\"air.arg_type_name\", !\"float2\""),
        "{ps_ir_text}"
    );
    assert!(
        ps_ir_text.contains("\"user(COLOR0)\", !\"air.flat\", !\"air.arg_type_name\", !\"float2\""),
        "{ps_ir_text}"
    );

    // Paired VS outputs SV_Position (row 0), TEXCOORD0.xyzw (row 1), COLOR0.xyz (row 2, start_col 1).
    let vs_mod = crate::llvm::Module::new(&cx, c"vs_trim");
    let vs_fn = ok(vs_mod.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
    let vs_bb = vs_fn.append_block(&cx, c"entry").unwrap();
    b.position_at_end(vs_bb);
    let vs_load = ok(vs_mod.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let vs_store = ok(vs_mod.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let in_v = b.call(vs_load, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    for col in 0..4u8 {
        let _ = b.call(vs_store, &[c32(5), c32(0), c32(0), c8(col), in_v]);
        let _ = b.call(vs_store, &[c32(5), c32(1), c32(0), c8(col), in_v]);
    }
    for col in 0..3u8 {
        let _ = b.call(vs_store, &[c32(5), c32(2), c32(0), c8(col), in_v]);
    }
    b.ret_void();

    let vs_ml = ok(writer::write(&vs_mod, &[]));
    let vs_bitcode = metallib::parse(&vs_ml).unwrap().0;
    let vs_entry = EntryInfo {
        kind: shader_kind::VERTEX,
        sm_major: 6,
        sm_minor: 0,
        name: b"vsmain".to_vec(),
        inputs: vec![make_el(0, b"POSITION", semantic_kind::ARBITRARY, 0, 0, 4)],
        outputs: vec![
            make_el(0, b"SV_Position", semantic_kind::POSITION, 0, 0, 4),
            make_el(1, b"TEXCOORD", semantic_kind::ARBITRARY, 1, 0, 4),
            make_el(2, b"COLOR", semantic_kind::ARBITRARY, 2, 1, 3),
        ],
        ..EntryInfo::default()
    };
    let mut vs_io = Io::default();
    ok(vs_io.add_signature_handlers(&vs_entry, &ops, &BTreeSet::new(), false, false));
    let vs_shader = DxilShader {
        program_type: shader_kind::VERTEX,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: vs_io,
        bitcode: vs_bitcode,
        entry: vs_entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };
    let live_vs = Sm50ShaderPsoVertexShaderData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_PSO_VERTEX_SHADER,
        // SV_Position (reg 0): 0..4, TEXCOORD0 (reg 1): x,y (4,5), COLOR0 (reg 2): abs col 2 (10).
        live_output_scalars: [0xf | (0b0011 << 4) | (1u32 << 10), 0, 0, 0],
    };
    // SAFETY: `live_vs` is a valid null-terminated node.
    let vs_args = unsafe { ArgChain::walk((&raw const live_vs).cast()) };
    let vertex_compiled = ok(convert(&vs_shader, b"vsmain", &cx, &vs_args));
    ok(module::optimize(&vertex_compiled));
    let vs_ir_text = String::from_utf8(vertex_compiled.print()).unwrap();
    assert!(
        vs_ir_text.contains("<{ <4 x float>, <2 x float>, <2 x float> }>"),
        "expected trimmed `<2 x float>` varyings for TEXCOORD0 and COLOR0:\n{vs_ir_text}"
    );
}

#[test]
fn wave3_dominator_cache_reuses_descriptors_across_if_and_discard() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{
        Declarations, ResourceRange, ResourceType, ShaderInfo, ShaderResourceViewInfo,
    };

    use crate::{
        abi::{SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{
                EntryInfo, Resource, ResourceFlags, SignatureElement, component_type,
                resource_class, resource_kind, semantic_kind, shader_kind,
            },
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"dom_cache_ps");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let handle_ty = tcx.ptr(i8_ty, 0);
    let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
    let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let ps_fn = ok(m.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = ps_fn.append_block(&cx, c"entry").unwrap();
    let then_bb = ps_fn.append_block(&cx, c"then_bb").unwrap();
    let else_bb = ps_fn.append_block(&cx, c"else_bb").unwrap();
    let merge_bb = ps_fn.append_block(&cx, c"merge_bb").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);

    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let discard_op = ok(m.get_or_insert_function(
        b"dx.op.discard",
        tcx.function(tcx.void(), &[i32_ty, i1_ty], false),
        &[],
    ));
    let create_handle = ok(m.get_or_insert_function(
        b"dx.op.createHandle",
        tcx.function(handle_ty, &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty], false),
        &[],
    ));
    let raw_load = ok(m.get_or_insert_function(
        b"dx.op.rawBufferLoad.f32",
        tcx.function(
            resret_f32,
            &[i32_ty, handle_ty, i32_ty, i32_ty, i8_ty, i32_ty],
            false,
        ),
        &[],
    ));

    let uv = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let h0 = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let r0 = b.call(
        raw_load,
        &[c32(139), h0, c32(0), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let cond_disc = b.fcmp(sys::REAL_OLT, uv, cx.const_real(f32_ty, 0.0));
    let _ = b.call(discard_op, &[c32(82), cond_disc]);
    // Post-discard in the same original block (`tail_bb` dominated by `entry_bb`).
    let r1 = b.call(
        raw_load,
        &[c32(139), h0, c32(16), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let cond_br = b.fcmp(sys::REAL_OGT, uv, cx.const_real(f32_ty, 0.5));
    b.cond_br(cond_br, then_bb, else_bb);

    b.position_at_end(then_bb);
    let h_then = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let r2 = b.call(
        raw_load,
        &[c32(139), h_then, c32(32), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let v_then = b.extract_value(r2, 0);
    b.br(merge_bb);

    b.position_at_end(else_bb);
    let h_else = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let r3 = b.call(
        raw_load,
        &[c32(139), h_else, c32(48), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let v_else = b.extract_value(r3, 0);
    b.br(merge_bb);

    b.position_at_end(merge_bb);
    let branch_v = b.phi(f32_ty);
    b.add_incoming(branch_v, v_then, then_bb);
    b.add_incoming(branch_v, v_else, else_bb);
    let h_merge = b.call(create_handle, &[c32(57), c8(0), c32(0), c32(0), c1(false)]);
    let r4 = b.call(
        raw_load,
        &[c32(139), h_merge, c32(64), cx.undef(i32_ty), c8(1), c32(4)],
    );
    let sum0 = b.fadd(b.extract_value(r0, 0), b.extract_value(r1, 0));
    let sum1 = b.fadd(branch_v, b.extract_value(r4, 0));
    let total = b.fadd(sum0, sum1);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), total]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;
    let sig_el = |id, name: &[u8], kind, start_row| SignatureElement {
        id,
        name: name.to_vec(),
        semantic_indices: vec![0],
        ty: component_type::F32,
        kind,
        interpolation: 1,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        0,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: ResourceType::NonApplicable,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: true,
            sampled: false,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![sig_el(0, b"TEXCOORD", semantic_kind::ARBITRARY, 0)],
        outputs: vec![sig_el(0, b"SV_Target", semantic_kind::TARGET, 0)],
        resources: vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::RAW_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let mut io = Io::default();
    let ops = [4, 5, 57, 82, 139].into_iter().collect();
    ok(io.add_signature_handlers(&entry, &ops, &BTreeSet::new(), false, false));
    let shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info,
        decls: Declarations::default(),
        io,
        bitcode: bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 4,
        ps_row_effect_deps: 0,
    };

    let rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 0, 1, 0, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let rs = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: rs.as_ptr().cast(),
        bytecode_length: rs.len(),
    };
    // SAFETY: `root` is a valid root-signature argument node with null `next`.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    // Verify pre-optimize IR directly so dominator caching (not LLVM GVN) is proved.
    let compiled = ok(convert(&shader, b"psmain", &cx, &args));
    let pre_ir = String::from_utf8(compiled.print()).unwrap();
    assert_eq!(
        pre_ir
            .matches("= load ptr addrspace(1), ptr addrspace(2)")
            .count(),
        1,
        "expected dominator cache to reuse descriptor pointer across discard and if/else:\n{pre_ir}"
    );
    assert_eq!(
        pre_ir.matches("= load i64, ptr addrspace(2)").count(),
        1,
        "expected dominator cache to reuse descriptor metadata across discard and if/else:\n{pre_ir}"
    );
}

#[test]
fn wave3_dead_ps_targets_prunes_fragment_stage_in_for_mrt_alpha_discard_and_wave_ops() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::{
        abi::{
            SM50_SHADER_PSO_PIXEL_SHADER, SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderPsoPixelShaderData,
            Sm50ShaderRootSignatureData,
        },
        dxil::{
            initialize::{DxilShader, compute_ps_row_effect_deps},
            metadata::called_ops,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, semantic_kind, shader_kind},
        },
    };

    assert!(module::wave3_opt_enabled());
    let cx = Context::new();
    let m = crate::llvm::Module::new(&cx, c"dead_ps_targets_stage_in");
    let tcx = cx.tcx();
    let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
    let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
    let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

    let ps_fn = ok(m.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
    let entry_bb = ps_fn.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);

    let load_in = ok(m.get_or_insert_function(
        b"dx.op.loadInput.f32",
        tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        &[],
    ));
    let store_out = ok(m.get_or_insert_function(
        b"dx.op.storeOutput.f32",
        tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        &[],
    ));
    let discard_op = ok(m.get_or_insert_function(
        b"dx.op.discard",
        tcx.function(tcx.void(), &[i32_ty, i1_ty], false),
        &[],
    ));
    let wave_first = ok(m.get_or_insert_function(
        b"dx.op.waveReadLaneFirst.f32",
        tcx.function(f32_ty, &[i32_ty, f32_ty], false),
        &[],
    ));

    // TEXCOORD0 (id 0): .w feeds discard, .x feeds waveReadLaneFirst -> SV_Target0.
    let in0_x = b.call(load_in, &[c32(4), c32(0), c32(0), c8(0), cx.undef(i32_ty)]);
    let in0_w = b.call(load_in, &[c32(4), c32(0), c32(0), c8(3), cx.undef(i32_ty)]);
    let disc_cond = b.fcmp(sys::REAL_OLT, in0_w, cx.const_real(f32_ty, 0.5));
    let _ = b.call(discard_op, &[c32(82), disc_cond]);
    let w0 = b.call(wave_first, &[c32(118), in0_x]);

    // TEXCOORD1 (id 1): feeds only SV_Target1.
    let in1_x = b.call(load_in, &[c32(4), c32(1), c32(0), c8(0), cx.undef(i32_ty)]);
    let _ = b.call(store_out, &[c32(5), c32(1), c32(0), c8(0), in1_x]);

    // TEXCOORD2 (id 2): feeds only SV_Target0.
    let in2_x = b.call(load_in, &[c32(4), c32(2), c32(0), c8(0), cx.undef(i32_ty)]);
    let out0 = b.fadd(w0, in2_x);
    let _ = b.call(store_out, &[c32(5), c32(0), c32(0), c8(0), out0]);
    b.ret_void();

    let ml = ok(writer::write(&m, &[]));
    let bc = metallib::parse(&ml).unwrap().0;
    let sig_in = |id, start_row| SignatureElement {
        id,
        name: b"TEXCOORD".to_vec(),
        semantic_indices: vec![id],
        ty: component_type::F32,
        kind: semantic_kind::ARBITRARY,
        interpolation: 2,
        rows: 1,
        cols: 4,
        start_row,
        start_col: 0,
    };
    let sig_rt = |id| SignatureElement {
        id,
        name: b"SV_Target".to_vec(),
        semantic_indices: vec![id],
        ty: component_type::F32,
        kind: semantic_kind::TARGET,
        interpolation: 0,
        rows: 1,
        cols: 4,
        start_row: id.cast_signed(),
        start_col: 0,
    };
    let entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![sig_in(0, 0), sig_in(1, 1), sig_in(2, 2)],
        outputs: vec![sig_rt(0), sig_rt(1)],
        ..EntryInfo::default()
    };
    let ops = called_ops(&m);
    let mut io = Io::default();
    ok(io.add_signature_handlers(&entry, &ops, &BTreeSet::new(), false, false));
    let (lane_index_arg, lane_count_arg) = io.add_wave_inputs(&ops, shader_kind::PIXEL);
    let ps_row_effect_deps = compute_ps_row_effect_deps(&entry, &m, io.pso_valid_output_reg_mask);
    assert_ne!(ps_row_effect_deps >> 127, 0);
    // Row 0 feeds DISCARD (always live, bit 8) so it appears under every live target mask too.
    assert_eq!(
        (ps_row_effect_deps & 0x1ff) as u16,
        (1 << 0) | (1 << 1) | (1 << 8)
    );
    assert_eq!(((ps_row_effect_deps >> 9) & 0x1ff) as u16, 1 << 1);
    assert_eq!(((ps_row_effect_deps >> 18) & 0x1ff) as u16, 1 << 0);

    let shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io,
        bitcode: bc,
        entry,
        lane_index_arg,
        lane_count_arg,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 4,
        ps_row_effect_deps,
    };
    let refl = shader.reflection();
    let unpacked = u128::from(refl.uav_slot_mask)
        | (u128::from(refl.argument_table_qwords) << 64)
        | (u128::from(refl.constant_buffer_slot_mask) << 96)
        | (u128::from(refl.sampler_slot_mask) << 112);
    assert_eq!(unpacked, ps_row_effect_deps);

    let rts0: Vec<u32> = vec![1, 0, 24, 0, 0, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let rs = container::build(&[(fourcc::RTS0, &part)]).unwrap();

    let compile_ps = |pixel_formats: [u32; 8]| -> String {
        let mut ps_node = Sm50ShaderPsoPixelShaderData {
            next: core::ptr::null_mut(),
            r#type: SM50_SHADER_PSO_PIXEL_SHADER,
            sample_mask: u32::MAX,
            dual_source_blending: 0,
            disable_depth_output: 1,
            unorm_output_reg_mask: 0,
            pixel_formats,
        };
        let root = Sm50ShaderRootSignatureData {
            next: (&raw mut ps_node).cast(),
            r#type: SM50_SHADER_ROOT_SIGNATURE,
            bytecode: rs.as_ptr().cast(),
            bytecode_length: rs.len(),
        };
        // SAFETY: `root` and `ps_node` form a valid null-terminated chain.
        let args = unsafe { ArgChain::walk((&raw const root).cast()) };
        let compiled = ok(convert(&shader, b"psmain", &cx, &args));
        ok(module::optimize(&compiled));
        let _written = ok(writer::write(&compiled, &[]));
        String::from_utf8(compiled.print()).unwrap()
    };

    // Baseline: all targets live -> TEXCOORD0, TEXCOORD1, TEXCOORD2 all in FragmentStageIn.
    let all_live = compile_ps([0; 8]);
    assert!(all_live.contains("TEXCOORD0"), "{all_live}");
    assert!(all_live.contains("TEXCOORD1"), "{all_live}");
    assert!(all_live.contains("TEXCOORD2"), "{all_live}");
    assert_eq!(
        all_live.matches("air.render_target").count(),
        2,
        "{all_live}"
    );

    // Partial MRT: target 1 dead -> TEXCOORD1 pruned, TEXCOORD0 & TEXCOORD2 kept + wave ops ok.
    let partial_mrt = compile_ps([80, u32::MAX, 0, 0, 0, 0, 0, 0]);
    assert!(partial_mrt.contains("TEXCOORD0"), "{partial_mrt}");
    assert!(!partial_mrt.contains("TEXCOORD1"), "{partial_mrt}");
    assert!(partial_mrt.contains("TEXCOORD2"), "{partial_mrt}");
    assert_eq!(
        partial_mrt.matches("air.render_target").count(),
        1,
        "{partial_mrt}"
    );

    // Alpha-masked (`dead_ps_targets = 0xFF`): only TEXCOORD0 (discard) stays in FragmentStageIn.
    let alpha_only = compile_ps([u32::MAX; 8]);
    assert!(alpha_only.contains("TEXCOORD0"), "{alpha_only}");
    assert!(!alpha_only.contains("TEXCOORD1"), "{alpha_only}");
    assert!(!alpha_only.contains("TEXCOORD2"), "{alpha_only}");
    assert!(!alpha_only.contains("air.render_target"), "{alpha_only}");
    assert!(alpha_only.contains("air.discard_fragment"), "{alpha_only}");
}

#[test]
fn sv_position_fma_and_fdiv_lowering_is_invariant_between_depth_prepass_and_base_pass() {
    use std::collections::BTreeSet;

    use airconv_ir::shader_info::{Declarations, ShaderInfo};

    use crate::{
        dxil::{
            initialize::DxilShader,
            signature::Io,
            types::{EntryInfo, SignatureElement, component_type, op, semantic_kind, shader_kind},
        },
        llvm::Module,
    };

    let build_vs = |with_varying: bool, disable_refactoring: bool| -> (String, String) {
        let cx = Context::new();
        let module = Module::new(&cx, c"pos_invariance_vs");
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.float());
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let load_in = ok(module.add_function(
            b"dx.op.loadInput.f32",
            tcx.function(f32_ty, &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty], false),
        ));
        let store_out = ok(module.add_function(
            b"dx.op.storeOutput.f32",
            tcx.function(tcx.void(), &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty], false),
        ));
        let vs_fn = ok(module.add_function(b"vsmain", tcx.function(tcx.void(), &[], false)));
        let bb = vs_fn.append_block(&cx, c"entry").unwrap();
        let builder = Builder::new(&cx);
        builder.position_at_end(bb);

        let in_x = builder.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(0), cx.undef(i32_ty)],
        );
        let in_y = builder.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(1), cx.undef(i32_ty)],
        );
        let in_z = builder.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(2), cx.undef(i32_ty)],
        );
        let in_w = builder.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), c32(0), c8(3), cx.undef(i32_ty)],
        );

        // Position chain:
        // pos.x = fadd(fmul(in_x, in_y), in_z) (shared with varying in BasePass!)
        // pos.y = fadd(fdiv(in_y, 65535.0), in_z)
        // pos.z = fdiv(in_z, in_w)
        // pos.w = !dx.precise fadd(fmul(in_x, in_w), in_y)
        let shared_mul = builder.fmul(in_x, in_y);
        let pos_x = builder.fadd(shared_mul, in_z);
        let div_const = builder.fdiv(in_y, cx.const_real(f32_ty, 65535.0));
        let pos_y = builder.fadd(div_const, in_z);
        let pos_z = builder.fdiv(in_z, in_w);

        let prec_mul = builder.fmul(in_x, in_w);
        let pos_w = builder.fadd(prec_mul, in_y);
        let precise_name = b"dx.precise";
        // SAFETY: `cx` is live and `precise_name` has length 10.
        let precise_kind =
            unsafe { sys::get_md_kind_id_in_context(cx.raw(), precise_name.as_ptr().cast(), 10) };
        let empty_md = cx.md_node(&[]);
        // SAFETY: `cx` is live and `empty_md` belongs to it.
        let precise_val = unsafe { sys::metadata_as_value(cx.raw(), empty_md) };
        // SAFETY: `prec_mul` is a live instruction of `cx`.
        unsafe { sys::set_metadata(prec_mul.raw(), precise_kind, precise_val) };
        // SAFETY: `pos_w` is a live instruction of `cx`.
        unsafe { sys::set_metadata(pos_w.raw(), precise_kind, precise_val) };

        let _ = builder.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(0), pos_x],
        );
        let _ = builder.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(1), pos_y],
        );
        let _ = builder.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(2), pos_z],
        );
        let _ = builder.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), c32(0), c8(3), pos_w],
        );

        let mut outputs = vec![SignatureElement {
            id: 0,
            name: b"SV_Position".to_vec(),
            semantic_indices: vec![0],
            ty: component_type::F32,
            kind: semantic_kind::POSITION,
            interpolation: 1,
            rows: 1,
            cols: 4,
            start_row: 0,
            start_col: 0,
        }];
        if with_varying {
            let vary = builder.fadd(shared_mul, in_w);
            let _ = builder.call(
                store_out,
                &[c32(op::STORE_OUTPUT), c32(1), c32(0), c8(0), vary],
            );
            outputs.push(SignatureElement {
                id: 1,
                name: b"TEXCOORD".to_vec(),
                semantic_indices: vec![0],
                ty: component_type::F32,
                kind: semantic_kind::ARBITRARY,
                interpolation: 1,
                rows: 1,
                cols: 1,
                start_row: 1,
                start_col: 0,
            });
        }
        builder.ret_void();

        let ml = ok(writer::write(&module, &[]));
        let bc = metallib::parse(&ml).unwrap().0;
        let entry = EntryInfo {
            kind: shader_kind::VERTEX,
            sm_major: 6,
            sm_minor: 0,
            name: b"vsmain".to_vec(),
            inputs: vec![SignatureElement {
                id: 0,
                name: b"POSITION".to_vec(),
                semantic_indices: vec![0],
                ty: component_type::F32,
                kind: semantic_kind::ARBITRARY,
                interpolation: 1,
                rows: 1,
                cols: 4,
                start_row: 0,
                start_col: 0,
            }],
            outputs,
            shader_flags: if disable_refactoring { 0x2 } else { 0 },
            ..EntryInfo::default()
        };
        let mut io = Io::default();
        let io_ops = [op::LOAD_INPUT, op::STORE_OUTPUT].into_iter().collect();
        ok(io.add_signature_handlers(&entry, &io_ops, &BTreeSet::new(), false, false));
        let shader = DxilShader {
            program_type: shader_kind::VERTEX,
            info: ShaderInfo::default(),
            decls: Declarations::default(),
            io,
            bitcode: bc,
            entry,
            lane_index_arg: u32::MAX,
            lane_count_arg: u32::MAX,
            include_helper_lanes: false,
            quads_2d: false,
            gs_locks: 0,
            capture_hash: 0,
            writes_uav: false,
            writes_buffer_uav: false,
            vs_reads_texture_bit: 0,
            ps_non_target_effect_bit: 0,
            ps_row_effect_deps: 0,
        };
        // SAFETY: empty chain.
        let args = unsafe { ArgChain::walk(core::ptr::null()) };
        let out_cx = Context::new();
        let compiled = ok(convert(&shader, b"vsmain", &out_cx, &args));
        let pre_ir = String::from_utf8(compiled.print()).unwrap();
        ok(module::optimize(&compiled));
        let _written = ok(writer::write(&compiled, &[]));
        let opt_ir = String::from_utf8(compiled.print()).unwrap();
        (pre_ir, opt_ir)
    };

    let (depth_pre, depth_opt) = build_vs(false, false);
    let (base_pre, base_opt) = build_vs(true, false);

    // `convert()` must still keep `reassoc`, `arcp`, `contract` OFF on position_slice.
    assert!(depth_pre.contains("fmul nsz afn float"), "{depth_pre}");
    assert!(base_pre.contains("fmul nsz afn float"), "{base_pre}");

    // Post-`optimize()` Depth Prepass and BasePass both emit identical `@air.fma.f32` calls for
    // `SV_Position` (even though `shared_mul` has 2 uses in BasePass) and fuse `fdiv(_, 65535.0)`.
    for ir in [&depth_opt, &base_opt] {
        assert_eq!(
            ir.matches("call nsz afn float @air.fma.f32(").count(),
            2,
            "expected 2 deterministic nsz afn FMAs (shared_mul+z and fdiv(65535)+z):\n{ir}"
        );
        assert!(
            ir.contains("fdiv nsz arcp afn float"),
            "expected dynamic position fdiv to gain arcp without reassoc/contract:\n{ir}"
        );
        assert!(
            !ir.contains("fdiv nsz arcp reassoc"),
            "position fdiv must not gain reassoc:\n{ir}"
        );
    }

    // `!dx.precise` ops and `SHADER_FLAG_DISABLE_MATH_REFACTORING` remain completely untouched.
    let (_, disabled_opt) = build_vs(true, true);
    assert!(!disabled_opt.contains("@air.fma"), "{disabled_opt}");
    assert!(!disabled_opt.contains("arcp"), "{disabled_opt}");
    assert_eq!(
        disabled_opt.matches("fdiv float").count(),
        2,
        "{disabled_opt}"
    );
}
