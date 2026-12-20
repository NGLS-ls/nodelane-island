mod collapse;
mod monitor;
mod win_events;

use super::*;
use island_core::{
    TextMeasurer,
    activity::{
        ActivityId, ActivitySnapshot, ActivityViews, AlertEndReason, AlertSnapshot, ChannelPolicy,
        DEFAULT_ALERT_CHANNEL, DetachedGroup, HostCommand, InterruptionLevel, Placement, Residency,
    },
    arbiter::{ChannelOverride, Owner, PluginPolicy},
    geometry::Point,
    layout::Monospace,
    scene::{Anchor, BlobId},
    stage::Foreground,
    view::{TextStyle, View},
};
use std::cell::Cell;
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, EqualRgn, GetWindowRgn, HRGN, PtInRegion, RGN_ERROR,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

#[test]
#[ignore = "briefly activates Island on the input desktop; run alone with a visible external foreground"]
fn escape_returns_the_real_foreground_before_the_next_frame() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("foreground", 1), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let previous = keyboard::foreground_window();
    let mut pid = 0;
    // SAFETY: Verify the foreground eligibility of the explicit desktop fixture.
    unsafe {
        assert!(IsWindowVisible(previous).as_bool());
        assert_ne!(GetWindowThreadProcessId(previous, Some(&mut pid)), 0);
        assert_ne!(pid, std::process::id());
    }
    app.begin_navigation(now)?;
    assert!(
        app.stage.navigating(),
        "the foreground policy must allow the host to activate"
    );
    assert_eq!(keyboard::foreground_window(), app.input_window.0);
    app.stage.handle(Input::Key(NavigationKey::Enter), now);
    app.stage
        .handle(Input::Key(NavigationKey::ContextMenu), now);
    assert!(app.stage.menu_open() && app.user_expanded());
    let before = app.stats.frame;
    app.keyboard_message(
        &MSG {
            hwnd: app.input_window.0,
            message: WM_KEYDOWN,
            wParam: WPARAM(VK_ESCAPE.0 as usize),
            ..Default::default()
        },
        now,
    )?;
    assert!(!app.stage.navigating() && !app.stage.menu_open() && !app.user_expanded());
    // SAFETY: WM_NULL synchronizes with the target thread's activation message.
    // The UI has already returned focus and the test does not advance the compositor.
    unsafe {
        assert_ne!(
            SendMessageTimeoutW(
                previous,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                1000,
                None
            )
            .0,
            0,
            "foreground thread processed activation"
        );
        assert_ne!(
            GetWindowLongPtrW(app.input_window.0, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
            0
        );
    }
    assert_eq!(keyboard::foreground_window(), previous);
    assert_eq!(app.stats.frame, before);
    eprintln!("foreground_returned=true frame_delta=0");
    Ok(())
}

#[test]
#[ignore = "briefly activates Island on the input desktop; run alone with a visible external foreground"]
fn denied_return_yields_the_real_foreground_without_losing_the_input_window() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    app.set_windows_visible(true)?;
    let input = app.input_window.0;
    let focus = KeyboardFocus::enter(input)?.expect("desktop allows foreground activation");
    assert_eq!(keyboard::foreground_window(), input);
    keyboard::tests::DENY_FOREGROUND.set(true);
    drop(focus);
    keyboard::tests::DENY_FOREGROUND.set(false);
    assert_ne!(keyboard::foreground_window(), input);
    // SAFETY: 只读取当前线程的输入窗，失去前台后仍能响应鼠标。
    unsafe {
        assert_ne!(GetFocus(), input);
        assert!(IsWindowVisible(input).as_bool());
    }
    eprintln!("foreground_released=true input_visible=true");
    Ok(())
}

thread_local! {
    static CURSOR: Cell<Option<Option<POINT>>> = const { Cell::new(None) };
    static WAITS: Cell<Waits> = const { Cell::new(Waits { infinite: 0, queue_wakes: 0, mailbox_wakes: 0, finite: 0, timeouts: 0 }) };
}

pub(super) fn cursor_override() -> Option<Option<POINT>> {
    CURSOR.get()
}

#[derive(Clone, Copy, Debug)]
struct Waits {
    infinite: u64,
    queue_wakes: u64,
    mailbox_wakes: u64,
    finite: u64,
    timeouts: u64,
}

pub(super) fn record_wait(timeout: Option<Duration>, status: WAIT_EVENT) {
    let mut waits = WAITS.get();
    waits.mailbox_wakes += u64::from(status == WAIT_OBJECT_0);
    if timeout.is_none() {
        waits.infinite += 1;
        // The production wait has one mailbox handle, followed by the USER32 queue.
        waits.queue_wakes += u64::from(status == WAIT_EVENT(WAIT_OBJECT_0.0 + 1));
    } else {
        waits.finite += 1;
    }
    waits.timeouts += u64::from(status == WAIT_TIMEOUT);
    WAITS.set(waits);
}

#[test]
fn quit_wakes_the_idle_ui_loop_and_disconnects_its_producers() -> Result<(), Error> {
    use std::{sync::mpsc, thread};
    struct Idle(mpsc::Sender<()>);
    impl crate::DesktopProbe for Idle {
        fn observe(&mut self, sample: Sample<'_>) -> Result<bool, Error> {
            assert!(sample.stage.is_settled());
            assert_eq!(sample.presents(), 0);
            let _ = self.0.send(());
            Ok(false)
        }
        fn deadline(&self) -> Option<Duration> {
            None
        }
    }

    let (ready, started) = mpsc::channel();
    let (idle, settled) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let ui = thread::spawn(move || {
        let result = (|| {
            let _desktop = init_desktop()?;
            let mut app = App::new(true)?;
            let mut now = Duration::ZERO;
            app.stage.handle(Input::Hidden(true), now);
            settle(&mut app.stage, &mut now);
            let options = Options {
                probe: Some(&mut Idle(idle)),
                ..Default::default()
            };
            run_app(app, options, |out| {
                ready.send(out).expect("test controller is alive");
                Ok(|_| {})
            })?;
            assert!(WAITS.get().infinite > 0);
            Ok::<_, Error>(())
        })();
        let _ = done.send(result);
    });
    let timeout = Duration::from_secs(5);
    let out = started.recv_timeout(timeout).expect("UI did not start");
    settled
        .recv_timeout(timeout)
        .expect("UI did not reach idle");
    out.quit()?;
    finished.recv_timeout(timeout).expect("UI did not exit")?;
    ui.join().unwrap();
    assert!(out.send(Input::Hidden(false)).is_err());
    Ok(())
}

#[test]
fn quit_returns_while_all_64_ui_input_slots_are_occupied() -> Result<(), Error> {
    use std::{
        sync::{Arc, mpsc},
        thread,
    };

    const SLOTS: usize = 64;
    const TIMEOUT: Duration = Duration::from_secs(5);

    let (ready, started) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let ui = thread::spawn(move || {
        let result = run(Options::default(), |out| {
            // The pump cannot consume input until connect returns. If the test
            // times out, dropping resume closes the receiver and frees blocked sends.
            if ready.send(out).is_err() || gate.recv().is_err() {
                return Err(Error::Check("test controller exited"));
            }
            Ok(|_| {})
        });
        let _ = done.send(result);
    });

    let out = started.recv_timeout(TIMEOUT).expect("UI did not start");
    let (filled, full) = mpsc::channel();
    let (returned, quit) = mpsc::channel();
    let producer = out.clone();
    let publisher = thread::spawn(move || -> Result<(), Error> {
        let marker = Arc::<str>::from("full UI queue");
        for _ in 0..SLOTS {
            producer.send(Input::Reload(marker.clone()))?;
        }
        if filled.send(marker).is_ok() {
            let _ = returned.send(producer.quit());
        }
        Ok(())
    });
    let marker = full
        .recv_timeout(TIMEOUT)
        .expect("64 inputs did not fit before consumption");
    assert_eq!(Arc::strong_count(&marker), 1 + SLOTS);
    quit.recv_timeout(TIMEOUT)
        .expect("quit blocked on the full UI queue")?;
    resume.send(()).unwrap();
    finished
        .recv_timeout(TIMEOUT)
        .expect("full UI loop did not exit")?;
    ui.join().unwrap();
    publisher.join().unwrap()?;
    assert_eq!(Arc::strong_count(&marker), 1);
    assert!(out.send(Input::Hidden(false)).is_err());
    Ok(())
}

