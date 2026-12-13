use mtld3d_core::{dirty_rect::DirtyRect, pipeline_key::PipelineKey};

use crate::rt::device::fixture::{
    at, core_on_fakes, ff_binds, key, line, passes, returns_within_10s, targets, textures_made,
    triangle,
};

/// A visible Present presents the back buffer in the chunk it commits, then counts the frame.
#[test]
fn present_records_present_signals_commits_then_bounds() {
    const DEVICE: u64 = 0xa3;
    let mut core = core_on_fakes(DEVICE);
    core.clear(0, [0.0, 1.0, 0.0, 1.0], false);
    assert_eq!(core.device().queue().current_frame_seq(), 1);
    core.present(true, 0.0, 0.0, true);
    assert_eq!(core.device().queue().current_frame_seq(), 2);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let present = at(&calls, "MTLCommandBuffer_presentDrawable");
    let commit = at(&calls, "MTLCommandBuffer_commit");
    assert!(present < commit, "{calls:#?}");
}

/// A Present behind an open render pass ends that pass first.
#[test]
fn present_closes_the_open_pass() {
    const DEVICE: u64 = 0xa4;
    let mut core = core_on_fakes(DEVICE);
    core.open_render_pass();
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    at(&calls, "MTLCommandBuffer_presentDrawable");
}

/// Hidden Presents never wait on a frame nothing signals.
///
/// They skip the present, its frame-latency signal and its bound, so `max_latency + 2` of them
/// and a visible one return.
#[test]
fn hidden_presents_never_hang() {
    const DEVICE: u64 = 0xa5;
    returns_within_10s(|| {
        let mut core = core_on_fakes(DEVICE);
        let hidden = core.device().queue().max_latency() + 2;
        for _ in 0..hidden {
            core.clear(0, [0.0, 0.0, 0.0, 1.0], false);
            core.present(false, 0.0, 0.0, true);
        }
        assert_eq!(core.device().queue().current_frame_seq(), 1);
        core.present(true, 0.0, 0.0, true);
        assert_eq!(core.device().queue().current_frame_seq(), 2);
        core.drain();
    });
}

/// Each D3D9 presentation interval waits its number of refreshes and honours `max_fps`.
#[test]
fn present_after_follows_the_interval() {
    use mtld3d_types::{
        D3DPRESENT_INTERVAL_FOUR, D3DPRESENT_INTERVAL_IMMEDIATE, D3DPRESENT_INTERVAL_ONE,
        D3DPRESENT_INTERVAL_TWO,
    };

    use super::{present_after, present_durations};

    assert!((present_after(0x8000_0000, 60, 0) - 0.0).abs() < f64::EPSILON);
    assert!((present_after(0x8000_0000, 60, 30) - 1.0 / 30.0).abs() < 1e-9);
    assert!((present_after(0, 60, 0) - 1.0 / 60.0).abs() < 1e-9);
    assert!((present_after(1, 120, 0) - 1.0 / 120.0).abs() < 1e-9);
    assert!((present_after(1, 60, 120) - 1.0 / 60.0).abs() < 1e-9);
    assert!((present_after(1, 60, 30) - 1.0 / 30.0).abs() < 1e-9);
    assert!((present_after(2, 60, 0) - 2.0 / 60.0).abs() < 1e-9);
    assert!((present_after(2, 60, 120) - 2.0 / 60.0).abs() < 1e-9);
    assert!((present_after(4, 60, 0) - 3.0 / 60.0).abs() < 1e-9);
    assert!((present_after(8, 60, 0) - 4.0 / 60.0).abs() < 1e-9);
    assert!((present_after(1, 0, 0) - 1.0 / 60.0).abs() < 1e-9);
    assert!((present_after(2, 0, 0) - 1.0 / 60.0).abs() < 1e-9);

    let check = |interval, hz, max_fps, want_after: f64, want_cap: f64| {
        let (after, cap_after) = present_durations(interval, hz, max_fps);
        assert!(
            (after - want_after).abs() < 1e-9,
            "after mismatch for ({interval:#x}, {hz}, {max_fps}): {after} != {want_after}"
        );
        assert!(
            (cap_after - want_cap).abs() < 1e-9,
            "cap_after mismatch for ({interval:#x}, {hz}, {max_fps}): {cap_after} != {want_cap}"
        );
    };
    check(D3DPRESENT_INTERVAL_IMMEDIATE, 60, 0, 0.0, 0.0);
    check(
        D3DPRESENT_INTERVAL_IMMEDIATE,
        60,
        30,
        1.0 / 30.0,
        1.0 / 30.0,
    );
    check(D3DPRESENT_INTERVAL_ONE, 60, 0, 1.0 / 60.0, 0.0);
    check(D3DPRESENT_INTERVAL_ONE, 60, 30, 1.0 / 30.0, 1.0 / 30.0);
    check(D3DPRESENT_INTERVAL_TWO, 60, 0, 1.0 / 30.0, 1.0 / 30.0);
    check(D3DPRESENT_INTERVAL_TWO, 0, 0, 1.0 / 60.0, 0.0);
    check(D3DPRESENT_INTERVAL_FOUR, 60, 0, 1.0 / 15.0, 1.0 / 15.0);
    check(D3DPRESENT_INTERVAL_FOUR, 60, 10, 1.0 / 10.0, 1.0 / 10.0);

    // Fullscreen mode rate paces vsync when display rate is N * mode_hz (N >= 2), ignored when not.
    let mode_60_on_120 = super::present_pacing(
        mtld3d_core::present::layer_pacing_for(D3DPRESENT_INTERVAL_ONE, 120, 0, 60),
        120,
    );
    assert!((mode_60_on_120.0 - 1.0 / 60.0).abs() < 1e-9);
    let mode_60_on_144 = super::present_pacing(
        mtld3d_core::present::layer_pacing_for(D3DPRESENT_INTERVAL_ONE, 144, 0, 60),
        144,
    );
    assert!((mode_60_on_144.0 - 1.0 / 144.0).abs() < 1e-9);
    let mode_60_on_240 = super::present_pacing(
        mtld3d_core::present::layer_pacing_for(D3DPRESENT_INTERVAL_ONE, 240, 0, 60),
        240,
    );
    assert!((mode_60_on_240.0 - 1.0 / 60.0).abs() < 1e-9);
    let mode_60_on_60 = super::present_pacing(
        mtld3d_core::present::layer_pacing_for(D3DPRESENT_INTERVAL_ONE, 60, 0, 60),
        60,
    );
    assert!((mode_60_on_60.0 - 1.0 / 60.0).abs() < 1e-9);
    let mode_immediate = super::present_pacing(
        mtld3d_core::present::layer_pacing_for(D3DPRESENT_INTERVAL_IMMEDIATE, 120, 0, 60),
        120,
    );
    assert!((mode_immediate.0 - 0.0).abs() < f64::EPSILON);
}

/// A core device on the made-up handle `handle` with a 64x32 back buffer of `samples`.
fn core_with_samples(handle: u64, samples: u8) -> crate::rt::device::CoreDevice {
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { winemetal_sys::Obj::adopt(handle) }.expect("a non-zero handle");
    let mut core = crate::rt::device::CoreDevice::new(mtl, crate::rt::device::queue_profile());
    core.attach(1, 64, 32, samples);
    core
}

/// The frame `calls` shows: one pass resolving `companion` into `presented`, then the present.
///
/// Answers the draws that pass records (the present's own pass draws too).
fn assert_resolved_then_presented(calls: &[String], companion: &str, presented: &str) -> usize {
    let found = passes(calls);
    let resolving = found
        .iter()
        .filter(|pass| line(pass, "  resolve0 ").is_some())
        .collect::<Vec<_>>();
    assert_eq!(resolving.len(), 1, "{calls:#?}");
    let color = line(resolving[0], "  color0 ").unwrap_or_default();
    assert!(color.starts_with("load=1 store=3 "), "{calls:#?}");
    assert_eq!(
        line(resolving[0], "  resolve0 "),
        Some(presented),
        "{calls:#?}"
    );
    assert_eq!(targets(calls)[0].0, companion, "{calls:#?}");
    let resolved = calls
        .iter()
        .position(|c| c.starts_with("  resolve0 "))
        .unwrap_or(usize::MAX);
    let present = at(calls, "MTLCommandBuffer_presentDrawable");
    assert!(resolved < present, "{calls:#?}");
    resolving[0]
        .iter()
        .filter(|c| c.starts_with("  render 19 "))
        .count()
}

/// A multisampled back buffer is drawn in its companion and resolved into the presented one.
///
/// A frame that draws: the draw's pass names the companion and Present folds the resolve into
/// it (its store action, the presented texture its resolve view), before the present. A frame
/// that draws nothing: a resolve pass of its own, before the present.
#[test]
fn a_multisampled_back_buffer_presents_resolved() {
    const DEVICE: u64 = 0x38e;
    let mut core = core_with_samples(DEVICE, 4);
    core.drain();
    let made = back_buffers(&dxmt_fakes::take_calls(DEVICE));
    assert_eq!(made.len(), 2, "{made:?}");
    let (presented, companion) = (made[0].clone(), made[1].clone());
    assert_eq!(core.target_samples(), 4);
    let binds = ff_binds();
    let four = PipelineKey {
        samples: 4,
        ..key(0xf)
    };
    assert_eq!(core.draw(&four, &triangle(&binds)), Ok(()));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 1, "folded into the draw's pass: {calls:#?}");
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 0, "a resolve pass of its own: {calls:#?}");
}

