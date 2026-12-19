use super::*;
use crate::native::{Window, init_desktop};
use std::{
    cell::Cell,
    env,
    os::windows::process::CommandExt,
    process::Command,
    time::{Duration, Instant},
};
use windows::{
    Win32::System::{StationsAndDesktops::*, Threading::CREATE_NO_WINDOW},
    core::{HSTRING, w},
};

const PRIMARY: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(1));
const CURSOR: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(2));
const FOREGROUND: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(3));
const FORMER: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(4));
const NAMED: HMONITOR = HMONITOR(std::ptr::without_provenance_mut(5));
const NAMED_ID: u32 = 0x0102_0304;

thread_local! {
    pub(crate) static FOREGROUND_SAMPLE: Cell<(u64, HWND)> = const { Cell::new((0, HWND(std::ptr::null_mut()))) };
}

pub(super) fn record_foreground(hwnd: HWND) {
    FOREGROUND_SAMPLE.set((FOREGROUND_SAMPLE.get().0 + 1, hwnd));
}

#[test]
fn each_policy_selects_its_live_target_and_the_same_monitor_needs_no_move() {
    let sample = |p| {
        Some(match p {
            MonitorPolicy::Primary => PRIMARY,
            MonitorPolicy::Monitor(NAMED_ID) => NAMED,
            MonitorPolicy::Monitor(_) => PRIMARY,
            MonitorPolicy::Cursor => CURSOR,
            MonitorPolicy::Foreground => FOREGROUND,
        })
    };
    for (policy, monitor) in [
        (MonitorPolicy::Primary, PRIMARY),
        (MonitorPolicy::Monitor(NAMED_ID), NAMED),
        (MonitorPolicy::Cursor, CURSOR),
        (MonitorPolicy::Foreground, FOREGROUND),
    ] {
        let mut selection = Selection { pending: true };
        let pinned = matches!(policy, MonitorPolicy::Primary | MonitorPolicy::Monitor(_));
        let check_frame = || {
            assert!(!pinned, "Primary scanned the frame");
            false
        };
        assert_eq!(
            selection.next(policy, Some(FORMER), pinned, check_frame, sample),
            Some(monitor)
        );
        selection.pending = true;
        assert_eq!(
            selection.next(policy, Some(monitor), pinned, check_frame, sample),
            None
        );
        assert_eq!(
            selection.next(
                policy,
                Some(monitor),
                false,
                || panic!("idle frame scan"),
                |_| panic!("idle resample")
            ),
            None
        );
    }
    let mut selection = Selection { pending: true };
    assert_eq!(
        selection.next(
            MonitorPolicy::Foreground,
            Some(FORMER),
            false,
            || false,
            |_| None
        ),
        None
    );
}

#[test]
fn pinned_follow_policies_coalesce_events_and_resample_only_after_the_last_expanded_frame() {
    for policy in [MonitorPolicy::Cursor, MonitorPolicy::Foreground] {
        let mut selection = Selection::default();
        let latest = Cell::new(CURSOR);
        let samples = Cell::new(0);
        let sample = |p| {
            assert_eq!(p, policy);
            samples.set(samples.get() + 1);
            Some(latest.get())
        };
        for (captured_or_expanded, closing, target) in [
            (true, false, CURSOR),
            (true, true, PRIMARY),
            (false, true, FOREGROUND),
            (false, true, FORMER),
        ] {
            selection.pending = true;
            latest.set(target);
            assert_eq!(
                selection.next(
                    policy,
                    Some(FORMER),
                    captured_or_expanded,
                    || closing,
                    sample
                ),
                None
            );
        }
        assert_eq!(samples.get(), 0);
        latest.set(PRIMARY);
        assert_eq!(
            selection.next(policy, Some(FORMER), false, || false, sample),
            Some(PRIMARY)
        );
        assert_eq!(
            selection.next(policy, Some(PRIMARY), false, || false, sample),
            None
        );
        assert_eq!(samples.get(), 1);
    }
}

