//! 偏好窗口和宿主之间的值边界。页面不持有文件、VM、凭据库或窗口句柄。
use super::{
    PluginHealth, PluginIcon, PrefsActionEvent, PrefsPage, PreviewResponse, PreviewUnavailable,
    SettingValue, SettingValues, SettingsSchema,
};
use crate::{
    DockPosition, Hotkey, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy,
    ReducedMotionPolicy,
    activity::{
        ActivityId, ChannelId, ChannelPolicy, DetachedGroup, InterruptionLevel, Presentation,
        Residency,
    },
    arbiter::PluginPolicy,
    stage::{HidePolicy, WindowMode},
    view::DecodedImage,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Target {
    /// 已有窗口只前置，首次打开显示起始页。
    #[default]
    Home,
    About,
    Import(PathBuf),
    Channel(ChannelId),
    Diagnostic(Arc<str>),
    Settings(Arc<str>),
    Welcome,
    PluginUpdates,
}

#[derive(Clone, Debug)]
pub struct Activity {
    pub id: Arc<str>,
    /// Arbiter 回退后的实际 Channel。
    pub channel: Arc<str>,
    pub presentation: Option<Presentation>,
    /// 关闭渠道保留 Placement，但不再是活跃的 Detached Blob 成员。
    pub detached: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PluginSource {
    #[default]
    Managed,
    Local(PathBuf),
    Development,
}

#[derive(Clone)]
pub struct Plugin {
    pub id: Arc<str>,
    pub origin: Arc<str>,
    pub name: String,
    pub version: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub source: PathBuf,
    pub source_kind: PluginSource,
    pub directory_plugin: bool,
    pub icon: Option<PluginIcon>,
    pub image: Option<Arc<DecodedImage>>,
    pub policy: PluginPolicy,
    pub schema: SettingsSchema,
    pub settings: SettingValues,
    /// 只投递已保存凭据的 Settings 键名，绝不回传密文或明文。
    pub secrets: BTreeSet<String>,
    pub notification_sources: BTreeMap<String, bool>,
    pub reported_priority: Option<u8>,
    pub activities: Vec<Activity>,
    pub health: PluginHealth,
    pub generation: Option<u64>,
    pub listens_to_settings: bool,
    /// 选中插件到收到首个会话快照之间，也能区分已注册动态页和纯静态插件。
    pub dynamic_preferences: bool,
    pub preview: bool,
    pub settings_revision: u64,
    pub log: String,
}

#[derive(Clone, Copy)]
pub struct Channel<'a> {
    pub name: &'a str,
    pub policy: ChannelPolicy,
    pub changed: bool,
    pub fullscreen: bool,
}

impl Plugin {
    pub fn channels<'a>(
        &'a self,
        target: Option<&ChannelId>,
    ) -> impl Iterator<Item = Channel<'a>> + use<'a> {
        let name = target
            .filter(|id| id.plugin == self.id)
            .map(|id| id.channel.as_ref());
        self.policy.preference_channels(&self.activities, name)
    }
}

