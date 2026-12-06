use std::{
    cell::{Cell, RefCell},
    fmt::Write as _,
    rc::Rc,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use rustc_hash::FxHashMap;
use winemetal_sys::{
    Obj,
    wire::{
        WMT_PIXEL_FORMAT_BGRA8_UNORM, WMT_PIXEL_FORMAT_DEPTH32_FLOAT,
        WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8, WMT_PIXEL_FORMAT_RGBA8_UNORM,
        WMTFXFrameInterpolatorInfo, WMTFXFrameInterpolatorProps, WMTFXTemporalScalerInfo,
        WMTTextureInfo,
    },
};

use super::{
    Backend, CameraParams, EnqueueArgs, FrameGen, FrameGenUi, InterpolateArgs, Order, PresentArgs,
    PresentMetadata, TemporalScaler, WmtFxTemporalScalerProps, record_frame_gen_ui, record_upscale,
    set_camera_params,
};

const DEVICE_HANDLE: u64 = 0x1000;
const CMDBUF_HANDLE: u64 = 0x1001;
const FRAME_HANDLE: u64 = 0x1002;
const DEPTH_HANDLE: u64 = 0x1003;
const MOTION_HANDLE: u64 = 0x1004;
const SCALER_HANDLE: u64 = 0x1005;
const FENCE_HANDLE: u64 = 0x1006;

static SLOT_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static STDERR_LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn capture_stderr(line: &str) {
    STDERR_LINES.with(|lines| lines.borrow_mut().push(line.to_owned()));
}

fn take_stderr() -> Vec<String> {
    STDERR_LINES.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

fn slot_lock() -> MutexGuard<'static, ()> {
    SLOT_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[unsafe(no_mangle)]
pub extern "C" fn MTLDevice_newTemporalScaler(
    _device: u64,
    _info: *const WMTFXTemporalScalerInfo,
) -> u64 {
    SCALER_HANDLE
}

#[unsafe(no_mangle)]
pub extern "C" fn MTLDevice_newFence(_device: u64) -> u64 {
    FENCE_HANDLE
}

fn obj(handle: u64) -> Obj {
    // SAFETY: `handle` is non-zero and `presenter::tests` provides no-op retain/release fakes.
    unsafe { Obj::adopt(handle) }.expect("non-zero handle")
}

fn scaler_1280_to_1920() -> TemporalScaler {
    let info = WMTFXTemporalScalerInfo {
        color_format: WMT_PIXEL_FORMAT_BGRA8_UNORM,
        output_format: WMT_PIXEL_FORMAT_BGRA8_UNORM,
        depth_format: 252,
        motion_format: 65,
        input_width: 1280,
        input_height: 720,
        output_width: 1920,
        output_height: 1080,
        input_content_min_scale: 1.0,
        input_content_max_scale: 1.0,
        auto_exposure: 0,
        input_content_properties_enabled: 0,
        requires_synchronous_initialization: 0,
        reactive_mask_enabled: 0,
        reactive_mask_format: 0,
        output_resolution_motion_vectors: 0,
        jittered_motion_vectors: 0,
    };
    // SAFETY: `MTLDevice_newTemporalScaler` and `MTLDevice_newFence` are faked above.
    unsafe { TemporalScaler::new(DEVICE_HANDLE, info) }
}

const fn default_props() -> WmtFxTemporalScalerProps {
    WmtFxTemporalScalerProps {
        input_content_width: 1280,
        input_content_height: 720,
        reset: 0,
        depth_reversed: 1,
        motion_vector_scale_x: -1280.0,
        motion_vector_scale_y: -720.0,
        jitter_offset_x: 0.25,
        jitter_offset_y: -0.375,
        pre_exposure: 1.0,
        color_content_offset_x: 0,
        color_content_offset_y: 0,
        depth_content_offset_x: 0,
        depth_content_offset_y: 0,
        motion_content_offset_x: 0,
        motion_content_offset_y: 0,
        reactive_mask_content_offset_x: 0,
        reactive_mask_content_offset_y: 0,
        output_offset_x: 0,
        output_offset_y: 0,
    }
}

const fn default_metadata() -> PresentMetadata {
    PresentMetadata {
        edr_scale: 1.0,
        max_content_luminance: 80.0,
        max_display_luminance: 80.0,
    }
}

struct RecordingBackend {
    next_handle: u64,
    names: FxHashMap<u64, String>,
    log: RcLog,
    generated_frames: Vec<(u64, bool)>,
    interp_infos: Vec<WMTFXFrameInterpolatorInfo>,
    encoded_ui_textures: Vec<u64>,
    encoded_depth_textures: Vec<u64>,
    encoded_props: Vec<WMTFXFrameInterpolatorProps>,
    reject_ui_format: u32,
    reject_depth_format: u32,
    depth_format: u32,
    depth_scratch_allocs: usize,
    depth_copies: usize,
    fail_depth_scratch: bool,
}

struct RcLog(Rc<RefCell<String>>);

impl RcLog {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(String::new())))
    }

    fn share(&self) -> Self {
        Self(Rc::clone(&self.0))
    }

    fn line(&self, s: &str) {
        let mut buf = self.0.borrow_mut();
        buf.push_str(s);
        buf.push('\n');
    }

    fn text(&self) -> String {
        self.0.borrow().clone()
    }
}

