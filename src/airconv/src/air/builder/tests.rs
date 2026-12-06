//! Tests of the AIR builder: barrier declarations, refusals, shader flags and overload spellings.

use std::collections::BTreeMap;

use super::{
    AirBuilder, Lod, MemFlags, MemoryAccess, SampleAt, SampleType, Signedness, Texture, TextureKind,
};
use crate::{
    abi::{SM50_SHADER_FLAG_DEFUSE_FMA, SM50_SHADER_FLAG_SAMPLE_NAN_TO_ZERO},
    air::ty::AirTypes,
    api::Error,
    llvm::{Builder, Context, Ty, TyCx, Val, sys},
    module,
};

/// The value of `result`, or a panic showing the error's text (`Error` has no `Debug`).
fn ok<T>(result: Result<T, Error>) -> T {
    result.unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(e.text())))
}

/// The error text of `result`, which must be an error.
fn error_text<T>(result: Result<T, Error>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => String::from_utf8_lossy(e.text()).into_owned(),
    }
}

/// Each `declare … @air.*` of a module's text by name, its attribute group written out.
///
/// `declare void @f(i32) #0` with `attributes #0 = { nounwind }` reads
/// `declare void @f(i32) ;; nounwind`.
fn declarations(text: &str) -> BTreeMap<String, String> {
    let groups: BTreeMap<&str, &str> = text
        .lines()
        .filter_map(|line| {
            let (group, attrs) = line.strip_prefix("attributes ")?.split_once(" = { ")?;
            Some((group, attrs.strip_suffix(" }")?))
        })
        .collect();
    text.lines()
        .filter(|line| line.starts_with("declare ") && line.contains(" @air."))
        .map(|line| {
            let name = line.split_once(" @").unwrap().1.split_once('(').unwrap().0;
            let normal = match line.rsplit_once(" #") {
                Some((head, group)) if group.bytes().all(|b| b.is_ascii_digit()) => {
                    format!("{head} ;; {}", groups[format!("#{group}").as_str()])
                }
                _ => format!("{line} ;; "),
            };
            (name.to_owned(), normal)
        })
        .collect()
}

