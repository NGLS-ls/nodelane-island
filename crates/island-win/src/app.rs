mod editor;
mod transient;

#[cfg(any(test, debug_assertions, feature = "dev-tools"))]
use crate::probe::{self, Sample};
use crate::{
    DisplayCounts, Error, HotkeyStatus, InputSender, Options, Stats, close_buttons, foreground,
    hook,
    keyboard::{self, Hotkeys, KeyboardFocus, Registration},
    mailbox::{self, Message},
    monitor,
    native::*,
    region::InputRegion,
    render::{Renderer, TextLayouts, device_loss},
    taskbar, top_bar,
};
use island_core::{
    IslandScale, MonitorPolicy, Stage,
    activity::ActivityId,
    arbiter::Owner,
    geometry::Point,
    hotkey::Bindings,
    scene::{BlobId, Frame},
    stage::{Gesture, HidePolicy, Input, NavigationKey, StageEvent},
};
use std::{
    os::windows::io::{AsRawHandle, OwnedHandle},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Dxgi::*,
            Gdi::{ClientToScreen, HMONITOR},
        },
        System::{
            SystemInformation::GetTickCount64,
            SystemServices::{MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MK_XBUTTON1, MK_XBUTTON2},
            Threading::INFINITE,
        },
        UI::{Controls::WM_MOUSELEAVE, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub(crate) const CANCEL_PRESS: u32 = WM_APP + 4;
const WINDOW_BATCH: usize = 64;
const MOUSE_BUTTONS: usize =
    (MK_LBUTTON.0 | MK_RBUTTON.0 | MK_MBUTTON.0 | MK_XBUTTON1.0 | MK_XBUTTON2.0) as usize;

fn input_time(msg: &MSG, start: Instant) -> Duration {
    if !matches!(
        msg.message,
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
    ) {
        return start.elapsed();
    }
    // 按下和松手都可能积压。MSG.time 只保留开机毫秒数低 32 位，按回绕差扣除排队时间。
    // 两个时钟要在同一系统刻度采样，避免线程在两次读取之间被抢占而多扣排队时间。
    // SAFETY: GetTickCount64 只读取系统运行时间，无参数和线程限制。
    let tick = || unsafe { GetTickCount64() as u32 };
    let mut before = tick();
    loop {
        let now = start.elapsed();
        let after = tick();
        if before == after {
            return now.saturating_sub(Duration::from_millis(after.wrapping_sub(msg.time).into()));
        }
        before = after;
    }
}

fn cursor_position() -> Option<POINT> {
    #[cfg(test)]
    if let Some(sample) = tests::cursor_override() {
        return sample;
    }
    let mut point = POINT::default();
    // SAFETY: USER32 writes a screen point when this thread can read the input desktop.
    unsafe { GetCursorPos(&mut point) }.ok().map(|()| point)
}

struct App {
    transient: Option<Box<transient::Transient>>,
    foreground: Option<foreground::Watcher>,
    close_buttons: Option<close_buttons::Watcher>,
    hook: Option<hook::OutsideHook>,
    menu_keys: hook::MenuKeys,
    unobserved_expansion: Option<Owner>,
    hotkeys: Option<Hotkeys<Registration>>,
    editor: Option<editor::Editor>,
    keyboard_focus: Option<KeyboardFocus>,
    /// 同一次指针按下结束编辑时，等松手后再归还前台与焦点；提前归还会让
    /// 系统发送 WM_CANCELMODE，撤销这次刚按下的按钮手势。
    return_focus_after_press: bool,
    tracker: monitor::Tracker,
    renderer: Option<Renderer>,
    _power: Option<DisplayPower>,
    display_off: bool,
    render_window: Window,
    input_window: Window,
    target: HMONITOR,
    scale: IslandScale,
    system_scale: f32,
    display: Display,
    desktop: Option<Desktop>,
    taskbar: Option<taskbar::Watcher>,
    gaps: Vec<taskbar::Gaps>,
    reservation: taskbar::Reservation,
    monitor_point: Arc<Mutex<(i32, i32)>>,
    inputs: Vec<Message>,
    region: InputRegion,
    stage: Stage<TextLayouts>,
    layouts: TextLayouts,
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    test: bool,
    windows_visible: bool,
    redraw: bool,
    captured: Option<Gesture>,
    tracking_leave: bool,
    #[cfg(test)]
    cursor_checked: Duration,
    stats: Stats,
    burst: Option<(usize, u32)>,
    displayed: Option<(u32, u32)>,
}

impl App {
    // 正式构建没有模拟输入模式，所有输入判断都走真实桌面路径。
    fn testing(&self) -> bool {
        std::cfg_select! {
            any(test, debug_assertions, feature = "dev-tools") => self.test,
            _ => false,
        }
    }

    fn new(test: bool) -> Result<Self, Error> {
        let target = primary_monitor();
        let mut app = Self::on_monitor(test, target, IslandScale::default())?;
        app._power = Some(DisplayPower::subscribe(app.render_window.0)?);
        app.inputs.reserve(mailbox::CAPACITY);
        Ok(app)
    }

    fn on_monitor(test: bool, target: HMONITOR, scale: IslandScale) -> Result<Self, Error> {
        let system = Display::on(target)?;
        let display = system.for_island(scale);
        let render_window = Window::new(
            w!("NodeLane Island"),
            WS_EX_LAYERED | WS_EX_TRANSPARENT,
            display.rect,
        )?;
        let input_window = Window::new(
            w!("NodeLane Island input"),
            WINDOW_EX_STYLE(0),
            display.work,
        )?;
        // Cached text can retain selection content and device-specific Direct2D brushes.
        let layouts = TextLayouts::new()?;
        let stage = Stage::new(
            display.viewport(),
            !test && reduced_motion()?,
            layouts.clone(),
        );
        Ok(Self {
            transient: None,
            foreground: None,
            close_buttons: None,
            hook: None,
            menu_keys: hook::MenuKeys::default(),
            unobserved_expansion: None,
            hotkeys: None,
            editor: None,
            keyboard_focus: None,
            return_focus_after_press: false,
            tracker: monitor::Tracker::default(),
            renderer: None,
            _power: None,
            display_off: false,
            render_window,
            input_window,
            target,
            scale,
            system_scale: system.scale,
            display,
            desktop: None,
            taskbar: None,
            gaps: Vec::new(),
            reservation: taskbar::Reservation::default(),
            monitor_point: Arc::new(Mutex::new((display.work.left, display.work.top))),
            inputs: Vec::new(),
            region: InputRegion::default(),
            stage,
            layouts,
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            test,
            windows_visible: false,
            redraw: true,
            captured: None,
            tracking_leave: false,
            #[cfg(test)]
            cursor_checked: Duration::ZERO,
            stats: Stats::default(),
            burst: None,
            displayed: None,
        })
    }

    fn set_scale(&mut self, scale: IslandScale, now: Duration) -> Result<(), Error> {
        if let Some(t) = &mut self.transient
            && let Err(error) = t.window.set_scale(scale, now)
        {
            self.transient_failed(error, now);
        }
        self.scale = scale;
        let mut system = self.display;
        system.scale = self.system_scale;
        self.apply_display(self.target, system, now)
    }

    fn apply_display(
        &mut self,
        target: HMONITOR,
        system: Display,
        now: Duration,
    ) -> Result<(), Error> {
        let desktop = if self.desktop.is_some() {
            // HMONITOR 可能在采样与枚举之间失效。保留完整旧布局，等下一次系统通知重采样。
            match Desktop::load(target, system.for_island(self.scale), self.scale) {
                Ok(layout) => Some(layout),
                Err(error) => {
                    tracing::warn!(%error, "display transition deferred");
                    return Ok(());
                }
            }
        } else {
            None
        };
        self.apply_layout(target, system, desktop, now)
    }

    fn apply_layout(
        &mut self,
        target: HMONITOR,
        system: Display,
        replacement: Option<Desktop>,
        now: Duration,
    ) -> Result<(), Error> {
        // 即使固定比例下画面没变，恢复跟随时也要用该屏最新的系统 DPI。
        self.system_scale = system.scale;
        let display = system.for_island(self.scale);
        let moved = target != self.target;
        let old = self.display;
        let desktop = replacement.as_ref().or(self.desktop.as_ref());
        let layout_changed = replacement.is_some() && self.desktop.as_ref() != desktop;
        if !moved && old == display && !layout_changed {
            return Ok(());
        }
        // 换屏或缩放都切换了 DIP 坐标系。先在原工作区结束拖动，避免旧抓取偏移改变停放位置。
        let rebase = moved
            || old.scale != display.scale
            || layout_changed
                && self
                    .desktop
                    .as_ref()
                    .zip(desktop)
                    .is_none_or(|(old, new)| !old.same_coordinates(new));
        let rect = desktop.map_or(display.rect, |d| d.rect);
        let local = desktop.is_none();
        if rebase && self.captured.is_some() {
            self.release_capture()?;
        }
        let (old_rect, _) = self.window_bounds();
        // 仅 Dock 换屏时不移动窗口或清空合成树，避免其他屏的停放内容闪烁。
        if (old_rect != rect || moved && local)
            && let Some(renderer) = &mut self.renderer
        {
            self.redraw = true;
            if let Err(error) = renderer.detach_visuals() {
                tracing::warn!(%error, "rebuilding composition after a monitor change");
                self.discard_renderer();
            }
        }
        if old_rect != rect {
            self.render_window.position(rect)?;
        }
        if local
            && old.scale != display.scale
            && let Some(renderer) = &mut self.renderer
        {
            renderer.set_scale(display.scale);
        }
        self.target = target;
        self.display = display;
        if replacement.is_some() {
            self.desktop = replacement;
        }
        *self.monitor_point.lock().unwrap_or_else(|e| e.into_inner()) =
            (display.work.left, display.work.top);
        let bars = if let Some(d) = &self.desktop {
            if rebase {
                self.stage.set_desktop(d.dock(display), d.monitors(), now);
            } else {
                self.stage
                    .resize_desktop(d.dock(display), d.monitors(), now);
            }
            self.sync_taskbars(now);
            Some(self.sync_top_bars(now))
        } else {
            if rebase {
                self.stage.move_to_monitor(display.viewport(), now);
            } else {
                self.stage.handle(Input::Viewport(display.viewport()), now);
            }
            None
        };
        self.burst = None;
        self.displayed = None;
        if layout_changed || rebase || old.rect != display.rect || old.work != display.work {
            self.region = InputRegion::default();
            self.redraw = true;
            self.sample_foreground_with(now, None, bars.as_deref());
            self.update_region()?;
            self.sync_cursor(now)?;
        } else {
            self.sync_close_buttons(now, true);
        }
        Ok(())
    }

    fn window_bounds(&self) -> (RECT, RECT) {
        self.desktop
            .as_ref()
            .map_or((self.display.rect, self.display.work), |d| {
                (d.rect, d.input)
            })
    }

    fn sync_taskbars(&mut self, now: Duration) {
        if let Some(d) = &self.desktop {
            // 静止时 Stage 的时钟停在上次输入，退回工作区的 3 秒应从本次空隙变化算起。
            self.stage.expire(now);
            self.stage
                .set_taskbars(self.gaps.iter().filter_map(|bar| d.taskbar(bar)).collect());
        }
    }

    fn sync_top_bars(&mut self, now: Duration) -> Vec<(HWND, RECT)> {
        let (Some(d), Some(watcher)) = (&self.desktop, &self.foreground) else {
            return Vec::new();
        };
        let bars = top_bar::windows(d);
        watcher.record_top_bar(bars.first().map(|&(hwnd, _)| hwnd));
        self.stage.expire(now);
        self.stage
            .set_top_bars(d.top_bars(bars.iter().map(|&(_, r)| r)));
        bars
    }

    fn point(&self, screen: POINT) -> Point {
        self.desktop
            .as_ref()
            .map_or_else(|| self.display.point(screen), |d| d.point(screen))
    }

    fn apply_screenshot_hide(&self, hide: bool) {
        // 正文编辑框是输入窗的子窗口。Windows 只能在顶层窗口设置捕获限制，两个窗口须同步切换。
        for window in self
            .surfaces()
            .flat_map(|w| [&w.render_window, &w.input_window])
        {
            if let Err(error) = window.exclude_from_capture(hide) {
                tracing::warn!(%error, "screenshot exclusion failed");
            }
        }
    }

    fn sync_close_buttons(&mut self, now: Duration, refresh: bool) {
        let Some(foreground) = &self.foreground else {
            return;
        };
        let Some(previous) = self.stage.tracked_close_buttons() else {
            if let Some(watcher) = &mut self.close_buttons
                && watcher.clear()
            {
                foreground.track_buttons(std::iter::empty());
            }
            return;
        };
        // 首次需要时才启动 MTA；换屏或暂时停用只撤销订阅，复用同一线程。
        let watcher = self
            .close_buttons
            .get_or_insert_with(|| close_buttons::Watcher::start(self.render_window.0));
        if refresh {
            watcher.refresh(self.display);
            foreground.track_buttons(watcher.handles());
        } else {
            watcher.receive();
        }
        let origin = self
            .desktop
            .as_ref()
            .map_or(0., |d| d.dock(self.display).monitor.x);
        if let Some(buttons) = watcher.snapshot(self.display, origin, previous) {
            self.stage.handle(Input::CloseButtons(buttons), now);
        }
    }

    fn sample_foreground(&mut self, now: Duration, update: Option<HidePolicy>) {
        self.sample_foreground_with(now, update, None);
    }

    fn sample_foreground_with(
        &mut self,
        now: Duration,
        update: Option<HidePolicy>,
        bars: Option<&[(HWND, RECT)]>,
    ) {
        self.sync_close_buttons(now, true);
        let policy = update.as_ref().unwrap_or_else(|| self.stage.hide_policy());
        let (changed, ordinary, check_bars) = self
            .foreground
            .as_mut()
            .map(|watcher| watcher.sample(self.display.rect, policy, update.is_some()))
            .unwrap_or_default();
        if let Some(policy) = update {
            // 名单编辑不一定伴随窗口事件，按新名单重采样后一次提交。
            self.stage.handle(Input::HidePolicy(policy, changed), now);
        } else if let Some(context) = changed {
            self.stage.handle(Input::Foreground(context), now);
        }
        self.check_transient_visibility(now);
        if let Some(hwnd) = ordinary {
            self.restore_topmost(hwnd);
        }
        if check_bars {
            self.raise_above_top_bars(bars);
            self.raise_above_taskbars();
        }
    }

    fn raise_if_below(&self, below: impl Fn(&Window) -> bool, confirm: impl FnOnce() -> bool) {
        // 按绘制窗、输入窗、临时岛的顺序一起恢复，避免能看到却点不到或遮住临时岛。
        let windows = || {
            self.surfaces()
                .filter(|w| w.windows_visible && !w.stage.concealed())
                .flat_map(|w| [&w.render_window, &w.input_window])
                // SAFETY: 临时岛退场时输入窗已隐藏，两个 HWND 仍由 UI 线程持有。
                .filter(|w| unsafe { IsWindowVisible(w.0) }.as_bool())
        };
        if windows().any(below) && confirm() {
            for window in windows() {
                if let Err(error) = window.raise(SWP_NOREDRAW | SWP_NOSENDCHANGING) {
                    tracing::warn!(%error, "restoring Island window order failed");
                }
            }
        }
    }

    fn raise_above_top_bars(&self, prefetched: Option<&[(HWND, RECT)]>) {
        // 单元测试（App::new(true)）不挂载前台监听，隔离宿主桌面上的真实顶栏进程。
        let (Some(d), Some(_)) = (&self.desktop, &self.foreground) else {
            return;
        };
        let owned;
        let bars = match prefetched {
            Some(bars) => bars,
            None => {
                owned = top_bar::windows(d);
                &owned
            }
        };
        if !bars.is_empty() {
            self.raise_if_below(
                |w| bars.iter().any(|&(bar, _)| w.below(bar)),
                || !top_bar::is_interacting(bars),
            );
        }
    }

    fn raise_above_taskbars(&self) {
        // 单元测试未挂载前台监听时隔离宿主桌面真实任务栏；仅停靠或拖动至任务栏槽位时提层。
        if self.desktop.is_none() || self.foreground.is_none() || !self.stage.watches_taskbar() {
            return;
        }
        let bars = taskbar::windows();
        if bars.is_empty() {
            return;
        }
        let windows = || {
            self.surfaces()
                .filter(|w| w.windows_visible && !w.stage.concealed())
                .flat_map(|w| [&w.render_window, &w.input_window])
                // SAFETY: 临时岛退场时输入窗已隐藏，两个 HWND 仍由 UI 线程持有。
                .filter(|w| unsafe { IsWindowVisible(w.0) }.as_bool())
        };
        if !windows().any(|w| bars.iter().any(|&bar| w.below(bar))) {
            return;
        }
        let flags = SWP_NOREDRAW | SWP_NOSENDCHANGING;
        // 精准插入最高遮挡任务栏的紧上方，保留任务栏之上的托盘溢出/右键菜单/置顶应用顺序。
        let anchor = taskbar::insert_after(&bars);
        let mut fallback = false;
        for window in windows() {
            if let Err(error) = window.raise_after(anchor, flags) {
                tracing::warn!(%error, "inserting Island above taskbar failed");
                fallback = true;
            }
        }
        if fallback || windows().any(|w| bars.iter().any(|&bar| w.below(bar))) {
            for window in windows() {
                if let Err(error) = window.raise(flags) {
                    tracing::warn!(%error, "restoring Island above taskbar failed");
                }
            }
        }
    }

    fn restore_topmost_if_ordinary(&self) {
        if self.foreground.is_none() || self.stage.concealed() {
            return;
        }
        let fg = keyboard::foreground_window();
        if fg.is_invalid() {
            return;
        }
        let (_, ordinary) = foreground::observe(fg, self.display.rect, self.stage.hide_policy());
        if ordinary {
            self.restore_topmost(fg);
        }
    }

    fn restore_topmost(&self, foreground: HWND) {
        self.raise_if_below(
            |w| w.below(foreground),
            || keyboard::foreground_window() == foreground,
        );
    }

    fn requested_monitor(&mut self, current: Option<HMONITOR>) -> Option<HMONITOR> {
        let blocked = self.transient.is_some()
            || self.captured.is_some()
            || self.stage.capturing()
            || self.stage.menu_open()
            || self.stage.navigating()
            || self.stage.arbiter().decision().expanded.is_some();
        self.tracker.target(
            current,
            blocked,
            || {
                self.stage
                    .frame()
                    .blobs
                    .iter()
                    .any(|b| matches!(b.id, BlobId::Expanded(_)))
            },
            cursor_position,
        )
    }

    fn follow_monitor(&mut self, now: Duration) -> Result<(), Error> {
        if let Some(target) = self.requested_monitor(Some(self.target))
            && let Ok(display) = Display::on(target)
        {
            // 光标频繁跨屏时复用同一份桌面快照，避免反复枚举设备和查询接口路径。
            if self
                .desktop
                .as_ref()
                .is_some_and(|d| d.contains(display.for_island(self.scale)))
            {
                self.apply_layout(target, display, None, now)?;
            } else {
                self.apply_display(target, display, now)?;
            }
        }
        Ok(())
    }

    fn environment(&mut self, msg: &MSG, now: Duration) -> Result<(), Error> {
        if let Some(w) = &self.taskbar {
            w.refresh();
        }
        let reason = msg.wParam.0 as u32;
        if reason == WM_POWERBROADCAST && msg.lParam.0 != 0 {
            self.display_off = msg.lParam.0 < 0;
        }
        if !self.testing() {
            match reduced_motion() {
                Ok(reduced) => self.stage.handle(Input::ReducedMotion(reduced), now),
                Err(error) => tracing::warn!(%error, "animation setting temporarily unavailable"),
            }
        }
        let previous = self.target;
        let current = Display::on(previous);
        // A temporarily unavailable mode or DPI does not retire a live HMONITOR.
        let attached = current.is_ok() || monitor_attached(previous);
        if !matches!(
            self.tracker.policy(),
            MonitorPolicy::Cursor | MonitorPolicy::Foreground
        ) || matches!(
            reason,
            WM_DISPLAYCHANGE | WM_WTSSESSION_CHANGE | WM_POWERBROADCAST
        ) {
            self.tracker.request();
        }
        let next = self
            .requested_monitor(attached.then_some(previous))
            .and_then(|target| Display::on(target).ok().map(|display| (target, display)));
        let (target, display) = match next {
            Some(next) => next,
            None => (previous, current?),
        };
        self.apply_display(target, display, now)?;
        let bars = self.sync_top_bars(now);
        if previous == target {
            self.sample_foreground_with(now, None, Some(&bars));
        }
        self.raise_above_top_bars(Some(&bars));
        self.raise_above_taskbars();
        self.restore_positions(reason)
    }

    fn restore_positions(&self, reason: u32) -> Result<(), Error> {
        if matches!(reason, WM_MOVE | WM_DISPLAYCHANGE) {
            let (rect, _) = self.window_bounds();
            if self.render_window.rect()? != rect {
                self.render_window.position(rect)?;
            }
            // 系统可能单独挪动弹窗。即使轮廓没变也要复位，沿用窗口内已有的命中区域。
            if let Some(target) = self.region.window_rect()
                && self.input_window.rect()? != target
            {
                self.input_window.position(target)?;
            }
        }
        Ok(())
    }

    fn messages(
        &mut self,
        rx: &mailbox::InputReceiver,
        start: Instant,
        dispatch: &mut impl FnMut(&mut Stage<TextLayouts>),
    ) -> Result<bool, Error> {
        if rx.quitting() {
            return Ok(false);
        }
        let was_concealed = self.stage.concealed();
        let mut inputs = std::mem::take(&mut self.inputs);
        rx.batch(&mut inputs)?;
        for input in inputs.drain(..) {
            if rx.quitting() {
                return Ok(false);
            }
            let now = start.elapsed();
            self.check_cursor_deadline(now)?;
            match input {
                Message::Input(Input::MonitorPolicy(policy)) => {
                    if let Err(error) = self.tracker.set_policy(policy, self.render_window.0) {
                        tracing::warn!(%error, "monitor policy subscription failed");
                    }
                }
                Message::Input(Input::Scale(scale)) => self.set_scale(scale, now)?,
                Message::Input(input @ (Input::AvoidCloseButtons(_) | Input::DockPosition(_))) => {
                    // 同批关闭再开启也要撤销旧订阅、重取当前窗口。
                    self.stage.handle(input, now);
                    self.sync_close_buttons(now, true);
                }
                Message::Input(Input::Hotkeys(config)) => {
                    self.configure_hotkeys(config, rx);
                }
                Message::Input(Input::Commands(plugin, generation, commands)) => {
                    if let Some(keys) = &mut self.hotkeys
                        && keys.commands(plugin, generation, commands)
                    {
                        let config = keys.bindings.clone();
                        self.configure_hotkeys(config, rx);
                    }
                }
                Message::Input(Input::ExpandCommand(id, generation, serial)) => {
                    if self
                        .hotkeys
                        .as_mut()
                        .is_some_and(|keys| keys.allow_expand(&id, generation, serial))
                    {
                        self.open_activity(id, false, now);
                    }
                }
                Message::ReserveHotkey(key, binding, reply) => {
                    let window = self.input_window.0;
                    let status = self
                        .hotkeys
                        .as_mut()
                        .map(|keys| {
                            let result = keys
                                .reserve(&key, binding, |id, k| Registration::new(window, id, k));
                            if matches!(result, HotkeyStatus::Conflict { .. }) {
                                rx.publish_conflict(key, result);
                            }
                            result
                        })
                        .ok_or(Error::Check("global hotkey registration unavailable"));
                    // 每个请求独占一个容量为 1 的应答槽；后台退出也不阻塞 UI。
                    let _ = reply.try_send(status);
                }
                Message::FinishHotkeys(config) => {
                    if let Some(config) = config {
                        self.configure_hotkeys(config, rx);
                    }
                    if let Some(keys) = &mut self.hotkeys {
                        keys.release_reservation();
                    }
                }
                Message::Input(Input::BeginNavigation) => self.begin_navigation(now)?,
                Message::Input(Input::HidePolicy(policy, _)) => {
                    if policy != *self.stage.hide_policy() {
                        self.apply_screenshot_hide(policy.screenshot);
                        self.sample_foreground(now, Some(policy));
                    }
                }
                Message::Input(other) => self.stage.handle(other, now),
            }
            self.sync_hook(now)?;
            self.follow_monitor(now)?;
        }
        self.inputs = inputs;
        let edge = self.stage.committed_dock_position().edge();
        let mut cursor_moved = false;
        let mut msg = MSG::default();
        for i in 0..=WINDOW_BATCH {
            if rx.quitting() {
                return Ok(false);
            }
            // 满批只再取 WM_QUIT，避免持续投递拖住退出；余下消息由 MWMO_INPUTAVAILABLE 唤醒。
            let filter = if i == WINDOW_BATCH { WM_QUIT } else { 0 };
            // 查空后线程可能被抢占，期间入队的取消操作须先于下一次长按或悬停展开判定。
            let checked_at = start.elapsed();
            // SAFETY: 只移除本线程即将处理的消息，MSG 在分发期间有效。
            if !unsafe { PeekMessageW(&mut msg, None, filter, filter, PM_REMOVE) }.as_bool() {
                // 满批仅查询了 WM_QUIT，下一批可能还有更早的指针或键盘消息。
                let through = if i == WINDOW_BATCH {
                    Duration::ZERO
                } else {
                    checked_at
                };
                self.stage.set_input_through(through);
                if let Some(t) = self.transient.as_mut() {
                    t.window.stage.set_input_through(through);
                }
                break;
            }
            if msg.message == WM_QUIT {
                return Ok(false);
            }
            let now = input_time(&msg, start);
            self.check_cursor_deadline(now)?;
            if let Some(refresh) = self.foreground.as_mut().and_then(|w| w.message(&msg)) {
                let bars = refresh.then(|| self.sync_top_bars(now));
                self.sample_foreground_with(now, None, bars.as_deref());
                // Explorer 重启和窗口切换时复核旧订阅，弥补任务栏没有发出 UIA 事件的情况。
                if refresh && let Some(w) = self.taskbar.as_ref().filter(|w| w.active()) {
                    w.refresh();
                }
            }
            if msg.hwnd == self.render_window.0 {
                if msg.message == close_buttons::CHANGED {
                    self.sync_close_buttons(now, false);
                }
                cursor_moved |= self.tracker.message(&msg);
                if msg.message == taskbar::CHANGED
                    && let Some(gaps) = self.taskbar.as_ref().and_then(taskbar::Watcher::take)
                {
                    self.gaps = gaps;
                    self.sync_taskbars(now);
                    if self.stage.watches_taskbar() {
                        if let Some(f) = &self.foreground {
                            f.sync_taskbar_hooks();
                        }
                        if self.windows_visible && !self.stage.concealed() {
                            self.raise_above_taskbars();
                        }
                    }
                }
                if msg.message == ENVIRONMENT {
                    if let Err(error) = self.environment(&msg, now) {
                        tracing::warn!(%error, "display transition deferred");
                    }
                    if matches!(msg.wParam.0 as u32, WM_DISPLAYCHANGE | WM_WTSSESSION_CHANGE) {
                        rx.notify_displays();
                    }
                }
            }
            if msg.message == CHECK_DEVICE
                && self.surfaces().any(|w| {
                    w.render_window.0 == msg.hwnd
                        && w.renderer
                            .as_ref()
                            .is_some_and(|r| !r.is_valid().unwrap_or(false))
                })
            {
                self.discard_renderer();
            }
            // 岛内点击不切换前台。主岛、临时岛和编辑框收到的新手势都优先于迟到的展开请求。
            if matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MOUSEWHEEL)
                && let Some(keys) = &mut self.hotkeys
            {
                keys.cancel_expand();
            }
            self.transient_message(&msg, now);
            if msg.hwnd == self.input_window.0 && msg.message == WM_HOTKEY {
                self.hotkey_message(&msg, now, rx)?;
                continue;
            }
            if msg.hwnd == self.input_window.0 && msg.message == EDITOR_CHANGED {
                if let Some(editor) = &mut self.editor
                    && editor.hwnd().0 as usize == msg.wParam.0
                {
                    editor.changed(&mut self.stage);
                }
                continue;
            }
            if self.editor.as_ref().is_some_and(|e| e.hwnd() == msg.hwnd) {
                self.editor_message(&msg, now)?;
                continue;
            }
            if (msg.hwnd == self.input_window.0
                || msg.hwnd.is_invalid() && msg.message == hook::MENU_KEY)
                && self.keyboard_message(&msg, now)?
            {
                continue;
            }
            if msg.hwnd == self.input_window.0
                || msg.hwnd.is_invalid()
                    && matches!(
                        msg.message,
                        hook::MOVE
                            | hook::DOWN
                            | hook::POINTER_INTERACTION
                            | hook::WINDOW_INTERACTION
                            | hook::HOST_FOREGROUND
                            | hook::INSTALLED
                    )
            {
                self.pointer_message(&msg, now)?;
            }
            // SAFETY: MSG came from this thread's queue.
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        let now = start.elapsed();
        if let Some(hook) = &self.hook {
            // Only the current activation can contribute a sample or an installation error.
            match hook.take_cursor_update() {
                Ok(sample) => cursor_moved |= sample,
                Err(error) => self.hook_failed(error, now)?,
            }
        }
        if cursor_moved && self.user_expanded() {
            self.sync_cursor(now)?;
        }
        self.check_cursor_deadline(now)?;
        self.stage.expire(now);
        if was_concealed && !self.stage.concealed() && self.windows_visible {
            self.restore_topmost_if_ordinary();
            self.raise_above_top_bars(None);
            self.raise_above_taskbars();
        }
        if let Some(t) = self.transient.as_mut() {
            t.window.stage.expire(now);
        }
        self.follow_monitor(now)?;
        self.sync_hook(now)?;
        let position = self.stage.committed_dock_position();
        if position.edge() != edge {
            self.sync_close_buttons(now, true);
        }
        let watching = self.stage.watches_taskbar();
        if let Some(w) = &self.taskbar {
            self.reservation.update(position, self.display);
            w.set_active(watching);
        }
        if let Some(f) = &self.foreground
            && f.set_watch_taskbar(watching)
        {
            self.raise_above_taskbars();
        }
        dispatch(&mut self.stage);
        Ok(!rx.quitting())
    }

    fn discard_renderer(&mut self) {
        if let Some(t) = &mut self.transient {
            t.window.discard_renderer();
        }
        self.renderer = None;
        self.burst = None;
        self.displayed = None;
        self.redraw = true;
    }

    fn configure_hotkeys(&mut self, config: Bindings, rx: &mailbox::InputReceiver) {
        if let Some(keys) = &mut self.hotkeys {
            let window = self.input_window.0;
            rx.publish_hotkey(keys.apply(config, |id, key| Registration::new(window, id, key)));
        }
    }

    fn hotkey_message(
        &mut self,
        msg: &MSG,
        now: Duration,
        rx: &mailbox::InputReceiver,
    ) -> Result<(), Error> {
        use keyboard::Target;
        let Some(keys) = &mut self.hotkeys else {
            return Ok(());
        };
        let Some((binding, target)) = keys.matched(msg) else {
            return Ok(());
        };
        if keyboard::intercepted(msg, |id| rx.capture_hotkey(id, binding)) {
            return Ok(());
        }
        let serial = keys.trigger(&target);
        match target {
            Target::Preferences => {
                self.stage.queue_command(StageEvent::Menu(
                    island_core::stage::MenuAction::Preferences(Default::default()),
                ));
                self.stage.handle(Input::EndNavigation, now);
                self.sync_hook(now)?;
            }
            Target::Pause => self.stage.queue_command(StageEvent::TogglePause),
            Target::Action {
                plugin,
                generation,
                id,
            } => self.stage.queue_command(StageEvent::Command {
                plugin,
                generation,
                id,
                serial,
            }),
            Target::Toggle(id) => {
                self.open_activity(id, true, now);
                self.sync_hook(now)?;
            }
        }
        Ok(())
    }

    fn open_activity(&mut self, id: ActivityId, toggle: bool, now: Duration) {
        if self.captured.is_none() {
            self.stage.handle(Input::OpenActivity(id, toggle), now);
        }
    }

    fn begin_navigation(&mut self, now: Duration) -> Result<(), Error> {
        if self.captured.is_some() || !self.stage.can_navigate() {
            return Ok(());
        }
        if !self.testing() && self.keyboard_focus.is_none() {
            self.set_windows_visible(true)?;
            let Some(focus) = KeyboardFocus::enter(self.input_window.0)? else {
                return Ok(());
            };
            self.keyboard_focus = Some(focus);
        }
        self.stage.handle(Input::BeginNavigation, now);
        self.sync_hook(now)
    }

    fn escape_only(&self) -> bool {
        self.stage.needs_escape() || self.stage.transient().is_some()
    }

    fn keyboard_message(&mut self, msg: &MSG, now: Duration) -> Result<bool, Error> {
        if msg.message == FOCUS_LOST {
            // 父窗移焦给 EDIT 也会收到失焦通知，按当前交互实际要求的焦点去重。
            let expected = self
                .editor
                .as_ref()
                .map_or(self.input_window.0, editor::Editor::hwnd);
            // SAFETY: 只读取本线程焦点，失效的异步通知不能结束后续交互。
            if self.keyboard_focus.is_some() && unsafe { GetFocus() } != expected {
                self.return_focus_after_press = false;
                self.stage.handle(Input::EndNavigation, now);
                self.sync_hook(now)?;
            }
            return Ok(true);
        }
        let escape_only = self.escape_only();
        let navigating = self.stage.navigating();
        if !navigating && !self.return_focus_after_press && !self.stage.menu_open() && !escape_only
        {
            return Ok(false);
        }
        let (key, up, modifiers) = if msg.message == hook::MENU_KEY {
            let Some((key, up)) = self.hook.as_ref().and_then(|h| h.take_menu_key(msg)) else {
                return Ok(true);
            };
            (key, up, HOT_KEY_MODIFIERS(0))
        } else if matches!(
            msg.message,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
        ) {
            // SAFETY: Read the modifier state corresponding to this dequeued key message.
            let down = |key: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(key.0)) < 0 };
            let mut modifiers = HOT_KEY_MODIFIERS(0);
            for (modifier, held) in [
                (MOD_SHIFT, down(VK_SHIFT)),
                (MOD_CONTROL, down(VK_CONTROL)),
                (MOD_ALT, down(VK_MENU) || msg.lParam.0 & (1 << 29) != 0),
                (MOD_WIN, down(VK_LWIN) || down(VK_RWIN)),
            ] {
                if held {
                    modifiers |= modifier;
                }
            }
            (
                VIRTUAL_KEY(msg.wParam.0 as u16),
                matches!(msg.message, WM_KEYUP | WM_SYSKEYUP),
                modifiers,
            )
        } else {
            return Ok(false);
        };
        if (navigating || self.return_focus_after_press)
            && key == VK_F4
            && modifiers == MOD_ALT
            && !up
        {
            // 即使同时捕获滑块或延后归还编辑焦点，也要先拦截 Alt+F4，DefWindowProc 会关闭常驻输入窗。
            let end = if navigating {
                Input::EndNavigation
            } else {
                Input::OutsideDown
            };
            self.return_focus_after_press = false;
            self.stage.handle(end, now);
            self.sync_hook(now)?;
            return Ok(true);
        }
        if escape_only && key != VK_ESCAPE || !navigating && !self.stage.menu_open() && !escape_only
        {
            return Ok(false);
        }
        // 抬起前按下修饰键不能让菜单或长按按钮卡在按下态。
        let modifiers = if up && matches!(key, VK_RETURN | VK_SPACE) {
            HOT_KEY_MODIFIERS(0)
        } else {
            modifiers
        };
        let Some(key) = keyboard::navigation_key(key, modifiers) else {
            return Ok(false);
        };
        let input = if up {
            if !matches!(key, NavigationKey::Enter | NavigationKey::Space) {
                return Ok(true);
            }
            Input::KeyUp(key)
        } else {
            if msg.lParam.0 & (1 << 30) != 0
                && matches!(
                    key,
                    NavigationKey::Enter
                        | NavigationKey::Space
                        | NavigationKey::Escape
                        | NavigationKey::ContextMenu
                        | NavigationKey::Preferences
                )
            {
                return Ok(true);
            }
            Input::Key(key)
        };
        self.stage.handle(input, now);
        self.sync_hook(now)?;
        Ok(true)
    }

    fn hook_failed(&mut self, error: Error, now: Duration) -> Result<(), Error> {
        tracing::warn!(%error, "outside interaction hook unavailable");
        self.hook = None;
        let pointer_popup =
            self.escape_only() || self.stage.menu_open() && !self.stage.navigating();
        if self.captured.is_some() {
            self.release_capture()?;
            self.stage.handle(Input::CaptureLost, now);
        }
        self.stage.handle(Input::CancelInteraction, now);
        self.sync_transient(now);
        self.sync_editor(now);
        self.keyboard_focus = None;
        self.return_focus_after_press = false;
        // 菜单或更多关闭后可退回普通钩子，普通钩子失败后不再为同一展开体逐帧重试。
        if !pointer_popup {
            self.unobserved_expansion = self.stage.reading_owner().cloned();
        }
        Ok(())
    }

    fn sync_hook(&mut self, now: Duration) -> Result<(), Error> {
        // 抢占也能在起拖前取消按下，不能等松手才恢复当前帧的命中区。
        if self.captured.is_some() && !self.stage.pointer_captured() {
            self.release_capture()?;
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        // 同一 UI 线程上的两个输入窗共用一代 Esc 与岛外按下监听。
        if self.stage.is_transient() {
            return Ok(());
        }
        self.sync_transient(now);
        let was_editing = self.editor.is_some();
        self.sync_editor(now);
        let menu = self.stage.menu_open();
        let navigating = self.stage.navigating();
        if self.captured.is_none() || navigating {
            self.return_focus_after_press = false;
        } else if was_editing && self.keyboard_focus.is_some() {
            // 编辑框外的按钮按下结束后再归还焦点。在按下期间切换前台会收到
            // WM_CANCELMODE，宿主的 CANCEL_PRESS 会把它当成取消并丢掉本次点击。
            self.return_focus_after_press = true;
        }
        if !self.return_focus_after_press
            && let Some(focus) = &mut self.keyboard_focus
        {
            focus.describe_button(self.stage.focused_button());
        }
        if !navigating
            && !self.return_focus_after_press
            && let Some(focus) = self.keyboard_focus.take()
        {
            if self.captured.is_some() {
                self.release_capture()?;
                self.stage.handle(Input::CaptureLost, now);
            }
            if self.stage.preferences_pending() {
                focus.allow_preferences();
            }
        }
        let escape_only = self.escape_only();
        let scope = if navigating || self.testing() {
            None
        } else if escape_only {
            Some(hook::KeyScope::Escape)
        } else if menu {
            Some(hook::KeyScope::Menu)
        } else {
            None
        };
        let interacting = menu || navigating || escape_only;
        let expanded = self.stage.reading_owner();
        // 编辑时以系统失焦为准，岛外的输入法候选窗和系统编辑菜单都不应被当成外点；
        // 结束编辑的按压期间仍占前台，等松手归还焦点后再启动岛外监听。
        // 单独显示 Alert 时，输入窗的移动和离开消息足以维护悬停。
        if self.stage.editing()
            || self.return_focus_after_press
            || !interacting && matches!(expanded, None | Some(Owner::Alert(_)))
        {
            self.hook = None;
            self.unobserved_expansion = None;
        } else if (interacting || expanded != self.unobserved_expansion.as_ref())
            && self.hook.as_ref().is_none_or(|h| h.key_scope() != scope)
        {
            self.unobserved_expansion = None;
            match hook::OutsideHook::start(scope, &mut self.menu_keys) {
                Ok(hook) => self.hook = Some(hook),
                Err(error) => self.hook_failed(error, now)?,
            }
        }
        if self.windows_visible
            && self.captured.is_none()
            && self.stage.menu_open() != self.region.has_menu()
        {
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        self.sync_reading_cursor(now)
    }

    fn user_expanded(&self) -> bool {
        // 更多与 Activity 展开体共用阅读保护区和移出到期复核。
        self.stage.more_open() || matches!(self.stage.reading_owner(), Some(Owner::Activity(_)))
    }

    fn needs_reading_cursor(&self) -> bool {
        !self.testing()
            && !self.stage.menu_open()
            && !self.stage.navigating()
            && !self.tracking_leave
            && self.captured.is_none()
            && !self.stage.capturing()
            && self.user_expanded()
    }

    fn sync_reading_cursor(&mut self, now: Duration) -> Result<(), Error> {
        let needed = self.needs_reading_cursor();
        let Some(hook) = &self.hook else {
            return Ok(());
        };
        if needed == hook.reading_cursor() {
            return Ok(());
        }
        hook.set_reading_cursor(needed);
        if needed {
            // Publish interest before sampling. Installation supplies one more sample
            // if the cursor moved before the worker's subscription was live.
            self.sync_cursor(now)?;
            if !self.needs_reading_cursor()
                && let Some(hook) = &self.hook
            {
                hook.set_reading_cursor(false);
            }
        }
        Ok(())
    }

    fn input_deadline(&self) -> Option<Duration> {
        self.surfaces()
            .filter_map(|w| w.stage.next_deadline())
            .min()
    }

    fn check_cursor_deadline(&mut self, now: Duration) -> Result<(), Error> {
        if !self.testing()
            && self.captured.is_none()
            && self.user_expanded()
            && self.stage.collapse_deadline().is_some_and(|at| at <= now)
        {
            self.sync_cursor(now)?;
            self.stage.expire(now);
            self.sync_hook(now)?;
        }
        Ok(())
    }

    fn track_leave(&mut self, inside: bool) -> Result<(), Error> {
        if inside != self.tracking_leave {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: if inside {
                    TME_LEAVE
                } else {
                    TME_CANCEL | TME_LEAVE
                },
                hwndTrack: self.input_window.0,
                ..Default::default()
            };
            // SAFETY: Register or cancel one leave notification on this thread's live HWND.
            unsafe { TrackMouseEvent(&mut track)? };
        }
        self.tracking_leave = inside;
        Ok(())
    }

    fn sync_cursor(&mut self, now: Duration) -> Result<(), Error> {
        if self.testing() || self.captured.is_some() {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.cursor_checked = now;
        }
        let screen = cursor_position();
        let inside = screen.is_some_and(|p| self.input_at(p));
        // 区域扫过静止指针或外窗捕获时，WindowFromPoint 命中不等于鼠标已进入。
        // 只在移动、按下或滚轮消息里订阅离开；在 WM_MOUSELEAVE 里重挂会立即再投，饿死帧循环。
        if !inside {
            self.track_leave(false)?;
        }
        let point = screen.map(|p| self.point(p)).filter(|&p| {
            // 无离开跟踪时只有阅读保护区还会收到后续移动。普通胶囊若凭位置恢复
            // 悬停，外窗接走下一次移动后按需单元会一直不归还；遮挡处也不能穿窗悬停。
            if inside {
                self.tracking_leave || self.user_expanded()
            } else {
                self.user_expanded() && !self.hits_island(p)
            }
        });
        self.stage.sample_pointer(point, now);
        Ok(())
    }

    fn input_at(&self, screen: POINT) -> bool {
        // SAFETY: WindowFromPoint only queries the topmost input window at this screen pixel.
        let hwnd = unsafe { WindowFromPoint(screen) };
        hwnd == self.input_window.0 || self.editor.as_ref().is_some_and(|e| e.hwnd() == hwnd)
    }

    fn hits_island(&self, p: Point) -> bool {
        self.stage.menu_contains(p) || self.stage.frame().hit(p).is_some()
    }

    fn pointer_motion(&mut self, screen: POINT, now: Duration, direct: bool) -> Result<(), Error> {
        let p = self.point(screen);
        if !self.testing() && self.captured.is_none() {
            let inside = self.input_at(screen);
            if !inside && self.hits_island(p) {
                // A covering HWND can receive the mouse while the global hook still reports moves.
                return self.sync_cursor(now);
            }
            if direct || !inside {
                self.track_leave(inside)?;
            }
        }
        // 全局钩子只带坐标，外窗拖动时也会收到。只有输入窗能确认这是一次自由移动。
        if direct || self.captured.is_some() || self.stage.menu_open() {
            self.stage.handle(Input::Move(p), now);
        } else {
            self.stage.sample_pointer(Some(p), now);
        }
        self.sync_hook(now)
    }

    fn outside_input(&self, msg: &MSG) -> Option<Input> {
        let hook = self.hook.as_ref()?;
        let screen = if msg.message == hook::DOWN {
            hook.take_down(msg)
        } else {
            hook.take_window_interaction(msg)
        }?;
        let inside = self
            .surfaces()
            .any(|w| w.input_at(screen) && w.hits_island(w.point(screen)));
        if msg.message != hook::DOWN
            && let Some(owner) = hook.foreground()
        {
            // 前台切换或 UIPI 未投递的岛外按下只取消本代交互。
            return (keyboard::foreground_window() != owner
                || !inside && msg.message == hook::POINTER_INTERACTION)
                .then_some(Input::Key(NavigationKey::Escape));
        }
        if inside {
            return None;
        }
        let expanded = &self.stage.arbiter().decision().expanded;
        let dismiss = msg.message == hook::DOWN
            || matches!(expanded, Some(Owner::Activity(_)))
                && !self.stage.keeps_user_expansion(self.point(screen));
        dismiss.then_some(Input::OutsideDown)
    }

    fn pointer_message(&mut self, msg: &MSG, now: Duration) -> Result<(), Error> {
        let was_captured = self.captured.is_some();
        let hwnd = self.input_window.0;
        let lp = msg.lParam.0;
        let mut point = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        let input = match msg.message {
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP => {
                // SAFETY: These messages carry signed client coordinates.
                unsafe {
                    ClientToScreen(hwnd, &mut point).ok()?;
                }
                let p = self.point(point);
                match msg.message {
                    // 从别的窗口按住移入时，岛没有收到按下消息。撤销停稳，保留岛内的捕获手势。
                    WM_MOUSEMOVE if !was_captured && msg.wParam.0 & MOUSE_BUTTONS != 0 => {
                        self.track_leave(false)?;
                        Input::Leave
                    }
                    WM_MOUSEMOVE => return self.pointer_motion(point, now, true),
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                        if self.captured.is_some() {
                            return Ok(());
                        }
                        // SAFETY: GetKeyState reads the Alt state for this queued mouse message.
                        let alt = unsafe { GetKeyState(i32::from(VK_MENU.0)) } < 0;
                        let gesture = if msg.message == WM_RBUTTONDOWN {
                            Gesture::Right
                        } else if alt {
                            Gesture::AltLeft
                        } else {
                            Gesture::Left
                        };
                        if self.hits_island(p) {
                            if !self.testing() {
                                // 点击可能是输入窗收到的第一条鼠标消息。
                                self.track_leave(true)?;
                                // SAFETY: Capture only an accepted press, on its own UI thread.
                                unsafe {
                                    SetCapture(hwnd);
                                }
                            }
                            self.captured = Some(gesture);
                        }
                        Input::Down(p, gesture)
                    }
                    _ => {
                        if !matches!(
                            (self.captured, msg.message),
                            (Some(Gesture::Left | Gesture::AltLeft), WM_LBUTTONUP)
                                | (Some(Gesture::Right), WM_RBUTTONUP)
                        ) {
                            return Ok(());
                        }
                        self.release_capture()?;
                        Input::Up(p)
                    }
                }
            }
            WM_MOUSELEAVE => {
                self.stage.cancel_dwell();
                self.tracking_leave = false;
                if !self.testing() {
                    return self.sync_cursor(now);
                }
                Input::Leave
            }
            WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEHWHEEL => {
                self.stage.cancel_dwell();
                return Ok(());
            }
            WM_MOUSEWHEEL => {
                // 滚轮可直接送达焦点窗口，哪怕不足一格也会刷新悬停；先核实指针归属。
                if !self.testing() && !was_captured {
                    if !self.input_at(point) {
                        self.stage.cancel_dwell();
                        return self.sync_cursor(now);
                    }
                    self.track_leave(true)?;
                }
                Input::Wheel {
                    point: self.point(point),
                    delta: (msg.wParam.0 >> 16) as i16 as i32,
                }
            }
            CANCEL_PRESS => {
                // Ignore the acknowledgment of our own ReleaseCapture, or an old
                // loss already followed by a new capture on this HWND.
                if self.captured.is_none() {
                    if msg.wParam.0 == WM_CANCELMODE as usize && self.stage.navigating() {
                        self.stage.handle(Input::CaptureLost, now);
                        self.sync_hook(now)?;
                    }
                    return Ok(());
                }
                // SAFETY: GetCapture queries this UI thread's capture owner.
                if msg.wParam.0 == WM_CAPTURECHANGED as usize && unsafe { GetCapture() } == hwnd {
                    return Ok(());
                }
                self.release_capture()?;
                Input::CaptureLost
            }
            hook::MOVE if !self.testing() => {
                let Some(p) = self.hook.as_ref().and_then(|h| h.take_move(msg)) else {
                    return Ok(());
                };
                return self.pointer_motion(p, now, false);
            }
            hook::HOST_FOREGROUND | hook::INSTALLED
                if self
                    .hook
                    .as_ref()
                    .is_some_and(|hook| hook.foreground_changed(msg, self.input_window.0)) =>
            {
                Input::Key(NavigationKey::Escape)
            }
            hook::DOWN | hook::POINTER_INTERACTION | hook::WINDOW_INTERACTION
                if !self.testing() =>
            {
                let Some(input) = self.outside_input(msg) else {
                    return Ok(());
                };
                input
            }
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::OUTSIDE_DOWN if self.test => Input::OutsideDown,
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::WORK_WIDTH if self.test => {
                let mut v = self.display.viewport();
                if msg.wParam.0 > 0 {
                    let width = (msg.wParam.0 as f32).min(v.work.width);
                    v.work.x += (v.work.width - width) * 0.5;
                    v.work.width = width;
                }
                Input::Viewport(v)
            }
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            probe::REDUCED_MOTION if self.test => Input::ReducedMotion(msg.wParam.0 != 0),
            _ => return Ok(()),
        };
        let outside_down = matches!(input, Input::OutsideDown);
        self.stage.handle(input, now);
        if outside_down {
            if let Some(keys) = &mut self.hotkeys {
                keys.cancel_expand();
            }
            // 一次操作可能同时投递按下和窗口事件，退役本代监听，避免影响下一次交互。
            self.hook = None;
            if self.captured.is_some() && !self.stage.capturing() {
                self.release_capture()?;
            }
        }
        if was_captured && self.captured.is_none() {
            self.update_region()?;
            self.sync_cursor(now)?;
        }
        self.follow_monitor(now)?;
        self.sync_hook(now)
    }

    fn advance(&mut self, dt: f32, now: Duration) -> Result<bool, Error> {
        self.check_cursor_deadline(now)?;
        let mut changed = self.stage.advance(dt, now);
        let previous = self.target;
        self.follow_monitor(now)?;
        self.sync_hook(now)?;
        if previous != self.target {
            // The last collapse frame can release a deferred move. Consume its new
            // geometry in this draw without advancing the springs a second time.
            changed |= self.stage.advance(0., now);
        }
        Ok(changed)
    }

    fn release_capture(&mut self) -> Result<(), Error> {
        self.captured = None;
        // SAFETY: Do not release another window's capture.
        unsafe {
            if GetCapture() == self.input_window.0 {
                ReleaseCapture()?;
            }
        }
        Ok(())
    }

    fn update_region(&mut self) -> Result<bool, Error> {
        Ok(self.region.update_with_menu(
            &self.input_window,
            self.display,
            self.desktop.as_ref(),
            self.stage.frame(),
            self.stage.menu().map(|m| m.hit_contour()),
            self.stage.top_bar_slot(),
        )?)
    }

    fn needs_windows(&self) -> bool {
        if self.stage.concealed() {
            self.windows_visible && !self.stage.is_settled()
        } else {
            !self.stage.frame().blobs.is_empty() || !self.stage.is_settled()
        }
    }

    fn needs_draw(&self, changed: bool) -> bool {
        // A reveal can be dismissed after SW_SHOWNA but before the first visible Blob.
        changed
            || self.redraw
            || self.needs_windows() != self.windows_visible
            || self.renderer.is_none() && !self.stage.frame().blobs.is_empty()
    }

    fn needs_clock(&self) -> bool {
        !self.stage.is_settled()
            || self.stage.has_pending_hover()
            || (self.renderer.is_none() || self.redraw) && !self.stage.frame().blobs.is_empty()
    }

    fn set_windows_visible(&mut self, visible: bool) -> Result<(), Error> {
        if self.windows_visible == visible {
            return Ok(());
        }
        if visible {
            // Before the first compositor tick the input HWND must not consume
            // the work area or reuse a contour from before an occluded sleep.
            self.region
                .update(&self.input_window, self.display, &Frame::default())?;
            self.render_window.visible(true);
            if !self.testing() {
                self.input_window.visible(true);
            }
            self.redraw = true;
        } else {
            self.release_capture()?;
            self.input_window.visible(false);
            self.render_window.visible(false);
            self.track_leave(false)?;
        }
        self.windows_visible = visible;
        if visible {
            self.restore_topmost_if_ordinary();
            self.raise_above_top_bars(None);
            self.raise_above_taskbars();
        }
        Ok(())
    }

    fn settle_occluded_hidden(&mut self) -> bool {
        if !self.stage.concealed() {
            return false;
        }
        self.stage.settle_occluded_hidden();
        self.redraw = true;
        true
    }

    fn draw(&mut self, overlay: bool, now: Duration) -> Result<(), Error> {
        let _span = tracing::trace_span!("frame").entered();

        let has_blobs = !self.stage.frame().blobs.is_empty();
        let show = self.needs_windows();
        let visibility_changed = show != self.windows_visible;
        self.set_windows_visible(show)?;
        if self.renderer.is_none() && has_blobs {
            self.renderer = Some(Renderer::new(
                self.render_window.0,
                self.display.scale,
                self.layouts.clone(),
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                self.test,
            )?);
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.draw_desktop(
                &self.stage,
                overlay.then_some(&self.stats),
                self.desktop.as_ref(),
            )?;
        }
        let region_changed = self.captured.is_none() && self.update_region()?;
        // 输入窗随交互轮廓移动后，按新的客户区原点重新放置分层编辑子窗。
        if region_changed && self.editor.is_some() {
            self.sync_editor(now);
        }
        if region_changed || visibility_changed {
            self.sync_cursor(now)?;
            self.sync_reading_cursor(now)?;
        }
        self.redraw = false;
        if has_blobs {
            self.stats.frame += 1;
        }
        Ok(())
    }

    fn present(
        &mut self,
        changed: bool,
        overlay: bool,
        now: Duration,
        retry: &mut DeviceRetry,
    ) -> Result<(), Error> {
        if !self.needs_draw(changed) {
            return Ok(());
        }
        match self.draw(overlay, now) {
            Err(Error::Windows(e)) if device_loss(&e) => {
                retry.fail(
                    Instant::now(),
                    Duration::from_secs_f64(1. / f64::from(self.display.hz)),
                );
                Ok(())
            }
            result => result,
        }
    }

    fn sample_display(&mut self) {
        let Some(r) = &self.renderer else { return };
        let Some((chain, submitted)) = r.submitted().ok().flatten() else {
            self.burst = None;
            self.displayed = None;
            return;
        };
        if self.burst.is_none_or(|(i, _)| i != chain) {
            self.burst = Some((chain, submitted));
            self.displayed = None;
        }
        let (_, start) = self.burst.expect("current burst has a swap chain");
        match r.statistics() {
            Ok(Some((_, s))) if (1..1 << 31).contains(&s.PresentCount.wrapping_sub(start)) => {
                let current = (s.PresentCount, s.PresentRefreshCount);
                if let Some(previous) = self.displayed.replace(current) {
                    record_display(&mut self.stats.displayed, previous, current);
                }
            }
            Err(e) => {
                self.displayed = None;
                if e.code() != DXGI_ERROR_FRAME_STATISTICS_DISJOINT {
                    self.stats.displayed = None;
                }
            }
            _ => {}
        }
    }
}

