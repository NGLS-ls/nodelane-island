use super::*;
use island_core::activity::{AlertEndReason, AlertId, AlertSnapshot, InterruptionLevel};
use std::{
    env,
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
};
use windows::Win32::{System::Threading::CREATE_NO_WINDOW, UI::Accessibility::NotifyWinEvent};
use windows::core::BOOL;

#[path = "selector.rs"]
mod selector;

const EVENT_SOURCE: &str = "ISLAND_TEST_EXTERNAL_WINEVENT_SOURCE";
const FOCUS_DESKTOP: &str = "ISLAND_TEST_FOCUS_DESKTOP";
const READY: u32 = WM_APP + 40;
const SENT: u32 = WM_APP + 41;
const CLOAK: u32 = WM_APP + 42;
const RECORD: u32 = WM_APP + 43;
const EMIT: u32 = WM_APP + 50;
const THREAD_MESSAGES: HWND = HWND(-1isize as *mut _);
const EVENTS: [u32; 5] = [
    EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_CAPTURESTART,
    EVENT_SYSTEM_MOVESIZESTART,
    EVENT_SYSTEM_MENUSTART,
    EVENT_SYSTEM_MENUPOPUPSTART,
];

fn post(hwnd: HWND, message: u32, w: usize, l: isize) -> Result<(), Error> {
    // SAFETY: Only integer values and opaque HWNDs cross these fixture process boundaries.
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(w), LPARAM(l))? };
    Ok(())
}

fn receive(hwnd: HWND, first: u32, last: u32) -> MSG {
    let end = Instant::now() + Duration::from_secs(5);
    let mut msg = MSG::default();
    loop {
        // SAFETY: Only messages for this thread's owned HWND are removed.
        if unsafe { PeekMessageW(&mut msg, Some(hwnd), first, last, PM_REMOVE) }.as_bool() {
            return msg;
        }
        let left = end.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out waiting for messages {first}..={last}"
        );
        // SAFETY: Wait for this thread's posted messages, with no borrowed handles.
        let status = unsafe {
            MsgWaitForMultipleObjectsEx(
                None,
                left.as_millis() as u32 + 1,
                QS_POSTMESSAGE | QS_SENDMESSAGE,
                Default::default(),
            )
        };
        assert_eq!(
            status, WAIT_OBJECT_0,
            "waiting for messages {first}..={last}"
        );
    }
}

fn serve(parent: HWND) -> Result<(), Error> {
    let desktop = env::var_os(FOCUS_DESKTOP)
        .map(|name| {
            use windows::{
                Win32::System::StationsAndDesktops::*,
                core::{HSTRING, Owned},
            };
            // SAFETY: This fresh fixture thread has no HWND yet. Its parent retains the desktop.
            unsafe {
                let desktop = Owned::new(OpenDesktopW(
                    &HSTRING::from(name),
                    Default::default(),
                    false,
                    GENERIC_ALL.0,
                )?);
                SetThreadDesktop(*desktop)?;
                Ok::<_, Error>(desktop)
            }
        })
        .transpose()?;
    let _apartment = init_desktop()?;
    let window = Window::new(
        w!("Island external WinEvent source"),
        WINDOW_EX_STYLE(0),
        RECT::default(),
    )?;
    let sibling = Window::new(
        w!("Island external WinEvent sibling"),
        WINDOW_EX_STYLE(0),
        RECT::default(),
    )?;
    if desktop.is_some() {
        window.visible(true);
    }
    post(parent, READY, window.0.0 as usize, sibling.0.0 as isize)?;
    let mut recording = None;
    let mut msg = MSG::default();
    loop {
        // SAFETY: Retrieve messages for the two windows owned by this thread.
        match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
            -1 => return Err(windows::core::Error::from_thread().into()),
            0 => return Ok(()),
            _ => {}
        }
        if msg.hwnd == window.0 && msg.message == RECORD {
            // 与偏好进程一样，跨进程标记宿主输入窗，回执只携带录制序号。
            drop(recording.take());
            if msg.wParam.0 != 0 {
                recording = Some(keyboard::Recording::begin(parent.0 as u64)?);
            }
            let id = recording.as_ref().map_or(0, |r| r.1);
            post(parent, SENT, id as usize, RECORD as isize)?;
        } else if msg.hwnd == window.0 && msg.message == CLOAK {
            use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
            let value = BOOL(msg.wParam.0 as i32);
            // SAFETY: DWM 只允许窗口所属进程设置 DWMWA_CLOAK，传入一个有效 BOOL。
            unsafe {
                DwmSetWindowAttribute(
                    window.0,
                    DWMWA_CLOAK,
                    (&raw const value).cast(),
                    size_of::<BOOL>() as u32,
                )?;
            }
            post(parent, SENT, window.0.0 as usize, CLOAK as isize)?;
        } else if msg.hwnd == window.0
            && let Some(event) = msg.message.checked_sub(EMIT).filter(|e| EVENTS.contains(e))
        {
            let target = HWND(msg.lParam.0 as *mut _);
            let object = msg.wParam.0 as i32;
            let child = (msg.wParam.0 >> 32) as i32;
            // SAFETY: NotifyWinEvent accepts a live window and scalar MSAA identifiers.
            unsafe { NotifyWinEvent(event, target, object, child) };
            post(parent, SENT, window.0.0 as usize, event as isize)?;
        } else {
            // SAFETY: USER32 supplied this MSG on the window's own thread.
            unsafe { DispatchMessageW(&msg) };
        }
    }
}

