use core::{
    ffi::{CStr, c_char},
    fmt::Write,
    mem::{offset_of, size_of},
    sync::atomic::{
        AtomicU64, AtomicUsize,
        Ordering::{Release, SeqCst},
    },
};
use std::{
    collections::VecDeque,
    sync::MutexGuard,
    thread,
    time::{Duration, Instant},
};

use winemetal_sys::wire::{
    WMT_COLOR_SPACE_BT2020, WMT_COLOR_SPACE_INVALID, WMT_COLOR_SPACE_SRGB_LINEAR,
    WMT_PIXEL_FORMAT_BGRA8_UNORM, WMT_PIXEL_FORMAT_BGRA8_UNORM_S_RGB, WMT_PIXEL_FORMAT_BGRX8_UNORM,
    WMT_PIXEL_FORMAT_BGRX8_UNORM_S_RGB, WMT_PIXEL_FORMAT_RGB10A2_UNORM,
    WMT_PIXEL_FORMAT_RGBA8_UNORM, WMT_PIXEL_FORMAT_RGBA8_UNORM_S_RGB,
    WMT_PIXEL_FORMAT_RGBA16_FLOAT, WMT_RENDER_COMMAND_UPDATE_FENCE,
    WMT_RENDER_COMMAND_WAIT_FOR_FENCE, WMT_RENDER_STAGE_FRAGMENT, WMT_RENDER_STAGE_VERTEX,
    WmtcmdRenderFenceOp,
};

use super::*;

/// The C++ presenter's recorded run: the scenarios.
///
/// `golden/presenter.cpp` over `dxmt_presenter.cpp`; `GOLDEN_CALLS` is what its stubs printed.
const GOLDEN_MATRIX: &str = include_str!("golden/matrix.txt");
const GOLDEN_CALLS: &str = include_str!("golden/calls.txt");

/// The handles the C++ golden passes in, named as it names them.
const DEVICE: u64 = 0xD1;
const LAYER: u64 = 0x1A;
const CMDBUF: u64 = 0xC0;
const BACKBUFFER: u64 = 0xBB;
const LIBRARY: u64 = 0x11B;

/// What the fakes answer and print.
///
/// A static, because the fakes are winemetal's C functions, which the presenter calls with no
/// object of the test's to reach. A test that uses them holds [`SERIAL`] and starts with
/// [`reset`].
static FAKE: Mutex<Fake> = Mutex::new(Fake::new());

/// Held by each test that uses the fakes: they are one process-wide set.
static SERIAL: Mutex<()> = Mutex::new(());

/// The display queries answered, each after its line.
///
/// It orders the golden's `syncwait` thread against the scenario's.
static QUERIES: AtomicUsize = AtomicUsize::new(0);

struct Fake {
    out: String,
    names: Vec<(u64, String)>,
    counters: Vec<(&'static str, u32)>,
    next: u64,
    textures: Vec<(u64, u64)>,
    display: (u64, u64, WMTHDRMetadata, WMTEDRValue),
    layer: WMTLayerProps,
    source: (u64, u64),
    drawable_pixel_format: Option<u32>,
    drawable_size: Option<(u64, u64)>,
    edr_override: Option<WMTEDRValue>,
}

impl Fake {
    const fn new() -> Self {
        Self {
            out: String::new(),
            names: Vec::new(),
            counters: Vec::new(),
            next: 0x1000,
            textures: Vec::new(),
            display: (
                0,
                WMT_COLOR_SPACE_SRGB,
                NO_HDR_METADATA,
                WMTEDRValue {
                    maximum_edr_color_component_value: 1.0,
                    maximum_potential_edr_color_component_value: 1.0,
                },
            ),
            layer: layer_props(2560.0, 1440.0, 2.0),
            source: (0, 0),
            drawable_pixel_format: None,
            drawable_size: None,
            edr_override: None,
        }
    }

    /// A new handle named `<kind>#<n>`.
    fn handle(&mut self, kind: &'static str) -> u64 {
        let h = self.next;
        self.next += 1;
        let n = if let Some(c) = self.counters.iter_mut().find(|c| c.0 == kind) {
            c.1 += 1;
            c.1
        } else {
            self.counters.push((kind, 1));
            1
        };
        self.names.push((h, format!("{kind}#{n}")));
        h
    }

    fn name(&self, h: u64) -> String {
        let fixed = match h {
            0 => "null",
            DEVICE => "device",
            LAYER => "layer",
            CMDBUF => "cmdbuf",
            BACKBUFFER => "backbuffer",
            LIBRARY => "library",
            _ => "",
        };
        if !fixed.is_empty() {
            return fixed.to_owned();
        }
        self.names
            .iter()
            .find(|n| n.0 == h)
            .map_or_else(|| format!("0x{h:x}"), |n| n.1.clone())
    }

    fn say(&mut self, line: &str) {
        self.out.push_str(line);
        self.out.push('\n');
    }
}

/// `MetalLayer_getProps`'s answer: the golden's layer of `width` × `height` at `scale`.
const fn layer_props(width: f64, height: f64, scale: f64) -> WMTLayerProps {
    WMTLayerProps {
        device: 0,
        contents_scale: scale,
        drawable_width: width,
        drawable_height: height,
        opaque: 0,
        display_sync_enabled: 1,
        framebuffer_only: 1,
        pixel_format: WMT_PIXEL_FORMAT_BGRA8_UNORM,
    }
}

fn fake() -> MutexGuard<'static, Fake> {
    FAKE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets every handle and line, as the golden does at each scenario.
///
/// This thread's retains and releases go to the fakes' log from then on.
fn reset() {
    *fake() = Fake::new();
    crate::fakes::log_object_calls(object_call);
    crate::fakes::on_autorelease_pool(Some(fake_pool));
}

/// The retains and releases, from `crate::fakes`, as the C++ golden's stubs print them.
fn object_call(name: &'static str, object: u64) {
    let mut f = fake();
    let line = format!("  {name} {}", f.name(object));
    f.say(&line);
}

fn say(line: &str) {
    fake().say(line);
}

fn take() -> String {
    core::mem::take(&mut fake().out)
}

/// `printf(format, value)` for one `double` conversion.
fn c_format(format: &CStr, value: f64) -> String {
    let mut buf = [0_u8; 64];
    // SAFETY: a buffer of its length; a format with one `double` conversion.
    let n = unsafe { libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), value) };
    String::from_utf8_lossy(&buf[..usize::try_from(n).expect("a length")]).into_owned()
}

/// `%g`.
fn g(value: f64) -> String {
    c_format(c"%g", value)
}

fn colorspace_name(cs: u64) -> &'static str {
    match cs {
        WMT_COLOR_SPACE_SRGB => "sRGB",
        WMT_COLOR_SPACE_SRGB_LINEAR => "sRGBLinear",
        WMT_COLOR_SPACE_BT2020 => "BT2020",
        WMT_COLOR_SPACE_HDR_PQ => "HDR_PQ",
        WMT_COLOR_SPACE_HDR_SC_RGB => "HDR_scRGB",
        WMT_COLOR_SPACE_INVALID => "Invalid",
        _ => "?",
    }
}

fn hdr_text(m: &WMTHDRMetadata) -> String {
    format!(
        "{{r={},{} g={},{} b={},{} w={},{} maxmaster={} minmaster={} maxcll={} maxfall={}}}",
        m.red_primary[0],
        m.red_primary[1],
        m.green_primary[0],
        m.green_primary[1],
        m.blue_primary[0],
        m.blue_primary[1],
        m.white_point[0],
        m.white_point[1],
        m.max_mastering_luminance,
        m.min_mastering_luminance,
        m.max_content_light_level,
        m.max_frame_average_light_level
    )
}

fn props_text(f: &Fake, p: &WMTLayerProps) -> String {
    format!(
        "{{device={} contents_scale={} drawable={}x{} opaque={} display_sync={} \
         framebuffer_only={} pixel_format=0x{:x}}}",
        f.name(p.device),
        g(p.contents_scale),
        g(p.drawable_width),
        g(p.drawable_height),
        p.opaque,
        p.display_sync_enabled,
        p.framebuffer_only,
        p.pixel_format
    )
}

/// FNV-1a over `bytes`.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The bytes a `WMTMemoryPointer` points to.
///
/// # Safety
///
/// `m` points to `len` readable bytes.
unsafe fn bytes<'a>(m: MemPtr, len: usize) -> &'a [u8] {
    let p = core::ptr::with_exposed_provenance::<u8>(usize::try_from(m.ptr).expect("an address"));
    // SAFETY: the caller's promise.
    unsafe { core::slice::from_raw_parts(p, len) }
}