#[test]
fn snapshot_batch_keeps_arrival_order_and_control_boundaries() -> Result<(), Error> {
    use HostCommand::{Alert, Dismiss, End};
    let (tx, rx) = mailbox::channel(&Arc::default())?;
    let update = |name, priority| {
        let Input::Command(command) = activity(name, priority) else {
            unreachable!()
        };
        command
    };
    let id = ActivityId::new("region", "a");
    let alert = |name, revision| {
        let mut snapshot = AlertSnapshot::new(ActivityId::new("region", name), Default::default());
        snapshot.revision = revision;
        Alert(Box::new(snapshot))
    };
    for command in [update("a", 1), update("b", 1), update("a", 2)] {
        tx.send(Input::Command(command))?;
    }
    tx.send(Input::Reload("region".into()))?;
    for command in [
        update("a", 3),
        End(id.clone()),
        update("a", 4),
        alert("a", 1),
        alert("a", 2),
        alert("b", 3),
        alert("a", 4),
        Dismiss(id.clone()),
        alert("a", 5),
    ] {
        tx.send(Input::Command(command))?;
    }
    let mut batch = Vec::new();
    rx.batch(&mut batch)?;
    let mut inputs = batch.into_iter();
    let command = |m| match m {
        Message::Input(Input::Command(c)) => c,
        _ => panic!("expected a snapshot or withdrawal"),
    };
    assert_eq!(command(inputs.next().unwrap()), update("a", 2));
    assert_eq!(command(inputs.next().unwrap()), update("b", 1));
    assert!(matches!(
        inputs.next(),
        Some(Message::Input(Input::Reload(_)))
    ));
    assert_eq!(
        inputs.map(command).collect::<Vec<_>>(),
        [
            update("a", 3),
            End(id.clone()),
            update("a", 4),
            alert("a", 2),
            alert("b", 3),
            alert("a", 4),
            Dismiss(id),
            alert("a", 5)
        ]
    );
    Ok(())
}

#[test]
fn refilling_a_full_snapshot_batch_leaves_a_wake_for_the_tail() -> Result<(), Error> {
    use windows::Win32::System::Threading::WaitForSingleObject;

    let (tx, rx) = mailbox::channel(&Arc::default())?;
    for _ in 0..mailbox::CAPACITY {
        tx.send(activity("same", 1))?;
    }
    // 满队列让末条控制消息只能在取批开始后入队，之后没有其他生产者能再唤醒 UI。
    let tail = std::thread::spawn(move || tx.send(Input::Hidden(true)));
    let mut batch = Vec::with_capacity(mailbox::CAPACITY);
    rx.batch(&mut batch)?;
    tail.join().unwrap()?;
    assert_eq!(batch.len(), 1);
    // SAFETY: 接收端始终持有事件，直接检查它，不借助 USER32 消息唤醒。
    let wake = || unsafe { WaitForSingleObject(HANDLE(rx.event().as_raw_handle()), 0) };
    assert_eq!(wake(), WAIT_OBJECT_0);
    batch.clear();
    rx.batch(&mut batch)?;
    assert!(matches!(
        batch.as_slice(),
        [Message::Input(Input::Hidden(true))]
    ));
    assert_eq!(wake(), WAIT_TIMEOUT);
    Ok(())
}

#[test]
fn window_batch_leaves_input_ready_and_quit_bypasses_the_backlog() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let (_tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    let pump = |app: &mut App| app.messages(&rx, start, &mut |_| {});
    assert!(pump(&mut app)?);
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    let down = mouse(
        &app,
        WM_LBUTTONDOWN,
        app.stage.frame().blobs[0].contour.center,
    );
    let fill = || -> Result<(), Error> {
        for _ in 0..WINDOW_BATCH {
            // SAFETY: 只向本测试的隐藏输入窗投递空消息。
            unsafe { PostMessageW(Some(down.hwnd), WM_NULL, WPARAM(0), LPARAM(0))? };
        }
        Ok(())
    };
    fill()?;
    // SAFETY: 坐标来自该窗口，消息中没有借用数据。
    unsafe { PostMessageW(Some(down.hwnd), down.message, down.wParam, down.lParam)? };
    assert!(pump(&mut app)?);
    assert!(app.captured.is_none());
    let before = WAITS.get();
    wait(rx.event(), Some(Duration::ZERO))?;
    assert_eq!(WAITS.get().timeouts, before.timeouts);
    assert_eq!(WAITS.get().mailbox_wakes, before.mailbox_wakes);
    assert!(pump(&mut app)?);
    assert!(app.captured.is_some());

    fill()?;
    fill()?;
    // SAFETY: 直接投递给本线程的 WM_QUIT 不必等积压清空。
    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_QUIT, WPARAM(0), LPARAM(0))? };
    assert!(!pump(&mut app)?);
    // SAFETY: WM_CLOSE 使用的 PostQuitMessage 则在剩余一批投递消息取完后才生成 WM_QUIT。
    unsafe { PostQuitMessage(0) };
    assert!(!pump(&mut app)?);
    Ok(())
}

#[test]
fn display_intervals_track_both_sides_of_a_balanced_burst() {
    let mut counts = None;
    record_display(&mut counts, (7, 90), (7, 90));
    record_display(&mut counts, (7, 90), (8, 89));
    record_display(&mut counts, (7, 90), (6, 91));
    assert!(counts.is_none());
    record_display(&mut counts, (7, 90), (9, 93));
    record_display(&mut counts, (9, 93), (12, 95));
    assert_eq!(
        counts,
        Some(DisplayCounts {
            presents: 5,
            refreshes: 5,
            misses: 1,
            skipped: 1
        })
    );
    record_display(&mut counts, (u32::MAX, u32::MAX), (0, 1));
    record_display(&mut counts, (0, 1), (1, 1));
    assert_eq!(
        counts,
        Some(DisplayCounts {
            presents: 7,
            refreshes: 7,
            misses: 2,
            skipped: 2
        })
    );
    record_display(&mut counts, (1, 1), (1, 3));
    assert_eq!(counts.unwrap().misses, 4);
}

fn activity(name: &str, priority: u8) -> Input {
    Input::Command(HostCommand::Upsert(Box::new(ActivitySnapshot {
        id: ActivityId::new("region", name),
        channel: "default".into(),
        priority,
        active: false,
        accent: None,
        views: ActivityViews {
            compact_leading: Some(View::text("A", TextStyle::Caption)),
            ..Default::default()
        },
    })))
}

fn settle(stage: &mut Stage<impl TextMeasurer>, now: &mut Duration) {
    let dt = Duration::from_millis(7);
    for _ in 0..500 {
        *now += dt;
        stage.expire(*now);
        stage.advance(dt.as_secs_f32(), *now);
        if stage.is_settled() && stage.next_deadline().is_none() {
            return;
        }
    }
    panic!("Stage did not settle");
}

