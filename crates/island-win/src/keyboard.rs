use crate::monitor::visible_window;
use island_core::{
    Hotkey,
    activity::ActivityId,
    hotkey::{Bindings, CommandTarget, CommandTargets, PAUSE, PREFERENCES, activity_binding},
    stage::NavigationKey,
    view::Button,
};
use std::{collections::BTreeMap, rc::Rc, sync::Arc};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            SystemInformation::GetTickCount64,
            Threading::GetCurrentProcessId,
        },
        UI::{
            Accessibility::{
                CLSID_AccPropServices, IAccPropServices, NotifyWinEvent, PROPID_ACC_DESCRIPTION,
                PROPID_ACC_NAME,
            },
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Result},
};

/// The actual binding can differ from the requested one after a registration conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HotkeyStatus {
    #[default]
    Disabled,
    Registered(Hotkey),
    Conflict {
        requested: Hotkey,
        active: Option<Hotkey>,
    },
}

impl HotkeyStatus {
    pub fn active(self) -> Option<Hotkey> {
        match self {
            Self::Registered(key) => Some(key),
            Self::Conflict { active, .. } => active,
            Self::Disabled => None,
        }
    }
}

pub(super) struct Registration {
    window: HWND,
    id: i32,
}

impl Registration {
    pub fn new(window: HWND, id: i32, key: Hotkey) -> Result<Self> {
        let modifiers = HOT_KEY_MODIFIERS(key.modifiers()) | MOD_NOREPEAT;
        // SAFETY: ID 由输入窗所属线程独占，注册期间不会复用。
        unsafe { RegisterHotKey(Some(window), id, modifiers, key.vk())? };
        Ok(Self { window, id })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: The guard owns this registration and is dropped before the input HWND.
        unsafe {
            let _ = UnregisterHotKey(Some(self.window), self.id);
        }
    }
}

#[derive(Clone)]
pub(super) enum Target {
    Preferences,
    Pause,
    Toggle(ActivityId),
    Action {
        plugin: Arc<str>,
        generation: u64,
        id: Arc<str>,
    },
}

pub(super) type Statuses = BTreeMap<Arc<str>, HotkeyStatus>;
type Registrations<R> = BTreeMap<Hotkey, (i32, Arc<str>, Rc<R>)>;

pub(super) struct Hotkeys<R> {
    pub bindings: Bindings,
    commands: BTreeMap<Arc<str>, (u64, Arc<CommandTargets>)>,
    active: Registrations<R>,
    // 重新分配时和旧路由共同持有注册，避免受理期间旧插件退役，组合键被外部抢走。
    reserved: Option<(Hotkey, i32, Rc<R>)>,
    next: i32,
    serial: u64,
    grant: Option<(u64, HWND)>,
}

impl<R> Default for Hotkeys<R> {
    fn default() -> Self {
        Self {
            bindings: Bindings::new(),
            commands: BTreeMap::new(),
            active: BTreeMap::new(),
            reserved: None,
            next: 0,
            serial: 0,
            grant: None,
        }
    }
}

impl<R> Hotkeys<R> {
    pub fn commands(
        &mut self,
        plugin: Arc<str>,
        generation: u64,
        commands: Arc<CommandTargets>,
    ) -> bool {
        // 邮箱合并后可能只收到失败新代的撤销，旧代也应一并释放。
        let previous = self.commands.get(&plugin);
        if previous.is_some_and(|(g, _)| *g > generation) {
            return false;
        }
        // 无绑定的活动增删无需重试其他插件的注册；同 ID 换代只更新投递目标。
        let changed = self.bindings.keys().any(|key| {
            previous.is_some_and(|(_, old)| old.contains_key(key)) != commands.contains_key(key)
        });
        if commands.is_empty() {
            self.commands.remove(&plugin);
        } else {
            self.commands.insert(plugin, (generation, commands));
        }
        changed
    }