pub(super) struct Source {
    process: Child,
    parent: HWND,
    pub(super) window: HWND,
    pub(super) sibling: HWND,
}

impl Source {
    fn start(parent: HWND) -> Result<Self, Error> {
        Self::on_desktop(parent, None)
    }

    pub(super) fn on_desktop(parent: HWND, desktop: Option<&str>) -> Result<Self, Error> {
        let mut command = Command::new(env::current_exe()?);
        if let Some(name) = desktop {
            command.env(FOCUS_DESKTOP, name);
        }
        let process = command
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::external_interaction_winevents_close_only_when_the_cursor_is_outside"
                )
                .trim_start_matches("island_win::"),
                "--ignored",
                "--test-threads=1",
            ])
            .env(EVENT_SOURCE, (parent.0 as usize).to_string())
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;
        let mut source = Self {
            process,
            parent,
            window: HWND::default(),
            sibling: HWND::default(),
        };
        let ready = receive(parent, READY, READY);
        source.window = HWND(ready.wParam.0 as *mut _);
        source.sibling = HWND(ready.lParam.0 as *mut _);
        for hwnd in [source.window, source.sibling] {
            let mut pid = 0;
            // SAFETY: Both handles are retained by the child until its pump exits.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                assert_ne!(
                    GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                    0
                );
            }
            assert_eq!(pid, source.process.id());
        }
        Ok(source)
    }

    fn emit(
        &self,
        target: HWND,
        event: u32,
        object: OBJECT_IDENTIFIER,
        child: u32,
    ) -> Result<(), Error> {
        let ids = (u64::from(child) << 32) | u64::from(object.0 as u32);
        post(self.window, EMIT + event, ids as usize, target.0 as isize)?;
        let sent = receive(self.parent, SENT, SENT);
        assert_eq!(
            (sent.wParam.0, sent.lParam.0),
            (self.window.0 as usize, event as isize)
        );
        Ok(())
    }

    fn window_event(&self, event: u32) -> Result<(), Error> {
        self.emit(self.window, event, OBJID_WINDOW, CHILDID_SELF)
    }

    pub(super) fn cloak(&self, enabled: bool) -> Result<(), Error> {
        post(self.window, CLOAK, enabled as usize, 0)?;
        assert_eq!(receive(self.parent, SENT, SENT).lParam.0, CLOAK as isize);
        Ok(())
    }

    pub(super) fn record(&self, enabled: bool) -> Result<u64, Error> {
        post(self.window, RECORD, enabled as usize, 0)?;
        let sent = receive(self.parent, SENT, SENT);
        assert_eq!(sent.lParam.0, RECORD as isize);
        Ok(sent.wParam.0 as u64)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if self.window.is_invalid() || post(self.window, WM_CLOSE, 0, 0).is_err() {
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
    }
}

fn place(hwnd: HWND, center: Option<POINT>) -> Result<(), Error> {
    let p = center.unwrap_or_default();
    let visibility = if center.is_some() {
        SWP_SHOWWINDOW
    } else {
        SWP_HIDEWINDOW
    };
    // SAFETY: Only the fixture's cooperative child windows are repositioned, without activation.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            p.x - 2,
            p.y - 2,
            5,
            5,
            SWP_NOACTIVATE | visibility,
        )?;
        assert_eq!(IsWindowVisible(hwnd).as_bool(), center.is_some());
    }
    Ok(())
}

