//! Unit tests for the present-interval to layer-pacing mapping.
//!
//! Every interval D3D9 names but `IMMEDIATE` asks for vsync, and a bit pattern that names
//! none takes the `Fallthrough` arm, which still takes `ONE`'s pacing but asks the caller
//! to warn. The polarity assertions guard `enabled()`, where flipping a single arm would
//! silently drop vsync for a whole class of intervals. The ceiling tests pin how a divided
//! interval, the mode's refresh rate and `present.maxFps` fold into one number. The mode-rate
//! tests pin which fullscreen request names a rate and that only a vsync interval hands it on.

use mtld3d_types::{
    D3DPRESENT_INTERVAL_DEFAULT, D3DPRESENT_INTERVAL_FOUR, D3DPRESENT_INTERVAL_IMMEDIATE,
    D3DPRESENT_INTERVAL_ONE, D3DPRESENT_INTERVAL_THREE, D3DPRESENT_INTERVAL_TWO,
};

use super::{
    DisplaySync, EMPTY_CLIENT_BACK_BUFFER_EXTENT, LayerPacing, display_sync_for, effective_max_fps,
    interval_divisor, intervals_pace_alike, layer_pacing_for, mode_rate_left_to_the_panel,
    mode_refresh_periods, queued_pacing, requested_mode_rate,
};

const fn pacing(display_sync: bool, max_fps: u32) -> LayerPacing {
    paced_mode(display_sync, max_fps, 0)
}

const fn paced_mode(display_sync: bool, max_fps: u32, mode_hz: u32) -> LayerPacing {
    LayerPacing {
        display_sync,
        max_fps,
        mode_hz,
    }
}

#[test]
fn empty_client_back_buffer_extent_is_non_zero() {
    assert_eq!(EMPTY_CLIENT_BACK_BUFFER_EXTENT, 8);
}

#[test]
fn intervals_pace_alike_when_the_layer_could_not_tell_them_apart() {
    assert!(intervals_pace_alike(
        D3DPRESENT_INTERVAL_DEFAULT,
        D3DPRESENT_INTERVAL_ONE
    ));
    assert!(intervals_pace_alike(D3DPRESENT_INTERVAL_ONE, 0x1234));
    assert!(intervals_pace_alike(
        D3DPRESENT_INTERVAL_TWO,
        D3DPRESENT_INTERVAL_TWO
    ));
    assert!(!intervals_pace_alike(
        D3DPRESENT_INTERVAL_DEFAULT,
        D3DPRESENT_INTERVAL_IMMEDIATE
    ));
    assert!(!intervals_pace_alike(
        D3DPRESENT_INTERVAL_ONE,
        D3DPRESENT_INTERVAL_TWO
    ));
    assert!(!intervals_pace_alike(
        D3DPRESENT_INTERVAL_THREE,
        D3DPRESENT_INTERVAL_FOUR
    ));
}

#[test]
fn default_and_one_enable_vsync() {
    assert_eq!(
        display_sync_for(D3DPRESENT_INTERVAL_DEFAULT),
        DisplaySync::On
    );
    assert_eq!(display_sync_for(D3DPRESENT_INTERVAL_ONE), DisplaySync::On);
}

#[test]
fn immediate_disables_vsync() {
    assert_eq!(
        display_sync_for(D3DPRESENT_INTERVAL_IMMEDIATE),
        DisplaySync::Off
    );
}

#[test]
fn divided_intervals_enable_vsync_without_a_warning() {
    assert_eq!(display_sync_for(D3DPRESENT_INTERVAL_TWO), DisplaySync::On);
    assert_eq!(display_sync_for(D3DPRESENT_INTERVAL_THREE), DisplaySync::On);
    assert_eq!(display_sync_for(D3DPRESENT_INTERVAL_FOUR), DisplaySync::On);
}

#[test]
fn unknown_bits_fall_through() {
    assert_eq!(display_sync_for(0x1234_5678), DisplaySync::Fallthrough);
    assert!(display_sync_for(0x1234_5678).enabled());
    // Two interval bits at once name no interval.
    assert_eq!(
        display_sync_for(D3DPRESENT_INTERVAL_ONE | D3DPRESENT_INTERVAL_TWO),
        DisplaySync::Fallthrough
    );
}