    fn target(&self, key: &str) -> Option<Target> {
        Some(match key {
            PREFERENCES => Target::Preferences,
            PAUSE => Target::Pause,
            _ => {
                let (plugin, _) = key.split_once('.')?;
                let (plugin, (generation, commands)) = self.commands.get_key_value(plugin)?;
                match commands.get(key)? {
                    CommandTarget::Activity(id) => Target::Toggle(ActivityId {
                        plugin: plugin.clone(),
                        id: id.clone(),
                    }),
                    CommandTarget::Action(id) => Target::Action {
                        plugin: plugin.clone(),
                        generation: *generation,
                        id: id.clone(),
                    },
                }
            }
        })
    }

    fn register(
        &mut self,
        requested: Hotkey,
        next: &Registrations<R>,
        mut register: impl FnMut(i32, Hotkey) -> Result<R>,
    ) -> Option<(i32, Rc<R>)> {
        if let Some((key, id, guard)) = &self.reserved
            && *key == requested
        {
            return Some((*id, guard.clone()));
        }
        // Windows 应用 ID 范围 1..=0xbfff。避免复用仍在队列中的旧消息。
        for _ in 1..=0xbfff {
            self.next = self.next % 0xbfff + 1;
            if !self
                .reserved
                .as_ref()
                .is_some_and(|(_, id, _)| *id == self.next)
                && !self
                    .active
                    .values()
                    .chain(next.values())
                    .any(|(id, _, _)| *id == self.next)
            {
                return register(self.next, requested)
                    .ok()
                    .map(|guard| (self.next, Rc::new(guard)));
            }
        }
        None
    }

    pub fn reserve(
        &mut self,
        key: &str,
        requested: Hotkey,
        register: impl FnMut(i32, Hotkey) -> Result<R>,
    ) -> HotkeyStatus {
        // 静态操作可离线设置，也必须探测系统占用；应用配置时离线路由不会持有注册。
        if activity_binding(key).is_some() && self.target(key).is_none() {
            return HotkeyStatus::Disabled;
        }
        let registration = self
            .active
            .get(&requested)
            .map(|(id, _, guard)| (*id, guard.clone()))
            .or_else(|| self.register(requested, &BTreeMap::new(), register));
        let Some((id, guard)) = registration else {
            let active = self
                .active
                .iter()
                .find_map(|(&k, (_, owner, _))| (owner.as_ref() == key).then_some(k));
            return HotkeyStatus::Conflict { requested, active };
        };
        self.reserved = Some((requested, id, guard));
        HotkeyStatus::Registered(requested)
    }

    pub fn release_reservation(&mut self) {
        self.reserved = None;
    }

    pub fn apply(
        &mut self,
        bindings: Bindings,
        mut register: impl FnMut(i32, Hotkey) -> Result<R>,
    ) -> Statuses {
        let mut status = Statuses::new();
        let mut next = BTreeMap::new();
        for (key, config) in &bindings {
            if !config.enabled || self.target(key).is_none() {
                continue;
            }
            let requested = config.binding;
            // 内部重新分配直接转移注册；新键先注册再释放旧键，失败仍可退回。
            let registration = self
                .active
                .remove(&requested)
                .map(|(id, _, guard)| (id, guard))
                .or_else(|| self.register(requested, &next, &mut register));
            let result = if let Some((id, guard)) = registration {
                next.insert(requested, (id, key.clone(), guard));
                HotkeyStatus::Registered(requested)
            } else {
                let active = self.active.iter().find_map(|(&old, (_, owner, _))| {
                    (owner == key && !bindings.values().any(|c| c.binding == old)).then_some(old)
                });
                if let Some(old) = active {
                    next.insert(old, self.active.remove(&old).expect("原注册仍有效"));
                }
                HotkeyStatus::Conflict { requested, active }
            };
            status.insert(key.clone(), result);
        }
        self.active = next;
        self.bindings = bindings;
        status
    }

    pub fn matched(&self, msg: &MSG) -> Option<(Hotkey, Target)> {
        if msg.message != WM_HOTKEY {
            return None;
        }
        self.active.iter().find_map(|(&key, (id, owner, _))| {
            if msg.wParam.0 == *id as usize
                && (msg.lParam.0 as u32 >> 16) == key.vk()
                && (msg.lParam.0 as u32 & 0xffff & !MOD_NOREPEAT.0) == key.modifiers()
            {
                Some((key, self.target(owner)?))
            } else {
                None
            }
        })
    }