fn record_display(
    total: &mut Option<DisplayCounts>,
    (last_id, last_refresh): (u32, u32),
    (id, refresh): (u32, u32),
) {
    let p = id.wrapping_sub(last_id);
    let r = refresh.wrapping_sub(last_refresh);
    if (p == 0 && r == 0) || p >= 1 << 31 || r >= 1 << 31 {
        return;
    }
    let total = total.get_or_insert_default();
    total.presents += u64::from(p);
    total.refreshes += u64::from(r);
    total.misses += u64::from(r.saturating_sub(p));
    total.skipped += u64::from(p.saturating_sub(r));
}

#[derive(Default)]
struct DeviceRetry {
    deadline: Option<Instant>,
    delay: Duration,
}

impl DeviceRetry {
    fn fail(&mut self, now: Instant, frame_interval: Duration) {
        self.delay = (self.delay * 2)
            .max(frame_interval)
            .min(Duration::from_secs(1));
        self.deadline = Some(now + self.delay);
    }
    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn wait(wake: &OwnedHandle, timeout: Option<Duration>) -> Result<(), Error> {
    let ms = timeout.map_or(INFINITE, |d| {
        d.as_nanos()
            .div_ceil(1_000_000)
            .min(u128::from(INFINITE - 1)) as u32
    });
    // SAFETY: The shared event stays live across this wait. A producer sets it
    // after enqueueing input, so entering the idle wait cannot lose a snapshot.
    let status = unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&[HANDLE(wake.as_raw_handle())]),
            ms,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    };
    #[cfg(test)]
    tests::record_wait(timeout, status);
    if status == WAIT_FAILED {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;

impl Options<'_> {
    fn probing(&self) -> bool {
        std::cfg_select! {
            any(test, debug_assertions, feature = "dev-tools") => self.probe.is_some(),
            _ => false,
        }
    }
}