/// A single-sample back buffer is drawn and presented as before: one texture, no resolve.
#[test]
fn a_single_sample_back_buffer_is_as_before() {
    const DEVICE: u64 = 0x38f;
    let mut core = core_with_samples(DEVICE, 1);
    core.drain();
    let made = back_buffers(&dxmt_fakes::take_calls(DEVICE));
    assert_eq!(made.len(), 1, "{made:?}");
    let binds = ff_binds();
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert_eq!(targets(&calls)[0].0, made[0], "{calls:#?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("  resolve0 ") || c.contains(" store=3 ")),
        "{calls:#?}"
    );
    at(&calls, "MTLCommandBuffer_presentDrawable");
}

/// A read of a multisampled back buffer resolves it first, as Present does, then reads that.
///
/// After a draw, the resolve folds into the draw's pass before the copy, and the copy reads the
/// presented texture; a Present after the read resolves again, in a pass of its own.
#[test]
fn a_multisampled_back_buffer_is_read_resolved() {
    const DEVICE: u64 = 0x3a5;
    let mut core = core_with_samples(DEVICE, 4);
    core.drain();
    let made = back_buffers(&dxmt_fakes::take_calls(DEVICE));
    let (presented, companion) = (made[0].clone(), made[1].clone());
    let binds = ff_binds();
    let four = PipelineKey {
        samples: 4,
        ..key(0xf)
    };
    assert_eq!(core.draw(&four, &triangle(&binds)), Ok(()));
    let mut out = [0_u8; 8];
    assert!(core.read_presented(texels(3, 2, 2, 1), &mut out, 8));
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert_eq!(targets(&calls)[0].0, companion, "{calls:#?}");
    let resolved = at(&calls, &format!("  resolve0 {presented}"));
    let copy = at(
        &calls,
        &format!("    copy_to_buffer {presented} level=0 slice=0 size=2x1 bytes_per_row=8"),
    );
    assert!(resolved < copy, "{calls:#?}");
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 0, "a resolve pass of its own: {calls:#?}");
}

/// A read of a single-sample back buffer resolves nothing: the drawn texture is the one shown.
#[test]
fn a_single_sample_back_buffer_is_read_as_drawn() {
    const DEVICE: u64 = 0x3a6;
    let mut core = core_with_samples(DEVICE, 1);
    core.drain();
    let drawn = back_buffers(&dxmt_fakes::take_calls(DEVICE))[0].clone();
    let binds = ff_binds();
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    let mut out = [0_u8; 4];
    assert!(core.read_presented(texels(3, 2, 1, 1), &mut out, 4));
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("  resolve0 ") || c.contains(" store=3 ")),
        "{calls:#?}"
    );
    at(
        &calls,
        &format!("    copy_to_buffer {drawn} level=0 slice=0 size=1x1 bytes_per_row=4"),
    );
}

/// A read the back buffer cannot answer is refused, and nothing is recorded, a resolve included.
///
/// An empty rect, one past an edge or past `u32::MAX`, a pitch under the rect's row and a short
/// destination, on a single-sample and a multisampled back buffer; and a device without one.
#[test]
fn a_refused_read_records_nothing() {
    for (device, samples) in [(0x3a7, 1), (0x3a8, 4)] {
        let mut core = core_with_samples(device, samples);
        core.drain();
        let _ = dxmt_fakes::take_calls(device);
        let mut out = vec![0_u8; 64 * 4 * 32];
        for (what, rect, len, pitch) in [
            ("an empty width", texels(0, 0, 0, 4), 256 * 4, 256),
            ("an empty height", texels(0, 0, 4, 0), 256 * 4, 256),
            ("past the right edge", texels(60, 0, 8, 1), 256, 256),
            ("past the bottom edge", texels(0, 30, 1, 4), 256 * 4, 256),
            ("past u32::MAX", texels(u32::MAX, 0, 2, 1), 256, 256),
            ("a pitch under the row", texels(0, 0, 4, 2), 256, 15),
            ("a short destination", texels(0, 0, 4, 2), 31, 16),
        ] {
            assert!(
                !core.read_presented(rect, &mut out[..len], pitch),
                "{what}, {samples} samples"
            );
        }
        assert!(core.readback.is_none(), "{samples} samples");
        core.drain();
        let calls = dxmt_fakes::take_calls(device);
        assert!(calls.is_empty(), "{samples} samples: {calls:#?}");
    }
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { winemetal_sys::Obj::adopt(0x3a9) }.expect("a non-zero handle");
    let mut core = crate::rt::device::CoreDevice::new(mtl, crate::rt::device::queue_profile());
    assert!(!core.read_presented(texels(0, 0, 1, 1), &mut [0_u8; 4], 4));
}

/// A write of the back buffer from rows wider than its row is one copy of the whole, packed.
///
/// The fewest bytes the rows take are enough; the copy's rows are the back buffer's 256 bytes.
#[test]
fn a_back_buffer_write_packs_its_rows() {
    const DEVICE: u64 = 0x3b1;
    let mut core = core_with_samples(DEVICE, 1);
    core.drain();
    let presented = back_buffers(&dxmt_fakes::take_calls(DEVICE))[0].clone();
    let pitch = 64 * 4 + 12;
    assert!(core.write_presented(
        DirtyRect::full(64, 32),
        &vec![0_u8; pitch * 31 + 64 * 4],
        pitch
    ));
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let copies = copies_to_texture(&calls);
    assert_eq!(copies.len(), 1, "{calls:#?}");
    let copy = &calls[copies[0]];
    assert!(
        copy.starts_with(&format!(
            "  blit copy_to_texture {presented} level=0 slice=0 origin=0,0,0 size=64x32x1 "
        )),
        "{copy}"
    );
    assert!(
        copy.ends_with(" bytes_per_row=256 bytes_per_image=8192"),
        "{copy}"
    );
}

/// A write the back buffer cannot take is refused, and nothing is recorded.
///
/// A pitch under the row, bytes short of the rows and a rect past an edge on both single-sample
/// and multisampled back buffers; and a device without a back buffer.
#[test]
fn a_refused_back_buffer_write_records_nothing() {
    let bytes = vec![0_u8; 64 * 4 * 32];
    for (what, device, samples, rect, len, pitch) in [
        (
            "a pitch under the row",
            0x3b2,
            1,
            DirtyRect::full(64, 32),
            64 * 4 * 32,
            64 * 4 - 1,
        ),
        (
            "bytes short of the rows",
            0x3b3,
            1,
            DirtyRect::full(64, 32),
            64 * 4 * 32 - 1,
            64 * 4,
        ),
        (
            "a multisampled pitch under the row",
            0x3b4,
            4,
            DirtyRect::full(64, 32),
            64 * 4 * 32,
            64 * 4 - 1,
        ),
        (
            "a multisampled short buffer",
            0x701,
            4,
            DirtyRect::full(64, 32),
            64 * 4 * 32 - 1,
            64 * 4,
        ),
        (
            "a multisampled rect past the right edge",
            0x702,
            4,
            texels(60, 0, 8, 4),
            64 * 4 * 32,
            64 * 4,
        ),
    ] {
        let mut core = core_with_samples(device, samples);
        core.drain();
        let _ = dxmt_fakes::take_calls(device);
        assert!(!core.write_presented(rect, &bytes[..len], pitch), "{what}");
        core.drain();
        let calls = dxmt_fakes::take_calls(device);
        assert!(calls.is_empty(), "{what}: {calls:#?}");
    }
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { winemetal_sys::Obj::adopt(0x3b5) }.expect("a non-zero handle");
    let mut core = crate::rt::device::CoreDevice::new(mtl, crate::rt::device::queue_profile());
    assert!(!core.write_presented(DirtyRect::full(64, 32), &bytes, 64 * 4));
}

/// A multisampled back buffer write stretches into the companion.
///
/// Uploads into a 1x scratch texture, stretches into the companion, and forgets the scratch.
#[test]
fn a_multisampled_back_buffer_write_stretches_into_companion() {
    const DEVICE: u64 = 0x703;
    let mut core = core_with_samples(DEVICE, 4);
    core.drain();
    let made = back_buffers(&dxmt_fakes::take_calls(DEVICE));
    assert_eq!(made.len(), 2, "{made:?}");
    let (presented, companion) = (made[0].clone(), made[1].clone());

    let sub_pitch = 8 * 4 + 16;
    let sub_bytes = vec![0x7f_u8; sub_pitch * 4 + 8 * 4];
    assert!(core.write_presented(texels(4, 6, 8, 5), &sub_bytes, sub_pitch));
    assert!(
        core.textures.is_empty(),
        "transient scratch must be forgotten immediately"
    );
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let scratches = textures_made(&calls);
    assert_eq!(scratches.len(), 1, "{calls:#?}");
    let scratch_line = calls
        .iter()
        .find(|c| c.starts_with(&format!("MTLDevice_newTexture {}", scratches[0])))
        .expect("scratch texture line");
    assert!(scratch_line.contains(" size=8x5x1 "), "{scratch_line}");
    let copies = copies_to_texture(&calls);
    assert_eq!(copies.len(), 1, "{calls:#?}");
    assert!(
        calls[copies[0]].starts_with(&format!(
            "  blit copy_to_texture {} level=0 slice=0 origin=0,0,0 size=8x5x1 ",
            scratches[0]
        )),
        "{}",
        calls[copies[0]]
    );
    assert!(
        calls[copies[0]].ends_with(" bytes_per_row=32 bytes_per_image=160"),
        "{}",
        calls[copies[0]]
    );
    let found = passes(&calls);
    assert_eq!(found.len(), 1, "{calls:#?}");
    let color = line(found[0], "  color0 ").unwrap_or_default();
    assert!(color.starts_with("load=1 store=1 "), "{calls:#?}");
    assert_eq!(targets(&calls)[0].0, companion, "{calls:#?}");
    assert!(
        found[0]
            .iter()
            .any(|c| c.contains("viewports[0].origin_x=0x40800000")
                && c.contains("viewports[0].origin_y=0x40c00000")
                && c.contains("viewports[0].width=0x41000000")
                && c.contains("viewports[0].height=0x40a00000")),
        "{calls:#?}"
    );
    assert!(copies[0] < at(&calls, "MTLCommandBuffer_renderCommandEncoder"));

    // Full-rect write followed by Present resolves the companion into the presented texture.
    let full_bytes = vec![0x33_u8; 64 * 4 * 32];
    assert!(core.write_presented(DirtyRect::full(64, 32), &full_bytes, 64 * 4));
    assert!(core.textures.is_empty());
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 1, "resolve folded into stretch pass: {calls:#?}");
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 0, "resolve pass of its own: {calls:#?}");
}

