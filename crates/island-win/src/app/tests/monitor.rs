use super::*;
use std::sync::{Mutex, MutexGuard, PoisonError};
use windows::Win32::{
    Devices::HumanInterfaceDevice::{HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC},
    UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK},
};

pub(super) fn raw_mouse() -> MutexGuard<'static, ()> {
    // There is no shared data to poison. Each fixture drops its USER32 registration
    // before releasing this process-wide exclusion, including during unwinding.
    static RAW_MOUSE: Mutex<()> = Mutex::new(());
    RAW_MOUSE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn registered_mouse() -> Option<RAWINPUTDEVICE> {
    let size = size_of::<RAWINPUTDEVICE>() as u32;
    let mut count = 0;
    // SAFETY: The size query precedes the write into exactly that many descriptors.
    unsafe {
        assert_eq!(GetRegisteredRawInputDevices(None, &mut count, size), 0);
        if count == 0 {
            return None;
        }
        let mut devices = vec![RAWINPUTDEVICE::default(); count as usize];
        let n = GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, size);
        assert_ne!(n, u32::MAX);
        devices.into_iter().take(n as usize).find(|d| {
            d.usUsagePage == HID_USAGE_PAGE_GENERIC && d.usUsage == HID_USAGE_GENERIC_MOUSE
        })
    }
}

#[test]
fn mailbox_switches_the_background_mouse_registration_and_drops_it_on_exit() -> Result<(), Error> {
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    assert_eq!(app.tracker.policy(), MonitorPolicy::Primary);
    assert!(registered_mouse().is_none());
    let primary_id = crate::attached_monitors()[0].id;
    for policy in [
        MonitorPolicy::Cursor,
        MonitorPolicy::Cursor,
        MonitorPolicy::Foreground,
        MonitorPolicy::Monitor(0xdead_beef),
        MonitorPolicy::Monitor(primary_id),
        MonitorPolicy::Primary,
        MonitorPolicy::Cursor,
    ] {
        tx.send(Input::MonitorPolicy(policy))?;
        assert!(app.messages(&rx, start, &mut |_| {})?);
        assert_eq!(app.tracker.policy(), policy);
        if matches!(policy, MonitorPolicy::Primary | MonitorPolicy::Monitor(_)) {
            assert_eq!(app.target, primary_monitor());
        }
        let registration = registered_mouse().map(|d| (d.hwndTarget, d.dwFlags));
        assert_eq!(
            registration,
            (policy == MonitorPolicy::Cursor).then_some((app.render_window.0, RIDEV_INPUTSINK))
        );
    }
    drop(app);
    assert!(registered_mouse().is_none());
    Ok(())
}

// 在同一物理扫描行核对 GPU 与输入窗口的中心和宽度。
fn check_widths(app: &App, expected: &[(POINT, usize)]) -> Result<crate::Pixels, Error> {
    let (rect, work) = app.window_bounds();
    let d = Display {
        rect,
        work,
        ..app.display
    };
    let image = app.renderer.as_ref().unwrap().capture(d.extent())?;
    let region = OwnedRegion::from_window(app.input_window.0);
    let (pixels, _) = image.bgra.as_chunks::<4>();
    for &(center, width) in expected {
        let row = (center.y - rect.top - image.top) as usize;
        let line = pixels.chunks_exact(image.width as usize).nth(row).unwrap();
        assert_eq!(line[(center.x - rect.left - image.left) as usize][3], 255);
        assert_eq!(line.iter().filter(|p| p[3] == 255).count(), width);
        // 捕获期间 HWND 区域冻结，松手才按新轮廓重建。
        if app.captured.is_some() {
            assert!(app.hits_island(app.point(center)));
            continue;
        }
        assert!(region.contains(center, d));
        let hits = (work.left..work.right)
            .filter(|&x| region.contains(POINT { x, ..center }, d))
            .count();
        // 工作区为奇数宽时，两个端点都可能正好落在像素中心。
        assert!(hits.abs_diff(width) <= 1);
    }
    assert!(!app.needs_clock());
    Ok(image)
}

fn timer_activity() -> Input {
    let Input::Command(HostCommand::Upsert(mut item)) = activity("timer", 1) else {
        unreachable!()
    };
    item.views.compact_leading = Some(View::symbol("Clock"));
    item.views.compact_trailing = Some(View::text("25:00", TextStyle::Metric));
    Input::Command(HostCommand::Upsert(item))
}