/// The value of a C string argument.
///
/// # Safety
///
/// `s` is a NUL-terminated string.
unsafe fn text(s: *const c_char) -> String {
    // SAFETY: the caller's promise.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

fn fake_pool() -> u64 {
    let mut f = fake();
    let h = f.handle("pool");
    let line = format!("  NSAutoreleasePool_alloc_init -> {}", f.name(h));
    f.say(&line);
    h
}

#[unsafe(export_name = "MetalLayer_getProps")]
extern "C-unwind" fn fake_get_props(layer: u64, props: *mut WMTLayerProps) {
    let mut f = fake();
    // SAFETY: the presenter's props, writable.
    unsafe { props.write(f.layer) };
    let line = format!(
        "  MetalLayer_getProps {} -> {}",
        f.name(layer),
        props_text(&f, &f.layer)
    );
    f.say(&line);
}

#[unsafe(export_name = "MetalLayer_setProps")]
extern "C-unwind" fn fake_set_props(layer: u64, props: *const WMTLayerProps) {
    let mut f = fake();
    // SAFETY: the presenter's props, readable.
    let props = unsafe { &*props };
    let line = format!(
        "  MetalLayer_setProps {} {}",
        f.name(layer),
        props_text(&f, props)
    );
    f.say(&line);
}

#[unsafe(export_name = "MetalLayer_setColorSpace")]
extern "C-unwind" fn fake_set_color_space(layer: u64, cs: u64) -> bool {
    let mut f = fake();
    let line = format!(
        "  MetalLayer_setColorSpace {} {}",
        f.name(layer),
        colorspace_name(cs)
    );
    f.say(&line);
    true
}

#[unsafe(export_name = "MetalLayer_nextDrawable")]
extern "C-unwind" fn fake_next_drawable(layer: u64) -> u64 {
    let mut f = fake();
    let h = f.handle("drawable");
    let line = format!(
        "  MetalLayer_nextDrawable {} -> {}",
        f.name(layer),
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MetalDrawable_texture")]
extern "C-unwind" fn fake_drawable_texture(drawable: u64) -> u64 {
    let mut f = fake();
    let known = f.textures.iter().find(|t| t.0 == drawable).map(|t| t.1);
    let t = known.unwrap_or_else(|| {
        let t = f.handle("drawable-texture");
        f.textures.push((drawable, t));
        t
    });
    let line = format!(
        "  MetalDrawable_texture {} -> {}",
        f.name(drawable),
        f.name(t)
    );
    f.say(&line);
    t
}

#[unsafe(export_name = "MTLDevice_newTexture")]
extern "C-unwind" fn fake_new_texture(device: u64, info: *mut WMTTextureInfo) -> u64 {
    let mut f = fake();
    // SAFETY: the presenter's info, readable.
    let i = unsafe { &*info };
    let h = f.handle("texture");
    let line = format!(
        "  MTLDevice_newTexture {} {{format=0x{:x} w={} h={} d={} array={} type={} mips={} \
         samples={} usage={} options=0x{:x} flags={} mach_port={}}} -> {}",
        f.name(device),
        i.pixel_format,
        i.width,
        i.height,
        i.depth,
        i.array_length,
        i.r#type(),
        i.mipmap_level_count(),
        i.sample_count(),
        i.usage(),
        i.options & 0xffff_ffff,
        i.flags,
        i.mach_port,
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MTLTexture_replaceRegion")]
extern "C-unwind" fn fake_replace_region(
    texture: u64,
    o: WMTOrigin,
    s: WMTSize,
    level: u64,
    slice: u64,
    data: MemPtr,
    bytes_per_row: u64,
    bytes_per_image: u64,
) {
    // SAFETY: the presenter's row, `bytes_per_row` bytes.
    let row = unsafe { bytes(data, usize::try_from(bytes_per_row).expect("a length")) };
    let mut f = fake();
    let line = format!(
        "  MTLTexture_replaceRegion {} origin={},{},{} size={}x{}x{} level={level} slice={slice} \
         bytes_per_row={bytes_per_row} bytes_per_image={bytes_per_image} data_fnv={:016x}",
        f.name(texture),
        o.x,
        o.y,
        o.z,
        s.width,
        s.height,
        s.depth,
        fnv(row)
    );
    f.say(&line);
}

#[unsafe(export_name = "MTLTexture_pixelFormat")]
extern "C-unwind" fn fake_pixel_format(texture: u64) -> u32 {
    let drawable_fmt = fake().drawable_pixel_format;
    if let Some(fmt) = drawable_fmt {
        if texture == BACKBUFFER {
            return WMT_PIXEL_FORMAT_BGRA8_UNORM;
        }
        return fmt;
    }
    // The golden replay exercises the render path; different formats keep the blit fast path
    // out of it while still answering the query the presenter makes.
    u32::from(texture != BACKBUFFER)
}

#[unsafe(export_name = "MTLTexture_width")]
extern "C-unwind" fn fake_width(texture: u64) -> u64 {
    let f = fake();
    if texture == BACKBUFFER {
        f.source.0
    } else {
        f.drawable_size.map_or(0, |s| s.0)
    }
}

#[unsafe(export_name = "MTLTexture_height")]
extern "C-unwind" fn fake_height(texture: u64) -> u64 {
    let f = fake();
    if texture == BACKBUFFER {
        f.source.1
    } else {
        f.drawable_size.map_or(0, |s| s.1)
    }
}

#[unsafe(export_name = "MetalLayer_getEDRValue")]
extern "C-unwind" fn fake_get_edr_value(layer: u64, value: *mut WMTEDRValue) {
    let mut f = fake();
    let edr = f.edr_override.unwrap_or(f.display.3);
    // SAFETY: the presenter's out pointer, writable.
    unsafe { value.write(edr) };
    let line = format!(
        "  MetalLayer_getEDRValue {} -> edr={}/{}",
        f.name(layer),
        g(f64::from(edr.maximum_edr_color_component_value)),
        g(f64::from(edr.maximum_potential_edr_color_component_value)),
    );
    f.say(&line);
}

#[unsafe(export_name = "MTLLibrary_newFunction")]
extern "C-unwind" fn fake_new_function(library: u64, name: *const c_char) -> u64 {
    // SAFETY: the presenter's name, NUL-terminated.
    let name = unsafe { text(name) };
    let mut f = fake();
    let h = f.handle("function");
    let line = format!(
        "  MTLLibrary_newFunction {} \"{name}\" -> {}",
        f.name(library),
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MTLLibrary_newFunctionWithConstants")]
extern "C-unwind" fn fake_new_function_with_constants(
    library: u64,
    name: *const c_char,
    constants: *const WMTFunctionConstant,
    n: u32,
    _error: *mut u64,
) -> u64 {
    // SAFETY: the presenter's name, NUL-terminated.
    let name = unsafe { text(name) };
    // SAFETY: the presenter's `n` constants.
    let constants =
        unsafe { core::slice::from_raw_parts(constants, usize::try_from(n).expect("a count")) };
    let mut list = String::new();
    for c in constants {
        // SAFETY: each constant's data is a `uint32_t` of the presenter's.
        let value = u32::from_ne_bytes(unsafe { bytes(c.data, 4) }.try_into().expect("4 bytes"));
        write!(
            list,
            " [index=0x{:x} type={} value={value}]",
            c.index, c.r#type
        )
        .expect("a String");
    }
    let mut f = fake();
    let h = f.handle("function");
    let line = format!(
        "  MTLLibrary_newFunctionWithConstants {} \"{name}\" n={n}{list} -> {}",
        f.name(library),
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MTLDevice_newRenderPipelineState")]
extern "C-unwind" fn fake_new_pipeline(
    device: u64,
    info: *const WMTRenderPipelineInfo,
    _error: *mut u64,
) -> u64 {
    // SAFETY: the presenter's info, readable.
    let i = unsafe { &*info };
    let mut f = fake();
    let h = f.handle("pso");
    let mut colors = String::new();
    for (k, c) in i.colors.iter().enumerate() {
        if k == 0 || c.pixel_format != 0 {
            write!(
                colors,
                " c{k}={{fmt=0x{:x} rgb_op={} alpha_op={} src_rgb={} dst_rgb={} src_a={} dst_a={} \
                 mask={} blend={}}}",
                c.pixel_format,
                c.rgb_blend_operation,
                c.alpha_blend_operation,
                c.src_rgb_blend_factor,
                c.dst_rgb_blend_factor,
                c.src_alpha_blend_factor,
                c.dst_alpha_blend_factor,
                c.write_mask,
                c.blending_enabled
            )
            .expect("a String");
        }
    }
    let line = format!(
        "  MTLDevice_newRenderPipelineState {}{colors} alpha_to_coverage={} logic={}/{} raster={} \
         samples={} depth_fmt=0x{:x} stencil_fmt=0x{:x} vs={} fs={} immutable_vb={} \
         immutable_fb={} topology={} tess={}/{}/{}/{} archive={} lookup={}/{} \
         fail_on_miss={} icb={} -> {}",
        f.name(device),
        i.alpha_to_coverage_enabled,
        i.logic_operation_enabled,
        i.logic_operation,
        i.rasterization_enabled,
        i.raster_sample_count,
        i.depth_pixel_format,
        i.stencil_pixel_format,
        f.name(i.vertex_function),
        f.name(i.fragment_function),
        i.immutable_vertex_buffers,
        i.immutable_fragment_buffers,
        i.input_primitive_topology,
        i.tessellation_partition_mode,
        i.max_tessellation_factor,
        i.tessellation_output_winding_order,
        i.tessellation_factor_step,
        f.name(i.binary_archive_for_serialization),
        i.num_binary_archives_for_lookup,
        u8::from(i.binary_archives_for_lookup.ptr != 0),
        i.fail_on_binary_archive_miss,
        i.support_indirect_command_buffers,
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MTLCommandBuffer_renderCommandEncoder")]
extern "C-unwind" fn fake_render_encoder(cmdbuf: u64, info: *mut WMTRenderPassInfo) -> u64 {
    // SAFETY: the presenter's info, readable, every byte written (its padding zeroed).
    let whole =
        unsafe { core::slice::from_raw_parts(info.cast::<u8>(), size_of::<WMTRenderPassInfo>()) };
    // SAFETY: as above.
    let i = unsafe { &*info };
    let c = &i.colors[0];
    let mut f = fake();
    let h = f.handle("encoder");
    let line = format!(
        "  MTLCommandBuffer_renderCommandEncoder {} color0={{tex={} load={} store={} level={} \
         slice={} depth_plane={} clear={},{},{},{} resolve={},{},{},{}}} \
         depth={{tex={} load={} store={} clear={}}} stencil={{tex={} load={} store={} clear={}}} \
         default_samples={} rt_array={} tile={}x{} rt={}x{} vis={},{} \
         whole_struct_fnv={:016x} -> {}",
        f.name(cmdbuf),
        f.name(c.texture),
        c.load_action,
        c.store_action,
        c.level,
        c.slice,
        c.depth_plane,
        g(c.clear_color.r),
        g(c.clear_color.g),
        g(c.clear_color.b),
        g(c.clear_color.a),
        f.name(c.resolve_texture),
        c.resolve_level,
        c.resolve_slice,
        c.resolve_depth_plane,
        f.name(i.depth.texture),
        i.depth.load_action,
        i.depth.store_action,
        g(f64::from(i.depth.clear_depth)),
        f.name(i.stencil.texture),
        i.stencil.load_action,
        i.stencil.store_action,
        i.stencil.clear_stencil,
        i.default_raster_sample_count,
        i.render_target_array_length,
        i.tile_width,
        i.tile_height,
        i.render_target_width,
        i.render_target_height,
        i.visibility_accumulate,
        f.name(i.visibility_buffer),
        fnv(whole),
        f.name(h)
    );
    f.say(&line);
    h
}

#[unsafe(export_name = "MTLCommandEncoder_endEncoding")]
extern "C-unwind" fn fake_end_encoding(encoder: u64) {
    let mut f = fake();
    let line = format!("  MTLCommandEncoder_endEncoding {}", f.name(encoder));
    f.say(&line);
}

/// One record of a `wmtcmd` list, as the golden prints it.
///
/// # Safety
///
/// `c` is a render record of the presenter's (or a fence record of the test's).
unsafe fn record(f: &Fake, encoder: &str, c: *const WmtcmdBase) -> String {
    // SAFETY: the caller's promise.
    let kind = unsafe { (*c).r#type };
    match kind {
        WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE => {
            // SAFETY: a record of that type.
            let r = unsafe { &*c.cast::<WmtcmdRenderSettexture>() };
            format!(
                "  record {encoder} SetFragmentTexture texture={} index={}",
                f.name(r.texture),
                r.index
            )
        }
        WMT_RENDER_COMMAND_SET_FRAGMENT_BYTES => {
            // SAFETY: as above.
            let r = unsafe { &*c.cast::<WmtcmdRenderSetbytes>() };
            // SAFETY: the presenter's `length` bytes.
            let data = unsafe { bytes(r.bytes, usize::try_from(r.length).expect("a length")) };
            let mut hex = String::new();
            for b in data {
                write!(hex, "{b:02x}").expect("a String");
            }
            format!(
                "  record {encoder} SetFragmentBytes length={} index={} bytes={hex}",
                r.length, r.index
            )
        }
        WMT_RENDER_COMMAND_SET_PSO => {
            // SAFETY: as above.
            let r = unsafe { &*c.cast::<WmtcmdRenderSetpso>() };
            format!("  record {encoder} SetPSO pso={}", f.name(r.pso))
        }
        WMT_RENDER_COMMAND_SET_VIEWPORTS => {
            // SAFETY: as above.
            let r = unsafe { &*c.cast::<WmtcmdRenderSetviewports>() };
            let size = size_of::<WMTViewport>() * usize::from(r.viewport_count);
            // SAFETY: the presenter's viewports.
            let raw = unsafe { bytes(r.viewports, size) };
            let mut line = format!("  record {encoder} SetViewports count={}", r.viewport_count);
            for v in raw.chunks(size_of::<WMTViewport>()) {
                let d: Vec<f64> = v
                    .chunks(8)
                    .map(|b| f64::from_ne_bytes(b.try_into().expect("8 bytes")))
                    .collect();
                write!(
                    line,
                    " {{origin={},{} size={}x{} z={}..{}}}",
                    g(d[0]),
                    g(d[1]),
                    g(d[2]),
                    g(d[3]),
                    g(d[4]),
                    g(d[5])
                )
                .expect("a String");
            }
            line
        }
        WMT_RENDER_COMMAND_DRAW => {
            // SAFETY: as above.
            let r = unsafe { &*c.cast::<WmtcmdRenderDraw>() };
            format!(
                "  record {encoder} Draw primitive={} vertex_start={} vertex_count={} \
                 instance_count={} base_instance={}",
                r.primitive_type, r.vertex_start, r.vertex_count, r.instance_count, r.base_instance
            )
        }
        WMT_RENDER_COMMAND_WAIT_FOR_FENCE | WMT_RENDER_COMMAND_UPDATE_FENCE => {
            // SAFETY: as above.
            let r = unsafe { &*c.cast::<WmtcmdRenderFenceOp>() };
            let op = if kind == WMT_RENDER_COMMAND_WAIT_FOR_FENCE {
                "WaitForFence"
            } else {
                "UpdateFence"
            };
            format!(
                "  record {encoder} {op} fence={} stages={}",
                f.name(r.fence),
                r.stages
            )
        }
        _ => format!("  record {encoder} type={kind} (not decoded)"),
    }
}

#[unsafe(export_name = "MTLRenderCommandEncoder_encodeCommands")]
extern "C-unwind" fn fake_encode_commands(encoder: u64, head: *const WmtcmdBase) {
    let mut f = fake();
    let name = f.name(encoder);
    let mut c = head;
    while !c.is_null() {
        // SAFETY: a record of the list the caller passed.
        let line = unsafe { record(&f, &name, c) };
        f.say(&line);
        // SAFETY: as above.
        let next = unsafe { (*c).next.ptr };
        c = core::ptr::with_exposed_provenance(usize::try_from(next).expect("an address"));
    }
    drop(f);
}

#[unsafe(export_name = "WMTQueryDisplaySettingForLayer")]
extern "C-unwind" fn fake_query_display(
    layer: u64,
    version: *mut u64,
    cs: *mut u64,
    metadata: *mut WMTHDRMetadata,
    edr: *mut WMTEDRValue,
) {
    let mut f = fake();
    let (answer, colorspace, hdr, edr_value) = f.display;
    // SAFETY: the presenter's out pointers, each writable.
    unsafe { version.write(answer) };
    // SAFETY: as above.
    unsafe { cs.write(colorspace) };
    // SAFETY: as above.
    unsafe { metadata.write(hdr) };
    // SAFETY: as above.
    unsafe { edr.write(edr_value) };
    let line = format!(
        "  WMTQueryDisplaySettingForLayer {} -> version={answer} cs={} hdr={} edr={}/{}",
        f.name(layer),
        colorspace_name(colorspace),
        hdr_text(&hdr),
        g(f64::from(edr_value.maximum_edr_color_component_value)),
        g(f64::from(
            edr_value.maximum_potential_edr_color_component_value
        ))
    );
    f.say(&line);
    drop(f);
    QUERIES.fetch_add(1, SeqCst);
}

/// The golden's metadata `some` and `big`; anything else is none.
fn hdr(word: &str) -> WMTHDRMetadata {
    let (mastering, min, content, average) = match word {
        "some" => (1000, 1, 800, 400),
        "big" => (4000, 5, 9000, 700),
        _ => return NO_HDR_METADATA,
    };
    WMTHDRMetadata {
        red_primary: [34000, 16000],
        green_primary: [13250, 34500],
        blue_primary: [7500, 3000],
        white_point: [15635, 16450],
        max_mastering_luminance: mastering,
        min_mastering_luminance: min,
        max_content_light_level: content,
        max_frame_average_light_level: average,
    }
}

fn colorspace(word: &str) -> u64 {
    match word {
        "sRGB" => WMT_COLOR_SPACE_SRGB,
        "sRGBLinear" => WMT_COLOR_SPACE_SRGB_LINEAR,
        "BT2020" => WMT_COLOR_SPACE_BT2020,
        "PQ" | "HDR_PQ" => WMT_COLOR_SPACE_HDR_PQ,
        "scRGB" | "HDR_scRGB" => WMT_COLOR_SPACE_HDR_SC_RGB,
        _ => WMT_COLOR_SPACE_INVALID,
    }
}

fn format(word: &str) -> u32 {
    match word {
        "BGRA8Unorm" => WMT_PIXEL_FORMAT_BGRA8_UNORM,
        "BGRA8Unorm_sRGB" => WMT_PIXEL_FORMAT_BGRA8_UNORM_S_RGB,
        "RGBA8Unorm" => WMT_PIXEL_FORMAT_RGBA8_UNORM,
        "RGBA8Unorm_sRGB" => WMT_PIXEL_FORMAT_RGBA8_UNORM_S_RGB,
        "RGB10A2Unorm" => WMT_PIXEL_FORMAT_RGB10A2_UNORM,
        "RGBA16Float" => WMT_PIXEL_FORMAT_RGBA16_FLOAT,
        "BGRX8Unorm" => WMT_PIXEL_FORMAT_BGRX8_UNORM,
        "BGRX8Unorm_sRGB" => WMT_PIXEL_FORMAT_BGRX8_UNORM_S_RGB,
        "RGBA32Float" => WMT_PIXEL_FORMAT_RGBA32_FLOAT,
        _ => WMT_PIXEL_FORMAT_INVALID,
    }
}

/// The golden's ramp `v1` (version 7) or `v2` (version 8).
///
/// Written through the atomics, as an output writes one.
fn ramp(v2: bool) -> Box<DXMTGammaRamp> {
    let ramp = Box::new(DXMTGammaRamp {
        red: [const { AtomicU32::new(0) }; GAMMA_CP_COUNT],
        green: [const { AtomicU32::new(0) }; GAMMA_CP_COUNT],
        blue: [const { AtomicU32::new(0) }; GAMMA_CP_COUNT],
        version: AtomicU64::new(0),
    });
    for i in 0..GAMMA_CP_COUNT {
        let x = u32_to_f32(u32::try_from(i).expect("an index")) / 1023.0;
        let (r, gr, b) = if v2 {
            (x.sqrt(), x * x, 1.0 - x)
        } else {
            (x, 1.0 - x, 0.5)
        };
        ramp.red[i].store(r.to_bits(), Relaxed);
        ramp.green[i].store(gr.to_bits(), Relaxed);
        ramp.blue[i].store(b.to_bits(), Relaxed);
    }
    // Out of range points the C++ clamps, and a NaN it passes through.
    ramp.red[3].store((-0.5_f32).to_bits(), Relaxed);
    ramp.green[5].store(1.5_f32.to_bits(), Relaxed);
    ramp.blue[7].store(f32::INFINITY.to_bits(), Relaxed);
    ramp.red[9].store(f32::NAN.to_bits(), Relaxed);
    ramp.version.store(if v2 { 8 } else { 7 }, Release);
    ramp
}

fn new_presenter(scale_factor: f32, sample_count: u8) -> Presenter {
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor,
        sample_count,
    };
    // SAFETY: the fakes' objects, alive for the test.
    unsafe { Presenter::new(&desc) }
}

fn encode(p: &Presenter, metadata: &DXMTPresentMetadata) -> Option<Obj> {
    // SAFETY: the fakes' objects.
    unsafe { p.encode(CMDBUF, BACKBUFFER, metadata, |_| {}, |_| {}) }
}

/// A presenter whose first frame (id 1) was synchronised and is not done.
///
/// Its pipelines are built and the fakes' log is empty.
fn presenter() -> Presenter {
    reset();
    let p = new_presenter(1.0, 1);
    let _ = p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        1920.0,
        1080.0,
        1,
    );
    assert_eq!(p.synchronize().0, 1);
    take();
    p
}

fn pipelines_built(log: &str) -> usize {
    log.matches("MTLDevice_newRenderPipelineState").count()
}

/// Waits up to 2 s for `t` to end.
fn ends<T>(t: &thread::ScopedJoinHandle<'_, T>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !t.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    t.is_finished()
}

#[test]
fn sync_waits_for_every_requested_frame() {
    let _serial = serial();
    let p = presenter();
    assert!(p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        1920.0,
        1080.0,
        4
    ));
    thread::scope(|s| {
        let t = s.spawn(|| p.synchronize().0);
        thread::sleep(Duration::from_millis(200));
        assert!(!t.is_finished(), "frame 1 is not done: the rebuild waits");
        let releaser = s.spawn(|| p.frame_done(1));
        assert!(ends(&releaser));
        assert!(ends(&t), "frame 1 is done: the rebuild goes on");
        assert_eq!(t.join().expect("the sync"), 2);
    });
    assert_eq!(pipelines_built(&take()), 2);
}

#[test]
fn sync_wait_does_not_block_encode_state() {
    let _serial = serial();
    let p = presenter();
    let _ = p.change_layer_color_space(WMT_COLOR_SPACE_HDR_PQ);
    thread::scope(|s| {
        let a = s.spawn(|| p.synchronize().0);
        thread::sleep(Duration::from_millis(100));
        assert!(!a.is_finished(), "A waits for frame 1");
        let b = s.spawn(|| {
            let metadata = DXMTPresentMetadata {
                edr_scale: 1.0,
                max_content_luminance: 10000.0,
                max_display_luminance: 100.0,
            };
            drop(encode(&p, &metadata));
            p.frame_done(1);
        });
        assert!(ends(&b), "B encodes frame 1 while A waits");
        assert!(ends(&a));
        assert_eq!(a.join().expect("the sync"), 2);
    });
}

#[test]
fn frame_done_never_moves_back() {
    let _serial = serial();
    let p = presenter();
    let _ = p.synchronize();
    let _ = p.synchronize();
    p.frame_done(3);
    p.frame_done(1);
    p.frame_done(2);
    assert_eq!(*p.presented.lock().expect("the count"), 3);
    let _ = p.change_layer_color_space(WMT_COLOR_SPACE_BT2020);
    thread::scope(|s| {
        let t = s.spawn(|| p.synchronize().0);
        assert!(ends(&t), "every requested frame is done");
        assert_eq!(t.join().expect("the sync"), 4);
    });
}

#[test]
fn gamma_lut_is_the_cpps() {
    for v2 in [false, true] {
        let ramp = ramp(v2);
        let lut = gamma_lut(&ramp);
        assert_eq!(lut.len(), 4096);
        // std::clamp(v, 0.f, 1.f): v < 0 ? 0 : 1 < v ? 1 : v.
        let clamp = |v: f32| match (v < 0.0, 1.0 < v) {
            (true, _) => 0.0,
            (_, true) => 1.0,
            _ => v,
        };
        for i in 0..GAMMA_CP_COUNT {
            let point = |curve: &[AtomicU32; GAMMA_CP_COUNT]| {
                clamp(f32::from_bits(curve[i].load(Relaxed))).to_bits()
            };
            let want = [
                point(&ramp.red),
                point(&ramp.green),
                point(&ramp.blue),
                1.0_f32.to_bits(),
            ];
            let got: Vec<u32> = lut[i * 4..i * 4 + 4].iter().map(|v| v.to_bits()).collect();
            assert_eq!(got, want, "point {i} of ramp v{}", u8::from(v2) + 1);
        }
        assert!(lut[9 * 4].is_nan());
        assert_eq!(
            (lut[3 * 4], lut[5 * 4 + 1], lut[7 * 4 + 2]),
            (0.0, 1.0, 1.0)
        );
    }
}

#[test]
fn unchanged_properties_keep_the_pso() {
    let _serial = serial();
    let p = presenter();
    assert!(!p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        1280.0,
        720.0,
        1
    ));
    let _ = p.synchronize();
    let log = take();
    assert!(log.contains("MetalLayer_setProps layer"), "{log}");
    assert_eq!(pipelines_built(&log), 0, "{log}");
}

#[test]
fn changed_colorspace_marks_it() {
    let _serial = serial();
    let p = presenter();
    assert!(p.change_layer_color_space(WMT_COLOR_SPACE_HDR_PQ));
    assert!(!p.change_layer_color_space(WMT_COLOR_SPACE_HDR_PQ));
    p.frame_done(1);
    let _ = p.synchronize();
    let log = take();
    assert_eq!(pipelines_built(&log), 2);
    assert!(log.contains("[index=0x101 type=53 value=1]"), "{log}");
    assert!(
        log.contains("MetalLayer_setColorSpace layer HDR_PQ"),
        "{log}"
    );
}

#[test]
fn hdr_metadata_none_and_some() {
    let _serial = serial();
    let p = presenter();
    let some = hdr("some");
    let mut frame = 1;
    for (metadata, rebuilds) in [
        (None, false),
        (Some(&some), true),
        (Some(&some), true),
        (None, true),
        (None, false),
    ] {
        p.change_hdr_metadata(metadata);
        p.frame_done(frame);
        frame = p.synchronize().0;
        let built = pipelines_built(&take());
        assert_eq!(built == 2, rebuilds, "metadata {}", metadata.is_some());
    }
}

#[test]
fn present_metadata_as_cpp() {
    let edr = |a: f32, b: f32| WMTEDRValue {
        maximum_edr_color_component_value: a,
        maximum_potential_edr_color_component_value: b,
    };
    let bits = |m: DXMTPresentMetadata| {
        [
            m.edr_scale.to_bits(),
            m.max_content_luminance.to_bits(),
            m.max_display_luminance.to_bits(),
        ]
    };
    let f = |v: f32| v.to_bits();
    // SDR: the scale 1, 10000 nits of content, the display's potential × 100.
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_SRGB,
            edr(1.0, 1.0),
            Some(hdr("big"))
        )),
        [f(1.0), f(10000.0), f(100.0)]
    );
    // PQ: the EDR ratio; with metadata the largest of the display and the three levels.
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_HDR_PQ,
            edr(2.0, 8.0),
            None
        )),
        [f(0.25), f(10000.0), f(800.0)]
    );
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_HDR_PQ,
            edr(2.0, 8.0),
            Some(hdr("some"))
        )),
        [f(0.25), f(1000.0), f(800.0)]
    );
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_HDR_PQ,
            edr(2.0, 8.0),
            Some(hdr("big"))
        )),
        [f(0.25), f(9000.0), f(800.0)]
    );
    // scRGB: the ratio × the double 0.8, rounded to a float (0.5 × 0.8 = 0x3ecccccd).
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_HDR_SC_RGB,
            edr(3.0, 6.0),
            None
        )),
        [0x3ecc_cccd, f(10000.0), f(600.0)]
    );
    // An invalid colour space has the HDR bit.
    assert_eq!(
        bits(present_metadata(
            WMT_COLOR_SPACE_INVALID,
            edr(4.0, 5.0),
            None
        )),
        [f(0.8), f(10000.0), f(500.0)]
    );
}

