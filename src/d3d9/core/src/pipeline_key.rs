//! One pipeline key for D3D9's fixed-function and programmable stages on DXMT's core.
//!
//! The core runtime caches its pipelines by [`PipelineKey`], which the front end builds on every
//! draw: each stage is fixed-function (its FF key) or programmable (its tokens), and the layout is
//! the bound declaration's elements. A key is cheap to compare: a program's and a declaration's
//! codes are built once, at creation, and compare by pointer first. Only a miss calls
//! [`pipeline_source`], which turns a key into what its pipeline is built from. The draw decisions
//! the front end makes before it builds a key are here too, host-tested: which stages a draw takes
//! ([`core_draw_kinds`]), the pixel variant ([`core_ps_variant`]), the float rows a stage binds
//! ([`float_rows`]) and the viewport ([`core_viewport`]).

use std::{
    hash::{Hash, Hasher},
    sync::{Arc, Weak},
};

use airconv_ir::dxso::spec::{StageSpec, VariantFlags, VariantKey, VsSamplerKinds, VsSpec};
pub use mtld3d_shared::mtl::VertexStepFunction;
use mtld3d_shared::shader_create::ShaderStage;
// The key holds one entry a stream: d3d9-rt, with no dependency of its own on the D3D9 types,
// sizes its draws' streams by the same count.
pub use mtld3d_types::MAX_STREAMS;
use mtld3d_types::{
    D3DRECT, D3DRS_COLORWRITEENABLE1, D3DRS_COLORWRITEENABLE2, D3DRS_COLORWRITEENABLE3,
    D3DVERTEXELEMENT9, D3DVIEWPORT9, RENDER_STATE_COUNT,
};
use rustc_hash::FxHashMap;

use crate::{
    convert::{
        InputSemantic, hash_elements, is_decl_end, resolve_attrs_for_ff, resolve_attrs_for_vs,
    },
    dxso::{FfPsKey, FfVsKey},
    ff_build,
    ids::ProgramId,
    multisample::SAMPLE_MASK_ALL,
    pipeline_state::{CoreBlend, ExtraColorAttachments, PipelineRsBits, StreamLayout, core_blend},
    render_state::enum_value,
    shader_create::{ShaderCreateError, parse_shader},
    streams::{
        CrossingFetch, VertexFetchError, inline_stream_layout, null_stream_layout, offset_shift,
        stepped_stream_layout,
    },
};

/// A program's tokens and their id, compared exactly.
///
/// It hashes by the id alone and is equal to another when both share the tokens' `Arc` or carry
/// the same id and the same tokens, so a forged or colliding id never binds another program's
/// pipeline. A device builds one per program at creation, so a draw's compare is a pointer's.
#[derive(Clone, Debug)]
pub struct ShaderCode {
    id: ProgramId,
    tokens: Arc<[u32]>,
}

impl ShaderCode {
    /// The program `tokens` whose id is `id`.
    #[must_use]
    pub const fn from_parts(id: ProgramId, tokens: Arc<[u32]>) -> Self {
        Self { id, tokens }
    }

    /// The program `tokens`, sharing the `Arc` of a live program of the same tokens in `programs`.
    ///
    /// Its id is the tokens' hash, so one `Arc` never carries two ids. An entry whose program
    /// is gone or holds other tokens under the same id is replaced.
    pub fn intern(programs: &mut FxHashMap<ProgramId, Weak<[u32]>>, tokens: &[u32]) -> Self {
        let id = ProgramId::from_tokens(tokens);
        let live = programs
            .get(&id)
            .and_then(Weak::upgrade)
            .filter(|kept| **kept == *tokens);
        let tokens = live.unwrap_or_else(|| {
            let fresh = Arc::<[u32]>::from(tokens);
            programs.insert(id, Arc::downgrade(&fresh));
            fresh
        });
        Self { id, tokens }
    }

    /// The program's id.
    #[must_use]
    pub const fn id(&self) -> ProgramId {
        self.id
    }

    /// The program's tokens.
    #[must_use]
    pub fn tokens(&self) -> &[u32] {
        &self.tokens
    }

    /// The program's tokens, shared.
    #[must_use]
    pub fn shared_tokens(&self) -> Arc<[u32]> {
        Arc::clone(&self.tokens)
    }
}

impl PartialEq for ShaderCode {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.tokens, &other.tokens)
            || (self.id == other.id && self.tokens == other.tokens)
    }
}

