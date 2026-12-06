use core::{
    cell::RefCell,
    ffi::c_void,
    sync::atomic::{AtomicU64, Ordering},
};
use std::{
    sync::{Condvar, LazyLock, Mutex, PoisonError},
    thread,
    time::Duration,
};

use rustc_hash::FxHashMap;
use winemetal_sys::Obj;

use super::{EventListener, Fence, Handle};

const DEVICE: u64 = 0x0d00;
const HELPER_QUEUE: u64 = 0x0e00;

struct ThreadState {
    next_shared: u64,
    next_gpu: u64,
    next_cmdbuf: u64,
    signaled: FxHashMap<u64, u64>,
    log: Vec<String>,
}

impl ThreadState {
    fn new() -> Self {
        Self {
            next_shared: 0x1001,
            next_gpu: 0x2001,
            next_cmdbuf: 0x3001,
            signaled: FxHashMap::default(),
            log: Vec::new(),
        }
    }
}

thread_local! {
    static STATE: RefCell<ThreadState> = RefCell::new(ThreadState::new());
}

#[derive(Default)]
struct ListenerRecord {
    started: bool,
    destroyed: bool,
    thread_name: String,
    events: Vec<&'static str>,
}

/// Per-listener state shared between the test thread and the `dxmt-event-list` thread.
///
/// A static: the winemetal listener C symbols (`SharedEventListener_*`) take only the listener's
/// `u64` handle across threads.
static LISTENERS: LazyLock<(Mutex<FxHashMap<u64, ListenerRecord>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(FxHashMap::default()), Condvar::new()));

/// Monotonic handle source for `SharedEventListener_create`.
///
/// A static: gives each test's listener a distinct handle in `LISTENERS`.
static NEXT_LISTENER: AtomicU64 = AtomicU64::new(0x4001);

fn push_log(line: String) {
    STATE.with_borrow_mut(|state| state.log.push(line));
}

fn take_log() -> Vec<String> {
    STATE.with_borrow_mut(|state| core::mem::take(&mut state.log))
}

fn reset() {
    STATE.with_borrow_mut(|state| *state = ThreadState::new());
    crate::fakes::log_object_calls(|op, obj| {
        push_log(format!("{op} {obj:#x}"));
    });
    crate::fakes::on_command_buffer(Some(fake_command_buffer));
}

fn fake_obj(handle: u64) -> Obj {
    // SAFETY: `handle` is a non-zero test token that `fakes::log_object_calls` tracks.
    unsafe { Obj::adopt(handle) }.expect("non-zero test handle")
}

#[unsafe(export_name = "MTLDevice_newSharedEvent")]
extern "C-unwind" fn fake_new_shared_event(device: u64) -> u64 {
    STATE.with_borrow_mut(|state| {
        let id = state.next_shared;
        state.next_shared += 1;
        state.signaled.insert(id, 0);
        state.log.push(format!(
            "MTLDevice_newSharedEvent device={device:#x} -> {id:#x}"
        ));
        id
    })
}

#[unsafe(export_name = "MTLDevice_newEvent")]
extern "C-unwind" fn fake_new_event(device: u64) -> u64 {
    STATE.with_borrow_mut(|state| {
        let id = state.next_gpu;
        state.next_gpu += 1;
        state
            .log
            .push(format!("MTLDevice_newEvent device={device:#x} -> {id:#x}"));
        id
    })
}

#[unsafe(export_name = "MTLSharedEvent_signaledValue")]
extern "C-unwind" fn fake_signaled_value(event: u64) -> u64 {
    STATE.with_borrow(|state| state.signaled.get(&event).copied().unwrap_or(0))
}

#[unsafe(export_name = "MTLSharedEvent_signalValue")]
extern "C-unwind" fn fake_signal_value(event: u64, value: u64) {
    STATE.with_borrow_mut(|state| {
        state.signaled.insert(event, value);
        state.log.push(format!(
            "MTLSharedEvent_signalValue event={event:#x} value={value}"
        ));
    });
}

