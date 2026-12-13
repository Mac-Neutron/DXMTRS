//! D3D9 shaders lowered into the DXBC instruction IR, which airconv's DXBC lowering takes to AIR.
//!
//! The oracle is D3D9's MSL emitter (`mtld3d-core`'s `dxso/emit.rs`): what it writes is what a
//! player sees, so each instruction lowers to the same operations in the same order, and a
//! construct it refuses, or that Metal refuses in the MSL it writes, is refused here as
//! [`LowerError::Unsupported`]. D3D9-only semantics expand into plain IR (`lit`, `nrm`, the
//! `m4x4` family, predicates, `loop aL`, relative constants, the source modifiers), and
//! `call`/`callnz` are inlined at their call sites.
//!
//! Every D3D9 register lives in the DXBC temporary file, outputs included: they are written
//! back to the output registers only at the end, after the epilogue `emit.rs` runs (the vertex
//! fixups; the pixel alpha test, fog and sRGB encode). [`ROWS`] is the opcode table both stages
//! are checked against, one row per opcode and control.

use std::collections::BTreeMap;

use super::{
    DxsoProgram, Semantic, SemanticSet, TextureType,
    ir::{CmpFunc, Declaration, InstrFlags, Instruction, RegKind, ShaderType, SrcModifier},
    opcode::Opcode,
    spec::{VariantFlags, VariantKey, VsSpec},
};
use crate::{
    cfg::Cfg,
    handlers::SignatureState,
    ir::{BasicBlock, BlockId},
};

mod inline;
mod ops;
mod ps;
mod ps1;
mod regs;
mod vs;

/// A lowered stage: its blocks, its signature and handlers, and the semantics it outputs.
pub struct Lowered {
    pub cfg: Cfg,
    pub io: SignatureState,
    /// The SM3 extra semantics a vertex shader outputs ([`SemanticSet::vs_outputs`]).
    pub outputs: SemanticSet,
}