impl Eq for ShaderCode {}

impl Hash for ShaderCode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// A vertex declaration's elements and their hash, compared exactly.
///
/// Built once when the declaration is created; compared as [`ShaderCode`] is.
#[derive(Clone, Debug)]
pub struct DeclCode {
    hash: u64,
    with_end: Arc<[D3DVERTEXELEMENT9]>,
}

impl DeclCode {
    /// The declaration `with_end`, its `D3DDECL_END` last.
    #[must_use]
    pub fn new(with_end: Arc<[D3DVERTEXELEMENT9]>) -> Self {
        Self {
            hash: hash_elements(&with_end),
            with_end,
        }
    }

    /// The elements without `D3DDECL_END`.
    #[must_use]
    pub fn elements(&self) -> &[D3DVERTEXELEMENT9] {
        match self.with_end.split_last() {
            Some((end, elements)) if is_decl_end(end) => elements,
            _ => &self.with_end,
        }
    }

    /// All stored declaration elements including the trailing `D3DDECL_END` terminator.
    #[must_use]
    pub fn elements_with_end(&self) -> &[D3DVERTEXELEMENT9] {
        &self.with_end
    }
}

impl PartialEq for DeclCode {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.with_end, &other.with_end)
            || (self.hash == other.hash && self.with_end == other.with_end)
    }
}

impl Eq for DeclCode {}

impl Hash for DeclCode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}

/// The vertex stage of a pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VsStageKey {
    /// The fixed-function vertex stage of this key.
    Ff(FfVsKey),
    /// The application's program.
    ///
    /// With the user clip planes it writes and the kinds of the textures at its vertex samplers.
    Prog {
        code: ShaderCode,
        clip_plane_count: u8,
        sampler_kinds: VsSamplerKinds,
    },
}

/// The pixel stage of a pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PsStageKey {
    /// The fixed-function pixel stage of this key.
    Ff(FfPsKey),
    /// The application's program.
    Prog(ShaderCode),
}

/// How a draw feeds one vertex stream, as far as its pipeline's vertex layout depends on it.
///
/// One entry a stream of [`PipelineKey::streams`]: the front end fills those of the bound
/// declaration and leaves the rest `Unused`.
// Copy: an entry of the key's array, built by value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StreamKey {
    /// A stream the declaration does not name.
    #[default]
    Unused,
    /// Stream 0 of a UP draw: its bytes inline at the call's stride.
    Inline { stride: u32 },
    /// A bound vertex buffer: its stride, its frequency word's step and rate, its offset's shift.
    ///
    /// The step and rate are [`crate::streams::stream_step`]'s. The word's count is not here: an
    /// instanced draw passes it beside the key, which would otherwise build a pipeline a count.
    /// `shift` is [`offset_shift`] of the stream's offset (0-3), which the pipeline's fetch moves
    /// the stream's attributes by ([`PipelineSource`]).
    Bound {
        stride: u32,
        step: VertexStepFunction,
        rate: u32,
        shift: u8,
    },
    /// A stream the declaration names with nothing bound: zeros.
    Null,
}

/// What a pipeline of the core's draws depends on.
///
/// The arm draws to up to four colour targets of one sample count (colour 0 and the extras at
/// index 1-3) and at most one depth-stencil of that count, so these fields are all of it. The
/// streams are here because D3D9 fetches through a Metal vertex descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PipelineKey {
    pub vs: VsStageKey,
    pub ps: PsStageKey,
    /// The pixel stage's specialization.
    pub variant: VariantKey,
    /// The bound declaration (the FVF's for an FVF draw).
    pub layout: DeclCode,
    /// How the draw feeds each vertex stream, by stream (DXMTRS C4c-1).
    pub streams: [StreamKey; MAX_STREAMS as usize],
    /// The colour target's `MTLColorWriteMask`.
    pub write_mask: u8,
    /// The colour target's `WMTPixelFormat`.
    pub color_format: u32,
    /// The attached depth-stencil's `WMTPixelFormat`; 0 for a draw without one.
    pub depth_format: u32,
    /// The colour target's blend; none with blending off (C4b-3d3).
    pub blend: Option<CoreBlend>,
    /// The colour targets at index 1-3 the pass attaches: `extras[i]` is slot `i + 1`'s.
    ///
    /// None for a slot the pass leaves empty (DXMTRS C4b-3d4).
    pub extras: [Option<CoreExtra>; 3],
    /// The pass's sample count: target 0's, 1 for a single-sample target (DXMTRS C4b-3d5).
    pub samples: u8,
    /// Coverage from the fragment's alpha: requested, on a multisampled target (DXMTRS C4b-3d5).
    pub alpha_to_coverage: bool,
}

