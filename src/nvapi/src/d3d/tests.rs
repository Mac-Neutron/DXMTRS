use core::{
    ffi::c_void,
    sync::atomic::{AtomicU32, Ordering},
};

use dxmt_util::com::{E_NOINTERFACE, Guid, Hresult, IUnknownVtbl, S_OK};

use super::{
    IID_D3D12_COMMAND_QUEUE, IID_D3D12_DEVICE, IID_ID3D12_OBJECT, REFLEX_IDS, extn_op_is_known,
    fill_sli, get_latency, get_sleep_status, query, query_with, reflex_query_enabled_with,
    reflex_supported_with, set_latency_marker, set_sleep_mode, sleep,
};
use crate::nv::{
    EXTN_OP_FP16_ATOMIC, EXTN_OP_SHFL, EXTN_OP_UINT64_ATOMIC, FrameReport,
    GET_SLEEP_STATUS_PARAMS_VER1, GetSleepStatusParams, INCOMPATIBLE_STRUCT_VERSION,
    INVALID_ARGUMENT, LATENCY_MARKER_PARAMS_VER1, LATENCY_RESULT_PARAMS_VER1, LatencyMarkerParams,
    LatencyResultParams, NOT_SUPPORTED, OK, SET_SLEEP_MODE_PARAMS_VER1, SetSleepModeParams,
    SliStateV1,
};

#[test]
fn the_three_probed_opcodes_are_known_and_the_rest_are_not() {
    for op in [EXTN_OP_UINT64_ATOMIC, EXTN_OP_SHFL, EXTN_OP_FP16_ATOMIC] {
        assert!(extn_op_is_known(op));
    }
    assert!(!extn_op_is_known(0));
    assert!(!extn_op_is_known(99));
}

#[test]
fn sli_is_one_afr_group_and_leaves_the_version() {
    let mut state = SliStateV1 {
        version: 7,
        max_num_afr_groups: 9,
        num_afr_groups: 9,
        current_afr_index: 9,
        next_frame_afr_index: 9,
        previous_frame_afr_index: 9,
        is_cur_afr_group_new: 9,
    };
    fill_sli(&mut state);
    assert_eq!(
        [
            state.version,
            state.max_num_afr_groups,
            state.num_afr_groups,
            state.current_afr_index
        ],
        [7, 1, 1, 0]
    );
    assert_eq!(
        [
            state.next_frame_afr_index,
            state.previous_frame_afr_index,
            state.is_cur_afr_group_new
        ],
        [0; 3]
    );
}

enum MockKind {
    D3d11,
    D3d12Device,
    D3d12Queue,
    D3d12Object,
}

#[repr(C)]
struct MockDevice {
    vtbl: *const IUnknownVtbl,
    kind: MockKind,
    refs: AtomicU32,
}

unsafe extern "system" fn mock_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: `this` points to a live `MockDevice`.
    let dev = unsafe { &*this.cast::<MockDevice>() };
    // SAFETY: `riid` is a valid `Guid` pointer.
    let iid = unsafe { riid.read_unaligned() };
    let matched = match dev.kind {
        MockKind::D3d11 => false,
        MockKind::D3d12Device => iid == IID_D3D12_DEVICE,
        MockKind::D3d12Queue => iid == IID_D3D12_COMMAND_QUEUE,
        MockKind::D3d12Object => iid == IID_ID3D12_OBJECT,
    };
    if matched {
        dev.refs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `out` is a writable pointer.
        unsafe { out.write(this) };
        return S_OK;
    }
    // SAFETY: `out` is a writable pointer.
    unsafe { out.write(core::ptr::null_mut()) };
    E_NOINTERFACE
}

unsafe extern "system" fn mock_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a live `MockDevice`.
    let dev = unsafe { &*this.cast::<MockDevice>() };
    dev.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn mock_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a live `MockDevice`.
    let dev = unsafe { &*this.cast::<MockDevice>() };
    dev.refs.fetch_sub(1, Ordering::Relaxed) - 1
}

static MOCK_VTBL: IUnknownVtbl = IUnknownVtbl {
    query_interface: mock_query_interface,
    add_ref: mock_add_ref,
    release: mock_release,
};

impl MockDevice {
    const fn new(kind: MockKind) -> Self {
        Self {
            vtbl: &raw const MOCK_VTBL,
            kind,
            refs: AtomicU32::new(1),
        }
    }
}