#[test]
#[ignore = "需要主屏底部任务栏两侧各有至少 184 DIP 空隙"]
fn real_taskbar_drag_and_hit_regions() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let d = app.display;
    let desktop = Desktop::load(app.target, d, app.scale)?;
    app.apply_layout(app.target, d, Some(desktop), Duration::ZERO)?;
    app.taskbar = Some(taskbar::Watcher::start(app.render_window.0)?);
    let (_sender, receiver) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    while app.gaps.is_empty() {
        let timeout = Duration::from_secs(8)
            .checked_sub(start.elapsed())
            .ok_or(Error::Check("UIA taskbar snapshot timeout"))?;
        wait(receiver.event(), Some(timeout))?;
        app.messages(&receiver, start, &mut |_| {})?;
    }
    println!("taskbar: {:?}, scale={}", app.gaps, d.scale);
    let mut now = start.elapsed();
    app.stage.handle(timer_activity(), now);
    settle(&mut app.stage, &mut now);
    let mid = (d.work.bottom + d.rect.bottom) / 2;
    let center = (d.rect.left + d.rect.right) / 2;
    let export = std::env::var_os("ISLAND_EXPORT_TASKBAR_FRAMES");
    let mut frames = Vec::new();
    let timer = |app: &App| {
        let frame = app.stage.frame();
        let b = frame.blobs.iter().find(|b| b.owner.is_some()).unwrap();
        (d.screen(b.contour.center), b.taskbar_slot)
    };
    for (name, x, y, detached) in [
        ("before", center, d.work.bottom - 20, false),
        ("left", d.rect.left + 20, mid, false),
        ("right", d.rect.right - 20, mid, false),
        ("out", center, d.work.bottom - 100, false),
        ("detached-left", d.rect.left + 20, mid, true),
        ("detached-right", d.rect.right - 20, mid, true),
        ("detached-out", center, d.work.bottom - 100, true),
    ] {
        let (press, release) = if detached {
            (WM_LBUTTONDOWN, WM_LBUTTONUP)
        } else {
            (WM_RBUTTONDOWN, WM_RBUTTONUP)
        };
        for (msg, p) in [
            (press, timer(&app).0),
            (WM_MOUSEMOVE, POINT { x, y }),
            (release, POINT { x, y }),
            (WM_MOUSELEAVE, POINT { x, y }),
        ] {
            app.pointer_message(&mouse_screen(&app, msg, p), now)?;
        }
        app.messages(&receiver, start, &mut |_| {})?;
        settle(&mut app.stage, &mut now);
        app.draw(false, now)?;
        let (point, slot) = timer(&app);
        println!(
            "{name}: {point:?}, slot={slot:?}, clock={}",
            app.needs_clock()
        );
        assert_eq!(point.y >= d.work.bottom, y == mid);
        assert_eq!(app.stage.taskbar_slot().is_some(), !detached && y == mid);
        if y == mid {
            assert_eq!(point.x < center, x < center);
            app.input_window.show()?;
            let hit = app.input_at(point);
            let outside = app.input_at(POINT { x: center, y: mid });
            app.input_window.visible(false);
            assert!(hit && !outside);
        }
        let pixels = check_widths(&app, &[(point, (168. * d.scale).round() as usize)])?;
        if export.is_some() {
            frames.push((name, pixels));
        }
    }
    if let Some(dir) = export {
        crate::export_frames(dir.into(), frames)?;
    }
    Ok(())
}

fn mixed_dpi_screens() -> [Display; 2] {
    [(0, 0, 1.), (-1200, -135, 1.5)].map(|(left, top, scale)| {
        let rect = RECT {
            left,
            top,
            right: left + 1200,
            bottom: top + 900,
        };
        Display {
            rect,
            work: rect,
            scale,
            hz: 60,
        }
    })
}