#[unsafe(export_name = "MTLSharedEvent_waitUntilSignaledValue")]
extern "C-unwind" fn fake_wait_until_signaled_value(event: u64, value: u64, timeout: u64) -> bool {
    crate::fakes::notify_wait_until_signaled(event, value, timeout);
    STATE.with_borrow_mut(|state| {
        let current = state.signaled.get(&event).copied().unwrap_or(0);
        state.log.push(format!(
            "MTLSharedEvent_waitUntilSignaledValue event={event:#x} value={value} timeout={timeout}"
        ));
        current >= value
    })
}

fn fake_command_buffer(queue: u64) -> u64 {
    STATE.with_borrow_mut(|state| {
        let id = state.next_cmdbuf;
        state.next_cmdbuf += 1;
        state.log.push(format!(
            "MTLCommandQueue_commandBuffer queue={queue:#x} -> {id:#x}"
        ));
        id
    })
}

#[unsafe(export_name = "MTLCommandBuffer_encodeSignalEvent")]
extern "C-unwind" fn fake_encode_signal_event(cmdbuf: u64, event: u64, value: u64) {
    push_log(format!(
        "MTLCommandBuffer_encodeSignalEvent cmdbuf={cmdbuf:#x} event={event:#x} value={value}"
    ));
}

#[unsafe(export_name = "MTLCommandBuffer_commit")]
extern "C-unwind" fn fake_commit(cmdbuf: u64) {
    push_log(format!("MTLCommandBuffer_commit cmdbuf={cmdbuf:#x}"));
}

#[unsafe(export_name = "MTLSharedEvent_setWin32EventAtValue")]
extern "C-unwind" fn fake_set_win32_event_at_value(
    event: u64,
    listener: u64,
    nt_event: *mut c_void,
    value: u64,
) {
    push_log(format!(
        "MTLSharedEvent_setWin32EventAtValue shared={event:#x} listener={listener:#x} event={:#x} value={value}",
        nt_event.addr()
    ));
}

#[unsafe(export_name = "MTLSharedEvent_setWin32EventAtValues")]
extern "C-unwind" fn fake_set_win32_event_at_values(
    listener: u64,
    events: *const u64,
    values: *const u64,
    count: u32,
    needed: u32,
    nt_event: *mut c_void,
) {
    let n = usize::try_from(count).expect("count fits in usize");
    // SAFETY: `set_event_on_values` passes `events` with `count` elements.
    let events_slice = unsafe { core::slice::from_raw_parts(events, n) };
    // SAFETY: `set_event_on_values` passes `values` with `count` elements.
    let values_slice = unsafe { core::slice::from_raw_parts(values, n) };
    let formatted_events: Vec<String> = events_slice.iter().map(|h| format!("{h:#x}")).collect();
    push_log(format!(
        "MTLSharedEvent_setWin32EventAtValues listener={listener:#x} events=[{}] values={values_slice:?} count={count} needed={needed} event={:#x}",
        formatted_events.join(", "),
        nt_event.addr()
    ));
}

#[unsafe(export_name = "SharedEventListener_create")]
extern "C-unwind" fn fake_listener_create() -> u64 {
    let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
    let (lock, _) = &*LISTENERS;
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    map.insert(
        id,
        ListenerRecord {
            events: vec!["create"],
            ..ListenerRecord::default()
        },
    );
    id
}

#[unsafe(export_name = "SharedEventListener_start")]
extern "C-unwind" fn fake_listener_start(listener: u64) {
    let name = thread::current().name().unwrap_or("").to_owned();
    let (lock, cvar) = &*LISTENERS;
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rec) = map.get_mut(&listener) {
        rec.started = true;
        rec.thread_name = name;
        rec.events.push("start");
    }
    cvar.notify_all();
    while !map.get(&listener).is_some_and(|rec| rec.destroyed) {
        map = cvar.wait(map).unwrap_or_else(PoisonError::into_inner);
    }
    drop(map);
    // Pause briefly after destroy so a Drop implementation that forgets to wait for the thread
    // returns before "exit" is recorded.
    thread::sleep(Duration::from_millis(5));
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rec) = map.get_mut(&listener) {
        rec.events.push("exit");
    }
}

#[unsafe(export_name = "SharedEventListener_destroy")]
extern "C-unwind" fn fake_listener_destroy(listener: u64) {
    let (lock, cvar) = &*LISTENERS;
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rec) = map.get_mut(&listener) {
        rec.destroyed = true;
        rec.events.push("destroy");
    }
    drop(map);
    cvar.notify_all();
}