impl RecordingBackend {
    fn new(log: RcLog) -> Self {
        let mut names = FxHashMap::default();
        names.insert(CMDBUF_HANDLE, "cmdbuf".to_owned());
        names.insert(FRAME_HANDLE, "frame".to_owned());
        names.insert(DEPTH_HANDLE, "depth".to_owned());
        names.insert(MOTION_HANDLE, "motion".to_owned());
        Self {
            next_handle: 0x2000,
            names,
            log,
            generated_frames: Vec::new(),
            interp_infos: Vec::new(),
            encoded_ui_textures: Vec::new(),
            encoded_depth_textures: Vec::new(),
            encoded_props: Vec::new(),
            reject_ui_format: 0,
            reject_depth_format: 0,
            depth_format: WMT_PIXEL_FORMAT_DEPTH32_FLOAT,
            depth_scratch_allocs: 0,
            depth_copies: 0,
            fail_depth_scratch: false,
        }
    }

    fn alloc(&mut self, name: impl Into<String>) -> Obj {
        let h = self.next_handle;
        self.next_handle += 1;
        self.names.insert(h, name.into());
        obj(h)
    }

    fn name(&self, o: &Obj) -> &str {
        self.names
            .get(&o.handle())
            .map_or("unknown", String::as_str)
    }
}

impl Backend for RecordingBackend {
    fn texture_size_format(&mut self, tex: &Obj) -> (u64, u64, u32) {
        match tex.handle() {
            DEPTH_HANDLE => (1280, 720, self.depth_format),
            MOTION_HANDLE => (1280, 720, 65),
            _ => (1920, 1080, WMT_PIXEL_FORMAT_BGRA8_UNORM),
        }
    }

    fn new_texture(
        &mut self,
        _device: u64,
        _info: &mut WMTTextureInfo,
        generated: bool,
        slot: usize,
    ) -> Obj {
        let kind = if generated { "generated" } else { "real" };
        self.alloc(format!("fg.{kind}[{slot}]"))
    }

    fn new_command_queue(&mut self, _device: u64, _max_count: u64) -> Obj {
        self.alloc("fg.queue")
    }

    fn new_event(&mut self, _device: u64, is_written: bool) -> Obj {
        self.alloc(if is_written { "fg.written" } else { "fg.read" })
    }

    fn new_fence(&mut self, _device: u64) -> Obj {
        self.alloc("fg.fence")
    }

    fn new_frame_interpolator(
        &mut self,
        _device: u64,
        info: &WMTFXFrameInterpolatorInfo,
    ) -> Option<Obj> {
        self.interp_infos.push(*info);
        if self.reject_ui_format != 0 && info.ui_format == self.reject_ui_format {
            return None;
        }
        if self.reject_depth_format != 0 && info.depth_format == self.reject_depth_format {
            return None;
        }
        Some(self.alloc("fg.interpolator"))
    }

    fn spawn_pacer(&mut self, fg: &mut FrameGen) {
        fg.mark_pacer_started();
    }

    fn wait_for_pacer(&mut self, _fg: &FrameGen, n: u64) -> f64 {
        self.log.line(&format!("pacing.wait(committed + 2 > {n})"));
        0.0
    }

