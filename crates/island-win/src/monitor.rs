//! Dock 目标显示器的事件源。
use crate::{
    Error,
    native::{Desktop, primary_monitor},
};
use island_core::MonitorPolicy;
use std::{
    cell::OnceCell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Devices::HumanInterfaceDevice::{HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC},
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::Threading::GetCurrentThreadId,
        UI::{Accessibility::*, Input::*, WindowsAndMessaging::*},
    },
    core::Owned,
};

const FOREGROUND_CHANGED: u32 = WM_APP + 15;

thread_local! {
    static DESTINATION: OnceCell<(HWND, Arc<ForegroundWake>)> = const { OnceCell::new() };
}

fn foreground_hook(event: u32) -> Result<Owned<HWINEVENTHOOK>, Error> {
    // SAFETY: OUTOFCONTEXT runs the static callback on this worker. Owned unhooks here.
    let hook = unsafe {
        SetWinEventHook(
            event,
            event,
            None,
            Some(win_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        return Err(Error::Check("SetWinEventHook failed for display tracking"));
    }
    // SAFETY: This successful registration transfers its unique hook to Owned.
    Ok(unsafe { Owned::new(hook) })
}

// SAFETY: USER32 calls this static procedure on the thread that installed the hooks.
unsafe extern "system" fn win_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if foreground_event(event, hwnd, object, child, || {
        // SAFETY: Both queries compare opaque handles without messaging their owners.
        unsafe { GetForegroundWindow() == hwnd && GetAncestor(hwnd, GA_ROOT) == hwnd }
    }) {
        DESTINATION.with(|destination| {
            if let Some((hwnd, wake)) = destination.get() {
                wake.post(*hwnd);
            }
        });
    }
}

fn foreground_event(
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    current_root: impl FnOnce() -> bool,
) -> bool {
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return false;
    }
    match event {
        // Activation may already have changed again. The UI samples the live foreground.
        EVENT_SYSTEM_FOREGROUND => true,
        EVENT_SYSTEM_MOVESIZEEND | EVENT_OBJECT_LOCATIONCHANGE => {
            !hwnd.is_invalid() && current_root()
        }
        _ => false,
    }
}

struct ForegroundWake {
    generation: usize,
    pending: AtomicBool,
    stopping: AtomicBool,
}

impl ForegroundWake {
    fn post(&self, dest: HWND) {
        if self.stopping.load(Ordering::Acquire) || self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let generation = WPARAM(self.generation);
        // SAFETY: The UI retains dest until the worker joins. Only a generation ID is posted.
        if unsafe { PostMessageW(Some(dest), FOREGROUND_CHANGED, generation, LPARAM(0)) }.is_err() {
            self.pending.store(false, Ordering::Release);
        }
    }
}

struct ForegroundEvents {
    wake: Arc<ForegroundWake>,
    id: u32,
    thread: Option<thread::JoinHandle<Result<(), Error>>>,
}

impl ForegroundEvents {
    fn new(hwnd: HWND) -> Result<Self, Error> {
        static NEXT_GENERATION: AtomicUsize = AtomicUsize::new(1);
        let generation = NEXT_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Check("foreground monitor generation IDs exhausted"))?;
        let wake = Arc::new(ForegroundWake {
            generation,
            pending: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        let worker_wake = Arc::clone(&wake);
        let dest = hwnd.0 as usize;
        let (ready, started) = mpsc::channel();
        #[cfg(test)]
        // SAFETY: The fixture retains its UI desktop until the worker has joined.
        let desktop = unsafe {
            windows::Win32::System::StationsAndDesktops::GetThreadDesktop(GetCurrentThreadId())?
        }
        .0 as usize;
        let thread = thread::Builder::new()
            .name("Island foreground monitor".into())
            .spawn(move || {
                #[cfg(test)]
                {
                    use windows::Win32::System::StationsAndDesktops::{HDESK, SetThreadDesktop};
                    // SAFETY: Select the UI fixture's desktop before creating this worker's queue.
                    unsafe { SetThreadDesktop(HDESK(desktop as *mut _))? };
                }
                DESTINATION.with(|cell| {
                    cell.get_or_init(|| (HWND(dest as *mut _), Arc::clone(&worker_wake)));
                });
                let _hooks = [
                    foreground_hook(EVENT_SYSTEM_FOREGROUND)?,
                    foreground_hook(EVENT_SYSTEM_MOVESIZEEND)?,
                    foreground_hook(EVENT_OBJECT_LOCATIONCHANGE)?,
                ];
                let mut msg = MSG::default();
                // SAFETY: Publish the ID only after creating the worker's queue and installing
                // all hooks. The worker owns no HWND and only posts asynchronously to the UI.
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    if ready.send(GetCurrentThreadId()).is_ok() {
                        while !worker_wake.stopping.load(Ordering::Acquire)
                            && GetMessageW(&mut msg, None, 0, 0).0 > 0
                        {
                            DispatchMessageW(&msg);
                        }
                    }
                }
                Ok(())
            })?;
        let Ok(id) = started.recv() else {
            thread
                .join()
                .map_err(|_| Error::Check("foreground monitor thread panicked"))??;
            return Err(Error::Check("foreground monitor failed to start"));
        };
        Ok(Self {
            wake,
            id,
            thread: Some(thread),
        })
    }