struct OwnedRegion(HRGN, POINT);
impl OwnedRegion {
    fn from_window(hwnd: HWND) -> Self {
        let mut rect = RECT::default();
        // SAFETY: GetWindowRgn copies the live HWND's region into our independent HRGN.
        unsafe {
            GetWindowRect(hwnd, &mut rect).unwrap();
            let copy = CreateRectRgn(0, 0, 0, 0);
            assert!(!copy.is_invalid());
            assert_ne!(GetWindowRgn(hwnd, copy), RGN_ERROR);
            Self(
                copy,
                POINT {
                    x: rect.left,
                    y: rect.top,
                },
            )
        }
    }
    fn contains(&self, p: POINT, _d: Display) -> bool {
        // SAFETY: The copy stays live and PtInRegion expects coordinates relative to
        // the input window, whose origin follows the interactive bounds.
        unsafe { PtInRegion(self.0, p.x - self.1.x, p.y - self.1.y).as_bool() }
    }
}
impl Drop for OwnedRegion {
    fn drop(&mut self) {
        // SAFETY: The copied HRGN is owned solely by this guard.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

#[test]
fn work_area_region_matches_all_settled_contours_and_every_liquid_bridge_row() -> Result<(), Error>
{
    let _desktop = init_desktop()?;
    for scale in [1., 1.25, 1.5, 2., 2.5] {
        let rect = RECT {
            left: -2600,
            top: -570,
            right: -2600 + (952. * scale) as i32,
            bottom: -570 + (512. * scale) as i32,
        };
        let work = RECT {
            left: rect.left + 32,
            top: rect.top + 20,
            bottom: rect.bottom - 40,
            ..rect
        };
        let display = Display {
            rect,
            work,
            scale,
            hz: 144,
        };
        let mut stage = Stage::new(display.viewport(), false, Monospace);
        let mut now = Duration::ZERO;
        let parked = ActivityId::new("region", "parked");
        stage.handle(
            Input::Restore(DetachedGroup {
                members: vec![parked],
                placement: Placement::clamped(0.2, 0.7),
            }),
            now,
        );
        for (id, priority) in [("first", 3), ("second", 2), ("parked", 1)] {
            stage.handle(activity(id, priority), now);
        }
        settle(&mut stage, &mut now);
        let dock = BlobId::Anchor(Anchor::Dock);
        let first = stage.segments(&dock).next().unwrap().rect.midpoint();
        stage.handle(Input::Down(first, Gesture::Left), now);
        stage.handle(Input::Up(first), now);
        settle(&mut stage, &mut now);
        let window = Window::new(w!("Island input HRGN"), WINDOW_EX_STYLE(0), work)?;
        let mut region = InputRegion::default();
        let frame = stage.frame();
        assert!(region.update(&window, display, frame)?);
        assert!(!region.update(&window, display, frame)?);
        let installed = OwnedRegion::from_window(window.0);
        for b in frame.blobs.iter().filter(|b| b.interactive) {
            let bounds = b.contour.rect();
            assert!(installed.contains(display.screen(b.contour.center), display));
            for p in [
                Point::new(bounds.x, bounds.y),
                Point::new(bounds.x + b.contour.blob.radius * 0.3, bounds.y + 1.),
                Point::new(bounds.right() - 1., bounds.bottom() - 1.),
            ] {
                let screen = display.screen(p);
                assert_eq!(
                    installed.contains(screen, display),
                    frame.hit(display.point(screen)).is_some()
                );
            }
        }
        let anchor = frame
            .blobs
            .iter()
            .find(|b| b.id == BlobId::Anchor(Anchor::Dock))
            .unwrap()
            .contour;
        let expanded = frame
            .blobs
            .iter()
            .find(|b| b.id == BlobId::Expanded(Anchor::Dock))
            .unwrap()
            .contour;
        let x = display.screen(anchor.center).x;
        let start = display.screen(Point::new(0., anchor.rect().bottom())).y;
        let end = display.screen(Point::new(0., expanded.rect().y)).y;
        assert!(end - start >= 5);
        let mut inside = 0;
        for y in start..end {
            for x in x - 70..=x + 70 {
                let p = POINT { x, y };
                let hit = frame.hit(display.point(p)).is_some();
                inside += usize::from(hit);
                assert_eq!(
                    installed.contains(p, display),
                    hit,
                    "gap x={x}, y={y}, scale={scale}"
                );
            }
        }
        assert!(inside > 0);
    }
    Ok(())
}

#[test]
fn moving_contours_pass_through_blank_pixels_and_retiring_expansions_release_their_bridge()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let display = Display::primary()?;
    let window = Window::new(w!("Island moving HRGN"), Default::default(), display.work)?;
    let mut region = InputRegion::default();
    let mut stage = Stage::new(display.viewport(), false, Monospace);
    let mut now = Duration::ZERO;
    stage.handle(activity("first", 2), now);
    stage.handle(activity("second", 1), now);
    settle(&mut stage, &mut now);
    let dock = BlobId::Anchor(Anchor::Dock);
    let anchor = stage.frame().blobs[0].contour;
    let click = stage.segments(&dock).next().unwrap().rect.midpoint();
    stage.handle(Input::Down(click, Gesture::Left), now);
    stage.handle(Input::Up(click), now);
    let dt = Duration::from_secs_f64(1. / 120.);
    for _ in 0..120 {
        now += dt;
        stage.advance(dt.as_secs_f32(), now);
        let frame = stage.frame();
        region.update(&window, display, frame)?;
        let installed = OwnedRegion::from_window(window.0);
        for blob in &frame.blobs {
            let r = blob.contour.rect();
            for point in [
                r.midpoint(),
                Point::new(r.right() - 1., r.bottom() - 1.),
                Point::new(anchor.rect().right() + 6., anchor.rect().bottom() - 3.),
            ] {
                let screen = display.screen(point);
                assert_eq!(
                    installed.contains(screen, display),
                    frame.hit(display.point(screen)).is_some(),
                    "opening at {now:?}, {point:?}"
                );
            }
        }
        if stage.is_settled() {
            break;
        }
    }
    let bridge = display.screen(Point::new(anchor.center.x, anchor.rect().bottom() + 1.));
    let point = display.point(bridge);
    assert!(stage.is_settled() && stage.frame().hit(point).is_some());
    stage.handle(Input::OutsideDown, now);
    let mut installs = 0;
    for _ in 0..120 {
        now += dt;
        stage.advance(dt.as_secs_f32(), now);
        let frame = stage.frame();
        installs += usize::from(region.update(&window, display, frame)?);
        // 退场动画仍绘制液桥，但命中区只剩原位不动的 Dock。
        assert!(frame.hit(point).is_none());
        assert!(!OwnedRegion::from_window(window.0).contains(bridge, display));
        if stage.is_settled() {
            break;
        }
    }
    assert!(stage.is_settled());
    assert_eq!(installs, 1);
    Ok(())
}

fn mouse(app: &App, message: u32, p: Point) -> MSG {
    mouse_screen(app, message, app.display.screen(p))
}

fn mouse_screen(app: &App, message: u32, pos: POINT) -> MSG {
    let mut work = RECT::default();
    // SAFETY: The fixture owns this input window on its UI thread.
    unsafe { GetWindowRect(app.input_window.0, &mut work).unwrap() };
    let x = (pos.x - work.left) as u16;
    let y = (pos.y - work.top) as u16;
    MSG {
        hwnd: app.input_window.0,
        message,
        lParam: LPARAM(((u32::from(y) << 16) | u32::from(x)) as isize),
        ..Default::default()
    }
}

#[test]
fn dragging_in_from_another_window_cancels_dwell_until_a_free_move() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("live", 1), now);
    app.stage.handle(Input::ExpandOnHover(true), now);
    settle(&mut app.stage, &mut now);
    let p = app.stage.frame().blobs[0].contour.center;
    let mut moved = mouse(&app, WM_MOUSEMOVE, p);
    for kind in [WM_MBUTTONDOWN, WM_XBUTTONDOWN, WM_MOUSEHWHEEL] {
        app.pointer_message(&moved, now)?;
        now += Duration::from_millis(299);
        app.pointer_message(&mouse(&app, kind, p), now)?;
        now += Duration::from_millis(1);
        app.stage.expire(now);
        assert!(app.stage.reading_owner().is_none());
        app.pointer_message(&mouse(&app, WM_MOUSELEAVE, p), now)?;
    }
    app.pointer_message(&moved, now)?;
    now += Duration::from_millis(250);
    moved.wParam = WPARAM(MK_LBUTTON.0 as usize);
    app.pointer_message(&moved, now)?;
    settle(&mut app.stage, &mut now);
    assert!(app.stage.reading_owner().is_none());
    moved.wParam = WPARAM(0);
    app.pointer_message(&moved, now)?;
    settle(&mut app.stage, &mut now);
    assert!(app.stage.reading_owner().is_some());
    Ok(())
}