/// A write of the back buffer before a Present and one after it are recorded in that order.
#[test]
fn back_buffer_writes_keep_their_order_around_a_present() {
    const DEVICE: u64 = 0x3b6;
    let mut core = core_with_samples(DEVICE, 1);
    let bytes = vec![0_u8; 64 * 4 * 32];
    assert!(core.write_presented(DirtyRect::full(64, 32), &bytes, 64 * 4));
    core.present(true, 0.0, 0.0, true);
    assert!(core.write_presented(DirtyRect::full(64, 32), &bytes, 64 * 4));
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let copies = copies_to_texture(&calls);
    let present = at(&calls, "MTLCommandBuffer_presentDrawable");
    assert_eq!(copies.len(), 2, "{calls:#?}");
    assert!(copies[0] < present && present < copies[1], "{calls:#?}");
}

/// A write of a rect off the origin, of an odd width, copies that rect from its first texel.
///
/// The copy's origin and size are the rect's, its rows the rect's row packed from rows wider
/// than it; the draw after it loads the back buffer, in a pass after the copy.
#[test]
fn a_back_buffer_rect_write_lands_at_its_origin() {
    const DEVICE: u64 = 0x420;
    let mut core = core_with_samples(DEVICE, 1);
    core.drain();
    let presented = back_buffers(&dxmt_fakes::take_calls(DEVICE))[0].clone();
    let pitch = 7 * 4 + 12;
    let bytes = vec![0_u8; pitch * 3 + 7 * 4];
    assert!(core.write_presented(texels(3, 5, 7, 4), &bytes, pitch));
    let binds = ff_binds();
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let copies = copies_to_texture(&calls);
    assert_eq!(copies.len(), 1, "{calls:#?}");
    let copy = &calls[copies[0]];
    assert!(
        copy.starts_with(&format!(
            "  blit copy_to_texture {presented} level=0 slice=0 origin=3,5,0 size=7x4x1 "
        )),
        "{copy}"
    );
    assert!(
        copy.ends_with(" bytes_per_row=28 bytes_per_image=112"),
        "{copy}"
    );
    let found = passes(&calls);
    assert_eq!(found.len(), 1, "{calls:#?}");
    assert_eq!(targets(&calls)[0].0, presented, "{calls:#?}");
    let drawn = line(found[0], "  color0 ").unwrap_or_default();
    assert!(drawn.starts_with("load=1 store=1 "), "{calls:#?}");
    let render = at(&calls, "MTLCommandBuffer_renderCommandEncoder");
    assert!(copies[0] < render, "{calls:#?}");
}

/// A write of a rect the back buffer does not hold is refused, and nothing is recorded.
///
/// An empty rect, one past an edge and one past `u32::MAX`, with bytes enough for the whole.
#[test]
fn a_back_buffer_write_past_an_edge_records_nothing() {
    const DEVICE: u64 = 0x421;
    let mut core = core_with_samples(DEVICE, 1);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);
    let bytes = vec![0_u8; 64 * 4 * 32];
    for (what, rect) in [
        ("an empty width", texels(0, 0, 0, 4)),
        ("an empty height", texels(0, 0, 4, 0)),
        ("past the right edge", texels(60, 0, 8, 1)),
        ("past the bottom edge", texels(0, 30, 1, 4)),
        ("past u32::MAX", texels(u32::MAX, 0, 2, 1)),
    ] {
        assert!(!core.write_presented(rect, &bytes, 64 * 4), "{what}");
    }
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert!(calls.is_empty(), "{calls:#?}");
}

/// A resize drains the work recorded before it, then makes the back buffer alone, at its size.
///
/// The Clear's chunk is committed before the new texture is made; nothing else is made (a second
/// presenter would make its gamma table), and the old back buffer is held by nothing.
#[test]
fn a_resize_drains_then_makes_the_back_buffer_alone() {
    const DEVICE: u64 = 0x480;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);
    let held = core.back_buffer.as_ref().expect("a back buffer");
    let old = std::sync::Arc::downgrade(&held.texture);
    core.clear(0, [0.0, 1.0, 0.0, 1.0], false);
    assert!(core.resize(128, 64, 1));
    let calls = dxmt_fakes::take_calls(DEVICE);
    let commit = at(&calls, "MTLCommandBuffer_commit");
    let made = made_at(&calls);
    assert_eq!(made.len(), 1, "{calls:#?}");
    assert!(made[0].1.contains(" size=128x64x1 "), "{calls:#?}");
    assert!(commit < made[0].0, "{calls:#?}");
    assert!(old.upgrade().is_none(), "the old back buffer is held");
}

/// After a resize a draw targets the new back buffer and a Present shows it at the new size.
///
/// Twice: each resize's texture is the one the draw's pass attaches, at its size, and the one
/// the present samples, into the layer at the size the presenter was last given (its viewport).
#[test]
fn a_resized_back_buffer_is_drawn_and_presented() {
    const DEVICE: u64 = 0x481;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);
    let binds = ff_binds();
    for (width, height) in [(128_u16, 64_u16), (96, 48)] {
        assert!(core.resize(u32::from(width), u32::from(height), 1));
        core.drain();
        let made = textures_made(&dxmt_fakes::take_calls(DEVICE));
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(
            core.target_size(),
            Some((u32::from(width), u32::from(height)))
        );
        assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
        core.present(true, 0.0, 0.0, true);
        core.drain();
        let calls = dxmt_fakes::take_calls(DEVICE);
        assert_eq!(
            targets(&calls)[0],
            (made[0].clone(), format!("{width}x{height}")),
            "{calls:#?}"
        );
        assert_presented_at(&calls, &made[0], width, height);
    }
}

/// A resize to four samples makes a companion; one back to one sample drops it.
///
/// Each way only the back buffer's textures are made and target 0 takes the new count: at four
/// the draw goes to the companion, resolved into the new presented texture, which is presented;
/// at one the draw goes to the presented texture, nothing resolves, and the companion is held
/// by nothing.
#[test]
fn a_resize_changes_the_sample_count_both_ways() {
    const DEVICE: u64 = 0x482;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);
    let binds = ff_binds();
    assert!(core.resize(64, 32, 4));
    core.drain();
    let made = textures_made(&dxmt_fakes::take_calls(DEVICE));
    assert_eq!(made.len(), 2, "{made:?}");
    let (presented, companion) = (made[0].clone(), made[1].clone());
    assert_eq!(core.target_samples(), 4);
    let four = PipelineKey {
        samples: 4,
        ..key(0xf)
    };
    assert_eq!(core.draw(&four, &triangle(&binds)), Ok(()));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let drawn = assert_resolved_then_presented(&calls, &companion, &presented);
    assert_eq!(drawn, 1, "folded into the draw's pass: {calls:#?}");
    assert_presented_at(&calls, &presented, 64, 32);
    let held = core.back_buffer.as_ref().expect("a back buffer");
    let ms = held.companion.as_ref().expect("a companion");
    let old = std::sync::Arc::downgrade(&ms.texture);
    assert!(core.resize(64, 32, 1));
    core.drain();
    let made = textures_made(&dxmt_fakes::take_calls(DEVICE));
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(old.upgrade().is_none(), "the companion is held");
    assert_eq!(core.target_samples(), 1);
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert_eq!(targets(&calls)[0].0, made[0], "{calls:#?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("  resolve0 ")),
        "{calls:#?}"
    );
    assert_presented_at(&calls, &made[0], 64, 32);
}

/// A device without a window resizes its back buffer alone, and still presents nothing.
#[test]
fn a_resize_without_a_window_makes_the_back_buffer() {
    const DEVICE: u64 = 0x483;
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { winemetal_sys::Obj::adopt(DEVICE) }.expect("a non-zero handle");
    let mut core = crate::rt::device::CoreDevice::new(mtl, crate::rt::device::queue_profile());
    core.attach(0, 64, 32, 1);
    assert!(core.resize(128, 64, 4));
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    let resized = calls
        .iter()
        .filter(|c| c.starts_with("MTLDevice_newTexture ") && c.contains(" size=128x64x1 "))
        .count();
    assert_eq!(resized, 2, "{calls:#?}");
    assert_eq!(core.target_size(), Some((128, 64)));
    assert_eq!(core.target_samples(), 4);
    let binds = ff_binds();
    let four = PipelineKey {
        samples: 4,
        ..key(0xf)
    };
    assert_eq!(core.draw(&four, &triangle(&binds)), Ok(()));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    at(&calls, "MTLCommandBuffer_commit");
    assert!(
        !calls
            .iter()
            .any(|c| c == "MTLCommandBuffer_presentDrawable"),
        "{calls:#?}"
    );
}