    pub fn trigger(&mut self, target: &Target) -> u64 {
        self.serial += 1;
        self.grant = match target {
            Target::Action { generation, .. } => Some((*generation, foreground_window())),
            _ => None,
        };
        self.serial
    }

    pub fn cancel_expand(&mut self) {
        self.grant = None;
    }

    pub fn allow_expand(&mut self, id: &ActivityId, generation: u64, serial: u64) -> bool {
        // 迟到的回调不能覆盖后续操作，也不能在用户切走前台后弹出。
        serial == self.serial
            && self
                .commands
                .get(&id.plugin)
                .is_some_and(|(g, _)| *g == generation)
            && self.grant.take() == Some((generation, foreground_window()))
    }
}

fn focusable(hwnd: HWND, enabled: bool) -> Result<()> {
    // SAFETY: This thread owns the popup. Change only WS_EX_NOACTIVATE and retain its Z order.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_NOACTIVATE.0 as isize;
        SetLastError(ERROR_SUCCESS);
        let previous = SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            if enabled { style & !bit } else { style | bit },
        );
        if previous == 0 && GetLastError() != ERROR_SUCCESS {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

/// Exists only between an accepted navigation request and its synchronous focus return.
pub(super) struct KeyboardFocus {
    input: HWND,
    previous: Option<(HWND, u32)>,
    properties: Option<IAccPropServices>,
    button: Option<Button>,
}

pub(super) fn foreground_window() -> HWND {
    #[cfg(test)]
    if let Some(hwnd) = tests::FOREGROUND.get() {
        return hwnd;
    }
    // SAFETY: USER32 returns an opaque HWND, possibly NULL between activations.
    unsafe { GetForegroundWindow() }
}

const RECORDING: windows::core::PCWSTR = windows::core::w!("NodeLane.Island.Recording");
const THROUGH: windows::core::PCWSTR = windows::core::w!("NodeLane.Island.RecordedThrough");

/// 录制中仍持有系统注册，已被 Windows 截走的组合键通过偏好快照回传。
/// 序号和结束时刻都留在宿主输入窗，切换前台、关闭偏好窗也不丢失录制边界。
pub struct Recording(HWND, pub u64);

impl Recording {
    pub fn begin(input: u64) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        // 子进程重开时，宿主快照可能还带有上个窗口的最后一次录制结果。
        let id = (u64::from(std::process::id()) << 32) | SERIAL.fetch_add(1, Ordering::Relaxed);
        let window = HWND(input as _);
        if !window.is_invalid() {
            // SAFETY: 输入窗由启动偏好进程的宿主提供，属性仅保存非零序号，不传指针。
            unsafe { SetPropW(window, RECORDING, Some(HANDLE(id as *mut _)))? };
        }
        Ok(Self(window, id))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if !self.0.is_invalid() && recording(self.0) == self.1 {
            finish_recording(self.0);
        }
    }
}

fn recording(window: HWND) -> u64 {
    // SAFETY: 读取宿主输入窗的序号，不解引用跨进程数据。
    unsafe { GetPropW(window, RECORDING).0 as u64 }
}

pub(super) fn finish_recording(window: HWND) {
    // 先写截止时刻再撤序号，宿主按相反顺序读取，不能出现两者都看不到的空隙。
    // SAFETY: 只更新宿主输入窗的标量属性，窗口销毁时由系统释放。
    unsafe {
        if recording(window) != 0 {
            let _ = SetPropW(window, THROUGH, Some(HANDLE(GetTickCount64() as _)));
            let _ = RemovePropW(window, RECORDING);
        }
    }
}