/// What the lowering refuses.
#[derive(Debug, PartialEq, Eq)]
pub enum LowerError {
    /// An instruction, operand or register `emit.rs` (or Metal, in the MSL it writes) refuses.
    ///
    /// `opcode` is the `D3DSIO_*` value of the instruction it appears in.
    Unsupported { opcode: u16, what: &'static str },
}

/// The constant-buffer ranges the lowering reads; the bindings map each to its Metal slot.
pub mod range {
    /// `c#`, `float4` rows.
    pub const FLOAT: u32 = 0;
    /// `i#`, `int4` rows; declared only for a dynamic integer constant.
    pub const INT: u32 = 1;
    /// `b#`, one `uint` bit mask, read only as its first word.
    pub const BOOL: u32 = 2;
    /// `PosFixup`: row 0 is `(x, y, z, w)`, row 1's first word `depth_bias` (five floats).
    pub const POS_FIXUP: u32 = 3;
    /// `VsDraw`: row 0 `point`, 1 `point_scale`, 2-5 `inv_view`, 6-11 `clip`.
    pub const VS_DRAW: u32 = 4;
    /// The vertex LOD table, one `float2` per sampler slot, read one word at a time.
    pub const VS_LOD: u32 = 5;
    /// The alpha test's reference, one `float`, read only as its first word.
    pub const ALPHA_REF: u32 = 6;
    /// `fog_data`: row 0 the fog colour, row 1 `(start, end, density, depth bias)`.
    pub const FOG: u32 = 7;
    /// The pixel LOD table, one `float4` row per sampler slot: `(bias, 2^bias, offset, floor)`.
    pub const LOD_BIAS: u32 = 8;
    /// `PsDraw`: row 0 `vpos_scale`.
    pub const PS_DRAW: u32 = 9;
    /// `bump_env`, two rows a texture stage.
    ///
    /// Row `2n` is stage `n`'s matrix `(m00, m01, m10, m11)`, row `2n + 1` its `(lscale,
    /// loffset, 0, 0)`; declared only for a program with a bump op or a source of token type
    /// 11 ([`super::BUMP_ENV_ROWS`]).
    pub const BUMP_ENV: u32 = 10;
    /// The pixel sub-texel table, one `float2` per sampler slot (`PS_SUBTEXEL_SLOT`).
    pub const SUBTEXEL: u32 = 11;
}

/// `VsDraw`'s first user clip plane row.
pub const VS_DRAW_CLIP_ROW: u32 = 6;
/// The most user clip planes D3D9 has (`D3DMAXUSERCLIPPLANES`), the rows `VsDraw` holds.
pub const MAX_CLIP_PLANES: u8 = 6;

/// The vertex window's first `c#`.
///
/// A direct read of `c<VS_WINDOW + r>`, `r` below 12, reads `VsDraw` row `r`. No valid shader
/// names it (D3D9 here has 256 vertex constants); the fixed-function builder reads the rows no
/// `c#` holds through it. A `def` there is the `def`, and a relative read reads the `c#` buffer.
pub const VS_WINDOW: u16 = 2032;
/// The window's `PosFixup` register.
///
/// A direct read of it reads `PosFixup` row 0, and a program that reads it clamps its depth to
/// `[0, w]` under `pos_fixup.z != 0` after the depth bias.
pub const VS_WINDOW_POS_FIXUP: u16 = VS_WINDOW + 12;
/// The clip basis output register.
///
/// `vs_3_0`'s `dcl_position o31`: the user clip planes are dotted with its value instead of the
/// position, and it is neither a varying nor in the signature.
pub const VS_CLIP_BASIS_OUTPUT: u16 = 31;
/// `bump_env`'s rows.
///
/// A pixel source of token type 11 (`RegKind::Output`) at index `r` reads row `r` (no valid
/// pixel shader names that type); an index past them is refused.
pub const BUMP_ENV_ROWS: u16 = 16;

/// The varying name of the base member `fog_z`, which carries no semantic.
pub const FOG_Z_VARYING: &str = "d3d9_fog_z";

/// The varying a semantic travels in: `d3d9_<code>`, `code` being [`Semantic::code`].
///
/// Both stages of an AIR pair name their `user(...)` members this way, so Metal links a
/// vertex output to the pixel input of the same semantic, as it links the MSL members.
#[must_use]
pub fn varying_name(semantic: Semantic) -> String {
    format!("d3d9_{}", semantic.code())
}

/// What a vertex stage binds besides its constants, under the MSL emitter's conditions.
pub struct VsBindings {
    /// `i#` at its slot: the program reads an integer constant no `defi` defines.
    pub int_consts: bool,
    /// `b#` at its slot: the program reads a boolean constant no `defb` defines.
    pub bool_consts: bool,
    /// The declared sampler slots, each typed by the texture kind bound there.
    pub samplers: BTreeMap<u16, TextureType>,
    /// The vertex LOD table: the spec asks for it and the program declares a sampler.
    pub lod_table: bool,
}

/// The vertex stage's bindings (`emit.rs`'s `emit_vs_function` conditions).
#[must_use]
pub fn vs_bindings(program: &DxsoProgram, spec: &VsSpec) -> VsBindings {
    let mut samplers = BTreeMap::new();
    for decl in &program.declarations {
        if let Declaration::Sampler { reg, .. } = decl {
            samplers.insert(reg.index, spec.sampler_kinds.kind(reg.index));
        }
    }
    VsBindings {
        int_consts: program.uses_dynamic_int_constants(),
        bool_consts: program.uses_dynamic_bool_constants(),
        lod_table: spec.sampler_kinds.lod_table && !samplers.is_empty(),
        samplers,
    }
}

/// Lowers a vertex shader specialized by `spec`.
///
/// # Errors
///
/// [`LowerError::Unsupported`] for what `emit.rs` refuses or what Metal refuses in its MSL.
pub fn vertex(program: &DxsoProgram, spec: &VsSpec) -> Result<Lowered, LowerError> {
    vs::lower(program, *spec)
}

/// What a pixel stage binds besides its float constants, under the MSL emitter's conditions.
pub struct PsBindings {
    /// The [`range`]s bound beside `c#`, in `emit_ps_function`'s order.
    ///
    /// The alpha reference for an alpha test other than none and `D3DCMP_ALWAYS`, `fog_data`
    /// for vertex or table fog, `bump_env` for a bump op in the program's main body (`texbem`,
    /// `texbeml`, `bem`) or a source of token type 11 anywhere, the LOD table under
    /// `VariantFlags::LOD_BIAS`, `PsDraw` for a declared `vPos` the key scales, `i#` and `b#`
    /// for a constant no `defi`/`defb` defines.
    pub ranges: Vec<u32>,
    /// The declared sampler slots: the texture kind bound there, and whether it is a depth one.
    ///
    /// `ps_1_x` declares none: each stage a sampling op names has one (`declared_ps_samplers`).
    pub samplers: BTreeMap<u16, (TextureType, bool)>,
}

/// The texture kind bound at pixel slot `slot` (`emit.rs`'s `bound_sampler_type`).
#[must_use]
pub const fn bound_sampler_type(key: &VariantKey, slot: u16) -> TextureType {
    if slot >= 16 {
        return TextureType::Texture2D;
    }
    let bit = 1u16 << slot;
    if key.volume_sampler_mask & bit != 0 {
        TextureType::Texture3D
    } else if key.cube_sampler_mask & bit != 0 {
        TextureType::TextureCube
    } else {
        TextureType::Texture2D
    }
}

/// Whether `mask` has slot `slot`'s bit (slots past 15 have none).
#[must_use]
pub const fn slot_bit(mask: u16, slot: u16) -> bool {
    slot < 16 && mask & (1 << slot) != 0
}

/// The pixel stage's bindings (`emit.rs`'s `emit_ps_function` conditions).
#[must_use]
pub fn ps_bindings(program: &DxsoProgram, key: &VariantKey) -> PsBindings {
    let mut samplers = BTreeMap::new();
    let declared = program.declarations.iter().filter_map(|decl| match decl {
        Declaration::Sampler { reg, .. } => Some(reg.index),
        Declaration::Semantic { .. } => None,
    });
    // `ps_1_x`: the stage each sampling op of the main body names.
    let stages = program
        .instructions
        .iter()
        .filter(|_| program.major == 1)
        .filter(|i| ps1::samples(i.opcode))
        .filter_map(|i| i.dst.map(|d| d.reg.index));
    for slot in declared.chain(stages) {
        let depth = slot_bit(key.depth_sampler_mask, slot);
        samplers.insert(slot, (bound_sampler_type(key, slot), depth));
    }
    let conditions = [
        (key.alpha_func != 0 && key.alpha_func != 8, range::ALPHA_REF),
        (key.fog_mode != 0 || key.fog_table_mode != 0, range::FOG),
        (
            program.uses_bump_env() || reads_bump_rows(program),
            range::BUMP_ENV,
        ),
        (key.flags.contains(VariantFlags::LOD_BIAS), range::LOD_BIAS),
        (key.point_filter_mask != 0, range::SUBTEXEL),
        (
            program.reads_vpos() && key.flags.contains(VariantFlags::VPOS_SCALE),
            range::PS_DRAW,
        ),
        (program.uses_dynamic_int_constants(), range::INT),
        (program.uses_dynamic_bool_constants(), range::BOOL),
    ];
    PsBindings {
        ranges: conditions
            .into_iter()
            .filter_map(|(on, range)| on.then_some(range))
            .collect(),
        samplers,
    }
}

/// Lowers a pixel shader specialized by `key`.
///
/// # Errors
///
/// [`LowerError::Unsupported`] for what `emit.rs` refuses or what Metal refuses in its MSL.
pub fn pixel(program: &DxsoProgram, key: &VariantKey) -> Result<Lowered, LowerError> {
    ps::lower(program, key)
}

/// An instruction's control bits, as far as they select its behaviour.
#[derive(Debug, PartialEq, Eq)]
pub enum Control {
    None,
    /// `texldp` (`D3DSI_TEXLD_PROJECT`).
    Projected,
    /// `texldb` (`D3DSI_TEXLD_BIAS`).
    Biased,
    /// `ifc`/`breakc`/`setp`'s comparison; `None` for a value the parser does not know.
    Cmp(Option<CmpFunc>),
    /// A co-issued `cnd` (`D3DSI_COISSUE`).
    Coissue,
}

/// What a stage does with an opcode under a control.
#[derive(Debug, PartialEq, Eq)]
pub enum Support {
    Lowered,
    /// Refused, with the reason.
    Unsupported(&'static str),
    /// Never an instruction: the parser consumes it (declarations, comments, labels).
    Parser,
}

/// One row of the opcode table.
pub struct Row {
    pub opcode: Opcode,
    pub control: Control,
    pub vs: Support,
    pub ps: Support,
}

const PS_ONLY: &str = "a pixel shader op (it reads pixel texture coordinates or writes a pixel)";
const DERIVATIVE: &str = "a derivative in a vertex function (Metal refuses it)";
const DISCARD: &str = "a discard in a vertex function (Metal refuses it)";

/// A row both stages lower.
const fn vs_row(opcode: Opcode, control: Control) -> Row {
    Row {
        opcode,
        control,
        vs: Support::Lowered,
        ps: Support::Lowered,
    }
}

/// A row only a pixel shader lowers.
const fn ps_row(opcode: Opcode, why: &'static str) -> Row {
    Row {
        opcode,
        control: Control::None,
        vs: Support::Unsupported(why),
        ps: Support::Lowered,
    }
}

/// A token the parser consumes.
const fn parsed(opcode: Opcode) -> Row {
    Row {
        opcode,
        control: Control::None,
        vs: Support::Parser,
        ps: Support::Parser,
    }
}

const fn plain(opcode: Opcode) -> Row {
    vs_row(opcode, Control::None)
}

const fn cmp(opcode: Opcode, func: Option<CmpFunc>) -> Row {
    vs_row(opcode, Control::Cmp(func))
}

/// The opcode table: one row per (opcode, control) pair, in `opcode.rs`'s order.
pub const ROWS: &[Row] = &[
    plain(Opcode::Nop),
    plain(Opcode::Mov),
    plain(Opcode::Add),
    plain(Opcode::Sub),
    plain(Opcode::Mad),
    plain(Opcode::Mul),
    plain(Opcode::Rcp),
    plain(Opcode::Rsq),
    plain(Opcode::Dp3),
    plain(Opcode::Dp4),
    plain(Opcode::Min),
    plain(Opcode::Max),
    plain(Opcode::Slt),
    plain(Opcode::Sge),
    plain(Opcode::Exp),
    plain(Opcode::Log),
    plain(Opcode::Lit),
    plain(Opcode::Dst),
    plain(Opcode::Lrp),
    plain(Opcode::Frc),
    plain(Opcode::M4x4),
    plain(Opcode::M4x3),
    plain(Opcode::M3x4),
    plain(Opcode::M3x3),
    plain(Opcode::M3x2),
    plain(Opcode::Call),
    plain(Opcode::CallNz),
    plain(Opcode::Loop),
    parsed(Opcode::Ret),
    plain(Opcode::EndLoop),
    parsed(Opcode::Label),
    parsed(Opcode::Dcl),
    plain(Opcode::Pow),
    plain(Opcode::Crs),
    plain(Opcode::Sgn),
    plain(Opcode::Abs),
    plain(Opcode::Nrm),
    plain(Opcode::SinCos),
    plain(Opcode::Rep),
    plain(Opcode::EndRep),
    plain(Opcode::If),
    cmp(Opcode::Ifc, None),
    cmp(Opcode::Ifc, Some(CmpFunc::Gt)),
    cmp(Opcode::Ifc, Some(CmpFunc::Eq)),
    cmp(Opcode::Ifc, Some(CmpFunc::Ge)),
    cmp(Opcode::Ifc, Some(CmpFunc::Lt)),
    cmp(Opcode::Ifc, Some(CmpFunc::Ne)),
    cmp(Opcode::Ifc, Some(CmpFunc::Le)),
    plain(Opcode::Else),
    plain(Opcode::EndIf),
    plain(Opcode::Break),
    cmp(Opcode::BreakC, None),
    cmp(Opcode::BreakC, Some(CmpFunc::Gt)),
    cmp(Opcode::BreakC, Some(CmpFunc::Eq)),
    cmp(Opcode::BreakC, Some(CmpFunc::Ge)),
    cmp(Opcode::BreakC, Some(CmpFunc::Lt)),
    cmp(Opcode::BreakC, Some(CmpFunc::Ne)),
    cmp(Opcode::BreakC, Some(CmpFunc::Le)),
    plain(Opcode::MovA),
    parsed(Opcode::DefB),
    parsed(Opcode::DefI),
    ps_row(Opcode::TexCoord, PS_ONLY),
    ps_row(Opcode::TexKill, DISCARD),
    vs_row(Opcode::TexLd, Control::None),
    vs_row(Opcode::TexLd, Control::Projected),
    vs_row(Opcode::TexLd, Control::Biased),
    ps_row(Opcode::TexBem, PS_ONLY),
    ps_row(Opcode::TexBemL, PS_ONLY),
    ps_row(Opcode::TexReg2Ar, PS_ONLY),
    ps_row(Opcode::TexReg2Gb, PS_ONLY),
    ps_row(Opcode::TexM3x2Pad, PS_ONLY),
    ps_row(Opcode::TexM3x2Tex, PS_ONLY),
    ps_row(Opcode::TexM3x3Pad, PS_ONLY),
    ps_row(Opcode::TexM3x3Tex, PS_ONLY),
    ps_row(Opcode::TexM3x3Spec, PS_ONLY),
    ps_row(Opcode::TexM3x3VSpec, PS_ONLY),
    ps_row(Opcode::TexReg2Rgb, PS_ONLY),
    ps_row(Opcode::TexDp3Tex, PS_ONLY),
    ps_row(Opcode::TexM3x2Depth, PS_ONLY),
    ps_row(Opcode::TexDp3, PS_ONLY),
    ps_row(Opcode::TexM3x3, PS_ONLY),
    ps_row(Opcode::TexDepth, PS_ONLY),
    ps_row(Opcode::Bem, PS_ONLY),
    plain(Opcode::ExpP),
    plain(Opcode::LogP),
    vs_row(Opcode::Cnd, Control::None),
    vs_row(Opcode::Cnd, Control::Coissue),
    parsed(Opcode::Def),
    plain(Opcode::Cmp),
    plain(Opcode::Dp2Add),
    ps_row(Opcode::Dsx, DERIVATIVE),
    ps_row(Opcode::Dsy, DERIVATIVE),
    plain(Opcode::TexLdD),
    cmp(Opcode::SetP, None),
    cmp(Opcode::SetP, Some(CmpFunc::Gt)),
    cmp(Opcode::SetP, Some(CmpFunc::Eq)),
    cmp(Opcode::SetP, Some(CmpFunc::Ge)),
    cmp(Opcode::SetP, Some(CmpFunc::Lt)),
    cmp(Opcode::SetP, Some(CmpFunc::Ne)),
    cmp(Opcode::SetP, Some(CmpFunc::Le)),
    plain(Opcode::TexLdL),
    plain(Opcode::BreakP),
    parsed(Opcode::Phase),
    parsed(Opcode::End),
    parsed(Opcode::Comment),
];

/// The source modifiers, each with what the two stages do with it.
pub const MODIFIER_ROWS: &[(SrcModifier, Support, Support)] = &[
    (SrcModifier::None, Support::Lowered, Support::Lowered),
    (SrcModifier::Neg, Support::Lowered, Support::Lowered),
    (SrcModifier::Bias, Support::Lowered, Support::Lowered),
    (SrcModifier::BiasNeg, Support::Lowered, Support::Lowered),
    (SrcModifier::Sign, Support::Lowered, Support::Lowered),
    (SrcModifier::SignNeg, Support::Lowered, Support::Lowered),
    (SrcModifier::Comp, Support::Lowered, Support::Lowered),
    (SrcModifier::X2, Support::Lowered, Support::Lowered),
    (SrcModifier::X2Neg, Support::Lowered, Support::Lowered),
    (SrcModifier::Dz, Support::Lowered, Support::Lowered),
    (SrcModifier::Dw, Support::Lowered, Support::Lowered),
    (SrcModifier::Abs, Support::Lowered, Support::Lowered),
    (SrcModifier::AbsNeg, Support::Lowered, Support::Lowered),
    (SrcModifier::Not, Support::Lowered, Support::Lowered),
];

/// A relative address through a register `emit.rs` has no case for.
const REL_KIND: &str = "a relative address through a register other than a0 or aL";

/// The register kinds a relative constant address may go through.
pub const REL_ADDR_ROWS: &[(RegKind, Support, Support)] = &[
    (RegKind::Addr, Support::Lowered, Support::Lowered),
    (RegKind::Loop, Support::Lowered, Support::Lowered),
    (
        RegKind::Temp,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Input,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Const,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::RastOut,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::AttrOut,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::TexcoordOut,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::ConstInt,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::ColorOut,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::DepthOut,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Sampler,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Output,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::ConstBool,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::TempFloat16,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::MiscType,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Label,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
    (
        RegKind::Predicate,
        Support::Unsupported(REL_KIND),
        Support::Unsupported(REL_KIND),
    ),
];

/// The control of `inst`, as the table keys it.
#[must_use]
pub const fn control(inst: &Instruction) -> Control {
    match inst.opcode {
        Opcode::TexLd if inst.flags.contains(InstrFlags::TEX_PROJECTED) => Control::Projected,
        Opcode::TexLd if inst.flags.contains(InstrFlags::TEX_BIASED) => Control::Biased,
        Opcode::Ifc | Opcode::BreakC | Opcode::SetP => Control::Cmp(inst.cmp_func),
        Opcode::Cnd if inst.flags.contains(InstrFlags::COISSUE) => Control::Coissue,
        _ => Control::None,
    }
}

/// What `stage` does with `support`'s row for the pair.
const fn for_stage(row: &Row, stage: ShaderType) -> &Support {
    match stage {
        ShaderType::Vertex => &row.vs,
        ShaderType::Pixel => &row.ps,
    }
}

/// The table's answer for an opcode under a control; `None` for a pair it has no row for.
#[must_use]
pub fn support(stage: ShaderType, opcode: Opcode, control: &Control) -> Option<&'static Support> {
    ROWS.iter()
        .find(|row| row.opcode == opcode && row.control == *control)
        .map(|row| for_stage(row, stage))
}

/// The table's answer for a source modifier.
#[must_use]
pub fn modifier_support(stage: ShaderType, modifier: SrcModifier) -> Option<&'static Support> {
    MODIFIER_ROWS
        .iter()
        .find(|(m, ..)| *m == modifier)
        .map(|(_, vs, ps)| match stage {
            ShaderType::Vertex => vs,
            ShaderType::Pixel => ps,
        })
}

/// The table's answer for a relative address through `kind`.
#[must_use]
pub fn rel_addr_support(stage: ShaderType, kind: RegKind) -> Option<&'static Support> {
    REL_ADDR_ROWS
        .iter()
        .find(|(k, ..)| *k == kind)
        .map(|(_, vs, ps)| match stage {
            ShaderType::Vertex => vs,
            ShaderType::Pixel => ps,
        })
}