    fn blit_encoder(&mut self, cmdbuf: &Obj, is_begin: bool) -> Obj {
        let label = if is_begin { "begin" } else { "end" };
        let cmdbuf_name = self.name(cmdbuf).to_owned();
        self.log
            .line(&format!("{label} = {cmdbuf_name}.blitCommandEncoder()"));
        self.alloc(label)
    }

    fn blit_wait_fence(&mut self, enc: &Obj, fence: &Obj) {
        self.log.line(&format!(
            "{}.waitForFence({})",
            self.name(enc),
            self.name(fence)
        ));
    }

    fn blit_update_fence(&mut self, enc: &Obj, fence: &Obj) {
        self.log.line(&format!(
            "{}.updateFence({})",
            self.name(enc),
            self.name(fence)
        ));
    }

    fn blit_copy_texture(&mut self, enc: &Obj, src: &Obj, dst: &Obj) {
        self.log.line(&format!(
            "{}.encodeCommands(copy_texture(src={}, dst={}))",
            self.name(enc),
            self.name(src),
            self.name(dst)
        ));
    }

    fn end_encoding(&mut self, enc: &Obj) {
        self.log.line(&format!("{}.endEncoding()", self.name(enc)));
    }

    fn wait_event(&mut self, cmdbuf: &Obj, event: &Obj, value: u64) {
        self.log.line(&format!(
            "{}.encodeWaitForEvent({}, {value})",
            self.name(cmdbuf),
            self.name(event)
        ));
    }

    fn signal_event(&mut self, cmdbuf: &Obj, event: &Obj, value: u64) {
        self.log.line(&format!(
            "{}.encodeSignalEvent({}, {value})",
            self.name(cmdbuf),
            self.name(event)
        ));
    }

    fn encode_interpolate(&mut self, args: &InterpolateArgs<'_>) {
        let p = args.props;
        self.encoded_ui_textures
            .push(args.ui_texture.map_or(0, Obj::handle));
        self.encoded_depth_textures.push(args.depth.handle());
        self.encoded_props.push(*p);
        self.log.line(&format!(
            "{}.encodeFrameInterpolate(interpolator={}, color={}, prev={}, depth={}, motion={}, \
             output={}, fence={}, props={{motion_vector_scale_x={:.3}, \
             motion_vector_scale_y={:.3}, delta_time={:.3}, near_plane={:.3}, far_plane={:.3}, \
             field_of_view={:.3}, aspect_ratio={:.3}, jitter_offset_x={:.3}, \
             jitter_offset_y={:.3}, depth_reversed={}}})",
            self.name(args.cmdbuf),
            self.name(args.interpolator),
            self.name(args.color),
            self.name(args.prev),
            self.name(args.depth),
            self.name(args.motion),
            self.name(args.output),
            self.name(args.fence),
            p.motion_vector_scale_x,
            p.motion_vector_scale_y,
            p.delta_time,
            p.near_plane,
            p.far_plane,
            p.field_of_view,
            p.aspect_ratio,
            p.jitter_offset_x,
            p.jitter_offset_y,
            p.depth_reversed,
        ));
    }

    fn enqueue(&mut self, _fg: &FrameGen, args: &EnqueueArgs<'_>) {
        let generated = args.gen_tex.is_some();
        self.generated_frames.push((args.n, generated));
        self.log.line(&format!(
            "pending.push(index={}, generated={generated})",
            args.n
        ));
    }

    fn new_depth_scratch(&mut self, _device: u64, width: u32, height: u32) -> Option<(Obj, Obj)> {
        self.depth_scratch_allocs += 1;
        if self.fail_depth_scratch {
            return None;
        }
        let tex = self.alloc(format!("fg.depth_scratch[{width}x{height}]"));
        let buf = self.alloc(format!("fg.depth_staging[{width}x{height}]"));
        Some((tex, buf))
    }

    fn copy_depth_to_d32f(
        &mut self,
        blit: &Obj,
        src: &Obj,
        src_fmt: u32,
        staging: &Obj,
        dst: &Obj,
        src_x: u32,
        src_y: u32,
        w: u32,
        h: u32,
    ) {
        self.depth_copies += 1;
        self.log.line(&format!(
            "{}.copy_depth_to_d32f(src={}, fmt={src_fmt}, staging={}, dst={}, origin=({src_x},{src_y}), size={w}x{h})",
            self.name(blit),
            self.name(src),
            self.name(staging),
            self.name(dst),
        ));
    }
}