/// A resize leaves an open OCCLUSION bracket open: its END after the resize is the one counted.
#[test]
fn a_resize_keeps_an_open_occlusion_bracket() {
    const DEVICE: u64 = 0x484;
    let mut core = core_on_fakes(DEVICE);
    let mut query = crate::rt::device::Occlusion::default();
    let binds = ff_binds();
    core.occlusion_begin(&mut query);
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    assert!(core.resize(128, 64, 1));
    assert_eq!(core.open_brackets, Some(1));
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    core.occlusion_end(&mut query);
    assert_eq!(core.open_brackets, Some(0));
    core.drain();
}

/// A retarget drains, then makes a presenter on the new window and keeps the back buffer.
///
/// The Clear's chunk is committed before the new presenter configures the layer, with no unused
/// gamma texture made; the next Present shows the kept back buffer at its size. To window 0 it
/// answers false and the device presents nothing; to a window again it answers true and presents.
#[test]
fn a_retarget_keeps_the_back_buffer_and_makes_a_presenter() {
    const DEVICE: u64 = 0x485;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let back_buffer = back_buffers(&dxmt_fakes::take_calls(DEVICE))[0].clone();
    core.clear(0, [0.0, 1.0, 0.0, 1.0], false);
    assert!(core.retarget(2));
    let calls = dxmt_fakes::take_calls(DEVICE);
    let commit = at(&calls, "MTLCommandBuffer_commit");
    let retire = at_prefix(&calls, "WMTRetireMetalView ");
    let attach = at_prefix(&calls, "WMTAttachMetalView ");
    let made = made_at(&calls);
    assert!(made.is_empty(), "{calls:#?}");
    assert!(commit < retire && retire < attach, "{calls:#?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("MetalLayer_setProps")),
        "managed layer must not emit MetalLayer_setProps: {calls:#?}"
    );
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert_presented_at(&calls, &back_buffer, 64, 32);
    assert!(!core.retarget(0));
    core.clear(0, [0.0, 1.0, 0.0, 1.0], false);
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    at(&calls, "MTLCommandBuffer_commit");
    assert!(
        !calls
            .iter()
            .any(|c| c == "MTLCommandBuffer_presentDrawable"),
        "{calls:#?}"
    );
    assert!(core.retarget(3));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert_presented_at(&calls, &back_buffer, 64, 32);
}

/// Zero-dimension resize rejects the back buffer, updates no layer, and bumps `target_gen`.
///
/// A valid resize afterwards restores `has_back_buffer()`, bumps `target_gen`, and resets
/// `pass_bound`.
#[test]
fn zero_resize_fails_without_layer_update_and_valid_resize_recovers() {
    const DEVICE: u64 = 0x704;
    let mut core = core_on_fakes(DEVICE);
    assert!(core.has_back_buffer());
    let binds = ff_binds();
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    assert_ne!(core.pass_bound.pso, 0, "draw populated pass_bound");
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let gen_before_fail = core.target_gen();
    assert!(!core.resize(0, 64, 1));
    assert!(!core.has_back_buffer());
    assert_ne!(core.target_gen(), gen_before_fail);
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newTexture ") || c.contains("MetalLayer")),
        "zero resize must allocate no texture or update layer: {calls:#?}"
    );

    // Draw populates pass_bound again once back buffer is restored, and resize resets pass_bound.
    let gen_before_ok = core.target_gen();
    assert!(core.resize(128, 64, 1));
    assert!(core.has_back_buffer());
    assert_ne!(core.target_gen(), gen_before_ok);
    assert_eq!(core.draw(&key(0xf), &triangle(&binds)), Ok(()));
    assert_ne!(core.pass_bound.pso, 0);
    let gen_before_reset = core.target_gen();
    assert!(core.resize(96, 48, 1));
    assert_ne!(core.target_gen(), gen_before_reset);
    assert_eq!(
        core.pass_bound.pso, 0,
        "resize drains and resets pass_bound"
    );
    core.drain();
}

/// Asserts `calls` present `presented` into the layer at `width` x `height`.
///
/// The present's pass samples it at index 0, and its viewport is the layer's drawable size: the
/// size the presenter was last given.
fn assert_presented_at(calls: &[String], presented: &str, width: u16, height: u16) {
    let texture = winemetal_sys::wire::WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE;
    let source = format!("  render {texture} texture={presented} index=0");
    let found = passes(calls);
    let pass = found
        .iter()
        .find(|pass| pass.contains(&source))
        .unwrap_or_else(|| panic!("no present of {presented}: {calls:#?}"));
    let (zero, one) = (hex(0.0), hex(1.0));
    let (across, down) = (hex(f32::from(width)), hex(f32::from(height)));
    let viewport = format!(
        "  render 13 viewports=48B viewport_count=1 viewports[0].origin_x={zero} \
         viewports[0].origin_y={zero} viewports[0].width={across} \
         viewports[0].height={down} viewports[0].znear={zero} viewports[0].zfar={one}"
    );
    assert!(pass.contains(&viewport), "{calls:#?}");
}

/// Index of the first call in `calls` starting with `prefix`.
fn at_prefix(calls: &[String], prefix: &str) -> usize {
    calls
        .iter()
        .position(|c| c.starts_with(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} in {calls:#?}"))
}

/// Each texture `calls` shows made: its call's index and its line.
fn made_at(calls: &[String]) -> Vec<(usize, &String)> {
    calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("MTLDevice_newTexture "))
        .collect()
}

/// `value` as the fakes print a float: its bits in hex.
fn hex(value: f32) -> String {
    format!("0x{:08x}", value.to_bits())
}

/// The indices of the copies into a texture `calls` shows.
fn copies_to_texture(calls: &[String]) -> Vec<usize> {
    calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.trim_start().starts_with("blit copy_to_texture "))
        .map(|(i, _)| i)
        .collect()
}

/// The rect of `width` x `height` texels at (`x`, `y`).
const fn texels(x: u32, y: u32, width: u32, height: u32) -> DirtyRect {
    DirtyRect {
        x,
        y,
        w: width,
        h: height,
    }
}

/// The handles of the 64x32 textures `calls` shows made, in order: the presenter makes its own.
fn back_buffers(calls: &[String]) -> Vec<String> {
    textures_made(
        &calls
            .iter()
            .filter(|c| c.contains(" size=64x32x1 "))
            .cloned()
            .collect::<Vec<_>>(),
    )
}

/// Inline `[u16; 1024]` gamma binds at fragment `buffer(1)` and survives `retarget`.
#[test]
fn inline_gamma_binds_buffer_1_and_survives_retarget() {
    const DEVICE: u64 = 0x49b;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let mut lut1 = [0_u16; 1024];
    lut1[0] = 100;
    let mut lut2 = [0_u16; 1024];
    lut2[0] = 200;

    core.set_gamma_ramp(Some(lut1));
    core.present(true, 0.0, 0.0, true);
    core.set_gamma_ramp(Some(lut2));
    core.present(true, 0.0, 0.0, true);
    core.drain();

    let calls = dxmt_fakes::take_calls(DEVICE);
    let psos = calls
        .iter()
        .filter(|c| *c == "MTLDevice_newRenderPipelineState")
        .count();
    assert_eq!(psos, 1, "{calls:#?}");
    let gamma_binds: Vec<&String> = calls
        .iter()
        .filter(|c| c.starts_with("    fragment_bytes index=1 length=2048 fnv="))
        .collect();
    assert_eq!(gamma_binds.len(), 2, "{calls:#?}");
    assert_ne!(gamma_binds[0], gamma_binds[1], "{calls:#?}");

    // Retarget keeps the active gamma ramp.
    assert!(core.retarget(2));
    let _ = dxmt_fakes::take_calls(DEVICE);
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let retarget_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        retarget_calls.contains(gamma_binds[1]),
        "gamma LUT must survive retarget: {retarget_calls:#?}"
    );

    // Clearing the ramp stops binding buffer(1).
    core.set_gamma_ramp(None);
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let cleared_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !cleared_calls
            .iter()
            .any(|c| c.contains("fragment_bytes index=1 length=2048")),
        "{cleared_calls:#?}"
    );
}