/// `D3DSIO_*`: an opcode's token value.
#[must_use]
pub const fn opcode_value(opcode: Opcode) -> u16 {
    match opcode {
        Opcode::Nop => 0,
        Opcode::Mov => 1,
        Opcode::Add => 2,
        Opcode::Sub => 3,
        Opcode::Mad => 4,
        Opcode::Mul => 5,
        Opcode::Rcp => 6,
        Opcode::Rsq => 7,
        Opcode::Dp3 => 8,
        Opcode::Dp4 => 9,
        Opcode::Min => 10,
        Opcode::Max => 11,
        Opcode::Slt => 12,
        Opcode::Sge => 13,
        Opcode::Exp => 14,
        Opcode::Log => 15,
        Opcode::Lit => 16,
        Opcode::Dst => 17,
        Opcode::Lrp => 18,
        Opcode::Frc => 19,
        Opcode::M4x4 => 20,
        Opcode::M4x3 => 21,
        Opcode::M3x4 => 22,
        Opcode::M3x3 => 23,
        Opcode::M3x2 => 24,
        Opcode::Call => 25,
        Opcode::CallNz => 26,
        Opcode::Loop => 27,
        Opcode::Ret => 28,
        Opcode::EndLoop => 29,
        Opcode::Label => 30,
        Opcode::Dcl => 31,
        Opcode::Pow => 32,
        Opcode::Crs => 33,
        Opcode::Sgn => 34,
        Opcode::Abs => 35,
        Opcode::Nrm => 36,
        Opcode::SinCos => 37,
        Opcode::Rep => 38,
        Opcode::EndRep => 39,
        Opcode::If => 40,
        Opcode::Ifc => 41,
        Opcode::Else => 42,
        Opcode::EndIf => 43,
        Opcode::Break => 44,
        Opcode::BreakC => 45,
        Opcode::MovA => 46,
        Opcode::DefB => 47,
        Opcode::DefI => 48,
        Opcode::TexCoord => 64,
        Opcode::TexKill => 65,
        Opcode::TexLd => 66,
        Opcode::TexBem => 67,
        Opcode::TexBemL => 68,
        Opcode::TexReg2Ar => 69,
        Opcode::TexReg2Gb => 70,
        Opcode::TexM3x2Pad => 71,
        Opcode::TexM3x2Tex => 72,
        Opcode::TexM3x3Pad => 73,
        Opcode::TexM3x3Tex => 74,
        Opcode::TexM3x3Spec => 76,
        Opcode::TexM3x3VSpec => 77,
        Opcode::ExpP => 78,
        Opcode::LogP => 79,
        Opcode::Cnd => 80,
        Opcode::Def => 81,
        Opcode::TexReg2Rgb => 82,
        Opcode::TexDp3Tex => 83,
        Opcode::TexM3x2Depth => 84,
        Opcode::TexDp3 => 85,
        Opcode::TexM3x3 => 86,
        Opcode::TexDepth => 87,
        Opcode::Cmp => 88,
        Opcode::Bem => 89,
        Opcode::Dp2Add => 90,
        Opcode::Dsx => 91,
        Opcode::Dsy => 92,
        Opcode::TexLdD => 93,
        Opcode::SetP => 94,
        Opcode::TexLdL => 95,
        Opcode::BreakP => 96,
        Opcode::Phase => 0xFFFD,
        Opcode::Comment => 0xFFFE,
        Opcode::End => 0xFFFF,
    }
}