/// A module with one function `f(params…)` positioned at its entry, for `test`.
fn with_function(
    params: fn(&TyCx) -> Vec<Ty>,
    shader_flags: u32,
    test: impl FnOnce(&AirBuilder<'_, '_>, &[Val<'_>]),
) -> String {
    let cx = Context::new();
    let m = module::initialize(&cx, c"t");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let params = params(tcx);
    let f = ok(m.add_function(b"f", tcx.function(tcx.void(), &params, false)));
    let b = Builder::new(&cx);
    b.position_at_end(f.append_block(&cx, c"entry").unwrap());
    let args: Vec<Val<'_>> = (0..params.len())
        .map(|i| f.param(tcx, u32::try_from(i).unwrap()).unwrap())
        .collect();
    test(&AirBuilder::new(&b, &m, &types, shader_flags), &args);
    b.ret_void();
    String::from_utf8_lossy(&m.print()).into_owned()
}

/// The barrier pass's declaration (G1b) and `create_barrier`'s print the same.
#[test]
fn barrier_declaration_matches_the_pass() {
    let cx = Context::new();
    let pass = module::initialize(&cx, c"pass");
    let (declared, _) = module::passes::declare_simdgroup_barrier(pass.raw());
    assert!(!declared.is_null());
    let pass_text = String::from_utf8_lossy(&pass.print()).into_owned();
    let ours = with_function(
        |_| Vec::new(),
        0,
        |air, _| {
            ok(air.create_barrier(MemFlags::THREADGROUP, true));
        },
    );
    let name = "air.simdgroup.barrier";
    let theirs = declarations(&pass_text).remove(name);
    assert!(theirs.is_some(), "{pass_text}");
    assert_eq!(theirs, declarations(&ours).remove(name));
}

/// Where the C++ answered null or called with a null operand, the method answers an error.
#[test]
fn null_answers_are_errors() {
    let texture = |kind, sample_type| Texture {
        kind,
        sample_type,
        memory_access: MemoryAccess::ReadWrite,
    };
    let mut texts = Vec::new();
    with_function(
        |_| Vec::new(),
        0,
        |air, _| {
            let tex2d = texture(TextureKind::Texture2d, SampleType::Float);
            let handle = air
                .builder()
                .cx()
                .null(air.texture_handle_type(TextureKind::Texture2d));
            let sampler = air.builder().cx().null(air.sampler_handle_type());
            let pos = air.get_int2(0, 0);
            let float = air.get_float(0.0);
            let value = air.builder().cx().null(air.float_ty(4));
            texts.push(error_text(air.create_texture_atomic_rmw(
                &tex2d,
                handle,
                sys::ATOMIC_RMW_BIN_OP_ADD,
                pos,
                value,
                None,
            )));
            let depth = texture(TextureKind::Depth2d, SampleType::Uint);
            texts.push(error_text(
                air.create_atomic_cmpxchg(&depth, handle, pos, value, value, None),
            ));
            let at = SampleAt {
                coord: air.get_float2(0.0, 0.0),
                array_index: None,
                offset: Some(pos),
            };
            texts.push(error_text(air.create_sample_cmp(
                &tex2d,
                handle,
                sampler,
                &at,
                float,
                &Lod::Level(float),
            )));
            let array = texture(TextureKind::Texture2dArray, SampleType::Float);
            texts.push(error_text(air.create_sample(
                &array,
                handle,
                sampler,
                &at,
                &Lod::Level(float),
            )));
            texts.push(error_text(air.create_derivative(pos, false)));
            texts.push(error_text(air.create_fma(float, float, pos)));
            texts.push(error_text(air.create_atomic_rmw(
                sys::ATOMIC_RMW_BIN_OP_ADD,
                float,
                float,
            )));
            texts.push(error_text(
                air.create_set_mesh_position(air.get_int(0), value),
            ));
        },
    );
    assert_eq!(
        texts,
        [
            "invalid operation: atomic operation on non integer texture.",
            "invalid operation: atomic operation on depth texture.",
            "invalid operation: compare on non depth texture.",
            "invalid operation: air.sample_texture_2d_array.v4f32 lacks an operand.",
            "invalid operation: derivative on non-fp type.",
            "invalid operation: fma has unmatched operand types.",
            "invalid operation: atomicrmw: not a pointer.",
            "invalid operation: air.set_position_mesh lacks an operand.",
        ]
    );
}

/// The two shader flags: NaN sample coordinates zeroed by a select, FMA as a multiply and an add.
#[test]
fn shader_flags_zero_nan_coordinates_and_defuse_fma() {
    let tex2d = Texture {
        kind: TextureKind::Texture2d,
        sample_type: SampleType::Float,
        memory_access: MemoryAccess::Sample,
    };
    let params = |tcx: &TyCx| {
        let float = tcx.float();
        vec![tcx.vector(float, 2), float, float, float]
    };
    let run = |flags| {
        with_function(params, flags, |air, args| {
            let handle = air.builder().cx().null(air.texture_handle_type(tex2d.kind));
            let sampler = air.builder().cx().null(air.sampler_handle_type());
            let at = SampleAt {
                coord: args[0],
                array_index: None,
                offset: air.get_offset(&tex2d, [1, -1, 0]),
            };
            ok(air.create_sample(&tex2d, handle, sampler, &at, &Lod::Level(args[1])));
            ok(air.create_fma(args[1], args[2], args[3]));
        })
    };
    let plain = run(0);
    let flagged = run(SM50_SHADER_FLAG_SAMPLE_NAN_TO_ZERO | SM50_SHADER_FLAG_DEFUSE_FMA);
    assert!(plain.contains("call float @air.fma.f32(") && !plain.contains("select"));
    assert!(plain.contains("<2 x i32> <i32 1, i32 -1>, i1 true, float %1, float 0.000000e+00"));
    assert!(!flagged.contains("@air.fma") && flagged.contains("fmul") && flagged.contains("fadd"));
    assert!(flagged.contains("icmp ugt <2 x i32>") && flagged.contains("select <2 x i1>"));
}

/// `getTypeOverloadSuffix`'s spellings.
#[test]
fn type_overload_suffix_matches_the_cxx() {
    let mut spelled = Vec::new();
    with_function(
        |_| Vec::new(),
        0,
        |air, _| {
            let tcx = air.builder().cx().tcx();
            let (int, float, half) = (tcx.int(32), tcx.float(), tcx.half());
            let cases = [
                (tcx.vector(float, 4), Signedness::DontCare),
                (float, Signedness::Unsigned),
                (tcx.vector(half, 2), Signedness::Signed),
                (int, Signedness::Signed),
                (tcx.int(16), Signedness::Unsigned),
                (tcx.ptr(int, 1), Signedness::Unsigned),
                (tcx.ptr(tcx.vector(int, 4), 3), Signedness::DontCare),
                (tcx.double(), Signedness::DontCare),
            ];
            for (ty, sign) in cases {
                spelled.push(String::from_utf8(air.type_overload_suffix(ty, sign)).unwrap());
            }
        },
    );
    let expected = [
        ".v4f32",
        ".f.f32",
        ".f.v2f16",
        ".s.i32",
        ".u.i16",
        ".u.p1i32",
        ".p3v4i32",
        ".unknown_type_overload",
    ];
    assert_eq!(spelled, expected);
}

/// Typed interpolation intrinsics emit the requested return type and attributes.
#[test]
fn typed_interpolation_intrinsics_emit_expected_overloads() {
    let text = with_function(
        |tcx| vec![tcx.ptr(tcx.named_struct(c"struct._interpolant_t"), 1)],
        0,
        |air, args| {
            let tcx = air.builder().cx().tcx();
            let interpolant = args[0];
            let sample = air.get_int(1);
            let offset = air.get_float2(0.25, -0.5);
            let types = [
                air.float_ty(1),
                air.float_ty(2),
                air.float_ty(3),
                air.float_ty(4),
                air.half_ty(1),
                tcx.vector(air.half_ty(1), 2),
            ];
            for ty in types {
                for perspective in [true, false] {
                    ok(air.create_interpolate_at_center_typed(interpolant, perspective, ty));
                    ok(air.create_interpolate_at_centroid_typed(interpolant, perspective, ty));
                    ok(air.create_interpolate_at_sample_typed(
                        interpolant,
                        sample,
                        perspective,
                        ty,
                    ));
                    ok(air.create_interpolate_at_offset_typed(
                        interpolant,
                        offset,
                        perspective,
                        ty,
                    ));
                }
            }
        },
    );
    let decls = declarations(&text);
    for suffix in ["f32", "v2f32", "v3f32", "v4f32", "f16", "v2f16"] {
        for mode in ["perspective", "no_perspective"] {
            for kind in ["center", "centroid", "offset"] {
                let name = format!("air.interpolate_{kind}_{mode}.{suffix}");
                let decl = decls.get(&name).unwrap_or_else(|| panic!("missing {name}"));
                assert!(decl.contains("readonly"), "{decl}");
            }
            let sample_name = format!("air.interpolate_sample_{mode}.{suffix}");
            let sample_decl = decls
                .get(&sample_name)
                .unwrap_or_else(|| panic!("missing {sample_name}"));
            assert!(
                sample_decl.contains("memory(argmem: readwrite)")
                    && !sample_decl.contains("memory(argmem: read)"),
                "{sample_decl}"
            );
        }
    }
}

#[test]
fn create_is_nan_supports_half_scalar_and_vector() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"isnan_half.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let scalar_half = tcx.half();
    let vec4_half = tcx.vector(scalar_half, 4);
    let f = ok(m.add_function(
        b"f",
        tcx.function(tcx.void(), &[scalar_half, vec4_half], false),
    ));
    let b = Builder::new(&cx);
    b.position_at_end(f.append_block(&cx, c"entry").unwrap());
    let air = AirBuilder::new(&b, &m, &types, 0);
    let _s = air.create_is_nan(f.param(tcx, 0).unwrap());
    let _v = air.create_is_nan(f.param(tcx, 1).unwrap());
    b.ret_void();

    let mut msg = core::ptr::null_mut();
    // SAFETY: `m` is a live module; `msg` is writable.
    let broken = unsafe { sys::verify_module(m.raw(), sys::RETURN_STATUS_ACTION, &raw mut msg) };
    if !msg.is_null() {
        // SAFETY: `msg` is a NUL-terminated string allocated by `verify_module`.
        let text = unsafe { core::ffi::CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `msg` was allocated by `verify_module`.
        unsafe { sys::dispose_message(msg) };
        assert_eq!(broken, 0, "verifier failed: {text}");
    }
    assert_eq!(broken, 0);

    let ir = String::from_utf8(m.print()).unwrap();
    assert!(ir.contains("bitcast half %0 to i16"), "{ir}");
    assert!(ir.contains("and i16 "), "{ir}");
    assert!(ir.contains("32767"), "{ir}");
    assert!(ir.contains("icmp ugt i16 "), "{ir}");
    assert!(ir.contains("31744"), "{ir}");
    assert!(ir.contains("bitcast <4 x half> %1 to <4 x i16>"), "{ir}");
    assert!(ir.contains("icmp ugt <4 x i16> "), "{ir}");
}

#[test]
fn sample_intrinsics_omit_convergent_only_in_non_fragment_stage() {
    let build_for_stage = |is_fragment: bool| {
        let cx = Context::new();
        let m = module::initialize(&cx, c"sample_stage.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_2d_t"), 1);
        let depth_ty = tcx.ptr(tcx.named_struct(c"struct._depth_2d_t"), 1);
        let samp_ty = tcx.ptr(tcx.named_struct(c"struct._sampler_t"), 2);
        let vec2 = tcx.vector(tcx.float(), 2);
        let f = ok(m.add_function(
            b"f",
            tcx.function(tcx.void(), &[tex_ty, depth_ty, samp_ty, vec2], false),
        ));
        let b = Builder::new(&cx);
        b.position_at_end(f.append_block(&cx, c"entry").unwrap());
        let air = AirBuilder::new(&b, &m, &types, 0).with_fragment(is_fragment);
        let tex = Texture {
            kind: TextureKind::Texture2d,
            sample_type: SampleType::Float,
            memory_access: MemoryAccess::Sample,
        };
        let depth = Texture {
            kind: TextureKind::Depth2d,
            sample_type: SampleType::Float,
            memory_access: MemoryAccess::Sample,
        };
        let tex_handle = f.param(tcx, 0).unwrap();
        let depth_handle = f.param(tcx, 1).unwrap();
        let samp = f.param(tcx, 2).unwrap();
        let coord = f.param(tcx, 3).unwrap();
        let offset = cx.null(tcx.vector(tcx.int(32), 2));
        let at = SampleAt {
            coord,
            array_index: None,
            offset: Some(offset),
        };
        let zero = cx.const_real(tcx.float(), 0.0);
        let lod = Lod::Level(zero);
        let _ = ok(air.create_sample(&tex, tex_handle, samp, &at, &lod));
        let _ = ok(air.create_sample_cmp(&depth, depth_handle, samp, &at, zero, &lod));
        let _ = ok(air.create_calculate_lod(&tex, tex_handle, samp, coord));
        b.ret_void();
        declarations(&String::from_utf8(m.print()).unwrap())
    };

    let non_frag = build_for_stage(false);
    for name in [
        "air.sample_texture_2d.v4f32",
        "air.sample_compare_depth_2d.f32",
        "air.calculate_clamped_lod_texture_2d",
        "air.calculate_unclamped_lod_texture_2d",
    ] {
        let decl = non_frag
            .get(name)
            .unwrap_or_else(|| panic!("missing {name} in {non_frag:?}"));
        assert!(
            !decl.contains("convergent"),
            "non-fragment stage must omit convergent on {name}: {decl}"
        );
    }

    let frag = build_for_stage(true);
    for name in [
        "air.sample_texture_2d.v4f32",
        "air.sample_compare_depth_2d.f32",
        "air.calculate_clamped_lod_texture_2d",
        "air.calculate_unclamped_lod_texture_2d",
    ] {
        let decl = frag
            .get(name)
            .unwrap_or_else(|| panic!("missing {name} in {frag:?}"));
        assert!(
            decl.contains("convergent"),
            "fragment stage must retain convergent on {name}: {decl}"
        );
    }
}