#[test]
fn unplug_forces_primary_then_resamples_following_once_even_without_another_event() {
    for (policy, pinned) in [
        (MonitorPolicy::Primary, true),
        (MonitorPolicy::Cursor, true),
        (MonitorPolicy::Foreground, true),
        (MonitorPolicy::Cursor, false),
        (MonitorPolicy::Foreground, false),
    ] {
        let mut selection = Selection { pending: !pinned };
        assert_eq!(
            selection.next(
                policy,
                None,
                pinned,
                || false,
                |p| {
                    assert_eq!(p, MonitorPolicy::Primary);
                    Some(PRIMARY)
                }
            ),
            Some(PRIMARY)
        );
        let next = selection.next(
            policy,
            Some(PRIMARY),
            false,
            || false,
            |p| {
                assert_eq!(p, policy);
                Some(CURSOR)
            },
        );
        assert_eq!(next, (policy != MonitorPolicy::Primary).then_some(CURSOR));
        assert!(!selection.pending);
    }

    // 指定显示器断开时经策略采样回退主屏；重新接回触发环境通知后自动迁回指定屏。
    let mut selection = Selection { pending: false };
    assert_eq!(
        selection.next(
            MonitorPolicy::Monitor(NAMED_ID),
            None,
            true,
            || panic!("fixed monitor policy scanned frame"),
            |p| {
                assert_eq!(p, MonitorPolicy::Monitor(NAMED_ID));
                Some(PRIMARY)
            }
        ),
        Some(PRIMARY)
    );
    assert!(!selection.pending);
    selection.pending = true;
    assert_eq!(
        selection.next(
            MonitorPolicy::Monitor(NAMED_ID),
            Some(PRIMARY),
            true,
            || panic!("fixed monitor policy scanned frame"),
            |p| {
                assert_eq!(p, MonitorPolicy::Monitor(NAMED_ID));
                Some(NAMED)
            }
        ),
        Some(NAMED)
    );
}

#[test]
fn cursor_motion_includes_absolute_origin_but_excludes_relative_button_or_wheel_packets() {
    let buttons = RAWMOUSE {
        Anonymous: RAWMOUSE_0 {
            Anonymous: RAWMOUSE_0_0 {
                usButtonFlags: RI_MOUSE_WHEEL as u16,
                usButtonData: WHEEL_DELTA as u16,
            },
        },
        ..Default::default()
    };
    assert!(!mouse_motion(buttons));
    assert!(mouse_motion(RAWMOUSE {
        lLastX: -1,
        ..buttons
    }));
    assert!(mouse_motion(RAWMOUSE {
        lLastY: 1,
        ..buttons
    }));
    assert!(mouse_motion(RAWMOUSE {
        usFlags: MOUSE_MOVE_ABSOLUTE,
        ..buttons
    }));
}

#[test]
fn only_visible_top_level_windows_and_application_classes_are_eligible() {
    assert!(visible_top_level(WS_VISIBLE | WS_POPUP));
    for style in [WS_POPUP, WS_VISIBLE | WS_MINIMIZE, WS_VISIBLE | WS_CHILD] {
        assert!(!visible_top_level(style));
    }
    for name in [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "MultitaskingViewFrame",
    ] {
        assert!(shell_class(&name.encode_utf16().collect::<Vec<_>>()));
    }
    assert!(!shell_class(
        &"CabinetWClass".encode_utf16().collect::<Vec<_>>()
    ));
}

#[test]
fn foreground_filters_geometry_but_resamples_even_a_superseded_activation() {
    let hwnd = HWND(std::ptr::without_provenance_mut(1));
    for (event, source, object, child) in [
        (EVENT_OBJECT_FOCUS, hwnd, OBJID_WINDOW, 0),
        (
            EVENT_OBJECT_LOCATIONCHANGE,
            HWND::default(),
            OBJID_WINDOW,
            0,
        ),
        (EVENT_OBJECT_LOCATIONCHANGE, hwnd, OBJID_CURSOR, 0),
        (EVENT_OBJECT_LOCATIONCHANGE, hwnd, OBJID_CARET, 0),
        (EVENT_OBJECT_LOCATIONCHANGE, hwnd, OBJID_CLIENT, 0),
        (EVENT_SYSTEM_MOVESIZEEND, hwnd, OBJID_WINDOW, 1),
        (EVENT_SYSTEM_FOREGROUND, hwnd, OBJID_CLIENT, 0),
    ] {
        assert!(!foreground_event(event, source, object.0, child, || {
            panic!("unrelated event queried HWNDs")
        }));
    }
    for source in [hwnd, HWND::default()] {
        assert!(foreground_event(
            EVENT_SYSTEM_FOREGROUND,
            source,
            OBJID_WINDOW.0,
            0,
            || { panic!("activation depends on the callback's stale HWND") }
        ));
    }
    for event in [EVENT_SYSTEM_MOVESIZEEND, EVENT_OBJECT_LOCATIONCHANGE] {
        for current_root in [false, true] {
            assert_eq!(
                foreground_event(event, hwnd, OBJID_WINDOW.0, 0, || current_root),
                current_root,
            );
        }
    }
}