/// HDR two-step EDR switches BT.2446 uniforms via polled headroom and preserves state on `resize`.
#[test]
fn hdr_two_step_edr_switching_and_resize_preservation() {
    use winemetal_sys::{
        Obj,
        wire::{
            WMT_PIXEL_FORMAT_BGRA8_UNORM, WMT_PIXEL_FORMAT_RGBA16_FLOAT,
            WMT_VIEW_POLL_FLAG_COLORSPACE_CHANGED, WMTEDRValue, WMTViewPollOut,
        },
    };

    use crate::rt::device::{CoreDevice, CoreOptions, queue_profile};

    const DEVICE: u64 = 0x487;
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { Obj::adopt(DEVICE) }.expect("a non-zero handle");
    let mut core = CoreDevice::with_options(mtl, queue_profile(), CoreOptions::HDR_ENABLE);
    core.attach(1, 64, 32, 1);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let has_layer_mutation = |calls: &[String]| {
        calls.iter().any(|c| {
            c.starts_with("MetalLayer_setProps")
                || c.starts_with("MetalLayer_setColorSpace")
                || c.starts_with("MetalLayer_getEDRValue")
        })
    };

    // Step 1: potential > 1.0, current == 1.0 -> Passthrough (no buffer(0)) on managed layer.
    dxmt_fakes::set_edr_value(
        DEVICE,
        Some(WMTEDRValue {
            maximum_edr_color_component_value: 1.0,
            maximum_potential_edr_color_component_value: 2.0,
        }),
    );
    dxmt_fakes::set_drawable_format(DEVICE, Some(WMT_PIXEL_FORMAT_RGBA16_FLOAT));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let step1 = dxmt_fakes::take_calls(DEVICE);
    assert!(!has_layer_mutation(&step1), "{step1:#?}");
    at_prefix(&step1, "WMTViewSyncAndPoll ");
    assert!(
        !step1
            .iter()
            .any(|c| c.contains("fragment_bytes index=0 length=16")),
        "{step1:#?}"
    );

    // Step 2: current == 2.0 -> encodes BT.2446 uniforms at buffer(0) without layer mutations.
    dxmt_fakes::set_edr_value(
        DEVICE,
        Some(WMTEDRValue {
            maximum_edr_color_component_value: 2.0,
            maximum_potential_edr_color_component_value: 2.0,
        }),
    );
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let step2 = dxmt_fakes::take_calls(DEVICE);
    assert!(!has_layer_mutation(&step2), "{step2:#?}");
    assert!(
        step2
            .iter()
            .any(|c| c.starts_with("    fragment_bytes index=0 length=16 fnv=")),
        "{step2:#?}"
    );

    // Resize syncs via WMTViewSyncAndPoll FORCE_REFRESH | SOURCE_EXTENT without MetalLayer_setProps.
    assert!(core.resize(128, 64, 1));
    let resize_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(!has_layer_mutation(&resize_calls), "{resize_calls:#?}");
    let expected_resize_flags = format!(
        "req_flags={:#x}",
        winemetal_sys::wire::WMT_VIEW_SYNC_FLAG_FORCE_REFRESH
            | winemetal_sys::wire::pack_source_extent(128, 64)
    );
    assert!(
        resize_calls
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains(&expected_resize_flags)),
        "{resize_calls:#?}"
    );

    // Step 3: potential drops to 1.0 with COLORSPACE_CHANGED -> cleanly returns to SDR.
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 0,
            drawable_height: 0,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_COLORSPACE_CHANGED,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    dxmt_fakes::set_edr_value(
        DEVICE,
        Some(WMTEDRValue {
            maximum_edr_color_component_value: 1.0,
            maximum_potential_edr_color_component_value: 1.0,
        }),
    );
    dxmt_fakes::set_drawable_format(DEVICE, Some(WMT_PIXEL_FORMAT_BGRA8_UNORM));
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let step3 = dxmt_fakes::take_calls(DEVICE);
    assert!(!has_layer_mutation(&step3), "{step3:#?}");
    assert!(
        !step3
            .iter()
            .any(|c| c.contains("fragment_bytes index=0 length=16")),
        "{step3:#?}"
    );

    dxmt_fakes::set_view_poll(DEVICE, None);
    dxmt_fakes::set_edr_value(DEVICE, None);
    dxmt_fakes::set_drawable_format(DEVICE, None);
}

/// `present_after` reaches `presentDrawableAfterMinimumDuration` and attaches presented event.
#[test]
fn present_after_and_display_sync_reach_layer_and_cmdbuf() {
    const DEVICE: u64 = 0x488;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    core.present(true, 1.0 / 30.0, 0.0, false);
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    at_prefix(&calls, "WMTViewSyncAndPoll ");
    assert!(
        !calls.iter().any(|c| c.starts_with("MetalLayer_setProps")),
        "managed layer must not emit MetalLayer_setProps: {calls:#?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("MTLDrawable_setPresentedEvent ") && c.contains("flags=0x1")),
        "{calls:#?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_presentDrawableAfterMinimumDuration after=")),
        "{calls:#?}"
    );
}

#[test]
fn next_paced_deadline_keeps_steady_cadence_without_drift_or_burst() {
    use std::time::{Duration, Instant};

    use super::next_paced_deadline;

    let start = Instant::now();
    let period = Duration::from_millis(16);
    assert_eq!(next_paced_deadline(None, start, period), start);

    let d1 = start + period;
    assert_eq!(
        next_paced_deadline(Some(start), start + Duration::from_millis(2), period),
        d1
    );

    let d2 = d1 + period;
    assert_eq!(
        next_paced_deadline(Some(d1), d1 + Duration::from_millis(3), period),
        d2
    );

    let slow = d2 + Duration::from_millis(40);
    assert_eq!(next_paced_deadline(Some(d2), slow, period), slow);
}

#[test]
fn cpu_pacing_holds_cap_across_presents() {
    use std::time::{Duration, Instant};

    const DEVICE: u64 = 0x489;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let start = Instant::now();
    for _ in 0..3 {
        core.present(true, 0.015, 0.015, false);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(25),
        "3 paced presents with cap_after=0.015s took {elapsed:?}"
    );
    core.drain();
}

/// Helper creating a `CoreDevice` on `dxmt-fakes` attached with separate render and drawable sizes.
fn scaled_core_on_fakes(
    device: u64,
    render: (u32, u32),
    drawable: (u32, u32),
) -> crate::rt::device::CoreDevice {
    // SAFETY: `device` is a unique fake device handle for this test.
    let mtl = unsafe { winemetal_sys::Obj::adopt(device) }.expect("a non-zero handle");
    let mut core = crate::rt::device::CoreDevice::new(mtl, crate::rt::device::queue_profile());
    core.attach_scaled(1, render.0, render.1, drawable.0, drawable.1, 1);
    core
}

#[test]
fn metalfx_spatial_scaler_engages_after_settled_presents() {
    use mtld3d_core::present::SETTLED_PRESENTS;

    const DEVICE: u64 = 0x48a;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut core = scaled_core_on_fakes(DEVICE, (320, 176), (640, 352));
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let ((), early_logs) = crate::rt::device::fixture::capture_logs(|| {
        for _ in 1..SETTLED_PRESENTS {
            core.present(true, 0.0, 0.0, false);
        }
        core.drain();
    });
    let early_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !early_calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newSpatialScaler")
                || c.starts_with("MTLCommandBuffer_encodeSpatialScale")),
        "scaler must not engage before {SETTLED_PRESENTS} settled frames: {early_calls:#?}"
    );
    assert!(
        !early_logs
            .iter()
            .any(|l| l.contains("MetalFX spatial scaler engaged")),
        "{early_logs:#?}"
    );

    let ((), engage_logs) = crate::rt::device::fixture::capture_logs(|| {
        core.present(true, 0.0, 0.0, false);
        core.drain();
    });
    let engage_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        engage_calls
            .iter()
            .any(|c| c == "MTLDevice_newSpatialScaler 320x176->640x352 fmt=80/80"),
        "{engage_calls:#?}"
    );
    assert!(
        engage_calls
            .iter()
            .any(|c| c.contains("size=640x352x1 array=1 bits=0x7")),
        "upscaled output texture must be BGRA8Unorm 640x352 with RT|READ|WRITE (bits=0x7): {engage_calls:#?}"
    );
    assert_eq!(
        engage_calls
            .iter()
            .filter(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale "))
            .count(),
        1,
        "{engage_calls:#?}"
    );
    assert!(
        engage_logs
            .iter()
            .any(|l| l == "d3d9 core: MetalFX spatial scaler engaged (320x176 -> 640x352)"),
        "{engage_logs:#?}"
    );

    // Frame 31 reuses the cached scaler without recreating it.
    let ((), reuse_logs) = crate::rt::device::fixture::capture_logs(|| {
        core.present(true, 0.0, 0.0, false);
        core.drain();
    });
    let reuse_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !reuse_calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newSpatialScaler")),
        "{reuse_calls:#?}"
    );
    assert_eq!(
        reuse_calls
            .iter()
            .filter(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale "))
            .count(),
        1,
        "{reuse_calls:#?}"
    );
    assert!(
        !reuse_logs
            .iter()
            .any(|l| l.contains("MetalFX spatial scaler engaged")),
        "{reuse_logs:#?}"
    );
}

#[test]
fn gamma_after_metalfx_runs_gamma_in_final_present_without_scratch() {
    use mtld3d_core::present::SETTLED_PRESENTS;

    const DEVICE: u64 = 0x48b;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dxmt_fakes::set_drawable_format(DEVICE, Some(80));
    dxmt_fakes::set_drawable_size(DEVICE, Some((640, 360)));

    let mut core = scaled_core_on_fakes(DEVICE, (320, 180), (640, 360));
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);
    for _ in 0..SETTLED_PRESENTS {
        core.present(true, 0.0, 0.0, false);
    }
    core.drain();
    let settled_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !settled_calls.iter().any(|c| c.contains(" size=320x180x1 ")),
        "no render-sized gamma scratch must ever be allocated: {settled_calls:#?}"
    );

    let mut lut = [0_u16; 1024];
    lut[0] = 777;
    core.set_gamma_ramp(Some(lut));
    core.present(true, 0.0, 0.0, false);
    core.drain();

    let calls = dxmt_fakes::take_calls(DEVICE);
    dxmt_fakes::set_drawable_format(DEVICE, None);
    dxmt_fakes::set_drawable_size(DEVICE, None);

    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newTexture ") && c.contains(" size=320x180x1 ")),
        "post-upscale gamma must allocate no render-sized scratch texture: {calls:#?}"
    );
    let upscale_idx = calls
        .iter()
        .position(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale "))
        .unwrap_or_else(|| panic!("expected MetalFX spatial scale: {calls:#?}"));
    let gamma_bytes_positions: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("    fragment_bytes index=1 length=2048 fnv="))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        gamma_bytes_positions.len(),
        1,
        "gamma LUT must run once on the final present: {calls:#?}"
    );
    assert!(
        gamma_bytes_positions[0] > upscale_idx,
        "post-upscale gamma must encode in final present after encodeSpatialScale: {calls:#?}"
    );
}