#[test]
fn monitor_observation_accepts_a_visible_external_root_and_rejects_hidden_and_own_windows()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let window = Window::new(
        w!("Island monitor test"),
        WINDOW_EX_STYLE(0),
        RECT::default(),
    )?;
    let source = Source::start(window.0)?;
    assert!(crate::monitor::external_window(source.window).is_none());
    // Keep the fixture offscreen and leave the user's foreground window active.
    let offscreen = POINT {
        x: -30000,
        y: -30000,
    };
    place(source.window, Some(offscreen))?;
    assert!(crate::monitor::external_window(source.window).is_some());
    place(window.0, Some(offscreen))?;
    assert!(crate::monitor::external_window(window.0).is_none());
    place(source.window, None)?;
    assert!(crate::monitor::external_window(source.window).is_none());
    Ok(())
}

fn cursor() -> Result<POINT, Error> {
    let mut p = POINT::default();
    // SAFETY: The explicit serial test runs on the readable input desktop.
    unsafe { GetCursorPos(&mut p)? };
    Ok(p)
}

// Translate the Island's screen origin rather than moving the hardware cursor.
fn align(app: &mut App, source: &Source, point: Point) -> Result<POINT, Error> {
    let current = cursor()?;
    let from = app.display.screen(point);
    for r in [&mut app.display.rect, &mut app.display.work] {
        r.left += current.x - from.x;
        r.right += current.x - from.x;
        r.top += current.y - from.y;
        r.bottom += current.y - from.y;
    }
    app.input_window.position(app.display.work)?;
    app.region
        .update(&app.input_window, app.display, app.stage.frame())?;
    app.input_window.show()?;
    place(source.window, Some(current))?;
    // SAFETY: Query which actual HWND covers the sampled screen point.
    assert_eq!(unsafe { WindowFromPoint(current) }, source.window);
    Ok(current)
}

fn interaction(app: &App, expected: u32, at: POINT) -> MSG {
    loop {
        let msg = receive(THREAD_MESSAGES, hook::DOWN, hook::WINDOW_INTERACTION);
        if matches!(
            msg.message,
            hook::DOWN | hook::POINTER_INTERACTION | hook::WINDOW_INTERACTION
        ) {
            assert_eq!(msg.message, expected);
            assert_eq!(
                app.hook.as_ref().unwrap().take_window_interaction(&msg),
                Some(at)
            );
            return msg;
        }
    }
}

fn installed(app: &mut App, now: Duration) -> Result<(), Error> {
    app.sync_hook(now)?;
    let hook = app.hook.as_ref().unwrap();
    while receive(THREAD_MESSAGES, hook::INSTALLED, hook::INSTALLED)
        .wParam
        .0
        != hook.activation()
    {}
    assert!(hook.take_cursor_update()?);
    Ok(())
}