#[test]
fn enabled_polarity() {
    assert!(DisplaySync::On.enabled());
    assert!(!DisplaySync::Off.enabled());
    assert!(DisplaySync::Fallthrough.enabled());
}

#[test]
fn the_divisor_is_the_interval_count_not_its_bit_value() {
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_DEFAULT), 1);
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_ONE), 1);
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_TWO), 2);
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_THREE), 3);
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_FOUR), 4);
    assert_eq!(interval_divisor(D3DPRESENT_INTERVAL_IMMEDIATE), 1);
    assert_eq!(interval_divisor(0x1234_5678), 1);
}

#[test]
fn a_divided_interval_is_a_ceiling_of_the_refresh_rate_over_n() {
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 60, 0), 30);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_THREE, 60, 0), 20);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_FOUR, 60, 0), 15);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 120, 0), 60);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_THREE, 120, 0), 40);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_FOUR, 120, 0), 30);
}

#[test]
fn a_fractional_quotient_rounds_up() {
    // 75 / 2 = 37.5: a 38 Hz ceiling is a minimum duration just under two
    // refresh periods, so the present lands on the second one.
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 75, 0), 38);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_FOUR, 75, 0), 19);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_THREE, 144, 0), 48);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_FOUR, 1, 0), 1);
}

#[test]
fn the_lower_of_the_interval_and_the_configured_ceiling_wins() {
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 60, 24), 24);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 60, 30), 30);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 60, 144), 30);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_FOUR, 120, 60), 30);
}

#[test]
fn an_undivided_interval_leaves_the_configured_ceiling_alone() {
    for interval in [
        D3DPRESENT_INTERVAL_DEFAULT,
        D3DPRESENT_INTERVAL_ONE,
        D3DPRESENT_INTERVAL_IMMEDIATE,
        0x1234_5678,
    ] {
        assert_eq!(effective_max_fps(interval, 60, 0), 0);
        assert_eq!(effective_max_fps(interval, 60, 45), 45);
        assert_eq!(effective_max_fps(interval, 0, 45), 45);
    }
}

#[test]
fn a_fullscreen_request_names_its_refresh_rate() {
    let mut pp = present_params(mtld3d_types::D3DSWAPEFFECT_DISCARD, 1);
    pp.windowed = 0;
    for hz in [60, 59] {
        pp.full_screen_refresh_rate_in_hz = hz;
        assert_eq!(requested_mode_rate(&pp), hz, "rate {hz}");
    }
}

#[test]
fn a_default_rate_names_no_rate() {
    let mut pp = present_params(mtld3d_types::D3DSWAPEFFECT_DISCARD, 1);
    pp.windowed = 0;
    for hz in [0, 1] {
        pp.full_screen_refresh_rate_in_hz = hz;
        assert_eq!(requested_mode_rate(&pp), 0, "rate {hz}");
    }
}

#[test]
fn a_windowed_device_names_no_rate() {
    let mut pp = present_params(mtld3d_types::D3DSWAPEFFECT_DISCARD, 1);
    pp.full_screen_refresh_rate_in_hz = 60;
    assert_eq!(requested_mode_rate(&pp), 0);
}

#[test]
fn an_unknown_refresh_rate_divides_nothing() {
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 0, 0), 0);
    assert_eq!(effective_max_fps(D3DPRESENT_INTERVAL_TWO, 0, 50), 50);
}

#[test]
fn layer_pacing_pairs_the_vsync_request_with_the_ceiling() {
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_DEFAULT, 60, 0, 0),
        pacing(true, 0)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_ONE, 60, 90, 0),
        pacing(true, 90)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_TWO, 60, 0, 0),
        pacing(true, 30)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_THREE, 60, 0, 0),
        pacing(true, 20)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_FOUR, 60, 10, 0),
        pacing(true, 10)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_IMMEDIATE, 60, 0, 0),
        pacing(false, 0)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_IMMEDIATE, 60, 72, 0),
        pacing(false, 72)
    );
}