/// The most IR instructions a program may lower to (calls inside calls multiply).
const MAX_INSTRUCTIONS: usize = 1 << 20;
/// The most D3D9 instructions a program may lower to once its calls are inlined.
///
/// D3D9's own ceiling on what one vertex or pixel shader runs: `MaxVShaderInstructionsExecuted`
/// and `MaxPShaderInstructionsExecuted` are at least 65535 for shader model 3, so an inlined
/// program longer than that cannot run its every call on the hardware D3D9 describes. It bounds
/// the inliner, whose `call` emits nothing: 32 labels each calling the next twice would
/// otherwise walk 2^31 instructions on the translator's host.
const MAX_DXSO_INSTRUCTIONS: usize = 1 << 16;
/// The deepest `call` nesting; D3D9 allows four, a recursive call is skipped before this.
const MAX_CALL_DEPTH: usize = 32;

/// A flow-control construct the program has open: one brace of the MSL.
enum Frame {
    /// `if`: the block the `else` (or the end) starts, and the end once an `else` was seen.
    If {
        alternative: BlockId,
        end: Option<BlockId>,
    },
    /// `loop`/`rep`: the block testing the count, the block after the loop, its counters.
    Loop {
        header: BlockId,
        exit: BlockId,
        counter: Counter,
    },
}