#[test]
fn abi_structs_are_the_cpps() {
    // clang's layout of `dxmt::DXMTPresentMetadata` and `struct dxmt_presenter_callbacks`.
    assert_eq!(size_of::<DXMTPresentMetadata>(), 12);
    assert_eq!(offset_of!(DXMTPresentMetadata, edr_scale), 0);
    assert_eq!(offset_of!(DXMTPresentMetadata, max_content_luminance), 4);
    assert_eq!(offset_of!(DXMTPresentMetadata, max_display_luminance), 8);
    let ptr = size_of::<usize>();
    assert_eq!(size_of::<DxmtPresenterCallbacks>(), 3 * ptr);
    assert_eq!(offset_of!(DxmtPresenterCallbacks, wait), 0);
    assert_eq!(offset_of!(DxmtPresenterCallbacks, update), ptr);
    assert_eq!(offset_of!(DxmtPresenterCallbacks, ctx), 2 * ptr);
}

/// The golden's words of one op: `key=value` arguments, and `_<n>` for the n-th bare word.
fn args(words: &[&str]) -> Vec<(String, String)> {
    words
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, w)| {
            w.split_once('=').map_or_else(
                || (format!("_{i}"), (*w).to_owned()),
                |(k, v)| (k.to_owned(), v.to_owned()),
            )
        })
        .collect()
}