    fn take(&self, msg: &MSG) -> bool {
        msg.wParam.0 == self.wake.generation && self.wake.pending.swap(false, Ordering::AcqRel)
    }
}

impl Drop for ForegroundEvents {
    fn drop(&mut self) {
        // If a full queue rejects WM_QUIT, its next message also ends the pump.
        self.wake.stopping.store(true, Ordering::Release);
        // SAFETY: Startup confirmed the queue. WM_QUIT wakes an idle GetMessageW.
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct RawMouse;

impl RawMouse {
    fn register(target: HWND, flags: RAWINPUTDEVICE_FLAGS) -> windows::core::Result<()> {
        let device = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: flags,
            hwndTarget: target,
        };
        // SAFETY: USER32 copies the mouse descriptor. REMOVE requires a null target.
        unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
    }

    fn new(target: HWND) -> windows::core::Result<Self> {
        Self::register(target, RIDEV_INPUTSINK)?;
        Ok(Self)
    }

    fn moved(&self, input: HRAWINPUT) -> bool {
        let mut packet = RAWINPUT::default();
        let mut bytes = size_of::<RAWINPUT>() as u32;
        // SAFETY: The pump still owns this WM_INPUT. The aligned stack buffer fits
        // a mouse packet, and we read the union only after checking size and type.
        unsafe {
            let read = GetRawInputData(
                input,
                RID_INPUT,
                Some((&raw mut packet).cast()),
                &mut bytes,
                size_of::<RAWINPUTHEADER>() as u32,
            );
            read == size_of::<RAWINPUT>() as u32
                && packet.header.dwType == RIM_TYPEMOUSE.0
                && mouse_motion(packet.data.mouse)
        }
    }
}

fn mouse_motion(mouse: RAWMOUSE) -> bool {
    mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 || mouse.lLastX != 0 || mouse.lLastY != 0
}

impl Drop for RawMouse {
    fn drop(&mut self) {
        if let Err(error) = Self::register(HWND::default(), RIDEV_REMOVE) {
            tracing::warn!(%error, "failed to remove raw mouse registration");
        }
    }
}

#[derive(Default)]
enum Source {
    #[default]
    Primary,
    Monitor(u32),
    Cursor(RawMouse),
    Foreground(ForegroundEvents),
}

#[derive(Default)]
pub(crate) struct Tracker {
    source: Source,
    selection: Selection,
}

impl Tracker {
    pub fn policy(&self) -> MonitorPolicy {
        match self.source {
            Source::Primary => MonitorPolicy::Primary,
            Source::Monitor(id) => MonitorPolicy::Monitor(id),
            Source::Cursor(_) => MonitorPolicy::Cursor,
            Source::Foreground(_) => MonitorPolicy::Foreground,
        }
    }

    pub fn set_policy(&mut self, policy: MonitorPolicy, hwnd: HWND) -> Result<(), Error> {
        if self.policy() != policy {
            self.source = match policy {
                MonitorPolicy::Primary => Source::Primary,
                MonitorPolicy::Monitor(id) => Source::Monitor(id),
                MonitorPolicy::Cursor => Source::Cursor(RawMouse::new(hwnd)?),
                MonitorPolicy::Foreground => Source::Foreground(ForegroundEvents::new(hwnd)?),
            };
            self.request();
        }
        Ok(())
    }

    /// Called only for the tracking HWND, before DispatchMessage cleans up WM_INPUT.
    /// Returns true for cursor motion so the reading protection area can also be sampled.
    pub fn message(&mut self, msg: &MSG) -> bool {
        match (&self.source, msg.message) {
            (Source::Cursor(mouse), WM_INPUT) if mouse.moved(HRAWINPUT(msg.lParam.0 as *mut _)) => {
                self.request();
                true
            }
            (Source::Foreground(events), FOREGROUND_CHANGED) if events.take(msg) => {
                self.request();
                false
            }
            _ => false,
        }
    }