pub(super) fn intercepted(msg: &MSG, capture: impl FnOnce(u64)) -> bool {
    let id = recording(msg.hwnd);
    // SAFETY: 窗口属性为开机毫秒数，前台窗口仅用于核对录制进程。
    unsafe {
        let through = GetPropW(msg.hwnd, THROUGH).0 as u64;
        let now = GetTickCount64();
        // MSG.time 为低 32 位。与取消同一时钟刻度的积压消息也不能执行或送给下一次录制。
        let age = (now as u32).wrapping_sub(msg.time);
        if through != 0 && now.saturating_sub(u64::from(age)) <= through {
            return true;
        }
        if id != 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(foreground_window(), Some(&mut pid));
            if pid == (id >> 32) as u32 {
                capture(id);
            }
        }
    }
    id != 0
}

fn request_foreground(hwnd: HWND) -> bool {
    #[cfg(test)]
    if tests::DENY_FOREGROUND.get() {
        return false;
    }
    #[cfg(test)]
    if tests::FOREGROUND.get().is_some() {
        // The private test desktop cannot be the system input desktop. Its HWNDs,
        // styles, process ownership, keyboard focus and message queue are all real.
        tests::FOREGROUND.set(Some(hwnd));
        return true;
    }
    // SAFETY: USER32 arbitrates the foreground request for this validated target.
    unsafe { SetForegroundWindow(hwnd).as_bool() }
}

impl KeyboardFocus {
    pub fn enter(input: HWND) -> Result<Option<Self>> {
        // 偏好窗口与输入窗同进程，也可归还焦点；只排除输入窗自身。
        let hwnd = foreground_window();
        let previous = visible_window(hwnd)
            .filter(|_| hwnd != input)
            .map(|(pid, _)| (hwnd, pid));
        focusable(input, true)?;
        let mut focus = Self {
            input,
            previous: None,
            properties: None,
            button: None,
        };
        // SAFETY: 仅输入窗所属线程在导航或编辑时借焦点。此前无焦点时 SetFocus 成功也可返回 NULL。
        unsafe {
            if request_foreground(input) {
                focus.previous = previous;
                let _ = SetFocus(Some(input));
                if GetFocus() == input {
                    // SAFETY: 输入线程已初始化 STA，系统 MSAA 服务只在本次导航期间使用。
                    focus.properties =
                        CoCreateInstance(&CLSID_AccPropServices, None, CLSCTX_INPROC_SERVER).ok();
                    return Ok(Some(focus));
                }
            }
        }
        Ok(None)
    }

    pub fn describe_button(&mut self, button: Option<&Button>) {
        let Some(props) = &self.properties else {
            return;
        };
        if self.button.as_ref() == button {
            return;
        }
        // 只在焦点语义变化时更新 MSAA，不改输入窗标题，也不为每个 View 创建 HWND。
        self.button = button.cloned();
        let client = OBJID_CLIENT.0 as u32;
        // SAFETY: 本线程持有输入窗和 COM 接口；服务在调用内复制字符串，导航退出前清除标注。
        unsafe {
            let _ = props.ClearHwndProps(
                self.input,
                client,
                CHILDID_SELF,
                &[PROPID_ACC_NAME, PROPID_ACC_DESCRIPTION],
            );
            if let Some(button) = button {
                let name = HSTRING::from(button.accessible_name.as_deref().unwrap_or("按钮"));
                let mut description = String::from("按钮");
                if button.selected {
                    description.push_str("，已选中");
                }
                if let Some(hold) = button.hold {
                    description.push_str(if hold.repeat_ms.is_some() {
                        "，按住重复触发"
                    } else {
                        "，可长按"
                    });
                }
                let _ =
                    props.SetHwndPropStr(self.input, client, CHILDID_SELF, PROPID_ACC_NAME, &name);
                let _ = props.SetHwndPropStr(
                    self.input,
                    client,
                    CHILDID_SELF,
                    PROPID_ACC_DESCRIPTION,
                    &HSTRING::from(description),
                );
                NotifyWinEvent(
                    EVENT_OBJECT_FOCUS,
                    self.input,
                    OBJID_CLIENT.0,
                    CHILDID_SELF as i32,
                );
            }
        }
    }

