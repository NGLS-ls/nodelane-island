mod compat;
mod desktop;
pub use compat::FONTS;
pub(crate) use compat::{CLOCK, wait_for_frame};
pub use desktop::attached_monitors;
pub(crate) use desktop::{Desktop, Projection};
use island_core::{
    IslandScale,
    geometry::{Point, Viewport},
    view::Rect,
};
use std::{marker::PhantomData, mem::size_of};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::*, LibraryLoader::GetModuleHandleW, Power::*, RemoteDesktop::*,
            SystemServices::GUID_SESSION_DISPLAY_STATUS,
        },
        UI::{HiDpi::*, Input::Ime::ImmAssociateContext, WindowsAndMessaging::*},
    },
    core::{Error, PCWSTR, Result, w},
};

pub(crate) const ENVIRONMENT: u32 = WM_APP + 1;
pub(crate) const CHECK_DEVICE: u32 = WM_APP + 5;
pub(crate) const FOCUS_LOST: u32 = WM_APP + 19;
pub(crate) const EDITOR_CHANGED: u32 = WM_APP + 22;
const CLASS: PCWSTR = w!("Island.Blob");
const NON_RUDE_HWND: PCWSTR = w!("NonRudeHWND");
const BASE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0);

pub struct Apartment(PhantomData<*const ()>);

impl Apartment {
    pub fn init() -> Result<Self> {
        // SAFETY: Each owning thread initializes and tears down its own apartment.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self(PhantomData))
    }
}