#[test]
fn mixed_axis_shrink_never_engages_metalfx() {
    use mtld3d_core::present::SETTLED_PRESENTS;

    const DEVICE: u64 = 0x48c;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut core = scaled_core_on_fakes(DEVICE, (640, 540), (960, 360));
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    for _ in 0..=SETTLED_PRESENTS {
        core.present(true, 0.0, 0.0, false);
    }
    core.drain();
    let calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newSpatialScaler")
                || c.starts_with("MTLCommandBuffer_encodeSpatialScale")),
        "{calls:#?}"
    );
    at(&calls, "MTLCommandBuffer_presentDrawable");
}

#[test]
fn metalfx_unsupported_or_creation_failure_falls_back_cleanly() {
    use mtld3d_core::present::SETTLED_PRESENTS;

    const DEVICE_UNSUPPORTED: u64 = 0x48d;
    const DEVICE_FAIL: u64 = 0x48e;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    dxmt_fakes::set_spatial_scaler_supported(DEVICE_UNSUPPORTED, false);
    let mut unsupported = scaled_core_on_fakes(DEVICE_UNSUPPORTED, (320, 180), (640, 360));
    unsupported.drain();
    let _ = dxmt_fakes::take_calls(DEVICE_UNSUPPORTED);
    for _ in 0..=SETTLED_PRESENTS {
        unsupported.present(true, 0.0, 0.0, false);
    }
    unsupported.drain();
    let calls = dxmt_fakes::take_calls(DEVICE_UNSUPPORTED);
    dxmt_fakes::set_spatial_scaler_supported(DEVICE_UNSUPPORTED, true);
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newSpatialScaler")
                || c.starts_with("MTLCommandBuffer_encodeSpatialScale")),
        "{calls:#?}"
    );

    dxmt_fakes::set_spatial_scaler_fail(DEVICE_FAIL, true);
    let mut failing = scaled_core_on_fakes(DEVICE_FAIL, (320, 180), (640, 360));
    failing.drain();
    let _ = dxmt_fakes::take_calls(DEVICE_FAIL);
    let ((), logs) = crate::rt::device::fixture::capture_logs(|| {
        for _ in 0..SETTLED_PRESENTS {
            failing.present(true, 0.0, 0.0, false);
        }
        assert!(matches!(
            failing.upscale,
            Some(super::UpscaleCache::Unavailable {
                src: (320, 180),
                dst: (640, 360),
            })
        ));
        // Clear the fake failure before frames 31 and 32: negative cache must skip recreation.
        dxmt_fakes::set_spatial_scaler_fail(DEVICE_FAIL, false);
        for _ in 0..2 {
            failing.present(true, 0.0, 0.0, false);
        }
        failing.drain();
    });
    let fail_calls = dxmt_fakes::take_calls(DEVICE_FAIL);
    assert!(
        !fail_calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newSpatialScaler")
                || c.starts_with("MTLCommandBuffer_encodeSpatialScale")),
        "negative cache must prevent scaler recreation on frames 31/32: {fail_calls:#?}"
    );
    assert!(matches!(
        failing.upscale,
        Some(super::UpscaleCache::Unavailable {
            src: (320, 180),
            dst: (640, 360),
        })
    ));
    let warn_count = logs
        .iter()
        .filter(|l| l.contains("MetalFX spatial scaler unavailable"))
        .count();
    assert_eq!(warn_count, 1, "{logs:#?}");
    assert!(
        !logs
            .iter()
            .any(|l| l.contains("does not build") || l.contains("nothing presents")),
        "{logs:#?}"
    );
}

#[test]
fn resize_and_retarget_drop_scaler_and_reset_settle_count() {
    use mtld3d_core::present::SETTLED_PRESENTS;

    const DEVICE: u64 = 0x48f;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut core = scaled_core_on_fakes(DEVICE, (320, 180), (640, 360));
    for _ in 0..SETTLED_PRESENTS {
        core.present(true, 0.0, 0.0, false);
    }
    core.drain();
    let initial = dxmt_fakes::take_calls(DEVICE);
    assert!(
        initial
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale "))
    );

    assert!(core.resize_scaled(320, 180, 640, 360, 1));
    assert!(core.upscale.is_none());
    let _ = dxmt_fakes::take_calls(DEVICE);
    for _ in 1..SETTLED_PRESENTS {
        core.present(true, 0.0, 0.0, false);
    }
    core.drain();
    let pre_settle_resize = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !pre_settle_resize
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale ")),
        "{pre_settle_resize:#?}"
    );
    core.present(true, 0.0, 0.0, false);
    core.drain();
    let settled_resize = dxmt_fakes::take_calls(DEVICE);
    assert!(
        settled_resize
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale ")),
        "{settled_resize:#?}"
    );

    assert!(core.retarget(2));
    assert!(core.upscale.is_none());
    let _ = dxmt_fakes::take_calls(DEVICE);
    for _ in 1..SETTLED_PRESENTS {
        core.present(true, 0.0, 0.0, false);
    }
    core.drain();
    let pre_settle_retarget = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !pre_settle_retarget
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale ")),
        "{pre_settle_retarget:#?}"
    );
    core.present(true, 0.0, 0.0, false);
    core.drain();
    let settled_retarget = dxmt_fakes::take_calls(DEVICE);
    assert!(
        settled_retarget
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_encodeSpatialScale ")),
        "{settled_retarget:#?}"
    );
}

#[test]
fn scaled_backbuffer_read_and_write_presented_round_trip() {
    const DEVICE: u64 = 0x490;
    let mut core = scaled_core_on_fakes(DEVICE, (32, 16), (64, 32));
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let logical_rect = texels(0, 0, 64, 32);
    let src = vec![0xaa_u8; 64 * 32 * 4];
    assert!(core.write_presented(logical_rect, &src, 64 * 4));
    core.drain();
    let write_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        write_calls
            .iter()
            .any(|c| c.contains("blit copy_to_texture ") && c.contains("size=64x32x1")),
        "{write_calls:#?}"
    );
    assert!(
        write_calls
            .iter()
            .any(|c| c == "MTLCommandBuffer_renderCommandEncoder"),
        "scaled write_presented must resample via StretchQuad render pass: {write_calls:#?}"
    );

    let mut dst = vec![0_u8; 64 * 32 * 4];
    assert!(core.read_presented(logical_rect, &mut dst, 64 * 4));
    core.drain();
    let read_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        read_calls
            .iter()
            .any(|c| c == "MTLCommandBuffer_renderCommandEncoder"),
        "scaled read_presented must stretch to logical scratch before read_rect: {read_calls:#?}"
    );
    assert!(
        read_calls
            .iter()
            .any(|c| c.trim_start().starts_with("copy_to_buffer ") && c.contains("size=64x32 ")),
        "{read_calls:#?}"
    );
}

/// View attach, poll (`panel_max_hz` / EDR / scale / cursor), and retire PARK lifecycle.
#[test]
fn metal_view_attach_poll_retire_lifecycle_and_panel_max_hz_pacing() {
    use mtld3d_types::D3DPRESENT_INTERVAL_ONE;
    use winemetal_sys::{
        Obj,
        wire::{
            WMT_VIEW_POLL_FLAG_HDR_ACTIVE, WMT_VIEW_POLL_FLAG_SOFTWARE_CURSOR_ACTIVE,
            WMTViewPollOut,
        },
    };

    use crate::rt::device::{CoreDevice, CoreOptions, queue_profile};

    const DEVICE: u64 = 0x491;
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { Obj::adopt(DEVICE) }.expect("a non-zero handle");
    let opts = CoreOptions::HDR_ENABLE
        | CoreOptions::COLOR_SPACE_ACCURATE
        | CoreOptions::SOFTWARE_CURSOR_ON;
    let mut core = CoreDevice::with_options(mtl, queue_profile(), opts);
    core.attach(1, 64, 32, 1);
    core.drain();
    let attach_calls = dxmt_fakes::take_calls(DEVICE);
    at_prefix(&attach_calls, "WMTAttachMetalView ");
    assert!(
        !attach_calls.iter().any(|c| {
            c.starts_with("MetalLayer_setProps")
                || c.starts_with("MetalLayer_setColorSpace")
                || c.starts_with("MetalLayer_getEDRValue")
        }),
        "{attach_calls:#?}"
    );

    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 2,
            edr_current: 2.5,
            edr_potential: 2.5,
            panel_max_hz: 120,
            flags: WMT_VIEW_POLL_FLAG_HDR_ACTIVE | WMT_VIEW_POLL_FLAG_SOFTWARE_CURSOR_ACTIVE,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present_paced(true, D3DPRESENT_INTERVAL_ONE, 60, 0, 0);
    core.drain();
    let present_calls = dxmt_fakes::take_calls(DEVICE);
    assert_eq!(core.backing_scale(), 2);
    assert!(core.software_cursor_active());
    assert!(
        present_calls
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains("hz=120")),
        "{present_calls:#?}"
    );
    assert!(
        present_calls
            .iter()
            .any(|c| c.starts_with("    fragment_bytes index=0 length=16 fnv=")),
        "polled EDR headroom must drive BT.2446 uniforms: {present_calls:#?}"
    );
    let expected_after = format!(
        "MTLCommandBuffer_presentDrawableAfterMinimumDuration after={}",
        1.0 / 120.0
    );
    at(&present_calls, &expected_after);
    assert!(
        present_calls
            .iter()
            .any(|c| c.starts_with("MTLDrawable_setPresentedEvent ")
                && c.contains("value=1 flags=0x1")),
        "{present_calls:#?}"
    );

    drop(core);
    let drop_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        drop_calls
            .iter()
            .any(|c| c.starts_with("WMTRetireMetalView ") && c.contains("flags=0x1")),
        "drop must retire Metal view with PARK flag: {drop_calls:#?}"
    );
    dxmt_fakes::set_view_poll(DEVICE, None);
}

