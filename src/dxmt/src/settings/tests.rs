use super::{Compression, Flags, Settings};

fn with(vars: &[(&str, &str)]) -> Settings {
    Settings::from_vars(|name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    })
}

#[test]
fn unset_variables_give_the_defaults() {
    let s = with(&[]);
    assert_eq!(s.d3d11_compression, Compression::Default);
    assert_eq!(s.d3d12_compression, Compression::Default);
    let mut expected = Flags::PRIVATE_HEAP
        | Flags::MERGE
        | Flags::DEFER_RESOLVES
        | Flags::SM6
        | Flags::INDIRECT_WITHOUT_ICB
        | Flags::DISCARD_LOAD_STORE
        | Flags::MERGE_EXTENDED
        | Flags::CONCURRENT_COMPUTE
        | Flags::GPU_FENCE_SIGNAL
        | Flags::UAV_LOSSLESS
        | Flags::UPSCALE_FAST
        | Flags::MAX_THREADS_HINT
        | Flags::BARRIER_PRECISE
        | Flags::DSV_PRUNE
        | Flags::DISCARD_STORE;
    if cfg!(not(windows)) {
        expected |= Flags::SIGNAL_TIMELINE;
    }
    assert_eq!(s.flags, expected);
    assert_eq!(s.capture_frame, None);
    assert_eq!((s.mtl_capture_enabled, s.capture_executable), (None, None));
}

#[test]
fn on_by_default_flags_turn_off_only_for_zero() {
    let s = with(&[
        ("DXMT_D3D12_PRIVATE", "0"),
        ("DXMT_D3D12_MERGE", "0"),
        ("DXMT_D3D12_SM6", "0"),
        ("DXMT_D3D12_DEFER_RESOLVES", "no"),
        ("DXMT_D3D12_INDIRECT", "icb"),
        ("DXMT_D3D12_DISCARD", "0"),
        ("DXMT_D3D12_MERGE_EXTENDED", "0"),
        ("DXMT_D3D12_CONCURRENT_COMPUTE", "0"),
        ("DXMT_D3D12_GPU_FENCE_SIGNAL", "0"),
        ("DXMT_D3D12_UAV_LOSSLESS", "0"),
        ("DXMT_D3D12_UPSCALE_FAST", "0"),
        ("DXMT_D3D12_MAX_THREADS_HINT", "0"),
        ("DXMT_D3D12_BARRIER_PRECISE", "0"),
        ("DXMT_D3D12_DSV_PRUNE", "0"),
        ("DXMT_D3D12_DISCARD_STORE", "0"),
        ("DXMT_D3D12_SIGNAL_TIMELINE", "0"),
    ]);
    assert_eq!(s.flags, Flags::DEFER_RESOLVES);

    let s = with(&[("DXMT_D3D12_DISCARD", "no")]);
    assert!(s.flags.contains(Flags::DISCARD_LOAD_STORE));
    assert_eq!(
        with(&[("DXMT_D3D12_SIGNAL_TIMELINE", "no")]).enabled(Flags::SIGNAL_TIMELINE),
        cfg!(not(windows))
    );
}

#[test]
fn off_by_default_flags_turn_on_only_for_one() {
    assert!(with(&[("DXMT_STATS", "1")]).enabled(Flags::STATS));
    assert!(!with(&[("DXMT_STATS", "true")]).enabled(Flags::STATS));
    assert!(with(&[("DXMT_D3D12_MEMORYLESS", "1")]).enabled(Flags::MEMORYLESS));
    assert!(!with(&[("DXMT_D3D12_ADVERTISE_NUMA", "0")]).enabled(Flags::ADVERTISE_NUMA));
    assert!(!with(&[]).enabled(Flags::GPU_TIMESTAMPS));
    assert!(with(&[("DXMT_D3D12_GPU_TIMESTAMPS", "1")]).enabled(Flags::GPU_TIMESTAMPS));
    assert!(!with(&[("DXMT_D3D12_GPU_TIMESTAMPS", "true")]).enabled(Flags::GPU_TIMESTAMPS));
    assert!(!with(&[("DXMT_D3D12_GPU_TIMESTAMPS", "0")]).enabled(Flags::GPU_TIMESTAMPS));
    assert!(with(&[("DXMT_D3D12_NATIVE_16BIT", "1")]).enabled(Flags::NATIVE_16BIT_OPS));
    assert!(!with(&[("DXMT_D3D12_NATIVE_16BIT", "true")]).enabled(Flags::NATIVE_16BIT_OPS));
    assert!(!with(&[]).enabled(Flags::ORDER_PRECISE));
    assert!(with(&[("DXMT_D3D12_ORDER_PRECISE", "1")]).enabled(Flags::ORDER_PRECISE));
    assert!(!with(&[("DXMT_D3D12_ORDER_PRECISE", "true")]).enabled(Flags::ORDER_PRECISE));
    assert!(!with(&[("DXMT_D3D12_ORDER_PRECISE", "0")]).enabled(Flags::ORDER_PRECISE));
    assert!(!with(&[]).enabled(Flags::MERGE_SUPERSET));
    assert!(with(&[("DXMT_D3D12_MERGE_SUPERSET", "1")]).enabled(Flags::MERGE_SUPERSET));
    assert!(!with(&[("DXMT_D3D12_MERGE_SUPERSET", "true")]).enabled(Flags::MERGE_SUPERSET));
    assert!(!with(&[("DXMT_D3D12_MERGE_SUPERSET", "0")]).enabled(Flags::MERGE_SUPERSET));
    assert_eq!(
        with(&[]).enabled(Flags::SIGNAL_TIMELINE),
        cfg!(not(windows))
    );
    assert_eq!(
        with(&[("DXMT_D3D12_SIGNAL_TIMELINE", "1")]).enabled(Flags::SIGNAL_TIMELINE),
        cfg!(not(windows))
    );
    assert_eq!(
        with(&[("DXMT_D3D12_SIGNAL_TIMELINE", "true")]).enabled(Flags::SIGNAL_TIMELINE),
        cfg!(not(windows))
    );
    assert!(!with(&[("DXMT_D3D12_SIGNAL_TIMELINE", "0")]).enabled(Flags::SIGNAL_TIMELINE));
}

#[test]
fn compression_modes() {
    assert_eq!(
        with(&[("DXMT_D3D11_COMPRESSION", "0")]).d3d11_compression,
        Compression::Off
    );
    assert_eq!(
        with(&[("DXMT_D3D12_COMPRESSION", "rt")]).d3d12_compression,
        Compression::RenderTargets
    );
    assert_eq!(
        with(&[("DXMT_D3D12_COMPRESSION", "1")]).d3d12_compression,
        Compression::Default
    );
    assert_eq!(
        with(&[("DXMT_D3D12_COMPRESSION", "")]).d3d12_compression,
        Compression::Default
    );
}

/// The strict parse core always had: the trimmed value is a number above 0, or no capture.
#[test]
fn capture_frame_parse_is_strict() {
    assert_eq!(
        with(&[("DXMT_CAPTURE_FRAME", " 12 ")]).capture_frame,
        Some(12)
    );
    for value in ["0", "-1", "12abc", "", "abc"] {
        let s = with(&[("DXMT_CAPTURE_FRAME", value)]);
        assert_eq!(s.capture_frame, None, "{value:?}");
        assert!(s.enabled(Flags::CAPTURE_FRAME_SET));
    }
}