impl PluginPolicy {
    /// 顺位校验与卡牌枚举共用同一渠道集合。停用插件仍可编辑保存值，不应用仲裁时的临时 off。
    pub fn preference_channels<'a>(
        &'a self,
        activities: &[Activity],
        target: Option<&str>,
    ) -> impl Iterator<Item = Channel<'a>> + use<'a> {
        let row = |name, base| {
            let prefs = self.channel_override(name);
            let policy = prefs.apply(base);
            // 手写配置中可能只有额外键或另一类渠道的字段，不能据此开放复原。
            let changed = match base {
                ChannelPolicy::Activity { .. } => prefs.resident.is_some(),
                ChannelPolicy::Alert { .. } => {
                    prefs.enabled.is_some()
                        || prefs.level.is_some()
                        || prefs.break_fullscreen.is_some()
                }
            };
            Channel {
                name,
                policy,
                changed,
                fullscreen: prefs.breaks_fullscreen(policy),
            }
        };
        // 有显式声明时，只补实际用到、被覆盖或从紧凑菜单直达的隐含渠道。
        let implicit = ChannelPolicy::IMPLICIT.map(|(name, base)| {
            if self.channels.contains_key(name) {
                return None;
            }
            let item = row(name, base);
            let needed = self.channels.is_empty()
                || item.changed
                || target == Some(name)
                || matches!(base, ChannelPolicy::Activity { .. })
                    && activities.iter().any(|a| &*a.channel == name);
            needed.then_some(item)
        });
        self.channels
            .iter()
            .map(move |(name, &base)| row(name, base))
            .chain(implicit.into_iter().flatten())
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub store: Arc<super::store::Catalog>,
    /// 只有显式开发目录中的 Lua 入口才允许从偏好窗口打开源码。
    pub dev_root: Option<PathBuf>,
    /// config.toml 中登记的本地插件路径（含失效或冲突项，按配置顺序）。
    pub local_plugins: Arc<[PathBuf]>,
    /// 仅诊断更新时重建，页面和预览回包共享同一份插件列表。
    pub plugins: Arc<[Plugin]>,
    /// 仅该插件附带完整的 Settings、凭据状态和日志；切换详情时避免渲染旧值。
    pub detail: Option<Arc<str>>,
    pub rejected: Arc<[PluginHealth]>,
    pub placements: Arc<[DetachedGroup]>,
    pub scanning: bool,
    pub hidden: bool,
    pub config_error: Option<String>,
    /// 每次失败分配独立 Arc，后续快照只克隆引用；相同文案的重试失败也是新事件。
    pub error: Option<Arc<str>>,
    pub environment: Environment,
    pub session: Option<Session>,
    /// 已交给当前偏好会话但尚未处理完的动作；离开前由窗口异步排空。
    pub actions_pending: bool,
    /// 仅保留可见卡牌的真实视图；桌面试发单独返回失败。
    pub previews: BTreeMap<ChannelId, Result<Arc<PreviewResponse>, PreviewUnavailable>>,
    pub trial_error: Option<(ChannelId, PreviewUnavailable)>,
    pub undo: Option<(u64, String)>,
}

#[derive(Clone)]
pub struct Session {
    pub plugin: Arc<str>,
    pub id: u64,
    pub page: Option<Arc<PrefsPage>>,
    /// 与 Snapshot::error 一样按事件保留身份，不能按脱敏后的通用提示去重。
    pub error: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: u32,
    pub name: String,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn label(&self, index: usize) -> String {
        let suffix = if self.primary {
            "（主显示器）"
        } else {
            ""
        };
        let name = self.name.trim();
        if name.is_empty() {
            format!("显示器 {index}{suffix}")
        } else {
            format!("{index} · {name}{suffix}")
        }
    }
}

/// 菜单、录制和确认框可跨快照存活，改绑双方都要保留操作时看到的原值。
pub type ShortcutSelection = (Arc<str>, Option<HotkeyConfig>);

#[derive(Clone)]
pub struct Shortcut {
    pub key: Arc<str>,
    pub plugin: Option<Arc<str>>,
    pub label: Arc<str>,
    pub description: Option<Arc<str>>,
    pub binding: Option<HotkeyConfig>,
    pub active: Option<Hotkey>,
    pub error: Option<String>,
    pub removed: bool,
}

impl Shortcut {
    pub fn selection(&self) -> ShortcutSelection {
        (self.key.clone(), self.binding)
    }