#[test]
fn lower_value_starts_a_generation() {
    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let fence = Fence::new(&device, &helper_queue);

    let first = fence.current();
    assert_eq!(first.shared.handle(), 0x1001);
    assert_eq!(first.gpu_shared.handle(), 0x1002);
    assert_eq!(first.gpu.handle(), 0x2001);

    fence.signal(10);
    assert_eq!(fence.completed_value(), 10);

    // Asking for an equal or higher value keeps the current generation.
    let same_equal = fence.ask(10);
    assert_eq!(same_equal.shared.handle(), 0x1001);
    assert_eq!(same_equal.gpu_shared.handle(), 0x1002);
    assert_eq!(same_equal.gpu.handle(), 0x2001);

    let same_higher = fence.ask(15);
    assert_eq!(same_higher.shared.handle(), 0x1001);
    assert_eq!(same_higher.gpu_shared.handle(), 0x1002);
    assert_eq!(same_higher.gpu.handle(), 0x2001);

    drop(first);
    drop(same_equal);
    drop(same_higher);
    take_log();

    // Asking for a lower value replaces the generation with a fresh shared + GPU event set and
    // releases the previous generation's events.
    let next = fence.ask(5);
    assert_eq!(next.shared.handle(), 0x1003);
    assert_eq!(next.gpu_shared.handle(), 0x1004);
    assert_eq!(next.gpu.handle(), 0x2002);
    assert_eq!(
        take_log(),
        vec![
            "MTLDevice_newSharedEvent device=0xd00 -> 0x1003",
            "MTLDevice_newSharedEvent device=0xd00 -> 0x1004",
            "MTLDevice_newEvent device=0xd00 -> 0x2002",
            "NSObject_release 0x1001",
            "NSObject_release 0x1002",
            "NSObject_release 0x2001",
        ]
    );
    assert_eq!(fence.completed_value(), 0);
}

#[test]
fn signal_uses_advance_shared_and_forward_respects_timeline_flag() {
    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let fence = Fence::new(&device, &helper_queue);
    take_log();

    // Value 0 leaves shared at 0 without extra signal calls.
    fence.signal(0);
    assert_eq!(take_log(), Vec::<String>::new());

    fence.signal(7);
    let log = take_log();
    if crate::settings::settings().enabled(crate::settings::Flags::SIGNAL_TIMELINE) {
        assert_eq!(
            log,
            vec![
                "MTLSharedEvent_signalValue event=0x1001 value=7",
                "MTLSharedEvent_signalValue event=0x1002 value=7",
            ]
        );
    } else {
        assert_eq!(
            log,
            vec![
                "MTLSharedEvent_signalValue event=0x1001 value=7",
                "MTLSharedEvent_signalValue event=0x1002 value=7",
                "MTLCommandQueue_commandBuffer queue=0xe00 -> 0x3001",
                "MTLCommandBuffer_encodeSignalEvent cmdbuf=0x3001 event=0x2001 value=7",
                "MTLCommandBuffer_commit cmdbuf=0x3001",
            ]
        );
    }

    // `forward` always encodes onto the helper queue when explicitly invoked.
    let generation = fence.current();
    fence.forward(&generation, 7);
    let next_cmdbuf =
        if crate::settings::settings().enabled(crate::settings::Flags::SIGNAL_TIMELINE) {
            "0x3001"
        } else {
            "0x3002"
        };
    assert_eq!(
        take_log(),
        vec![
            format!("MTLCommandQueue_commandBuffer queue=0xe00 -> {next_cmdbuf}"),
            format!("MTLCommandBuffer_encodeSignalEvent cmdbuf={next_cmdbuf} event=0x2001 value=7"),
            format!("MTLCommandBuffer_commit cmdbuf={next_cmdbuf}"),
        ]
    );

    // Lower value does not regress `advance_shared`.
    generation.advance_shared(3);
    assert_eq!(take_log(), Vec::<String>::new());
    assert_eq!(fence.completed_value(), 7);

    // `advance_cpu_shared` advances only `shared` without signaling `gpu_shared`.
    take_log();
    generation.record_gpu_shared_signal(12);
    assert!(generation.has_gpu_shared_signal(12));
    generation.advance_cpu_shared(12);
    assert_eq!(
        take_log(),
        vec!["MTLSharedEvent_signalValue event=0x1001 value=12"]
    );
    assert_eq!(fence.completed_value(), 12);

    assert!(fence.wait(12, 100));
    assert!(!fence.wait(13, 100));
}