#[test]
fn a_vsync_interval_carries_the_mode_rate_beside_its_ceiling() {
    for interval in [
        D3DPRESENT_INTERVAL_DEFAULT,
        D3DPRESENT_INTERVAL_ONE,
        0x1234_5678,
    ] {
        assert_eq!(
            layer_pacing_for(interval, 120, 0, 60),
            paced_mode(true, 0, 60)
        );
        assert_eq!(
            layer_pacing_for(interval, 120, 90, 60),
            paced_mode(true, 90, 60)
        );
    }
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_TWO, 120, 0, 60),
        paced_mode(true, 60, 60)
    );
}

#[test]
fn immediate_drops_the_mode_rate() {
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_IMMEDIATE, 120, 0, 60),
        pacing(false, 0)
    );
    assert_eq!(
        layer_pacing_for(D3DPRESENT_INTERVAL_IMMEDIATE, 120, 72, 60),
        pacing(false, 72)
    );
}

#[test]
fn the_refresh_periods_round_to_the_nearest_whole_multiple() {
    assert_eq!(mode_refresh_periods(60.0, 60), Some(1));
    assert_eq!(mode_refresh_periods(60.0, 59), Some(1));
    assert_eq!(mode_refresh_periods(60.0, 61), Some(1));
    assert_eq!(mode_refresh_periods(120.0, 60), Some(2));
    assert_eq!(mode_refresh_periods(118.0, 60), Some(2));
    assert_eq!(mode_refresh_periods(122.0, 60), Some(2));
}

#[test]
fn the_refresh_periods_allow_one_hz_per_refresh_and_no_more() {
    assert_eq!(mode_refresh_periods(60.0, 58), None);
    assert_eq!(mode_refresh_periods(117.0, 60), None);
    assert_eq!(mode_refresh_periods(123.0, 60), None);
    assert_eq!(mode_refresh_periods(144.0, 60), None);
}

#[test]
fn the_refresh_periods_need_both_rates_and_refuse_above_panel() {
    assert_eq!(mode_refresh_periods(0.0, 60), None);
    assert_eq!(mode_refresh_periods(120.0, 0), None);
    assert_eq!(mode_refresh_periods(60.0, 75), None);
    assert_eq!(mode_refresh_periods(60.0, 1000), None);
}

#[test]
fn mode_rate_left_to_the_panel_gates_warning() {
    assert!(mode_rate_left_to_the_panel(144.0, paced_mode(true, 0, 60)));
    assert!(mode_rate_left_to_the_panel(
        144.0,
        paced_mode(true, 200, 60)
    ));
    assert!(!mode_rate_left_to_the_panel(
        144.0,
        paced_mode(true, 30, 60)
    ));
    assert!(!mode_rate_left_to_the_panel(120.0, paced_mode(true, 0, 60)));
    assert!(!mode_rate_left_to_the_panel(
        144.0,
        paced_mode(false, 0, 60)
    ));
}

#[test]
fn a_reset_at_the_pacing_the_layer_holds_queues_nothing() {
    assert_eq!(queued_pacing(pacing(true, 0), pacing(true, 0)), None);
    assert_eq!(queued_pacing(pacing(false, 0), pacing(false, 0)), None);
    assert_eq!(queued_pacing(pacing(true, 30), pacing(true, 30)), None);
}

#[test]
fn a_reset_that_moves_the_pacing_queues_the_new_value() {
    assert_eq!(
        queued_pacing(pacing(true, 0), pacing(false, 0)),
        Some(pacing(false, 0))
    );
    assert_eq!(
        queued_pacing(pacing(false, 0), pacing(true, 0)),
        Some(pacing(true, 0))
    );
}

#[test]
fn a_reset_that_moves_only_the_ceiling_queues_the_new_value() {
    // ONE to TWO keeps the vsync request and moves the ceiling.
    assert_eq!(
        queued_pacing(pacing(true, 0), pacing(true, 30)),
        Some(pacing(true, 30))
    );
    assert_eq!(
        queued_pacing(pacing(true, 30), pacing(true, 0)),
        Some(pacing(true, 0))
    );
}