    pub fn host() -> Vec<Self> {
        crate::hotkey::HOST_COMMANDS
            .into_iter()
            .map(|(key, label)| Self {
                key: key.into(),
                plugin: None,
                label: label.into(),
                description: None,
                binding: None,
                active: None,
                error: None,
                removed: false,
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct Environment {
    pub monitor_policy: MonitorPolicy,
    pub monitors: Arc<[MonitorInfo]>,
    pub dock_position: DockPosition,
    pub scale: IslandScale,
    pub minimal_threshold: MinimalThreshold,
    pub auto_hide_dock: bool,
    pub avoid_close_buttons: bool,
    pub expand_on_hover: bool,
    pub reduced_motion: ReducedMotionPolicy,
    pub hide_policy: HidePolicy,
    pub autostart: bool,
    pub shortcuts: Arc<[Shortcut]>,
    /// 录制回传的宿主端点；无全局注册的独立窗口为零。
    pub hotkey_input: u64,
    pub captured_hotkey: Option<(u64, Hotkey)>,
    pub hotkey_error: Option<String>,
    pub notification_error: Option<String>,
    pub local_plugins_error: Option<String>,
    pub log_failed: bool,
    pub version: String,
    pub luajit: String,
    pub update: AppUpdate,
}

impl Default for Environment {
    fn default() -> Self {
        Self {
            monitor_policy: MonitorPolicy::default(),
            monitors: Arc::default(),
            dock_position: DockPosition::default(),
            scale: IslandScale::default(),
            minimal_threshold: MinimalThreshold::default(),
            auto_hide_dock: false,
            avoid_close_buttons: true,
            expand_on_hover: false,
            reduced_motion: ReducedMotionPolicy::default(),
            hide_policy: HidePolicy::default(),
            autostart: false,
            shortcuts: Shortcut::host().into(),
            hotkey_input: 0,
            captured_hotkey: None,
            hotkey_error: None,
            notification_error: None,
            local_plugins_error: None,
            log_failed: false,
            version: String::new(),
            luajit: String::new(),
            update: AppUpdate::default(),
        }
    }
}

/// 只允许下载和运行用户看到的这一份安装包；地址和保存路径由宿主决定。
#[derive(Clone, PartialEq, Eq)]
pub struct Installer {
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Default)]
pub enum AppUpdate {
    #[default]
    Disabled,
    Idle,
    Checking,
    Unpublished,
    Current,
    Available(Installer, Arc<str>, UpdateStage),
    Installing,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Offered,
    Downloading {
        id: u64,
        received: u64,
        bytes_per_second: u64,
    },
    Verifying,
    Ready,
    OnExit,
}

impl AppUpdate {
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Checking
                | Self::Installing
                | Self::Available(
                    _,
                    _,
                    UpdateStage::Downloading { .. } | UpdateStage::Verifying
                )
        )
    }
}

#[derive(Clone, Copy)]
pub enum ChannelEdit {
    Resident(Residency),
    Level(InterruptionLevel),
    Enabled(bool),
    BreakFullscreen(bool),
    Reset,
}

#[derive(Clone)]
pub enum Open {
    Config,
    Logs,
    State,
    Source(PathBuf),
}

/// 来源和槽名一起绑定，防止迟到的编辑投给同 ID 的另一个来源。
#[derive(Clone, Hash)]
pub struct SecretSlot {
    pub origin: Arc<str>,
    pub name: String,
}

// 动作可能含一次性凭据；命令及承载它的输入事件都不能派生 Debug。
#[derive(Clone)]
pub enum Command {
    Store(super::store::Action),
    Resume,
    Reload(Arc<str>),
    Retry(Arc<str>),
    Enable(Arc<str>, bool),
    AddLocalPlugin(PathBuf),
    RemoveLocalPlugin(PathBuf),
    NotificationSource(u64, String, bool),
    Priorities(Vec<(Arc<str>, Option<u8>)>),
    Return(Vec<ActivityId>),
    Prune(Vec<ActivityId>),
    Channel(ChannelId, ChannelEdit),
    VisibleChannels(Vec<ChannelId>),
    TestAlert(ChannelId),
    // 只看渠道与诊断时，读取详情但不启动插件偏好会话。
    Inspect(Arc<str>),
    Select(Option<Arc<str>>),
    // UI 仍在显示旧页时，迟到的动作不能改写新会话。
    Action {
        session: u64,
        event: PrefsActionEvent,
    },
    Setting {
        plugin: Arc<str>,
        key: String,
        value: Option<SettingValue>,
    },
    Secret {
        plugin: Arc<str>,
        key: String,
        expected_slot: SecretSlot,
        value: Option<String>,
    },
    Undo(u64),
    Monitor(MonitorPolicy),
    DockPosition(DockPosition),
    Scale(IslandScale),
    MinimalThreshold(MinimalThreshold),
    AutoHideDock(bool),
    AvoidCloseButtons(bool),
    ExpandOnHover(bool),
    Motion(ReducedMotionPolicy),
    WindowHide(WindowMode, bool),
    ScreenshotHide(bool),
    AllowApp(WindowMode, String, bool),
    Autostart(bool),
    Hotkey {
        target: ShortcutSelection,
        next: Option<HotkeyConfig>,
        replace: Option<ShortcutSelection>,
    },
    Accessibility,
    Open(Open),
    CheckUpdate,
    DownloadUpdate(Installer),
    CancelDownload(u64),
    UpdateOnExit(Installer, bool),
    InstallUpdate(Installer),
}