    pub fn request(&mut self) {
        self.selection.pending = true;
    }

    pub fn target(
        &mut self,
        current: Option<HMONITOR>,
        blocked: bool,
        has_expanded_blob: impl FnOnce() -> bool,
        cursor: impl FnOnce() -> Option<POINT>,
    ) -> Option<HMONITOR> {
        let policy = self.policy();
        self.selection
            .next(policy, current, blocked, has_expanded_blob, |p| {
                sample(p, cursor)
            })
    }
}

#[derive(Default)]
struct Selection {
    pending: bool,
}

impl Selection {
    /// None means the last target has disappeared. While pinned, remember only
    /// the need to resample; even the last event's HMONITOR may already be stale.
    fn next(
        &mut self,
        policy: MonitorPolicy,
        current: Option<HMONITOR>,
        interacting: bool,
        has_expanded_blob: impl FnOnce() -> bool,
        sample: impl FnOnce(MonitorPolicy) -> Option<HMONITOR>,
    ) -> Option<HMONITOR> {
        let following = matches!(policy, MonitorPolicy::Cursor | MonitorPolicy::Foreground);
        if current.is_none() {
            // 拔屏先回主屏；即使光标和前台都没变，也要在解除固定后按策略重采样一次。
            self.pending = following;
            return sample(if following {
                MonitorPolicy::Primary
            } else {
                policy
            });
        }
        if following && interacting {
            self.pending = true;
            return None;
        }
        if !self.pending || following && has_expanded_blob() {
            return None;
        }
        self.pending = false;
        sample(policy).filter(|&target| Some(target) != current)
    }
}

fn sample(policy: MonitorPolicy, cursor: impl FnOnce() -> Option<POINT>) -> Option<HMONITOR> {
    let monitor = match policy {
        MonitorPolicy::Primary => primary_monitor(),
        MonitorPolicy::Monitor(id) => Desktop::monitor_for_id(id).unwrap_or_else(primary_monitor),
        MonitorPolicy::Cursor => {
            let p = cursor()?;
            // SAFETY: The sampled cursor is a physical screen point on this PMv2 thread.
            unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) }
        }
        MonitorPolicy::Foreground => {
            // SAFETY: The HWND is opaque and may disappear between these queries.
            let hwnd = unsafe { GetForegroundWindow() };
            #[cfg(test)]
            tests::record_foreground(hwnd);
            external_window(hwnd)?;
            // SAFETY: USER32 chooses the nearest monitor even for an offscreen window.
            // Recheck activation after the visibility and geometry queries.
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            // SAFETY: Compare opaque HWND identities on the same input desktop.
            (unsafe { GetForegroundWindow() } == hwnd).then_some(monitor)?
        }
    };
    (!monitor.is_invalid()).then_some(monitor)
}

fn shell_class(class: &[u16]) -> bool {
    [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "MultitaskingViewFrame",
    ]
    .iter()
    .any(|name| class.iter().copied().eq(name.encode_utf16()))
}

fn visible_top_level(style: WINDOW_STYLE) -> bool {
    style.contains(WS_VISIBLE) && (style & (WS_MINIMIZE | WS_CHILD)).0 == 0
}

/// 窗口跟随和隐藏策略共用同一次顶层窗口检查及其进程身份。
pub(super) fn external_window(hwnd: HWND) -> Option<(u32, WINDOWINFO)> {
    visible_window(hwnd).filter(|(pid, _)| *pid != std::process::id())
}

pub(super) fn visible_window(hwnd: HWND) -> Option<(u32, WINDOWINFO)> {
    let mut info = WINDOWINFO {
        cbSize: size_of::<WINDOWINFO>() as u32,
        ..Default::default()
    };
    let mut pid = 0;
    let mut class = [0; 256];
    let mut cloaked = 0u32;
    // SAFETY: USER32 and DWM write only to our sized stack buffers; failed queries
    // (e.g. an HWND destroyed after activation) do not produce a candidate.
    unsafe {
        if hwnd.is_invalid()
            || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
            || pid == 0
            || GetWindowInfo(hwnd, &mut info).is_err()
            || !visible_top_level(info.dwStyle)
            || GetAncestor(hwnd, GA_ROOT) != hwnd
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
        {
            return None;
        }
        let len = GetClassNameW(hwnd, &mut class) as usize;
        if len == 0
            || shell_class(&class[..len])
            || DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            )
            .is_err()
            || cloaked != 0
        {
            return None;
        }
    }
    Some((pid, info))
}

#[cfg(test)]
#[path = "app/tests/monitor_events.rs"]
pub(super) mod tests;