fn arg<'a>(args: &'a [(String, String)], key: &str) -> Option<&'a str> {
    args.iter().find(|a| a.0 == key).map(|a| a.1.as_str())
}

fn dims(s: &str) -> (u64, u64) {
    let (w, h) = s.split_once('x').expect("<w>x<h>");
    (w.parse().expect("a width"), h.parse().expect("a height"))
}

fn metadata_line(frame_id: u64, m: &DXMTPresentMetadata) -> String {
    let g9 = |v: f32| c_format(c"%.9g", f64::from(v));
    format!(
        "  -> frame_id={frame_id} metadata={{edr_scale={} max_content_luminance={} \
         max_display_luminance={}}} bits={:08x},{:08x},{:08x}",
        g9(m.edr_scale),
        g9(m.max_content_luminance),
        g9(m.max_display_luminance),
        m.edr_scale.to_bits(),
        m.max_content_luminance.to_bits(),
        m.max_display_luminance.to_bits()
    )
}

/// One scenario of the golden's matrix through the Rust presenter.
///
/// Printed as the C++ harness prints it.
fn scenario(line: &str, ramps: &[Box<DXMTGammaRamp>; 2]) {
    let (name, ops) = line.split_once('|').expect("<name> | <ops>");
    reset();
    say(&format!("== scenario {}", name.trim()));
    // The harness's `InternalCommandLibrary`: it adopts the library (no retain) and releases it
    // after the presenter is deleted, at the end of the scenario.
    // SAFETY: the golden's library handle, given back once by the fakes' release.
    let _library = unsafe { Obj::adopt(LIBRARY) };
    let mut presenter: Option<Presenter> = None;
    let mut pending: VecDeque<(u64, DXMTPresentMetadata)> = VecDeque::new();
    for op in ops.split(';') {
        let words: Vec<&str> = op.split_whitespace().collect();
        let Some(&verb) = words.first() else {
            continue;
        };
        let a = args(&words);
        say(&format!("> {}", op.trim()));
        if verb == "ctor" {
            let (mut width, mut height, mut scale) = (2560.0, 1440.0, 2.0);
            if let Some(layer) = arg(&a, "layer") {
                let (size, s) = layer.split_once('@').expect("<w>x<h>@<scale>");
                let (w, h) = dims(size);
                (width, height, scale) =
                    (u64_to_f64(w), u64_to_f64(h), s.parse().expect("a scale"));
            }
            fake().layer = layer_props(width, height, scale);
            let scale_factor = arg(&a, "scale").map_or(1.0, |s| s.parse().expect("a factor"));
            let samples = arg(&a, "samples").map_or(1, |s| s.parse().expect("a count"));
            presenter = Some(new_presenter(scale_factor, samples));
            continue;
        }
        let p = presenter.as_ref().expect("a ctor first");
        match verb {
            "props" => {
                let (w, h) = (arg(&a, "w").expect("w"), arg(&a, "h").expect("h"));
                let invalidated = p.change_layer_properties(
                    format(arg(&a, "fmt").expect("fmt")),
                    colorspace(arg(&a, "cs").expect("cs")),
                    u64_to_f64(w.parse().expect("a width")),
                    u64_to_f64(h.parse().expect("a height")),
                    arg(&a, "ms").expect("ms").parse().expect("a count"),
                );
                say(&format!("  -> invalidated={}", u8::from(invalidated)));
            }
            "cs" => {
                let invalidated =
                    p.change_layer_color_space(colorspace(arg(&a, "_1").expect("a name")));
                say(&format!("  -> invalidated={}", u8::from(invalidated)));
            }
            "hdr" => match arg(&a, "_1") {
                Some("none") => p.change_hdr_metadata(None),
                word => p.change_hdr_metadata(Some(&hdr(word.expect("a word")))),
            },
            "gamma" => match arg(&a, "_1") {
                Some("none") => p.change_gamma_ramp(None),
                word => p.change_gamma_ramp(Some(&ramps[usize::from(word != Some("v1"))])),
            },
            "display" => {
                let (max, potential) = arg(&a, "edr")
                    .expect("edr")
                    .split_once('/')
                    .expect("<a>/<b>");
                fake().display = (
                    arg(&a, "ver").expect("ver").parse().expect("a version"),
                    colorspace(arg(&a, "cs").expect("cs")),
                    hdr(arg(&a, "hdr").expect("hdr")),
                    WMTEDRValue {
                        maximum_edr_color_component_value: max.parse().expect("a value"),
                        maximum_potential_edr_color_component_value: potential
                            .parse()
                            .expect("a value"),
                    },
                );
            }
            "sync" => {
                let (frame_id, metadata) = p.synchronize();
                say(&metadata_line(frame_id, &metadata));
                pending.push_back((frame_id, metadata));
            }
            "syncwait" => {
                let got = thread::scope(|s| {
                    let queries = QUERIES.load(SeqCst);
                    let t = s.spawn(|| {
                        crate::fakes::log_object_calls(object_call);
                        crate::fakes::on_autorelease_pool(Some(fake_pool));
                        p.synchronize()
                    });
                    while QUERIES.load(SeqCst) == queries {
                        thread::yield_now();
                    }
                    for _ in 0..1000 {
                        if t.is_finished() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    let returned = if t.is_finished() {
                        "RETURNED"
                    } else {
                        "has not returned"
                    };
                    say(&format!(
                        "  -> the sync {returned} while the frames were still kept"
                    ));
                    for (frame_id, _) in core::mem::take(&mut pending) {
                        p.frame_done(frame_id);
                    }
                    t.join().expect("the sync")
                });
                say(&format!(
                    "  -> after the frames are done the sync returned, frame_id={}",
                    got.0
                ));
                pending.push_back(got);
            }
            "encode" => {
                fake().source = dims(arg(&a, "bb").expect("bb"));
                let fences = arg(&a, "fences").unwrap_or("none");
                let wait = |encoder| {
                    let PresentFenceEncoder::Render(encoder) = encoder else {
                        panic!("expected Render fence encoder in golden replay");
                    };
                    if fences == "wait" || fences == "both" {
                        fence(
                            encoder,
                            WMT_RENDER_COMMAND_WAIT_FOR_FENCE,
                            0xF1,
                            WMT_RENDER_STAGE_VERTEX,
                        );
                    }
                };
                let update = |encoder| {
                    let PresentFenceEncoder::Render(encoder) = encoder else {
                        panic!("expected Render fence encoder in golden replay");
                    };
                    if fences == "update" || fences == "both" {
                        fence(
                            encoder,
                            WMT_RENDER_COMMAND_UPDATE_FENCE,
                            0xF2,
                            WMT_RENDER_STAGE_FRAGMENT,
                        );
                    }
                };
                let none = DXMTPresentMetadata {
                    edr_scale: 1.0,
                    max_content_luminance: 10000.0,
                    max_display_luminance: 1000.0,
                };
                let metadata = pending.back().map_or(&none, |f| &f.1);
                // SAFETY: the fakes' objects.
                let drawable = unsafe { p.encode(CMDBUF, BACKBUFFER, metadata, wait, update) };
                let name = fake().name(drawable.as_ref().map_or(0, Obj::handle));
                say(&format!("  -> drawable={name}"));
            }
            "done" => {
                if let Some((frame_id, _)) = pending.pop_front() {
                    p.frame_done(frame_id);
                }
            }
            "done-last" => {
                if let Some((frame_id, _)) = pending.pop_back() {
                    p.frame_done(frame_id);
                }
            }
            _ => say("  unknown op"),
        }
    }
    if let Some(p) = &presenter {
        for (frame_id, _) in core::mem::take(&mut pending) {
            p.frame_done(frame_id);
        }
    }
    say("-- destroy presenter");
}

/// What the golden's encode callbacks encode: one fence record.
fn fence(encoder: u64, kind: u16, fence: u64, stages: u8) {
    let record = WmtcmdRenderFenceOp {
        r#type: kind,
        reserved: [0; 3],
        next: MemPtr::from_ptr(null::<u8>()),
        fence,
        stages,
    };
    // SAFETY: the fakes' encoder; a fence record, alive for the call.
    unsafe { MTLRenderCommandEncoder_encodeCommands(encoder, from_ref(&record).cast()) };
}

#[test]
fn prefetched_drawable_acquired_and_invalidated_on_layer_change() {
    let _serial = serial();
    reset();
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor: 1.0,
        sample_count: 1,
    };
    // SAFETY: the fakes' objects, alive for the test.
    let p = unsafe { Presenter::with_prefetch(&desc, true) };
    let _ = p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        1920.0,
        1080.0,
        1,
    );
    let (frame_1, metadata) = p.synchronize();
    assert_eq!(frame_1, 1);
    let d1 = encode(&p, &metadata);
    assert!(d1.is_some());
    let d1_handle = d1.as_ref().map_or(0, Obj::handle);
    p.frame_done(frame_1);

    // Wait briefly so the worker thread prefetches the next drawable before the resize.
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        let prefetched = p
            .prefetcher
            .as_ref()
            .and_then(|pf| pf.shared.state.lock().ok().map(|s| s.prefetched.is_some()))
            .unwrap_or(false);
        if prefetched {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let stale_handle = p
        .prefetcher
        .as_ref()
        .and_then(|pf| {
            pf.shared
                .state
                .lock()
                .ok()
                .and_then(|s| s.prefetched.as_ref().map(Obj::handle))
        })
        .unwrap_or(0);
    assert_ne!(stale_handle, 0);
    assert_ne!(stale_handle, d1_handle);

    // Changing layer properties invalidates the stale prefetched drawable so the next encode
    // acquires a fresh drawable instead of presenting into the pre-resize one.
    assert!(!p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        2560.0,
        1440.0,
        1,
    ));
    let (frame_2, metadata_2) = p.synchronize();
    let d2 = encode(&p, &metadata_2);
    let d2_handle = d2.as_ref().map_or(0, Obj::handle);
    assert_ne!(d2_handle, 0);
    assert_ne!(d2_handle, stale_handle);
    p.frame_done(frame_2);
    drop(d1);
    drop(d2);
    drop(p);
}