#[test]
fn pointer_messages_hit_the_right_activity_with_a_top_or_left_taskbar() -> Result<(), Error> {
    use windows::Win32::Graphics::Gdi::ScreenToClient;

    let _desktop = init_desktop()?;
    for (left, top) in [(0, 96), (120, 0)] {
        let mut app = App::new(true)?;
        // 负屏幕坐标同时检查滚轮的符号扩展，以及与按键客户区坐标的区别。
        let rect = RECT {
            left: -1090,
            top: -810,
            right: -90,
            bottom: -110,
        };
        let work = RECT {
            left: rect.left + left,
            top: rect.top + top,
            ..rect
        };
        app.display = Display {
            rect,
            work,
            scale: 1.25,
            hz: 144,
        };
        app.input_window.position(work)?;
        let mut actual = RECT::default();
        // SAFETY: The test owns this popup and reads its physical screen bounds.
        unsafe { GetWindowRect(app.input_window.0, &mut actual)? };
        assert_eq!(actual, work);

        let mut now = Duration::ZERO;
        app.stage
            .handle(Input::Viewport(app.display.viewport()), now);
        let mut policy = PluginPolicy::default();
        policy.channels.insert(
            "manual".into(),
            ChannelPolicy::Activity {
                resident: Residency::OnDemand,
            },
        );
        app.stage
            .handle(Input::Configure("region".into(), policy), now);
        for (id, priority) in [("first", 3), ("second", 2), ("third", 1), ("fourth", 0)] {
            let mut input = activity(id, priority);
            if matches!(id, "third" | "fourth")
                && let Input::Command(HostCommand::Upsert(a)) = &mut input
            {
                a.channel = "manual".into();
            }
            app.stage.handle(input, now);
        }
        settle(&mut app.stage, &mut now);
        let screen = |point: Point| POINT {
            x: rect.left + (point.x * 1.25).floor() as i32,
            y: rect.top + (point.y * 1.25).floor() as i32,
        };
        let pack =
            |p: POINT| LPARAM((u32::from(p.y as u16) << 16 | u32::from(p.x as u16)) as isize);
        let owner = |id| Owner::Activity(ActivityId::new("region", id));
        let dock = BlobId::Anchor(Anchor::Dock);
        let center = |name| {
            app.stage
                .segments(&dock)
                .find(|s| s.owner == &owner(name))
                .unwrap()
                .rect
                .midpoint()
        };
        assert_eq!(
            app.stage.arbiter().decision().dock,
            [owner("first"), owner("second")]
        );
        let at = pack(screen(center("first")));
        for (delta, expected) in [(-120_i16, "fourth"), (-120, "third")] {
            // 与下方点击一样直送指针消息，避免显示器通知将模拟工作区换回真实工作区。
            app.pointer_message(
                &MSG {
                    hwnd: app.input_window.0,
                    message: WM_MOUSEWHEEL,
                    wParam: WPARAM(usize::from(delta as u16) << 16),
                    lParam: at,
                    ..Default::default()
                },
                now,
            )?;
            assert_eq!(app.display.work, work);
            assert_eq!(
                app.stage.arbiter().decision().dock,
                [owner("first"), owner("second"), owner(expected)]
            );
            settle(&mut app.stage, &mut now);
        }
        let third = app
            .stage
            .segments(&dock)
            .find(|s| s.owner == &owner("third"))
            .unwrap();
        let mut point = screen(third.rect.midpoint());
        // SAFETY: Convert the absolute point using the actual HWND before delivering a client message.
        unsafe {
            ScreenToClient(app.input_window.0, &mut point).ok()?;
        }
        for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
            app.pointer_message(
                &MSG {
                    hwnd: app.input_window.0,
                    message,
                    lParam: pack(point),
                    ..Default::default()
                },
                now,
            )?;
            assert_eq!(app.captured.is_some(), message == WM_LBUTTONDOWN);
        }
        assert_eq!(
            app.stage.arbiter().decision().expanded,
            Some(owner("third"))
        );
    }
    Ok(())
}

#[test]
fn capture_holds_region_until_release_or_cancel_then_installs_detached_placement()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    // 没有松手或取消消息时，切换缩放也须在原坐标系里结束捕获。
    for release in [
        Some(WM_LBUTTONUP),
        Some(WM_CANCELMODE),
        Some(WM_CAPTURECHANGED),
        None,
    ] {
        let mut app = App::new(true)?;
        let mut now = Duration::ZERO;
        app.stage.handle(activity("first", 1), now);
        settle(&mut app.stage, &mut now);
        app.draw(false, now)?;
        let before = OwnedRegion::from_window(app.input_window.0);
        let start = app.stage.frame().blobs[0].contour.center;
        let landing = app.display.viewport().restore(Placement::clamped(0.3, 0.6));
        let pixel = app.display.screen(landing);
        app.pointer_message(&mouse(&app, WM_LBUTTONDOWN, start), now)?;
        app.pointer_message(&mouse(&app, WM_MOUSEMOVE, landing), now)?;
        settle(&mut app.stage, &mut now);
        assert!(app.captured.is_some() && app.stage.capturing());
        app.draw(false, now)?;
        let during = OwnedRegion::from_window(app.input_window.0);
        // SAFETY: These two independent HRGN copies outlive the comparison.
        assert!(unsafe { EqualRgn(before.0, during.0) }.as_bool());
        if release == Some(WM_LBUTTONUP) {
            app.pointer_message(&mouse(&app, WM_LBUTTONUP, landing), now)?;
        } else if let Some(reason) = release {
            let mut forwarded = MSG::default();
            // SAFETY: Dispatch synchronously to our own HWND, then retrieve the
            // posted capture-loss notification from this same thread's queue.
            unsafe {
                SendMessageW(app.input_window.0, reason, Some(WPARAM(0)), Some(LPARAM(0)));
                assert!(
                    PeekMessageW(
                        &mut forwarded,
                        Some(app.input_window.0),
                        CANCEL_PRESS,
                        CANCEL_PRESS,
                        PM_REMOVE
                    )
                    .as_bool()
                );
            }
            assert_eq!(forwarded.wParam.0, reason as usize);
            app.pointer_message(&forwarded, now)?;
        } else {
            app.set_scale(IslandScale::fixed(75).unwrap(), now)?;
            assert!(app.stage.frame().blobs.iter().any(|b| {
                let p = app.display.screen(b.contour.center);
                matches!(b.id, BlobId::Anchor(Anchor::Detached(_)))
                    && (p.x - pixel.x).abs() <= 1
                    && (p.y - pixel.y).abs() <= 1
            }));
        }
        assert!(app.captured.is_none() && !app.stage.capturing());
        let placement = app
            .stage
            .drain_events()
            .find_map(|e| match e {
                StageEvent::Placements(groups)
                    if groups.len() == 1
                        && groups[0].members == [ActivityId::new("region", "first")] =>
                {
                    Some(groups[0].placement)
                }
                _ => None,
            })
            .expect("drag release reports Placement");
        assert!((placement.fx - 0.3).abs() < 0.01 && (placement.fy - 0.6).abs() < 0.01);
        settle(&mut app.stage, &mut now);
        app.draw(false, now)?;
        let after = OwnedRegion::from_window(app.input_window.0);
        assert!(after.contains(pixel, app.display));
        assert!(!before.contains(pixel, app.display));
    }
    Ok(())
}

#[test]
fn right_release_on_the_drag_threshold_at_fractional_dpi_is_not_a_click() {
    // 跨过 f32 指数边界，两端像素中心分别换算成 DIP 后相减略小于 4。
    for (dpi, x) in [(120, 1276), (144, 1532), (168, 890)] {
        let rect = RECT {
            right: 2 * x + 1,
            bottom: 1080,
            ..Default::default()
        };
        let display = Display {
            rect,
            work: rect,
            scale: dpi as f32 / 96.,
            hz: 60,
        };
        let mut stage = Stage::new(display.viewport(), true, Monospace);
        let mut now = Duration::ZERO;
        stage.handle(activity("first", 1), now);
        settle(&mut stage, &mut now);
        let y = display.screen(display.viewport().dock()).y;
        let point = |x| display.point(POINT { x, y });
        let end = x + dpi / 24;
        for (release, menu) in [(end - 1, true), (end, false)] {
            stage.handle(Input::Down(point(x), Gesture::Right), now);
            stage.handle(Input::Up(point(release)), now);
            assert_eq!(stage.menu_open(), menu, "{dpi} DPI: {x} -> {release}");
            stage.handle(Input::Key(NavigationKey::Escape), now);
        }
    }
}

