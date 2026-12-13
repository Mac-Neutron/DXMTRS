//! DXSO (D3D9 shader bytecode) parsing, shader keys, and semantic linking.
//!
//! Platform-independent pure Rust. Re-exports the `airconv_ir::dxso` parser
//! and IR types alongside the D3D9 fixed-function key types, sampler metadata
//! helpers, and SM3 semantic linkage helpers.

mod emit;
mod ff;
mod link;

use core::fmt;

use airconv_ir::dxso::{ir, opcode};

/// `log` target used by every call inside this module.
///
/// Consumed via the `log` crate macros (`warn!(target: LOG_TARGET, ...)`) and
/// by `log_once_warn!`. No logger is registered here; `mtld3d-core` is an rlib
/// statically linked into `d3d9.dll`, which owns the `env_logger` init; tests
/// without a registered logger simply no-op.
pub const LOG_TARGET: &str = "mtld3d::dxso";

pub use airconv_ir::dxso::{
    CmpFunc, DeclUsage, Declaration, DxsoError, DxsoProgram, DxsoWarning, RegKind, ShaderType,
    TextureType, operand_token_count, parse,
    spec::{VariantFlags, VariantKey, VsSamplerKinds},
};
pub use emit::{
    bound_sampler_type, declared_ps_samplers, declared_vs_samplers, explicit_lod_samplers,
};
pub use ff::{
    FF_PASSTHROUGH_ATTR_BASE, FF_VS_PALETTE_BASE_ROW, FfPsKey, FfStage, FfStageFlags,
    FfStageResult, FfVsFlags, FfVsKey, MAX_VERTEX_BLEND_MATRIX_INDEX, ff_attr_index_for_semantic,
    is_bump_env_op, op_reads_arg0, tci_entry, tt_count, tt_projected,
};
pub use link::{LinkInputs, MAX_LINKED_INPUTS, SemanticSet, decl_passthrough_code};

/// The line a [`DxsoWarning`] logs.
fn warning_text(warning: DxsoWarning) -> String {
    match warning {
        DxsoWarning::LinkedInputsOverflow => format!(
            "dxso: PS declares more than {MAX_LINKED_INPUTS} extra input semantics → \
             the rest read zero"
        ),
        DxsoWarning::ColorOutBeyondTargets(index) => format!(
            "dxso: PS writes oC{index}, beyond the four D3D9 render targets → write ignored"
        ),
    }
}

/// Log a warning the parser's data functions returned.
///
/// Under [`LOG_TARGET`]: the overflow once, each colour-output index once.
pub fn log_warning(warning: DxsoWarning) {
    match warning {
        DxsoWarning::LinkedInputsOverflow => {
            mtld3d_shared::log_once_warn!(target: LOG_TARGET, "{}", warning_text(warning));
        }
        DxsoWarning::ColorOutBeyondTargets(index) => {
            mtld3d_shared::log_once_warn_by!(
                target: LOG_TARGET,
                key: u64::from(index),
                "{}",
                warning_text(warning)
            );
        }
    }
}

/// [`LinkInputs::ps_inputs`], its warning logged.
#[must_use]
pub fn link_inputs(ps: &DxsoProgram) -> LinkInputs {
    let (inputs, warning) = LinkInputs::ps_inputs(ps);
    warning.into_iter().for_each(log_warning);
    inputs
}

/// [`DxsoProgram::color_out_mask`], its warnings logged.
#[must_use]
pub fn color_out_mask(ps: &DxsoProgram) -> u8 {
    let (mask, warnings) = ps.color_out_mask();
    warnings.into_iter().for_each(log_warning);
    mask
}

/// One constant register file of a shader model.
#[derive(Debug, PartialEq, Eq)]
pub enum ConstFile {
    /// Float constants, `cN`.
    Float,
    /// Integer constants, `iN`.
    Int,
    /// Boolean constants, `bN`.
    Bool,
}

impl ConstFile {
    /// The register-name prefix of the file in shader assembly.
    #[must_use]
    pub const fn prefix(&self) -> char {
        match self {
            Self::Float => 'c',
            Self::Int => 'i',
            Self::Bool => 'b',
        }
    }
}

/// The stage prefix `vs` or `ps` used in shader profiles and dump file names.
#[must_use]
pub const fn shader_type_prefix(shader_type: ShaderType) -> &'static str {
    match shader_type {
        ShaderType::Vertex => "vs",
        ShaderType::Pixel => "ps",
    }
}

/// A constant register a shader addresses past its shader model's register file.
///
/// Displays as `vs_3_0 uses c256, limit 256`: the shader's profile name, the
/// highest index the shader uses in the file, and the number of registers the
/// model gives that file. Version 2.1 is the `vs_2_x` / `ps_2_x` profile.
#[derive(Debug, PartialEq, Eq)]
pub struct ConstRegisterViolation {
    pub file: ConstFile,
    /// Highest index the shader uses in `file`.
    pub max_index: u16,
    /// Registers the shader model gives `file`; every index at or past it is out of range.
    pub limit: u16,
    pub shader_type: ShaderType,
    pub major: u8,
    pub minor: u8,
}

impl fmt::Display for ConstRegisterViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}_{}_",
            shader_type_prefix(self.shader_type),
            self.major
        )?;
        if (self.major, self.minor) == (2, 1) {
            f.write_str("x")?;
        } else {
            write!(f, "{}", self.minor)?;
        }
        write!(
            f,
            " uses {}{}, limit {}",
            self.file.prefix(),
            self.max_index,
            self.limit
        )
    }
}

/// First constant register file where `program` addresses past its shader model's limit.
///
/// Reports the float file first, then integer, then boolean. Float files hold
/// 256 rows for vertex shaders and 8 / 32 / 224 for pixel shader models 1 / 2 / 3.
/// Integer and boolean files hold 16 registers each starting at `vs_2_0` / `ps_2_x`.
#[must_use]
pub fn constant_register_violation(program: &DxsoProgram) -> Option<ConstRegisterViolation> {
    let is_vertex = program.shader_type == ShaderType::Vertex;
    let float_limit: u16 = if is_vertex {
        256
    } else {
        match program.major {
            0 | 1 => 8,
            2 => 32,
            _ => 224,
        }
    };
    let has_int_bool_files = if is_vertex {
        program.major >= 2
    } else {
        (program.major, program.minor) >= (2, 1)
    };
    let int_bool_limit: u16 = if has_int_bool_files { 16 } else { 0 };
    let float_max = program
        .max_const_reg()
        .into_iter()
        .chain(program.def_constants.iter().map(|d| d.reg.index))
        .max();
    [
        (ConstFile::Float, float_max, float_limit),
        (
            ConstFile::Int,
            program.max_const_index(RegKind::ConstInt),
            int_bool_limit,
        ),
        (
            ConstFile::Bool,
            program.max_const_index(RegKind::ConstBool),
            int_bool_limit,
        ),
    ]
    .into_iter()
    .find_map(|(file, max, limit)| {
        max.filter(|&m| m >= limit)
            .map(|max_index| ConstRegisterViolation {
                file,
                max_index,
                limit,
                shader_type: program.shader_type,
                major: program.major,
                minor: program.minor,
            })
    })
}

#[cfg(test)]
mod tests;