pub fn init_desktop() -> Result<Apartment> {
    // SAFETY: Windows allows setting the process default once, including via a manifest.
    unsafe {
        let pmv2 = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        if let Err(e) = SetProcessDpiAwarenessContext(pmv2)
            && (e.code() != ERROR_ACCESS_DENIED.to_hresult()
                || !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), pmv2).as_bool())
        {
            return Err(e);
        }
    }
    let apartment = Apartment::init()?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        // SAFETY: NULL names the running executable and IDC_ARROW is a shared cursor.
        hInstance: unsafe { GetModuleHandleW(None)? }.into(),
        // SAFETY: The stock cursor belongs to the system.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: The procedure and class name are static for the life of the process.
    unsafe {
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
    }
    Ok(apartment)
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Paired with successful CoInitializeEx on the same thread.
        unsafe { CoUninitialize() };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: USER32 supplies this live HWND and the message parameters. No borrowed
    // pointers escape a synchronous message, including WM_DPICHANGED's suggested RECT.
    unsafe {
        match msg {
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                // 只读 EDIT 改发 WM_CTLCOLORSTATIC；父窗只保存预混黑底的 COLORREF。
                let dc = HDC(w.0 as _);
                SetTextColor(dc, COLORREF(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32));
                SetBkColor(dc, COLORREF(0));
                LRESULT(GetStockObject(BLACK_BRUSH).0 as isize)
            }
            WM_COMMAND if w.0 >> 16 == EN_CHANGE as usize => {
                // 系统菜单粘贴、撤销和输入法也会同步通知；回到消息泵再取最终文本与选区。
                let _ = PostMessageW(Some(hwnd), EDITOR_CHANGED, WPARAM(l.0 as usize), LPARAM(0));
                LRESULT(0)
            }
            WM_MOVE if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 => {
                let _ = PostMessageW(Some(hwnd), ENVIRONMENT, WPARAM(msg as usize), LPARAM(0));
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_KILLFOCUS | WM_COMMAND
                if msg == WM_KILLFOCUS || w.0 >> 16 == EN_KILLFOCUS as usize =>
            {
                // Return the foreground after this synchronous USER32 focus change finishes.
                let _ = PostMessageW(Some(hwnd), FOCUS_LOST, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 {
                    let _ = PostMessageW(Some(hwnd), CHECK_DEVICE, WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST
                if w.0 == PBT_POWERSETTINGCHANGE as usize && l.0 != 0 && CLOCK.is_none() =>
            {
                // SAFETY: 系统仅在回调内借出设置指针。Win10 的 DwmFlush 不报告熄屏，
                // 只转发电源状态标记；x64 小端 DWORD 的 0/1/2 分别为关、开、调暗。
                let setting = &*(l.0 as *const POWERBROADCAST_SETTING);
                let state = if setting.PowerSetting == GUID_SESSION_DISPLAY_STATUS
                    && setting.DataLength == 4
                {
                    if setting.Data[0] == 0 { -1 } else { 1 }
                } else {
                    0
                };
                let _ = PostMessageW(Some(hwnd), ENVIRONMENT, WPARAM(msg as usize), LPARAM(state));
                LRESULT(1)
            }
            WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_POWERBROADCAST
            | WM_WTSSESSION_CHANGE => {
                // DPI suggestions and broadcast payloads expire here. The UI queries its target.
                let _ = PostMessageW(Some(hwnd), ENVIRONMENT, WPARAM(msg as usize), LPARAM(0));
                LRESULT(0)
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                let _ = PostMessageW(
                    Some(hwnd),
                    super::app::CANCEL_PRESS,
                    WPARAM(msg as usize),
                    LPARAM(0),
                );
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

pub(crate) struct Window(pub HWND);

pub(crate) struct DisplayPower {
    power: HPOWERNOTIFY,
    session: Option<HWND>,
}

impl DisplayPower {
    pub fn subscribe(hwnd: HWND) -> Result<Self> {
        // SAFETY: The UI owns this HWND for the entire registration. Display-on wakes
        // the message wait even when the compositor clock stopped for a dark screen.
        unsafe {
            let power = RegisterPowerSettingNotification(
                HANDLE(hwnd.0),
                &GUID_SESSION_DISPLAY_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )?;
            let session = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)
                .ok()
                .map(|()| hwnd);
            Ok(Self { power, session })
        }
    }
}

impl Drop for DisplayPower {
    fn drop(&mut self) {
        // SAFETY: This unique registration is released before its recipient HWND.
        unsafe {
            if let Some(hwnd) = self.session {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
            let _ = UnregisterPowerSettingNotification(self.power);
        }
    }
}

impl Window {
    pub fn new(title: PCWSTR, style: WINDOW_EX_STYLE, rect: RECT) -> Result<Self> {
        // SAFETY: The class was registered on this thread. No user pointer or menu is passed.
        let hwnd = unsafe {
            CreateWindowExW(
                BASE | WS_EX_NOREDIRECTIONBITMAP | style,
                CLASS,
                title,
                WS_POPUP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        let window = Self(hwnd);
        // 声明覆盖整屏的置顶叠加窗不属于全屏应用，防止从全屏切回非全屏后 Windows 将任务栏压回非置顶层。
        // SAFETY: 窗口尚未显示且归本线程所有；Window::drop 会在销毁前移除该属性。
        unsafe {
            SetPropW(
                hwnd,
                NON_RUDE_HWND,
                Some(HANDLE(std::ptr::without_provenance_mut(1))),
            )?;
        }
        // 仅顶层窗口禁用输入法，编辑子窗口保留自己的系统输入上下文。
        // SAFETY: 新建的窗口属于当前线程，不接管系统默认 HIMC 的所有权。
        unsafe { ImmAssociateContext(hwnd, Default::default()) };
        if style.contains(WS_EX_LAYERED) {
            // SAFETY: The window has WS_EX_LAYERED and is owned by this thread.
            unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)? };
        }
        Ok(window)
    }

    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn show(&self) -> Result<()> {
        self.raise(SWP_SHOWWINDOW)
    }

    pub fn below(&self, foreground: HWND) -> bool {
        // WinUI 可能让普通窗口越过仍带 WS_EX_TOPMOST 的岛，必须查实际 Z 序。
        // 每会话最多 65,536 个 USER 句柄，排除自身后以此为界，避免并发重排造成死循环。
        // SAFETY: 只比较 USER32 返回的句柄，前一个窗口消失时结束遍历。
        let previous = |&hwnd: &HWND| unsafe { GetWindow(hwnd, GW_HWNDPREV) }.ok();
        std::iter::successors(previous(&self.0), previous)
            .take(u16::MAX as usize)
            .any(|hwnd| hwnd == foreground)
    }

    pub fn raise_after(&self, after: HWND, flags: SET_WINDOW_POS_FLAGS) -> Result<()> {
        // SAFETY: 只调整本线程持有的弹出窗口，不激活、不改变几何。
        unsafe {
            SetWindowPos(
                self.0,
                Some(after),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | flags,
            )
        }
    }

    pub fn raise(&self, flags: SET_WINDOW_POS_FLAGS) -> Result<()> {
        self.raise_after(HWND_TOPMOST, flags)
    }

    pub fn visible(&self, visible: bool) {
        // SAFETY: 当前线程持有窗口，只改变可见性，不激活父窗或控件。
        unsafe {
            let _ = ShowWindow(self.0, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    pub fn exclude_from_capture(&self, excluded: bool) -> Result<()> {
        let affinity = if excluded {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        // SAFETY: 只设置本线程持有的顶层窗口的显示亲和性。
        unsafe { SetWindowDisplayAffinity(self.0, affinity) }
    }

    pub fn rect(&self) -> Result<RECT> {
        let mut rect = RECT::default();
        // SAFETY: The HWND belongs to this UI thread and RECT is writable stack storage.
        unsafe { GetWindowRect(self.0, &mut rect)? };
        Ok(rect)
    }

    pub fn position(&self, r: RECT) -> Result<()> {
        // SAFETY: All coordinates are physical screen pixels for this PMv2 thread.
        unsafe {
            SetWindowPos(
                self.0,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_NOREDRAW | SWP_NOCOPYBITS,
            )
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: 窗口只在创建线程销毁，编辑子窗口先于父窗口释放；按 Win32 约定先清理窗口属性。
        unsafe {
            let _ = RemovePropW(self.0, NON_RUDE_HWND);
            let _ = DestroyWindow(self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Display {
    pub rect: RECT,
    pub work: RECT,
    pub scale: f32,
    pub hz: u32,
}

impl Display {
    pub fn primary() -> Result<Self> {
        Self::on(primary_monitor())
    }

    pub fn on(monitor: HMONITOR) -> Result<Self> {
        // SAFETY: Both structures have their documented sizes and live writable storage.
        unsafe {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            GetMonitorInfoW(monitor, &mut info.monitorInfo).ok()?;
            let (mut dpi, mut y_dpi) = (0, 0);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut y_dpi)?;
            let mut mode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            EnumDisplaySettingsW(
                PCWSTR(info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
            .ok()?;
            Ok(Self::from_monitor(
                info.monitorInfo.rcMonitor,
                info.monitorInfo.rcWork,
                dpi,
                mode.dmDisplayFrequency,
            ))
        }
    }

    fn from_monitor(rect: RECT, work: RECT, dpi: u32, hz: u32) -> Self {
        Self {
            rect,
            work,
            scale: dpi as f32 / 96.,
            hz: hz.max(1),
        }
    }

    // 只替换岛的 DIP 换算比例，窗口、工作区和全屏检测仍使用原始物理像素。
    pub(crate) fn for_island(mut self, scale: IslandScale) -> Self {
        if let Some(percent) = scale.percent() {
            self.scale = f32::from(percent) / 100.;
        }
        self
    }

    // 底部任务栏候选区。占位请求和 UIA 快照须匹配同一段物理像素。
    pub(crate) fn taskbar_bounds(self) -> RECT {
        RECT {
            top: self.work.bottom,
            ..self.rect
        }
    }

    pub(crate) fn matches_top_bar(self, bar: RECT) -> bool {
        let monitor_height = self.rect.bottom - self.rect.top;
        let max_top = (16. * self.scale).round() as i32;
        let max_side = (32. * self.scale).round() as i32;
        bar.top >= self.rect.top - 2
            && bar.top <= self.rect.top + max_top
            && bar.bottom - bar.top >= 16
            && (bar.bottom - self.rect.top).saturating_mul(8) <= monitor_height
            && bar.left <= self.rect.left + max_side
            && bar.right >= self.rect.right - max_side
    }

    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn extent(self) -> (u32, u32) {
        (
            (self.rect.right - self.rect.left) as u32,
            (self.rect.bottom - self.rect.top) as u32,
        )
    }
    pub fn viewport(self) -> Viewport {
        let dip = |r: RECT| {
            Rect::new(
                (r.left - self.rect.left) as f32 / self.scale,
                (r.top - self.rect.top) as f32 / self.scale,
                (r.right - r.left) as f32 / self.scale,
                (r.bottom - r.top) as f32 / self.scale,
            )
        };
        Viewport {
            monitor: dip(self.rect),
            work: dip(self.work),
        }
    }
    pub fn point(self, p: POINT) -> Point {
        Point::new(
            ((p.x - self.rect.left) as f32 + 0.5) / self.scale,
            ((p.y - self.rect.top) as f32 + 0.5) / self.scale,
        )
    }
    #[cfg(any(test, debug_assertions, feature = "dev-tools"))]
    pub fn screen(self, p: Point) -> POINT {
        POINT {
            x: self.rect.left + (p.x * self.scale).floor() as i32,
            y: self.rect.top + (p.y * self.scale).floor() as i32,
        }
    }
}

pub(crate) fn primary_monitor() -> HMONITOR {
    // SAFETY: The screen origin is on the primary monitor on this PMv2 thread.
    unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }
}

pub(crate) fn monitor_attached(monitor: HMONITOR) -> bool {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: USER32 checks the handle and writes only to the sized stack buffer.
    unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool()
}

pub fn reduced_motion() -> Result<bool> {
    let mut animations = windows::core::BOOL::default();
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to the provided pointer.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut animations).cast()),
            Default::default(),
        )?
    };
    Ok(!animations.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_sets_non_rude_property_before_show() -> Result<()> {
        let _desktop = init_desktop()?;
        let window = Window::new(
            w!("Island non-rude test"),
            WINDOW_EX_STYLE(0),
            RECT::default(),
        )?;
        let hwnd = window.0;
        // SAFETY: 在创建线程上查询本测试持有的隐藏窗口属性与可见性。
        unsafe {
            assert!(!IsWindowVisible(hwnd).as_bool());
            assert_eq!(
                GetPropW(hwnd, NON_RUDE_HWND),
                HANDLE(std::ptr::without_provenance_mut(1))
            );
        }
        drop(window);
        // SAFETY: IsWindow 只检查已销毁的句柄值。
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        Ok(())
    }
}