/// A loop's counters, integer temporaries.
enum Counter {
    /// `loop aL, iN`: `aL` and its step.
    Al { al: u32, step: u32 },
    /// `rep iN`: the iterations run so far.
    Rep { count: u32 },
}

/// The lowering of one program: the blocks so far and the registers they use.
struct Lower<'p> {
    program: &'p DxsoProgram,
    stage: ShaderType,
    blocks: Vec<BasicBlock>,
    current: BlockId,
    /// The next temporary never handed out.
    next_temp: u32,
    /// Scratch temporaries free for the current instruction, and those it took.
    free: Vec<u32>,
    busy: Vec<u32>,
    frames: Vec<Frame>,
    /// The labels being expanded, innermost last.
    calls: Vec<u32>,
    emitted: usize,
    /// D3D9 instructions lowered so far, inlined bodies included.
    lowered: usize,
    /// The `D3DSIO_*` value of the instruction being lowered, for errors.
    opcode: u16,
    defs: BTreeMap<u16, [f32; 4]>,
    defi: BTreeMap<u16, [i32; 4]>,
    defb: BTreeMap<u16, bool>,
    vs: vs::VsIo,
    ps: ps::PsIo,
}

impl<'p> Lower<'p> {
    fn new(program: &'p DxsoProgram, stage: ShaderType, vs: vs::VsIo, ps: ps::PsIo) -> Self {
        let mut blocks = Vec::new();
        let current = BlockId::push(&mut blocks, "entry");
        Self {
            program,
            stage,
            blocks,
            current,
            next_temp: regs::FIRST_FREE,
            free: Vec::new(),
            busy: Vec::new(),
            frames: Vec::new(),
            calls: Vec::new(),
            emitted: 0,
            lowered: 0,
            opcode: 0,
            // `emit.rs` names a `def`'s local by its index whatever its register kind.
            defs: program
                .def_constants
                .iter()
                .map(|d| (d.reg.index, d.value))
                .collect(),
            defi: program
                .def_int_constants
                .iter()
                .map(|d| (d.reg.index, d.value))
                .collect(),
            defb: program
                .def_bool_constants
                .iter()
                .map(|d| (d.reg.index, d.value))
                .collect(),
            vs,
            ps,
        }
    }

