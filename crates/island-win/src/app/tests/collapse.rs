mod editor;
mod transient;

use super::*;
use crate::DesktopProbe;
use island_core::view::Rect;
use std::{panic::resume_unwind, sync::mpsc, thread};
use windows::{
    Win32::{
        System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
        UI::Accessibility::NotifyWinEvent,
    },
    core::{HSTRING, Owned, PCWSTR},
};

const COLLAPSE_DELAY: Duration = Duration::from_millis(450);
const SCRIPTED_MOUSE: usize = 1 << 24;
const OBSERVE: u32 = WM_APP + 61;

thread_local! {
    static OBSERVATION_READY: Cell<bool> = const { Cell::new(false) };
    static REMOVED_MESSAGES: Cell<u64> = const { Cell::new(0) };
    static LAST_MESSAGE: Cell<u32> = const { Cell::new(0) };
}

// A private desktop has real HWNDs and regions but no hardware cursor. Deliver only the
// specified window messages. USER32 can post leaves for its own, unrelated cursor position.
unsafe extern "system" fn private_mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && w.0 == PM_REMOVE.0 as usize {
        // SAFETY: WH_GETMESSAGE supplies a writable MSG until this callback returns.
        let msg = unsafe { &mut *(l.0 as *mut MSG) };
        REMOVED_MESSAGES.set(REMOVED_MESSAGES.get() + 1);
        if msg.message != OBSERVE {
            LAST_MESSAGE.set(msg.message);
        }
        match msg.message {
            OBSERVE if msg.hwnd.is_invalid() => OBSERVATION_READY.set(true),
            WM_INPUT => {
                // SAFETY: Forward USER32's raw packet for cleanup before filtering it out.
                unsafe { DefWindowProcW(msg.hwnd, WM_INPUT, msg.wParam, msg.lParam) };
                msg.message = WM_NULL;
            }
            WM_MOUSEMOVE | WM_MOUSELEAVE if msg.wParam.0 == SCRIPTED_MOUSE => {
                msg.wParam = WPARAM(0)
            }
            hook::MOVE
            | hook::DOWN
            | hook::POINTER_INTERACTION
            | hook::WINDOW_INTERACTION
            | WM_MOUSEMOVE
            | WM_MOUSELEAVE => msg.message = WM_NULL,
            _ => {}
        }
    }
    // SAFETY: Forward the original arguments to the remainder of this thread's hook chain.
    unsafe { CallNextHookEx(None, code, w, l) }
}