/// `OCCLUDED` skips drawables unless overridden; `DISPLAYS_NOTHING` keeps presenting drawables.
#[test]
fn occluded_skips_drawable_while_displays_nothing_keeps_presenting_with_event() {
    use winemetal_sys::{
        Obj,
        wire::{WMT_VIEW_POLL_FLAG_DISPLAYS_NOTHING, WMT_VIEW_POLL_FLAG_OCCLUDED, WMTViewPollOut},
    };

    use crate::rt::device::{CoreDevice, CoreOptions, queue_profile};

    const DEVICE: u64 = 0x492;
    const DEVICE_OVR: u64 = 0x493;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    // 1. OCCLUDED skips drawable acquisition and presented event.
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_OCCLUDED,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.clear(0, [0.0, 0.0, 0.0, 1.0], false);
    core.present(true, 0.0, 0.0, true);
    core.drain();
    let occ_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !occ_calls
            .iter()
            .any(|c| c.starts_with("MetalLayer_nextDrawable")
                || c.starts_with("MTLDrawable_setPresentedEvent")
                || c.starts_with("MTLCommandBuffer_presentDrawable")),
        "OCCLUDED must skip drawable acquisition: {occ_calls:#?}"
    );

    // 2. DISPLAYS_NOTHING keeps acquiring and presenting drawables with slot 163 attached.
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_DISPLAYS_NOTHING,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present(true, 0.001, 0.0, false);
    core.present(true, 0.001, 0.0, false);
    core.drain();
    let dn_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        dn_calls
            .iter()
            .any(|c| c.starts_with("MTLDrawable_setPresentedEvent ")
                && c.contains("value=1 flags=0x1")),
        "DISPLAYS_NOTHING must keep acquiring drawables with presented event: {dn_calls:#?}"
    );
    assert!(
        dn_calls
            .iter()
            .any(|c| c.starts_with("MTLDrawable_setPresentedEvent ")
                && c.contains("value=2 flags=0x1")),
        "monotonic presented_value must advance across DISPLAYS_NOTHING presents: {dn_calls:#?}"
    );
    assert!(
        dn_calls
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_presentDrawableAfterMinimumDuration ")),
        "{dn_calls:#?}"
    );
    dxmt_fakes::set_view_poll(DEVICE, None);

    // 3. CoreOptions::PRESENT_OCCLUDED overrides OCCLUDED skip.
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { Obj::adopt(DEVICE_OVR) }.expect("a non-zero handle");
    let mut override_core =
        CoreDevice::with_options(mtl, queue_profile(), CoreOptions::PRESENT_OCCLUDED);
    override_core.attach(1, 64, 32, 1);
    override_core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE_OVR);
    dxmt_fakes::set_view_poll(
        DEVICE_OVR,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_OCCLUDED,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    override_core.present(true, 0.0, 0.0, true);
    override_core.drain();
    let ovr_calls = dxmt_fakes::take_calls(DEVICE_OVR);
    assert!(
        ovr_calls
            .iter()
            .any(|c| c.starts_with("MTLDrawable_setPresentedEvent ")),
        "PRESENT_OCCLUDED must override OCCLUDED skip: {ovr_calls:#?}"
    );
    dxmt_fakes::set_view_poll(DEVICE_OVR, None);
}

/// Zero `nextDrawable` signals shared event directly; dirty surface and cursor overlay propagate.
#[test]
fn presented_event_signals_directly_when_next_drawable_is_zero_and_overlay_syncs() {
    use winemetal_sys::wire::{
        WMT_CLIENT_SURFACE_REASON_CLIENT_AREA_CHANGED, WMT_CURSOR_OVERLAY_FLAG_VISIBLE,
        WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY, WMTViewPollOut,
    };

    use super::CursorOverlayUpdate;

    const DEVICE: u64 = 0x494;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    dxmt_fakes::set_next_drawable_zero(DEVICE, true);
    core.present(true, 0.0, 0.0, true);
    core.drain();
    dxmt_fakes::set_next_drawable_zero(DEVICE, false);
    let zero_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        zero_calls.iter().any(|c| {
            c.starts_with("MTLDrawable_setPresentedEvent drawable=#0 ")
                && c.contains("view=#")
                && c.contains("event=#")
                && c.contains("value=1")
        }),
        "zero nextDrawable must still call slot 163 with drawable=0: {zero_calls:#?}"
    );
    assert!(
        !zero_calls
            .iter()
            .any(|c| c.starts_with("MTLCommandBuffer_presentDrawable")),
        "{zero_calls:#?}"
    );

    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present_paced(
        true,
        0,
        60,
        0,
        WMT_CLIENT_SURFACE_REASON_CLIENT_AREA_CHANGED,
    );
    core.drain();
    let cs_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        cs_calls
            .iter()
            .any(|c| c.starts_with("WMTPresentClientSurface ") && c.contains("reasons=0x3")),
        "CLIENT_SURFACE_DIRTY must trigger WMTPresentClientSurface: {cs_calls:#?}"
    );
    dxmt_fakes::set_view_poll(DEVICE, None);

    let mut lut = [0_u16; 1024];
    lut[1] = 0x1234;
    core.set_gamma_ramp(Some(lut));
    assert!(
        core.overlay_sink()
            .set_cursor_overlay(&CursorOverlayUpdate {
                flags: WMT_CURSOR_OVERLAY_FLAG_VISIBLE,
                width: 0,
                height: 0,
                x_hotspot: 0,
                y_hotspot: 0,
                scale: 1,
                pixels: None,
            })
    );
    let overlay_calls = dxmt_fakes::take_calls(DEVICE);
    at_prefix(&overlay_calls, "WMTSetCursorOverlay ");
}

/// `WMTPresentClientSurface` defers `ATTACHED` until after the first committed present.
#[test]
fn first_frame_attached_reason_defers_until_first_present_commit() {
    use winemetal_sys::{
        Obj,
        wire::{
            WMT_CLIENT_SURFACE_REASON_ATTACHED, WMT_CLIENT_SURFACE_REASON_CLIENT_AREA_CHANGED,
            WMT_CLIENT_SURFACE_REASON_VIEW_HIDDEN, WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY,
            WMT_VIEW_POLL_FLAG_OCCLUDED, WMTViewPollOut,
        },
    };

    use crate::rt::device::{CoreDevice, queue_profile};

    const DEVICE: u64 = 0x495;
    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { Obj::adopt(DEVICE) }.expect("a non-zero handle");
    let mut core = CoreDevice::new(mtl, queue_profile());
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.attach(1, 64, 32, 1);
    core.drain();
    let attach_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !attach_calls
            .iter()
            .any(|c| c.starts_with("WMTPresentClientSurface ")),
        "open_window must not eagerly call WMTPresentClientSurface: {attach_calls:#?}"
    );

    // Hidden/occluded presents with DIRTY + extra reasons suppress WMTPresentClientSurface
    // while first_frame_present_pending is still true.
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_OCCLUDED | WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present_paced(
        false,
        0,
        60,
        0,
        WMT_CLIENT_SURFACE_REASON_CLIENT_AREA_CHANGED,
    );
    core.present_paced(
        true,
        0,
        60,
        0,
        WMT_CLIENT_SURFACE_REASON_CLIENT_AREA_CHANGED,
    );
    core.drain();
    let hidden_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !hidden_calls
            .iter()
            .any(|c| c.starts_with("WMTPresentClientSurface ")),
        "hidden/occluded pre-frame presents must suppress WMTPresentClientSurface: {hidden_calls:#?}"
    );

    // First visible present emits ATTACHED after commit (and DIRTY -> VIEW_HIDDEN if polled).
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 64,
            drawable_height: 32,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: WMT_VIEW_POLL_FLAG_CLIENT_SURFACE_DIRTY,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present_paced(true, 0, 60, 0, 0);
    core.drain();
    dxmt_fakes::set_view_poll(DEVICE, None);
    let first_calls = dxmt_fakes::take_calls(DEVICE);
    let commit_idx = at(&first_calls, "MTLCommandBuffer_commit");
    let expected_reasons = format!(
        "reasons={:#x}",
        WMT_CLIENT_SURFACE_REASON_ATTACHED | WMT_CLIENT_SURFACE_REASON_VIEW_HIDDEN
    );
    let cs_idx = first_calls
        .iter()
        .position(|c| c.starts_with("WMTPresentClientSurface ") && c.contains(&expected_reasons))
        .unwrap_or_else(|| {
            panic!("expected {expected_reasons} after first committed frame: {first_calls:#?}")
        });
    assert!(
        cs_idx > commit_idx,
        "WMTPresentClientSurface must follow commit: {first_calls:#?}"
    );

    // Second visible present never sends ATTACHED again.
    core.present_paced(true, 0, 60, 0, 0);
    core.drain();
    let second_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        !second_calls
            .iter()
            .any(|c| c.starts_with("WMTPresentClientSurface ")),
        "ATTACHED must only fire once per attached view: {second_calls:#?}"
    );
}