#[test]
fn mixed_dpi_taskbars_release_both_hits_as_soon_as_the_gaps_close() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let [primary, secondary] = mixed_dpi_screens().map(|mut d| {
        d.work.bottom -= (48. * d.scale) as i32;
        d
    });
    let desktop = Desktop::new(vec![(1, primary), (2, secondary)]);
    app.apply_layout(app.target, primary, Some(desktop), now)?;
    app.stage.handle(timer_activity(), now);
    settle(&mut app.stage, &mut now);
    // 首份 UIA 快照前就跨屏松手，随后 Dock 和单元分别占用自己屏幕的右侧。
    let down = primary.screen(app.stage.frame().blobs[0].contour.center);
    let drop = POINT { x: -150, y: 729 };
    for (msg, p) in [
        (WM_LBUTTONDOWN, down),
        (WM_MOUSEMOVE, drop),
        (WM_LBUTTONUP, drop),
    ] {
        app.pointer_message(&mouse_screen(&app, msg, p), now)?;
    }
    app.stage.handle(
        Input::DockPosition(island_core::DockPosition::TaskbarRight),
        now,
    );
    app.stage.handle(activity("dock", 1), now);
    let policy = HidePolicy {
        maximized: true,
        ..Default::default()
    };
    app.stage.handle(Input::HidePolicy(policy, None), now);
    settle(&mut app.stage, &mut now);
    let dock = POINT { x: 808, y: 876 };
    let timer = POINT { x: -438, y: 729 };
    // 托盘左侧刚好容纳 184 DIP，随后被窗口列表挤掉一个物理像素。
    for loss in [0, 1, 0] {
        if loss > 0 {
            // 最大化在任务栏内不唤醒宿主，下一条消息才是空隙失效。
            app.stage
                .handle(Input::Foreground(Foreground::Maximized), now);
            now += Duration::from_secs(10);
        }
        app.gaps = [primary, secondary]
            .map(|d| {
                let tray = d.rect.right - 300;
                let width = (184. * d.scale) as i32 - loss;
                taskbar::Gaps {
                    bounds: d.taskbar_bounds(),
                    left: d.rect.left..d.rect.left + 400,
                    right: tray - width..tray,
                }
            })
            .into();
        app.sync_taskbars(now);
        app.advance(0., now)?;
        app.draw(false, now)?;
        let region = OwnedRegion::from_window(app.input_window.0);
        if loss == 0 {
            let pixels = check_widths(&app, &[(dock, 168), (timer, 252)])?;
            assert!(!region.contains(drop, secondary));
            if let Some(dir) = std::env::var_os("ISLAND_EXPORT_TASKBAR_FRAMES") {
                crate::export_frames(dir.into(), vec![("detached", pixels)])?;
            }
        } else {
            assert!(app.stage.taskbar_slot().is_none());
            assert_eq!(
                app.stage.next_deadline(),
                Some(now + Duration::from_secs(3))
            );
            assert!(!region.contains(dock, primary) && !region.contains(timer, secondary));
        }
    }
    Ok(())
}

#[test]
fn mixed_dpi_parking_keeps_gpu_and_hwnd_hits_on_the_drop_screen() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let [primary, other] = mixed_dpi_screens().map(|mut d| {
        d.work.left += 48;
        d.work.top += 45;
        d
    });
    let desktop = Desktop::new(vec![(1, primary), (2, other)]);
    let main = app.target;
    app.apply_layout(main, primary, Some(desktop), now)?;
    app.stage.handle(activity("park", 1), now);
    settle(&mut app.stage, &mut now);
    let down = primary.screen(app.stage.frame().blobs[0].contour.center);
    let drop = POINT { x: -450, y: 390 };
    for (msg, point) in [
        (WM_LBUTTONDOWN, down),
        (WM_MOUSEMOVE, drop),
        (WM_LBUTTONUP, drop),
    ] {
        app.pointer_message(&mouse_screen(&app, msg, point), now)?;
    }
    settle(&mut app.stage, &mut now);
    let secondary = HMONITOR(std::ptr::without_provenance_mut(1));
    // 换屏请求与枚举之间拔线，保留完整旧布局，后续仍能换屏。
    let bounds = app.window_bounds();
    app.apply_display(secondary, other, now)?;
    assert_eq!(app.target, main);
    assert_eq!(app.window_bounds(), bounds);
    for (target, display) in [(secondary, other), (main, primary)] {
        app.apply_layout(target, display, None, now)?;
        settle(&mut app.stage, &mut now);
        app.draw(false, now)?;
        // 单元停在 150% 屏（168 DIP），只有 Idle（96 DIP）随 Dock 换屏。
        let area = display.viewport().work;
        let dock = display.screen(Point::new(area.midpoint().x, area.y + 8. + 12.));
        check_widths(&app, &[(drop, 252), (dock, (96. * display.scale) as usize)])?;
    }
    // 右拖 Idle 到副屏左侧 20% 处：预览跟随副屏 DPI，松手后按主屏策略定位。
    app.stage.handle(Input::ReducedMotion(true), now);
    let dock = POINT { x: 624, y: 65 };
    let side = POINT { x: -1151, y: 81 };
    app.pointer_message(&mouse_screen(&app, WM_RBUTTONDOWN, dock), now)?;
    app.pointer_message(&mouse_screen(&app, WM_MOUSEMOVE, side), now)?;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert_eq!(app.captured, Some(Gesture::Right));
    check_widths(&app, &[(POINT { x: -1122, y: 81 }, 36), (drop, 252)])?;
    app.pointer_message(&mouse_screen(&app, WM_RBUTTONUP, side), now)?;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert!(app.captured.is_none());
    check_widths(&app, &[(POINT { x: 68, y: 216 }, 24), (drop, 252)])?;
    for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
        app.pointer_message(&mouse_screen(&app, message, drop), now)?;
    }
    assert!(app.user_expanded());
    Ok(())
}