struct RecordingOrder {
    log: RcLog,
    waited: Cell<bool>,
    updated: Cell<bool>,
}

impl RecordingOrder {
    fn new(log: RcLog) -> Self {
        Self {
            log,
            waited: Cell::new(false),
            updated: Cell::new(false),
        }
    }
}

impl Order for RecordingOrder {
    fn wait(&mut self, _begin: &Obj) {
        self.waited.set(true);
        self.log
            .line("order.wait(begin): Order(nullptr, true) -> done=fences[done]");
        self.log.line("begin.waitForFence(fences[wait_0])");
        self.log.line("begin.waitForFence(fences[wait_1])");
        self.log
            .line("begin.encodeCommands(fillbuffer(buffer=scratch, length=4))");
    }

    fn update(&mut self, _end: &Obj) {
        self.updated.set(true);
        self.log
            .line("order.update(end): end.updateFence(fences[done])");
    }
}

#[test]
fn adapt_replays_cpp_trace() {
    let _ = take_stderr();
    let trace = include_str!("golden/adapt.trace");
    let expected = include_str!("golden/adapt.txt");

    let mut fg = FrameGen::new();
    let t0 = Instant::now();
    let mut out = String::new();

    for raw in trace.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let now_ms: u64 = parts.next().expect("now_ms").parse().expect("u64");
        let interval: f64 = parts.next().expect("interval").parse().expect("f64");
        let refresh: f64 = parts.next().expect("refresh").parse().expect("f64");
        let pair_in: f64 = parts.next().expect("pair").parse().expect("f64");
        let wait_in: f64 = parts.next().expect("wait").parse().expect("f64");
        fg.set_pair(pair_in);
        fg.set_wait(wait_in);
        let now = t0 + Duration::from_millis(now_ms);
        let on = fg.adapt_frame_gen(interval, refresh, now);
        for err in take_stderr() {
            out.push_str(&err);
            out.push('\n');
        }
        let learned_at_ms = fg
            .learned_at()
            .map_or(0, |t| t.duration_since(t0).as_millis());
        let holding_since_ms = fg
            .holding_since()
            .map_or(0, |t| t.duration_since(t0).as_millis());
        let _ = writeln!(
            out,
            "t={now_ms} decision={} wait={:.6} learned_cap={:.6} learned_at={learned_at_ms} \
             holding_since={holding_since_ms}",
            i32::from(on),
            fg.wait(),
            fg.learned_cap(),
        );
    }

    assert_eq!(out, expected);
}

#[test]
fn present_orders_as_cpp() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let expected = include_str!("golden/present.txt");

    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);

    let mut now = Instant::now();

    // Frame n=0: first present at 1920x1080 creates the ring; has_prev is false so generate=false.
    record_upscale(&scaler, &depth, &motion, &props);
    log.line("=== frame n=0 generate=false (1920x1080) ===");
    let mut order0 = RecordingOrder::new(log.share());
    let ok0 = fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    );
    assert!(ok0);

    // Advance through frames 1 and 2 quietly so the next frame is n=3 (slot 0, prev 2) with
    // smoothed interval = 0.020 s.
    let quiet = RcLog::new();
    let mut quiet_order = RecordingOrder::new(quiet);
    for _ in 1..=2 {
        now += Duration::from_millis(20);
        backend.log = RcLog::new();
        let ok = fg.present_with(
            &mut backend,
            &PresentArgs {
                now,
                cmdbuf: &cmdbuf,
                presenter: None,
                device: DEVICE_HANDLE,
                frame: &frame,
                metadata: &metadata,
                refresh: 120.0,
            },
            &mut quiet_order,
        );
        assert!(ok);
        fg.set_committed(fg.enqueued());
    }

    // Frame n=3: fresh upscale recorded, has_prev=true, interval=0.020 -> generate=true.
    backend.log = log.share();
    now += Duration::from_millis(20);
    record_upscale(&scaler, &depth, &motion, &props);
    log.line(
        "=== frame n=3 generate=true (1920x1080, interval=0.020, \
         mv_scale=(-1280.0,-720.0), jitter=(0.25,-0.375), depth_reversed=1) ===",
    );
    let mut order3 = RecordingOrder::new(log.share());
    let ok3 = fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order3,
    );
    assert!(ok3);

    assert_eq!(log.text(), expected);
}