#[test]
fn pending_hit_test_allows_reading_changes_collapse_reopen_and_quit() -> Result<(), Error> {
    use std::sync::mpsc;
    let _mouse = super::monitor::raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let source = Source::start(app.input_window.0)?;
    let source_id = source.window.0 as usize;
    let target = app.input_window.0.0 as usize;
    let (entered, blocked) = mpsc::channel();
    let (answered, reply) = mpsc::channel();
    hook::tests::BEFORE_INSTALL.set(Some(Box::new(move || {
        hook::tests::WINDOW_QUERY.set(Some((
            source_id,
            Box::new(move || {
                entered.send(hook::tests::current_worker()).unwrap();
                // SAFETY: Only scalar coordinates are sent to the UI. The finite timeout
                // breaks the original wait cycle if a regression makes the UI join us.
                let result = unsafe {
                    SendMessageTimeoutW(
                        HWND(target as *mut _),
                        WM_NCHITTEST,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_BLOCK,
                        5000,
                        None,
                    )
                };
                let _ = answered.send(result.0 != 0);
            }),
        )));
    })));
    let mut now = Duration::ZERO;
    app.stage.handle(activity("reading", 1), now);
    settle(&mut app.stage, &mut now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), now);
    app.stage.handle(Input::Up(anchor), now);
    CURSOR.set(Some(None));
    installed(&mut app, now)?;
    let retired = app.hook.as_ref().unwrap().activation();
    assert!(app.hook.as_ref().unwrap().reading_cursor());

    // Do not pump to acknowledge the child. Its real out-of-process capture event
    // enters the worker callback and issues the synchronous query to this UI.
    post(
        source.window,
        EMIT + EVENT_SYSTEM_CAPTURESTART,
        OBJID_WINDOW.0 as u32 as usize,
        source_id as isize,
    )?;
    let timeout = Duration::from_secs(5);
    let old_worker = blocked.recv_timeout(timeout).unwrap();
    // SAFETY: Observe a pending sent message without dispatching it or borrowing a handle.
    assert_eq!(
        unsafe { MsgWaitForMultipleObjectsEx(None, 5000, QS_SENDMESSAGE, MWMO_INPUTAVAILABLE) },
        WAIT_OBJECT_0
    );
    app.tracking_leave = true;
    app.sync_hook(now)?;
    assert!(!app.hook.as_ref().unwrap().reading_cursor());
    app.tracker
        .set_policy(MonitorPolicy::Cursor, app.render_window.0)?;
    app.tracking_leave = false;
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());

    app.stage.handle(Input::OutsideDown, now);
    app.sync_hook(now)?;
    assert!(app.hook.is_none());
    let (started, starting) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    hook::tests::BEFORE_INSTALL.set(Some(Box::new(move || {
        started.send(hook::tests::current_worker()).unwrap();
        let _ = gate.recv_timeout(timeout);
    })));
    let alert = push_alert(&mut app, "reopened", DEFAULT_ALERT_CHANNEL, now);
    app.sync_hook(now)?;
    assert!(app.hook.is_none());
    app.stage.handle(Input::BeginNavigation, now);
    app.sync_hook(now)?;
    let new_worker = starting.recv_timeout(timeout).unwrap();
    let stale = MSG {
        message: hook::DOWN,
        wParam: WPARAM(retired),
        ..Default::default()
    };
    assert!(app.hook.as_ref().unwrap().take_down(&stale).is_none());
    app.pointer_message(&stale, now)?;
    assert!(app.stage.navigating());
    assert_eq!(
        app.stage.arbiter().decision().expanded,
        Some(Owner::Alert(alert))
    );
    assert_eq!(
        reply.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "UI waited for its own hit test"
    );
    // SAFETY: PeekMessage dispatches the UI's pending sent WM_NCHITTEST.
    unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
    }
    assert!(reply.recv_timeout(timeout).unwrap(), "hit test timed out");
    hook::tests::assert_exited(old_worker);

    run_app(app, Options::default(), |out| {
        out.quit()?;
        Ok(|_| {})
    })?;
    release
        .send(())
        .expect("quit waited for the installing worker");
    hook::tests::assert_exited(new_worker);
    CURSOR.set(None);
    Ok(())
}

fn deliver(
    app: &mut App,
    source: &Source,
    event: u32,
    at: POINT,
    now: Duration,
) -> Result<MSG, Error> {
    source.window_event(event)?;
    let kind = match event {
        EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => hook::WINDOW_INTERACTION,
        _ => hook::POINTER_INTERACTION,
    };
    let msg = interaction(app, kind, at);
    app.pointer_message(&msg, now)?;
    Ok(msg)
}

fn open_left(app: &mut App, now: &mut Duration) -> Result<Point, Error> {
    settle(&mut app.stage, now);
    let dock = BlobId::Anchor(Anchor::Dock);
    let first = app.stage.segments(&dock).next().unwrap().rect;
    let clicked = Point::new(first.x + 4., first.midpoint().y);
    app.stage.handle(Input::Down(clicked, Gesture::Left), *now);
    app.stage.handle(Input::Up(clicked), *now);
    settle(&mut app.stage, now);
    assert!(app.stage.segments(&dock).next().unwrap().rect.width.abs() < 0.01);
    // The click above is synthetic. Both startup samples must see that same
    // screen point before align places the fixture under the hardware cursor.
    let previous = CURSOR.replace(Some(Some(app.display.screen(clicked))));
    let setup = installed(app, *now).and_then(|()| app.sync_cursor(*now));
    CURSOR.set(previous);
    setup?;
    assert!(app.stage.keeps_user_expansion(clicked));
    Ok(clicked)
}