#[test]
fn generation_timeline_aliases_single_signaler_guard_and_pruning() {
    use std::sync::Arc;

    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let fence = Fence::new(&device, &helper_queue);
    let generation = fence.current();
    let g2 = generation.clone();

    let tl1 = Arc::new(fake_obj(0x5001));
    let tl2 = Arc::new(fake_obj(0x5002));
    fake_signal_value(tl1.handle(), 0);
    fake_signal_value(tl2.handle(), 0);

    // Single queue with two pending aliases picks the smallest alias >= wait_val.
    // Cloned generation shares the same `Arc<GenerationInner>`.
    generation.record_timeline_alias(5, Arc::clone(&tl1), 10, true, false);
    generation.record_timeline_alias(12, Arc::clone(&tl1), 20, false, true);
    let hit = g2.lookup_timeline_alias(4).expect("single queue alias");
    assert_eq!(
        (hit.0.handle(), hit.1, hit.2, hit.3),
        (0x5001, 10, true, false)
    );
    let hit2 = generation
        .lookup_timeline_alias(8)
        .expect("single queue higher alias");
    assert_eq!(
        (hit2.0.handle(), hit2.1, hit2.2, hit2.3),
        (0x5001, 20, false, true)
    );

    // Second distinct queue signaling the same generation triggers multi-signaler fallback (None).
    g2.record_timeline_alias(15, Arc::clone(&tl2), 3, true, false);
    assert!(generation.lookup_timeline_alias(4).is_none());

    // Once tl1 reaches 10 on GPU, wait_val=5 sees completed alias immediately instead of waiting on tl2.
    fake_signal_value(tl1.handle(), 10);
    let done = generation
        .lookup_timeline_alias(5)
        .expect("completed alias");
    assert_eq!(
        (done.0.handle(), done.1, done.2, done.3),
        (0x5001, 10, true, false)
    );

    // Advancing shared to 12 through clone prunes entries <= 12, leaving only tl2's alias at 15.
    g2.advance_shared(12);
    let only_tl2 = generation
        .lookup_timeline_alias(14)
        .expect("only tl2 remains");
    assert_eq!(
        (only_tl2.0.handle(), only_tl2.1, only_tl2.2, only_tl2.3),
        (0x5002, 3, true, false)
    );

    // M5b: Direct GPU signal on `generation.shared` must prevent `advance_shared` from regressing signaledValue.
    let shared_handle = generation.shared.handle();
    STATE.with_borrow_mut(|s| {
        s.signaled.insert(shared_handle, 20);
    });
    take_log();
    g2.advance_shared(10);
    assert!(
        take_log().is_empty(),
        "advance_shared(10) must be a no-op when shared is already at 20 via GPU signal"
    );
    assert_eq!(
        STATE.with_borrow(|s| s.signaled.get(&shared_handle).copied().unwrap_or(0)),
        20
    );
}

#[test]
fn listener_registers_through_slot_104() {
    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let fence = Fence::new(&device, &helper_queue);
    let listener = EventListener::new();
    let listener_id = listener.handle();
    take_log();

    let win32_event: Handle = core::ptr::without_provenance_mut(0xdead_beef);
    listener.set_event_on_value(&fence, win32_event, 42);

    let expected_slot_104 = format!(
        "MTLSharedEvent_setWin32EventAtValue shared=0x1001 listener={listener_id:#x} event=0xdeadbeef value=42"
    );
    assert_eq!(
        take_log(),
        vec![
            "NSObject_retain 0x1001",
            expected_slot_104.as_str(),
            "NSObject_release 0x1001",
        ]
    );
}