#[test]
fn d3d12_device_gets_not_supported_on_all_reflex_entry_points() {
    let mut dev = MockDevice::new(MockKind::D3d12Device);
    let dev_ptr = (&raw mut dev).cast::<c_void>();

    let mut sleep_status = GetSleepStatusParams {
        version: GET_SLEEP_STATUS_PARAMS_VER1,
        low_latency_mode: 7,
        fs_vrr: 8,
        cpl_vsync_on: 9,
        sleep_interval_us: 1234,
        use_game_sleep: 5,
        rsvd: [0xaa; 121],
    };
    assert_eq!(
        get_sleep_status(dev_ptr, &raw mut sleep_status),
        NOT_SUPPORTED
    );
    assert_eq!(sleep_status.low_latency_mode, 7);
    assert_eq!(sleep_status.sleep_interval_us, 1234);
    assert_eq!(sleep_status.use_game_sleep, 5);

    let sleep_mode = SetSleepModeParams {
        version: SET_SLEEP_MODE_PARAMS_VER1,
        low_latency_mode: 1,
        low_latency_boost: 1,
        minimum_interval_us: 0,
        use_markers_to_optimize: 1,
        rsvd: [0; 31],
    };
    assert_eq!(
        set_sleep_mode(dev_ptr, (&raw const sleep_mode).cast::<u32>()),
        NOT_SUPPORTED
    );

    let marker = LatencyMarkerParams {
        version: LATENCY_MARKER_PARAMS_VER1,
        frame_id: 1,
        marker_type: 0,
        rsvd0: 0,
        rsvd: [0; 56],
    };
    assert_eq!(
        set_latency_marker(dev_ptr, (&raw const marker).cast::<u32>()),
        NOT_SUPPORTED
    );

    assert_eq!(sleep(dev_ptr), NOT_SUPPORTED);

    let mut latency = LatencyResultParams {
        version: LATENCY_RESULT_PARAMS_VER1,
        frame_report: [const {
            FrameReport {
                times: [42; 14],
                gpu_active_render_time_us: 999,
                gpu_frame_time_us: 1500,
                rsvd: [0; 120],
            }
        }; 64],
        rsvd: [0; 32],
    };
    assert_eq!(get_latency(dev_ptr, &raw mut latency), NOT_SUPPORTED);
    assert_eq!(latency.frame_report[0].gpu_active_render_time_us, 999);
    assert_eq!(latency.frame_report[0].times[0], 42);
    assert_eq!(dev.refs.load(Ordering::Relaxed), 1);

    // Argument and version checks still precede the device probe.
    assert_eq!(
        get_sleep_status(core::ptr::null_mut(), &raw mut sleep_status),
        INVALID_ARGUMENT
    );
    sleep_status.version = 0;
    assert_eq!(
        get_sleep_status(dev_ptr, &raw mut sleep_status),
        INCOMPATIBLE_STRUCT_VERSION
    );
    assert_eq!(set_sleep_mode(dev_ptr, core::ptr::null()), INVALID_ARGUMENT);
    let bad_ver = 0u32;
    assert_eq!(
        set_latency_marker(dev_ptr, &raw const bad_ver),
        INCOMPATIBLE_STRUCT_VERSION
    );
    assert_eq!(sleep(core::ptr::null_mut()), INVALID_ARGUMENT);
    latency.version = 0;
    assert_eq!(
        get_latency(dev_ptr, &raw mut latency),
        INCOMPATIBLE_STRUCT_VERSION
    );
    assert_eq!(dev.refs.load(Ordering::Relaxed), 1);
}

#[test]
fn non_d3d12_device_keeps_ok_and_force_reflex_overrides_d3d12() {
    let mut d3d11_dev = MockDevice::new(MockKind::D3d11);
    let d3d11_ptr = (&raw mut d3d11_dev).cast::<c_void>();

    let mut sleep_status = GetSleepStatusParams {
        version: GET_SLEEP_STATUS_PARAMS_VER1,
        low_latency_mode: 7,
        fs_vrr: 8,
        cpl_vsync_on: 9,
        sleep_interval_us: 1234,
        use_game_sleep: 5,
        rsvd: [0; 121],
    };
    assert_eq!(get_sleep_status(d3d11_ptr, &raw mut sleep_status), OK);
    assert_eq!(sleep_status.low_latency_mode, 0);
    assert_eq!(sleep_status.sleep_interval_us, 0);

    let sleep_mode = SetSleepModeParams {
        version: SET_SLEEP_MODE_PARAMS_VER1,
        low_latency_mode: 1,
        low_latency_boost: 0,
        minimum_interval_us: 0,
        use_markers_to_optimize: 0,
        rsvd: [0; 31],
    };
    assert_eq!(
        set_sleep_mode(d3d11_ptr, (&raw const sleep_mode).cast::<u32>()),
        OK
    );

    let marker = LatencyMarkerParams {
        version: LATENCY_MARKER_PARAMS_VER1,
        frame_id: 2,
        marker_type: 1,
        rsvd0: 0,
        rsvd: [0; 56],
    };
    assert_eq!(
        set_latency_marker(d3d11_ptr, (&raw const marker).cast::<u32>()),
        OK
    );
    assert_eq!(sleep(d3d11_ptr), OK);

    let mut latency = LatencyResultParams {
        version: LATENCY_RESULT_PARAMS_VER1,
        frame_report: [const {
            FrameReport {
                times: [42; 14],
                gpu_active_render_time_us: 999,
                gpu_frame_time_us: 1500,
                rsvd: [0; 120],
            }
        }; 64],
        rsvd: [0; 32],
    };
    assert_eq!(get_latency(d3d11_ptr, &raw mut latency), OK);
    assert_eq!(latency.frame_report[0].gpu_active_render_time_us, 0);
    assert_eq!(latency.frame_report[0].times[0], 0);
    assert_eq!(d3d11_dev.refs.load(Ordering::Relaxed), 1);

    assert!(!reflex_supported_with(d3d11_ptr, false, false));
    assert!(reflex_supported_with(d3d11_ptr, false, true));
    assert!(reflex_supported_with(d3d11_ptr, true, false));
    assert_eq!(d3d11_dev.refs.load(Ordering::Relaxed), 1);

    let mut d3d12_dev = MockDevice::new(MockKind::D3d12Device);
    let d3d12_ptr = (&raw mut d3d12_dev).cast::<c_void>();
    assert!(!reflex_supported_with(d3d12_ptr, false, true));
    assert!(reflex_supported_with(d3d12_ptr, true, false));
    assert_eq!(d3d12_dev.refs.load(Ordering::Relaxed), 1);
}