    /// Refuses a register a program defines twice (`def`, `defi` or `defb`).
    ///
    /// `emit.rs` declares one local per definition (`float4 cN`, `int4 iN`, `bool bN`), so a
    /// second one of the same index does not compile.
    fn check_definitions(&self) -> Result<(), LowerError> {
        let p = self.program;
        let mut seen = std::collections::BTreeSet::new();
        let defs = p.def_constants.iter().map(|d| (0, d.reg.index));
        let ints = p.def_int_constants.iter().map(|d| (1, d.reg.index));
        let bools = p.def_bool_constants.iter().map(|d| (2, d.reg.index));
        for (file, index) in defs.chain(ints).chain(bools) {
            if !seen.insert((file, index)) {
                return Err(LowerError::Unsupported {
                    opcode: opcode_value(match file {
                        0 => Opcode::Def,
                        1 => Opcode::DefI,
                        _ => Opcode::DefB,
                    }),
                    what: "a constant register defined twice",
                });
            }
        }
        Ok(())
    }

    const fn is_vertex(&self) -> bool {
        matches!(self.stage, ShaderType::Vertex)
    }

    /// The error for what the current instruction cannot lower.
    const fn refuse(&self, what: &'static str) -> LowerError {
        LowerError::Unsupported {
            opcode: self.opcode,
            what,
        }
    }