#[test]
fn pacing_waits_read_before_rewrite() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log);
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frames 0, 1, 2 fill the three ring slots without waiting on fg.read.
    for i in 0..3 {
        backend.log = RcLog::new();
        record_upscale(&scaler, &depth, &motion, &props);
        now += Duration::from_millis(20);
        let mut order = RecordingOrder::new(backend.log.share());
        assert!(fg.present_with(
            &mut backend,
            &PresentArgs {
                now,
                cmdbuf: &cmdbuf,
                presenter: None,
                device: DEVICE_HANDLE,
                frame: &frame,
                metadata: &metadata,
                refresh: 120.0,
            },
            &mut order,
        ));
        assert!(
            !backend.log.text().contains("encodeWaitForEvent(fg.read"),
            "frame {i} should not wait on fg.read before the ring wraps"
        );
        fg.set_committed(fg.enqueued());
    }

    // Frame 3 wraps to slot 0 and must encode waitForEvent(fg.read, 1) before interpolation and
    // copy_texture overwrite slot 0.
    let frame3_log = RcLog::new();
    backend.log = frame3_log.share();
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order3 = RecordingOrder::new(frame3_log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order3,
    ));

    let text = frame3_log.text();
    let wait_pos = text
        .find("cmdbuf.encodeWaitForEvent(fg.read, 1)")
        .expect("frame 3 must wait on fg.read=1");
    let interp_pos = text
        .find("cmdbuf.encodeFrameInterpolate")
        .expect("frame 3 must encode interpolation");
    let copy_pos = text
        .find("end.encodeCommands(copy_texture(src=frame, dst=fg.real[0]))")
        .expect("frame 3 must copy into fg.real[0]");
    assert!(wait_pos < interp_pos);
    assert!(interp_pos < copy_pos);
}

#[test]
fn slot_fresh_once_per_upscale() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frame 0 initializes the ring and sets has_prev = true.
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order,
    ));
    fg.set_committed(fg.enqueued());

    // Record one upscale, then present twice: the first consumes fresh and generates; the second
    // sees fresh == false and does not generate.
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order,
    ));
    fg.set_committed(fg.enqueued());

    now += Duration::from_millis(20);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order,
    ));

    assert_eq!(
        backend.generated_frames,
        vec![(0, false), (1, true), (2, false)]
    );
}

#[test]
fn camera_params_forward_positive_and_default_invalid() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frame 0 initializes the ring.
    set_camera_params(&CameraParams::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1: valid positive camera parameters override the defaults.
    let frame1_log = RcLog::new();
    backend.log = frame1_log.share();
    set_camera_params(&CameraParams {
        near_plane: 0.25,
        far_plane: 5000.0,
        field_of_view: 60.0,
        aspect_ratio: 1.5,
    });
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(frame1_log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    fg.set_committed(fg.enqueued());
    let text1 = frame1_log.text();
    assert!(
        text1.contains(
            "near_plane=0.250, far_plane=5000.000, field_of_view=60.000, aspect_ratio=1.500"
        ),
        "expected forwarded camera params in: {text1}"
    );

    // Frame 2: non-positive / NaN fields fall back to defaults.
    let frame2_log = RcLog::new();
    backend.log = frame2_log.share();
    set_camera_params(&CameraParams {
        near_plane: -1.0,
        far_plane: 0.0,
        field_of_view: f32::NAN,
        aspect_ratio: f32::INFINITY,
    });
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order2 = RecordingOrder::new(frame2_log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order2,
    ));
    let text2 = frame2_log.text();
    assert!(
        text2.contains(
            "near_plane=0.100, far_plane=10000.000, field_of_view=70.000, aspect_ratio=1.778"
        ),
        "expected default camera params on invalid inputs in: {text2}"
    );
    set_camera_params(&CameraParams::ZERO);
}