fn bounds(app: &App, id: BlobId) -> island_core::view::Rect {
    app.stage
        .frame()
        .blobs
        .iter()
        .find(|b| b.id == id)
        .unwrap()
        .contour
        .rect()
}

pub(super) fn push_alert(app: &mut App, name: &str, channel: &str, now: Duration) -> AlertId {
    let id = AlertId::new("region", name);
    let mut alert = AlertSnapshot::new(id.clone(), ActivityViews::default());
    alert.channel = channel.into();
    app.stage
        .handle(Input::Command(HostCommand::Alert(Box::new(alert))), now);
    id
}

fn check_activity(app: &mut App, near: &Source, now: &mut Duration) -> Result<(), Error> {
    let active = Owner::Activity(ActivityId::new("region", "first"));
    for event in EVENTS {
        let click = open_left(app, now)?;
        let expanded = bounds(app, BlobId::Expanded(Anchor::Dock));
        let anchor = bounds(app, BlobId::Anchor(Anchor::Dock));
        let center = expanded.midpoint();
        let old_slot = Point::new(click.x + 1., click.y);
        let mut edge = app
            .display
            .screen(Point::new(center.x, expanded.bottom() + 12.));
        if app.display.point(edge).y > expanded.bottom() + 12. {
            edge.y -= 1;
        }
        let margin = app.display.point(edge);
        let outside = app.display.point(POINT {
            y: edge.y + 1,
            ..edge
        });
        for p in [old_slot, margin, center] {
            let at = align(app, near, p)?;
            let sample = app.display.point(at);
            if p == old_slot {
                assert!(sample.distance(click) < 2.);
                for rect in [anchor, expanded] {
                    assert!(!rect.outset(12.).contains(sample.x, sample.y));
                }
            }
            let hrgn = OwnedRegion::from_window(app.input_window.0);
            assert_eq!(hrgn.contains(at, app.display), p == center);
            assert!(app.stage.keeps_user_expansion(sample));
            if event == EVENT_SYSTEM_CAPTURESTART && p == center {
                app.pointer_motion(at, *now, false)?;
                let due = Some(*now + Duration::from_millis(450));
                assert_eq!(app.stage.collapse_deadline(), due);
                *now += Duration::from_millis(10);
                app.pointer_motion(at, *now, false)?;
                assert_eq!(app.stage.collapse_deadline(), due);
            }
            deliver(app, near, event, at, *now)?;
            assert_eq!(
                app.stage.arbiter().decision().expanded.as_ref(),
                Some(&active)
            );
        }
        let at = align(app, near, outside)?;
        assert!(!app.stage.keeps_user_expansion(app.display.point(at)));
        let queued =
            (event == EVENT_SYSTEM_MOVESIZESTART).then(|| push_alert(app, "queued", "alert", *now));
        let msg = deliver(app, near, event, at, *now)?;
        assert_eq!(
            app.stage.arbiter().decision().expanded,
            queued.clone().map(Owner::Alert)
        );
        if let Some(id) = queued {
            assert!(app.hook.is_none());
            let deadline = app.stage.arbiter().next_deadline().unwrap();
            assert!(app.stage.hit_test(app.display.point(at)).is_none());
            app.pointer_message(&msg, *now)?;
            app.pointer_message(
                &MSG {
                    message: hook::DOWN,
                    ..msg
                },
                *now,
            )?;
            app.stage.handle(Input::OutsideDown, *now);
            assert_alert_stays(app, &Owner::Alert(id.clone()), deadline);
            app.stage
                .handle(Input::Command(HostCommand::Dismiss(id)), *now);
            app.sync_hook(*now)?;
        }
        eprintln!("Activity event={event} protected=3 outside=closed");
    }
    // The same protected point is a genuine outside click when a button is actually pressed.
    let click = open_left(app, now)?;
    let at = align(app, near, Point::new(click.x + 1., click.y))?;
    assert!(app.stage.keeps_user_expansion(app.display.point(at)));
    let msg = deliver(app, near, EVENT_SYSTEM_CAPTURESTART, at, *now)?;
    assert_eq!(
        app.stage.arbiter().decision().expanded.as_ref(),
        Some(&active)
    );
    let down = MSG {
        message: hook::DOWN,
        ..msg
    };
    assert_eq!(app.hook.as_ref().unwrap().take_down(&down), Some(at));
    app.pointer_message(&down, *now)?;
    assert!(app.stage.arbiter().decision().expanded.is_none());
    Ok(())
}