type Observation = Box<dyn FnMut(&Sample<'_>) -> bool + Send>;

struct Probe {
    requests: mpsc::Receiver<Observation>,
    pending: Option<Observation>,
}

impl DesktopProbe for Probe {
    fn observe(&mut self, sample: Sample<'_>) -> Result<bool, Error> {
        // Begin each observation only after its wake was removed. An already
        // running frame can otherwise consume the request before its message.
        if self.pending.is_none() && OBSERVATION_READY.replace(false) {
            self.pending = self.requests.try_recv().ok();
        }
        if self
            .pending
            .as_mut()
            .is_some_and(|observe| observe(&sample))
        {
            self.pending = None;
        }
        Ok(false)
    }

    fn deadline(&self) -> Option<Duration> {
        None
    }
}

struct Desktop {
    ui: u32,
    input: InputSender,
    requests: mpsc::Sender<Observation>,
}

impl Desktop {
    // Wake once to register the observation. Only the production loop can make a pending
    // condition true from then on. In particular the test never ticks a collapse timer.
    #[track_caller]
    fn until<R: Send + 'static>(
        &self,
        mut observe: impl FnMut(&Sample<'_>) -> Option<R> + Send + 'static,
    ) -> R {
        let (reply, answer) = mpsc::channel();
        self.requests
            .send(Box::new(move |sample| {
                let Some(result) = observe(sample) else {
                    return false;
                };
                let _ = reply.send(result);
                true
            }))
            .unwrap();
        // SAFETY: The UI's queue exists until the production loop exits.
        unsafe { PostThreadMessageW(self.ui, OBSERVE, WPARAM(0), LPARAM(0)) }.unwrap();
        answer
            .recv_timeout(Duration::from_secs(10))
            .expect("production loop did not reach the requested state")
    }

    fn read<R: Send + 'static>(
        &self,
        mut read: impl FnMut(&Sample<'_>) -> R + Send + 'static,
    ) -> R {
        self.until(move |s| Some(read(s)))
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: WM_QUIT only stops the fixture's UI thread and lets run_app clean up normally.
        unsafe {
            let _ = PostThreadMessageW(self.ui, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn on_desktop(inputs: Vec<Input>, test: impl FnOnce(&Desktop)) -> Result<(), Error> {
    desktop_fixture(inputs, |_, _| Ok(()), test)
}

fn desktop_fixture<G>(
    inputs: Vec<Input>,
    prepare: impl FnOnce(&mut App, &str) -> Result<G, Error> + Send,
    test: impl FnOnce(&Desktop),
) -> Result<(), Error> {
    // SAFETY: The new desktop is never displayed. Restore the caller before starting the UI
    // thread, and keep the desktop handle alive until that thread and all its windows exit.
    let (desktop, name) = unsafe {
        let id = GetCurrentThreadId();
        let original = GetThreadDesktop(id)?;
        let name = HSTRING::from(format!("Island-collapse-{}-{id}", std::process::id()));
        let desktop = Owned::new(CreateDesktopW(
            &name,
            PCWSTR::null(),
            None,
            Default::default(),
            GENERIC_ALL.0,
            None,
        )?);
        SetThreadDesktop(original)?;
        (desktop, name)
    };
    let handle = desktop.0 as usize;
    let (requests, receiver) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    thread::scope(|scope| {
        let ui = scope.spawn(move || {
            // SAFETY: This fresh thread has no windows. The outer scope owns this desktop.
            unsafe { SetThreadDesktop(HDESK(handle as *mut _))? };
            let _apartment = init_desktop()?;
            // SAFETY: GetCurrentThreadId queries the calling UI thread.
            let id = unsafe { GetCurrentThreadId() };
            // SAFETY: No injection is involved. Only this UI thread's retrieved messages are filtered.
            let _mouse = unsafe {
                Owned::new(SetWindowsHookExW(
                    WH_GETMESSAGE,
                    Some(private_mouse),
                    None,
                    id,
                )?)
            };
            CURSOR.set(Some(None));
            let mut app = App::new(false)?;
            let _fixture = prepare(&mut app, &name.to_string_lossy())?;
            let mut probe = Probe {
                requests: receiver,
                pending: None,
            };
            run_app(
                app,
                Options {
                    stats: false,
                    probe: Some(&mut probe),
                    ..Options::default()
                },
                move |out| {
                    for input in inputs {
                        out.send(input)?;
                    }
                    ready.send((id, out)).expect("fixture controller is alive");
                    Ok(|_| {})
                },
            )
        });
        if let Ok((ui, input)) = started.recv() {
            test(&Desktop {
                ui,
                input,
                requests,
            });
        }
        ui.join().unwrap_or_else(|panic| resume_unwind(panic))
    })
}

#[test]
fn untracked_dock_releases_on_demand_after_leave_even_if_the_pixel_still_hits() -> Result<(), Error>
{
    desktop_fixture(
        vec![],
        |app, _| {
            let mut now = Duration::ZERO;
            let mut policy = PluginPolicy::default();
            policy.channels.insert(
                "default".into(),
                ChannelPolicy::Activity {
                    resident: Residency::OnDemand,
                },
            );
            app.stage
                .handle(Input::Configure("region".into(), policy), now);
            app.stage.handle(activity("first", 1), now);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let p = app.stage.frame().blobs[0].contour.center;
            let screen = app.display.screen(p);
            CURSOR.set(Some(Some(screen)));
            for kind in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                app.pointer_message(&mouse(app, kind, p), now)?;
            }
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            assert!(app.tracking_leave && app.input_at(screen) && app.hook.is_none());
            assert_eq!(app.stage.arbiter().decision().dock.len(), 1);
            app.pointer_message(&mouse(app, WM_MOUSELEAVE, p), now)?;
            // 指针随后直接移到外窗，期间即使区域变化也不能恢复无人跟踪的悬停。
            app.sync_cursor(now)?;
            assert!(!app.tracking_leave);
            assert_eq!(app.input_deadline(), Some(now + Duration::from_secs(3)));

            // 没有先行 MOVE 的半格滚轮也会让 Stage 重新悬停，必须能再次收到离开。
            let wheel = MSG {
                hwnd: app.input_window.0,
                message: WM_MOUSEWHEEL,
                wParam: WPARAM(60 << 16),
                lParam: LPARAM(((screen.y as u16 as isize) << 16) | screen.x as u16 as isize),
                ..Default::default()
            };
            app.pointer_message(&wheel, now)?;
            assert!(app.tracking_leave);
            CURSOR.set(Some(None));
            app.pointer_message(&mouse(app, WM_MOUSELEAVE, p), now)?;
            now += Duration::from_secs(3);
            app.advance(0., now)?;
            assert!(app.stage.arbiter().decision().dock.is_empty());
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn banner_resumes_on_mouse_leave_without_an_outside_hook() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let id = win_events::push_alert(app, "notice", DEFAULT_ALERT_CHANNEL, Duration::ZERO);
            let deadline = app.stage.arbiter().next_deadline().unwrap();
            let enter = Duration::from_secs(1);
            app.advance(enter.as_secs_f32(), enter)?;
            app.draw(false, enter)?;
            let p = app.stage.frame().blobs.last().unwrap().contour.center;
            CURSOR.set(Some(Some(app.display.screen(p))));
            app.pointer_message(&mouse(app, WM_MOUSEMOVE, p), enter)?;
            assert!(app.tracking_leave && app.hook.is_none());
            assert_eq!(app.stage.arbiter().next_deadline(), None);

            let pause = Duration::from_secs(4);
            CURSOR.set(Some(None));
            app.pointer_message(&mouse(app, WM_MOUSELEAVE, p), enter + pause)?;
            assert!(!app.tracking_leave && app.hook.is_none());
            win_events::assert_alert_stays(app, &Owner::Alert(id), deadline + pause);
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn only_free_window_motion_can_switch_the_activity_being_read() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let mut now = Duration::ZERO;
            let dock = BlobId::Anchor(Anchor::Dock);
            for input in [
                activity("first", 2),
                activity("second", 1),
                Input::ExpandOnHover(true),
            ] {
                app.stage.handle(input, now);
            }
            settle(&mut app.stage, &mut now);
            let first = app.stage.segments(&dock).next().unwrap().rect.midpoint();
            app.stage.handle(Input::Down(first, Gesture::Left), now);
            app.stage.handle(Input::Up(first), now);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let second = app.stage.segments(&dock).last().unwrap().rect.midpoint();
            let screen = app.display.screen(second);
            CURSOR.set(Some(Some(screen)));
            assert!(app.input_at(screen));
            let mut moved = mouse(app, WM_MOUSEMOVE, second);
            moved.wParam = WPARAM(MK_MBUTTON.0 as usize);
            app.pointer_message(&moved, now)?;
            // 先由阅读保护重采样，随后收到没有按键标记的全局移动。
            app.sync_cursor(now)?;
            now += Duration::from_millis(200);
            app.stage.expire(now);
            let owner = |name| Owner::Activity(ActivityId::new("region", name));
            assert_eq!(app.stage.reading_owner(), Some(&owner("first")));
            let next = POINT {
                x: screen.x + 1,
                ..screen
            };
            CURSOR.set(Some(Some(next)));
            app.pointer_motion(next, now, false)?;
            now += Duration::from_millis(200);
            app.stage.expire(now);
            assert_eq!(app.stage.reading_owner(), Some(&owner("first")));
            // 同坐标的真实自由移动不能被先到的钩子消息吞掉。
            app.pointer_message(&mouse_screen(app, WM_MOUSEMOVE, next), now)?;
            now += Duration::from_millis(150);
            app.stage.expire(now);
            assert_eq!(app.stage.reading_owner(), Some(&owner("second")));
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn reduced_side_readout_remains_reachable_across_the_transparent_gap() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let mut now = Duration::ZERO;
            for input in [
                Input::ReducedMotion(true),
                Input::DockPosition(island_core::DockPosition::LeftCenter),
                activity("first", 2),
                activity("second", 1),
            ] {
                app.stage.handle(input, now);
            }
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let dock = BlobId::Anchor(Anchor::Dock);
            let p = app.stage.segments(&dock).next().unwrap().rect.midpoint();
            CURSOR.set(Some(Some(app.display.screen(p))));
            app.pointer_message(&mouse(app, WM_MOUSEMOVE, p), now)?;
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            app.sync_hook(now)?;
            assert!(app.stage.arbiter().decision().expanded.is_none());
            // 无液桥时，离开输入窗的那几像素只能由阅读保护跟踪。
            let gap = Point::new(p.x + 20., p.y);
            assert!(!app.hits_island(gap));
            CURSOR.set(Some(Some(app.display.screen(gap))));
            app.pointer_message(&mouse(app, WM_MOUSELEAVE, gap), now)?;
            app.sync_hook(now)?;
            assert!(app.hook.as_ref().unwrap().reading_cursor());
            let q = Point::new(p.x + 50., p.y);
            CURSOR.set(Some(Some(app.display.screen(q))));
            for kind in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
                app.pointer_message(&mouse(app, kind, q), now)?;
            }
            assert!(matches!(
                app.stage.arbiter().decision().expanded,
                Some(Owner::Activity(_))
            ));
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn leave_does_not_rearm_itself_when_a_stationary_pointer_is_over_the_input_region()
-> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let mut now = Duration::ZERO;
            app.stage.handle(activity("first", 1), now);
            settle(&mut app.stage, &mut now);
            let p = app.stage.frame().blobs[0].contour.center;
            app.stage.handle(Input::Down(p, Gesture::Left), now);
            app.stage.handle(Input::Up(p), now);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let p = app.stage.frame().blobs.last().unwrap().contour.center;
            let screen = app.display.screen(p);
            CURSOR.set(Some(Some(screen)));
            assert!(app.input_at(screen) && app.hits_island(p));
            let moved = mouse(app, WM_MOUSEMOVE, p);
            app.pointer_message(&moved, now)?;
            assert!(app.tracking_leave);

            // 外窗捕获或区域扫过静止指针时，WindowFromPoint 能命中，但 USER32 立即报告离开。
            let leave = mouse(app, WM_MOUSELEAVE, p);
            app.pointer_message(&leave, now)?;
            app.sync_hook(now)?;
            assert!(!app.tracking_leave);
            assert!(app.hook.as_ref().unwrap().reading_cursor());
            assert!(app.stage.collapse_deadline().is_none());
            app.pointer_message(&moved, now)?;
            assert!(app.tracking_leave && !app.hook.as_ref().unwrap().reading_cursor());
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn refused_navigation_and_external_window_events_preserve_the_menu_owner() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, name| {
            let external = super::win_events::Source::on_desktop(app.input_window.0, Some(name))?;
            keyboard::tests::FOREGROUND.set(Some(external.window));
            let mut now = Duration::ZERO;
            app.stage.handle(activity("first", 1), now);
            settle(&mut app.stage, &mut now);
            let anchor = app.stage.frame().blobs[0].contour.center;
            app.stage.handle(Input::Down(anchor, Gesture::Left), now);
            app.stage.handle(Input::Up(anchor), now);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let expanded = BlobId::Expanded(Anchor::Dock);
            let panel = app
                .stage
                .frame()
                .blobs
                .iter()
                .find(|b| b.id == expanded)
                .unwrap()
                .contour
                .center;
            let owner = app.stage.arbiter().decision().expanded.clone().unwrap();
            for (kind, switch_window) in [
                (hook::WINDOW_INTERACTION, true),
                (hook::POINTER_INTERACTION, false),
            ] {
                app.stage.handle(Input::Down(panel, Gesture::Right), now);
                app.stage.handle(Input::Up(panel), now);
                app.sync_hook(now)?;
                assert!(app.stage.menu_open() && app.stage.can_navigate());
                keyboard::tests::DENY_FOREGROUND.set(true);
                app.begin_navigation(now)?;
                keyboard::tests::DENY_FOREGROUND.set(false);
                assert!(app.stage.menu_open() && !app.stage.navigating());
                assert_eq!(
                    app.stage.arbiter().decision().expanded.as_ref(),
                    Some(&owner)
                );
                assert_eq!(keyboard::foreground_window(), external.window);
                // SAFETY: Query the style of this fixture's real, nonactivating input HWND.
                assert_ne!(
                    unsafe { GetWindowLongPtrW(app.input_window.0, GWL_EXSTYLE) } as u32
                        & WS_EX_NOACTIVATE.0,
                    0
                );
                let event = MSG {
                    message: kind,
                    wParam: WPARAM(app.hook.as_ref().unwrap().activation()),
                    ..Default::default()
                };
                if switch_window {
                    app.pointer_message(&event, now)?;
                    assert!(
                        app.stage.menu_open(),
                        "an unrelated WinEvent must preserve the menu"
                    );
                    keyboard::tests::FOREGROUND.set(Some(external.sibling));
                }
                app.pointer_message(&event, now)?;
                assert!(!app.stage.menu_open());
                // A second queued WinEvent from the retired menu must not collapse the panel.
                app.pointer_message(&event, now)?;
                assert_eq!(
                    app.stage.arbiter().decision().expanded.as_ref(),
                    Some(&owner)
                );
                keyboard::tests::FOREGROUND.set(Some(external.window));
            }
            Ok(external)
        },
        |_| {},
    )
}

fn fail_next_hook() -> impl FnOnce() {
    // 在鼠标钩子已安装后失败，等工作线程清理完毕再让消息泵消费错误。
    let (tx, worker) = mpsc::channel();
    hook::tests::BEFORE_INSTALL.set(Some(Box::new(move || {
        hook::tests::FAIL_INSTALL.set(true);
        tx.send(hook::tests::current_worker()).unwrap();
    })));
    move || hook::tests::assert_exited(worker.recv_timeout(Duration::from_secs(5)).unwrap())
}

#[test]
fn retired_menu_hook_releases_keys_on_last_up_shutdown_or_quit() -> Result<(), Error> {
    desktop_fixture(vec![], |_, _| hook::tests::check_key_drain(), |_| {})
}

#[test]
fn failed_hook_install_cancels_the_interaction_and_keeps_the_pump_alive() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, name| {
            let external = super::win_events::Source::on_desktop(app.input_window.0, Some(name))?;
            keyboard::tests::FOREGROUND.set(Some(external.window));
            let mut now = Duration::ZERO;
            app.stage.handle(activity("first", 1), now);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let anchor = app.stage.frame().blobs[0].contour.center;
            let (_tx, rx) = mailbox::channel(&app.monitor_point)?;
            let start = Instant::now() - now;
            enum Interaction {
                Menu,
                Navigation,
                Expansion,
            }
            use Interaction::*;
            for mode in [Menu, Navigation, Expansion] {
                let wait_for_failure = fail_next_hook();
                match mode {
                    Menu => {
                        app.pointer_message(&mouse(app, WM_RBUTTONDOWN, anchor), now)?;
                        app.pointer_message(&mouse(app, WM_RBUTTONUP, anchor), now)?;
                        let row = app.stage.menu().unwrap().bounds.midpoint();
                        app.pointer_message(&mouse(app, WM_LBUTTONDOWN, row), now)?;
                        assert!(app.captured.is_some() && app.region.has_menu());
                    }
                    Navigation => {
                        app.begin_navigation(now)?;
                        assert_eq!(keyboard::foreground_window(), app.input_window.0);
                    }
                    Expansion => {
                        app.pointer_message(&mouse(app, WM_LBUTTONDOWN, anchor), now)?;
                        app.pointer_message(&mouse(app, WM_LBUTTONUP, anchor), now)?;
                    }
                }
                wait_for_failure();
                assert!(app.messages(&rx, start, &mut |_| {})?);
                assert!(app.hook.is_none() && app.captured.is_none());
                assert!(!app.stage.menu_open() && !app.region.has_menu());
                assert!(!app.stage.navigating() && app.keyboard_focus.is_none());
                assert_eq!(keyboard::foreground_window(), external.window);
                // SAFETY: 本线程不再持有指针捕获。
                assert_ne!(unsafe { GetCapture() }, app.input_window.0);
            }
            assert!(app.user_expanded());
            app.advance(0., now)?;
            assert!(app.hook.is_none());
            app.stage.handle(Input::OutsideDown, now);
            app.sync_hook(now)?;
            app.begin_navigation(now)?;
            assert!(app.hook.is_some() && app.stage.navigating());
            app.stage.handle(Input::EndNavigation, now);
            app.sync_hook(now)?;
            Ok(external)
        },
        |_| {},
    )
}

#[test]
fn failed_hook_install_during_navigation_keeps_prominent_until_timeout() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, name| {
            let external = win_events::Source::on_desktop(app.input_window.0, Some(name))?;
            keyboard::tests::FOREGROUND.set(Some(external.window));
            let (_tx, rx) = mailbox::channel(&app.monitor_point)?;
            let start = Instant::now();
            let mut policy = PluginPolicy::default();
            policy.channels.insert(
                "urgent".into(),
                ChannelPolicy::Alert {
                    level: InterruptionLevel::Prominent,
                    enabled: true,
                },
            );
            app.stage
                .handle(Input::Configure("region".into(), policy), start.elapsed());
            let id = win_events::push_alert(app, "alarm", "urgent", start.elapsed());
            let owner = Owner::Alert(id.clone());
            let deadline = app.stage.arbiter().next_deadline().unwrap();
            app.sync_hook(start.elapsed())?;
            assert!(app.hook.is_none());
            let wait_for_failure = fail_next_hook();
            app.begin_navigation(start.elapsed())?;
            assert!(app.stage.navigating());
            wait_for_failure();
            assert!(app.messages(&rx, start, &mut |_| {})?);
            win_events::assert_alert_stays(app, &owner, deadline);
            assert!(!app.stage.navigating() && app.keyboard_focus.is_none());
            assert_eq!(keyboard::foreground_window(), external.window);
            assert!(app.hook.is_none());
            app.stage.expire(deadline);
            assert_eq!(win_events::ended(app), [(id, AlertEndReason::Timeout)]);
            Ok(external)
        },
        |_| {},
    )
}