#[test]
fn ui_texture_matrices_and_format_rebuild() {
    const UI_HANDLE: u64 = 0x1055;
    let _guard = slot_lock();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let ui_tex = obj(UI_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frame 0 initializes ring without UI.
    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1 generates without UI (`ui_format = 0`).
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    fg.set_committed(fg.enqueued());
    assert_eq!(backend.interp_infos.len(), 1);
    assert_eq!(backend.interp_infos[0].ui_format, 0);

    // Frame 2 attaches UI texture + matrices; `ui_format` change rebuilds interpolator.
    let mut wtv = [0.0f32; 16];
    let mut vtc = [0.0f32; 16];
    wtv[0] = 1.0;
    wtv[5] = 2.0;
    vtc[10] = -1.0;
    vtc[15] = 1.0;
    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_BGRA8_UNORM)),
        (1920, 1080),
        &FrameGenUi {
            ui_composited: true,
            content_width: 1200,
            content_height: 700,
            depth_offset: [4, 8],
            motion_offset: [12, 16],
            output_offset: [20, 24],
            has_matrices: true,
            world_to_view_matrix: wtv,
            view_to_clip_matrix: vtc,
        },
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order2 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order2,
    ));
    fg.set_committed(fg.enqueued());

    assert_eq!(backend.interp_infos.len(), 2);
    assert_eq!(
        backend.interp_infos[1].ui_format,
        WMT_PIXEL_FORMAT_BGRA8_UNORM
    );
    assert_eq!(backend.encoded_ui_textures, vec![0, UI_HANDLE]);
    let p2 = backend.encoded_props[1];
    assert_eq!(p2.ui_composited, 1);
    assert_eq!(p2.content_width, 1200);
    assert_eq!(p2.content_height, 700);
    assert_eq!(p2.depth_content_offset_x, 4);
    assert_eq!(p2.depth_content_offset_y, 8);
    assert_eq!(p2.motion_content_offset_x, 12);
    assert_eq!(p2.motion_content_offset_y, 16);
    assert_eq!(p2.output_offset_x, 20);
    assert_eq!(p2.output_offset_y, 24);
    assert_eq!(p2.has_matrices, 1);
    assert_eq!(p2.world_to_view_matrix, wtv);
    assert_eq!(p2.view_to_clip_matrix, vtc);

    // Frame 3 changes `ui_format` to RGBA8 -> rebuilds interpolator again.
    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_RGBA8_UNORM)),
        (1920, 1080),
        &FrameGenUi::ZERO,
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order3 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order3,
    ));
    assert_eq!(backend.interp_infos.len(), 3);
    assert_eq!(
        backend.interp_infos[2].ui_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
    assert_eq!(backend.encoded_ui_textures, vec![0, UI_HANDLE, UI_HANDLE]);
    assert_eq!(backend.encoded_props[2].ui_composited, 0);
    assert_eq!(backend.encoded_props[2].has_matrices, 0);

    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
}

#[test]
fn ui_slot_consumed_per_frame() {
    const UI_HANDLE: u64 = 0x1056;
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let ui_tex = obj(UI_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frame 0 initializes ring.
    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1 attaches UI texture + flags + matrices.
    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_BGRA8_UNORM)),
        (1920, 1080),
        &FrameGenUi {
            ui_composited: true,
            content_width: 1280,
            content_height: 720,
            depth_offset: [2, 4],
            motion_offset: [6, 8],
            output_offset: [10, 12],
            has_matrices: true,
            world_to_view_matrix: [1.0; 16],
            view_to_clip_matrix: [2.0; 16],
        },
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    fg.set_committed(fg.enqueued());
    assert_eq!(backend.encoded_ui_textures, vec![UI_HANDLE]);
    assert_eq!(backend.encoded_props[0].ui_composited, 1);
    assert_eq!(backend.encoded_props[0].has_matrices, 1);

    // Frame 2 does NOT call `record_frame_gen_ui`: stale UI must be cleared.
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order2 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order2,
    ));
    assert_eq!(backend.encoded_ui_textures, vec![UI_HANDLE, 0]);
    let p2 = backend.encoded_props[1];
    assert_eq!(p2.ui_composited, 0);
    assert_eq!(p2.content_width, 0);
    assert_eq!(p2.content_height, 0);
    assert_eq!(p2.depth_content_offset_x, 0);
    assert_eq!(p2.depth_content_offset_y, 0);
    assert_eq!(p2.motion_content_offset_x, 0);
    assert_eq!(p2.motion_content_offset_y, 0);
    assert_eq!(p2.output_offset_x, 0);
    assert_eq!(p2.output_offset_y, 0);
    assert_eq!(p2.has_matrices, 0);
    assert_eq!(p2.world_to_view_matrix, [0.0; 16]);
    assert_eq!(p2.view_to_clip_matrix, [0.0; 16]);
}