impl PipelineKey {
    /// The `WMTPixelFormat` each colour slot of the key's pass attaches; 0 for an empty slot.
    ///
    /// Colour 0's, then each extra's.
    #[must_use]
    pub const fn color_formats(&self) -> [u32; 4] {
        let mut formats = [self.color_format, 0, 0, 0];
        let mut i = 0;
        while i < self.extras.len() {
            if let Some(extra) = &self.extras[i] {
                formats[i + 1] = extra.format;
            }
            i += 1;
        }
        formats
    }
}

/// A colour target above index 0 as a core pipeline declares it (DXMTRS C4b-3d4).
///
/// Its attached `WMTPixelFormat`, its `MTLColorWriteMask` and its blend, none with blending off.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CoreExtra {
    pub format: u32,
    pub write_mask: u8,
    pub blend: Option<CoreBlend>,
}

/// One stage as it is translated: its program and its specialization.
#[derive(Debug, PartialEq, Eq)]
pub struct StageSource {
    pub code: ShaderCode,
    pub spec: StageSpec,
}

/// What a pipeline is built from: [`pipeline_source`] of its key.
///
/// A layout with an attribute that ends past its stream's stride, or with a stream it reads bound
/// at an offset off four bytes, is fetched as mtld3d fetches it ([`CrossingFetch`]): `attrs`,
/// `layouts` and `bindings` are then the fetch's, by Metal slot, and `streams` stays by stream.
#[derive(Debug, PartialEq, Eq)]
pub struct PipelineSource {
    pub vs: StageSource,
    pub ps: StageSource,
    /// Each vertex attribute: `(attribute index, MTLVertexFormat, byte offset, buffer slot)`.
    ///
    /// The slot is the attribute's stream (mtld3d's numbering: the streams at slots 0-15) and the
    /// offset its element's, except under a fetch: a crossing attribute sits at offset 0 of a slot
    /// of its own, and a shifted stream's attributes sit its shift further on.
    pub attrs: Vec<(u32, u32, u32, u32)>,
    /// Each Metal slot's vertex buffer layout; [`StreamLayout::UNUSED`] for one no attribute reads.
    ///
    /// Slot `n` has stream `n`'s layout, except that under a fetch a crossing attribute's slot has
    /// its stream's.
    pub layouts: [StreamLayout; MAX_STREAMS as usize],
    /// Each D3D9 stream's vertex buffer layout, before any fetch.
    ///
    /// [`StreamLayout::UNUSED`] for a stream no attribute reads.
    pub streams: [StreamLayout; MAX_STREAMS as usize],
    /// For Metal slot `n`, the stream it binds and the byte advance past that stream's offset.
    ///
    /// `(n, 0)` without a fetch. A slot binds at [`crate::streams::slot_binding_offset`].
    pub bindings: [(u8, u32); MAX_STREAMS as usize],
    /// The streams an attribute crosses the stride of: bit `n` for stream `n`.
    pub crossing: u16,
    /// Why no binding can fetch the layout, when it needs a fetch and that does not build.
    ///
    /// `attrs`, `layouts` and `bindings` are then the ones without a fetch.
    pub fetch: Result<(), VertexFetchError>,
    /// The colour target's `MTLColorWriteMask`.
    pub write_mask: u8,
    /// The colour target's `WMTPixelFormat`.
    pub color_format: u32,
    /// The attached depth-stencil's `WMTPixelFormat`; 0 for a draw without one.
    pub depth_format: u32,
    /// The colour target's blend; none with blending off.
    pub blend: Option<CoreBlend>,
    /// The colour targets at index 1-3: `extras[i]` is slot `i + 1`'s, none for an empty slot.
    pub extras: [Option<CoreExtra>; 3],
    /// The pipeline's raster sample count.
    pub samples: u8,
    /// Whether the pipeline takes coverage from the fragment's alpha.
    pub alpha_to_coverage: bool,
}

impl PipelineSource {
    /// Whether the layout can be fetched: it needs no fetch, or the one it needs builds.
    #[must_use]
    pub const fn fetchable(&self) -> bool {
        self.fetch.is_ok()
    }
}

