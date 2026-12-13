use mtld3d_types::{D3DFMT_X8R8G8B8, D3DPRESENT_PARAMETERS};

use super::{
    MAX_SERVED_SIZES, ModeRequest, ModeSetAttempt, ModeSetOutcome, ModeSetPlan, RegistryRestore,
    STANDARD_SIZES, drop_sizes_above_panel, drop_unscalable_sizes, effective_refresh,
    fills_display, fits_display, fullscreen_display_mode, gcd, held_rate, listed_modes,
    mode_set_plan, monitor_ratio_fits, physical_extent, pixels, registry_mode_current,
    select_mode_sizes, served_mode_indices, served_mode_sizes, served_modes, served_sizes,
};

const MBP: (u32, u32) = (3456, 2234);

/// A 1280x720 request at `refresh_hz`.
const fn hd_at(refresh_hz: u32) -> ModeRequest {
    ModeRequest {
        width: 1280,
        height: 720,
        refresh_hz,
    }
}

/// A request at the registry mode's size, 1728x1117, at `refresh_hz`.
const fn desk_at(refresh_hz: u32) -> ModeRequest {
    ModeRequest {
        width: 1728,
        height: 1117,
        refresh_hz,
    }
}

/// The plan for `request` in a session that holds no mode yet, the registry mode [`DESKTOP`].
const fn fresh_plan(request: ModeRequest, current: Option<((u32, u32), u32)>) -> ModeSetPlan {
    mode_set_plan(request, current, None, DESKTOP)
}

/// The attempts a fresh session's plan makes for `request` with `current` the display's mode.
fn attempts(request: ModeRequest, current: Option<((u32, u32), u32)>) -> Vec<ModeRequest> {
    fresh_plan(request, current).attempts().collect()
}

/// The desktop the plan tests set modes against: 1728x1117 at 120 Hz.
const DESKTOP: Option<((u32, u32), u32)> = Some(((1728, 1117), 120));

/// The registry mode's size at 60 Hz, a rate a session set there.
const DESKTOP_AT_60: Option<((u32, u32), u32)> = Some(((1728, 1117), 60));

#[test]
fn another_size_without_a_rate_is_one_attempt() {
    assert_eq!(attempts(hd_at(0), DESKTOP), vec![hd_at(0)]);
}

#[test]
fn another_size_with_a_rate_retries_without_it() {
    assert_eq!(attempts(hd_at(60), DESKTOP), vec![hd_at(60), hd_at(0)]);
}

#[test]
fn an_unreadable_current_mode_counts_as_another_size() {
    assert_eq!(fresh_plan(hd_at(60), None), ModeSetPlan::Resize(hd_at(60)));
    assert_eq!(attempts(hd_at(60), None), vec![hd_at(60), hd_at(0)]);
}

#[test]
fn a_rate_of_one_is_any_rate_and_never_asked_for() {
    assert_eq!(attempts(hd_at(1), DESKTOP), vec![hd_at(0)]);
    assert_eq!(
        fresh_plan(hd_at(1), Some(((1280, 720), 120))),
        ModeSetPlan::Current(hd_at(0))
    );
}

#[test]
fn the_current_size_at_the_current_rate_sets_nothing_and_holds_no_rate() {
    let current = Some(((1280, 720), 60));
    assert_eq!(
        fresh_plan(hd_at(60), current),
        ModeSetPlan::Current(hd_at(0))
    );
    assert_eq!(attempts(hd_at(60), current), vec![]);
    assert_eq!(
        mode_set_plan(desk_at(120), DESKTOP, None, DESKTOP),
        ModeSetPlan::Current(desk_at(0))
    );
}

#[test]
fn the_current_size_at_any_rate_sets_nothing() {
    let current = Some(((1280, 720), 120));
    assert_eq!(attempts(hd_at(0), current), vec![]);
    assert_eq!(attempts(hd_at(1), current), vec![]);
}

#[test]
fn the_current_size_at_another_rate_asks_for_the_rate_alone() {
    let current = Some(((1280, 720), 120));
    assert_eq!(
        fresh_plan(hd_at(60), current),
        ModeSetPlan::RateOnly {
            request: hd_at(60),
            undo_if_refused: false,
        }
    );
    assert_eq!(attempts(hd_at(60), current), vec![hd_at(60)]);
}

#[test]
fn a_current_rate_user32_does_not_know_matches_no_named_rate() {
    for unknown in [0, 1] {
        assert_eq!(
            fresh_plan(hd_at(60), Some(((1280, 720), unknown))),
            ModeSetPlan::RateOnly {
                request: hd_at(60),
                undo_if_refused: false,
            }
        );
        assert_eq!(attempts(hd_at(0), Some(((1280, 720), unknown))), vec![]);
    }
}

#[test]
fn a_refused_rate_alone_keeps_the_mode_and_a_refused_size_falls_back() {
    let current = Some(((1280, 720), 120));
    let plan = fresh_plan(hd_at(60), current);
    assert!(!plan.restores_registry());
    assert!(matches!(
        plan.fallback(hd_at(120), false),
        ModeSetOutcome::RateRefused { requested, ended, restore_failed: false }
            if requested == hd_at(60) && ended == hd_at(120)
    ));
    assert!(matches!(
        fresh_plan(hd_at(60), DESKTOP).fallback(desk_at(120), false),
        ModeSetOutcome::Refused(request) if request == hd_at(60)
    ));
    assert!(matches!(
        fresh_plan(hd_at(60), Some(((1280, 720), 60))).fallback(hd_at(60), false),
        ModeSetOutcome::AlreadyCurrent(request) if request == hd_at(0)
    ));
}

#[test]
fn a_session_holds_a_rate_only_when_it_names_one() {
    assert_eq!(held_rate(None), 0);
    assert_eq!(held_rate(Some(desk_at(0))), 0);
    assert_eq!(held_rate(Some(desk_at(1))), 0);
    assert_eq!(held_rate(Some(desk_at(60))), 60);
}