#[test]
fn shortcuts_open_on_demand_without_activating_keyboard_navigation() -> Result<(), Error> {
    use island_core::{
        HotkeyConfig,
        hotkey::{CommandTarget, PAUSE},
    };
    desktop_fixture(
        vec![],
        |app, name| {
            let input = app.input_window.0;
            let external = win_events::Source::on_desktop(input, Some(name))?;
            keyboard::tests::FOREGROUND.set(Some(external.window));
            let (tx, rx) = mailbox::channel(&app.monitor_point)?;
            app.hotkeys = Some(Hotkeys::default());
            let config = HotkeyConfig {
                enabled: true,
                binding: "Ctrl+Alt+Shift+F22".parse().unwrap(),
            };
            app.configure_hotkeys(Bindings::from([(PAUSE.into(), config)]), &rx);
            assert_eq!(
                tx.hotkey_status()[PAUSE],
                HotkeyStatus::Registered(config.binding)
            );
            let mut now = Duration::ZERO;
            app.stage.handle(Input::AutoHideDock(true), now);
            let mut policy = PluginPolicy::default();
            policy.channels.insert(
                "default".into(),
                ChannelPolicy::Activity {
                    resident: Residency::OnDemand,
                },
            );
            app.stage
                .handle(Input::Configure("region".into(), policy), now);
            now += Duration::from_secs(5);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            assert_eq!(app.stage.frame().blobs[0].contour.blob.height, 8.);
            let start = Instant::now() - now;
            let send = |app: &mut App, message, w, l| -> Result<(), Error> {
                // SAFETY: 仅向私有桌面的自有输入窗投递按键标量，走正常消息泵。
                unsafe { PostMessageW(Some(input), message, WPARAM(w), LPARAM(l))? };
                assert!(app.messages(&rx, start, &mut |_| {})?);
                Ok(())
            };
            let data = ((config.binding.vk() << 16) | config.binding.modifiers()) as isize;
            for (name, priority) in [("first", 4), ("second", 3), ("third", 2), ("fourth", 1)] {
                app.stage.handle(activity(name, priority), start.elapsed());
            }
            keyboard::tests::DENY_FOREGROUND.set(true);
            app.begin_navigation(start.elapsed())?;
            keyboard::tests::DENY_FOREGROUND.set(false);
            assert!(app.stage.arbiter().decision().dock.is_empty());
            assert!(app.keyboard_focus.is_none());
            app.draw(false, start.elapsed())?;
            assert_eq!(app.stage.frame().blobs[0].contour.blob.height, 8.);
            app.begin_navigation(start.elapsed())?;
            assert!(app.windows_visible && app.stage.navigating() && app.keyboard_focus.is_some());
            assert!(app.stage.focus_ring().is_some());
            let first = Owner::Activity(ActivityId::new("region", "first"));
            assert_eq!(
                app.stage.arbiter().decision().dock,
                std::slice::from_ref(&first)
            );
            // SAFETY: 只读本测试 UI 线程的实际键盘焦点。
            assert_eq!(unsafe { GetFocus() }, input);
            send(app, WM_KEYDOWN, VK_RETURN.0 as usize, 0)?;
            assert_eq!(app.stage.arbiter().decision().expanded, Some(first));
            let before = app.stats.frame;
            send(app, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0)?;
            assert_eq!(app.stats.frame, before);
            assert!(!app.stage.navigating() && app.keyboard_focus.is_none());
            assert_eq!(keyboard::foreground_window(), external.window);
            // SAFETY: 验证本线程已归还焦点并恢复非激活输入窗样式。
            unsafe {
                assert_ne!(GetFocus(), input);
                assert_ne!(
                    GetWindowLongPtrW(input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                    0
                );
            }
            assert!(app.stage.arbiter().decision().expanded.is_none());
            let due = app.stage.arbiter().next_deadline().unwrap();
            app.stage.expire(due);
            assert!(app.stage.arbiter().decision().dock.is_empty());
            // 此处快进到再次收起，没有尚待分发的鼠标消息。
            now = due + Duration::from_secs(5);
            app.stage.set_input_through(now);
            settle(&mut app.stage, &mut now);

            // 获得焦点后，三点与各行都应走正常键盘导航，不能仍只接收 Esc。
            app.begin_navigation(start.elapsed())?;
            send(app, WM_KEYDOWN, VK_TAB.0 as usize, 0)?;
            assert_eq!(
                app.stage
                    .focused_button()
                    .unwrap()
                    .accessible_name
                    .as_deref(),
                Some("更多活动")
            );
            send(app, WM_KEYDOWN, VK_RETURN.0 as usize, 0)?;
            assert!(app.stage.more_open() && app.stage.navigating());
            settle(&mut app.stage, &mut now);
            send(app, WM_KEYDOWN, VK_DOWN.0 as usize, 0)?;
            assert_eq!(
                app.stage.focus_ring().unwrap().outline_of,
                Some(BlobId::Anchor(Anchor::More(1)))
            );
            assert_eq!(
                app.stage
                    .focused_button()
                    .unwrap()
                    .accessible_name
                    .as_deref(),
                Some("第 2 项，region")
            );
            send(app, WM_KEYDOWN, VK_TAB.0 as usize, 0)?;
            send(app, WM_KEYDOWN, VK_RETURN.0 as usize, 0)?;
            assert_eq!(
                app.stage.arbiter().decision().expanded,
                Some(Owner::Activity(ActivityId::new("region", "fourth")))
            );
            send(app, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0)?;
            assert!(!app.stage.navigating() && !app.stage.more_open());
            assert!(app.stage.focused_button().is_none() && app.keyboard_focus.is_none());
            assert_eq!(keyboard::foreground_window(), external.window);

            // 原注册从宿主转给插件，不用释放再抢占组合键。
            let action: Arc<str> = "region.play@test".into();
            tx.send(Input::Commands(
                "region".into(),
                5,
                Arc::new([(action.clone(), CommandTarget::Action("play".into()))].into()),
            ))?;
            tx.send(Input::Hotkeys(Bindings::from([(action, config)])))?;
            let action = |app: &mut App| -> Result<u64, Error> {
                send(app, WM_HOTKEY, 1, data)?;
                assert!(app.keyboard_focus.is_none());
                assert_eq!(keyboard::foreground_window(), external.window);
                Ok(app
                    .stage
                    .drain_events()
                    .find_map(|event| match event {
                        StageEvent::Command {
                            generation: 5,
                            id,
                            serial,
                            ..
                        } if &*id == "play" => Some(serial),
                        _ => None,
                    })
                    .unwrap())
            };
            let serial = action(app)?;
            let target = ActivityId::new("region", "third");
            tx.send(Input::ExpandCommand(target.clone(), 5, serial))?;
            app.messages(&rx, start, &mut |_| {})?;
            let third = Some(Owner::Activity(target));
            assert_eq!(app.stage.arbiter().decision().expanded, third);
            let assert_passive = |app: &App| {
                assert!(app.keyboard_focus.is_none() && !app.stage.navigating());
                assert!(app.stage.focus_ring().is_none());
                assert_eq!(keyboard::foreground_window(), external.window);
                // SAFETY: 核对私有桌面上的实际输入焦点和窗口样式。
                unsafe {
                    assert_ne!(GetFocus(), input);
                    assert_ne!(
                        GetWindowLongPtrW(input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                        0
                    );
                }
            };
            assert_passive(app);
            // 岛内点击不改变前台，仍须阻止先前的回调把用户正在看的内容换走。
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let serial = action(app)?;
            let card = app
                .stage
                .frame()
                .blobs
                .iter()
                .find(|b| b.id == BlobId::Expanded(Anchor::Dock))
                .unwrap()
                .contour
                .center;
            for kind in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                send(app, kind, 0, mouse(app, kind, card).lParam.0)?;
            }
            tx.send(Input::ExpandCommand(
                ActivityId::new("region", "first"),
                5,
                serial,
            ))?;
            app.messages(&rx, start, &mut |_| {})?;
            assert_eq!(app.stage.arbiter().decision().expanded, third);
            assert_passive(app);
            let activity: Arc<str> = "region.activity@test/second".into();
            tx.send(Input::Hotkeys(Bindings::from([(activity.clone(), config)])))?;
            tx.send(Input::Commands(
                "region".into(),
                6,
                Arc::new([(activity, CommandTarget::Activity("second".into()))].into()),
            ))?;
            app.messages(&rx, start, &mut |_| {})?;
            let toggle = |app: &mut App| send(app, WM_HOTKEY, 2, data);
            keyboard::tests::DENY_FOREGROUND.set(true);
            toggle(app)?;
            keyboard::tests::DENY_FOREGROUND.set(false);
            let second = Some(Owner::Activity(ActivityId::new("region", "second")));
            assert_eq!(app.stage.arbiter().decision().expanded, second);
            assert_passive(app);
            let serial = external.record(true)?;
            keyboard::tests::FOREGROUND.set(Some(input));
            toggle(app)?;
            assert_eq!(app.stage.arbiter().decision().expanded, second);
            assert!(tx.captured_hotkey().is_none());
            keyboard::tests::FOREGROUND.set(Some(external.window));
            toggle(app)?;
            assert_eq!(app.stage.arbiter().decision().expanded, second);
            let captured = Some((serial, config.binding));
            assert_eq!(tx.captured_hotkey(), captured);
            // SAFETY: 录制时向自有输入窗投递；刻意等到取消并开始下一次录制后才消费。
            unsafe { PostMessageW(Some(input), WM_HOTKEY, WPARAM(2), LPARAM(data))? };
            external.record(false)?;
            assert_ne!(external.record(true)?, serial);
            app.messages(&rx, start, &mut |_| {})?;
            assert_eq!(tx.captured_hotkey(), captured);
            // SAFETY: 再模拟子进程未析构录制器，由宿主收尾，迟到的组合键不能触发收起。
            unsafe { PostMessageW(Some(input), WM_HOTKEY, WPARAM(2), LPARAM(data))? };
            keyboard::finish_recording(input);
            app.messages(&rx, start, &mut |_| {})?;
            assert_eq!(app.stage.arbiter().decision().expanded, second);
            // 私有桌面直接投递的按键没有物理间隔，跨过 Windows 最粗的 15.625 ms 时钟刻度。
            thread::sleep(Duration::from_millis(16));
            toggle(app)?;
            assert!(app.stage.arbiter().decision().expanded.is_none());
            assert_passive(app);

            // 把插件键转回宿主。原插件在配置受理前退出，旧路由立即失效，预留仍生效。
            let keys = app.hotkeys.as_mut().unwrap();
            assert_eq!(
                keys.reserve(PAUSE, config.binding, |_, _| unreachable!()),
                HotkeyStatus::Registered(config.binding)
            );
            tx.send(Input::Commands("region".into(), 6, Arc::default()))?;
            toggle(app)?;
            assert!(
                tx.hotkey_status().is_empty() && app.stage.arbiter().decision().expanded.is_none()
            );
            assert!(Registration::new(app.render_window.0, 3, config.binding).is_err());
            tx.finish_hotkeys(Some(Bindings::from([(PAUSE.into(), config)])))?;
            toggle(app)?;
            assert!(
                app.stage
                    .drain_events()
                    .any(|e| matches!(e, StageEvent::TogglePause))
            );
            assert_passive(app);
            Ok(external)
        },
        |_| {},
    )
}

#[test]
fn retrying_a_real_hotkey_conflict_swaps_the_binding_only_after_release() -> Result<(), Error> {
    use island_core::{
        HotkeyConfig,
        hotkey::{CommandTarget, PAUSE, PREFERENCES},
    };
    use windows::Win32::System::Threading::WaitForSingleObject;
    desktop_fixture(
        vec![],
        |app, _| {
            let (tx, rx) = mailbox::channel(&app.monitor_point)?;
            app.hotkeys = Some(Hotkeys::default());
            let start = Instant::now();
            let pump = |app: &mut App| -> Result<(), Error> {
                // SAFETY: 此私有桌面的接收端在等待期间持有事件；只在测试中等待后台请求到达。
                let wake = unsafe { WaitForSingleObject(HANDLE(rx.event().as_raw_handle()), 5000) };
                assert_eq!(wake, WAIT_OBJECT_0);
                assert!(app.messages(&rx, start, &mut |_| {})?);
                Ok(())
            };
            let reserve_for = |app: &mut App, key: &str, binding| {
                let worker = tx.clone();
                let key = key.into();
                let request = thread::spawn(move || worker.reserve_hotkey(key, binding));
                pump(app)?;
                request.join().unwrap()
            };
            let reserve = |app: &mut App, binding| reserve_for(app, PAUSE, binding);
            let original = "Ctrl+Alt+Shift+F23".parse().unwrap();
            let requested = "Ctrl+Alt+Shift+F24".parse().unwrap();
            let config = |binding| {
                Bindings::from([(
                    PAUSE.into(),
                    HotkeyConfig {
                        enabled: true,
                        binding,
                    },
                )])
            };
            assert!(tx.reserve_hotkey(PAUSE.into(), original).is_err());
            let (changes, observed) = mpsc::channel();
            let status = tx.clone();
            let subscription = tx.subscribe_hotkey(move || {
                changes.send(status.hotkey_status()[PAUSE]).unwrap();
            });
            tx.send(Input::Hotkeys(config(original)))?;
            pump(app)?;
            assert_eq!(
                observed.try_recv().unwrap(),
                HotkeyStatus::Registered(original)
            );
            // 确认转让后目标先退役，预注册必须拒绝；同名静态操作仍可离线配置。
            let activity = "probe.activity@test/cpu";
            tx.send(Input::Commands(
                "probe".into(),
                1,
                Arc::new([(activity.into(), CommandTarget::Activity("cpu".into()))].into()),
            ))?;
            tx.send(Input::Commands("probe".into(), 1, Arc::default()))?;
            pump(app)?;
            assert!(reserve_for(app, activity, original).is_err());
            assert_eq!(
                reserve_for(app, "probe.activity@test", original)?,
                HotkeyStatus::Registered(original)
            );
            tx.finish_hotkeys(None)?;
            pump(app)?;
            assert_eq!(
                tx.hotkey_status()[PAUSE],
                HotkeyStatus::Registered(original)
            );
            assert!(Registration::new(app.render_window.0, 4, original).is_err());
            let occupied = Registration::new(app.render_window.0, 3, requested)?;
            assert_eq!(
                reserve_for(app, "probe.activity@test", requested)?,
                HotkeyStatus::Conflict {
                    requested,
                    active: None
                }
            );
            assert_eq!(
                observed.try_recv().unwrap(),
                HotkeyStatus::Registered(original)
            );
            let conflict = HotkeyStatus::Conflict {
                requested,
                active: Some(original),
            };
            assert_eq!(reserve(app, requested)?, conflict);
            assert_eq!(observed.try_recv().unwrap(), conflict);
            // 偏好手改为被占用的键后仍用旧键。暂停命令接管新键失败，两边旧键都不能释放。
            let other = "Ctrl+Alt+Shift+F21".parse().unwrap();
            let both = |binding| {
                let mut keys = config(original);
                keys.insert(
                    PREFERENCES.into(),
                    HotkeyConfig {
                        enabled: true,
                        binding,
                    },
                );
                keys
            };
            tx.send(Input::Hotkeys(both(other)))?;
            tx.send(Input::Hotkeys(both(requested)))?;
            pump(app)?;
            drop(subscription);
            assert_eq!(reserve(app, requested)?, conflict);
            assert_eq!(
                tx.hotkey_status()[PREFERENCES],
                HotkeyStatus::Conflict {
                    requested,
                    active: Some(other)
                }
            );
            assert!(Registration::new(app.render_window.0, 5, other).is_err());
            assert!(Registration::new(app.render_window.0, 4, original).is_err());
            drop(occupied);
            // 写入前复核失败仅撤销预注册，原有两条路由和实际注册保持不变。
            assert_eq!(
                reserve(app, requested)?,
                HotkeyStatus::Registered(requested)
            );
            assert!(Registration::new(app.render_window.0, 3, requested).is_err());
            tx.finish_hotkeys(None)?;
            pump(app)?;
            drop(Registration::new(app.render_window.0, 3, requested)?);
            assert!(Registration::new(app.render_window.0, 5, other).is_err());
            assert!(Registration::new(app.render_window.0, 4, original).is_err());
            assert_eq!(
                reserve(app, requested)?,
                HotkeyStatus::Registered(requested)
            );
            tx.finish_hotkeys(Some(config(requested)))?;
            pump(app)?;
            assert_eq!(
                tx.hotkey_status()[PAUSE],
                HotkeyStatus::Registered(requested)
            );
            assert!(!tx.hotkey_status().contains_key(PREFERENCES));
            let _released = Registration::new(app.render_window.0, 4, original)?;
            let _other_released = Registration::new(app.render_window.0, 5, other)?;
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn foreground_inversion_restores_render_and_input_without_activation() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let mut now = Duration::ZERO;
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let point = app
                .display
                .screen(app.stage.frame().blobs[0].contour.center);
            let active = || {
                // SAFETY: 私有桌面只检查本线程的活动窗口。
                unsafe { GetActiveWindow() }
            };
            let before = active();
            // 在前台筛选之后模拟 WinUI 错序：用覆盖窗保留两扇岛窗的 TOPMOST 位。
            // 直接把岛窗移到 HWND_BOTTOM 会清掉标志，无法覆盖现场故障。
            let cover = Window::new(w!("Cover"), WINDOW_EX_STYLE(0), app.display.work)?;
            cover.show()?;
            keyboard::tests::FOREGROUND.set(Some(cover.0));
            assert!(!app.input_at(point));
            for window in [&app.render_window, &app.input_window] {
                // SAFETY: 只查询测试实例持有的两个窗口。
                let style = unsafe { GetWindowLongPtrW(window.0, GWL_EXSTYLE) } as u32;
                assert_ne!(style & WS_EX_TOPMOST.0, 0);
            }
            app.restore_topmost(cover.0);
            assert!(app.input_at(point));
            assert!(cover.below(app.render_window.0));
            assert_eq!(active(), before);

            // 正常顺序下重复通知不能越过后来打开的其他置顶窗口。
            let overlay = Window::new(w!("Overlay"), WINDOW_EX_STYLE(0), app.display.work)?;
            overlay.show()?;
            app.restore_topmost(cover.0);
            // SAFETY: 采样点位于三个测试窗口的交集内。
            assert_eq!(unsafe { WindowFromPoint(point) }, overlay.0);
            keyboard::tests::FOREGROUND.set(None);
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn escape_returns_the_same_process_foreground_before_the_next_frame() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let previous = Window::new(
                w!("NodeLane Island 插件与偏好"),
                WINDOW_EX_STYLE(0),
                app.display.work,
            )?;
            previous.visible(true);
            assert!(crate::monitor::external_window(previous.0).is_none());
            keyboard::tests::FOREGROUND.set(Some(previous.0));
            let mut now = Duration::ZERO;
            app.stage.handle(activity("first", 1), now);
            settle(&mut app.stage, &mut now);
            app.begin_navigation(now)?;
            assert_eq!(keyboard::foreground_window(), app.input_window.0);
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
            assert!(!app.stage.navigating());
            assert_eq!(keyboard::foreground_window(), previous.0);
            assert_eq!(app.stats.frame, before);
            Ok(previous)
        },
        |_| {},
    )
}

#[test]
fn failed_foreground_return_releases_focus_and_rejects_unavailable_windows() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, name| {
            app.set_windows_visible(true)?;
            let input = app.input_window.0;
            let source = super::win_events::Source::on_desktop(input, Some(name))?;
            let previous = source.window;
            let enter = || {
                assert!(crate::monitor::external_window(previous).is_some());
                keyboard::tests::FOREGROUND.set(Some(previous));
                let focus = KeyboardFocus::enter(input).unwrap().unwrap();
                // SAFETY: 私有桌面只替代前台授权，活动窗口和焦点都由本线程的 USER32 队列维护。
                assert_eq!(unsafe { GetActiveWindow() }, input);
                focus
            };
            let exit = |focus| {
                drop(focus);
                assert_ne!(keyboard::foreground_window(), previous);
                // SAFETY: 私有桌面没有系统前台，检查本线程的键盘焦点和输入窗样式。
                unsafe {
                    assert_ne!(GetFocus(), input);
                    assert!(IsWindowVisible(input).as_bool());
                    assert_ne!(
                        GetWindowLongPtrW(input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                        0
                    );
                }
            };

            let focus = enter();
            keyboard::tests::DENY_FOREGROUND.set(true);
            exit(focus);
            keyboard::tests::DENY_FOREGROUND.set(false);

            for state in [SW_HIDE, SW_SHOWMINNOACTIVE] {
                let focus = enter();
                // SAFETY: 仅切换同一私有桌面中协作子进程的测试窗口。
                unsafe {
                    let _ = ShowWindow(previous, state);
                }
                exit(focus);
                // SAFETY: 恢复测试窗口，供下一种失效情形使用。
                unsafe {
                    let _ = ShowWindow(previous, SW_SHOWNOACTIVATE);
                }
            }

            let focus = enter();
            source.cloak(true)?;
            exit(focus);
            source.cloak(false)?;

            let focus = enter();
            drop(source);
            exit(focus);
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn navigation_returns_the_external_foreground_and_resumes_infinite_idle_wait() -> Result<(), Error>
{
    fn press(s: &Sample<'_>, key: VIRTUAL_KEY) {
        // SAFETY: The UI thread owns this private input HWND and queues only a scalar VK.
        unsafe { PostMessageW(Some(s.input), WM_KEYDOWN, WPARAM(key.0 as usize), LPARAM(0)) }
            .unwrap();
    }
    desktop_fixture(
        vec![activity("first", 1)],
        |app, name| {
            let fixture = super::win_events::Source::on_desktop(app.input_window.0, Some(name))?;
            keyboard::tests::FOREGROUND.set(Some(fixture.window));
            Ok(fixture)
        },
        |desktop| {
            let previous = desktop.until(|s| {
                settled(s).then(|| {
                    // SAFETY: This desktop contains just the host and the cooperative external process.
                    unsafe {
                        let external =
                            FindWindowW(w!("Island.Blob"), w!("Island external WinEvent source"))
                                .unwrap();
                        assert_eq!(keyboard::foreground_window(), external);
                        assert_ne!(
                            GetWindowLongPtrW(s.input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                            0
                        );
                        external.0 as usize
                    }
                })
            });
            let menu_start = desktop.read(|s| {
                let anchor = s.stage.frame().blobs[0].contour.center;
                s.right_press(anchor).unwrap();
                s.right_release(anchor).unwrap();
                (s.stats.frame, s.stats.dropped)
            });
            desktop.until(move |s| {
                let menu = s.stage.menu()?;
                (menu.opacity == 1.).then(|| {
                    eprintln!(
                        "menu_frames={} missed_periods={}",
                        s.stats.frame - menu_start.0,
                        s.stats.dropped - menu_start.1
                    );
                    let center = menu.bounds.midpoint();
                    assert!(in_region(s, center));
                    // SAFETY: The real mouse menu and the nonactivating input popup share this HWND.
                    unsafe {
                        assert_eq!(keyboard::foreground_window().0 as usize, previous);
                        assert_eq!(
                            SendMessageW(s.input, WM_MOUSEACTIVATE, None, None).0,
                            MA_NOACTIVATE as isize
                        );
                    }
                    press(s, VK_ESCAPE);
                })
            });
            let ring_start = desktop.until(|s| {
                (!s.stage.menu_open() && settled(s)).then_some((s.stats.frame, s.stats.dropped))
            });
            desktop.input.send(Input::BeginNavigation).unwrap();
            desktop.until(move |s| {
                (s.stage.navigating() && settled(s)).then(|| {
                    eprintln!(
                        "focus_frames={} missed_periods={}",
                        s.stats.frame - ring_start.0,
                        s.stats.dropped - ring_start.1
                    );
                    assert!(s.stage.focus_ring().is_some());
                    // SAFETY: These messages exercise keyboard routing on the private input HWND.
                    unsafe {
                        assert_eq!(keyboard::foreground_window(), s.input);
                        assert_eq!(GetFocus(), s.input);
                        assert_eq!(
                            GetWindowLongPtrW(s.input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                            0
                        );
                    }
                    press(s, VK_RETURN);
                })
            });
            desktop.until(|s| (is_open(s) && settled(s)).then_some(()));
            desktop
                .input
                .send(Input::Key(NavigationKey::ContextMenu))
                .unwrap();
            desktop.until(|s| {
                s.stage.menu().map(|menu| {
                    assert_eq!(menu.selected, Some(0));
                    press(s, VK_DOWN);
                })
            });
            desktop.until(|s| (s.stage.menu()?.selected == Some(1)).then(|| press(s, VK_ESCAPE)));
            desktop.until(move |s| {
                (!s.stage.menu_open()).then(|| {
                    assert!(!s.stage.navigating() && !is_open(s) && s.stage.focus_ring().is_none());
                    assert!(!keyboard::tests::PREFERENCES_GRANTED.get());
                    // SAFETY: Observe the foreground return in the first pump iteration after Esc.
                    unsafe {
                        assert_eq!(keyboard::foreground_window().0 as usize, previous);
                        assert_ne!(
                            GetWindowLongPtrW(s.input, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                            0
                        );
                    }
                })
            });
            idle_second(desktop, false);
            desktop.input.send(Input::BeginNavigation).unwrap();
            desktop.until(|s| s.stage.navigating().then(|| press(s, VK_APPS)));
            desktop.until(move |s| {
                (!s.stage.navigating()).then(|| {
                    assert!(!s.stage.menu_open());
                    assert!(keyboard::tests::PREFERENCES_GRANTED.replace(false));
                    assert_eq!(keyboard::foreground_window().0 as usize, previous);
                })
            });
            desktop.input.send(Input::BeginNavigation).unwrap();
            let switched_to = desktop.until(|s| {
                s.stage.navigating().then(|| {
                    // SAFETY: 模拟切到子进程的另一可见窗口，随后由 USER32 发送 WM_KILLFOCUS。
                    unsafe {
                        let sibling =
                            FindWindowW(w!("Island.Blob"), w!("Island external WinEvent sibling"))
                                .unwrap();
                        let _ = ShowWindow(sibling, SW_SHOWNA);
                        keyboard::tests::FOREGROUND.set(Some(sibling));
                        SetFocus(None).unwrap();
                        sibling.0 as usize
                    }
                })
            });
            assert_ne!(switched_to, previous);
            desktop.until(move |s| {
                (!s.stage.navigating() && settled(s)).then(|| {
                    assert!(s.stage.focus_ring().is_none());
                    assert_eq!(keyboard::foreground_window().0 as usize, switched_to);
                })
            });
            desktop.input.send(Input::BeginNavigation).unwrap();
            desktop.until(|s| {
                s.stage.navigating().then(|| {
                    // SAFETY: Post the same system-key message as Alt+F4 to the private input popup.
                    unsafe {
                        PostMessageW(
                            Some(s.input),
                            WM_SYSKEYDOWN,
                            WPARAM(VK_F4.0 as usize),
                            LPARAM(1 << 29),
                        )
                    }
                    .unwrap();
                })
            });
            desktop.until(move |s| {
                (!s.stage.navigating() && settled(s)).then(|| {
                    assert_eq!(keyboard::foreground_window().0 as usize, switched_to);
                })
            });
            desktop.input.send(Input::BeginNavigation).unwrap();
            desktop.until(|s| s.stage.navigating().then_some(()));
            desktop.input.send(Input::OutsideDown).unwrap();
            desktop.until(move |s| {
                (!s.stage.navigating() && settled(s)).then(|| {
                    assert_eq!(keyboard::foreground_window().0 as usize, switched_to);
                })
            });
        },
    )
}

fn contour(s: &Sample<'_>, id: BlobId) -> Rect {
    s.stage
        .frame()
        .blobs
        .iter()
        .find(|b| b.id == id)
        .unwrap()
        .contour
        .rect()
}

fn in_region(s: &Sample<'_>, p: Point) -> bool {
    OwnedRegion::from_window(s.input).contains(s.display.screen(p), s.display)
}

fn set_cursor(s: &Sample<'_>, p: Point) {
    CURSOR.set(Some(Some(s.display.screen(p))));
}

fn mouse_message(s: &Sample<'_>, kind: u32, p: Point) {
    set_cursor(s, p);
    let screen = s.display.screen(p);
    let mut window = RECT::default();
    // SAFETY: The private desktop owns this input window on its UI thread.
    unsafe { GetWindowRect(s.input, &mut window).unwrap() };
    let x = (screen.x - window.left) as u16;
    let y = (screen.y - window.top) as u16;
    let pos = match kind {
        WM_MOUSEMOVE => LPARAM(((u32::from(y) << 16) | u32::from(x)) as isize),
        WM_MOUSELEAVE => LPARAM(0),
        _ => unreachable!(),
    };
    // SAFETY: Only scalar data is posted to this thread's owned input HWND.
    unsafe { PostMessageW(Some(s.input), kind, WPARAM(SCRIPTED_MOUSE), pos) }.unwrap();
}

fn settled(s: &Sample<'_>) -> bool {
    s.stage.is_settled() && s.stage.next_deadline().is_none() && s.presents() > 0
}

#[test]
fn saturated_snapshots_allow_clicks_and_frames_before_the_last_update_then_sleep()
-> Result<(), Error> {
    // 首单元固定供点击，其余单元的 Priority 标识轮次。按轮数施压，避免用机器速度判定饥饿。
    const ROUNDS: u8 = 96;
    let update = |i, round| activity(&format!("{i}"), if i == 0 { 100 } else { round });
    on_desktop((0..16).map(|i| update(i, 0)).collect(), |desktop| {
        let point = desktop.until(|s| {
            settled(s).then(|| {
                s.stage
                    .segments(&BlobId::Anchor(Anchor::Dock))
                    .next()
                    .unwrap()
                    .rect
                    .midpoint()
            })
        });
        let sender = desktop.input.clone();
        let writer = thread::spawn(move || {
            for round in 1..=ROUNDS {
                for i in 0..16 {
                    sender.send(update(i, round)).unwrap();
                }
            }
        });
        let marker = ActivityId::new("region", "15");
        let mut click = None;
        let (from, to, frames, presents, elapsed) = desktop.until(move |s| {
            let round = s.stage.arbiter().activity(&marker).unwrap().priority;
            if round == 0 {
                return None;
            }
            let (from, frames, presents, at) = *click.get_or_insert_with(|| {
                s.click(point).unwrap();
                (round, s.stats.frame, s.presents(), s.now)
            });
            (s.stage.arbiter().decision().expanded.is_some() && s.presents() >= presents + 3).then(
                || {
                    (
                        from,
                        round,
                        s.stats.frame - frames,
                        s.presents() - presents,
                        s.now - at,
                    )
                },
            )
        });
        writer.join().unwrap();
        eprintln!(
            "updates={from}->{to}/{ROUNDS} frames={frames} presents={presents} elapsed={elapsed:?}"
        );
        assert!(from < to && to < ROUNDS && frames >= 3);
        desktop.input.send(Input::OutsideDown).unwrap();
        desktop.until(|s| {
            (settled(s) && s.stage.arbiter().decision().expanded.is_none()).then(|| {
                for i in 0..16 {
                    let id = ActivityId::new("region", &i.to_string());
                    let last = s.stage.arbiter().activity(&id).unwrap();
                    assert_eq!(last.priority, if i == 0 { 100 } else { ROUNDS });
                }
            })
        });
        idle_second(desktop, false);
    })
}

#[test]
fn fullscreen_deadline_releases_press_or_drag_and_old_region_while_prominent_stays()
-> Result<(), Error> {
    for (drag, in_frame) in [(false, false), (false, true), (true, false), (true, true)] {
        desktop_fixture(
            vec![],
            move |app, _| {
                let mut now = Duration::ZERO;
                let placement = Placement::clamped(0.25, 0.6);
                let p = app.display.viewport().restore(placement);
                let hit = |app: &App| {
                    OwnedRegion::from_window(app.input_window.0)
                        .contains(app.display.screen(p), app.display)
                };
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
                    .handle(Input::Configure("region".into(), policy), now);
                app.stage.handle(
                    Input::Restore(DetachedGroup {
                        members: vec![ActivityId::new("region", "first")],
                        placement,
                    }),
                    now,
                );
                app.stage.handle(activity("first", 1), now);
                settle(&mut app.stage, &mut now);
                app.draw(false, now)?;
                app.pointer_message(&mouse(app, WM_LBUTTONDOWN, p), now)?;
                if drag {
                    app.pointer_message(
                        &mouse(app, WM_MOUSEMOVE, Point::new(p.x + 80., p.y)),
                        now,
                    )?;
                }
                assert_eq!(app.stage.capturing(), drag);
                // SAFETY: 未起拖的按下也由私有桌面上的输入窗持有实际捕获。
                assert_eq!(unsafe { GetCapture() }, app.input_window.0);
                let id = win_events::push_alert(app, "urgent", DEFAULT_ALERT_CHANNEL, now);
                app.stage
                    .handle(Input::Foreground(Foreground::Fullscreen), now);
                app.advance(0.149, now + Duration::from_millis(149))?;
                assert!(hit(app));
                assert_eq!(app.stage.capturing(), drag);
                // SAFETY: 抢占已取消普通按下，只有进行中的拖动才等到全屏确认。
                assert_eq!(unsafe { GetCapture() } == app.input_window.0, drag);
                now += Duration::from_millis(150);
                if in_frame {
                    app.advance(0.001, now)?;
                } else {
                    let (_tx, rx) = mailbox::channel(&app.monitor_point)?;
                    app.messages(&rx, Instant::now() - now, &mut |_| {})?;
                }
                assert!(app.stage.arbiter().hidden() && !app.stage.capturing());
                assert_eq!(
                    app.stage.arbiter().decision().expanded,
                    Some(Owner::Alert(id))
                );
                // SAFETY: 未注入松手，最迟在全屏确认时必须交还捕获。
                assert_ne!(unsafe { GetCapture() }, app.input_window.0);
                assert!(app.captured.is_none());
                if drag {
                    assert!(!hit(app));
                }
                app.draw(false, now)?;
                assert!(!hit(app));
                let alert = app
                    .stage
                    .frame()
                    .blobs
                    .iter()
                    .find(|b| b.id == BlobId::Expanded(Anchor::Dock))
                    .unwrap()
                    .contour
                    .center;
                assert!(
                    OwnedRegion::from_window(app.input_window.0)
                        .contains(app.display.screen(alert), app.display)
                );
                app.pointer_message(&mouse(app, WM_LBUTTONDOWN, alert), now)?;
                // SAFETY: 全屏穿透的 Alert 自己仍能正常接收下一次按下。
                assert_eq!(unsafe { GetCapture() }, app.input_window.0);
                app.pointer_message(&mouse(app, WM_LBUTTONUP, alert), now)?;
                Ok(())
            },
            |_| {},
        )?;
    }
    Ok(())
}

#[test]
fn dock_selector_is_nonactivating_and_sleeps_with_more_open() -> Result<(), Error> {
    let mut policy = PluginPolicy::default();
    policy.channels.insert(
        "default".into(),
        ChannelPolicy::Activity {
            resident: Residency::OnDemand,
        },
    );
    let mut inputs = vec![Input::Configure("region".into(), policy)];
    inputs.extend((1..=20).map(|i| activity(&i.to_string(), 21 - i)));
    on_desktop(inputs, |desktop| {
        const DOCK: BlobId = BlobId::Anchor(Anchor::Dock);
        const FIRST: BlobId = BlobId::Anchor(Anchor::More(0));
        desktop.until(|s| {
            settled(s).then(|| {
                let point = contour(s, DOCK).midpoint();
                set_cursor(s, point);
                s.click(point).unwrap();
            })
        });
        let start = desktop.until(|s| {
            let more = s
                .stage
                .segments(&DOCK)
                .find(|seg| seg.owner == &Owner::Overflow(Anchor::Dock))?;
            settled(s).then(|| {
                let p = more.rect.midpoint();
                assert!(in_region(s, p));
                set_cursor(s, p);
                s.click(p).unwrap();
                (s.stats.frame, s.stats.dropped, s.presents())
            })
        });
        let turn = desktop.until(move |s| {
            (settled(s) && s.stage.more_open()).then(|| {
                assert!(s.stats.frame > start.0 && s.presents() > start.2);
                eprintln!(
                    "selector_frames={} missed_periods={} presents={}",
                    s.stats.frame - start.0,
                    s.stats.dropped - start.1,
                    s.presents() - start.2
                );
                let p = contour(s, FIRST).midpoint();
                for i in 0..6 {
                    let r = contour(s, BlobId::Anchor(Anchor::More(i)));
                    assert!(in_region(s, r.midpoint()));
                }
                let last = contour(s, BlobId::Anchor(Anchor::More(5)));
                assert!(!in_region(s, Point::new(p.x, last.bottom() + 3.)));
                // SAFETY: 私有桌面的输入窗口仅查激活响应，不切换前台。
                assert_eq!(
                    unsafe { SendMessageW(s.input, WM_MOUSEACTIVATE, None, None) }.0,
                    MA_NOACTIVATE as isize
                );
                set_cursor(s, p);
                s.wheel_at(p, -120).unwrap();
                (s.stats.frame, s.stats.dropped, s.presents())
            })
        });
        desktop.until(move |s| {
            (s.stats.frame > turn.0 && settled(s) && s.stage.more_open()).then(|| {
                eprintln!(
                    "turn_frames={} missed_periods={} presents={}",
                    s.stats.frame - turn.0,
                    s.stats.dropped - turn.1,
                    s.presents() - turn.2
                );
                assert_eq!(
                    s.stage.anchor_for(&ActivityId::new("region", "3")),
                    Some(Anchor::More(0))
                );
                assert_eq!(
                    s.stage.arbiter().decision().dock,
                    [Owner::Activity(ActivityId::new("region", "1"))]
                );
            })
        });
        idle_second(desktop, true);
        let close = desktop.read(|s| {
            assert!(s.stage.more_open());
            let p = s.stage.segments(&DOCK).last().unwrap().rect.midpoint();
            set_cursor(s, p);
            s.click(p).unwrap();
            (s.stats.frame, s.stats.dropped, s.presents())
        });
        desktop.until(move |s| {
            (!s.stage.more_open() && s.stage.is_settled()).then(|| {
                eprintln!(
                    "collapse_frames={} missed_periods={} presents={}",
                    s.stats.frame - close.0,
                    s.stats.dropped - close.1,
                    s.presents() - close.2
                );
                assert_eq!(
                    s.stage.arbiter().decision().dock,
                    [Owner::Activity(ActivityId::new("region", "1"))]
                );
                assert!(s.stage.arbiter().decision().expanded.is_none());
                assert!(s.stage.next_deadline().is_none());
            })
        });
    })
}

#[test]
fn preferences_return_releases_capture_and_reaches_idle_without_a_mouse_up() -> Result<(), Error> {
    let id = ActivityId::new("region", "first");
    let placement = Placement::clamped(0.25, 0.6);
    let group = DetachedGroup {
        members: vec![id.clone()],
        placement,
    };
    on_desktop(
        vec![Input::Restore(group), activity("first", 1)],
        |desktop| {
            desktop.until(move |s| {
                settled(s).then(|| {
                    let p = s.display.viewport().restore(placement);
                    s.press(p).unwrap();
                    mouse_message(s, WM_MOUSEMOVE, Point::new(p.x + 80., p.y));
                })
            });
            let start = desktop.until(|s| {
                (s.stage.capturing() && settled(s)).then(|| {
                    // SAFETY: 私有桌面消息泵在自己的窗口线程读取系统捕获。
                    assert_eq!(unsafe { GetCapture() }, s.input);
                    (s.stats.frame, s.stats.dropped)
                })
            });
            desktop
                .input
                .send(Input::ReturnMembers(vec![id.clone()]))
                .unwrap();
            desktop.until(move |s| {
                (!s.stage.capturing() && settled(s)).then(|| {
                    assert_eq!(s.stage.anchor_for(&id), Some(Anchor::Dock));
                    // SAFETY: 未注入松手消息，确认归位本身已经交还系统捕获。
                    assert_ne!(unsafe { GetCapture() }, s.input);
                    assert!(s.stats.frame > start.0);
                    eprintln!(
                        "return_frames={} missed_periods={}",
                        s.stats.frame - start.0,
                        s.stats.dropped - start.1
                    );
                })
            });
            idle_second(desktop, false);
        },
    )
}

fn click_first(desktop: &Desktop) -> Point {
    desktop.until(|s| {
        if !settled(s) {
            return None;
        }
        let segment = s
            .stage
            .segments(&BlobId::Anchor(Anchor::Dock))
            .next()
            .unwrap();
        assert_eq!(
            segment.owner,
            &Owner::Activity(ActivityId::new("region", "first"))
        );
        let p = Point::new(segment.rect.x + 4., segment.rect.midpoint().y);
        assert!(in_region(s, p));
        mouse_message(s, WM_MOUSEMOVE, p);
        s.click(p).unwrap();
        Some(p)
    })
}

fn is_open(s: &Sample<'_>) -> bool {
    s.stage.arbiter().decision().expanded
        == Some(Owner::Activity(ActivityId::new("region", "first")))
}

fn idle_second(desktop: &Desktop, expanded: bool) -> (u64, u64) {
    let snapshot = |s: &Sample<'_>| {
        (
            s.now,
            s.stats.frame,
            s.presents(),
            WAITS.get(),
            REMOVED_MESSAGES.get(),
        )
    };
    // 消息泵取批前已复位邮箱。直接从静止开始计量，额外的邮箱唤醒也算失败。
    let (start, frames, presents, before, messages) = desktop.until(move |s| {
        (s.stage.arbiter().decision().expanded.is_some() == expanded && settled(s))
            .then(|| snapshot(s))
    });
    thread::sleep(Duration::from_secs(1));
    let ((end, frames_after, presents_after, after, messages_after), last) =
        desktop.read(move |s| {
            assert_eq!(s.stage.arbiter().decision().expanded.is_some(), expanded);
            (snapshot(s), LAST_MESSAGE.get())
        });
    assert!(end - start >= Duration::from_secs(1));
    let infinite = after.infinite - before.infinite;
    assert!(
        infinite > 0,
        "no production wait completed: {before:?} -> {after:?}"
    );
    assert_eq!(
        after.queue_wakes - before.queue_wakes,
        infinite,
        "unexpected mailbox wake"
    );
    // USER32 can also signal its queue for system work with no MSG to remove.
    // The only actual message in the interval must be the controller's final OBSERVE.
    assert_eq!(
        messages_after - messages,
        1,
        "unexpected idle UI message {last:#x}"
    );
    assert_eq!(
        (after.finite, after.timeouts),
        (before.finite, before.timeouts)
    );
    assert_eq!((frames_after, presents_after), (frames, presents));
    eprintln!(
        "expanded={expanded} idle_ms={} frames={frames}->{frames_after} presents={presents}->{presents_after} controller_wakes=1 empty_user32_wakes={} finite_waits=0 timeouts=0",
        (end - start).as_millis(),
        infinite - 1
    );
    (frames, presents)
}

fn check_background_window_locations(desktop: &Desktop) {
    let (window, before) = desktop.read(|s| (s.input.0 as usize, WAITS.get()));
    let ui = desktop.ui;
    thread::spawn(move || {
        // SAFETY: This fresh producer joins the private desktop while its UI and HWND are live.
        unsafe { SetThreadDesktop(GetThreadDesktop(ui).unwrap()).unwrap() };
        for _ in 0..8 {
            // SAFETY: Send ordinary window movement in this process on the private desktop.
            unsafe {
                NotifyWinEvent(
                    EVENT_OBJECT_LOCATIONCHANGE,
                    HWND(window as *mut _),
                    OBJID_WINDOW.0,
                    CHILDID_SELF as i32,
                );
            }
            // Space the notifications so a UI-owned OUTOFCONTEXT hook would wake the idle pump.
            thread::sleep(Duration::from_millis(8));
        }
    })
    .join()
    .unwrap();
    let after = desktop.read(|_| WAITS.get());
    assert_eq!(after.finite, before.finite);
    assert_eq!(
        after.infinite,
        before.infinite + 1,
        "background window movement woke the UI"
    );
    assert_eq!(after.queue_wakes, before.queue_wakes + 1);
}

#[test]
fn auto_hide_does_not_reopen_a_narrow_dock_under_a_stationary_pointer() -> Result<(), Error> {
    desktop_fixture(
        vec![],
        |app, _| {
            let Input::Command(HostCommand::Upsert(mut item)) = activity("fit", 1) else {
                unreachable!()
            };
            let leading = item.views.compact_leading.as_mut().unwrap();
            leading.common.frame.width = island_core::view::Width::Fit;
            app.stage
                .handle(Input::Command(HostCommand::Upsert(item)), Duration::ZERO);
            app.stage.handle(Input::AutoHideDock(true), Duration::ZERO);
            let mut now = Duration::from_secs(3);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            let center = app.stage.frame().blobs[0].contour.center;
            let edge = Point::new(center.x + 24., center.y);
            let screen = app.display.screen(edge);
            CURSOR.set(Some(Some(screen)));
            let moved = mouse(app, WM_MOUSEMOVE, edge);
            app.pointer_message(&moved, now)?;
            assert_eq!(
                app.stage.next_deadline(),
                Some(now + Duration::from_millis(200))
            );
            for _ in 0..180 {
                now += Duration::from_millis(7);
                app.stage.advance(0.007, now);
            }
            app.draw(false, now)?;
            assert!(app.stage.frame().blobs[0].contour.blob.width < 48.);
            assert!(!app.input_at(screen));
            now += Duration::from_secs(3);
            settle(&mut app.stage, &mut now);
            app.draw(false, now)?;
            assert!(app.input_at(screen));
            // SetWindowRgn 可能产生同坐标移动消息；真正移动后才允许再次唤出。
            app.pointer_message(&moved, now)?;
            assert_eq!(app.stage.next_deadline(), None);
            CURSOR.set(Some(Some(app.display.screen(center))));
            app.pointer_message(&mouse(app, WM_MOUSEMOVE, center), now)?;
            CURSOR.set(Some(Some(screen)));
            app.pointer_message(&moved, now)?;
            assert_eq!(
                app.stage.next_deadline(),
                Some(now + Duration::from_millis(200))
            );
            Ok(())
        },
        |_| {},
    )
}

#[test]
fn auto_hide_and_hover_use_the_visible_region_and_sleep_when_settled() -> Result<(), Error> {
    on_desktop(
        vec![activity("first", 1), Input::AutoHideDock(true)],
        |desktop| {
            let dock = desktop.until(|s| {
                (s.stage.is_settled() && s.stage.next_deadline().is_some() && s.presents() > 0)
                    .then(|| contour(s, BlobId::Anchor(Anchor::Dock)))
            });
            let (frames, presents) = idle_second(desktop, false);
            desktop.read(move |s| {
                let bar = contour(s, BlobId::Anchor(Anchor::Dock));
                assert_eq!((bar.width, bar.height), (64., 8.));
                assert!(!in_region(s, dock.midpoint()));
                assert!(in_region(s, bar.midpoint()));
                let edge = Point::new(bar.midpoint().x, s.display.viewport().work.y);
                assert!(in_region(s, edge));
                mouse_message(s, WM_MOUSEMOVE, edge);
            });
            desktop.until(move |s| {
                (s.stage.is_settled() && in_region(s, dock.midpoint())).then(|| {
                    // 跟随恢复后的 Dock 移入，取消边缘指针留在轮廓外触发的收起计时。
                    mouse_message(s, WM_MOUSEMOVE, dock.midpoint());
                })
            });
            let (restored, submitted) = idle_second(desktop, false);
            assert!(restored > frames && submitted > presents);
            desktop.read(move |s| {
                assert!(in_region(s, dock.midpoint()));
                assert_eq!(
                    s.stage.hit_test(dock.midpoint()).unwrap().owner,
                    Some(Owner::Activity(ActivityId::new("region", "first")))
                );
            });
        },
    )
}

#[test]
fn hover_expansion_and_leave_settle_without_idle_frames() -> Result<(), Error> {
    on_desktop(
        vec![Input::ExpandOnHover(true), activity("first", 1)],
        |desktop| {
            desktop.until(|s| {
                settled(s).then(|| {
                    let p = contour(s, BlobId::Anchor(Anchor::Dock)).midpoint();
                    mouse_message(s, WM_MOUSEMOVE, p);
                })
            });
            idle_second(desktop, true);
            desktop.read(|s| {
                assert!(is_open(s));
                let rect = contour(s, BlobId::Expanded(Anchor::Dock));
                mouse_message(
                    s,
                    WM_MOUSELEAVE,
                    Point::new(rect.midpoint().x, rect.bottom() + 13.),
                );
            });
            idle_second(desktop, false);
        },
    )
}

#[test]
fn cursor_monitor_winevent_in_the_reading_margin_cancels_reentry_and_has_zero_idle_wakes()
-> Result<(), Error> {
    let _device = super::monitor::raw_mouse();
    on_desktop(
        vec![
            Input::MonitorPolicy(MonitorPolicy::Cursor),
            activity("first", 1),
        ],
        |desktop| {
            click_first(desktop);
            let (margin, outside) = desktop.until(|s| {
                (is_open(s) && settled(s)).then(|| {
                    let r = contour(s, BlobId::Expanded(Anchor::Dock));
                    let margin = Point::new(r.midpoint().x, r.bottom() + 6.);
                    assert!(!in_region(s, margin));
                    mouse_message(s, WM_MOUSELEAVE, margin);
                    (margin, Point::new(margin.x, r.bottom() + 13.))
                })
            });
            let first = cross_margin(desktop, outside, Some(margin));
            // Reentry must cancel the deadline before expiry, without entering the HWND.
            desktop.until(move |s| {
                assert!(is_open(s));
                assert!(
                    s.now < first.deadline,
                    "reentry was only sampled at the timeout"
                );
                s.stage.collapse_deadline().is_none().then_some(())
            });
            idle_second(desktop, true);
            check_background_window_locations(desktop);
            let next = cross_margin(desktop, outside, None);
            await_collapse(desktop, next);
        },
    )
}

#[test]
fn maximized_window_rechecks_allowlist_without_another_foreground_event() -> Result<(), Error> {
    desktop_fixture(
        vec![activity("first", 1)],
        |app, name| {
            let source = win_events::Source::on_desktop(app.input_window.0, Some(name))?;
            // SAFETY: 只在私有桌面将夹具子进程的弹出窗口改为带边框的普通窗口，再由系统最大化。
            unsafe {
                SetWindowLongW(
                    source.window,
                    GWL_STYLE,
                    (WS_VISIBLE | WS_OVERLAPPEDWINDOW).0 as i32,
                );
                let _ = ShowWindow(source.window, SW_MAXIMIZE);
                assert!(IsZoomed(source.window).as_bool());
            }
            keyboard::tests::FOREGROUND.set(Some(source.window));
            assert_eq!(
                foreground::observe(source.window, app.display.rect, app.stage.hide_policy()).0,
                Foreground::Maximized,
            );
            app.foreground = Some(foreground::Watcher::start()?);
            app.sample_foreground(Duration::ZERO, None);
            Ok(source)
        },
        |desktop| {
            let dock = BlobId::Anchor(Anchor::Dock);
            let original = desktop.until(move |s| settled(s).then(|| contour(s, dock)));
            let apply = |policy: &HidePolicy| {
                let policy = policy.clone();
                desktop
                    .input
                    .send(Input::HidePolicy(policy.clone(), None))
                    .unwrap();
                desktop.until(move |s| {
                    (s.stage.hide_policy() == &policy && settled(s)).then(|| {
                        assert!(!s.stage.arbiter().hidden());
                        let rect = contour(s, dock);
                        assert!(in_region(s, rect.midpoint()));
                        assert_eq!(in_region(s, original.midpoint()), rect == original);
                        rect
                    })
                })
            };
            let mut policy = HidePolicy {
                maximized: true,
                ..Default::default()
            };
            let bar = apply(&policy);
            assert_eq!((bar.width, bar.height), (64., 8.));
            idle_second(desktop, false);
            let exe = std::env::current_exe().unwrap();
            policy.maximized_allowlist =
                [exe.file_name().unwrap().to_str().unwrap().to_lowercase()].into();
            assert_eq!(apply(&policy), original);
            idle_second(desktop, false);
            policy.maximized_allowlist = Arc::default();
            assert_eq!(apply(&policy), bar);
            policy.maximized = false;
            assert_eq!(apply(&policy), original);
        },
    )
}

#[test]
fn fullscreen_settles_hides_both_windows_and_has_no_idle_frame_or_wake() -> Result<(), Error> {
    on_desktop(vec![activity("first", 1)], |desktop| {
        let visible = |s: &Sample<'_>| {
            // SAFETY: The private desktop contains only this fixture's Island.
            unsafe {
                let render = FindWindowW(w!("Island.Blob"), w!("NodeLane Island")).unwrap();
                (
                    IsWindowVisible(render).as_bool(),
                    IsWindowVisible(s.input).as_bool(),
                )
            }
        };
        desktop.until(move |s| settled(s).then(|| assert_eq!(visible(s), (true, true))));
        desktop
            .input
            .send(Input::Foreground(Foreground::Fullscreen))
            .unwrap();
        desktop.until(move |s| {
            (s.stage.concealed() && settled(s)).then(|| {
                assert!(s.stage.frame().blobs.is_empty());
                assert_eq!(visible(s), (false, false));
            })
        });
        let (frames, presents) = idle_second(desktop, false);
        desktop
            .input
            .send(Input::Foreground(Foreground::Normal))
            .unwrap();
        desktop.until(move |s| {
            (!s.stage.concealed() && settled(s)).then(|| {
                assert_eq!(visible(s), (true, true));
                assert!(s.stats.frame > frames && s.presents() > presents);
            })
        });
    })
}

#[derive(Clone, Copy)]
struct Countdown {
    deadline: Duration,
    frames: u64,
    presents: u64,
    missed_periods: u64,
}

fn cursor_event(s: &Sample<'_>, point: Point) {
    set_cursor(s, point);
    // SAFETY: Notify the real hook for the private desktop's system cursor.
    // Only the fixture's sampled point changes; no hardware input is injected.
    unsafe {
        NotifyWinEvent(
            EVENT_OBJECT_LOCATIONCHANGE,
            s.input,
            OBJID_CURSOR.0,
            CHILDID_SELF as i32,
        )
    };
}

#[test]
fn late_hook_install_samples_the_last_motion_after_a_policy_switch() -> Result<(), Error> {
    on_desktop(vec![activity("first", 1)], |desktop| {
        let (entered, blocked) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let mut before = Some(Box::new(move || {
            entered.send(hook::tests::current_worker()).unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }) as Box<dyn FnOnce() + Send>);
        desktop.read(move |_| hook::tests::BEFORE_INSTALL.set(before.take()));
        click_first(desktop);
        let worker = blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        let outside = desktop.until(|s| {
            (is_open(s) && settled(s)).then(|| {
                let r = contour(s, BlobId::Expanded(Anchor::Dock));
                let x = r.midpoint().x;
                mouse_message(s, WM_MOUSELEAVE, Point::new(x, r.bottom() + 6.));
                Point::new(x, r.bottom() + 13.)
            })
        });
        desktop
            .input
            .send(Input::MonitorPolicy(MonitorPolicy::Foreground))
            .unwrap();
        let mut release = Some(release);
        let countdown = desktop.until(move |s| {
            if let Some(resume) = release.take() {
                assert!(is_open(s) && settled(s));
                // No cursor event will follow this move. Only installation can sample it.
                set_cursor(s, outside);
                resume.send(()).expect("UI waited for hook setup");
                return None;
            }
            Some(Countdown {
                deadline: s.stage.collapse_deadline()?,
                frames: s.stats.frame,
                presents: s.presents(),
                missed_periods: s.stats.dropped,
            })
        });
        await_collapse(desktop, countdown);
        hook::tests::assert_exited(worker);
    })
}

fn cross_margin(desktop: &Desktop, outside: Point, return_to: Option<Point>) -> Countdown {
    let mut moved = None;
    desktop.until(move |s| {
        assert!(is_open(s));
        let Some((at, timeouts)) = moved else {
            assert!(s.stage.collapse_deadline().is_none());
            cursor_event(s, outside);
            moved = Some((s.now, WAITS.get().timeouts));
            return None;
        };
        let deadline = s.stage.collapse_deadline()?;
        assert_eq!(WAITS.get().timeouts, timeouts);
        assert!(deadline >= at + COLLAPSE_DELAY && deadline <= s.now + COLLAPSE_DELAY);
        assert!(s.stage.is_settled(), "measure from the settled Expanded");
        if let Some(p) = return_to {
            assert!(s.now < deadline && !in_region(s, p));
            cursor_event(s, p);
        }
        eprintln!(
            "cursor_event_exit_ms={} collapse_remaining_ms={}",
            (s.now - at).as_millis(),
            deadline.saturating_sub(s.now).as_millis()
        );
        Some(Countdown {
            deadline,
            frames: s.stats.frame,
            presents: s.presents(),
            missed_periods: s.stats.dropped,
        })
    })
}

fn await_collapse(desktop: &Desktop, start: Countdown) {
    let mut closed = None;
    desktop.until(move |s| {
        if is_open(s) {
            assert_eq!(s.stage.collapse_deadline(), Some(start.deadline));
            return None;
        }
        assert!(s.now >= start.deadline, "collapsed early");
        let closed = *closed.get_or_insert(s.now);
        if !settled(s) { return None; }
        let frames = s.stats.frame - start.frames;
        let presents = s.presents() - start.presents;
        assert!(frames > 0 && presents > 0);
        eprintln!("collapse dispatch_late_ms={} spring_to_settled_ms={} frames={frames} presents={presents} missed_periods={}",
            (closed - start.deadline).as_millis(), (s.now - closed).as_millis(), s.stats.dropped - start.missed_periods);
        Some(())
    });
}

#[test]
fn primary_reading_margin_is_idle_and_the_deadline_samples_a_silent_return() -> Result<(), Error> {
    on_desktop(vec![activity("first", 1)], |desktop| {
        click_first(desktop);
        let (inside, margin, return_to, outside) = desktop.until(|s| {
            if !is_open(s) || !settled(s) {
                return None;
            }
            let r = contour(s, BlobId::Expanded(Anchor::Dock));
            let inside = r.midpoint();
            let margin = Point::new(inside.x, r.bottom() + 6.);
            // Adjacent physical pixel centers straddle the 12 DIP limit at this display's DPI.
            let boundary = r.bottom() + 12.;
            let mut last = s.display.screen(Point::new(inside.x, boundary));
            if s.display.point(last).y > boundary {
                last.y -= 1;
            }
            let return_to = s.display.point(last);
            let outside = s.display.point(POINT {
                y: last.y + 1,
                ..last
            });
            assert!(in_region(s, inside));
            assert!(
                [margin, return_to, outside]
                    .into_iter()
                    .all(|p| !in_region(s, p))
            );
            let distance = s.display.point(s.display.screen(margin)).y - r.bottom();
            assert!((1.0..=12.0).contains(&distance));
            assert!(return_to.y <= boundary && outside.y > boundary);
            eprintln!(
                "margin_dip={distance:.2} return_dip={:.2} outside_dip={:.2}",
                return_to.y - r.bottom(),
                outside.y - r.bottom()
            );
            mouse_message(s, WM_MOUSEMOVE, inside);
            Some((inside, margin, return_to, outside))
        });
        idle_second(desktop, true);
        desktop.read(move |s| {
            assert!(in_region(s, inside));
            mouse_message(s, WM_MOUSELEAVE, margin);
        });
        idle_second(desktop, true);
        let old = cross_margin(desktop, outside, None);
        desktop.read(move |s| {
            assert!(s.now < old.deadline);
            set_cursor(s, return_to);
        });
        desktop.until(move |s| {
            assert!(is_open(s), "return to the margin failed to cancel collapse");
            (s.now >= old.deadline && s.stage.collapse_deadline().is_none()).then_some(())
        });
        let next = cross_margin(desktop, outside, None);
        await_collapse(desktop, next);
        idle_second(desktop, false);
    })
}

#[test]
fn primary_winevent_observes_exit_from_a_migrated_segments_original_click() -> Result<(), Error> {
    stationary_click(MonitorPolicy::Primary)
}

#[test]
fn cursor_monitor_winevent_observes_exit_from_a_migrated_segments_original_click()
-> Result<(), Error> {
    let _device = super::monitor::raw_mouse();
    stationary_click(MonitorPolicy::Cursor)
}

#[test]
fn foreground_winevent_observes_exit_from_a_migrated_segments_original_click() -> Result<(), Error>
{
    stationary_click(MonitorPolicy::Foreground)
}

fn stationary_click(policy: MonitorPolicy) -> Result<(), Error> {
    let mut first = activity("first", 2);
    let Input::Command(HostCommand::Upsert(a)) = &mut first else {
        unreachable!()
    };
    let element = View::text("Left", TextStyle::Label)
        .frame(Some(96.), None)
        .key("element");
    a.views.compact_leading = Some(element.clone());
    a.views.expanded.center = Some(element);
    on_desktop(
        vec![Input::MonitorPolicy(policy), first, activity("second", 1)],
        |desktop| {
            let click = click_first(desktop);
            let start = desktop.until(move |s| {
                if !is_open(s) || !settled(s) {
                    return None;
                }
                let dock = BlobId::Anchor(Anchor::Dock);
                let mut segments = s.stage.segments(&dock);
                assert!(segments.next().unwrap().rect.width.abs() < 0.01);
                assert!(segments.next().unwrap().rect.width > 0.);
                assert!(
                    !in_region(s, click),
                    "the input region must shrink past the original click"
                );
                assert!(click.x < contour(s, dock).x - 12.);
                assert!(click.y < contour(s, BlobId::Expanded(Anchor::Dock)).y - 12.);
                Some((s.now, s.stats.frame, s.presents()))
            });
            thread::sleep(Duration::from_secs(1));
            desktop.read(move |s| {
                assert!(is_open(s) && s.stage.collapse_deadline().is_none());
                assert!(s.now - start.0 >= Duration::from_secs(1));
                assert_eq!((s.stats.frame, s.presents()), (start.1, start.2));
                eprintln!(
                    "left_segment stationary_ms={} outside_hrgn=true frames={}->{} presents={}->{}",
                    (s.now - start.0).as_millis(),
                    start.1,
                    s.stats.frame,
                    start.2,
                    s.presents()
                );
            });
            let outside = Point::new(click.x - 24., click.y);
            let deadline = cross_margin(desktop, outside, None);
            await_collapse(desktop, deadline);
        },
    )
}

#[test]
fn foreground_monitor_external_locations_leave_the_idle_ui_asleep() -> Result<(), Error> {
    use crate::monitor::tests::{FOREGROUND_SAMPLE, external_events};

    let _device = super::monitor::raw_mouse();
    on_desktop(
        vec![
            Input::MonitorPolicy(MonitorPolicy::Foreground),
            Input::MonitorPolicy(MonitorPolicy::Cursor),
            Input::MonitorPolicy(MonitorPolicy::Foreground),
            activity("first", 1),
        ],
        |desktop| {
            idle_second(desktop, false);
            let snapshot = |s: &Sample<'_>| {
                (
                    WAITS.get(),
                    REMOVED_MESSAGES.get(),
                    FOREGROUND_SAMPLE.get().0,
                    s.stats.frame,
                    s.presents(),
                )
            };
            let (before, messages, samples, frames, presents) = desktop.read(snapshot);
            assert!(
                samples >= 2,
                "the UI did not sample both Foreground installations"
            );
            external_events(desktop.ui, None).unwrap();
            let (after, received, sampled, drawn, presented) = desktop.read(snapshot);
            // The end observation is the only UI message and the only completed wait.
            assert_eq!(
                after.infinite,
                before.infinite + 1,
                "{before:?} -> {after:?}"
            );
            assert_eq!(after.queue_wakes, before.queue_wakes + 1);
            assert_eq!(after.mailbox_wakes, before.mailbox_wakes);
            assert_eq!(
                (after.finite, after.timeouts),
                (before.finite, before.timeouts)
            );
            assert_eq!(received, messages + 1);
            assert_eq!((sampled, drawn, presented), (samples, frames, presents));

            // A subsequent activation from the same desktop must wake the production
            // loop. Its event HWND already lost activation when the worker observes it.
            external_events(desktop.ui, Some(EVENT_SYSTEM_FOREGROUND)).unwrap();
            desktop.until(move |s| {
                let (count, observed) = FOREGROUND_SAMPLE.get();
                (count > samples).then(|| {
                    assert_eq!(count, samples + 1);
                    // SAFETY: Read the same desktop as the production UI's foreground sample.
                    assert_eq!(observed, unsafe { GetForegroundWindow() });
                    assert_eq!((s.stats.frame, s.presents()), (frames, presents));
                })
            });
            eprintln!(
                "external_locations=72 extra_ui_wakes=0 frames={frames}->{drawn} presents={presents}->{presented} activation_resamples=1"
            );
        },
    )
}