/// The fixed-function program `tokens`.
fn ff_code(tokens: Arc<[u32]>) -> ShaderCode {
    ShaderCode::from_parts(ProgramId::from_tokens(&tokens), tokens)
}

/// What the pipeline of `key` is built from.
///
/// # Errors
///
/// When a programmable vertex stage's tokens do not parse as a vertex shader.
pub fn pipeline_source(key: &PipelineKey) -> Result<PipelineSource, ShaderCreateError> {
    // Every field by name: a field added to the key is a compile error here, the one place a key
    // becomes a pipeline, until it is read.
    let PipelineKey {
        vs,
        ps,
        variant,
        layout,
        streams,
        write_mask,
        color_format,
        depth_format,
        blend,
        extras,
        samples,
        alpha_to_coverage,
    } = key;
    let elements = layout.elements();
    let (vs_code, declared, clip_plane_count, sampler_kinds, resolved) = match vs {
        VsStageKey::Ff(vs) => {
            let built = ff_build::vertex(vs);
            let resolved = resolve_attrs_for_ff(elements, &vs.passthrough);
            (
                ff_code(built.tokens),
                built.provided_input_mask,
                vs.clip_plane_count,
                // The fixed-function vertex stage samples nothing.
                VsSamplerKinds::default(),
                resolved,
            )
        }
        VsStageKey::Prog {
            code,
            clip_plane_count,
            sampler_kinds,
        } => {
            let parsed = parse_shader(&ShaderStage::Vertex, code.tokens())?;
            let semantics = parsed
                .input_semantics
                .iter()
                .map(|s| InputSemantic {
                    usage: s.usage,
                    usage_index: s.usage_index,
                    register_index: s.register_index,
                })
                .collect::<Vec<_>>();
            let resolved = resolve_attrs_for_vs(elements, &semantics);
            // A program declares what it reads; the layout alone decides what is provided.
            (
                code.clone(),
                u16::MAX,
                *clip_plane_count,
                *sampler_kinds,
                resolved,
            )
        }
    };
    // Every resolved attribute is provided, at its stream's slot: a stream with nothing bound
    // feeds zeros through a constant layout, as mtld3d feeds it.
    let kept_mask = resolved
        .attrs
        .iter()
        .filter_map(|a| 1_u16.checked_shl(a.attr_index))
        .fold(0, |mask, bit| mask | bit);
    // Each stream an attribute reads: its layout from the key's entry over its extent, and a bound
    // one's shift, two bits a stream as `stream_shifts` packs mtld3d's.
    let mut stream_layouts = [StreamLayout::UNUSED; MAX_STREAMS as usize];
    let mut crossing = 0_u16;
    let mut shifts = 0_u32;
    for (stream, (layout, entry)) in stream_layouts.iter_mut().zip(streams).enumerate() {
        if resolved.used_streams & (1 << stream) == 0 {
            continue;
        }
        let extent = resolved.extents[stream];
        *layout = match *entry {
            StreamKey::Inline { stride } => inline_stream_layout(stride, extent),
            StreamKey::Bound {
                stride,
                step,
                rate,
                shift,
            } => {
                shifts |= offset_shift(u32::from(shift)) << (2 * stream);
                stepped_stream_layout(stride, extent, step, rate)
            }
            StreamKey::Null | StreamKey::Unused => null_stream_layout(extent),
        };
        crossing |= u16::from(layout.crosses(extent)) << stream;
    }
    // A crossing attribute or a shifted stream is fetched as mtld3d's draws fetch it. Any other
    // layout, and one no binding can fetch, has each stream at its own slot, unadvanced.
    let fetched = (crossing != 0 || shifts != 0)
        .then(|| CrossingFetch::new(&resolved.attrs, &stream_layouts, shifts))
        .transpose();
    let mut own_slots = [(0, 0); MAX_STREAMS as usize];
    for (slot, binding) in (0_u8..).zip(&mut own_slots) {
        binding.0 = slot;
    }
    let (attrs, layouts, bindings) = if let Ok(Some(built)) = &fetched {
        (built.attrs(), *built.layouts(), built.bindings())
    } else {
        (&resolved.attrs[..], stream_layouts, own_slots)
    };
    let attrs = attrs
        .iter()
        .map(|a| (a.attr_index, a.format as u32, a.offset, a.buffer_index))
        .collect();
    let fetch = fetched.map(|_| ());
    let ps_code = match ps {
        PsStageKey::Ff(ps) => ff_code(ff_build::pixel(ps).tokens),
        PsStageKey::Prog(code) => {
            // The key names the extras twice, in its variant and in `extras`: a programmable
            // stage exports exactly the slots the pass attaches. Depth-only (`color_format == 0`)
            // passes attach no colour targets, and bits 4..7 carry per-RT linear overrides.
            if *color_format != 0 {
                let [_, f1, f2, f3] = key.color_formats();
                debug_assert_eq!(
                    variant.color_out_mask & 0x0F,
                    extra_present([f1, f2, f3]) << 1,
                    "a programmable stage exports colour 0 and the key's extras"
                );
            }
            code.clone()
        }
    };
    Ok(PipelineSource {
        vs: StageSource {
            code: vs_code,
            spec: StageSpec::Vs(VsSpec {
                provided_input_mask: declared & kept_mask,
                clip_plane_count,
                sampler_kinds,
            }),
        },
        ps: StageSource {
            code: ps_code,
            spec: StageSpec::Ps(*variant),
        },
        attrs,
        layouts,
        streams: stream_layouts,
        bindings,
        crossing,
        fetch,
        write_mask: *write_mask,
        color_format: *color_format,
        depth_format: *depth_format,
        blend: blend.clone(),
        extras: extras.clone(),
        samples: *samples,
        alpha_to_coverage: *alpha_to_coverage,
    })
}