#[test]
fn island_scale_keeps_dock_pixels_and_input_aligned_from_the_first_frame() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let system = app.display;
    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    for (percent, width) in [(75, 72), (250, 240), (125, 120)] {
        tx.send(Input::Scale(IslandScale::fixed(percent).unwrap()))?;
        assert!(app.messages(&rx, start, &mut |_| {})?);
        app.advance(0., now)?;
        app.draw(false, now)?;
        let d = app.display;
        assert_eq!((d.work, d.rect), (system.work, system.rect));
        let center = d.screen(app.stage.frame().blobs[0].contour.center);
        assert!((center.x - (d.work.left + d.work.right) / 2).abs() <= 1);
        check_widths(&app, &[(center, width)])?;
    }
    // 手动期间收到新的系统 DPI，不重复绘制；恢复跟随时立即采用最新值。
    let mut updated = system;
    updated.scale = 1.75;
    app.apply_display(app.target, updated, now)?;
    assert_eq!(app.display.scale, 1.25);
    assert!(!app.needs_clock());
    app.set_scale(IslandScale::default(), now)?;
    assert!(app.display == updated);
    Ok(())
}

fn expand(app: &mut App, now: &mut Duration) {
    app.stage.handle(activity("monitor", 1), *now);
    settle(&mut app.stage, now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), *now);
    app.stage.handle(Input::Up(anchor), *now);
    settle(&mut app.stage, now);
    assert!(app.user_expanded());
}