#[test]
fn the_session_rate_kept_at_the_same_size_and_rate_sets_nothing() {
    let plan = mode_set_plan(desk_at(60), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
    assert_eq!(plan, ModeSetPlan::Current(desk_at(60)));
    assert_eq!(plan.attempts().count(), 0);
    assert!(!plan.restores_registry());
    assert_eq!(
        plan.fallback(desk_at(60), false).mode_in_place(),
        Some(desk_at(60))
    );
}

#[test]
fn any_rate_after_a_session_rate_at_the_registry_size_undoes_it() {
    for any in [0, 1] {
        let plan = mode_set_plan(desk_at(any), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
        assert_eq!(plan, ModeSetPlan::UndoRate(desk_at(0)));
        assert_eq!(plan.attempts().count(), 0);
        assert!(plan.restores_registry());
        let outcome = plan.fallback(desk_at(120), false);
        assert!(matches!(
            outcome,
            ModeSetOutcome::RateUndone { requested, ended, restore_failed: false }
                if requested == desk_at(0) && ended == desk_at(120)
        ));
        assert_eq!(outcome.mode_in_place(), Some(desk_at(0)));
        assert_eq!(outcome.held_after(Some(desk_at(60))), Some(desk_at(0)));
    }
}

#[test]
fn a_failed_undo_keeps_the_session_rate_held() {
    let undo = mode_set_plan(desk_at(0), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
    let refused = mode_set_plan(desk_at(1000), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
    for plan in [undo, refused] {
        let outcome = plan.fallback(desk_at(60), true);
        assert_eq!(
            outcome.held_after(Some(desk_at(60))),
            Some(desk_at(60)),
            "{plan:?}"
        );
        assert_eq!(held_rate(outcome.held_after(Some(desk_at(60)))), 60);
    }
}

#[test]
fn a_refused_rate_after_a_session_rate_at_the_registry_size_undoes_it() {
    let plan = mode_set_plan(desk_at(1000), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
    assert_eq!(
        plan,
        ModeSetPlan::RateOnly {
            request: desk_at(1000),
            undo_if_refused: true,
        }
    );
    assert_eq!(plan.attempts().collect::<Vec<_>>(), vec![desk_at(1000)]);
    assert!(plan.restores_registry());
    let outcome = plan.fallback(desk_at(120), false);
    assert!(matches!(
        outcome,
        ModeSetOutcome::RateRefused { requested, ended, restore_failed: false }
            if requested == desk_at(1000) && ended == desk_at(120)
    ));
    assert_eq!(outcome.mode_in_place(), Some(desk_at(0)));
    assert_eq!(outcome.held_after(Some(desk_at(60))), Some(desk_at(0)));
}

#[test]
fn a_rate_refused_on_a_resize_is_not_held_and_the_same_request_undoes_nothing() {
    let entered = ModeSetOutcome::Changed {
        requested: desk_at(75),
        set: desk_at(0),
        was: hd_at(0),
    };
    let held = entered.held_after(None);
    assert_eq!(held, Some(desk_at(0)));
    let plan = mode_set_plan(desk_at(75), DESKTOP, held, DESKTOP);
    assert_eq!(
        plan,
        ModeSetPlan::RateOnly {
            request: desk_at(75),
            undo_if_refused: false,
        }
    );
    assert!(!plan.restores_registry());
    let again = plan.fallback(desk_at(120), false);
    assert_eq!(again.held_after(held), Some(desk_at(0)));
}

#[test]
fn another_listed_rate_after_a_session_rate_is_set() {
    let plan = mode_set_plan(desk_at(120), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP);
    assert_eq!(plan.attempts().collect::<Vec<_>>(), vec![desk_at(120)]);
}

#[test]
fn another_size_after_a_session_rate_resizes() {
    assert_eq!(
        mode_set_plan(hd_at(0), DESKTOP_AT_60, Some(desk_at(60)), DESKTOP),
        ModeSetPlan::Resize(hd_at(0))
    );
}

#[test]
fn a_session_rate_away_from_the_registry_size_is_left_in_place() {
    let current = Some(((1280, 720), 60));
    let plan = mode_set_plan(hd_at(0), current, Some(hd_at(60)), DESKTOP);
    assert_eq!(plan, ModeSetPlan::Current(hd_at(0)));
    assert!(!plan.restores_registry());
    let plan = mode_set_plan(hd_at(1000), current, Some(hd_at(60)), DESKTOP);
    assert!(!plan.restores_registry());
    assert!(matches!(
        plan.fallback(hd_at(60), false),
        ModeSetOutcome::RateRefused { ended, .. } if ended == hd_at(60)
    ));
}

#[test]
fn no_session_rate_or_no_registry_mode_undoes_nothing() {
    for held in [None, Some(desk_at(0))] {
        let plan = mode_set_plan(desk_at(0), DESKTOP_AT_60, held, DESKTOP);
        assert_eq!(plan, ModeSetPlan::Current(desk_at(0)), "{held:?}");
        let plan = mode_set_plan(desk_at(1000), DESKTOP_AT_60, held, DESKTOP);
        assert!(!plan.restores_registry(), "{held:?}");
    }
    let plan = mode_set_plan(desk_at(0), DESKTOP_AT_60, Some(desk_at(60)), None);
    assert_eq!(plan, ModeSetPlan::Current(desk_at(0)));
}

#[test]
fn a_held_rate_read_back_one_hz_off_is_in_place() {
    let read_back_48 = Some(((1728, 1117), 48));
    assert_eq!(
        mode_set_plan(desk_at(47), read_back_48, Some(desk_at(47)), DESKTOP),
        ModeSetPlan::Current(desk_at(47))
    );
}

#[test]
fn a_held_rate_within_one_hz_of_the_registry_rate_is_in_place_after_a_restore() {
    let at_60 = Some(((1728, 1117), 60));
    let registry_60 = Some(((1728, 1117), 60));
    assert_eq!(
        mode_set_plan(desk_at(59), at_60, Some(desk_at(59)), registry_60),
        ModeSetPlan::Current(desk_at(59))
    );
}

#[test]
fn a_rate_not_held_is_compared_exactly() {
    let read_back_48 = Some(((1728, 1117), 48));
    assert_eq!(
        mode_set_plan(desk_at(47), read_back_48, None, DESKTOP),
        ModeSetPlan::RateOnly {
            request: desk_at(47),
            undo_if_refused: false,
        }
    );
}

#[test]
fn a_held_rate_after_a_restore_to_a_rate_further_away_is_set_again() {
    assert_eq!(
        mode_set_plan(desk_at(60), DESKTOP, Some(desk_at(60)), DESKTOP),
        ModeSetPlan::RateOnly {
            request: desk_at(60),
            undo_if_refused: true,
        }
    );
}

#[test]
fn a_rate_the_session_set_at_another_size_is_no_rate_at_this_one() {
    assert_eq!(
        mode_set_plan(desk_at(0), DESKTOP_AT_60, Some(hd_at(60)), DESKTOP),
        ModeSetPlan::Current(desk_at(0))
    );
    assert_eq!(
        mode_set_plan(desk_at(60), DESKTOP_AT_60, Some(hd_at(60)), DESKTOP),
        ModeSetPlan::Current(desk_at(0))
    );
}

#[test]
fn a_session_rate_that_differs_from_the_registry_rate_is_restored() {
    assert!(!registry_mode_current(
        ((1728, 1117), 60),
        ((1728, 1117), 120),
        true
    ));
}

#[test]
fn no_session_rate_leaves_differing_rates_alone() {
    assert!(registry_mode_current(
        ((1728, 1117), 60),
        ((1728, 1117), 120),
        false
    ));
}

#[test]
fn another_size_is_restored_with_or_without_a_session_rate() {
    for compare_rate in [false, true] {
        assert!(!registry_mode_current(
            ((1280, 720), 120),
            ((1728, 1117), 120),
            compare_rate
        ));
        assert!(!registry_mode_current(
            ((1280, 720), 60),
            ((1728, 1117), 0),
            compare_rate
        ));
        assert!(registry_mode_current(
            ((1728, 1117), 120),
            ((1728, 1117), 120),
            compare_rate
        ));
    }
}

#[test]
fn a_session_rate_against_an_unknown_rate_leaves_the_size_to_decide() {
    assert!(registry_mode_current(
        ((1728, 1117), 60),
        ((1728, 1117), 0),
        true
    ));
    assert!(registry_mode_current(
        ((1728, 1117), 1),
        ((1728, 1117), 120),
        true
    ));
}

#[test]
fn the_desktop_mode_comes_first_and_order_is_kept() {
    let sizes = select_mode_sizes(MBP, [(640, 480), (1920, 1200), (1280, 720)]);
    assert_eq!(sizes, vec![MBP, (640, 480), (1920, 1200), (1280, 720)]);
}

#[test]
fn duplicates_and_the_desktop_itself_appear_once() {
    let sizes = select_mode_sizes(MBP, [(640, 480), MBP, (640, 480), (640, 480)]);
    assert_eq!(sizes, vec![MBP, (640, 480)]);
}

#[test]
fn sizes_larger_than_the_desktop_on_either_axis_are_dropped() {
    let sizes = select_mode_sizes((1728, 1117), [(1920, 1080), (1600, 1200), (1680, 1050)]);
    assert_eq!(sizes, vec![(1728, 1117), (1680, 1050)]);
}

#[test]
fn sizes_of_any_aspect_stay_settable() {
    // 5:4 and 21:9 on a 3:2-ish panel; win32u letterboxes them.
    let sizes = select_mode_sizes(MBP, [(1280, 1024), (2560, 1080), (1024, 768)]);
    assert_eq!(sizes, vec![MBP, (1280, 1024), (2560, 1080), (1024, 768)]);
}

#[test]
fn degenerate_sizes_are_dropped() {
    let sizes = select_mode_sizes(MBP, [(0, 480), (640, 0)]);
    assert_eq!(sizes, vec![MBP]);
}

#[test]
fn an_empty_enumeration_serves_the_desktop_mode_alone() {
    assert_eq!(select_mode_sizes(MBP, []), vec![MBP]);
}

#[test]
fn the_filling_sizes_are_served_largest_first_then_the_standard_sizes() {
    // 2336x1510 and 2992x1934 share the display's shape to within a bar of
    // under one physical pixel and come first, largest first.
    // 1920x1080, 1024x768 and 640x480 are standard sizes and follow them,
    // largest first. 2560x1600, 1920x1280 and 1440x900 are neither and are
    // left to a game's own config, however large.
    let settable = [
        MBP,
        (640, 480),
        (1024, 768),
        (1920, 1080),
        (2336, 1510),
        (2560, 1600),
        (2992, 1934),
        (1920, 1280),
        (1440, 900),
    ];
    assert_eq!(
        served_mode_sizes(&settable, MBP, 15),
        vec![
            MBP,
            (2992, 1934),
            (2336, 1510),
            (1920, 1080),
            (1024, 768),
            (640, 480)
        ]
    );
}

#[test]
fn a_standard_size_that_fills_the_display_is_served_once_among_the_filling_sizes() {
    let desktop = (3840, 2160);
    let settable = [desktop, (800, 600), (1280, 720), (2560, 1440)];
    assert_eq!(
        served_mode_sizes(&settable, desktop, 15),
        vec![desktop, (2560, 1440), (1280, 720), (800, 600)]
    );
}

#[test]
fn the_bound_cuts_the_standard_tier_first() {
    let settable = [MBP, (1920, 1080), (2624, 1696), (640, 480), (1728, 1117)];
    assert_eq!(
        served_mode_sizes(&settable, MBP, 4),
        vec![MBP, (2624, 1696), (1728, 1117), (1920, 1080)]
    );
}

/// The sizes Wine lists for a 3456x2234 display under `EmulateModeset`.
const MBP_WINE_SIZES: [(u32, u32); 43] = [
    (1024, 768),
    (1152, 864),
    (1168, 730),
    (1168, 755),
    (1280, 1024),
    (1280, 720),
    (1280, 768),
    (1280, 800),
    (1280, 960),
    (1312, 820),
    (1312, 848),
    (1440, 900),
    (1440, 960),
    (1496, 935),
    (1496, 967),
    (1600, 1200),
    (1600, 900),
    (1680, 1050),
    (1728, 1080),
    (1728, 1117),
    (1920, 1080),
    (1920, 1200),
    (1920, 1280),
    (1920, 800),
    (2056, 1285),
    (2056, 1329),
    (2336, 1460),
    (2336, 1510),
    (2560, 1080),
    (2560, 1440),
    (2560, 1600),
    (2624, 1640),
    (2624, 1696),
    (2880, 1620),
    (2992, 1870),
    (2992, 1934),
    (3200, 1800),
    (3456, 2160),
    (3456, 2234),
    (640, 480),
    (800, 600),
    (960, 540),
    (960, 600),
];

/// The sizes Wine lists for a 1728x1117 display (Retina mode off).
const MBP_NORETINA_WINE_SIZES: [(u32, u32); 23] = [
    (640, 480),
    (800, 600),
    (960, 540),
    (960, 600),
    (1024, 768),
    (1152, 864),
    (1168, 730),
    (1168, 755),
    (1280, 720),
    (1280, 768),
    (1280, 800),
    (1280, 960),
    (1280, 1024),
    (1312, 820),
    (1312, 848),
    (1440, 900),
    (1440, 960),
    (1496, 935),
    (1496, 967),
    (1600, 900),
    (1680, 1050),
    (1728, 1080),
    (1728, 1117),
];

/// The table a desktop serves from `sizes`, the way the adapter builds it.
fn served_for(desktop: (u32, u32), sizes: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let physical = physical_extent(desktop, sizes.iter().copied());
    let mut settable = select_mode_sizes(desktop, sizes.iter().copied());
    drop_unscalable_sizes(&mut settable, physical, 96);
    let served = served_mode_sizes(&settable, physical, MAX_SERVED_SIZES);
    // Only sizes win32u can scale to are served, and none twice.
    assert!(
        served
            .iter()
            .all(|&size| monitor_ratio_fits(size, physical, 96))
    );
    let mut distinct = served.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), served.len(), "{served:?}");
    served
}

#[test]
fn a_3456x2234_display_serves_its_panel_then_the_standard_sizes() {
    assert_eq!(
        served_for(MBP, &MBP_WINE_SIZES),
        vec![
            (3456, 2234),
            (2624, 1696),
            (1728, 1117),
            (1312, 848),
            (2560, 1440),
            (1920, 1080),
            (1600, 900),
            (1280, 720),
            (1024, 768),
            (800, 600),
            (640, 480),
        ]
    );
}

#[test]
fn the_same_panel_with_retina_mode_off_serves_its_panel_then_the_standard_sizes() {
    assert_eq!(
        served_for((1728, 1117), &MBP_NORETINA_WINE_SIZES),
        vec![
            (1728, 1117),
            (1312, 848),
            (1600, 900),
            (1280, 720),
            (1024, 768),
            (800, 600),
            (640, 480),
        ]
    );
}

/// Wine's own table of sizes, which it lists for any display at or below the physical size.
const WINE_TABLE: [(u32, u32); 24] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1152, 864),
    (1280, 960),
    (1600, 1200),
    (960, 540),
    (1280, 720),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
    (2880, 1620),
    (3200, 1800),
    (1440, 900),
    (1680, 1050),
    (1920, 1200),
    (2560, 1600),
    (1440, 960),
    (1920, 1280),
    (2560, 1080),
    (1920, 800),
    (3840, 1600),
    (1280, 1024),
    (1280, 768),
];

/// `WINE_TABLE` as a display of `physical` lists it, with the physical mode last.
fn wine_list(physical: (u32, u32)) -> Vec<(u32, u32)> {
    WINE_TABLE
        .iter()
        .copied()
        .filter(|&(w, h)| w <= physical.0 && h <= physical.1)
        .chain(core::iter::once(physical))
        .collect()
}

#[test]
fn a_16_9_external_display_serves_its_own_aspect_then_the_4_3_standard_sizes() {
    let display = (3840, 2160);
    assert_eq!(
        served_for(display, &wine_list(display)),
        vec![
            display,
            (3200, 1800),
            (2880, 1620),
            (2560, 1440),
            (1920, 1080),
            (1600, 900),
            (1280, 720),
            (960, 540),
            (1024, 768),
            (800, 600),
            (640, 480),
        ]
    );
}

#[test]
fn a_16_10_display_serves_its_own_aspect_then_the_standard_sizes() {
    let display = (2560, 1600);
    assert_eq!(
        served_for(display, &wine_list(display)),
        vec![
            display,
            (1920, 1200),
            (1680, 1050),
            (1440, 900),
            (2560, 1440),
            (1920, 1080),
            (1600, 900),
            (1280, 720),
            (1024, 768),
            (800, 600),
            (640, 480),
        ]
    );
}

#[test]
fn a_4_3_2048x1536_display_serves_its_own_aspect_then_the_16_9_standard_sizes() {
    let display = (2048, 1536);
    assert_eq!(
        served_for(display, &wine_list(display)),
        vec![
            display,
            (1600, 1200),
            (1280, 960),
            (1152, 864),
            (1024, 768),
            (800, 600),
            (640, 480),
            (1920, 1080),
            (1600, 900),
            (1280, 720),
        ]
    );
}

#[test]
fn the_bound_cuts_the_smallest_filling_sizes() {
    let settable = [MBP, (2336, 1510), (2624, 1696), (2992, 1934)];
    assert_eq!(
        served_mode_sizes(&settable, MBP, 3),
        vec![MBP, (2992, 1934), (2624, 1696)]
    );
}

#[test]
fn filling_sizes_are_served_largest_first_whatever_their_enumeration_order() {
    let desktop = (3840, 2160);
    let settable = [desktop, (1280, 720), (1600, 900), (960, 540)];
    assert_eq!(
        served_mode_sizes(&settable, desktop, 15),
        vec![desktop, (1600, 900), (1280, 720), (960, 540)]
    );
}

#[test]
fn the_desktop_is_served_first_even_when_it_does_not_fill_the_display() {
    // A 4:3 mode is current when the table is built; the sizes that fill
    // the physical 3456x2234 display still come before the standard ones.
    let settable = [(1024, 768), (640, 480), (1728, 1117), (800, 600)];
    assert_eq!(
        served_mode_sizes(&settable, MBP, 15),
        vec![(1024, 768), (1728, 1117), (800, 600), (640, 480)]
    );
}

#[test]
fn an_exact_multiple_of_the_display_fills_it() {
    assert!(fills_display(MBP, MBP));
    assert!(fills_display((1728, 1117), MBP));
    assert!(fills_display((1920, 1080), (3840, 2160)));
}

#[test]
fn a_bar_under_one_physical_pixel_fills_the_display() {
    // 2624x1696 scaled by 3456/2624 is 2233.76 rows high, 0.24 short of
    // 2234; 1312x848 is the same shape.
    assert!(fills_display((2624, 1696), MBP));
    assert!(fills_display((1312, 848), MBP));
    // The sizes win32u cannot scale to share the panel's shape too.
    assert!(fills_display((2992, 1934), MBP));
    assert!(fills_display((2336, 1510), MBP));
}

#[test]
fn a_bar_of_one_physical_pixel_or_more_does_not_fill_the_display() {
    // One row short at the display's own width is a bar of exactly one row.
    assert!(!fills_display((3456, 2233), MBP));
    // 1728x1116 scales to 2232 rows, two short.
    assert!(!fills_display((1728, 1116), MBP));
    // The area below the notch and the 16:10 sizes leave bars.
    assert!(!fills_display((3456, 2160), MBP));
    assert!(!fills_display((2560, 1600), MBP));
    assert!(!fills_display((1440, 900), MBP));
    assert!(!fills_display((640, 480), MBP));
}

#[test]
fn a_size_is_fitted_to_whichever_axis_is_tighter() {
    // Wider than the display: fitted to the width, bars above and below.
    // 1001x500 on 2000x1000 scales to 999.001 rows, a bar under one row.
    assert!(fills_display((1001, 500), (2000, 1000)));
    assert!(!fills_display((1003, 500), (2000, 1000)));
    // Taller than the display: fitted to the height, bars left and right.
    // 1000x501 scales to 1996.008 columns, a bar of almost four.
    assert!(!fills_display((1000, 501), (2000, 1000)));
    // 500x1001 on 1000x2000 scales to 999.001 columns.
    assert!(fills_display((500, 1001), (1000, 2000)));
    assert!(!fills_display((500, 1003), (1000, 2000)));
}

#[test]
fn the_largest_extents_do_not_overflow() {
    let max = (u32::MAX, u32::MAX);
    assert!(fills_display(max, max));
    assert!(fills_display((1, 1), max));
    assert!(!fills_display((u32::MAX, 1), max));
    assert!(!fills_display((1, u32::MAX), max));
    assert!(!fills_display((u32::MAX, u32::MAX - 1), max));
}

#[test]
fn a_degenerate_size_fills_nothing() {
    assert!(!fills_display((0, 480), MBP));
    assert!(!fills_display((640, 0), MBP));
    assert!(!fills_display((640, 480), (0, 2234)));
    assert!(!fills_display((640, 480), (3456, 0)));
    assert!(!fills_display((0, 0), (0, 0)));
}

#[test]
fn the_standard_sizes_are_declared_largest_first() {
    // The declared order is the served order, with no sort behind it.
    assert!(
        STANDARD_SIZES
            .windows(2)
            .all(|pair| pixels(pair[0]) > pixels(pair[1])),
        "{STANDARD_SIZES:?}"
    );
}

#[test]
fn a_bound_of_zero_still_serves_the_desktop() {
    assert_eq!(served_mode_sizes(&[MBP, (640, 480)], MBP, 0), vec![MBP]);
}

#[test]
fn an_empty_settable_list_serves_nothing() {
    assert_eq!(served_mode_sizes(&[], MBP, 5), [] as [(u32, u32); 0]);
}

#[test]
fn served_indices_are_the_positions_of_served_sizes_in_list_order() {
    // user32 lists every depth and rate of a size; each occurrence keeps
    // its position, sizes not served leave gaps.
    let list = [
        (640, 480),
        (1920, 1200),
        (640, 480),
        (1280, 1024),
        (1920, 1200),
        MBP,
    ];
    assert_eq!(
        served_mode_indices(list, &[MBP, (1920, 1200)]),
        vec![1, 4, 5]
    );
}

#[test]
fn no_served_size_in_the_list_yields_no_indices() {
    assert_eq!(served_mode_indices([(640, 480)], &[MBP]), [] as [u32; 0]);
    assert_eq!(served_mode_indices([], &[MBP]), [] as [u32; 0]);
}

/// The heights a 2234-pixel-high display at 96 dpi cannot be scaled to.
///
/// Each shares a factor of 3 or less with 96 * 2234 = 214464, so the reduced
/// numerator stays at 71488 or more. All of them are sizes Wine lists for
/// that display.
const UNSCALABLE_MBP_HEIGHTS: [u32; 9] = [1934, 1870, 1510, 1329, 1285, 967, 935, 755, 730];

#[test]
fn heights_sharing_too_small_a_factor_with_the_physical_height_do_not_fit() {
    for height in UNSCALABLE_MBP_HEIGHTS {
        assert!(
            !monitor_ratio_fits((MBP.0, height), MBP, 96),
            "{}x{height} fits",
            MBP.0
        );
    }
}

#[test]
fn common_and_panel_sizes_fit() {
    for size in [(640, 480), (1728, 1117), (3456, 2160), (2624, 1696), MBP] {
        assert!(monitor_ratio_fits(size, MBP, 96), "{size:?} does not fit");
    }
}

#[test]
fn the_width_is_checked_as_well_as_the_height() {
    // 96 * 3456 = 331776 needs a common factor of 6 or more; an odd width
    // shares at most a 3 with it (3455 shares 1, 3453 shares 3).
    assert!(!monitor_ratio_fits((3455, MBP.1), MBP, 96));
    assert!(!monitor_ratio_fits((3453, MBP.1), MBP, 96));
    assert!(monitor_ratio_fits((3456, MBP.1), MBP, 96));
    // Either axis alone fails the size.
    assert!(!monitor_ratio_fits((3455, 2160), MBP, 96));
    assert!(!monitor_ratio_fits((1728, 1934), MBP, 96));
}

#[test]
fn the_dpi_scales_the_numerator() {
    // 1028 shares 4 with 96 * 2234 = 214464, leaving 53616, which fits; at
    // 192 dpi the same factor leaves 107232, which does not.
    assert!(monitor_ratio_fits((MBP.0, 1028), MBP, 96));
    assert!(!monitor_ratio_fits((MBP.0, 1028), MBP, 192));
    // 1117 divides the numerator at any dpi, and 1728 divides 3456.
    assert!(monitor_ratio_fits((1728, 1117), MBP, 1000));
}

#[test]
fn zero_terms_never_fail() {
    assert!(monitor_ratio_fits((0, 0), MBP, 96));
    assert!(monitor_ratio_fits((2992, 1934), MBP, 0));
    assert!(monitor_ratio_fits((2992, 1934), (0, 0), 96));
}

#[test]
fn gcd_reduces_like_euclid() {
    assert_eq!(gcd(214_464, 1934), 2);
    assert_eq!(gcd(214_464, 1117), 1117);
    assert_eq!(gcd(0, 7), 7);
    assert_eq!(gcd(7, 0), 7);
}

#[test]
fn the_physical_extent_is_the_largest_size_on_each_axis() {
    // A virtual mode is current; the list still carries the physical mode.
    let list = [(640, 480), MBP, (1728, 1117), (2992, 1934)];
    assert_eq!(physical_extent((1728, 1117), list), MBP);
    assert_eq!(physical_extent(MBP, []), MBP);
    // A list with no dominating entry yields the extent of both axes.
    assert_eq!(
        physical_extent((1920, 1080), [(1920, 1200), (2048, 1152)]),
        (2048, 1200)
    );
}

#[test]
fn unscalable_sizes_are_left_out_in_list_order() {
    let mut settable = vec![
        MBP,
        (2992, 1934),
        (1728, 1117),
        (1496, 967),
        (640, 480),
        (2336, 1510),
    ];
    let dropped = drop_unscalable_sizes(&mut settable, MBP, 96);
    assert_eq!(settable, vec![MBP, (1728, 1117), (640, 480)]);
    assert_eq!(dropped, vec![(2992, 1934), (1496, 967), (2336, 1510)]);
}

#[test]
fn the_desktop_stays_even_when_it_does_not_fit() {
    // A virtual mode current when the table is built is its first entry.
    let mut settable = vec![(2992, 1934), (1496, 967), (640, 480)];
    let dropped = drop_unscalable_sizes(&mut settable, MBP, 96);
    assert_eq!(settable, vec![(2992, 1934), (640, 480)]);
    assert_eq!(dropped, vec![(1496, 967)]);
}

#[test]
fn every_known_unscalable_size_is_dropped_and_the_desktop_never_is() {
    let mut settable = vec![MBP];
    settable.extend(UNSCALABLE_MBP_HEIGHTS.map(|height| (1000, height)));
    let dropped = drop_unscalable_sizes(&mut settable, MBP, 96);
    assert_eq!(settable, vec![MBP]);
    assert_eq!(dropped.len(), UNSCALABLE_MBP_HEIGHTS.len());
    assert!(!dropped.contains(&MBP));
}

#[test]
fn an_empty_settable_list_drops_nothing() {
    let mut settable = Vec::new();
    assert_eq!(
        drop_unscalable_sizes(&mut settable, MBP, 96),
        [] as [(u32, u32); 0]
    );
    assert_eq!(settable, [] as [(u32, u32); 0]);
}

const HD_60: ModeRequest = ModeRequest {
    width: 1280,
    height: 720,
    refresh_hz: 60,
};

#[test]
fn a_mode_request_renders_its_rate_only_when_it_names_one() {
    assert_eq!(HD_60.to_string(), "1280x720@60Hz");
    let any_rate = ModeRequest {
        refresh_hz: 0,
        ..HD_60
    };
    assert_eq!(any_rate.to_string(), "1280x720");
}

/// The desktop mode the outcome tests replace, its rate unreported.
const DESKTOP_MODE: ModeRequest = ModeRequest {
    width: 1728,
    height: 1117,
    refresh_hz: 0,
};

#[test]
fn a_mode_set_outcome_names_what_was_set_and_what_it_replaced() {
    let changed = ModeSetOutcome::Changed {
        requested: HD_60,
        set: HD_60,
        was: DESKTOP_MODE,
    };
    assert_eq!(
        changed.to_string(),
        "display mode 1280x720@60Hz set (was 1728x1117)"
    );
    let rate_dropped = ModeSetOutcome::Changed {
        requested: HD_60,
        set: ModeRequest {
            refresh_hz: 0,
            ..HD_60
        },
        was: DESKTOP_MODE,
    };
    assert_eq!(
        rate_dropped.to_string(),
        "display mode 1280x720 set for a 1280x720@60Hz request (was 1728x1117)"
    );
    let rate_only = ModeSetOutcome::Changed {
        requested: HD_60,
        set: HD_60,
        was: hd_at(120),
    };
    assert_eq!(
        rate_only.to_string(),
        "display mode 1280x720@60Hz set (was 1280x720@120Hz)"
    );
    assert_eq!(
        ModeSetOutcome::AlreadyCurrent(HD_60).to_string(),
        "display mode 1280x720@60Hz already current"
    );
    assert_eq!(
        ModeSetOutcome::RateRefused {
            requested: HD_60,
            ended: hd_at(120),
            restore_failed: false,
        }
        .to_string(),
        "display mode 1280x720@120Hz in place, 60Hz refused"
    );
    assert_eq!(
        ModeSetOutcome::RateRefused {
            requested: HD_60,
            ended: hd_at(75),
            restore_failed: true,
        }
        .to_string(),
        "display mode 1280x720@75Hz in place, 60Hz refused, undoing the rate this device set \
         failed"
    );
    assert_eq!(
        ModeSetOutcome::RateUndone {
            requested: hd_at(0),
            ended: hd_at(120),
            restore_failed: false,
        }
        .to_string(),
        "display mode 1280x720@120Hz in place for a 1280x720 request, the rate this device set \
         undone"
    );
    assert_eq!(
        ModeSetOutcome::RateUndone {
            requested: hd_at(0),
            ended: hd_at(75),
            restore_failed: true,
        }
        .to_string(),
        "display mode 1280x720@75Hz in place for a 1280x720 request, undoing the rate this \
         device set failed"
    );
    assert_eq!(
        ModeSetOutcome::Refused(HD_60).to_string(),
        "display mode 1280x720@60Hz refused"
    );
    assert_eq!(ModeSetOutcome::NoMode.to_string(), "no display mode set");
}

#[test]
fn each_mode_set_attempt_names_its_mode_and_the_mode_it_leaves() {
    let was = desk_at(120);
    let lines: Vec<String> = attempts(HD_60, DESKTOP)
        .into_iter()
        .map(|attempt| ModeSetAttempt::fullscreen(attempt, was).to_string())
        .collect();
    assert_eq!(
        lines,
        [
            "display: setting 1280x720@60Hz with ChangeDisplaySettingsW(CDS_FULLSCREEN) (was \
             1728x1117@120Hz)",
            "display: setting 1280x720 with ChangeDisplaySettingsW(CDS_FULLSCREEN) (was \
             1728x1117@120Hz)",
        ]
    );
}

#[test]
fn a_registry_restore_and_a_rollback_name_their_call_before_it() {
    assert_eq!(
        ModeSetAttempt::registry(desk_at(120), HD_60).to_string(),
        "display: setting the registry mode 1728x1117@120Hz with ChangeDisplaySettingsW(NULL, 0) \
         (was 1280x720@60Hz)"
    );
    assert_eq!(
        ModeSetAttempt::rollback(HD_60, desk_at(120)).to_string(),
        "display: setting 1280x720@60Hz back with ChangeDisplaySettingsW(CDS_FULLSCREEN) (was \
         1728x1117@120Hz)"
    );
}

#[test]
fn only_a_mode_that_took_stays_in_place_at_the_rate_that_took() {
    let rate_dropped = ModeSetOutcome::Changed {
        requested: HD_60,
        set: ModeRequest {
            refresh_hz: 0,
            ..HD_60
        },
        was: DESKTOP_MODE,
    };
    assert_eq!(rate_dropped.mode_in_place(), Some(hd_at(0)));
    let rate_set = ModeSetOutcome::Changed {
        requested: HD_60,
        set: HD_60,
        was: DESKTOP_MODE,
    };
    assert_eq!(rate_set.mode_in_place(), Some(HD_60));
    assert_eq!(
        ModeSetOutcome::AlreadyCurrent(HD_60).mode_in_place(),
        Some(HD_60)
    );
    assert_eq!(ModeSetOutcome::Refused(HD_60).mode_in_place(), None);
    assert_eq!(ModeSetOutcome::NoMode.mode_in_place(), None);
}

#[test]
fn a_refused_or_undone_rate_holds_the_size_at_any_rate() {
    let refused = ModeSetOutcome::RateRefused {
        requested: HD_60,
        ended: hd_at(120),
        restore_failed: false,
    };
    assert_eq!(refused.mode_in_place(), Some(hd_at(0)));
    let undone = ModeSetOutcome::RateUndone {
        requested: hd_at(0),
        ended: hd_at(120),
        restore_failed: false,
    };
    assert_eq!(undone.mode_in_place(), Some(hd_at(0)));
}

#[test]
fn a_registry_restore_names_both_modes_and_a_failure_code() {
    let restored = RegistryRestore::Restored {
        registry: DESKTOP_MODE,
        was: hd_at(0),
    };
    assert_eq!(
        restored.to_string(),
        "registry display mode 1728x1117 restored (was 1280x720)"
    );
    assert!(!restored.failed());
    let rate_restored = RegistryRestore::Restored {
        registry: hd_at(120),
        was: HD_60,
    };
    assert_eq!(
        rate_restored.to_string(),
        "registry display mode 1280x720@120Hz restored (was 1280x720@60Hz)"
    );
    let current = RegistryRestore::AlreadyCurrent(DESKTOP_MODE);
    assert_eq!(
        current.to_string(),
        "registry display mode 1728x1117 already current"
    );
    assert!(!current.failed());
    let failed = RegistryRestore::Failed {
        registry: DESKTOP_MODE,
        was: hd_at(0),
        ret: -1,
    };
    assert_eq!(
        failed.to_string(),
        "restoring the registry display mode 1728x1117 over 1280x720 failed (ret=-1)"
    );
    assert!(failed.failed());
    assert_eq!(
        RegistryRestore::Unreadable.to_string(),
        "display mode unreadable, left as it is"
    );
}

/// The sizes the adapter serves from a Win32 list, bounded to `max`.
fn served_at(desktop: (u32, u32), sizes: &[(u32, u32)], max: usize) -> Vec<(u32, u32)> {
    let settable = select_mode_sizes(desktop, sizes.iter().copied());
    let served = served_sizes(&settable, max);
    let mut distinct = served.clone();
    distinct.dedup();
    assert_eq!(distinct.len(), served.len(), "{served:?}");
    served
}

#[test]
fn every_settable_size_is_served_smallest_first_without_a_bound() {
    let mut expected = MBP_WINE_SIZES.to_vec();
    expected.sort_unstable();
    assert_eq!(served_at(MBP, &MBP_WINE_SIZES, 0), expected);
}

#[test]
fn a_scaled_desktop_serves_the_panel_size_and_the_default_size() {
    let served = served_at((4112, 2658), &MBP_WINE_SIZES, 0);
    assert_eq!(served.len(), MBP_WINE_SIZES.len() + 1, "{served:?}");
    for size in [MBP, (1728, 1117), (2992, 1934), (1168, 730)] {
        assert!(served.contains(&size), "{size:?} missing from {served:?}");
    }
    assert_eq!(served.last(), Some(&(4112, 2658)));
}

/// The desktop of a 3456x2234 panel at "More Space", the backing store.
const MORE_SPACE: (u32, u32) = (4112, 2658);

#[test]
fn sizes_above_the_panel_are_left_out_and_the_desktop_stays_first() {
    let mut settable = select_mode_sizes(
        MORE_SPACE,
        [
            (640, 480),
            (3840, 2160),
            MBP,
            (3200, 2400),
            (1728, 1117),
            (2560, 1600),
        ],
    );
    let dropped = drop_sizes_above_panel(&mut settable, MBP);
    assert_eq!(
        settable,
        vec![MORE_SPACE, (640, 480), MBP, (1728, 1117), (2560, 1600)]
    );
    assert_eq!(dropped, vec![(3840, 2160), (3200, 2400)]);
    assert!(settable[1..].iter().all(|&(w, h)| w <= MBP.0 && h <= MBP.1));
}

#[test]
fn drop_sizes_above_panel_layers_cleanly_with_drop_unscalable_sizes() {
    let mut settable = select_mode_sizes(
        MORE_SPACE,
        [(640, 480), (3840, 2160), MBP, (2992, 1934), (1728, 1117)],
    );
    let physical = physical_extent(MORE_SPACE, settable.iter().copied());
    drop_sizes_above_panel(&mut settable, MBP);
    drop_unscalable_sizes(&mut settable, physical, 96);
    assert_eq!(settable.first(), Some(&MORE_SPACE));
    assert!(settable[1..].iter().all(|&(w, h)| w <= MBP.0 && h <= MBP.1));
    assert!(
        settable
            .iter()
            .all(|&size| size == MORE_SPACE || monitor_ratio_fits(size, physical, 96))
    );
}

#[test]
fn a_panel_equal_to_the_desktop_or_unknown_leaves_the_list_alone() {
    let list = select_mode_sizes(MBP, MBP_WINE_SIZES);
    for panel in [MBP, (0, 0), (MBP.0, 0), (0, MBP.1)] {
        let mut settable = list.clone();
        assert_eq!(
            drop_sizes_above_panel(&mut settable, panel),
            [] as [(u32, u32); 0],
            "panel {panel:?}"
        );
        assert_eq!(settable, list, "panel {panel:?}");
    }
}

#[test]
fn sizes_in_points_with_retina_mode_off_all_fit_the_panel() {
    let list = select_mode_sizes((2056, 1329), MBP_NORETINA_WINE_SIZES);
    let mut settable = list.clone();
    assert_eq!(
        drop_sizes_above_panel(&mut settable, MBP),
        [] as [(u32, u32); 0]
    );
    assert_eq!(settable, list);
}

#[test]
fn an_empty_settable_list_drops_nothing_above_the_panel() {
    let mut settable = Vec::new();
    assert_eq!(
        drop_sizes_above_panel(&mut settable, MBP),
        [] as [(u32, u32); 0]
    );
    assert_eq!(settable, [] as [(u32, u32); 0]);
}

#[test]
fn a_size_fits_the_display_within_the_desktop_and_the_known_panel() {
    assert!(fits_display((640, 480), MORE_SPACE, MBP));
    assert!(fits_display(MBP, MORE_SPACE, MBP));
    assert!(!fits_display((3840, 2160), MORE_SPACE, MBP));
    for panel in [(0, 0), (MBP.0, 0), (0, MBP.1)] {
        assert!(
            fits_display((3840, 2160), MORE_SPACE, panel),
            "panel {panel:?}"
        );
        assert!(
            !fits_display((4200, 2160), MORE_SPACE, panel),
            "panel {panel:?}"
        );
    }
}

#[test]
fn a_listed_size_is_settable_exactly_when_it_fits_the_display() {
    let extra = [(4200, 2160), (3840, 2700), (0, 480), (640, 0)];
    let candidates: Vec<(u32, u32)> = MBP_WINE_SIZES.iter().copied().chain(extra).collect();
    for (desktop, panel) in [(MORE_SPACE, MBP), (MORE_SPACE, (0, 0)), ((1728, 1117), MBP)] {
        let mut settable = select_mode_sizes(desktop, candidates.iter().copied());
        drop_sizes_above_panel(&mut settable, panel);
        for &size in &candidates {
            if size == desktop || size.0 == 0 || size.1 == 0 {
                continue;
            }
            assert_eq!(
                settable.contains(&size),
                fits_display(size, desktop, panel),
                "{size:?} on {desktop:?} with panel {panel:?}"
            );
        }
    }
}

#[test]
fn the_same_panel_with_retina_mode_off_serves_its_whole_list_unbounded() {
    let served = served_at((1728, 1117), &MBP_NORETINA_WINE_SIZES, 0);
    assert_eq!(served.len(), MBP_NORETINA_WINE_SIZES.len(), "{served:?}");
    assert_eq!(served.first(), Some(&(640, 480)));
    assert_eq!(served.last(), Some(&(1728, 1117)));
}

const PANEL_HOST_SIZES: [(u32, u32); 8] = [
    (2560, 1664),
    (1470, 956),
    (1470, 918),
    (1280, 832),
    (1280, 800),
    (1024, 666),
    (1024, 640),
    (960, 600),
];

#[test]
fn a_host_mode_list_serves_every_size_that_fits_on_the_desktop() {
    let expected = vec![
        (960, 600),
        (1024, 640),
        (1024, 666),
        (1280, 800),
        (1280, 832),
        (1470, 918),
        (1470, 956),
    ];
    assert_eq!(served_at((1470, 956), &PANEL_HOST_SIZES, 0), expected);
    assert_eq!(served_at((1470, 956), &PANEL_HOST_SIZES, 32), expected);
    assert_eq!(
        served_mode_indices(PANEL_HOST_SIZES, &expected),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
}

#[test]
fn a_bound_keeps_the_largest_sizes_and_the_desktop() {
    let served = served_at(MBP, &MBP_WINE_SIZES, 32);
    assert_eq!(served.len(), 32);
    for size in [(640, 480), (800, 600), (1280, 800)] {
        assert!(!served.contains(&size), "{size:?} served");
    }
    assert!(served.contains(&(1312, 820)));
    assert!(served.contains(&MBP));
    assert!(served.is_sorted(), "{served:?}");
}

#[test]
fn a_bound_at_or_above_the_size_count_changes_nothing() {
    let unbounded = served_at(MBP, &MBP_WINE_SIZES, 0);
    assert_eq!(served_at(MBP, &MBP_WINE_SIZES, 44), unbounded);
    assert_eq!(served_at(MBP, &MBP_WINE_SIZES, 43), unbounded);
}

#[test]
fn a_tight_bound_keeps_the_largest_by_pixel_count() {
    let settable = [(2560, 1600), (1920, 800), (1600, 1200), (640, 480)];
    assert_eq!(served_sizes(&settable, 2), vec![(1600, 1200), (2560, 1600)]);
    assert_eq!(
        served_sizes(&[(2000, 2000), (1000, 4000), (4000, 1000)], 2),
        vec![(2000, 2000), (4000, 1000)]
    );
}

#[test]
fn the_desktop_survives_a_bound_even_when_it_is_not_among_the_largest() {
    let settable = [(1024, 768), (3456, 2234), (2624, 1696), (640, 480)];
    assert_eq!(served_sizes(&settable, 2), vec![(1024, 768), (3456, 2234)]);
}

#[test]
fn a_bound_of_one_serves_the_desktop_alone() {
    assert_eq!(served_sizes(&[MBP, (640, 480), (2624, 1696)], 1), vec![MBP]);
}

#[test]
fn served_sizes_of_an_empty_settable_list_serves_nothing() {
    assert_eq!(served_sizes(&[], 5), [] as [(u32, u32); 0]);
    assert_eq!(served_sizes(&[], 0), [] as [(u32, u32); 0]);
}

#[test]
fn every_refresh_rate_of_a_served_size_is_served_lowest_first() {
    let modes = [
        ((1440, 900), 120),
        ((640, 480), 120),
        ((1440, 900), 60),
        ((3456, 2234), 120),
        ((640, 480), 60),
        ((1440, 900), 120),
        ((3456, 2234), 60),
        ((1168, 730), 120),
    ];
    assert_eq!(
        served_modes(modes, &[(640, 480), (1440, 900), (3456, 2234)]),
        vec![
            ((640, 480), 60),
            ((640, 480), 120),
            ((1440, 900), 60),
            ((1440, 900), 120),
            ((3456, 2234), 60),
            ((3456, 2234), 120),
        ]
    );
}

#[test]
fn a_default_rate_reads_as_the_desktops_and_the_desktop_mode_is_always_listed() {
    let listed = [((640, 480), 0), ((1024, 768), 1), ((2048, 1536), 0)];
    let modes = listed_modes(listed, ((2048, 1536), 60));
    assert_eq!(
        served_modes(modes, &[(640, 480), (1024, 768), (2048, 1536)]),
        vec![((640, 480), 60), ((1024, 768), 60), ((2048, 1536), 60)]
    );
    let modes = listed_modes([(MBP, 60)], (MBP, 120));
    assert_eq!(served_modes(modes, &[MBP]), vec![(MBP, 60), (MBP, 120)]);
}

#[test]
fn a_known_rate_passes_through_and_an_unknown_one_takes_the_fallback() {
    assert_eq!(effective_refresh(120, 60), 120);
    assert_eq!(effective_refresh(2, 60), 2);
    assert_eq!(effective_refresh(1, 60), 60);
    assert_eq!(effective_refresh(0, 75), 75);
}

fn fullscreen_params(refresh_hz: u32) -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        back_buffer_width: 1280,
        back_buffer_height: 720,
        back_buffer_format: 0,
        back_buffer_count: 1,
        multi_sample_type: 0,
        multi_sample_quality: 0,
        swap_effect: 0,
        device_window: 0,
        windowed: 0,
        enable_auto_depth_stencil: 0,
        auto_depth_stencil_format: 0,
        flags: 0,
        full_screen_refresh_rate_in_hz: refresh_hz,
        presentation_interval: 0,
    }
}

#[test]
fn a_fullscreen_device_reports_its_size_and_requested_rate() {
    let mode = fullscreen_display_mode(&fullscreen_params(60), 120);
    assert_eq!(
        (mode.width, mode.height, mode.refresh_rate, mode.format),
        (1280, 720, 60, D3DFMT_X8R8G8B8)
    );
}

#[test]
fn a_fullscreen_request_of_zero_or_one_reports_the_desktop_rate() {
    assert_eq!(
        fullscreen_display_mode(&fullscreen_params(0), 120).refresh_rate,
        120
    );
    assert_eq!(
        fullscreen_display_mode(&fullscreen_params(1), 120).refresh_rate,
        120
    );
}

#[test]
fn a_size_left_out_of_the_served_sizes_has_no_modes() {
    assert_eq!(
        served_modes([((1168, 730), 120), ((1168, 730), 60)], &[MBP]),
        [] as [((u32, u32), u32); 0]
    );
}