/// The pixel variant of a core draw from the API thread's `base`.
///
/// What mtld3d's encoder patches per draw, for the core's one-sample colour targets, no render
/// scale and no samplers: a programmable stage exports colour 0 and each extra its pass attaches
/// (`extra_present`, bit `i` for slot `i + 1`, as [`extra_present`] makes it; DXMTRS C4b-3d4),
/// and its depth exactly when the draw has a depth-stencil attached (`has_depth`);
/// `POINT_SPRITE` holds on point lists only, and the stage reads the extra inputs of
/// `linked_input_mask`. The fixed-function stage keeps `base`'s outputs. `SRGB_WRITE` stays
/// here: [`core_srgb_variant`] drops it for a pass on sRGB views.
#[must_use]
pub fn core_ps_variant(
    base: VariantKey,
    ps_kind: StageKind,
    point_list: bool,
    linked_input_mask: u8,
    has_depth: bool,
    extra_present: u8,
    vpos_scale: bool,
) -> VariantKey {
    let mut variant = VariantKey {
        linked_input_mask,
        sample_mask: 0,
        ..base
    };
    variant
        .flags
        .remove(VariantFlags::LOD_BIAS | VariantFlags::VPOS_SCALE | VariantFlags::SAMPLE_MASK);
    if !point_list {
        variant.flags.remove(VariantFlags::POINT_SPRITE);
    }
    if ps_kind == StageKind::Prog {
        // mtld3d's draw: the pass's extras shifted by one, colour 0 implied.
        variant.color_out_mask = extra_present << 1;
        variant
            .flags
            .set(VariantFlags::NO_DEPTH_ATTACHMENT, !has_depth);
        variant.flags.set(VariantFlags::VPOS_SCALE, vpos_scale);
    }
    variant
}

/// The colour targets at index 1-3 a core draw's pipeline declares (DXMTRS C4b-3d4).
///
/// `formats[i]` is slot `i + 1`'s attached `WMTPixelFormat`, 0 for a slot the pass leaves empty,
/// which is then none. Both masks are slot-indexed as the variant's `color_out_mask` is: bit
/// `i + 1` is slot `i + 1`, and bit 0 (colour 0's) is not read. A slot's write mask is mtld3d's
/// own rule: its `D3DRS_COLORWRITEENABLE<n>` when the program writes `oC<n>` (`ps_written`,
/// which is 1 for the fixed-function stage), empty otherwise, so a declared target the program
/// does not write keeps its contents. Its blend is the draw's, clamped on its own destination
/// alpha (`has_alpha`), as mtld3d's extra targets blend.
#[must_use]
pub fn core_extras(
    formats: [u32; 3],
    rs: &[u32; RENDER_STATE_COUNT],
    ps_written: u8,
    has_alpha: u8,
) -> [Option<CoreExtra>; 3] {
    let bits = PipelineRsBits {
        color_write_mask_ext: [
            enum_value(rs, D3DRS_COLORWRITEENABLE1),
            enum_value(rs, D3DRS_COLORWRITEENABLE2),
            enum_value(rs, D3DRS_COLORWRITEENABLE3),
        ],
        ..PipelineRsBits::default()
    };
    let attached = ExtraColorAttachments {
        present_mask: extra_present(formats),
        ..ExtraColorAttachments::NONE
    };
    core::array::from_fn(|i| {
        (formats[i] != 0).then(|| CoreExtra {
            format: formats[i],
            // A colour write mask has four bits: its low byte is all of it.
            write_mask: bits
                .extra_write_mask(&attached, ps_written, i)
                .bits()
                .to_le_bytes()[0],
            blend: core_blend(rs, has_alpha & (1 << (i + 1)) != 0),
        })
    })
}