#[test]
fn alt_f4_during_slider_capture_ends_navigation_without_committing() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let Input::Command(HostCommand::Upsert(mut snapshot)) = activity("volume", 1) else {
        unreachable!()
    };
    snapshot.views.expanded.bottom = Some(View::slider(0.25, None));
    app.stage
        .handle(Input::Command(HostCommand::Upsert(snapshot)), now);
    settle(&mut app.stage, &mut now);
    app.stage.handle(Input::BeginNavigation, now);
    app.stage.handle(Input::Key(NavigationKey::Enter), now);
    settle(&mut app.stage, &mut now);
    let p = app.stage.focus_ring().unwrap().contour.center;
    app.pointer_message(&mouse(&app, WM_LBUTTONDOWN, p), now)?;
    assert!(app.stage.navigating() && app.stage.capturing());
    let close = MSG {
        hwnd: app.input_window.0,
        message: WM_SYSKEYDOWN,
        wParam: WPARAM(VK_F4.0 as usize),
        lParam: LPARAM(1 << 29),
        ..Default::default()
    };
    assert!(app.keyboard_message(&close, now)?);
    assert!(!app.stage.navigating() && app.captured.is_none());
    assert!(
        !app.stage
            .drain_events()
            .any(|e| matches!(e, StageEvent::SliderCommit { .. }))
    );
    Ok(())
}

#[test]
fn right_drag_and_alt_left_drag_move_the_whole_detached_blob() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    for alt in [false, true] {
        let mut app = App::new(true)?;
        let mut now = Duration::ZERO;
        let members: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|name| ActivityId::new("region", name))
            .collect();
        for id in &members {
            let Input::Command(HostCommand::Upsert(mut snapshot)) = activity(&id.id, 1) else {
                unreachable!()
            };
            snapshot.views.compact_leading =
                Some(View::button(View::text("A", TextStyle::Label)).key("action"));
            app.stage
                .handle(Input::Command(HostCommand::Upsert(snapshot)), now);
        }
        app.stage.handle(
            Input::Restore(DetachedGroup {
                members: members.clone(),
                placement: Placement::clamped(0.25, 0.67),
            }),
            now,
        );
        settle(&mut app.stage, &mut now);
        let anchor = app.stage.anchor_for(&members[0]).unwrap();
        assert!(matches!(anchor, Anchor::Detached(_)));
        let id = BlobId::Anchor(anchor);
        let p = app.stage.segments(&id).next().unwrap().rect.midpoint();
        assert!(app.stage.hit_test(p).unwrap().button.is_some());
        let landing = app
            .display
            .viewport()
            .restore(Placement::clamped(0.73, 0.69));
        if !alt {
            app.pointer_message(&mouse(&app, WM_RBUTTONDOWN, p), now)?;
            app.pointer_message(&mouse(&app, WM_RBUTTONUP, Point::new(p.x + 2., p.y)), now)?;
            assert!(app.stage.arbiter().decision().expanded.is_none());
            let menu = app
                .stage
                .menu()
                .expect("stationary right release opens the menu");
            assert_eq!(&*menu.labels[1], "归位到 Dock");
            app.keyboard_message(
                &MSG {
                    hwnd: app.input_window.0,
                    message: WM_KEYDOWN,
                    wParam: WPARAM(VK_ESCAPE.0 as usize),
                    ..Default::default()
                },
                now,
            )?;
            assert!(!app.stage.menu_open());
            assert!(
                !app.stage
                    .drain_events()
                    .any(|e| matches!(e, StageEvent::Placements(_)))
            );
        }
        let (down, up) = if alt {
            (WM_LBUTTONDOWN, WM_LBUTTONUP)
        } else {
            (WM_RBUTTONDOWN, WM_RBUTTONUP)
        };
        let mut original = [0u8; 256];
        // SAFETY: The 256-byte buffer receives only the calling test thread's virtual-key states.
        unsafe {
            GetKeyboardState(&mut original)?;
        }
        let mut keys = original;
        keys[usize::from(VK_MENU.0)] = if alt { 0x80 } else { 0 };
        // SAFETY: Change only this thread's message-queue state while consuming the press.
        unsafe {
            SetKeyboardState(&keys)?;
        }
        let result = app.pointer_message(&mouse(&app, down, p), now);
        // SAFETY: Restore the saved thread-local keys before propagating any failure.
        unsafe {
            SetKeyboardState(&original)?;
        }
        result?;
        app.pointer_message(&mouse(&app, WM_MOUSEMOVE, landing), now)?;
        settle(&mut app.stage, &mut now);
        assert!(app.captured.is_some() && app.stage.capturing());
        assert_eq!(app.stage.anchor_for(&members[1]), Some(anchor));
        assert_eq!(app.stage.segments(&id).count(), 2);
        app.pointer_message(&mouse(&app, up, landing), now)?;
        settle(&mut app.stage, &mut now);
        assert!(app.captured.is_none() && !app.stage.capturing());
        let p = app.stage.segments(&id).next().unwrap().rect.midpoint();
        assert!(p.distance(landing) < 2.);
        assert!(app.stage.drain_events().any(|e|matches!(e,StageEvent::Placements(groups) if groups.len()==1 && groups[0].members==members)));
    }
    Ok(())
}

#[test]
fn edge_parked_group_keeps_every_segment_inside_the_input_window_during_density_changes()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let rect = RECT {
        left: 0,
        top: 0,
        right: 952,
        bottom: 512,
    };
    let display = Display {
        rect,
        work: rect,
        scale: 1.,
        hz: 144,
    };
    let viewport = display.viewport();
    let mut stage = Stage::new(viewport, false, Monospace);
    let mut now = Duration::ZERO;
    let mut members = Vec::new();
    for (name, priority, width) in [
        ("a", 4, 119.),
        ("b", 3, 119.),
        ("c", 2, 44.),
        ("d", 1, 119.),
    ] {
        let id = ActivityId::new("region", name);
        let mut input = activity(name, priority);
        let Input::Command(HostCommand::Upsert(a)) = &mut input else {
            unreachable!()
        };
        a.views.compact_leading = Some(View::canvas(width, 16., vec![]));
        a.views.compact_trailing = Some(View::canvas(width, 16., vec![]));
        a.views.minimal = Some(View::ring(0.5, None));
        stage.handle(input, now);
        members.push(id);
    }
    stage.handle(
        Input::Restore(DetachedGroup {
            members: members.clone(),
            placement: Placement::clamped(0., 0.6),
        }),
        now,
    );
    settle(&mut stage, &mut now);
    let blob = BlobId::Anchor(stage.anchor_for(&members[0]).unwrap());
    let last = stage.segments(&blob).last().unwrap();
    assert_eq!(last.kind, island_core::scene::SegmentKind::Minimal);
    let rect = |stage: &Stage<Monospace>| {
        stage
            .frame()
            .blobs
            .iter()
            .find(|b| b.id == blob)
            .unwrap()
            .contour
            .rect()
    };
    let before = rect(&stage);
    assert!((before.x - 8.).abs() < 0.1);
    let p = last.rect.midpoint();
    stage.handle(Input::Move(p), now);
    settle(&mut stage, &mut now);
    let after = rect(&stage);
    assert_eq!(
        stage.segments(&blob).last().unwrap().kind,
        island_core::scene::SegmentKind::Compact
    );
    assert!(
        after.width > before.width + 100.,
        "fixture must widen the group"
    );
    assert!(
        after.x >= viewport.work.x + 8. - 0.05,
        "{before:?} -> {after:?}"
    );
    let window = Window::new(
        w!("Island widened Detached Blob"),
        WINDOW_EX_STYLE(0),
        display.work,
    )?;
    let mut region = InputRegion::default();
    region.update(&window, display, stage.frame())?;
    let installed = OwnedRegion::from_window(window.0);
    for segment in stage.segments(&blob) {
        assert!(installed.contains(display.screen(segment.rect.midpoint()), display));
    }
    Ok(())
}