#[test]
fn a_reset_that_moves_only_the_mode_rate_queues_the_new_value() {
    assert_eq!(
        queued_pacing(paced_mode(true, 0, 0), paced_mode(true, 0, 60)),
        Some(paced_mode(true, 0, 60))
    );
    assert_eq!(
        queued_pacing(paced_mode(true, 0, 60), paced_mode(true, 0, 30)),
        Some(paced_mode(true, 0, 30))
    );
    assert_eq!(
        queued_pacing(paced_mode(true, 0, 60), paced_mode(true, 0, 60)),
        None
    );
}

#[test]
fn the_answer_is_the_whole_queue_not_a_delta() {
    // Asked twice against a layer that has not moved, the second answer
    // empties the queue the first filled rather than leaving it to be
    // written back as the value the layer never left.
    let held = pacing(true, 0);
    assert_eq!(
        queued_pacing(held, pacing(false, 0)),
        Some(pacing(false, 0))
    );
    assert_eq!(queued_pacing(held, pacing(true, 0)), None);
}

fn present_params(swap_effect: u32, back_buffer_count: u32) -> mtld3d_types::D3DPRESENT_PARAMETERS {
    mtld3d_types::D3DPRESENT_PARAMETERS {
        back_buffer_width: 640,
        back_buffer_height: 480,
        back_buffer_format: 0,
        back_buffer_count,
        multi_sample_type: 0,
        multi_sample_quality: 0,
        swap_effect,
        device_window: 0,
        windowed: 1,
        enable_auto_depth_stencil: 0,
        auto_depth_stencil_format: 0,
        flags: 0,
        full_screen_refresh_rate_in_hz: 0,
        presentation_interval: 0,
    }
}

#[test]
fn a_plain_device_takes_three_swap_effects_and_three_back_buffers() {
    use mtld3d_types::{
        D3DSWAPEFFECT_COPY, D3DSWAPEFFECT_DISCARD, D3DSWAPEFFECT_FLIP, D3DSWAPEFFECT_FLIPEX,
        D3DSWAPEFFECT_OVERLAY,
    };

    use super::present_params_are_valid;
    assert!(!present_params_are_valid(&present_params(0, 1), false));
    for effect in [
        D3DSWAPEFFECT_DISCARD,
        D3DSWAPEFFECT_FLIP,
        D3DSWAPEFFECT_COPY,
    ] {
        assert!(present_params_are_valid(&present_params(effect, 1), false));
    }
    for effect in [D3DSWAPEFFECT_OVERLAY, D3DSWAPEFFECT_FLIPEX] {
        assert!(!present_params_are_valid(&present_params(effect, 1), false));
    }
    assert!(present_params_are_valid(
        &present_params(D3DSWAPEFFECT_DISCARD, 3),
        false
    ));
    assert!(!present_params_are_valid(
        &present_params(D3DSWAPEFFECT_DISCARD, 4),
        false
    ));
    assert!(present_params_are_valid(
        &present_params(D3DSWAPEFFECT_COPY, 0),
        false
    ));
    assert!(!present_params_are_valid(
        &present_params(D3DSWAPEFFECT_COPY, 2),
        false
    ));
}

#[test]
fn an_extended_device_adds_overlay_flipex_and_thirty_back_buffers() {
    use mtld3d_types::{
        D3DSWAPEFFECT_COPY, D3DSWAPEFFECT_DISCARD, D3DSWAPEFFECT_FLIP, D3DSWAPEFFECT_FLIPEX,
        D3DSWAPEFFECT_OVERLAY,
    };

    use super::present_params_are_valid;
    assert!(!present_params_are_valid(&present_params(0, 1), true));
    for effect in [
        D3DSWAPEFFECT_DISCARD,
        D3DSWAPEFFECT_FLIP,
        D3DSWAPEFFECT_COPY,
        D3DSWAPEFFECT_OVERLAY,
        D3DSWAPEFFECT_FLIPEX,
    ] {
        assert!(present_params_are_valid(&present_params(effect, 1), true));
    }
    assert!(!present_params_are_valid(
        &present_params(D3DSWAPEFFECT_FLIPEX + 1, 1),
        true
    ));
    assert!(present_params_are_valid(
        &present_params(D3DSWAPEFFECT_FLIP, 30),
        true
    ));
    assert!(!present_params_are_valid(
        &present_params(D3DSWAPEFFECT_FLIP, 31),
        true
    ));
    assert!(!present_params_are_valid(
        &present_params(D3DSWAPEFFECT_COPY, 2),
        true
    ));
}

