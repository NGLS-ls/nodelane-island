//! 任务栏只提供几何快照。UIA 可能跨进程等待 Explorer，所有 COM 对象都留在后台 MTA。
use crate::native::{Display, Window};
use island_core::{DockPosition, geometry::Taskbar};
use std::{
    mem::ManuallyDrop,
    ops::Range,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, Variant::VARIANT},
        UI::{Accessibility::*, WindowsAndMessaging::*},
    },
    core::{Interface, Ref, Result, implement, interface, w},
};

pub(super) const CHANGED: u32 = WM_APP + 21;

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: GetWindowThreadProcessId 仅读取 USER32 句柄表到栈上 u32。
    if unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) } == 0 {
        0
    } else {
        pid
    }
}

/// 枚举当前可见的系统任务栏顶层窗口句柄（仅只读查询，不发同步消息）。
pub(super) fn windows() -> Vec<HWND> {
    let mut bars = Vec::new();
    // SAFETY: FindWindowExW / IsWindowVisible 仅只读查询 USER32 窗口表。
    unsafe {
        for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
            let mut last = None;
            while let Ok(hwnd) = FindWindowExW(None, last, class, None) {
                last = Some(hwnd);
                if IsWindowVisible(hwnd).as_bool() {
                    bars.push(hwnd);
                }
            }
        }
    }
    bars
}