/// The slots of `formats` a pass attaches: bit `i` for slot `i + 1`, a non-zero `formats[i]`.
///
/// `ExtraColorAttachments::present_mask`'s convention, which the variant's `color_out_mask`
/// takes shifted by one.
#[must_use]
pub const fn extra_present(formats: [u32; 3]) -> u8 {
    let mut mask = 0;
    let mut i = 0;
    while i < formats.len() {
        if formats[i] != 0 {
            mask |= 1 << i;
        }
        i += 1;
    }
    mask
}

/// A core draw's pixel variant for its coverage (DXMTRS C4b-3d5).
///
/// What mtld3d's draw adds last: a `sample_mask` other than [`SAMPLE_MASK_ALL`] (the mask
/// `effective_sample_mask` narrowed against target 0) is the stage's `[[sample_mask]]` output, and
/// `alpha_to_coverage` (requested, on a multisampled target) takes the alpha test's place, so the
/// stage tests no alpha. The fixed-function stage honours both, as a program does. Applied to the
/// final variant, which the alpha-reference bind and the key then take.
#[must_use]
pub fn core_coverage_variant(
    mut variant: VariantKey,
    sample_mask: u8,
    alpha_to_coverage: bool,
) -> VariantKey {
    if sample_mask != SAMPLE_MASK_ALL {
        variant.flags.insert(VariantFlags::SAMPLE_MASK);
        variant.sample_mask = sample_mask;
    }
    if alpha_to_coverage {
        variant.alpha_func = 0;
    }
    variant
}

/// A core draw's pixel variant for the view its pass attaches (C4b-3d3).
///
/// `hardware` is whether that view is the target's sRGB twin: Metal then encodes after the
/// blender, so the stage must not (`SRGB_WRITE` goes), as mtld3d's draw decides it. A target
/// with no twin keeps the stage's encode.
#[must_use]
pub fn core_srgb_variant(mut variant: VariantKey, hardware: bool) -> VariantKey {
    if hardware {
        variant.flags.remove(VariantFlags::SRGB_WRITE);
    }
    variant
}

/// The sampled pixel slots of a core draw by what they hold, one bit a slot (C4b-3b, C4b-3d2).
///
/// What mtld3d's draw folds into its variant from the stage bindings.
#[derive(Debug, Default)]
pub struct SampledMasks {
    /// Volume textures.
    pub volume: u16,
    /// Cube textures.
    pub cube: u16,
    /// Depth-format textures: a shadow sample, unless the slot is in `depth_fetch`.
    pub depth: u16,
    /// The depth formats sampled raw (INTZ, DF16, DF24), a subset of `depth`.
    pub depth_fetch: u16,
    /// The raw depth formats that read as red alone (DF16, DF24).
    pub raw_depth_red: u16,
    /// Slots whose sample is a fetch4 gather.
    pub fetch4: u16,
    /// The fetch4 slots that gather alpha (A8).
    pub fetch4_alpha: u16,
    /// Point-filtered 2D colour slots moved onto D3D's sub-texel grid.
    pub point_filter: u16,
}

/// A textured core draw's variant (C4b-3b).
///
/// Its sampled slots typed by `masks`, `LOD_BIAS` when it binds its LOD table.
#[must_use]
pub fn core_texture_variant(
    mut variant: VariantKey,
    masks: &SampledMasks,
    lod_table: bool,
) -> VariantKey {
    variant.volume_sampler_mask = masks.volume;
    variant.cube_sampler_mask = masks.cube;
    variant.depth_sampler_mask = masks.depth;
    variant.depth_fetch_mask = masks.depth_fetch;
    variant.raw_depth_red_mask = masks.raw_depth_red;
    variant.fetch4_mask = masks.fetch4;
    variant.fetch4_alpha_mask = masks.fetch4_alpha;
    variant.point_filter_mask = masks.point_filter;
    variant.flags.set(VariantFlags::LOD_BIAS, lod_table);
    variant
}