    pub fn allow_preferences(&self) {
        if foreground_window() != self.input {
            return;
        }
        #[cfg(test)]
        if tests::FOREGROUND.get().is_some() {
            tests::PREFERENCES_GRANTED.set(true);
            return;
        }
        // 偏好窗口在另一线程异步打开。归还焦点前仅授权本进程，避免开窗失败时 Island 滞留前台。
        // SAFETY: 仅在输入窗仍占前台时，使用系统返回的本进程 PID；最终激活由 USER32 裁决。
        unsafe {
            let _ = AllowSetForegroundWindow(GetCurrentProcessId());
        }
    }
}

impl Drop for KeyboardFocus {
    fn drop(&mut self) {
        self.describe_button(None);
        let _ = focusable(self.input, false);
        // SAFETY: 输入窗归本线程所有；先前 HWND 随时可能失效或被复用，归还前复核可见性及 PID。
        unsafe {
            let returned = self.previous.is_some_and(|(hwnd, owner)| {
                visible_window(hwnd).is_some_and(|(pid, _)| pid == owner)
                    // 用户已通过点击或 Alt+Tab 切走时，不从新前台抢回焦点。
                    && foreground_window() == self.input
                    && request_foreground(hwnd)
            });
            // SetFocus(None) 只清除键盘焦点。仅当仍占前台时由系统另选窗口，再无激活地恢复输入窗。
            if !returned
                && foreground_window() == self.input
                && ShowWindow(self.input, SW_HIDE).as_bool()
            {
                let _ = ShowWindow(self.input, SW_SHOWNA);
            }
            if GetFocus() == self.input {
                let _ = SetFocus(None);
            }
        }
    }
}