#[test]
fn multiple_fences_through_slot_146() {
    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let f0 = Fence::new(&device, &helper_queue);
    let f1 = Fence::new(&device, &helper_queue);
    let f2 = Fence::new(&device, &helper_queue);
    let listener = EventListener::new();
    let listener_id = listener.handle();
    take_log();

    let win32_event: Handle = core::ptr::without_provenance_mut(0xcafe_babe);
    listener.set_event_on_values(&[&f0, &f1, &f2], &[10, 20, 30], true, win32_event);

    // Every fence's shared event is retained before slot 146 and released only after it returns.
    let expected_all = format!(
        "MTLSharedEvent_setWin32EventAtValues listener={listener_id:#x} events=[0x1001, 0x1003, 0x1005] values=[10, 20, 30] count=3 needed=3 event=0xcafebabe"
    );
    assert_eq!(
        take_log(),
        vec![
            "NSObject_retain 0x1001",
            "NSObject_retain 0x1003",
            "NSObject_retain 0x1005",
            expected_all.as_str(),
            "NSObject_release 0x1001",
            "NSObject_release 0x1003",
            "NSObject_release 0x1005",
        ]
    );

    listener.set_event_on_values(&[&f0, &f1, &f2], &[11, 22, 33], false, win32_event);
    let expected_any = format!(
        "MTLSharedEvent_setWin32EventAtValues listener={listener_id:#x} events=[0x1001, 0x1003, 0x1005] values=[11, 22, 33] count=3 needed=1 event=0xcafebabe"
    );
    assert_eq!(
        take_log(),
        vec![
            "NSObject_retain 0x1001",
            "NSObject_retain 0x1003",
            "NSObject_retain 0x1005",
            expected_any.as_str(),
            "NSObject_release 0x1001",
            "NSObject_release 0x1003",
            "NSObject_release 0x1005",
        ]
    );
}

#[test]
fn listener_drop_destroys_then_joins() {
    let listener = EventListener::new();
    let id = listener.handle();

    let (lock, cvar) = &*LISTENERS;
    let mut map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while !map.get(&id).is_some_and(|rec| rec.started) {
        map = cvar.wait(map).unwrap_or_else(PoisonError::into_inner);
    }
    assert_eq!(map[&id].thread_name, "dxmt-event-list");
    drop(map);

    drop(listener);

    let map = lock.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(map[&id].events, vec!["create", "start", "destroy", "exit"]);
}

#[test]
fn record_and_lookup_alias_do_not_prune_unsignaled_shared_before_callback_fires() {
    use std::sync::Arc;

    reset();
    let device = fake_obj(DEVICE);
    let helper_queue = fake_obj(HELPER_QUEUE);
    let fence = Fence::new(&device, &helper_queue);
    let generation = fence.current();

    let tl = Arc::new(fake_obj(0x5101));
    fake_signal_value(tl.handle(), 0);
    generation.advance_shared(9);

    // Record (10 -> tl, 100), then GPU advances tl to 100 before on_timeline_fire advances shared.
    generation.record_timeline_alias(10, Arc::clone(&tl), 100, true, true);
    fake_signal_value(tl.handle(), 100);

    // Recording future (11 -> tl, 101) while shared == 9 must NOT prune (10 -> tl, 100)!
    generation.record_timeline_alias(11, Arc::clone(&tl), 101, true, false);
    let hit11 = generation
        .lookup_timeline_alias(11)
        .expect("future alias 11 present");
    assert_eq!(
        (hit11.0.handle(), hit11.1, hit11.2, hit11.3),
        (0x5101, 101, true, false)
    );

    // Even after looking up 11, looking up 10 must STILL return satisfied (tl, 100), NOT 101!
    let hit10 = generation
        .lookup_timeline_alias(10)
        .expect("satisfied alias 10 must remain until shared reaches 10");
    assert_eq!(
        (hit10.0.handle(), hit10.1, hit10.2, hit10.3),
        (0x5101, 100, true, true)
    );

    // Once shared reaches 10, (10 -> tl, 100) is pruned and only 11 remains.
    generation.advance_shared(10);
    let after = generation.lookup_timeline_alias(10).expect("only 11 left");
    assert_eq!(
        (after.0.handle(), after.1, after.2, after.3),
        (0x5101, 101, true, false)
    );
}