bitflags::bitflags! {
    /// What a draw's state is, for [`core_draw_kinds`].
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DrawFlags: u16 {
        /// A vertex shader is bound.
        const VS_BOUND = 1 << 0;
        /// The bound vertex shader was created by a core device.
        const VS_CORE = 1 << 1;
        /// The layout is pre-transformed (POSITIONT).
        const LAYOUT_RHW = 1 << 3;
        /// A pixel shader is bound.
        const PS_BOUND = 1 << 4;
        /// The bound pixel shader was created by a core device.
        const PS_CORE = 1 << 5;
        /// A sampled vertex slot holds a depth-format texture.
        const VERTEX_DEPTH_TEXTURE = 1 << 10;
    }
}

/// What [`core_draw_kinds`] decides on.
#[derive(Clone, Copy, Default)]
pub struct DrawFacts {
    pub flags: DrawFlags,
}

/// A stage of a core draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageKind {
    Ff,
    Prog,
}

/// Why the core refuses a draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreRefusal {
    /// A bound shader was not created by a core device.
    NotCoreShader,
    /// A sampled vertex slot holds a depth-format texture (C4c).
    VertexDepthTexture,
}

impl CoreRefusal {
    /// The refusal's static name, which the front end logs once.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotCoreShader => {
                "IDirect3DDevice9::Draw*PrimitiveUP (a shader no core device created)"
            }
            Self::VertexDepthTexture => {
                "IDirect3DDevice9::Draw*PrimitiveUP (a depth texture at a vertex sampler)"
            }
        }
    }
}

/// The stages a core draw of `f` takes, or why the core refuses it.
///
/// A pre-transformed layout takes the fixed-function vertex stage whether a vertex shader is
/// bound or not, as D3D9 bypasses it; so does any layout with no vertex shader, whose transforms,
/// lights and texture coordinates the fixed-function vertex stage computes.
///
/// # Errors
///
/// The first reason the core does not draw `f`.
pub const fn core_draw_kinds(f: DrawFacts) -> Result<(StageKind, StageKind), CoreRefusal> {
    let flags = f.flags;
    if flags.contains(DrawFlags::VERTEX_DEPTH_TEXTURE) {
        return Err(CoreRefusal::VertexDepthTexture);
    }
    let vs = if flags.contains(DrawFlags::LAYOUT_RHW) || !flags.contains(DrawFlags::VS_BOUND) {
        StageKind::Ff
    } else if !flags.contains(DrawFlags::VS_CORE) {
        return Err(CoreRefusal::NotCoreShader);
    } else {
        StageKind::Prog
    };
    let ps = if !flags.contains(DrawFlags::PS_BOUND) {
        StageKind::Ff
    } else if !flags.contains(DrawFlags::PS_CORE) {
        return Err(CoreRefusal::NotCoreShader);
    } else {
        StageKind::Prog
    };
    Ok((vs, ps))
}

/// The depth format a core draw's key names (C4b-3d2).
///
/// `bound` is the bound depth-stencil's `WMTPixelFormat` (none: the key names none),
/// `samples_bound` whether the draw samples it, `uses_plane` whether the draw's state tests or
/// writes one of its planes, and `same_samples` whether its sample count is colour target 0's.
/// One of another count is left out before anything else, as mtld3d's pass leaves it out: the
/// key names none (DXMTRS C4b-3d5). A depth-stencil the draw does not sample is the key's,
/// whatever its size (C4b-3d3). When a draw samples it and uses no plane, the depth-stencil is
/// left out of the pass so no snapshot copy is needed; when it samples it and uses a plane, the
/// key keeps `format` so the attachment stays in the pass while `d3d9-rt` blits a snapshot for
/// sampling.
#[must_use]
pub const fn core_key_depth(
    bound: Option<u32>,
    samples_bound: bool,
    uses_plane: bool,
    same_samples: bool,
) -> u32 {
    let Some(format) = bound else {
        return 0;
    };
    if !same_samples {
        return 0;
    }
    if samples_bound && !uses_plane {
        return 0;
    }
    format
}

/// The float rows a stage binds: the whole 256-row file under relative addressing.
///
/// The translator clamps a relative index to 0-255, so any row may be read.
#[must_use]
pub const fn float_rows(max_const_used: u32, relative: bool) -> u32 {
    if relative { 256 } else { max_const_used }
}