#[test]
fn golden_replays() {
    let _serial = serial();
    let ramps = [ramp(false), ramp(true)];
    let mut got = String::new();
    for line in GOLDEN_MATRIX.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        scenario(line, &ramps);
        got.push_str(&take());
    }
    let want: Vec<&str> = GOLDEN_CALLS.lines().collect();
    let got_lines: Vec<&str> = got.lines().collect();
    for (i, (g, w)) in got_lines.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "line {} of the golden", i + 1);
    }
    assert_eq!(got_lines.len(), want.len());
}

fn new_d3d9_presenter(width: u32, height: u32, hdr_enable: bool) -> Arc<Presenter> {
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor: 1.0,
        sample_count: 1,
    };
    // SAFETY: the fakes' objects, alive for the test.
    unsafe { Presenter::new_d3d9(&desc, width, height, hdr_enable) }
}

fn d3d9_args(gamma: Option<Arc<[u16; 1024]>>, peak_edr: f32) -> D3d9PresentArgs {
    D3d9PresentArgs {
        gamma,
        peak_edr,
        view: 0,
        presented_event: 0,
        presented_value: 0,
        paced: false,
    }
}

#[test]
fn d3d9_inline_gamma_never_stalls_or_rebuilds_pso() {
    let _serial = serial();
    reset();
    fake().source = (1280, 720);
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    let p = new_d3d9_presenter(1920, 1080, false);
    assert!(
        !take().contains("MTLDevice_newTexture"),
        "D3D9 presenter skips unused gamma_lut_texture"
    );

    let peak1 = p.prepare_d3d9_present(1920, 1080, true, || {});
    assert!((peak1 - 1.0).abs() < f32::EPSILON);
    let mut lut1 = [0_u16; 1024];
    lut1[0] = 111;
    let mut lut2 = [0_u16; 1024];
    lut2[0] = 222;
    let args1 = d3d9_args(Some(Arc::new(lut1)), peak1);
    let args2 = d3d9_args(Some(Arc::new(lut2)), peak1);

    // Encode two back-to-back frames with distinct ramps without calling frame_done.
    // SAFETY: the fakes' objects.
    let d1 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args1, |_| {}, |_| {}) };
    let log1 = take();
    assert_eq!(pipelines_built(&log1), 1, "{log1}");
    assert!(
        log1.contains("MTLLibrary_newFunction library \"fs_present_d3d9_sdr_gamma\""),
        "{log1}"
    );
    assert!(
        log1.contains("SetFragmentBytes length=2048 index=1 bytes=6f00"),
        "{log1}"
    );
    assert!(
        !log1
            .lines()
            .any(|line| line.contains("SetFragmentTexture") && line.contains("index=1")),
        "gamma_lut_texture must never be bound at texture(1): {log1}"
    );

    let _ = p.prepare_d3d9_present(1920, 1080, true, || {});
    // SAFETY: the fakes' objects.
    let d2 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args2, |_| {}, |_| {}) };
    let log2 = take();
    assert_eq!(
        pipelines_built(&log2),
        0,
        "changing inline gamma must not rebuild PSO: {log2}"
    );
    assert!(
        log2.contains("SetFragmentBytes length=2048 index=1 bytes=de00"),
        "{log2}"
    );
    assert!(!log2.contains("MetalLayer_setProps"), "{log2}");
    drop(d1);
    drop(d2);
}