pub fn run<F: FnMut(StageEvent)>(
    options: Options<'_>,
    connect: impl FnOnce(InputSender) -> Result<F, Error>,
) -> Result<(), Error> {
    let _desktop = init_desktop()?;
    let mut app = App::new(options.probing())?;
    if !cfg!(test) && !options.probing() {
        let desktop = Desktop::load(app.target, app.display, app.scale)?;
        app.apply_layout(app.target, app.display, Some(desktop), Duration::ZERO)?;
        app.taskbar = taskbar::Watcher::start(app.render_window.0)
            .map_err(|error| {
                tracing::warn!(%error, "taskbar detection unavailable");
            })
            .ok();
        let foreground = foreground::Watcher::start()?;
        foreground.record_island_windows(app.render_window.0, app.input_window.0);
        app.foreground = Some(foreground);
        let bars = app.sync_top_bars(Duration::ZERO);
        app.sample_foreground_with(Duration::ZERO, None, Some(&bars));
    }
    run_app(app, options, connect)
}

fn run_app<F: FnMut(StageEvent)>(
    mut app: App,
    mut options: Options<'_>,
    connect: impl FnOnce(InputSender) -> Result<F, Error>,
) -> Result<(), Error> {
    let probing = options.probing();
    let (mut out, receiver) = mailbox::channel(&app.monitor_point)?;
    let register_hotkey = std::cfg_select! {
        test => false,
        any(debug_assertions, feature = "dev-tools") => !options.skip_global_hotkey && !probing,
        _ => true,
    };
    if register_hotkey {
        out.hotkey_input = app.input_window.0.0 as u64;
        app.hotkeys = Some(Hotkeys::default());
    }
    let mut events = connect(out)?;
    // On every exit unblock producers before the event sink joins its workers.
    let rx = receiver;
    let mut dispatch = |stage: &mut Stage<TextLayouts>| {
        stage.drain_events().for_each(&mut events);
        let changes = stage.drain_presentations();
        if let Some(notify) = &mut options.presentations {
            for (id, presentation) in changes {
                notify(id, presentation);
            }
        }
    };
    // 插件可以先于 UI 循环创建时钟；整场会话共用原点，排队时间也计入进度。
    let start = island_core::clock::epoch();
    let mut previous = None;
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    let mut offscreen = false;
    let mut retry = DeviceRetry::default();
    loop {
        if !app.messages(&rx, start, &mut dispatch)? {
            break;
        }
        if app
            .surfaces()
            .all(|w| w.stage.frame().blobs.is_empty() && w.stage.is_settled())
        {
            retry.reset();
        } else if let Some(deadline) = retry.deadline
            && let Some(delay) = deadline.checked_duration_since(Instant::now())
        {
            let input = app
                .input_deadline()
                .map(|t| t.saturating_sub(start.elapsed()));
            wait(rx.event(), Some(input.map_or(delay, |d| d.min(delay))))?;
            continue;
        }
        if app.needs_windows() {
            app.set_windows_visible(true)?;
        }
        if let Some(t) = &mut app.transient
            && t.window.needs_windows()
            && let Err(error) = t.window.set_windows_visible(true)
        {
            app.transient_failed(error, start.elapsed());
            dispatch(&mut app.stage);
        }
        // 直切文字等单帧更新不需要动画时钟，熄屏时也要留到亮屏再提交。
        if (!probing && app.display_off) || app.surfaces().any(App::needs_clock) {
            let status = if app.display_off {
                0
            } else {
                wait_for_frame(app.display.hz)
            };
            if !app.messages(&rx, start, &mut dispatch)? {
                break;
            }
            // Win10 要在消费消息后再判断熄屏，避免错过刚到达的亮屏通知。
            if app.display_off || status == STATUS_GRAPHICS_PRESENT_OCCLUDED.0 as u32 {
                #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
                if probing {
                    if !offscreen {
                        println!("capture clock: compositor occluded; paced GPU readback");
                        offscreen = true;
                    }
                    std::thread::sleep(Duration::from_secs_f64(1. / f64::from(app.display.hz)));
                }
                // 熄屏覆盖所有窗口，主岛已隐藏时也不能让临时岛单独空转。
                if !probing && (app.display_off || !app.settle_occluded_hidden()) {
                    previous = None;
                    app.stage.suspend_sampling();
                    if let Some(t) = &mut app.transient {
                        t.window.stage.suspend_sampling();
                        app.sync_transient(start.elapsed());
                    }
                    dispatch(&mut app.stage);
                    wait(
                        rx.event(),
                        app.input_deadline()
                            .map(|t| t.saturating_sub(start.elapsed())),
                    )?;
                    continue;
                }
            } else if status == WAIT_FAILED.0 {
                return Err(windows::core::Error::from_thread().into());
            } else if status != 0
                && !matches!(
                    NTSTATUS(status as i32),
                    STATUS_GRAPHICS_PRESENT_UNOCCLUDED | STATUS_GRAPHICS_PRESENT_MODE_CHANGED
                )
            {
                return Err(windows::core::Error::from_hresult(
                    NTSTATUS(status as i32).to_hresult(),
                )
                .into());
            }
        }
        let now = Instant::now();
        let elapsed = previous.map_or(Duration::ZERO, |last| now.duration_since(last));
        let moving = !app.stage.is_settled();
        if moving && (options.stats || probing) {
            app.sample_display();
        }
        if moving && !elapsed.is_zero() {
            let dt = elapsed.as_secs_f32();
            app.stats.interval_ms = dt * 1000.;
            app.stats.fps = 1. / dt;
            app.stats.dropped += (dt * app.display.hz as f32).round().max(1.) as u64 - 1;
        }
        let at = start.elapsed();
        let dt = elapsed.as_secs_f32();
        let changed = app.advance(dt, at)?;
        retry.deadline = None;
        app.present(changed, options.stats, at, &mut retry)?;
        if retry.deadline.is_none()
            && let Some(t) = &mut app.transient
        {
            let w = &mut t.window;
            if let Err(error) = w
                .advance(dt, at)
                .and_then(|changed| w.present(changed, false, at, &mut retry))
            {
                app.transient_failed(error, at);
            }
            app.sync_hook(at)?;
            if app.transient.is_none() {
                app.follow_monitor(at)?;
            }
        }
        dispatch(&mut app.stage);
        if retry.deadline.is_some() {
            app.discard_renderer();
            continue;
        }
        retry.reset();
        #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
        if let Some(p) = &mut options.probe
            && p.observe(Sample {
                stage: &app.stage,
                renderer: app.renderer.as_ref(),
                display: app.display,
                input: app.input_window.0,
                stats: &app.stats,
                now: start.elapsed(),
            })?
        {
            break;
        }
        previous = Some(now);
        if !app.surfaces().any(App::needs_clock) {
            previous = None;
            app.burst = None;
            app.displayed = None;
            let deadline = app.input_deadline();
            #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
            let deadline = deadline
                .into_iter()
                .chain(options.probe.as_ref().and_then(|p| p.deadline()))
                .min();
            wait(
                rx.event(),
                deadline.map(|t| t.saturating_sub(start.elapsed())),
            )?;
        }
    }
    drop(rx);
    drop(app);
    drop(events);
    Ok(())
}