    /// A temporary that lives until the next instruction.
    fn scratch(&mut self) -> u32 {
        let t = self.free.pop().unwrap_or_else(|| {
            let t = self.next_temp;
            self.next_temp = t.wrapping_add(1);
            t
        });
        self.busy.push(t);
        t
    }

    /// A temporary that lives as long as the program.
    const fn perm(&mut self) -> u32 {
        let t = self.next_temp;
        self.next_temp = t.wrapping_add(1);
        t
    }

    /// Hands the scratch temporaries of the instruction before back.
    fn release(&mut self) {
        self.free.append(&mut self.busy);
    }

    /// Appends `inst` to the current block.
    fn emit(&mut self, inst: crate::ir::Instruction) -> Result<(), LowerError> {
        self.emitted += 1;
        if self.emitted > MAX_INSTRUCTIONS {
            return Err(self.refuse("a program that lowers past the instruction budget"));
        }
        let Some(block) = self.blocks.get_mut(self.current.index()) else {
            return Err(self.refuse("an instruction outside every block"));
        };
        block.instructions.push(inst);
        Ok(())
    }

    /// A new empty block.
    fn block(&mut self, name: &'static str) -> Result<BlockId, LowerError> {
        if self.blocks.len() >= crate::cfg::MAX_BLOCKS {
            return Err(self.refuse("a program that lowers past the block budget"));
        }
        Ok(BlockId::push(&mut self.blocks, name))
    }

    /// Ends the current block with `target`.
    fn end_block(&mut self, target: crate::ir::Target) -> Result<(), LowerError> {
        let Some(block) = self.blocks.get_mut(self.current.index()) else {
            return Err(self.refuse("a branch outside every block"));
        };
        block.target = target;
        Ok(())
    }

    /// The innermost `loop`'s `aL`, `None` outside every `loop` (`current_loop_al`).
    fn loop_counter(&self) -> Option<u32> {
        self.frames.iter().rev().find_map(|f| match f {
            Frame::Loop {
                counter: Counter::Al { al, .. },
                ..
            } => Some(*al),
            _ => None,
        })
    }
}

/// Whether any instruction reads a source of token type 11, a `bump_env` row.
fn reads_bump_rows(program: &DxsoProgram) -> bool {
    program
        .all_instructions()
        .flat_map(|i| &i.srcs)
        .any(|s| s.reg.kind == RegKind::Output)
}

#[cfg(test)]
mod tests;