#[test]
fn d3d9_two_step_edr_bootstrap_and_hdr_resize() {
    let _serial = serial();
    reset();
    fake().source = (1920, 1080);
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 1.0,
        maximum_potential_edr_color_component_value: 2.0,
    });
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_RGBA16_FLOAT);
    let p = new_d3d9_presenter(1920, 1080, true);
    take();

    // Step 1: potential > 1.0, current == 1.0 -> setProps(RGBA16Float) then setColorSpace(HDR_scRGB)
    // and encode HdrPassthrough (no buffer(0)).
    let peak1 = p.prepare_d3d9_present(1920, 1080, true, || {});
    assert!((peak1 - 1.0).abs() < f32::EPSILON);
    let prep1 = take();
    let set_props = prep1
        .find("MetalLayer_setProps layer")
        .expect("setProps on SDR->HDR");
    let set_cs = prep1
        .find("MetalLayer_setColorSpace layer HDR_scRGB")
        .expect("setColorSpace HDR_scRGB");
    assert!(set_props < set_cs, "{prep1}");
    assert!(prep1.contains("pixel_format=0x73"), "{prep1}");
    assert!(prep1.contains("framebuffer_only=1"), "{prep1}");

    let args1 = d3d9_args(None, peak1);
    // SAFETY: the fakes' objects.
    let d1 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args1, |_| {}, |_| {}) };
    let enc1 = take();
    assert!(
        enc1.contains("MTLLibrary_newFunction library \"fs_present_d3d9_hdr_passthrough\""),
        "{enc1}"
    );
    assert!(!enc1.contains("SetFragmentBytes"), "{enc1}");

    // Step 2: current == 2.0 -> no layer change, encode HdrBt2446Gamma with 16B buffer(0) + 2048B buffer(1).
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 2.0,
        maximum_potential_edr_color_component_value: 2.0,
    });
    let peak2 = p.prepare_d3d9_present(1920, 1080, true, || {});
    assert!((peak2 - 2.0).abs() < f32::EPSILON);
    let prep2 = take();
    assert!(!prep2.contains("MetalLayer_setProps"), "{prep2}");
    assert!(!prep2.contains("MetalLayer_setColorSpace"), "{prep2}");

    let args2 = d3d9_args(Some(Arc::new([0x1234_u16; 1024])), peak2);
    // SAFETY: the fakes' objects.
    let d2 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args2, |_| {}, |_| {}) };
    let enc2 = take();
    assert!(
        enc2.contains("MTLLibrary_newFunction library \"fs_present_d3d9_hdr_bt2446_gamma\""),
        "{enc2}"
    );
    assert!(
        enc2.contains("SetFragmentBytes length=16 index=0"),
        "{enc2}"
    );
    assert!(
        enc2.contains("SetFragmentBytes length=2048 index=1"),
        "{enc2}"
    );

    // Resize while in HDR preserves RGBA16Float (0x73).
    p.set_d3d9_drawable_size(2560, 1440);
    let resize_log = take();
    assert!(resize_log.contains("drawable=2560x1440"), "{resize_log}");
    assert!(resize_log.contains("pixel_format=0x73"), "{resize_log}");

    // Step 3: potential drops back to 1.0 -> setColorSpace(sRGB) then setProps(BGRA8Unorm) and Sdr.
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 1.0,
        maximum_potential_edr_color_component_value: 1.0,
    });
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    let peak3 = p.prepare_d3d9_present(2560, 1440, true, || {});
    assert!((peak3 - 1.0).abs() < f32::EPSILON);
    let prep3 = take();
    let set_cs = prep3
        .find("MetalLayer_setColorSpace layer sRGB")
        .expect("setColorSpace sRGB");
    let set_props = prep3
        .find("MetalLayer_setProps layer")
        .expect("setProps on HDR->SDR");
    assert!(set_cs < set_props, "{prep3}");
    assert!(prep3.contains("pixel_format=0x50"), "{prep3}");
    assert!(prep3.contains("framebuffer_only=0"), "{prep3}");

    let args3 = d3d9_args(None, peak3);
    // SAFETY: the fakes' objects.
    let d3 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args3, |_| {}, |_| {}) };
    let enc3 = take();
    assert!(
        enc3.contains("MTLLibrary_newFunction library \"fs_present_d3d9_sdr\""),
        "{enc3}"
    );
    drop(d1);
    drop(d2);
    drop(d3);
}

#[test]
fn d3d9_can_blit_disabled_by_gamma_or_hdr() {
    let _serial = serial();
    reset();
    fake().source = (1920, 1080);
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    let p = new_d3d9_presenter(1920, 1080, false);
    let _ = p.prepare_d3d9_present(1920, 1080, true, || {});
    take();

    // Matching BGRA8 without gamma takes the blit path (0 PSOs built, no fragment draw,
    // and zero render command encoders).
    let blit_args = d3d9_args(None, 1.0);
    // SAFETY: the fakes' objects.
    let d1 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &blit_args, |_| {}, |_| {}) };
    let blit_log = take();
    assert_eq!(pipelines_built(&blit_log), 0, "{blit_log}");
    assert!(!blit_log.contains("Draw primitive="), "{blit_log}");
    assert!(
        !blit_log.contains("MTLCommandBuffer_renderCommandEncoder"),
        "blit present must not create render command encoders: {blit_log}"
    );

    // Matching BGRA8 with gamma disables can_blit and draws via fs_present_d3d9_sdr_gamma.
    let gamma_args = d3d9_args(Some(Arc::new([0_u16; 1024])), 1.0);
    // SAFETY: the fakes' objects.
    let d2 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &gamma_args, |_| {}, |_| {}) };
    let gamma_log = take();
    assert_eq!(pipelines_built(&gamma_log), 1, "{gamma_log}");
    assert!(gamma_log.contains("Draw primitive="), "{gamma_log}");
    assert!(
        gamma_log.contains("fs_present_d3d9_sdr_gamma"),
        "{gamma_log}"
    );

    // Matching size on RGBA16Float disables can_blit even without gamma.
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_RGBA16_FLOAT);
    // SAFETY: the fakes' objects.
    let d3 = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &blit_args, |_| {}, |_| {}) };
    let hdr_log = take();
    assert_eq!(pipelines_built(&hdr_log), 1, "{hdr_log}");
    assert!(
        hdr_log.contains("fs_present_d3d9_hdr_passthrough"),
        "{hdr_log}"
    );
    drop(d1);
    drop(d2);
    drop(d3);
}