#[test]
fn render_and_input_window_bounds_styles_and_hidden_visibility() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let base = WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
    for (window, expected, style) in [
        (
            &app.render_window,
            app.display.rect,
            base | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        ),
        (&app.input_window, app.display.work, base),
    ] {
        let mut rect = RECT::default();
        // SAFETY: Observe styles and physical bounds of the test's own windows.
        unsafe {
            GetWindowRect(window.0, &mut rect)?;
            assert_eq!(
                GetWindowLongPtrW(window.0, GWL_EXSTYLE) as u32 & style.0,
                style.0
            );
            assert_eq!(
                SendMessageW(window.0, WM_MOUSEACTIVATE, None, None).0,
                MA_NOACTIVATE as isize
            );
        }
        assert_eq!(rect, expected);
    }
    for hidden in [false, true, false] {
        app.stage.handle(Input::Hidden(hidden), now);
        settle(&mut app.stage, &mut now);
        app.draw(false, now)?;
        // SAFETY: Query visibility of the HWND owned by the fixture.
        assert_eq!(
            unsafe { IsWindowVisible(app.render_window.0) }.as_bool(),
            !hidden
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires an interactive input window that can be covered and revealed"]
fn covered_window_releases_hover_and_rearms_leave_tracking() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("first", 1), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let p = app.stage.frame().blobs[0].contour.center;
    let moved = mouse(&app, WM_MOUSEMOVE, p);
    CURSOR.set(Some(Some(app.display.screen(p))));
    app.pointer_message(&moved, now)?;
    assert!(app.tracking_leave && app.stage.next_deadline().is_some());
    let cover = Window::new(w!("Island occlusion"), WINDOW_EX_STYLE(0), app.display.rect)?;
    cover.visible(true);
    app.pointer_message(&moved, now)?;
    assert!(!app.tracking_leave && app.stage.next_deadline().is_none());
    drop(cover);
    app.pointer_message(&moved, now)?;
    assert!(app.tracking_leave);
    CURSOR.set(Some(None));
    app.pointer_message(&mouse(&app, WM_MOUSELEAVE, p), now)?;
    assert!(!app.tracking_leave && app.stage.next_deadline().is_none());
    app.pointer_message(&mouse(&app, WM_LBUTTONDOWN, p), now)?;
    // SAFETY: Inspect capture on the same UI thread as the press.
    assert_eq!(unsafe { GetCapture() }, app.input_window.0);
    app.pointer_message(&mouse(&app, WM_LBUTTONUP, p), now)?;
    // SAFETY: Inspect capture after releasing this fixture's HWND.
    assert_ne!(unsafe { GetCapture() }, app.input_window.0);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn work_area_change_keeps_the_renderer_and_tightens_the_input_window() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let real = app.display;
    let mut previous = real;
    previous.work.top += 32;
    app.display = previous;
    app.input_window.position(previous.work)?;
    let mut now = Duration::ZERO;
    app.stage.handle(Input::Viewport(previous.viewport()), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let presents = app.renderer.as_ref().unwrap().presents;
    assert!(presents > 0);
    app.environment(
        &MSG {
            wParam: WPARAM(WM_DISPLAYCHANGE as usize),
            ..Default::default()
        },
        now,
    )?;
    assert!(app.display == real);
    assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
    let mut render = RECT::default();
    let mut input = RECT::default();
    // SAFETY: Both windows belong to this test throughout the work-area change.
    unsafe {
        GetWindowRect(app.render_window.0, &mut render)?;
        GetWindowRect(app.input_window.0, &mut input)?;
    }
    assert_eq!(render, real.rect);
    assert_ne!(input, real.work);
    assert!(input.left >= real.work.left && input.top >= real.work.top);
    assert!(input.right <= real.work.right && input.bottom <= real.work.bottom);
    Ok(())
}

#[test]
fn input_window_is_a_tight_interactive_rectangle_for_window_detection() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("timer", 1), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let work = app.display.work;
    let compact = app.input_window.rect()?;
    assert_ne!(compact, work);
    assert!(compact.left >= work.left && compact.top >= work.top);
    assert!(compact.right <= work.right && compact.bottom <= work.bottom);
    assert!(compact.right - compact.left < work.right - work.left);
    assert!(compact.bottom - compact.top < work.bottom - work.top);
    // 模拟系统在显示器重排时移动弹窗；轮廓未变也要把输入窗移回原位。
    app.input_window.position(work)?;
    app.restore_positions(WM_DISPLAYCHANGE)?;
    assert_eq!(app.input_window.rect()?, compact);
    let frame = app.stage.frame();
    let blob = frame.blobs.iter().find(|b| b.interactive).unwrap();
    let contour = blob.contour;
    assert!(
        OwnedRegion::from_window(app.input_window.0)
            .contains(app.display.screen(contour.center), app.display)
    );
    let away = app.display.screen(Point::new(
        contour.rect().right() + 80. / app.display.scale,
        contour.rect().bottom() + 80. / app.display.scale,
    ));
    assert!(
        away.x < compact.left
            || away.x >= compact.right
            || away.y < compact.top
            || away.y >= compact.bottom,
        "the input window rectangle must not cover unrelated desktop pixels"
    );
    // 展开或拖动后矩形仍随实际交互区收紧，不能退回整个工作区。
    app.stage
        .handle(Input::Down(contour.center, Gesture::Left), now);
    app.stage.handle(Input::Up(contour.center), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let expanded = app.input_window.rect()?;
    assert_ne!(expanded, work);
    assert_ne!(expanded, compact);
    assert!(expanded.right - expanded.left < work.right - work.left);
    assert!(expanded.bottom - expanded.top < work.bottom - work.top);
    for blob in app.stage.frame().blobs.iter().filter(|b| b.interactive) {
        assert!(
            OwnedRegion::from_window(app.input_window.0)
                .contains(app.display.screen(blob.contour.center), app.display)
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires two attached monitors"]
fn dpi_monitor_change_keeps_both_desktop_windows_and_moves_only_the_dock() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let monitors = Desktop::attached_monitors()?;
    let _raw_mouse = monitor::raw_mouse();
    let mut app = App::new(true)?;
    let desktop = Desktop::load(app.target, app.display, app.scale)?;
    let bounds = (desktop.rect, desktop.input);
    app.apply_layout(app.target, app.display, Some(desktop), Duration::ZERO)?;
    let (sender, receiver) = mailbox::channel(&app.monitor_point)?;
    assert!(monitors.len() >= 2);
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let presents = app.renderer.as_ref().unwrap().presents;
    assert!(presents > 0);
    for monitor in monitors {
        let display = Display::on(monitor)?;
        CURSOR.set(Some(Some(POINT {
            x: display.rect.left,
            y: display.rect.top,
        })));
        sender.send(Input::MonitorPolicy(MonitorPolicy::Primary))?;
        sender.send(Input::MonitorPolicy(MonitorPolicy::Cursor))?;
        app.messages(&receiver, Instant::now(), &mut |_| {})?;
        let mut render = RECT::default();
        let mut input = RECT::default();
        // SAFETY: Both windows belong to the current test thread.
        unsafe {
            GetWindowRect(app.render_window.0, &mut render)?;
            GetWindowRect(app.input_window.0, &mut input)?;
        }
        assert_eq!(render, bounds.0);
        assert_ne!(input, bounds.1);
        assert!(input.left >= bounds.1.left && input.top >= bounds.1.top);
        assert!(input.right <= bounds.1.right && input.bottom <= bounds.1.bottom);
        assert!(app.display == display);
        let dock = app.desktop.as_ref().unwrap().dock(display).dock();
        assert!(app.stage.frame().hit(dock).is_some());
        assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
    }
    CURSOR.set(None);
    Ok(())
}

#[test]
fn motion_in_the_reading_margin_keeps_primary_idle_without_a_deadline() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("first", 1), now);
    settle(&mut app.stage, &mut now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), now);
    app.stage.handle(Input::Up(anchor), now);
    settle(&mut app.stage, &mut now);
    let rect = app
        .stage
        .frame()
        .blobs
        .iter()
        .find(|b| matches!(b.id, BlobId::Expanded(_)))
        .unwrap()
        .contour
        .rect();
    let margin = app
        .display
        .screen(Point::new(rect.midpoint().x, rect.bottom() + 6.));
    CURSOR.set(Some(Some(margin)));
    assert!(app.input_deadline().is_none());
    app.pointer_motion(margin, now, false)?;
    assert!(app.input_deadline().is_none());
    now += Duration::from_secs(1);
    app.pointer_motion(
        POINT {
            x: margin.x + 1,
            ..margin
        },
        now,
        false,
    )?;
    assert!(app.input_deadline().is_none());
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    CURSOR.set(None);
    Ok(())
}

#[test]
fn inaccessible_cursor_after_expanded_leave_preserves_the_collapse_deadline() -> Result<(), Error> {
    let _com = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("first", 1), now);
    settle(&mut app.stage, &mut now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), now);
    app.stage.handle(Input::Up(anchor), now);
    settle(&mut app.stage, &mut now);
    let expanded = app
        .stage
        .frame()
        .blobs
        .iter()
        .find(|b| matches!(b.id, BlobId::Expanded(_)))
        .unwrap()
        .contour
        .center;
    app.stage.handle(Input::Move(expanded), now);
    app.tracking_leave = true;
    CURSOR.set(Some(None));
    app.pointer_message(&mouse(&app, WM_MOUSELEAVE, expanded), now)?;
    assert!(!app.tracking_leave);
    let deadline = now + Duration::from_millis(450);
    assert_eq!(app.input_deadline(), Some(deadline));
    app.check_cursor_deadline(deadline)?;
    assert!(app.stage.arbiter().decision().expanded.is_none());
    CURSOR.set(None);
    Ok(())
}