pub(super) fn navigation_key(
    key: VIRTUAL_KEY,
    modifiers: HOT_KEY_MODIFIERS,
) -> Option<NavigationKey> {
    use NavigationKey::*;
    match modifiers {
        MOD_CONTROL if key == VK_OEM_COMMA => return Some(Preferences),
        MOD_SHIFT if key == VK_F10 => return Some(ContextMenu),
        MOD_SHIFT if key == VK_TAB => return Some(BackTab),
        HOT_KEY_MODIFIERS(0) => {}
        _ => return None,
    }
    Some(match key {
        VK_TAB => Tab,
        VK_LEFT => Left,
        VK_RIGHT => Right,
        VK_UP => Up,
        VK_DOWN => Down,
        VK_PRIOR => PageUp,
        VK_NEXT => PageDown,
        VK_ESCAPE => Escape,
        VK_SPACE => Space,
        VK_RETURN => Enter,
        VK_APPS => Preferences,
        _ => return None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use island_core::HotkeyConfig;
    use std::cell::Cell;

    thread_local! {
        pub(crate) static FOREGROUND: Cell<Option<HWND>> = const { Cell::new(None) };
        pub(crate) static DENY_FOREGROUND: Cell<bool> = const { Cell::new(false) };
        pub(crate) static PREFERENCES_GRANTED: Cell<bool> = const { Cell::new(false) };
    }

    fn message(id: usize, key: Hotkey) -> MSG {
        MSG {
            message: WM_HOTKEY,
            wParam: WPARAM(id),
            lParam: LPARAM(((key.vk() << 16) | key.modifiers()) as isize),
            ..Default::default()
        }
    }

    #[test]
    fn menu_and_preferences_use_distinct_keyboard_commands() {
        use NavigationKey::*;
        let plain = HOT_KEY_MODIFIERS(0);
        for (key, modifiers, expected) in [
            (VK_TAB, plain, Some(Tab)),
            (VK_TAB, MOD_SHIFT, Some(BackTab)),
            (VK_PRIOR, plain, Some(PageUp)),
            (VK_NEXT, plain, Some(PageDown)),
            (VK_APPS, plain, Some(Preferences)),
            (VK_F10, MOD_SHIFT, Some(ContextMenu)),
            (VK_F10, plain, None),
            (VK_OEM_COMMA, MOD_CONTROL, Some(Preferences)),
            (VK_OEM_COMMA, plain, None),
            (VK_OEM_COMMA, MOD_CONTROL | MOD_SHIFT, None),
            (VK_SPACE, MOD_CONTROL, None),
            (VK_SPACE, MOD_SHIFT, None),
            (VK_RETURN, MOD_ALT, None),
            (VK_LEFT, MOD_WIN, None),
        ] {
            assert_eq!(navigation_key(key, modifiers), expected);
        }
    }

    #[test]
    fn expansion_grant_expires_on_focus_change_new_trigger_or_reload() {
        let mut keys = Hotkeys::<()>::default();
        let plugin: Arc<str> = "timer".into();
        let id = ActivityId::new("timer", "main");
        let commands = Arc::new(CommandTargets::from([(
            "timer.start@a".into(),
            CommandTarget::Action("start".into()),
        )]));
        keys.commands(plugin.clone(), 1, commands.clone());
        let action = keys.target("timer.start@a").unwrap();
        assert!(keys.target("timer.start@b").is_none());
        FOREGROUND.set(Some(HWND::default()));
        let serial = keys.trigger(&action);
        FOREGROUND.set(Some(HWND(1 as _)));
        assert!(!keys.allow_expand(&id, 1, serial));
        let serial = keys.trigger(&action);
        keys.trigger(&Target::Pause);
        assert!(!keys.allow_expand(&id, 1, serial));
        let serial = keys.trigger(&action);
        assert!(keys.allow_expand(&id, 1, serial));
        assert!(!keys.allow_expand(&id, 1, serial));
        let serial = keys.trigger(&action);
        keys.commands(plugin.clone(), 2, commands);
        assert!(!keys.allow_expand(&id, 1, serial));
        keys.commands(plugin.clone(), 1, Arc::default());
        assert!(keys.target("timer.start@a").is_some());
        keys.commands(plugin, 3, Arc::default());
        assert!(keys.target("timer.start@a").is_none());
        FOREGROUND.set(None);
    }

    #[test]
    fn registration_keeps_the_old_binding_until_the_replacement_succeeds() {
        struct Guard<'a>(&'a Cell<u8>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }
        let live = Cell::new(0);
        let register = |_: i32, _: Hotkey| {
            live.set(live.get() + 1);
            Ok(Guard(&live))
        };
        let mut keys = Hotkeys::default();
        let bindings = |c| Bindings::from([(PREFERENCES.into(), c)]);
        let original = HotkeyConfig {
            enabled: true,
            binding: "Ctrl+Alt+P".parse().unwrap(),
        };
        let replacement = HotkeyConfig {
            binding: "Ctrl+Alt+Space".parse().unwrap(),
            ..original
        };
        assert_eq!(
            keys.apply(bindings(original), register)[PREFERENCES],
            HotkeyStatus::Registered(original.binding)
        );
        assert!(keys.matched(&message(1, original.binding)).is_some());
        let conflict = keys.apply(bindings(replacement), |_, _| {
            assert_eq!(live.get(), 1);
            Err(windows::core::Error::from_hresult(
                ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult(),
            ))
        });
        assert_eq!(
            conflict[PREFERENCES],
            HotkeyStatus::Conflict {
                requested: replacement.binding,
                active: Some(original.binding)
            }
        );
        assert!(keys.matched(&message(1, original.binding)).is_some());
        assert_eq!(
            keys.apply(bindings(original), |_, _| unreachable!())[PREFERENCES],
            HotkeyStatus::Registered(original.binding)
        );
        assert_eq!(
            keys.apply(bindings(replacement), |id, key| {
                assert_eq!(live.get(), 1);
                register(id, key)
            })[PREFERENCES],
            HotkeyStatus::Registered(replacement.binding)
        );
        assert_eq!(live.get(), 1);
        assert!(keys.matched(&message(1, original.binding)).is_none());
        assert!(keys.matched(&message(2, original.binding)).is_none());
        assert!(keys.matched(&message(3, replacement.binding)).is_some());
        assert!(
            keys.apply(
                bindings(HotkeyConfig {
                    enabled: false,
                    ..replacement
                }),
                |_, _| unreachable!()
            )
            .is_empty()
        );
        assert_eq!(live.get(), 0);
        assert!(keys.matched(&message(3, replacement.binding)).is_none());
    }
}