/// Scaled attach/resize track render source extent and pack `SOURCE_EXTENT` only on changes.
#[test]
fn scaled_attach_and_resize_send_source_extent_to_winemetal() {
    use winemetal_sys::wire::{WMT_VIEW_SYNC_FLAG_FORCE_REFRESH, pack_source_extent};

    const DEVICE: u64 = 0x496;
    let _guard = crate::rt::device::fixture::FAKE_GLOBAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut core = scaled_core_on_fakes(DEVICE, (320, 180), (640, 360));
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    // Same source extent (320x180) with new drawable size sends FORCE_REFRESH only.
    assert!(core.resize_scaled(320, 180, 960, 540, 1));
    let same_src = dxmt_fakes::take_calls(DEVICE);
    assert!(
        same_src
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains("req_flags=0x1 ")),
        "unchanged source extent must send FORCE_REFRESH only: {same_src:#?}"
    );

    // New source extent (640x360) packs SOURCE_EXTENT alongside FORCE_REFRESH.
    assert!(core.resize_scaled(640, 360, 1280, 720, 1));
    let changed_src = dxmt_fakes::take_calls(DEVICE);
    let expected = format!(
        "req_flags={:#x} ",
        WMT_VIEW_SYNC_FLAG_FORCE_REFRESH | pack_source_extent(640, 360)
    );
    assert!(
        changed_src
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains(&expected)),
        "changed source extent must send {expected}: {changed_src:#?}"
    );
}

/// `present_paced_from` presents single-sample and MSAA targets and syncs their extent.
#[test]
fn present_paced_from_presents_additional_single_and_msaa_targets() {
    use mtld3d_core::ids::TextureId;
    use winemetal_sys::wire::{
        WMT_CLIENT_SURFACE_REASON_ATTACHED, WMT_PIXEL_FORMAT_BGRA8_UNORM,
        WMT_PIXEL_FORMAT_BGRA8_UNORM_S_RGB, WMT_VIEW_SYNC_FLAG_FORCE_REFRESH, pack_source_extent,
    };

    use crate::rt::device::{CoreTextureDesc, CoreTextureFlags, TargetRef, TextureKind};

    const DEVICE: u64 = 0x497;
    let mut core = core_on_fakes(DEVICE);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    let single_id = TextureId::new_unique();
    core.texture_create(
        single_id,
        &CoreTextureDesc {
            pixel_format: WMT_PIXEL_FORMAT_BGRA8_UNORM,
            kind: TextureKind::Tex2d,
            width: 128,
            height: 64,
            depth: 1,
            levels: 1,
            flags: CoreTextureFlags::RENDER_TARGET,
            srgb_format: 0,
            block: (1, 1, 4),
            samples: 1,
        },
    );
    core.drain();
    let create_single = dxmt_fakes::take_calls(DEVICE);
    let single_tex = textures_made(&create_single)
        .into_iter()
        .next()
        .expect("single-sample target texture allocated");

    let single_ref = TargetRef::Texture {
        id: single_id,
        level: 0,
        face: None,
    };
    core.present_paced_from(true, 0, 60, 0, 0, single_ref);
    core.drain();
    let single_calls = dxmt_fakes::take_calls(DEVICE);
    let expected_single_flags = format!(
        "req_flags={:#x} ",
        WMT_VIEW_SYNC_FLAG_FORCE_REFRESH | pack_source_extent(128, 64)
    );
    assert!(
        single_calls
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains(&expected_single_flags)),
        "{single_calls:#?}"
    );
    let fragment_tex = winemetal_sys::wire::WMT_RENDER_COMMAND_SET_FRAGMENT_TEXTURE;
    let sampled_single = format!("  render {fragment_tex} texture={single_tex} index=0");
    assert!(
        single_calls.iter().any(|c| c == &sampled_single),
        "present pass must sample single-sample additional target {single_tex}: {single_calls:#?}"
    );
    let attached_reason = format!("reasons={WMT_CLIENT_SURFACE_REASON_ATTACHED:#x}");
    assert!(
        single_calls
            .iter()
            .any(|c| c.starts_with("WMTPresentClientSurface ") && c.contains(&attached_reason)),
        "first submitted frame via present_paced_from must emit ATTACHED: {single_calls:#?}"
    );

    let msaa_id = TextureId::new_unique();
    core.texture_create(
        msaa_id,
        &CoreTextureDesc {
            pixel_format: WMT_PIXEL_FORMAT_BGRA8_UNORM,
            kind: TextureKind::Tex2d,
            width: 96,
            height: 48,
            depth: 1,
            levels: 1,
            flags: CoreTextureFlags::RENDER_TARGET | CoreTextureFlags::VIEW_TWINS,
            srgb_format: WMT_PIXEL_FORMAT_BGRA8_UNORM_S_RGB,
            block: (1, 1, 4),
            samples: 4,
        },
    );
    let msaa_ref = TargetRef::Texture {
        id: msaa_id,
        level: 0,
        face: None,
    };
    assert!(core.set_target(msaa_ref));
    core.clear(0, [0.25, 0.5, 0.75, 1.0], false);
    core.drain();
    let _ = dxmt_fakes::take_calls(DEVICE);

    core.present_paced_from(true, 0, 60, 0, 0, msaa_ref);
    core.drain();
    let msaa_calls = dxmt_fakes::take_calls(DEVICE);
    let expected_msaa_flags = format!(
        "req_flags={:#x} ",
        WMT_VIEW_SYNC_FLAG_FORCE_REFRESH | pack_source_extent(96, 48)
    );
    assert!(
        msaa_calls
            .iter()
            .any(|c| c.starts_with("WMTViewSyncAndPoll ") && c.contains(&expected_msaa_flags)),
        "{msaa_calls:#?}"
    );
    let resolve_tex = textures_made(&msaa_calls)
        .into_iter()
        .next()
        .expect("single-sample resolve texture allocated for 4x MSAA target");
    assert!(
        msaa_calls
            .iter()
            .any(|c| c.starts_with("MTLDevice_newTexture ") && c.contains(" size=96x48x1 ")),
        "{msaa_calls:#?}"
    );
    let sampled_resolve = format!("  render {fragment_tex} texture={resolve_tex} index=0");
    assert!(
        msaa_calls.iter().any(|c| c == &sampled_resolve),
        "present pass must sample resolved single-sample texture {resolve_tex}: {msaa_calls:#?}"
    );

    // Second MSAA present reuses the cached single-sample resolve texture on Window.
    core.present_paced_from(true, 0, 60, 0, 0, msaa_ref);
    core.drain();
    let msaa_reuse_calls = dxmt_fakes::take_calls(DEVICE);
    assert!(
        textures_made(&msaa_reuse_calls).is_empty(),
        "cached MSAA resolve texture must be reused without reallocating: {msaa_reuse_calls:#?}"
    );
    assert!(
        msaa_reuse_calls.iter().any(|c| c == &sampled_resolve),
        "reused resolve texture {resolve_tex} must be sampled on second present: {msaa_reuse_calls:#?}"
    );
}

/// `attach_with_screen` reads `screen_sizes` for panel-fit scaling, and polls update it.
#[test]
fn attach_with_screen_picks_panel_fit_and_poll_updates_screen_sizes() {
    use mtld3d_core::render_scale::{BackBufferScale, RenderScale};
    use mtld3d_shared::render_size::ScreenSizes;
    use winemetal_sys::{Obj, wire::WMTViewPollOut};

    use crate::rt::device::{CoreDevice, queue_profile};

    const DEVICE: u64 = 0x496;
    let initial_sizes = ScreenSizes {
        panel: Some((2560, 1664)),
        backing: Some((2940, 1912)),
    }
    .pack();
    let updated_sizes = ScreenSizes {
        panel: Some((3840, 2160)),
        backing: Some((3840, 2160)),
    }
    .pack();

    // SAFETY: a made-up handle, which only the fakes see.
    let mtl = unsafe { Obj::adopt(DEVICE) }.expect("a non-zero handle");
    let mut core = CoreDevice::new(mtl, queue_profile());
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 2560,
            drawable_height: 1664,
            backing_scale: 2,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: 0,
            reserved: 0,
            screen_sizes: initial_sizes,
        }),
    );

    let mut back_buffer_scale = BackBufferScale::new(RenderScale::IDENTITY, true);
    let mut resolved = RenderScale::IDENTITY;
    core.attach_with_screen(1, 2940, 1912, 1, |screen_sizes| {
        let sizes = ScreenSizes::unpack(screen_sizes);
        back_buffer_scale.set_screen(sizes.panel, sizes.backing);
        resolved = back_buffer_scale.for_back_buffer((2940, 1912));
        let (rw, rh) = resolved.size((2940, 1912));
        (resolved, rw, rh)
    });
    assert_eq!(core.screen_sizes(), initial_sizes);
    assert_eq!(core.back_buffer_scale(), resolved);
    assert_eq!(resolved.size((2940, 1912)), (2560, 1664));
    assert_eq!(core.target_size(), Some((2560, 1664)));

    // Polling a zero screen_sizes preserves the last published sizes; non-zero updates them.
    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 2560,
            drawable_height: 1664,
            backing_scale: 2,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: 0,
            reserved: 0,
            screen_sizes: 0,
        }),
    );
    core.present_paced(true, 0, 60, 0, 0);
    assert_eq!(core.screen_sizes(), initial_sizes);

    dxmt_fakes::set_view_poll(
        DEVICE,
        Some(WMTViewPollOut {
            drawable_width: 2940,
            drawable_height: 1912,
            backing_scale: 1,
            edr_current: 1.0,
            edr_potential: 1.0,
            panel_max_hz: 60,
            flags: 0,
            reserved: 0,
            screen_sizes: updated_sizes,
        }),
    );
    core.present_paced(true, 0, 60, 0, 0);
    assert_eq!(core.screen_sizes(), updated_sizes);
    assert!(back_buffer_scale.follow_published(core.screen_sizes()));
    assert!(
        back_buffer_scale
            .for_back_buffer((2940, 1912))
            .is_identity()
    );
    dxmt_fakes::set_view_poll(DEVICE, None);
}