#[test]
fn an_interval_that_names_no_interval_is_refused() {
    use super::present_params_are_valid;
    let mut pp = present_params(mtld3d_types::D3DSWAPEFFECT_DISCARD, 1);
    pp.presentation_interval = 5;
    assert!(!present_params_are_valid(&pp, false));
    assert!(!present_params_are_valid(&pp, true));
}

#[test]
fn present_geometry_enlarges_and_settles_with_hysteresis() {
    use super::{PresentGeometry, SETTLED_PRESENTS, geometry_settled};

    let enlarge = PresentGeometry {
        src: (960, 540),
        dst: (1920, 1080),
    };
    let same = PresentGeometry {
        src: (1920, 1080),
        dst: (1920, 1080),
    };
    let mixed = PresentGeometry {
        src: (1280, 1080),
        dst: (1920, 720),
    };
    assert!(enlarge.enlarges());
    assert!(!same.enlarges());
    assert!(!mixed.enlarges());
    assert!(
        PresentGeometry {
            src: (1280, 1080),
            dst: (1920, 1080),
        }
        .enlarges()
    );

    let mut seen = None;
    for frame in 1..SETTLED_PRESENTS {
        assert!(
            !geometry_settled(&mut seen, enlarge),
            "frame {frame} should not settle yet"
        );
    }
    assert!(geometry_settled(&mut seen, enlarge));
    assert!(!geometry_settled(&mut seen, mixed));
    assert!(!geometry_settled(&mut seen, enlarge));
}

#[test]
fn a_lockable_back_buffer_is_refused_only_when_multisampled() {
    use mtld3d_types::{
        D3DMULTISAMPLE_2_SAMPLES, D3DMULTISAMPLE_4_SAMPLES, D3DMULTISAMPLE_NONE,
        D3DMULTISAMPLE_NONMASKABLE, D3DPRESENTFLAG_DISCARD_DEPTHSTENCIL,
        D3DPRESENTFLAG_LOCKABLE_BACKBUFFER, D3DSWAPEFFECT_DISCARD,
    };

    use super::{present_flags_are_valid, present_params_are_valid};
    let mut pp = present_params(D3DSWAPEFFECT_DISCARD, 1);
    for samples in [
        D3DMULTISAMPLE_NONE,
        D3DMULTISAMPLE_NONMASKABLE,
        D3DMULTISAMPLE_2_SAMPLES,
        D3DMULTISAMPLE_4_SAMPLES,
    ] {
        pp.multi_sample_type = samples;
        pp.flags = 0;
        assert!(present_flags_are_valid(&pp), "type {samples}, not lockable");
    }
    pp.flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER;
    pp.multi_sample_type = D3DMULTISAMPLE_NONE;
    assert!(present_flags_are_valid(&pp), "lockable, single-sampled");
    for samples in [
        D3DMULTISAMPLE_NONMASKABLE,
        D3DMULTISAMPLE_2_SAMPLES,
        D3DMULTISAMPLE_4_SAMPLES,
    ] {
        pp.multi_sample_type = samples;
        assert!(!present_flags_are_valid(&pp), "lockable, type {samples}");
        // The swap-effect, count and interval rules do not read the flags.
        assert!(present_params_are_valid(&pp, false));
        assert!(present_params_are_valid(&pp, true));
    }
    // Other flag bits beside the lockable one change nothing.
    pp.flags = D3DPRESENTFLAG_LOCKABLE_BACKBUFFER | D3DPRESENTFLAG_DISCARD_DEPTHSTENCIL;
    assert!(!present_flags_are_valid(&pp));
    pp.flags = D3DPRESENTFLAG_DISCARD_DEPTHSTENCIL;
    assert!(present_flags_are_valid(&pp));
}