fn fence(app: &App, near: &Source, at: POINT) -> Result<MSG, Error> {
    // SENT acknowledges NotifyWinEvent returned. On the production hook thread one
    // spurious message cannot match both members of this subsequent, alternating pair.
    // Consume the two markers before they reach the Stage.
    near.window_event(EVENT_SYSTEM_MENUSTART)?;
    near.window_event(EVENT_SYSTEM_CAPTURESTART)?;
    interaction(app, hook::WINDOW_INTERACTION, at);
    Ok(interaction(app, hook::POINTER_INTERACTION, at))
}

fn check_filters(
    app: &mut App,
    near: &Source,
    far: &Source,
    foreground: HWND,
    now: &mut Duration,
) -> Result<(), Error> {
    let click = open_left(app, now)?;
    let at = align(app, near, Point::new(click.x - 32., click.y))?;
    assert!(!app.stage.keeps_user_expansion(app.display.point(at)));
    let away = POINT {
        x: if at.x > 24 { at.x - 24 } else { at.x + 24 },
        ..at
    };
    place(far.window, Some(away))?;
    place(near.sibling, Some(away))?;
    place(near.sibling, None)?;
    // A hidden HWND from the *same* PID as the window under the cursor tests visibility
    // independently of PID filtering. The other child stays visible with a different PID.
    for event in EVENTS {
        for (source, target, object, child) in [
            (far, far.window, OBJID_WINDOW, CHILDID_SELF),
            (near, near.sibling, OBJID_WINDOW, CHILDID_SELF),
            (near, near.window, OBJID_CLIENT, CHILDID_SELF),
            (near, near.window, OBJID_WINDOW, 1),
        ] {
            source.emit(target, event, object, child)?;
            fence(app, near, at)?;
        }
        eprintln!(
            "filtered event={event} unrelated_pid hidden_same_pid client_object nonself_child"
        );
    }
    // A different-PID foreground notification qualifies only for the actual foreground root.
    near.emit(
        foreground,
        EVENT_SYSTEM_FOREGROUND,
        OBJID_WINDOW,
        CHILDID_SELF,
    )?;
    let msg = interaction(app, hook::WINDOW_INTERACTION, at);
    app.pointer_message(&msg, *now)?;
    assert!(app.stage.arbiter().decision().expanded.is_none());
    Ok(())
}

pub(super) fn ended(app: &mut App) -> Vec<(AlertId, AlertEndReason)> {
    app.stage
        .drain_events()
        .filter_map(|event| match event {
            StageEvent::AlertEnded(id, _, reason) => Some((id, reason)),
            _ => None,
        })
        .collect()
}

pub(super) fn assert_alert_stays(app: &mut App, owner: &Owner, deadline: Duration) {
    assert_eq!(
        app.stage.arbiter().decision().expanded.as_ref(),
        Some(owner)
    );
    assert_eq!(app.stage.arbiter().next_deadline(), Some(deadline));
    assert!(ended(app).is_empty(), "ignored input ended the Alert");
}

fn check_alerts(app: &mut App, near: &Source, now: &mut Duration) -> Result<(), Error> {
    for channel in ["alert", "urgent"] {
        settle(&mut app.stage, now);
        let id = push_alert(app, channel, channel, *now);
        let owner = Owner::Alert(id.clone());
        let deadline = app.stage.arbiter().next_deadline().unwrap();
        app.sync_hook(*now)?;
        assert!(app.hook.is_none());
        assert_alert_stays(app, &owner, deadline);

        // 模拟导航借用监听，不激活测试窗口。外部窗口操作不能被当成处理了提醒。
        app.stage.handle(Input::BeginNavigation, *now);
        installed(app, *now)?;
        let work = app.display.viewport().work;
        let at = align(app, near, Point::new(work.midpoint().x, work.bottom() - 8.))?;
        assert!(app.stage.hit_test(app.display.point(at)).is_none());
        for event in EVENTS {
            deliver(app, near, event, at, *now)?;
            assert!(app.stage.navigating());
        }
        app.stage.handle(Input::EndNavigation, *now);
        app.sync_hook(*now)?;
        assert!(app.hook.is_none());
        assert_alert_stays(app, &owner, deadline);
        *now = deadline;
        app.stage.expire(*now);
        assert_eq!(ended(app), [(id, AlertEndReason::Timeout)]);
    }
    Ok(())
}