#[test]
fn d3d12_command_queue_gets_not_supported_on_all_reflex_entry_points() {
    let mut dev = MockDevice::new(MockKind::D3d12Queue);
    let dev_ptr = (&raw mut dev).cast::<c_void>();

    let mut sleep_status = GetSleepStatusParams {
        version: GET_SLEEP_STATUS_PARAMS_VER1,
        low_latency_mode: 7,
        fs_vrr: 8,
        cpl_vsync_on: 9,
        sleep_interval_us: 1234,
        use_game_sleep: 5,
        rsvd: [0; 121],
    };
    assert_eq!(
        get_sleep_status(dev_ptr, &raw mut sleep_status),
        NOT_SUPPORTED
    );

    let sleep_mode = SetSleepModeParams {
        version: SET_SLEEP_MODE_PARAMS_VER1,
        low_latency_mode: 1,
        low_latency_boost: 1,
        minimum_interval_us: 0,
        use_markers_to_optimize: 1,
        rsvd: [0; 31],
    };
    assert_eq!(
        set_sleep_mode(dev_ptr, (&raw const sleep_mode).cast::<u32>()),
        NOT_SUPPORTED
    );

    let marker = LatencyMarkerParams {
        version: LATENCY_MARKER_PARAMS_VER1,
        frame_id: 1,
        marker_type: 0,
        rsvd0: 0,
        rsvd: [0; 56],
    };
    assert_eq!(
        set_latency_marker(dev_ptr, (&raw const marker).cast::<u32>()),
        NOT_SUPPORTED
    );

    assert_eq!(sleep(dev_ptr), NOT_SUPPORTED);

    let mut latency = LatencyResultParams {
        version: LATENCY_RESULT_PARAMS_VER1,
        frame_report: [const {
            FrameReport {
                times: [42; 14],
                gpu_active_render_time_us: 999,
                gpu_frame_time_us: 1500,
                rsvd: [0; 120],
            }
        }; 64],
        rsvd: [0; 32],
    };
    assert_eq!(get_latency(dev_ptr, &raw mut latency), NOT_SUPPORTED);
    assert_eq!(dev.refs.load(Ordering::Relaxed), 1);
}

#[test]
fn d3d12_object_gets_not_supported_unless_forced() {
    let mut obj = MockDevice::new(MockKind::D3d12Object);
    let obj_ptr = (&raw mut obj).cast::<c_void>();
    assert!(!reflex_supported_with(obj_ptr, false, true));
    assert!(reflex_supported_with(obj_ptr, true, false));
    assert_eq!(obj.refs.load(Ordering::Relaxed), 1);
}

#[test]
fn reflex_query_disabled_when_d3d12_or_streamline_loaded_unless_forced() {
    assert!(reflex_query_enabled_with(false, false));
    assert!(!reflex_query_enabled_with(false, true));
    assert!(reflex_query_enabled_with(true, false));
    assert!(reflex_query_enabled_with(true, true));

    for &id in &REFLEX_IDS {
        assert!(!query_with(id, true).is_null(), "0x{id:08x} enabled");
        assert!(query_with(id, false).is_null(), "0x{id:08x} disabled");
        // Host cfg(not(windows)) has no D3D12/Streamline DLLs loaded, so `query` keeps Reflex OK.
        assert!(!query(id).is_null(), "host query(0x{id:08x})");
    }
    // Non-Reflex D3D entry points remain unaffected even when Reflex query is disabled.
    assert!(!query_with(0x4b70_8b54, false).is_null());
}

#[test]
fn d3d12_is_extn_op_code_supported_returns_ok_and_writes_zero() {
    let ptr = query(0x3dfa_cec8);
    assert!(!ptr.is_null());
    // SAFETY: `query(0x3dfa_cec8)` returns `is_extn_op_code_supported` with `extern "C"` ABI.
    let func = unsafe {
        core::mem::transmute::<*mut c_void, extern "C" fn(*mut c_void, u32, *mut u8) -> i32>(ptr)
    };
    let mut supported = 1_u8;
    assert_eq!(
        func(
            core::ptr::null_mut(),
            EXTN_OP_UINT64_ATOMIC,
            &raw mut supported
        ),
        OK
    );
    assert_eq!(supported, 0);
}