/// 收集所有系统任务栏窗口（含当前隐藏态）的所属进程 PID，供重排事件按 PID 精确过滤。
pub(super) fn owner_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    // SAFETY: FindWindowExW / GetWindowThreadProcessId 仅只读查询 USER32 窗口表。
    unsafe {
        for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
            let mut last = None;
            while let Ok(hwnd) = FindWindowExW(None, last, class, None) {
                last = Some(hwnd);
                let pid = window_pid(hwnd);
                if pid != 0 {
                    pids.push(pid);
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn occludes_any_bars(bars: &[HWND], targets: &[HWND]) -> bool {
    if bars.is_empty() {
        return false;
    }
    let mut visible = [HWND::default(); 2];
    let mut remaining = 0usize;
    for &hwnd in targets {
        if remaining == visible.len() {
            break;
        }
        // SAFETY: IsWindowVisible 仅只读查询 USER32 窗口表。
        if !hwnd.is_invalid() && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            visible[remaining] = hwnd;
            remaining += 1;
        }
    }
    if remaining == 0 {
        return false;
    }
    let active = &visible[..remaining];
    let mut seen_bar = false;
    // SAFETY: 仅遍历 USER32 顶层句柄链表，不向外部窗口发送同步消息。
    let top = unsafe { GetTopWindow(None) }.ok();
    let next = |&hwnd: &HWND| unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    for hwnd in std::iter::successors(top, next).take(u16::MAX as usize) {
        if bars.contains(&hwnd) {
            seen_bar = true;
        } else if active.contains(&hwnd) {
            if seen_bar {
                return true;
            }
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    false
}

/// 判断可见的系统任务栏是否位于任一目标岛窗口的 Z 序上方（单趟遍历，无堆分配）。
pub(super) fn occludes_any(targets: &[HWND]) -> bool {
    let bars = windows();
    occludes_any_bars(&bars, targets)
}

fn insert_after_excluding(bars: &[HWND], exclude: impl Fn(HWND) -> bool) -> HWND {
    if bars.is_empty() {
        return HWND_TOPMOST;
    }
    // SAFETY: 仅遍历 USER32 顶层句柄链表并读取扩展样式，不向外部窗口发送同步消息。
    let top = unsafe { GetTopWindow(None) }.ok();
    let next = |&hwnd: &HWND| unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    let Some(highest_bar) = std::iter::successors(top, next)
        .take(u16::MAX as usize)
        .find(|hwnd| bars.contains(hwnd))
    else {
        return HWND_TOPMOST;
    };
    // SAFETY: GetWindowLongPtrW 仅只读查询 USER32 扩展样式位。
    let bar_ex = unsafe { GetWindowLongPtrW(highest_bar, GWL_EXSTYLE) } as u32;
    if (bar_ex & WS_EX_TOPMOST.0) == 0 {
        // 绝不把岛降入非置顶层。
        return HWND_TOPMOST;
    }
    let prev = |&hwnd: &HWND| unsafe { GetWindow(hwnd, GW_HWNDPREV) }.ok();
    for above in std::iter::successors(prev(&highest_bar), prev).take(u16::MAX as usize) {
        if exclude(above) {
            continue;
        }
        // SAFETY: GetWindowLongPtrW 仅只读查询 USER32 扩展样式位。
        let ex = unsafe { GetWindowLongPtrW(above, GWL_EXSTYLE) } as u32;
        return if (ex & WS_EX_TOPMOST.0) != 0 {
            above
        } else {
            HWND_TOPMOST
        };
    }
    HWND_TOPMOST
}

/// 返回恰好位于最高任务栏紧上方的插入锚点（保留其上方托盘溢出/右键菜单/置顶应用顺序）。
pub(super) fn insert_after(bars: &[HWND]) -> HWND {
    let own = std::process::id();
    insert_after_excluding(bars, |h| window_pid(h) == own)
}

/// 可选扩展只读这个不可见窗口的矩形。窗口随进程销毁，异常退出也会释放占位。
#[derive(Default)]
pub(super) struct Reservation(Option<(RECT, Window)>);

impl Reservation {
    pub fn update(&mut self, position: DockPosition, d: Display) {
        let mut r = d.taskbar_bounds();
        if !position.taskbar() || ((r.bottom - r.top) as f32) < Taskbar::MIN_HEIGHT * d.scale {
            self.0 = None;
            return;
        }
        let width = (Taskbar::MIN_WIDTH * d.scale).ceil() as i32;
        if position == DockPosition::TaskbarLeft {
            r.right = r.left + width;
        } else {
            r.left = r.right - width;
        }
        if self.0.as_ref().is_some_and(|(old, _)| *old == r) {
            return;
        }
        self.0 = None;
        match Window::new(w!("NodeLane Island taskbar"), WINDOW_EX_STYLE(0), r) {
            Ok(window) => self.0 = Some((r, window)),
            Err(error) => tracing::warn!(%error, "taskbar reservation unavailable"),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub(super) struct Gaps {
    pub bounds: RECT,
    pub left: Range<i32>,
    pub right: Range<i32>,
}

fn measure(uia: &IUIAutomation, root: &IUIAutomationElement, bounds: RECT) -> Result<Option<Gaps>> {
    let mut start = None;
    let mut tray = bounds.right;
    let mut controls = Vec::new();
    // SAFETY: 缓存和元素都在当前 MTA 内使用；一次读取子树，只取布局属性，不读取窗口标题。
    unsafe {
        let cache = uia.CreateCacheRequest()?;
        for id in [
            UIA_ControlTypePropertyId,
            UIA_ClassNamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
        ] {
            cache.AddProperty(id)?;
        }
        cache.SetAutomationElementMode(AutomationElementMode_None)?;
        let nodes =
            root.FindAllBuildCache(TreeScope_Descendants, &uia.CreateTrueCondition()?, &cache)?;
        for i in 0..nodes.Length()? {
            let e = nodes.GetElement(i)?;
            let r = e.CachedBoundingRectangle()?;
            if r.left >= r.right
                || r.top >= r.bottom
                || r.right <= bounds.left
                || r.left >= bounds.right
                || r.bottom <= bounds.top
                || r.top >= bounds.bottom
            {
                continue;
            }
            let class = e.CachedClassName()?;
            let id = e.CachedAutomationId()?;
            if class == "TrayNotifyWnd" || id == "SystemTrayIcon" || id == "NotifyItemIcon" {
                tray = tray.min(r.left);
            } else if id == "StartButton" || class == "Start" {
                start = Some(r);
            } else {
                let task =
                    class == "Taskbar.TaskListButtonAutomationPeer" || class == "MSTaskListWClass";
                if task
                    || [
                        UIA_ButtonControlTypeId,
                        UIA_ListItemControlTypeId,
                        UIA_EditControlTypeId,
                        UIA_SplitButtonControlTypeId,
                    ]
                    .contains(&e.CachedControlType()?)
                    || class.to_string().contains("AugmentedEntryPoint")
                {
                    controls.push((r, task));
                }
            }
        }
    }
    Ok(start.map(|s| gaps(bounds, s, tray, &controls)))
}

fn gaps(bounds: RECT, start: RECT, tray: i32, controls: &[(RECT, bool)]) -> Gaps {
    let mut left = bounds.left;
    let mut right = start.right;
    let mut has_tasks = false;
    for &(r, task) in controls {
        // 小组件等控件跨过开始按钮左边界时，本次快照不能再使用左侧空隙。
        if r.left < start.left {
            left = left.max(r.right.min(start.left));
        }
        if r.right > start.right && r.left < tray {
            has_tasks |= task && r.left >= start.left;
            right = right.max(r.right);
        }
    }
    // 搜索框、任务视图等也在开始按钮右边，不能用它们证明窗口列表已经读到。
    if tray == bounds.right || !has_tasks {
        right = tray;
    }
    Gaps {
        bounds,
        left: left..start.left,
        right: right..tray,
    }
}

// SAFETY: 与 IUIAutomationPropertyChangedEventHandler 的 IID 和 ABI 一致。windows 0.62.2
// 生成的回调会析构按值传入的 [in] VARIANT，导致 UIA 再次释放边界 SAFEARRAY。
// ManuallyDrop 只去除析构，内存布局不变，参数仍由 UIA 持有。
#[interface("40cd37d4-c756-4b0c-8c6f-bddfeeb13b50")]
unsafe trait BorrowedPropertyHandler: windows::core::IUnknown {
    fn changed(
        &self,
        sender: Ref<IUIAutomationElement>,
        id: UIA_PROPERTY_ID,
        value: ManuallyDrop<VARIANT>,
    ) -> Result<()>;
}

#[implement(IUIAutomationStructureChangedEventHandler, BorrowedPropertyHandler)]
pub(super) struct Changed(pub(super) Weak<SyncSender<()>>);

impl Changed {
    fn wake(&self) -> Result<()> {
        if let Some(tx) = self.0.upgrade() {
            let _ = tx.try_send(());
        }
        Ok(())
    }
}

impl IUIAutomationStructureChangedEventHandler_Impl for Changed_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _: Ref<IUIAutomationElement>,
        _: StructureChangeType,
        _: *const SAFEARRAY,
    ) -> Result<()> {
        self.wake()
    }
}

impl BorrowedPropertyHandler_Impl for Changed_Impl {
    // SAFETY: UIA 在调用期间借出参数，通知只投递信号，不访问或保存参数。
    unsafe fn changed(
        &self,
        _: Ref<IUIAutomationElement>,
        _: UIA_PROPERTY_ID,
        _: ManuallyDrop<VARIANT>,
    ) -> Result<()> {
        self.wake()
    }
}

struct State {
    active: AtomicBool,
    latest: Mutex<Option<Vec<Gaps>>>,
}

pub(super) struct Watcher {
    signal: Arc<SyncSender<()>>,
    state: Arc<State>,
}

impl Watcher {
    pub fn start(target: HWND) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let signal = Arc::new(tx);
        let state = Arc::new(State {
            active: AtomicBool::new(false),
            latest: Mutex::new(None),
        });
        let changed = Changed(Arc::downgrade(&signal));
        let worker = state.clone();
        let target = target.0 as usize;
        thread::Builder::new()
            .name("Island taskbar".into())
            .spawn(move || {
                // SAFETY: 新线程独占 COM 初始化，监听退出后先释放接口再结束 MTA。
                unsafe {
                    if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
                        if let Err(error) = watch(HWND(target as *mut _), worker, changed, rx) {
                            tracing::warn!(%error, "taskbar detection unavailable");
                        }
                        CoUninitialize();
                    }
                }
            })?;
        let watcher = Self { signal, state };
        watcher.refresh();
        Ok(watcher)
    }

    pub fn refresh(&self) {
        let _ = self.signal.try_send(());
    }

    pub fn active(&self) -> bool {
        self.state.active.load(Ordering::Acquire)
    }

    pub fn set_active(&self, active: bool) {
        if self.state.active.swap(active, Ordering::AcqRel) != active {
            self.refresh();
        }
    }

    pub fn take(&self) -> Option<Vec<Gaps>> {
        self.state
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

fn watch(target: HWND, state: Arc<State>, changed: Changed, rx: mpsc::Receiver<()>) -> Result<()> {
    // SAFETY: 仅在此线程订阅和撤销；回调只合并信号，既不保留 UIA 参数也不访问宿主窗口。
    unsafe {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        let structure: IUIAutomationStructureChangedEventHandler = changed.into();
        let property: IUIAutomationPropertyChangedEventHandler = structure.cast()?;
        let unsubscribe = |root: &IUIAutomationElement| {
            let _ = uia.RemovePropertyChangedEventHandler(root, &property);
            let _ = uia.RemoveStructureChangedEventHandler(root, &structure);
        };
        let mut subscribed: Vec<(HWND, IUIAutomationElement)> = Vec::new();
        let mut previous = Vec::new();
        while rx.recv().is_ok() {
            let active = state.active.load(Ordering::Acquire);
            let mut next = Vec::new();
            let mut windows = Vec::new();
            for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
                let mut last = None;
                while let Ok(hwnd) = FindWindowExW(None, last, class, None) {
                    last = Some(hwnd);
                    windows.push(hwnd);
                }
            }
            subscribed.retain(|(hwnd, root)| {
                let keep = active && windows.contains(hwnd);
                if !keep {
                    unsubscribe(root);
                }
                keep
            });
            for &hwnd in &windows {
                let Ok(root) = uia.ElementFromHandle(hwnd) else {
                    continue;
                };
                if active && !subscribed.iter().any(|(h, _)| *h == hwnd) {
                    // 结构和边界缺一不可。部分成功要撤销，下一次前台或环境变化再订阅。
                    if uia
                        .AddStructureChangedEventHandler(&root, TreeScope_Subtree, None, &structure)
                        .is_ok()
                        && uia
                            .AddPropertyChangedEventHandlerNativeArray(
                                &root,
                                TreeScope_Subtree,
                                None,
                                &property,
                                &[UIA_BoundingRectanglePropertyId],
                            )
                            .is_ok()
                    {
                        subscribed.push((hwnd, root.clone()));
                    } else {
                        unsubscribe(&root);
                        continue;
                    }
                }
                let mut bounds = RECT::default();
                if IsWindowVisible(hwnd).as_bool()
                    && GetWindowRect(hwnd, &mut bounds).is_ok()
                    && let Ok(Some(gaps)) = measure(&uia, &root, bounds)
                {
                    next.push(gaps);
                }
            }
            if next != previous {
                previous = next;
                let pending = state
                    .latest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .replace(previous.clone())
                    .is_some();
                if !pending && PostMessageW(Some(target), CHANGED, WPARAM(0), LPARAM(0)).is_err() {
                    break;
                }
            }
        }
        for (_, root) in subscribed {
            unsubscribe(&root);
        }
    }
    Ok(())
}

#[test]
fn incomplete_taskbar_snapshot_does_not_expose_system_controls() {
    let rect = |left, right| RECT {
        left,
        right,
        top: 1000,
        bottom: 1048,
    };
    let measure = |controls: &[(RECT, bool)]| gaps(rect(0, 1920), rect(600, 644), 1680, controls);
    let search = (rect(644, 800), false);
    let tasks = (rect(800, 1176), true);
    let partial = measure(&[(rect(30, 601), false), search]);
    assert!(partial.left.is_empty() && partial.right.is_empty());
    let complete = measure(&[
        tasks,
        search,
        (rect(0, 160), false),
        (rect(1176, 1220), false),
    ]);
    assert_eq!(complete.left, 160..600);
    assert_eq!(complete.right, 1220..1680);
}

#[test]
fn property_callback_leaves_the_variant_owned_by_uia() -> Result<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    let signal = Arc::new(tx);
    let handler: IUIAutomationStructureChangedEventHandler =
        Changed(Arc::downgrade(&signal)).into();
    let property: IUIAutomationPropertyChangedEventHandler = handler.cast()?;
    // 用独占弱引用的 COM 对象观测错误的 VariantClear，失败时不再释放悬空对象。
    let owner: IUIAutomationStructureChangedEventHandler = Changed(Arc::downgrade(&signal)).into();
    let value = ManuallyDrop::new(VARIANT::from(owner.cast::<windows::core::IUnknown>()?));
    drop(owner);
    // SAFETY: 直接调用本地 COM 回调，sender 不被解引用，VARIANT 的所有权属于本测试。
    unsafe { property.HandlePropertyChangedEvent(None, UIA_BoundingRectanglePropertyId, &value)? };
    assert!(rx.try_recv().is_ok());
    assert_eq!(Arc::weak_count(&signal), 2);
    drop(ManuallyDrop::into_inner(value));
    assert_eq!(Arc::weak_count(&signal), 1);
    Ok(())
}

#[test]
fn reservation_matches_physical_side_and_dies_on_undock() -> Result<()> {
    let _desktop = crate::native::init_desktop()?;
    let rect = RECT {
        left: -1920,
        bottom: 1080,
        ..Default::default()
    };
    let d = Display {
        rect,
        work: RECT {
            bottom: 1008,
            ..rect
        },
        scale: 1.5,
        hz: 60,
    };
    let mut slot = Reservation::default();
    for (pos, left) in [
        (DockPosition::TaskbarLeft, -1920),
        (DockPosition::TaskbarRight, -276),
    ] {
        slot.update(pos, d);
        let (_, window) = slot.0.as_ref().unwrap();
        let mut r = RECT::default();
        // SAFETY: 在创建线程上查询本测试持有的标记窗口。
        unsafe {
            assert!(!IsWindowVisible(window.0).as_bool());
            GetWindowRect(window.0, &mut r)?;
        }
        assert_eq!(
            (r.left, r.top, r.right, r.bottom),
            (left, 1008, left + 276, 1080)
        );
    }
    let hwnd = slot.0.as_ref().unwrap().1.0;
    slot.update(DockPosition::BottomRight, d);
    // SAFETY: IsWindow 只检查已释放的句柄值。
    assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
    Ok(())
}

#[test]
fn taskbar_raise_inserts_above_taskbar_below_topmost_popups_and_detects_occlusion() -> Result<()> {
    use windows::{
        Win32::System::{
            StationsAndDesktops::{CreateDesktopW, GetThreadDesktop, HDESK, SetThreadDesktop},
            Threading::GetCurrentThreadId,
        },
        core::{HSTRING, Owned},
    };

    struct DesktopScope {
        original: HDESK,
        _created: Owned<HDESK>,
    }

    impl DesktopScope {
        fn enter(tag: &str) -> Result<Self> {
            // SAFETY: 新建隔离桌面不切换到物理显示器；Drop 在窗口销毁后切回原桌面再关闭句柄。
            unsafe {
                let id = GetCurrentThreadId();
                let original = GetThreadDesktop(id)?;
                let name = HSTRING::from(format!("Island-{tag}-{}-{id}", std::process::id()));
                let created = Owned::new(CreateDesktopW(
                    &name,
                    windows::core::PCWSTR::null(),
                    None,
                    Default::default(),
                    GENERIC_ALL.0,
                    None,
                )?);
                SetThreadDesktop(*created)?;
                Ok(Self {
                    original,
                    _created: created,
                })
            }
        }
    }

    impl Drop for DesktopScope {
        fn drop(&mut self) {
            // SAFETY: 所有窗口已按逆序销毁，切回原桌面后 Owned<HDESK> 即可立即关闭。
            unsafe {
                let _ = SetThreadDesktop(self.original);
            }
        }
    }

    std::thread::spawn(|| -> Result<()> {
        let _desktop = DesktopScope::enter("taskbar")?;
        let _apartment = crate::native::init_desktop()?;
        let input = Window::new(w!("Input test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let render = Window::new(w!("Render test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let bar = Window::new(w!("Bar test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let popup = Window::new(w!("Popup test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let normal = Window::new(w!("Normal test"), WINDOW_EX_STYLE(0), RECT::default())?;
        let flags = SWP_NOREDRAW | SWP_NOSENDCHANGING;
        // 初始 Z 序从顶到底：[popup, bar, render, input]
        input.show()?;
        render.show()?;
        bar.show()?;
        popup.show()?;
        normal.show()?;
        // SAFETY: 将 normal 降为非置顶以模拟普通应用窗口。
        unsafe {
            SetWindowPos(
                normal.0,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
            )?;
        }
        assert!(occludes_any_bars(&[bar.0], &[render.0, input.0]));
        let anchor = insert_after_excluding(&[bar.0], |h| h == render.0 || h == input.0);
        assert_eq!(anchor, popup.0);
        render.raise_after(anchor, flags)?;
        input.raise_after(anchor, flags)?;
        // 预期 Z 序：[popup, input, render, bar]
        assert!(input.below(popup.0));
        assert!(render.below(input.0));
        assert!(!render.below(bar.0));
        assert!(!input.below(bar.0));
        assert!(!occludes_any_bars(&[bar.0], &[render.0, input.0]));
        // SAFETY: 验证插入后两个窗口仍保留 WS_EX_TOPMOST。
        unsafe {
            for hwnd in [render.0, input.0] {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                assert_ne!(ex & WS_EX_TOPMOST.0, 0);
            }
        }

        // 场景 2：bar 在最顶（无更高置顶弹窗），island 在 bar 下方
        bar.raise(flags)?;
        assert!(occludes_any_bars(&[bar.0], &[render.0, input.0]));
        let anchor = insert_after_excluding(&[bar.0], |h| h == render.0 || h == input.0);
        assert_eq!(anchor, HWND_TOPMOST);
        render.raise_after(anchor, flags)?;
        input.raise_after(anchor, flags)?;
        assert!(render.below(input.0));
        assert!(!render.below(bar.0));
        assert!(!input.below(bar.0));
        assert!(!occludes_any_bars(&[bar.0], &[render.0, input.0]));

        // 场景 3：bar 为非置顶时返回 HWND_TOPMOST，不将岛降为非置顶
        // SAFETY: 临时将 bar 降为非置顶。
        unsafe {
            SetWindowPos(
                bar.0,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
            )?;
        }
        assert_eq!(
            insert_after_excluding(&[bar.0], |h| h == render.0 || h == input.0),
            HWND_TOPMOST
        );
        Ok(())
    })
    .join()
    .unwrap()
}