fn check_prominent_filters(
    app: &mut App,
    near: &Source,
    far: &Source,
    now: &mut Duration,
) -> Result<(), Error> {
    settle(&mut app.stage, now);
    let id = push_alert(app, "filtered", "urgent", *now);
    let owner = Owner::Alert(id);
    let deadline = app
        .stage
        .arbiter()
        .next_deadline()
        .expect("prominent has a deadline");
    app.stage.handle(Input::BeginNavigation, *now);
    installed(app, *now)?;
    let work = app.display.viewport().work;
    let outside = Point::new(work.midpoint().x, work.bottom() - 8.);
    let at = align(app, near, outside)?;
    assert!(app.stage.hit_test(app.display.point(at)).is_none());
    let mut marker = None;
    for (source, event, object, child) in [
        (far, EVENT_SYSTEM_MENUPOPUPSTART, OBJID_WINDOW, CHILDID_SELF),
        (far, EVENT_SYSTEM_CAPTURESTART, OBJID_WINDOW, CHILDID_SELF),
        (
            near,
            EVENT_SYSTEM_MENUPOPUPSTART,
            OBJID_CLIENT,
            CHILDID_SELF,
        ),
        (near, EVENT_SYSTEM_MENUPOPUPSTART, OBJID_WINDOW, 1),
    ] {
        *now += Duration::from_millis(10);
        source.emit(source.window, event, object, child)?;
        marker = Some(fence(app, near, at)?);
        assert_alert_stays(app, &owner, deadline);
    }
    // Reuse the last marker's actual activation and cursor coordinates. Only the
    // Island moves between the two button dispatches; no hardware input is generated.
    let down = MSG {
        message: hook::DOWN,
        ..marker.unwrap()
    };
    assert_eq!(app.hook.as_ref().unwrap().take_down(&down), Some(at));
    let center = bounds(app, BlobId::Anchor(Anchor::Dock)).midpoint();
    assert_eq!(align(app, near, center)?, at);
    place(near.window, None)?;
    assert!(app.input_at(at) && app.stage.hit_test(app.display.point(at)).is_some());
    app.pointer_message(&down, *now)?;
    assert!(app.stage.navigating());
    assert_alert_stays(app, &owner, deadline);

    assert_eq!(align(app, near, outside)?, at);
    assert!(!app.input_at(at) && app.stage.hit_test(app.display.point(at)).is_none());
    app.pointer_message(&down, *now)?;
    assert!(!app.stage.navigating() && app.hook.is_none());
    assert_alert_stays(app, &owner, deadline);
    eprintln!("prominent filtered=4 deadline=unchanged inside_down=kept outside_down=kept");
    Ok(())
}

#[test]
#[ignore = "signals cross-process WinEvents; run alone on a readable input desktop"]
fn external_interaction_winevents_close_only_when_the_cursor_is_outside() -> Result<(), Error> {
    if let Ok(parent) = env::var(EVENT_SOURCE) {
        return serve(HWND(parent.parse::<usize>().unwrap() as *mut _));
    }
    let _apartment = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    let mut first = activity("first", 2);
    let Input::Command(HostCommand::Upsert(a)) = &mut first else {
        unreachable!()
    };
    let element = View::text("Left", TextStyle::Label)
        .frame(Some(96.), None)
        .key("element");
    a.views.compact_leading = Some(element.clone());
    a.views.expanded.center = Some(element);
    let mut policy = PluginPolicy::default();
    policy.channels.insert(
        "urgent".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Prominent,
            enabled: true,
        },
    );
    app.stage
        .handle(Input::Configure("region".into(), policy), now);
    app.stage.handle(first, now);
    app.stage.handle(activity("second", 1), now);
    let near = Source::start(app.input_window.0)?;
    let far = Source::start(app.input_window.0)?;
    // SAFETY: Sample the existing foreground root, without activating any test window.
    let foreground = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
    assert!(
        !foreground.is_invalid(),
        "the serial run requires a live external foreground root"
    );
    check_activity(&mut app, &near, &mut now)?;
    check_filters(&mut app, &near, &far, foreground, &mut now)?;
    check_alerts(&mut app, &near, &mut now)?;
    check_prominent_filters(&mut app, &near, &far, &mut now)?;
    // SAFETY: Read the final foreground root while both non-activating children are still live.
    assert_eq!(
        unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) },
        foreground
    );
    Ok(())
}