#[test]
fn cursor_resamples_on_the_last_collapse_frame_without_another_motion() -> Result<(), Error> {
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    expand(&mut app, &mut now);
    let target = app.target;
    // Opaque identity for the former screen. Only the real sampled candidate is queried.
    let former = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(former, target);
    app.target = former;
    app.captured = Some(Gesture::Left);
    CURSOR.set(Some(None));
    app.tracker
        .set_policy(MonitorPolicy::Cursor, app.render_window.0)?;
    app.follow_monitor(now)?;
    app.release_capture()?;
    app.follow_monitor(now)?;
    assert_eq!(app.target, former);
    app.stage.handle(Input::OutsideDown, now);
    assert!(app.stage.arbiter().decision().expanded.is_none());
    let expanded = |app: &App| {
        app.stage
            .frame()
            .blobs
            .iter()
            .any(|b| matches!(b.id, BlobId::Expanded(_)))
    };
    assert!(expanded(&app));
    CURSOR.set(Some(Some(POINT::default())));
    let dt = Duration::from_millis(7);
    for _ in 0..500 {
        now += dt;
        app.advance(dt.as_secs_f32(), now)?;
        if !expanded(&app) {
            break;
        }
        assert_eq!(app.target, former, "moved during the collapse spring");
    }
    assert!(!expanded(&app));
    assert_eq!(app.target, target);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn monitor_move_inside_advance_consumes_new_geometry_before_the_next_idle_wake() -> Result<(), Error>
{
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    let target = app.target;
    app.target = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(app.target, target);
    app.tracker.request();
    assert!(app.advance(0., now)?);
    assert_eq!(app.target, target);
    app.draw(false, now)?;
    assert!(app.stage.is_settled());
    let changed = app.advance(0., now + Duration::from_secs(1))?;
    assert!(
        !app.needs_draw(changed),
        "an unrelated wake redrew the transferred frame"
    );
    Ok(())
}

#[test]
fn reading_under_every_monitor_policy_uses_only_the_one_shot_collapse_deadline() -> Result<(), Error>
{
    let _device = raw_mouse();
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    expand(&mut app, &mut now);
    assert!(!app.tracking_leave);
    let rect = app
        .stage
        .frame()
        .blobs
        .iter()
        .find(|b| matches!(b.id, BlobId::Expanded(_)))
        .unwrap()
        .contour
        .rect();
    let point = |offset| {
        app.display
            .screen(Point::new(rect.midpoint().x, rect.bottom() + offset))
    };
    let (margin, outside) = (point(6.), point(40.));
    assert!(app.input_deadline().is_none());
    CURSOR.set(Some(Some(margin)));
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    app.tracker
        .set_policy(MonitorPolicy::Cursor, app.render_window.0)?;
    CURSOR.set(Some(Some(margin)));
    app.sync_cursor(now)?;
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    assert_eq!(app.input_deadline(), None);
    CURSOR.set(Some(Some(outside)));
    app.sync_cursor(now)?;
    assert_eq!(app.input_deadline(), Some(now + Duration::from_millis(450)));
    now += Duration::from_millis(100);
    CURSOR.set(Some(Some(margin)));
    app.sync_cursor(now)?;
    assert_eq!(app.input_deadline(), None);
    app.tracker
        .set_policy(MonitorPolicy::Foreground, app.render_window.0)?;
    app.sync_hook(now)?;
    assert!(app.hook.as_ref().unwrap().reading_cursor());
    assert!(app.input_deadline().is_none());
    CURSOR.set(None);
    Ok(())
}

#[test]
fn unplug_falls_back_during_capture_updates_both_windows_pointer_and_fullscreen()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    let primary = app.display;
    app.stage.handle(activity("drag", 1), now);
    settle(&mut app.stage, &mut now);
    let anchor = app.stage.frame().blobs[0].contour.center;
    app.stage.handle(Input::Down(anchor, Gesture::Left), now);
    app.stage
        .handle(Input::Move(Point::new(anchor.x, anchor.y + 120.)), now);
    assert!(app.stage.capturing());
    // SAFETY: This fixture only captures its own HWND and the transition releases it.
    unsafe {
        SetCapture(app.input_window.0);
    }
    app.captured = Some(Gesture::Left);
    CURSOR.set(Some(None));
    app.foreground = Some(foreground::Watcher::start()?);
    app.target = HMONITOR((-2isize) as *mut _);
    for rect in [&mut app.display.rect, &mut app.display.work] {
        rect.left -= 920;
        rect.right -= 920;
    }
    app.render_window.position(app.display.rect)?;
    app.input_window.position(app.display.work)?;
    app.environment(
        &MSG {
            wParam: WPARAM(WM_DISPLAYCHANGE as usize),
            ..Default::default()
        },
        now,
    )?;
    assert_eq!(app.target, primary_monitor());
    assert!(app.display == primary);
    assert!(!app.stage.capturing() && app.captured.is_none());
    assert_eq!(app.cursor_checked, now);
    assert_eq!(
        app.foreground.as_ref().unwrap().sampled_bounds,
        Some(primary.rect)
    );
    // SAFETY: Query capture, region and screen bounds on the fixture's own UI thread.
    unsafe {
        assert_ne!(GetCapture(), app.input_window.0);
        let mut render = RECT::default();
        GetWindowRect(app.render_window.0, &mut render)?;
        assert_eq!(render, primary.rect);
        let mut input = RECT::default();
        GetWindowRect(app.input_window.0, &mut input)?;
        assert_ne!(input, primary.work);
        assert!(input.left >= primary.work.left && input.top >= primary.work.top);
        assert!(input.right <= primary.work.right && input.bottom <= primary.work.bottom);
    }
    let _region = OwnedRegion::from_window(app.input_window.0);
    CURSOR.set(None);
    Ok(())
}