fn queued_wake(hwnd: HWND) -> Option<MSG> {
    let mut msg = MSG::default();
    // SAFETY: Only remove foreground notifications posted to the fixture's own HWND.
    unsafe {
        PeekMessageW(
            &mut msg,
            Some(hwnd),
            FOREGROUND_CHANGED,
            FOREGROUND_CHANGED,
            PM_REMOVE,
        )
    }
    .as_bool()
    .then_some(msg)
}

#[test]
fn foreground_wakes_coalesce_and_retired_messages_cannot_consume_a_new_wake() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let window = Window::new(
        w!("Island monitor observation"),
        WINDOW_EX_STYLE(0),
        RECT::default(),
    )?;
    let mut tracker = Tracker::default();
    let mut retired_generation = None;

    for _ in 0..4 {
        tracker.set_policy(MonitorPolicy::Foreground, window.0)?;
        assert!(std::mem::take(&mut tracker.selection.pending));
        let Source::Foreground(events) = &tracker.source else {
            unreachable!()
        };
        let worker = Arc::downgrade(&events.wake);
        let generation = events.wake.generation;
        for _ in 0..8 {
            events.wake.post(window.0);
        }
        if let Some(retired) = retired_generation {
            let stale = queued_wake(window.0).expect("retired message still queued");
            assert_eq!(stale.wParam.0, retired);
            assert_ne!(retired, generation);
            tracker.message(&stale);
            assert!(!tracker.selection.pending);
        }
        let current = queued_wake(window.0).expect("current wake");
        assert_eq!(current.wParam.0, generation);
        assert!(queued_wake(window.0).is_none());
        tracker.message(&current);
        assert!(std::mem::take(&mut tracker.selection.pending));

        worker.upgrade().unwrap().post(window.0);
        tracker.set_policy(MonitorPolicy::Primary, window.0)?;
        assert!(
            worker.upgrade().is_none(),
            "retired worker still holds its destination"
        );
        retired_generation = Some(generation);
    }

    tracker.set_policy(MonitorPolicy::Foreground, window.0)?;
    let Source::Foreground(events) = &tracker.source else {
        unreachable!()
    };
    let worker = Arc::downgrade(&events.wake);
    events.wake.post(window.0);
    drop(tracker);
    assert!(
        worker.upgrade().is_none(),
        "UI shutdown left the worker alive"
    );
    Ok(())
}

const EXTERNAL_SOURCE: &str = "ISLAND_TEST_FOREGROUND_MONITOR_SOURCE";

/// None sends a burst of unrelated locations. Some sends one qualifying event.
pub(crate) fn external_events(ui: u32, event: Option<u32>) -> Result<(), Error> {
    let mut name = [0u16; 256];
    let mut bytes = 0;
    // SAFETY: The UI retains its desktop. UOI_NAME writes a terminated UTF-16 name
    // and its byte count, including the terminator, into the supplied buffers.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(GetThreadDesktop(ui)?.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            Some(&mut bytes),
        )?;
    }
    let desktop = String::from_utf16(&name[..bytes as usize / 2 - 1]).unwrap();
    let output = Command::new(env::current_exe()?)
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::external_foreground_events_resample_the_live_window"
            )
            .trim_start_matches("island_win::"),
            "--ignored",
            "--nocapture",
        ])
        .env(EXTERNAL_SOURCE, format!("{} {desktop}", event.unwrap_or(0)))
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    let expected = if event.is_some() { 1 } else { 72 };
    let receipt = format!("monitor events sent={expected}");
    assert!(
        output.status.success() && log.lines().any(|line| line == receipt),
        "{log}"
    );
    Ok(())
}