#[test]
fn hidden_empty_startup_waits_for_visible_content_before_creating_a_device() -> Result<(), Error> {
    let _com = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    app.stage.handle(Input::Hidden(true), now);
    settle(&mut app.stage, &mut now);
    assert!(app.stage.frame().blobs.is_empty());
    app.draw(false, now)?;
    assert!(app.renderer.is_none());
    // SAFETY: The app retains this live render HWND through its Hidden state.
    assert!(!unsafe { IsWindowVisible(app.render_window.0) }.as_bool());
    app.stage.handle(Input::Hidden(false), now);
    app.advance(0., now)?;
    assert!(app.stage.frame().blobs.is_empty());
    app.draw(false, now)?;
    assert!(app.windows_visible);
    // SAFETY: Self-tests show the render HWND and keep hardware input on the desktop.
    unsafe {
        assert!(IsWindowVisible(app.render_window.0).as_bool());
        assert!(!IsWindowVisible(app.input_window.0).as_bool());
    }
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert!(app.renderer.as_ref().unwrap().presents > 0);
    Ok(())
}

fn visible_windows(app: &App) -> (bool, bool) {
    // SAFETY: App owns both HWNDs on this test thread.
    unsafe {
        (
            IsWindowVisible(app.render_window.0).as_bool(),
            IsWindowVisible(app.input_window.0).as_bool(),
        )
    }
}