#[test]
fn hidden_monitor_move_and_unplug_keep_both_hwnds_asleep() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(false)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert_eq!(visible_windows(&app), (true, true));
    app.stage.handle(Input::Hidden(true), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    let presents = app.renderer.as_ref().unwrap().presents;
    let frames = app.stats.frame;
    assert!(presents > 0);
    let assert_hidden = |app: &App| {
        assert!(!app.windows_visible);
        assert_eq!(visible_windows(app), (false, false));
        assert!(app.stage.frame().blobs.is_empty());
        assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
        assert_eq!(app.stats.frame, frames);
    };
    assert_hidden(&app);

    let primary = app.display;
    let (tx, _rx) = mailbox::channel(&app.monitor_point)?;
    let check_monitor = |work: RECT| {
        let (x, y) = tx.monitor_point();
        assert!((work.left..work.right).contains(&x));
        assert!((work.top..work.bottom).contains(&y));
    };
    check_monitor(primary.work);
    let mut secondary = primary;
    let width = primary.rect.right - primary.rect.left;
    for rect in [&mut secondary.rect, &mut secondary.work] {
        rect.left -= width;
        rect.right -= width;
    }
    // Use an unattached monitor identity with real HWNDs, including on single-screen hosts.
    let unplugged = HMONITOR(std::ptr::without_provenance_mut(1));
    assert!(!monitor_attached(unplugged));
    app.apply_display(unplugged, secondary, now)?;
    assert_eq!(app.target, unplugged);
    check_monitor(secondary.work);
    assert_hidden(&app);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert_hidden(&app);

    app.environment(
        &MSG {
            wParam: WPARAM(WM_DISPLAYCHANGE as usize),
            ..Default::default()
        },
        now,
    )?;
    assert_eq!(app.target, primary_monitor());
    assert!(app.display == primary);
    check_monitor(primary.work);
    assert_hidden(&app);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert_hidden(&app);
    Ok(())
}

#[test]
fn visible_monitor_move_retires_old_composition_before_presenting_the_new_frame()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert!(app.windows_visible);
    let display = app.display;
    let has_ink = |app: &App| -> Result<bool, Error> {
        let pixels = app.renderer.as_ref().unwrap().capture(display.extent())?;
        Ok(pixels
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0))
    };
    assert!(has_ink(&app)?);
    let presents = app.renderer.as_ref().unwrap().presents;
    app.target = HMONITOR(std::ptr::without_provenance_mut(1));
    assert_ne!(app.target, primary_monitor());
    app.apply_display(primary_monitor(), display, now)?;
    assert!(!has_ink(&app)?);
    assert_eq!(app.renderer.as_ref().unwrap().presents, presents);
    app.advance(0., now)?;
    app.draw(false, now)?;
    assert!(has_ink(&app)?);
    assert_eq!(app.renderer.as_ref().unwrap().presents, presents + 1);
    Ok(())
}

#[test]
fn close_button_worker_starts_only_on_an_enabled_unpinned_top_edge() -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    app.foreground = Some(foreground::Watcher::start()?);
    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    app.sample_foreground(Duration::ZERO, None);
    assert!(app.close_buttons.is_none());

    app.stage.set_top_bars(vec![app.display.viewport().monitor]);
    tx.send(Input::AvoidCloseButtons(true))?;
    assert!(app.messages(&rx, start, &mut |_| {})?);
    assert!(app.close_buttons.is_none());

    app.stage.set_top_bars(Vec::new());
    app.sample_foreground(start.elapsed(), None);
    assert!(app.close_buttons.is_some());
    Ok(())
}

