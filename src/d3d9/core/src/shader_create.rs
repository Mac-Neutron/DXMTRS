//! Synchronous shader validation and metadata extraction.
//!
//! The caller owns failure reporting and HRESULT translation. Successful programs are parsed
//! once and remain owned by the runtime that performed creation.

use mtld3d_shared::shader_create::{ShaderInputSemantic, ShaderStage, ShaderUsage};

use crate::{
    dxso::{
        ConstRegisterViolation, Declaration, DxsoError, DxsoProgram, LinkInputs, RegKind,
        SemanticSet, ShaderType, color_out_mask, constant_register_violation, declared_ps_samplers,
        link_inputs, parse,
    },
    ids::ProgramId,
};

/// Validated program and the metadata needed by the API wrapper.
pub struct ParsedShader {
    pub program: DxsoProgram,
    pub id: ProgramId,
    pub max_const_used: u32,
    pub usage: ShaderUsage,
    pub color_out_mask: u8,
    pub input_semantics: Vec<ShaderInputSemantic>,
}

/// Creation failures translated to INVALIDCALL by the API boundary.
#[derive(Debug)]
pub enum ShaderCreateError {
    Parse(DxsoError),
    WrongStage,
    InvalidPixelInput,
    /// A constant register past the shader model's file, in the program `id` names.
    ConstantRegisterLimit {
        id: ProgramId,
        violation: ConstRegisterViolation,
    },
}

/// File name `debug.bytecodeDumpDir` gives a program: `vs_<id>.dxso` or `ps_<id>.dxso`.
///
/// The id is the program's `ProgramId` in lower-case hex, so a log line that
/// names the file names the dump of the same token stream.
#[must_use]
pub fn dump_file_name(stage: &ShaderStage, id: ProgramId) -> String {
    format!(
        "{}_{id:x}.dxso",
        crate::dxso::shader_type_prefix(shader_type(stage))
    )
}

/// Parse once, validate the requested stage, and extract synchronous API metadata.
///
/// # Panics
///
/// Panics if the parser emits a semantic usage index wider than its four-bit DXSO field.
///
/// # Errors
///
/// Returns the parser error or the first stage-specific validation failure. Pixel input
/// validation precedes constant-register validation, matching the API creation contract.
pub fn parse_shader(
    stage: &ShaderStage,
    tokens: &[u32],
) -> Result<ParsedShader, ShaderCreateError> {
    let program = parse(tokens).map_err(ShaderCreateError::Parse)?;
    let expected = shader_type(stage);
    if program.shader_type != expected {
        return Err(ShaderCreateError::WrongStage);
    }
    if expected == ShaderType::Pixel && program.has_invalid_pixel_input_decl() {
        return Err(ShaderCreateError::InvalidPixelInput);
    }
    if let Some(violation) = constant_register_violation(&program) {
        return Err(ShaderCreateError::ConstantRegisterLimit {
            id: ProgramId::from_tokens(tokens),
            violation,
        });
    }
    let max_const_used = program.max_const_reg().map_or(0, |m| u32::from(m) + 1);
    let mut usage = ShaderUsage::empty();
    usage.set(ShaderUsage::INT_CONST, program.uses_dynamic_int_constants());
    usage.set(
        ShaderUsage::BOOL_CONST,
        program.uses_dynamic_bool_constants(),
    );
    usage.set(
        ShaderUsage::RELATIVE_CONST,
        program.uses_relative_const_addressing(),
    );
    let mut input_semantics = Vec::new();
    let color_out_mask = match stage {
        ShaderStage::Vertex => {
            for decl in &program.declarations {
                if let Declaration::Semantic {
                    usage,
                    usage_index,
                    reg,
                    ..
                } = decl
                    && reg.kind == RegKind::Input
                {
                    input_semantics.push(ShaderInputSemantic {
                        usage: *usage,
                        usage_index: u8::try_from(*usage_index)
                            .expect("DXSO usage index is a four-bit field"),
                        register_index: reg.index,
                    });
                }
            }
            0
        }
        ShaderStage::Pixel => {
            usage.set(ShaderUsage::AUTOMATIC_FOG, program.major < 3);
            usage.set(ShaderUsage::BUMP_ENV, program.uses_bump_env());
            usage.set(
                ShaderUsage::LINKED_INPUTS,
                !link_inputs(&program).is_empty(),
            );
            color_out_mask(&program)
        }
    };
    Ok(ParsedShader {
        id: ProgramId::from_tokens(tokens),
        program,
        max_const_used,
        usage,
        color_out_mask,
        input_semantics,
    })
}

/// The DXSO shader type a creation stage accepts.
const fn shader_type(stage: &ShaderStage) -> ShaderType {
    match stage {
        ShaderStage::Vertex => ShaderType::Vertex,
        ShaderStage::Pixel => ShaderType::Pixel,
    }
}

/// What the core runtime's draws need of a program, derived once at creation.
///
/// What mtld3d's encoder derives when it registers a program (`register_program`), for a device
/// that has no encoder: the core keys and refuses its draws on these.
pub struct CoreShaderMeta {
    /// [`Self::samples`] and [`Self::bump_env`].
    pub flags: CoreMetaFlags,
    /// A `ps_3_0`'s extra input semantics; empty for any other program.
    pub link_inputs: LinkInputs,
    /// A `vs_3_0`'s extra output semantics; empty for any other program.
    pub link_outputs: SemanticSet,
    /// The sampler slots the program declares (`dcl_<dim> sN`, SM1's sampled stages), s0-s15.
    pub sampler_mask: u16,
    /// The declared slots sampled at an explicit level (`texldl`), whose clamp the shader applies.
    pub explicit_lod_mask: u16,
    /// Whether the program declares or reads the `vPos` pixel coordinate register.
    pub reads_vpos: bool,
}

bitflags::bitflags! {
    /// What a program uses that a core draw binds for.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CoreMetaFlags: u8 {
        /// The program declares a sampler (SM1: samples a stage).
        const SAMPLES = 1 << 0;
        /// The program reads the bump-env rows (`bem`, `texbem`, `texbeml`).
        const BUMP_ENV = 1 << 1;
    }
}

impl CoreShaderMeta {
    /// The program declares a sampler (SM1: samples a stage).
    #[must_use]
    pub const fn samples(&self) -> bool {
        self.flags.contains(CoreMetaFlags::SAMPLES)
    }

    /// The program reads the bump-env rows.
    #[must_use]
    pub const fn bump_env(&self) -> bool {
        self.flags.contains(CoreMetaFlags::BUMP_ENV)
    }
}

/// The [`CoreShaderMeta`] of `program`.
#[must_use]
pub fn core_meta(program: &DxsoProgram) -> CoreShaderMeta {
    let mut flags = CoreMetaFlags::empty();
    flags.set(
        CoreMetaFlags::SAMPLES,
        !declared_ps_samplers(program).is_empty(),
    );
    flags.set(CoreMetaFlags::BUMP_ENV, program.uses_bump_env());
    let sampler_mask = declared_ps_samplers(program)
        .keys()
        .filter(|&&slot| slot < 16)
        .fold(0u16, |mask, &slot| mask | 1 << slot);
    CoreShaderMeta {
        flags,
        link_inputs: link_inputs(program),
        link_outputs: SemanticSet::vs_outputs(program),
        sampler_mask,
        explicit_lod_mask: crate::dxso::explicit_lod_samplers(program) & sampler_mask,
        reads_vpos: program.reads_vpos(),
    }
}

#[cfg(test)]
mod tests;