#[test]
fn an_occluded_fullscreen_transition_sleeps_both_hwnds_and_wakes_before_the_first_frame()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    assert!(app.foreground.is_none());
    CURSOR.set(Some(None));
    let mut now = Duration::ZERO;
    app.stage.handle(activity("first", 1), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let dock = app.stage.frame().blobs[0].contour.center;
    let hit = |app: &App| {
        OwnedRegion::from_window(app.input_window.0).contains(app.display.screen(dock), app.display)
    };
    assert_eq!(visible_windows(&app), (true, true));
    assert!(hit(&app));
    app.stage
        .handle(Input::Foreground(Foreground::Fullscreen), now);
    assert!(!app.settle_occluded_hidden());
    now = app.stage.next_deadline().unwrap();
    app.stage.expire(now);
    assert!(!app.stage.is_settled());
    assert!(app.settle_occluded_hidden());
    app.draw(false, now)?;
    assert_eq!(visible_windows(&app), (false, false));
    assert!(app.stage.is_settled() && app.stage.frame().blobs.is_empty());
    assert!(!hit(&app));
    assert!(app.input_deadline().is_none());
    let presents = app.renderer.as_ref().unwrap().presents;
    let frames = app.stats.frame;
    now += Duration::from_secs(1);
    assert!(!app.advance(1., now)?);
    assert_eq!(
        (app.stats.frame, app.renderer.as_ref().unwrap().presents),
        (frames, presents)
    );
    app.stage.handle(Input::Foreground(Foreground::Normal), now);
    now = app.stage.next_deadline().unwrap();
    app.stage.expire(now);
    assert!(app.needs_windows() && app.stage.frame().blobs.is_empty());
    // SAFETY: Only inspect the calling UI thread's active HWND around SW_SHOWNA.
    let active = unsafe { GetActiveWindow() };
    app.set_windows_visible(true)?;
    assert_eq!(visible_windows(&app), (true, true));
    // 第一帧之前即使没有可点击像素，截图工具仍能读到输入窗矩形。
    let r = app.input_window.rect()?;
    assert_eq!((r.right - r.left, r.bottom - r.top), (1, 1));
    assert!(
        !hit(&app),
        "a stale input contour became clickable before the first frame"
    );
    // SAFETY: The show requests have completed on this thread.
    assert_eq!(unsafe { GetActiveWindow() }, active);
    assert_eq!(
        (app.stats.frame, app.renderer.as_ref().unwrap().presents),
        (frames, presents)
    );
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert!(hit(&app) && app.renderer.as_ref().unwrap().presents > presents);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn fullscreen_alert_wakes_both_windows_and_hides_them_after_timeout_or_first_frame_dismissal()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    CURSOR.set(Some(None));
    let mut now = Duration::ZERO;
    let mut policy = PluginPolicy::default();
    policy.overrides.insert(
        DEFAULT_ALERT_CHANNEL.into(),
        ChannelOverride {
            level: Some(InterruptionLevel::Prominent),
            break_fullscreen: Some(true),
            ..Default::default()
        },
    );
    app.stage
        .handle(Input::Configure("test".into(), policy), now);
    app.stage
        .handle(Input::Foreground(Foreground::Fullscreen), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;

    let frame = |app: &mut App, dt: Duration, now| -> Result<bool, Error> {
        let changed = app.advance(dt.as_secs_f32(), now)?;
        if app.needs_draw(changed) {
            app.draw(false, now)?;
        }
        Ok(changed)
    };
    let counts = |app: &App| {
        (
            app.stats.frame,
            app.renderer.as_ref().map_or(0, |r| r.presents),
        )
    };
    for dismiss_immediately in [false, true] {
        assert!(app.stage.concealed() && app.stage.is_settled());
        assert_eq!(visible_windows(&app), (false, false));
        let before = counts(&app);
        let id = ActivityId::new("test", "urgent");
        let alert = AlertSnapshot::new(id.clone(), ActivityViews::default());
        app.stage
            .handle(Input::Command(HostCommand::Alert(Box::new(alert))), now);
        assert!(app.needs_windows());
        app.set_windows_visible(true)?;
        assert_eq!(visible_windows(&app), (true, true));
        frame(&mut app, Duration::ZERO, now)?;
        assert!(app.stage.frame().blobs.is_empty());
        assert!(!app.redraw);
        assert_eq!(counts(&app), before);

        if dismiss_immediately {
            app.stage
                .handle(Input::Command(HostCommand::Dismiss(id)), now);
            assert!(!frame(&mut app, Duration::ZERO, now)?);
            assert_eq!(counts(&app), before);
        } else {
            let dt = Duration::from_millis(16);
            now += dt;
            frame(&mut app, dt, now)?;
            assert!(
                app.stage
                    .frame()
                    .blobs
                    .iter()
                    .any(|b| b.id == BlobId::Expanded(Anchor::Dock))
            );
            assert_eq!(visible_windows(&app), (true, true));
            assert!(counts(&app).1 > before.1);
            now = app.stage.next_deadline().unwrap();
            app.stage.expire(now);
            assert_eq!(
                app.stage.drain_events().collect::<Vec<_>>(),
                [StageEvent::AlertEnded(id, 0, AlertEndReason::Timeout)]
            );
            assert!(
                app.needs_windows(),
                "the visible Alert still has an exit transition"
            );
            for _ in 0..120 {
                now += dt;
                frame(&mut app, dt, now)?;
                if app.stage.is_settled() {
                    break;
                }
            }
        }
        assert!(app.stage.concealed() && app.stage.is_settled());
        assert_eq!(visible_windows(&app), (false, false));
        assert!(!app.needs_draw(false));
        assert!(app.input_deadline().is_none());
    }
    CURSOR.set(None);
    Ok(())
}

#[test]
fn repeated_device_loss_waits_for_a_future_deadline_and_resets_on_success() {
    let start = Instant::now();
    let frame = Duration::from_nanos(1_000_000_000 / 144);
    let mut retry = DeviceRetry::default();
    let mut now = start;
    let mut previous = Duration::ZERO;
    for _ in 0..10 {
        retry.fail(now, frame);
        let until = retry.deadline.expect("device retry has a wake deadline");
        assert!(until > now);
        let delay = until.duration_since(now);
        assert!(delay >= previous);
        previous = delay;
        now = until;
    }
    retry.reset();
    assert!(retry.deadline.is_none());
    retry.fail(now, frame);
    assert!(
        retry
            .deadline
            .is_some_and(|at| at > now && at < now + previous)
    );
}

#[test]
fn display_power_only_pauses_the_flush_clock_and_dim_resumes_it() -> Result<(), Error> {
    use windows::Win32::System::{
        Power::POWERBROADCAST_SETTING, SystemServices::GUID_SESSION_DISPLAY_STATUS,
    };

    let _desktop = init_desktop()?;
    // 不注册真实电源通知，避免初始状态和合成事件竞争。
    let mut app = App::on_monitor(true, primary_monitor(), IslandScale::default())?;
    let (_tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    for (state, length, off) in [
        (0, 4, true),
        (1, 0, true),
        (2, 4, false),
        (0, 4, true),
        (1, 4, false),
    ] {
        let setting = POWERBROADCAST_SETTING {
            PowerSetting: GUID_SESSION_DISPLAY_STATUS,
            DataLength: length,
            Data: [state],
        };
        // SAFETY: 同线程同步派送，回调返回后消息队列不能再引用局部设置。
        unsafe {
            SendMessageW(
                app.render_window.0,
                WM_POWERBROADCAST,
                Some(WPARAM(PBT_POWERSETTINGCHANGE as usize)),
                Some(LPARAM((&raw const setting) as isize)),
            );
        }
        assert!(app.messages(&rx, start, &mut |_| {})?);
        assert_eq!(app.display_off, CLOCK.is_none() && off);
    }
    Ok(())
}

#[test]
fn dpi_notifications_refresh_the_target_scale_despite_stale_handles_and_oversized_suggestions()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let target = app.target;
    let actual = Display::on(target)?;
    let oversized = RECT {
        left: -40000,
        top: -30000,
        right: 40000,
        bottom: 30000,
    };
    for suggestion in [LPARAM(0), LPARAM((&raw const oversized) as isize)] {
        app.display.scale = actual.scale + 1.;
        let mut msg = MSG::default();
        // SAFETY: Send on the owning thread; the optional suggested RECT lives through the call.
        unsafe {
            SendMessageW(
                app.render_window.0,
                WM_DPICHANGED,
                Some(WPARAM(96 | (96 << 16))),
                Some(suggestion),
            );
            loop {
                assert!(
                    PeekMessageW(
                        &mut msg,
                        Some(app.render_window.0),
                        ENVIRONMENT,
                        ENVIRONMENT,
                        PM_REMOVE
                    )
                    .as_bool()
                );
                if msg.wParam.0 == WM_DPICHANGED as usize {
                    break;
                }
            }
        }
        assert_eq!(msg.lParam, LPARAM(0));
        app.environment(&msg, Duration::ZERO)?;
        assert_eq!(app.target, target);
        assert!(app.display == actual);
    }
    app.display.scale = actual.scale + 1.;
    app.environment(
        &MSG {
            wParam: WPARAM(WM_DPICHANGED as usize),
            lParam: LPARAM(-2),
            ..Default::default()
        },
        Duration::ZERO,
    )?;
    assert_eq!(app.target, target);
    assert!(
        app.display == actual,
        "old notification hid a real target DPI change"
    );
    Ok(())
}

#[test]
fn advancing_a_collapse_deadline_synchronizes_the_expanded_hook() -> Result<(), Error> {
    let _com = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    app.stage.handle(activity("first", 1), now);
    settle(&mut app.stage, &mut now);
    let p = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(p, Gesture::Left), now);
    app.stage.handle(Input::Up(p), now);
    assert!(app.hook.is_none());
    app.advance(0., now)?;
    assert!(app.hook.is_some());
    settle(&mut app.stage, &mut now);
    let expanded = app
        .stage
        .frame()
        .blobs
        .iter()
        .find(|b| matches!(b.id, BlobId::Expanded(_)))
        .unwrap()
        .contour
        .center;
    app.stage.handle(Input::Move(expanded), now);
    app.stage.handle(Input::Leave, now);
    let until = app.stage.next_deadline().unwrap();
    app.advance((until - now).as_secs_f32(), until)?;
    assert!(app.stage.arbiter().decision().expanded.is_none());
    assert!(
        app.hook.is_none(),
        "the last advance must remove the hook before idle wait"
    );
    Ok(())
}

#[test]
fn canvas_hover_requests_one_frame_beat_without_extra_presents_then_sleeps() -> Result<(), Error> {
    use island_core::{
        stage::CanvasHover,
        view::{Canvas, CanvasOp, Color, Rect, ViewKind},
    };

    let _com = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let chart = View::new(ViewKind::Canvas(Canvas {
        width: 60.,
        height: 18.,
        ops: [CanvasOp::Rect {
            rect: Rect::new(0., 0., 60., 18.),
            corner: 0.,
            color: Color::TEXT_PRIMARY.into(),
        }]
        .into(),
        scroll: None,
        instant: true,
        hover: true,
        generation: 1,
    }))
    .key("chart");
    app.stage.handle(
        Input::Command(HostCommand::Upsert(Box::new(ActivitySnapshot {
            id: ActivityId::new("region", "hover"),
            channel: "default".into(),
            priority: 1,
            active: false,
            accent: None,
            views: ActivityViews {
                compact_leading: Some(chart),
                ..Default::default()
            },
        }))),
        now,
    );
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let _ = app.stage.drain_events().count();
    let frames_before = app.stats.frame;
    assert!(!app.needs_clock());

    let mut bounds = None;
    app.stage.draw_commands(|c| {
        if matches!(c.paint, island_core::layout::Paint::Canvas(_)) {
            bounds = Some(c.rect);
        }
    });
    let r = bounds.unwrap();
    for t in [0.2, 0.5, 0.8] {
        let p = Point::new(r.x + r.width * t, r.midpoint().y);
        app.pointer_message(&mouse(&app, WM_MOUSEMOVE, p), now)?;
    }
    assert!(app.needs_clock());
    assert!(app.stage.drain_events().next().is_none());

    now += Duration::from_millis(7);
    let mut retry = DeviceRetry::default();
    let changed = app.advance(0.007, now)?;
    app.present(changed, false, now, &mut retry)?;
    assert!(!changed);
    assert_eq!(app.stats.frame, frames_before);
    assert!(!app.needs_clock());
    let events: Vec<_> = app.stage.drain_events().collect();
    assert!(matches!(
        events.as_slice(),
        [StageEvent::CanvasHover(CanvasHover { point: Some((x, _)), .. })]
            if (*x - 0.8).abs() < 0.05
    ));

    app.pointer_message(&mouse(&app, WM_MOUSELEAVE, r.midpoint()), now)?;
    assert!(app.needs_clock());
    now += Duration::from_millis(7);
    let changed = app.advance(0.007, now)?;
    app.present(changed, false, now, &mut retry)?;
    assert!(!changed);
    assert_eq!(app.stats.frame, frames_before);
    assert!(!app.needs_clock());
    assert!(matches!(
        app.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(CanvasHover { point: None, .. })]
    ));
    Ok(())
}