#[test]
fn top_bar_extends_input_region_to_monitor_top_and_leaves_bar_sides_passthrough()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let mut now = Duration::ZERO;
    let rect = RECT {
        left: 0,
        top: 0,
        right: 1200,
        bottom: 900,
    };
    let bar = RECT { bottom: 36, ..rect };
    let primary = Display {
        rect,
        work: RECT { top: 36, ..rect },
        scale: 1.5,
        hz: 60,
    };
    let desktop = Desktop::new(vec![(1, primary)]);
    let top_bars = desktop.top_bars([bar]);
    assert_eq!(desktop.input, rect);
    app.apply_layout(app.target, primary, Some(desktop), now)?;
    app.stage.set_top_bars(top_bars);
    app.stage.handle(Input::AvoidCloseButtons(true), now);
    app.stage.handle(
        Input::CloseButtons(vec![island_core::view::Rect::new(400., 24., 46., 32.)]),
        now,
    );
    app.stage.handle(activity("timer", 2), now);
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;

    // Compact (168 x 34 DIP at 150% = 252 x 51 px) sits flush at y = 0..51 px.
    // Verify both the capsule centerline (y = 25 px -> 252 px) and a scanline inside
    // the 0..36 px top bar (y = 18 px -> 250 px along the rounded endcap).
    check_widths(
        &app,
        &[
            (POINT { x: 600, y: 25 }, 252),
            (POINT { x: 600, y: 18 }, 250),
        ],
    )?;

    // Dragging a Detached Blob against the top edge must never leak HRGN pixels into 0..36 px.
    app.stage.handle(activity("detached", 1), now);
    settle(&mut app.stage, &mut now);
    let grab = primary.screen(
        app.stage
            .segments(&BlobId::Anchor(island_core::scene::Anchor::Dock))
            .last()
            .unwrap()
            .rect
            .midpoint(),
    );
    let near_top = POINT { x: 200, y: 10 };
    app.pointer_message(&mouse_screen(&app, WM_LBUTTONDOWN, grab), now)?;
    app.pointer_message(&mouse_screen(&app, WM_MOUSEMOVE, near_top), now)?;
    app.pointer_message(&mouse_screen(&app, WM_LBUTTONUP, near_top), now)?;
    settle(&mut app.stage, &mut now);
    app.draw(false, now)?;
    assert_eq!(app.stage.frame().blobs.len(), 2);

    let region = OwnedRegion::from_window(app.input_window.0);
    let input = Display {
        work: app.window_bounds().1,
        ..primary
    };
    assert!(!region.contains(POINT { x: 200, y: 35 }, input));
    assert!(!region.contains(POINT { x: 100, y: 18 }, input));
    assert!(!region.contains(POINT { x: 1100, y: 18 }, input));
    Ok(())
}

#[test]
fn attached_monitors_report_primary_first_and_notify_subscribers_on_topology_messages()
-> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(true)?;
    let monitors = crate::attached_monitors();
    assert!(!monitors.is_empty());
    assert!(monitors[0].primary);
    assert!(monitors.iter().skip(1).all(|m| !m.primary));
    assert_eq!(
        Desktop::monitor_for_id(monitors[0].id),
        Some(primary_monitor())
    );

    let (tx, rx) = mailbox::channel(&app.monitor_point)?;
    let start = Instant::now();
    let initial = tx.display_generation();
    let observed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = observed.clone();
    let reader = tx.clone();
    let sub = tx.subscribe_displays(move || {
        seen.store(
            reader.display_generation(),
            std::sync::atomic::Ordering::SeqCst,
        );
    });
    // SAFETY: 向本夹具持有的渲染窗口投递非拓扑 ENVIRONMENT 通知（移动与常规系统设置广播）。
    for unrelated in [WM_MOVE, WM_SETTINGCHANGE] {
        unsafe {
            PostMessageW(
                Some(app.render_window.0),
                ENVIRONMENT,
                WPARAM(unrelated as usize),
                LPARAM(0),
            )?;
        }
    }
    assert!(app.messages(&rx, start, &mut |_| {})?);
    assert_eq!(tx.display_generation(), initial);
    assert_eq!(observed.load(std::sync::atomic::Ordering::SeqCst), 0);

    // SAFETY: 模拟 WM_DISPLAYCHANGE 触发的 ENVIRONMENT 通知。
    unsafe {
        PostMessageW(
            Some(app.render_window.0),
            ENVIRONMENT,
            WPARAM(WM_DISPLAYCHANGE as usize),
            LPARAM(0),
        )?;
    }
    assert!(app.messages(&rx, start, &mut |_| {})?);
    assert_eq!(tx.display_generation(), initial + 1);
    assert_eq!(
        observed.load(std::sync::atomic::Ordering::SeqCst),
        initial + 1
    );
    drop(sub);
    Ok(())
}