#[test]
fn d3d9_drawable_size_override_disables_blit_and_sets_viewport() {
    let _serial = serial();
    reset();
    fake().source = (1920, 1080);
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    fake().drawable_size = Some((1280, 720));
    let p = new_d3d9_presenter(1920, 1080, false);
    let _ = p.prepare_d3d9_present(1920, 1080, true, || {});
    take();

    let args = d3d9_args(None, 1.0);
    // SAFETY: the fakes' objects.
    let d = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args, |_| {}, |_| {}) };
    let log = take();
    assert_eq!(pipelines_built(&log), 1, "{log}");
    assert!(log.contains("Draw primitive="), "{log}");
    assert!(
        log.contains("SetViewports count=1 {origin=0,0 size=1280x720"),
        "{log}"
    );
    drop(d);
}

#[test]
fn d3d9_sdr_skips_edr_poll_and_redundant_layer_calls() {
    let _serial = serial();
    reset();
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 2.0,
        maximum_potential_edr_color_component_value: 2.0,
    });
    let p = new_d3d9_presenter(1920, 1080, false);
    take();

    let mut mode_changes = 0_u32;
    for _ in 0..40 {
        let peak = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
        assert!((peak - 1.0).abs() < f32::EPSILON);
    }
    let log = take();
    assert_eq!(mode_changes, 0);
    assert!(!log.contains("MetalLayer_getEDRValue"), "{log}");
    assert!(!log.contains("MetalLayer_setProps"), "{log}");
    assert!(!log.contains("MetalLayer_setColorSpace"), "{log}");
}

#[test]
fn d3d9_hdr_edr_polling_throttled_and_mode_change_callback() {
    let _serial = serial();
    reset();
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 1.0,
        maximum_potential_edr_color_component_value: 1.0,
    });
    let p = new_d3d9_presenter(1920, 1080, true);
    take();

    let mut mode_changes = 0_u32;
    // Frame 0 polls EDR; frames 1..=31 reuse cached SDR EDR; frame 32 polls again.
    let _ = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
    assert_eq!(take().matches("MetalLayer_getEDRValue").count(), 1);
    for _ in 1..32 {
        let _ = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
    }
    assert_eq!(take().matches("MetalLayer_getEDRValue").count(), 0);
    let _ = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
    assert_eq!(take().matches("MetalLayer_getEDRValue").count(), 1);
    assert_eq!(mode_changes, 0);

    // Calling set_d3d9_drawable_size resets the countdown even when the size is unchanged.
    p.set_d3d9_drawable_size(1920, 1080);
    take();
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 1.0,
        maximum_potential_edr_color_component_value: 2.0,
    });
    let peak = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
    assert!((peak - 1.0).abs() < f32::EPSILON);
    assert_eq!(mode_changes, 1);
    let sdr_to_hdr = take();
    assert_eq!(sdr_to_hdr.matches("MetalLayer_getEDRValue").count(), 1);
    assert!(sdr_to_hdr.contains("framebuffer_only=1"), "{sdr_to_hdr}");

    // Very next frame after Sdr->Hdr immediately re-polls cur without invoking on_mode_change.
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 2.0,
        maximum_potential_edr_color_component_value: 2.0,
    });
    let peak2 = p.prepare_d3d9_present(1920, 1080, true, || mode_changes += 1);
    assert!((peak2 - 2.0).abs() < f32::EPSILON);
    assert_eq!(mode_changes, 1);
    let next_log = take();
    assert_eq!(next_log.matches("MetalLayer_getEDRValue").count(), 1);
    assert!(!next_log.contains("MetalLayer_setProps"), "{next_log}");

    // Changing only display_sync does not invoke on_mode_change.
    let _ = p.prepare_d3d9_present(1920, 1080, false, || mode_changes += 1);
    assert_eq!(mode_changes, 1);
    let sync_log = take();
    assert!(sync_log.contains("display_sync=0"), "{sync_log}");

    // Resizing resets countdown so Hdr->Sdr transition picks up immediately and sets framebuffer_only=0.
    p.set_d3d9_drawable_size(1280, 720);
    take();
    fake().edr_override = Some(WMTEDRValue {
        maximum_edr_color_component_value: 1.0,
        maximum_potential_edr_color_component_value: 1.0,
    });
    let peak3 = p.prepare_d3d9_present(1280, 720, false, || mode_changes += 1);
    assert!((peak3 - 1.0).abs() < f32::EPSILON);
    assert_eq!(mode_changes, 2);
    let hdr_to_sdr = take();
    assert!(hdr_to_sdr.contains("framebuffer_only=0"), "{hdr_to_sdr}");
}

#[test]
fn d3d9_encode_returns_none_when_backbuffer_is_zero() {
    let _serial = serial();
    reset();
    let p = new_d3d9_presenter(1920, 1080, false);
    take();
    let args = d3d9_args(None, 1.0);
    // SAFETY: the fakes' objects; backbuffer 0 exercises the early-return guard.
    let d = unsafe { p.encode_d3d9(CMDBUF, 0, &args, |_| {}, |_| {}) };
    assert!(d.is_none());
    let log = take();
    assert!(
        !log.contains("MTLCommandBuffer_renderCommandEncoder"),
        "{log}"
    );
}

#[test]
fn blit_present_emits_zero_render_encoders_and_passes_blit_fence_encoder() {
    let _serial = serial();
    reset();
    fake().layer = layer_props(1920.0, 1080.0, 1.0);
    fake().source = (1920, 1080);
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    let p = new_presenter(1.0, 1);
    let _ = p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        1920.0,
        1080.0,
        1,
    );
    let (frame_id, metadata) = p.synchronize();
    take();

    let events = std::cell::RefCell::new(Vec::new());
    // SAFETY: the fakes' objects.
    let drawable = unsafe {
        p.encode(
            CMDBUF,
            BACKBUFFER,
            &metadata,
            |enc| match enc {
                PresentFenceEncoder::Blit(h) => events.borrow_mut().push(("wait_blit", h)),
                PresentFenceEncoder::Render(h) => events.borrow_mut().push(("wait_render", h)),
            },
            |enc| match enc {
                PresentFenceEncoder::Blit(h) => events.borrow_mut().push(("update_blit", h)),
                PresentFenceEncoder::Render(h) => events.borrow_mut().push(("update_render", h)),
            },
        )
    };
    assert!(drawable.is_some());
    let log = take();
    assert!(
        !log.contains("MTLCommandBuffer_renderCommandEncoder"),
        "blit present must emit zero MTLCommandBuffer_renderCommandEncoder calls:\n{log}"
    );
    let events = events.into_inner();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "wait_blit");
    assert_eq!(events[1].0, "update_blit");
    assert_ne!(events[0].1, 0);
    assert_eq!(events[0].1, events[1].1);

    p.frame_done(frame_id);
    drop(drawable);
}

#[test]
fn d3d9_managed_layer_skips_layer_mutations_and_disables_blit() {
    let _serial = serial();
    reset();
    fake().source = (1920, 1080);
    fake().drawable_pixel_format = Some(WMT_PIXEL_FORMAT_BGRA8_UNORM);
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor: 1.0,
        sample_count: 1,
    };
    // SAFETY: the fakes' objects, alive for the test.
    let p = unsafe { Presenter::new_d3d9_managed(&desc, 1920, 1080, true) };
    let init_log = take();
    assert!(!init_log.contains("MetalLayer_setProps"), "{init_log}");
    assert!(!init_log.contains("MetalLayer_setColorSpace"), "{init_log}");
    assert!(!init_log.contains("MetalLayer_getEDRValue"), "{init_log}");

    p.sync_d3d9_managed(1920, 1080, true, true);
    let sync_log = take();
    assert!(!sync_log.contains("MetalLayer_setProps"), "{sync_log}");
    assert!(!sync_log.contains("MetalLayer_setColorSpace"), "{sync_log}");

    let args = d3d9_args(None, 1.0);
    // SAFETY: the fakes' objects.
    let d = unsafe { p.encode_d3d9(CMDBUF, BACKBUFFER, &args, |_| {}, |_| {}) };
    let enc_log = take();
    assert_eq!(pipelines_built(&enc_log), 1, "{enc_log}");
    assert!(enc_log.contains("Draw primitive="), "{enc_log}");
    drop(d);
}

const COMMAND_METAL: &str = include_str!("../../dxmt_command.metal");

/// Literal of a `constant float <name> = <literal>;` line in `dxmt_command.metal`.
fn msl_float_constant(name: &str) -> f64 {
    let prefix = format!("constant float {name} = ");
    let rest = COMMAND_METAL
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("dxmt_command.metal must declare {name}"));
    let literal = rest
        .split_once(';')
        .map_or(rest, |(literal, _)| literal)
        .trim();
    literal
        .trim_end_matches('f')
        .parse()
        .unwrap_or_else(|_| panic!("{name} must be a float literal, found {literal}"))
}