fn emit(event: u32) -> Result<(), Error> {
    let _apartment = init_desktop()?;
    let window = Window::new(
        w!("Island external monitor source"),
        WINDOW_EX_STYLE(0),
        RECT {
            right: 32,
            bottom: 32,
            ..Default::default()
        },
    )?;
    let sent = if event == 0 {
        window.show()?;
        // SAFETY: The fixture owns the parent and destroys its STATIC child first.
        let control = Window(unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                None,
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                8,
                8,
                Some(window.0),
                None,
                None,
                None,
            )?
        });
        // SAFETY: Check the producer's real HWND identities on the fixture desktop.
        unsafe {
            assert_ne!(GetForegroundWindow(), window.0);
            assert_eq!(GetAncestor(control.0, GA_ROOT), window.0);
        }
        let mut count = 0;
        for _ in 0..12 {
            for (target, object, child) in [
                (window.0, OBJID_WINDOW, CHILDID_SELF),
                (HWND::default(), OBJID_CURSOR, CHILDID_SELF),
                (window.0, OBJID_CARET, CHILDID_SELF),
                (control.0, OBJID_WINDOW, CHILDID_SELF),
                (window.0, OBJID_CLIENT, 1),
                (window.0, OBJID_WINDOW, 1),
            ] {
                // SAFETY: Only HWNDs and scalar MSAA identifiers cross the process boundary.
                unsafe {
                    NotifyWinEvent(EVENT_OBJECT_LOCATIONCHANGE, target, object.0, child as i32)
                };
                count += 1;
            }
            // A UI-owned OUTOFCONTEXT hook wakes even when it posts no message.
            thread::sleep(Duration::from_millis(8));
        }
        count
    } else {
        // SAFETY: Activation deliberately names a background HWND. Geometry names the actual
        // foreground root without moving it or changing which application has focus.
        unsafe {
            let foreground = GetForegroundWindow();
            let target = match event {
                EVENT_SYSTEM_FOREGROUND => {
                    assert_ne!(foreground, window.0);
                    window.0
                }
                EVENT_SYSTEM_MOVESIZEEND | EVENT_OBJECT_LOCATIONCHANGE => {
                    assert!(!foreground.is_invalid());
                    assert_eq!(GetAncestor(foreground, GA_ROOT), foreground);
                    foreground
                }
                _ => unreachable!(),
            };
            NotifyWinEvent(event, target, OBJID_WINDOW.0, CHILDID_SELF as i32);
        }
        1
    };
    eprintln!("monitor events sent={sent}");
    Ok(())
}

#[test]
#[ignore = "run alone with a visible external foreground application on the input desktop"]
fn external_foreground_events_resample_the_live_window() -> Result<(), Error> {
    if let Ok(request) = env::var(EXTERNAL_SOURCE) {
        let (event, name) = request.split_once(' ').unwrap();
        let event = event.parse().unwrap();
        let access = DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_CREATEWINDOW.0;
        // SAFETY: Open the named fixture desktop in this process. The guard outlives
        // the joined producer, including its HWNDs and its association with the desktop.
        let desktop = unsafe {
            Owned::new(OpenDesktopW(
                &HSTRING::from(name),
                Default::default(),
                false,
                access,
            )?)
        };
        let handle = desktop.0 as usize;
        return thread::spawn(move || {
            // SAFETY: The fresh producer selects the open desktop before creating any HWND.
            unsafe { SetThreadDesktop(HDESK(handle as *mut _))? };
            emit(event)
        })
        .join()
        .unwrap();
    }
    let _apartment = init_desktop()?;
    let window = Window::new(
        w!("Island foreground resample"),
        WINDOW_EX_STYLE(0),
        RECT::default(),
    )?;
    let mut tracker = Tracker::default();
    tracker.set_policy(MonitorPolicy::Foreground, window.0)?;
    let sample_target = |tracker: &mut Tracker| {
        tracker.target(Some(FORMER), false, || false, || panic!("sampled cursor"))
    };
    // SAFETY: Sample the interactive desktop without moving any window or taking focus.
    let (ui, foreground, monitor) = unsafe {
        let hwnd = GetForegroundWindow();
        assert!(
            external_window(hwnd).is_some(),
            "requires an eligible foreground application"
        );
        (
            GetCurrentThreadId(),
            hwnd,
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
        )
    };
    assert_ne!(monitor, FORMER);
    assert_eq!(sample_target(&mut tracker), Some(monitor));
    for event in [
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MOVESIZEEND,
        EVENT_OBJECT_LOCATIONCHANGE,
    ] {
        assert_eq!(sample_target(&mut tracker), None);
        external_events(ui, Some(event))?;
        let end = Instant::now() + Duration::from_secs(5);
        let msg = loop {
            if let Some(msg) = queued_wake(window.0) {
                break msg;
            }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "missing foreground event {event}");
            // SAFETY: The UI waits only for posted messages on its own queue.
            unsafe {
                MsgWaitForMultipleObjectsEx(
                    None,
                    left.as_millis() as u32 + 1,
                    QS_POSTMESSAGE,
                    Default::default(),
                );
            }
        };
        tracker.message(&msg);
        assert_eq!(sample_target(&mut tracker), Some(monitor));
        assert_eq!(FOREGROUND_SAMPLE.get().1, foreground);
    }
    Ok(())
}