/// The bytes of `count` vertices `stride` bytes apart; `None` past `i32::MAX`.
///
/// The bound holds on every host: a caller's slice may not exceed `isize::MAX`, 2 GiB on i686,
/// and no D3D9 UP draw passes that much.
#[must_use]
pub fn up_byte_count(stride: u32, count: u32) -> Option<usize> {
    usize::try_from(i32::try_from(stride.checked_mul(count)?).ok()?).ok()
}

/// The vertices an indexed UP draw reads: `[0, min_vertex_index + num_vertices)`.
///
/// `None` past `u32`.
#[must_use]
pub const fn indexed_up_vertices(min_vertex_index: u32, num_vertices: u32) -> Option<u32> {
    min_vertex_index.checked_add(num_vertices)
}

/// D3D9's depth range: one narrower than 0.001 (or inverted) becomes `min_z .. min_z + 0.001`.
#[must_use]
pub const fn viewport_depth_range(min_z: f32, max_z: f32) -> (f32, f32) {
    (min_z, max_z.max(min_z + 0.001))
}

/// The Metal viewport of `v` on a `target` of `(width, height)`.
///
/// `(origin x, origin y, width, height, znear, zfar)`: a zero width or height covers the
/// target, as mtld3d's pass does, and the depth range is [`viewport_depth_range`]'s.
#[must_use]
pub fn core_viewport(v: &D3DVIEWPORT9, target: (u32, u32)) -> [f64; 6] {
    let (x, y, width, height) = drawn_rect(v, target);
    let (znear, zfar) = viewport_depth_range(v.min_z, v.max_z);
    [
        f64::from(x),
        f64::from(y),
        f64::from(width),
        f64::from(height),
        f64::from(znear),
        f64::from(zfar),
    ]
}

/// The rectangle `v` draws to on a `target` of `(width, height)`: all of it when unset.
///
/// `(x, y, width, height)`.
#[must_use]
pub const fn drawn_rect(v: &D3DVIEWPORT9, target: (u32, u32)) -> (u32, u32, u32, u32) {
    if v.width != 0 && v.height != 0 {
        (v.x, v.y, v.width, v.height)
    } else {
        (0, 0, target.0, target.1)
    }
}

/// The scissor a core draw is cut to, before the pass's extent clamps it (C4b-3d3).
///
/// `[x, y, width, height]`, as mtld3d resolves it: the scissor `rect` while `test`
/// (`D3DRS_SCISSORTESTENABLE`) is on, an inverted or empty one staying empty; the drawn viewport
/// with it off.
#[must_use]
pub fn core_scissor(test: bool, rect: D3DRECT, v: &D3DVIEWPORT9, target: (u32, u32)) -> [u32; 4] {
    if test {
        crate::render_state::scissor_snapshot_rect(rect).map(u32::from)
    } else {
        drawn_rect(v, target).into()
    }
}

/// The vertex stages' `PosFixup` of a draw through `v` on `target`.
///
/// `(1 / width, -1 / height, depth clamp, point scale, depth bias)` of the drawn viewport: the
/// half-pixel offset, `clamp_z` ([`rhw_depth_clamp`]), `point_scale` (physical-over-logical ratio
/// on scaled targets), and `depth_bias` in clip depth (`d3d_depth_bias_to_clip`).
#[must_use]
pub fn pos_fixup(
    v: &D3DVIEWPORT9,
    target: (u32, u32),
    clamp_z: bool,
    point_scale: f32,
    depth_bias: f32,
) -> [f32; 5] {
    let (_, _, width, height) = drawn_rect(v, target);
    let pixels = |n: u32| f32::from(u16::try_from(n.max(1)).unwrap_or(u16::MAX));
    [
        1.0 / pixels(width),
        -1.0 / pixels(height),
        f32::from(u8::from(clamp_z)),
        point_scale,
        depth_bias,
    ]
}

/// Whether a draw clamps its depth in the vertex stage, as mtld3d's draw decides it.
///
/// A pre-transformed (`rhw`) draw does, unless a depth test is live: `has_depth` is whether the
/// draw has a depth-stencil attached, `depth_enable` whether `D3DRS_ZENABLE` is on.
#[must_use]
pub const fn rhw_depth_clamp(rhw: bool, has_depth: bool, depth_enable: bool) -> bool {
    rhw && !(has_depth && depth_enable)
}

#[cfg(test)]
mod tests;