#[test]
fn ui_texture_dimension_mismatch_ignored() {
    const UI_HANDLE: u64 = 0x1057;
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let ui_tex = obj(UI_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // UI texture dimensions (800x600) do not match frame (1920x1080) -> ignored.
    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_BGRA8_UNORM)),
        (800, 600),
        &FrameGenUi::ZERO,
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    assert_eq!(backend.interp_infos.len(), 1);
    assert_eq!(backend.interp_infos[0].ui_format, 0);
    assert_eq!(backend.encoded_ui_textures, vec![0]);
}

#[test]
fn unsupported_ui_format_falls_back_without_failing() {
    const UI_HANDLE: u64 = 0x1058;
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let ui_tex = obj(UI_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    backend.reject_ui_format = WMT_PIXEL_FORMAT_RGBA8_UNORM;
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1 passes rejected `ui_format`; must fall back to `ui_format = 0` without `self.failed`.
    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_RGBA8_UNORM)),
        (1920, 1080),
        &FrameGenUi::ZERO,
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    fg.set_committed(fg.enqueued());

    assert!(!fg.failed);
    assert_eq!(backend.interp_infos.len(), 2);
    assert_eq!(
        backend.interp_infos[0].ui_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
    assert_eq!(backend.interp_infos[1].ui_format, 0);
    assert_eq!(backend.encoded_ui_textures, vec![0]);

    // Frame 2 continues generating normally.
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order2 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order2,
    ));
    assert_eq!(
        backend.generated_frames,
        vec![(0, false), (1, true), (2, true)]
    );
}

#[test]
fn framegen_falls_back_to_depth32_float_when_interpolator_rejects_depth32_stencil8() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    backend.depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    backend.reject_depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    let ui_with_offset = FrameGenUi {
        depth_offset: [16, 24],
        ..FrameGenUi::ZERO
    };

    // Frame 0 primes the ring.
    record_frame_gen_ui(None, (0, 0), &ui_with_offset);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1 triggers interpolator creation -> rejects Depth32Float_Stencil8 -> falls back to Depth32Float.
    record_frame_gen_ui(None, (0, 0), &ui_with_offset);
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));
    fg.set_committed(fg.enqueued());

    assert!(!fg.failed);
    assert_eq!(backend.interp_infos.len(), 2);
    assert_eq!(
        backend.interp_infos[0].depth_format,
        WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8
    );
    assert_eq!(
        backend.interp_infos[1].depth_format,
        WMT_PIXEL_FORMAT_DEPTH32_FLOAT
    );
    assert_eq!(backend.depth_scratch_allocs, 1);
    assert_eq!(backend.depth_copies, 1);
    assert_ne!(backend.encoded_depth_textures[0], DEPTH_HANDLE);
    assert_eq!(backend.encoded_props[0].depth_content_offset_x, 0);
    assert_eq!(backend.encoded_props[0].depth_content_offset_y, 0);

    let trace = log.text();
    let copy_pos = trace
        .find("begin.copy_depth_to_d32f(")
        .expect("copy_depth_to_d32f must run inside begin blit encoder");
    let end_pos = copy_pos
        + trace[copy_pos..]
            .find("begin.endEncoding()")
            .expect("begin.endEncoding must follow copy");
    assert!(
        trace[copy_pos..end_pos].contains("begin.updateFence(fg.fence)"),
        "copy_depth_to_d32f must occur inside begin blit encoder before blit_update_fence:\n{trace}"
    );

    // Frame 2 reuses cached scratch and interpolator without reallocating.
    record_frame_gen_ui(None, (0, 0), &ui_with_offset);
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order2 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order2,
    ));
    assert_eq!(backend.interp_infos.len(), 2);
    assert_eq!(backend.depth_scratch_allocs, 1);
    assert_eq!(backend.depth_copies, 2);
    assert_eq!(
        backend.encoded_depth_textures[1],
        backend.encoded_depth_textures[0]
    );
    assert_eq!(backend.encoded_props[1].depth_content_offset_x, 0);
    assert_eq!(backend.encoded_props[1].depth_content_offset_y, 0);
}