/// BT.2446 SDR constants match their formula at `L_SDR = 100`.
#[test]
fn d3d9_bt2446_sdr_constants_match_the_formula() {
    let sdr_nits = 100.0_f64;
    let p_sdr = msl_float_constant("P_SDR");
    let log_p_sdr = msl_float_constant("LOG_P_SDR");
    let expected = 32.0_f64.mul_add((sdr_nits / 10000.0).powf(1.0 / 2.4), 1.0);
    assert!(
        (p_sdr - expected).abs() < 1e-6,
        "P_SDR is {p_sdr}, the formula gives {expected} at L_SDR = {sdr_nits}"
    );
    assert!(
        (log_p_sdr - expected.ln()).abs() < 1e-6,
        "LOG_P_SDR is {log_p_sdr}, ln(P_SDR) is {}",
        expected.ln()
    );
}

/// Uniforms put white at the headroom: `l_hdr_nits` is headroom * 203, from 203 to 10000.
///
/// The MSL divides by its own `REFERENCE_WHITE_NITS`, which has to be the 203 the CPU multiplies
/// by. A headroom under 1 or NaN is taken as 1, and PQ's 10000 nits stop a headroom above 49, an
/// infinite one included.
#[test]
fn d3d9_hdr_uniforms_put_white_at_the_headroom() {
    let white = msl_float_constant("REFERENCE_WHITE_NITS");
    assert!(
        (white - f64::from(REFERENCE_WHITE_NITS)).abs() < 1e-9 && (white - 203.0).abs() < 1e-9,
        "the MSL's REFERENCE_WHITE_NITS is {white}, the CPU's {REFERENCE_WHITE_NITS}, BT.2408's 203"
    );
    for (headroom, l_hdr) in [
        (1.0, 203.0_f64),
        (1000.0 / 203.0, 1000.0),
        (15.0, 3045.0),
        (0.5, 203.0),
        (f32::NAN, 203.0),
        (60.0, 10000.0),
        (f32::INFINITY, 10000.0),
    ] {
        let uniforms = d3d9_hdr_uniforms(headroom);
        let p = 32.0_f64.mul_add((l_hdr / 10000.0).powf(1.0 / 2.4), 1.0);
        for (name, read, wanted) in [
            ("l_hdr_nits", f64::from(uniforms.l_hdr_nits), l_hdr),
            ("p_hdr", f64::from(uniforms.p_hdr), p),
            ("log2_p_hdr", f64::from(uniforms.log2_p_hdr), p.log2()),
            (
                "inv_p_minus_one",
                f64::from(uniforms.inv_p_minus_one),
                1.0 / (p - 1.0),
            ),
        ] {
            assert!(
                (read - wanted).abs() <= wanted.abs() * 1e-5,
                "{name} at a headroom of {headroom} is {read}, the formula gives {wanted}"
            );
        }
    }
}

/// Columns of a `constant float3x3 <name> = float3x3(...)` block in `dxmt_command.metal`.
fn msl_matrix(name: &str) -> [[f64; 3]; 3] {
    let start = format!("constant float3x3 {name} = float3x3(");
    let body = COMMAND_METAL
        .split_once(start.as_str())
        .and_then(|(_, rest)| rest.split_once(");"))
        .map_or_else(
            || panic!("dxmt_command.metal must declare {name}"),
            |(body, _)| body,
        );
    let numbers: Vec<f64> = body
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .flat_map(|code| code.split(['(', ')', ',']))
        .map(str::trim)
        .filter(|token| !token.is_empty() && *token != "float3")
        .map(|token| {
            token
                .trim_end_matches('f')
                .parse()
                .unwrap_or_else(|_| panic!("{name} holds {token}, not a float literal"))
        })
        .collect();
    assert_eq!(numbers.len(), 9, "{name} must hold nine literals");
    core::array::from_fn(|column| core::array::from_fn(|row| numbers[column * 3 + row]))
}

/// Present's colour matrices and their inverses round-trip to the identity within `1e-6`.
#[test]
fn d3d9_bt2446_matrix_inverses_round_trip() {
    for (forward, inverse) in [
        ("M_BT709_TO_LMS", "M_LMS_TO_BT709"),
        ("M_LMS_PQ_TO_ICTCP", "M_ICTCP_TO_LMS_PQ"),
    ] {
        let (a, b) = (msl_matrix(forward), msl_matrix(inverse));
        for (left, right, order) in [
            (a, b, "forward after inverse"),
            (b, a, "inverse after forward"),
        ] {
            // Column-major: column `column` of `left * right` is `left` applied
            // to column `column` of `right`.
            for (column, right_column) in right.iter().enumerate() {
                let product: [f64; 3] = core::array::from_fn(|row| {
                    left.iter()
                        .zip(right_column)
                        .map(|(left_column, weight)| left_column[row] * weight)
                        .sum()
                });
                for (row, value) in product.into_iter().enumerate() {
                    let identity = if row == column { 1.0 } else { 0.0 };
                    assert!(
                        (value - identity).abs() < 1e-6,
                        "{forward} and {inverse}, {order}: ({row}, {column}) is {value}"
                    );
                }
            }
        }
    }
}

#[test]
fn fast_blit_allows_sdr_zero_hdr_metadata_and_unscaled_scrgb() {
    let _serial = serial();
    let p = presenter();
    p.frame_done(1);

    // 1. Display version > 0 with SDR colorspace and all-zero `NO_HDR_METADATA` keeps fast_blit.
    fake().display = (
        1,
        WMT_COLOR_SPACE_SRGB,
        NO_HDR_METADATA,
        WMTEDRValue {
            maximum_edr_color_component_value: 1.0,
            maximum_potential_edr_color_component_value: 1.0,
        },
    );
    let (frame, _meta) = p.synchronize();
    assert!(
        p.state().fast_blit,
        "SDR with zeroed HDR metadata must keep fast_blit enabled"
    );
    p.frame_done(frame);

    // 2. scRGB with `edr_scale == 1.0` (`(cur/pot) * 0.8 == 1.0`) enables fast_blit.
    fake().display = (
        2,
        WMT_COLOR_SPACE_HDR_SC_RGB,
        NO_HDR_METADATA,
        WMTEDRValue {
            maximum_edr_color_component_value: 5.0,
            maximum_potential_edr_color_component_value: 4.0,
        },
    );
    let (frame2, meta2) = p.synchronize();
    assert!(
        (meta2.edr_scale - 1.0).abs() < 1e-5,
        "edr_scale={}",
        meta2.edr_scale
    );
    assert!(
        p.state().fast_blit,
        "unscaled scRGB (edr_scale == 1.0) must enable fast_blit"
    );
    p.frame_done(frame2);

    // 3. HDR_PQ must NOT enable fast_blit even if edr_scale == 1.0.
    fake().display = (
        3,
        WMT_COLOR_SPACE_HDR_PQ,
        NO_HDR_METADATA,
        WMTEDRValue {
            maximum_edr_color_component_value: 1.0,
            maximum_potential_edr_color_component_value: 1.0,
        },
    );
    let (frame3, _meta3) = p.synchronize();
    assert!(!p.state().fast_blit, "HDR_PQ must not enable fast_blit");
    p.frame_done(frame3);
}

#[test]
fn warm_prebuilds_pipelines_and_prefetches_without_advancing_frame_id() {
    let _serial = serial();
    reset();
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor: 1.0,
        sample_count: 1,
    };
    // SAFETY: the fakes' objects, alive for the test.
    let p = unsafe { Presenter::with_prefetch(&desc, true) };
    assert!(p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        320.0,
        240.0,
        1,
    ));
    let _ = take();

    p.warm();
    assert_eq!(p.state().frame_requested, 0);
    let warm_log = take();
    assert_eq!(pipelines_built(&warm_log), 2, "{warm_log}");
    assert!(
        warm_log.contains("MetalLayer_setProps layer") && warm_log.contains("drawable=320x240"),
        "{warm_log}"
    );
    assert!(
        warm_log.contains("MetalLayer_setColorSpace layer sRGB"),
        "{warm_log}"
    );

    let _ = take();
    let (frame_id, _) = p.synchronize();
    assert_eq!(frame_id, 1);
    let sync_log = take();
    assert_eq!(pipelines_built(&sync_log), 0, "{sync_log}");

    let drawable = p.acquire_drawable();
    assert!(drawable.is_some());
    p.frame_done(frame_id);
    drop(drawable);
    drop(p);
}

#[test]
fn warm_without_prefetch_prebuilds_pipelines_without_hoarding_drawable() {
    let _serial = serial();
    reset();
    let desc = PresenterDesc {
        device: DEVICE,
        layer: LAYER,
        library: LIBRARY,
        scale_factor: 1.0,
        sample_count: 1,
    };
    // SAFETY: the fakes' objects, alive for the test.
    let p = unsafe { Presenter::with_prefetch(&desc, false) };
    assert!(p.prefetcher.is_none());
    assert!(p.change_layer_properties(
        WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_COLOR_SPACE_SRGB,
        320.0,
        240.0,
        1,
    ));
    let _ = take();

    p.warm();
    assert_eq!(p.state().frame_requested, 0);
    let warm_log = take();
    assert_eq!(pipelines_built(&warm_log), 2, "{warm_log}");
    assert!(
        warm_log.contains("MetalLayer_setProps layer") && warm_log.contains("drawable=320x240"),
        "{warm_log}"
    );
    assert!(
        warm_log.contains("MetalLayer_setColorSpace layer sRGB"),
        "{warm_log}"
    );
    assert!(
        !warm_log.contains("MetalLayer_nextDrawable"),
        "warm without prefetch must not hoard a drawable:\n{warm_log}"
    );

    let _ = take();
    let (frame_id, _) = p.synchronize();
    assert_eq!(frame_id, 1);
    let sync_log = take();
    assert_eq!(pipelines_built(&sync_log), 0, "{sync_log}");
    assert!(
        !sync_log.contains("MetalLayer_nextDrawable"),
        "synchronize without prefetch must not acquire a drawable:\n{sync_log}"
    );
    p.frame_done(frame_id);
}