#[test]
fn framegen_does_not_allocate_depth_scratch_when_primary_format_succeeds() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    backend.depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    for step in 0..2 {
        record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
        record_upscale(&scaler, &depth, &motion, &props);
        if step > 0 {
            now += Duration::from_millis(20);
        }
        let mut order = RecordingOrder::new(log.share());
        assert!(fg.present_with(
            &mut backend,
            &PresentArgs {
                now,
                cmdbuf: &cmdbuf,
                presenter: None,
                device: DEVICE_HANDLE,
                frame: &frame,
                metadata: &metadata,
                refresh: 120.0,
            },
            &mut order,
        ));
        fg.set_committed(fg.enqueued());
    }

    assert!(!fg.failed);
    assert_eq!(backend.depth_scratch_allocs, 0);
    assert_eq!(backend.depth_copies, 0);
    assert_eq!(backend.encoded_depth_textures, vec![DEPTH_HANDLE]);
}

#[test]
fn depth_fallback_preserves_ui_texture_when_depth32_float_and_ui_succeed() {
    const UI_HANDLE: u64 = 0x1059;
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let ui_tex = obj(UI_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    backend.depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    backend.reject_depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    record_frame_gen_ui(
        Some((&ui_tex, WMT_PIXEL_FORMAT_RGBA8_UNORM)),
        (1920, 1080),
        &FrameGenUi::ZERO,
    );
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));

    assert!(!fg.failed);
    assert_eq!(backend.interp_infos.len(), 2);
    assert_eq!(
        backend.interp_infos[0].ui_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
    assert_eq!(
        backend.interp_infos[0].depth_format,
        WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8
    );
    assert_eq!(
        backend.interp_infos[1].ui_format,
        WMT_PIXEL_FORMAT_RGBA8_UNORM
    );
    assert_eq!(
        backend.interp_infos[1].depth_format,
        WMT_PIXEL_FORMAT_DEPTH32_FLOAT
    );
    assert_eq!(backend.encoded_ui_textures, vec![UI_HANDLE]);
}

#[test]
fn depth_fallback_oom_skips_encode_interpolate_instead_of_passing_unconverted_depth() {
    let _guard = slot_lock();
    let _ = take_stderr();
    let cmdbuf = obj(CMDBUF_HANDLE);
    let frame = obj(FRAME_HANDLE);
    let depth = obj(DEPTH_HANDLE);
    let motion = obj(MOTION_HANDLE);
    let scaler = scaler_1280_to_1920();
    let props = default_props();
    let metadata = default_metadata();

    let log = RcLog::new();
    let mut backend = RecordingBackend::new(log.share());
    backend.depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    backend.reject_depth_format = WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8;
    backend.fail_depth_scratch = true;
    let mut fg = FrameGen::new();
    fg.set_always(true);
    let mut now = Instant::now();

    // Frame 0 primes the ring.
    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    let mut order0 = RecordingOrder::new(log.share());
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order0,
    ));
    fg.set_committed(fg.enqueued());

    // Frame 1 triggers depth_fallback, but new_depth_scratch returns None -> must skip interpolate.
    record_frame_gen_ui(None, (0, 0), &FrameGenUi::ZERO);
    record_upscale(&scaler, &depth, &motion, &props);
    now += Duration::from_millis(20);
    let mut order1 = RecordingOrder::new(log);
    assert!(fg.present_with(
        &mut backend,
        &PresentArgs {
            now,
            cmdbuf: &cmdbuf,
            presenter: None,
            device: DEVICE_HANDLE,
            frame: &frame,
            metadata: &metadata,
            refresh: 120.0,
        },
        &mut order1,
    ));

    assert!(!fg.failed);
    assert_eq!(backend.depth_scratch_allocs, 1);
    assert_eq!(backend.depth_copies, 0);
    assert!(
        backend.encoded_depth_textures.is_empty(),
        "must not pass unconverted Depth32Float_Stencil8 to encode_interpolate"
    );
    assert_eq!(backend.generated_frames, vec![(0, false), (1, false)]);
}
