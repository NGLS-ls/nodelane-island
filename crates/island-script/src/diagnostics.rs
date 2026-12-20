//! Read-only observations. The reader never enters a VM or waits for the lifecycle thread.
use crate::{
    Discovery, GenerationState, HostError, PluginRouter, PluginSpec, PrefsCapabilities,
    RejectedEntry,
    mailbox::{event, signal},
};
use island_core::{
    DockPosition, IslandScale, MinimalThreshold, MonitorPolicy, ReducedMotionPolicy,
    activity::{DetachedGroup, HostCommand, Residency},
    hotkey::{Bindings, CommandTarget, CommandTargets},
    prefs::{PluginHealth, window::Activity},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, OwnedHandle},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    time::{Instant, SystemTime},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::Threading::{ResetEvent, WaitForSingleObject},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct PluginLogEntry {
    pub time: SystemTime,
    pub generation: Option<u64>,
    pub level: LogLevel,
    pub message: Arc<str>,
}

#[derive(Clone, Debug)]
pub struct PluginDiagnostics {
    pub spec: Arc<PluginSpec>,
    pub generation: Option<u64>,
    pub health: PluginHealth,
    pub listens_to_settings: bool,
    pub notification_sources: BTreeMap<String, bool>,
    pub notification_defaults: Vec<String>,
    /// 仅在该代插件已处理 Settings 后递增，避免用写入请求时的旧状态生成预览。
    pub settings_revision: u64,
    pub capabilities: PrefsCapabilities,
    pub activities: Vec<Activity>,
    pub commands: Arc<CommandTargets>,
    pub recent_log: Vec<PluginLogEntry>,
    /// Last observed default, including the previous session. None means not yet observed.
    pub reported_priority: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub reason: String,
}

impl From<&crate::DiscoveryError> for ConfigDiagnostic {
    fn from(error: &crate::DiscoveryError) -> Self {
        Self {
            path: error.path().to_owned(),
            line: error.line(),
            reason: error.to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalPreferences {
    pub auto_hide_dock: bool,
    pub avoid_close_buttons: bool,
    pub expand_on_hover: bool,
    pub monitor_policy: MonitorPolicy,
    pub dock_position: DockPosition,
    pub scale: IslandScale,
    pub minimal_threshold: MinimalThreshold,
    pub reduced_motion: ReducedMotionPolicy,
    pub hide_policy: island_core::stage::HidePolicy,
    pub hotkey: Bindings,
    pub hotkey_error: Option<ConfigDiagnostic>,
    /// 路由错误不代表插件加载失败，不应阻止清理失效的 Placement。
    pub notification_error_line: Option<usize>,
    pub local_plugins: Vec<PathBuf>,
    pub local_plugins_error_line: Option<usize>,
}

impl Default for GlobalPreferences {
    fn default() -> Self {
        Self {
            auto_hide_dock: false,
            avoid_close_buttons: true,
            expand_on_hover: false,
            monitor_policy: MonitorPolicy::default(),
            dock_position: DockPosition::default(),
            scale: IslandScale::default(),
            minimal_threshold: MinimalThreshold::default(),
            reduced_motion: ReducedMotionPolicy::default(),
            hide_policy: island_core::stage::HidePolicy::default(),
            hotkey: Bindings::default(),
            hotkey_error: None,
            notification_error_line: None,
            local_plugins: Vec::new(),
            local_plugins_error_line: None,
        }
    }
}

/// 只传撤销条所需的显示信息，凭据及回滚内容留在写入线程。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoNotice {
    pub id: u64,
    pub title: String,
    pub expires: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct DiagnosticsSnapshot {
    pub globals: GlobalPreferences,
    /// 目录与各插件可能还在分批发布，此时不能断定未见的插件已卸载。
    pub scanning: bool,
    pub placements: Vec<DetachedGroup>,
    pub undo: Option<UndoNotice>,
    pub writer_error: Option<Arc<str>>,
    /// 沿用诊断目录 BTreeMap 的插件 id 升序。
    pub plugins: Vec<PluginDiagnostics>,
    pub rejected: Vec<RejectedEntry>,
    /// The watcher retains the last valid configuration while this is present.
    pub config_error: Option<ConfigDiagnostic>,
}

impl DiagnosticsSnapshot {
    pub fn plugin(&self, id: &str) -> Option<&PluginDiagnostics> {
        let i = self
            .plugins
            .binary_search_by(|p| p.spec.id.as_str().cmp(id))
            .ok()?;
        Some(&self.plugins[i])
    }
}

/// 每个订阅独占一个手动复位事件；生产者只置位，由后台订阅读者按需构建快照。
pub struct DiagnosticsSubscription {
    router: PluginRouter,
    ready: Arc<OwnedHandle>,
}

impl DiagnosticsSubscription {
    pub fn wake_handle(&self) -> BorrowedHandle<'_> {
        self.ready.as_handle()
    }

    /// 窗口只消费选中插件的日志，列表仍按全部插件的历史计算健康状态。
    pub fn try_take(&self, detail: Option<&str>) -> Option<DiagnosticsSnapshot> {
        let handle = HANDLE(self.ready.as_raw_handle());
        // SAFETY: 订阅持有事件；先复位再读快照，读到一半发生的变更会留下下一次唤醒。
        unsafe {
            if WaitForSingleObject(handle, 0) != WAIT_OBJECT_0 {
                return None;
            }
            ResetEvent(handle).expect("owned diagnostics event");
        }
        Some(self.router.snapshot(|id| detail == Some(id)))
    }
}

impl From<RejectedEntry> for PluginHealth {
    fn from(entry: RejectedEntry) -> Self {
        Self::Unloaded {
            path: entry.path,
            reason: match entry.line {
                Some(line) => format!("第 {line} 行：{}", entry.reason).into(),
                None => entry.reason.into(),
            },
        }
    }
}

#[derive(Default)]
pub(crate) struct History {
    log: Mutex<VecDeque<PluginLogEntry>>,
    pub abandoned: AtomicU64,
}

impl History {
    pub fn record(&self, generation: Option<u64>, level: LogLevel, message: &str) {
        const CAPACITY: usize = 32;
        let mut log = self.log.lock().expect("plugin log");
        if log.len() == CAPACITY {
            log.pop_front();
        }
        log.push_back(PluginLogEntry {
            time: SystemTime::now(),
            generation,
            level,
            message: (&message[..message.floor_char_boundary(4096)]).into(),
        });
    }
}

#[derive(Default)]
pub(crate) struct Observations {
    pub settings_revision: AtomicU64,
    pub watchdog_hits: AtomicU64,
    pub fatal: OnceLock<Arc<str>>,
    published: Mutex<Published>,
}

impl Observations {
    pub fn published(&self) -> std::sync::MutexGuard<'_, Published> {
        self.published.lock().expect("published Activities")
    }
}

#[derive(Default)]
pub(crate) struct Published {
    activities: BTreeMap<Arc<str>, Arc<str>>,
    prefix: Option<String>,
    pub commands: Arc<CommandTargets>,
}

impl Published {
    pub fn enable_commands(&mut self, prefix: String, actions: &[crate::PluginCommand]) {
        // 顶层可能先发布活动再报错，成功后才一次性开放已有活动和自定义操作。
        let targets = Arc::make_mut(&mut self.commands);
        for action in actions {
            targets.insert(action.key.clone(), CommandTarget::Action(action.id.clone()));
        }
        for id in self.activities.keys() {
            targets.insert(
                activity_key(&prefix, id),
                CommandTarget::Activity(id.clone()),
            );
        }
        self.prefix = Some(prefix);
    }

    pub fn update(&mut self, command: &HostCommand) -> bool {
        let (id, live) = match command {
            HostCommand::Upsert(a) => {
                // 内容刷新不重建路由；换渠道只需刷新诊断。
                if let Some(previous) = self.activities.insert(a.id.id.clone(), a.channel.clone()) {
                    return previous != a.channel;
                }
                (&a.id.id, true)
            }
            HostCommand::End(id) if self.activities.remove(&id.id).is_some() => (&id.id, false),
            _ => return false,
        };
        if let Some(prefix) = &self.prefix {
            let key = activity_key(prefix, id);
            let targets = Arc::make_mut(&mut self.commands);
            if live {
                targets.insert(key, CommandTarget::Activity(id.clone()));
            } else {
                targets.remove(&key);
            }
        }
        true
    }
}

fn activity_key(prefix: &str, id: &str) -> Arc<str> {
    // 已有 Activity ID 可含控制字符；转义后写入单行配置，保留原 ID 用于路由。
    format!("{prefix}{}", id.escape_debug()).into()
}

#[derive(Clone)]
struct Entry {
    spec: Arc<PluginSpec>,
    history: Arc<History>,
    launch_error: Option<Arc<str>>,
}

#[derive(Default)]
struct Catalog {
    scan_complete: bool,
    globals: GlobalPreferences,
    undo: Option<UndoNotice>,
    writer_error: Option<Arc<str>>,
    entries: BTreeMap<String, Entry>,
    rejected: Vec<RejectedEntry>,
    config_error: Option<ConfigDiagnostic>,
    quarantine: Option<(String, PluginHealth)>,
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    catalog: RwLock<Catalog>,
    priorities: RwLock<BTreeMap<String, u8>>,
    placements: RwLock<Vec<DetachedGroup>>,
    subscribers: Mutex<Vec<Weak<OwnedHandle>>>,
    priority_wake: OnceLock<Weak<SyncSender<()>>>,
}

impl Diagnostics {
    pub fn plugin_spec(&self, id: &str) -> Option<Arc<PluginSpec>> {
        self.catalog
            .read()
            .expect("plugin catalog")
            .entries
            .get(id)
            .map(|e| e.spec.clone())
    }

    pub fn scan_complete(&self, complete: bool) {
        self.catalog.write().expect("plugin catalog").scan_complete = complete;
        self.changed();
    }

    pub fn changed(&self) {
        let subscribers = self.subscribers.lock().expect("diagnostic subscriptions");
        for handle in subscribers.iter().filter_map(Weak::upgrade) {
            signal(&handle);
        }
    }

    pub fn remember(&self, spec: &PluginSpec) -> Arc<History> {
        let mut catalog = self.catalog.write().expect("plugin catalog");
        let entry = catalog
            .entries
            .entry(spec.id.clone())
            .and_modify(|entry| {
                // 旧线程即使稍后才被放弃，日志和放弃计数也只归原来源。
                if entry.spec.origin != spec.origin {
                    entry.history = Arc::default();
                    entry.launch_error = None;
                }
                entry.spec = Arc::new(spec.clone());
            })
            .or_insert_with(|| Entry {
                spec: Arc::new(spec.clone()),
                history: Arc::default(),
                launch_error: None,
            });
        let history = entry.history.clone();
        drop(catalog);
        self.changed();
        history
    }

    pub fn forget(&self, plugin: &str) {
        self.catalog
            .write()
            .expect("plugin catalog")
            .entries
            .remove(plugin);
        self.changed();
    }

    pub fn failed_replacement(&self, candidate: &PluginSpec) {
        let mut catalog = self.catalog.write().expect("plugin catalog");
        let Catalog {
            entries, rejected, ..
        } = &mut *catalog;
        if let Some(old) = entries.get(&candidate.id)
            && old.spec.origin != candidate.origin
        {
            // 只移除被误列为冲突的在用入口；原文件本身的解析错误仍须展示。
            let current = &old.spec.source;
            rejected.retain(|r| r.path != *current || r.retains_source(current));
            rejected.push(RejectedEntry::failed_replacement(candidate, current));
        }
    }

    pub fn launch_error(&self, plugin: &str, error: Option<Arc<str>>) {
        if let Some(entry) = self
            .catalog
            .write()
            .expect("plugin catalog")
            .entries
            .get_mut(plugin)
        {
            if let Some(e) = &error {
                entry.history.record(None, LogLevel::Error, e);
            }
            entry.launch_error = error;
        }
        self.changed();
    }

    pub fn scanned(&self, found: &mut Discovery) {
        let mut catalog = self.catalog.write().expect("plugin catalog");
        catalog.globals = GlobalPreferences {
            auto_hide_dock: found.auto_hide_dock,
            avoid_close_buttons: found.avoid_close_buttons,
            expand_on_hover: found.expand_on_hover,
            monitor_policy: found.monitor_policy,
            dock_position: found.dock_position,
            scale: found.scale,
            minimal_threshold: found.minimal_threshold,
            reduced_motion: found.reduced_motion,
            hide_policy: found.hide_policy.clone(),
            // 非法快捷键仅保留上一次请求，单独暴露错误，不锁住其余偏好。
            hotkey: found
                .hotkey
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| catalog.globals.hotkey.clone()),
            hotkey_error: found.hotkey.as_ref().err().map(Into::into),
            notification_error_line: found.notification_error_line,
            local_plugins: found.local_plugins.clone(),
            local_plugins_error_line: found.local_plugins_error_line,
        };
        catalog.rejected = std::mem::take(&mut found.rejected);
        catalog.config_error = None;
        drop(catalog);
        self.changed();
    }

    pub fn config_error(&self, error: ConfigDiagnostic) {
        self.catalog.write().expect("plugin catalog").config_error = Some(error);
        self.changed();
    }

    pub fn command_hotkey(&self, key: &str) -> Option<island_core::Hotkey> {
        let catalog = self.catalog.read().expect("plugin catalog");
        let config = catalog.globals.hotkey.get(key)?;
        config.enabled.then_some(config.binding)
    }

    pub fn quarantine(&self, suspect: Option<(String, PluginHealth)>) {
        self.catalog.write().expect("plugin catalog").quarantine = suspect;
        self.changed();
    }
    pub fn is_quarantined(&self, id: &str) -> bool {
        let catalog = self.catalog.read().expect("plugin catalog");
        catalog
            .quarantine
            .as_ref()
            .is_some_and(|(plugin, _)| plugin == id)
            && catalog
                .entries
                .get(id)
                .is_some_and(|e| e.spec.policy.enabled)
    }
    pub fn reported(&self, state: &GenerationState, priority: u8) {
        let wake = self.priority_wake.get().and_then(Weak::upgrade);
        let mut priorities = self.priorities.write().expect("reported Priorities");
        if !state.is_active() || priorities.get(&state.plugin) == Some(&priority) {
            return;
        }
        priorities.insert(state.plugin.clone(), priority);
        drop(priorities);
        self.changed();
        if let Some(wake) = wake {
            let _ = wake.try_send(());
        }
    }
}

impl PluginRouter {
    pub fn subscribe_diagnostics(&self) -> Result<DiagnosticsSubscription, HostError> {
        let ready = Arc::new(event(true)?);
        let mut subscribers = self
            .diagnostics
            .subscribers
            .lock()
            .expect("diagnostic subscriptions");
        subscribers.retain(|s| s.strong_count() != 0);
        subscribers.push(Arc::downgrade(&ready));
        signal(&ready);
        Ok(DiagnosticsSubscription {
            router: self.clone(),
            ready,
        })
    }

    pub fn notify_diagnostics(&self) {
        self.diagnostics.changed();
    }

    pub fn set_undo(&self, undo: Option<UndoNotice>) {
        self.diagnostics
            .catalog
            .write()
            .expect("plugin catalog")
            .undo = undo;
        self.notify_diagnostics();
    }

    pub fn report_writer_error(&self, error: Option<String>) {
        let mut catalog = self.diagnostics.catalog.write().expect("plugin catalog");
        // 同文案的两次拒绝也要各自撤回一次待确认值；重复读取快照则共享原事件身份。
        if error.is_some() || catalog.writer_error.is_some() {
            catalog.writer_error = error.map(Arc::from);
            drop(catalog);
            self.notify_diagnostics();
        }
    }

    pub fn plugin_spec(&self, id: &str) -> Option<Arc<PluginSpec>> {
        self.diagnostics.plugin_spec(id)
    }

    pub fn has_command(&self, key: &str) -> bool {
        let Some((plugin, _)) = key.split_once('.') else {
            return false;
        };
        let Some(spec) = self.plugin_spec(plugin) else {
            return false;
        };
        // 停用的插件仍可配置静态操作；自动入口必须由当前来源实际发布。
        spec.commands.iter().any(|c| c.key.as_ref() == key)
            || key.starts_with(&spec.activity_key_prefix())
                && self.generation(plugin).is_some_and(|g| {
                    g.is_active() && g.observations.published().commands.contains_key(key)
                })
    }

    pub fn report_config_error(&self, error: ConfigDiagnostic) {
        self.diagnostics.config_error(error);
    }

    pub fn has_config_error(&self) -> bool {
        self.diagnostics
            .catalog
            .read()
            .expect("plugin catalog")
            .config_error
            .is_some()
    }

    /// Revalidate a delayed write against the listening generation's own Header. A reload
    /// during validation can retire this inbox, but cannot redirect this event to its successor.
    pub fn update_live_settings(
        &self,
        plugin: &str,
        overrides: &toml::Table,
        touched: &[String],
    ) -> Result<(), island_core::prefs::ValidationError> {
        if let Some(g) = self.generation(plugin)
            && g.is_active()
            && g.settings_listeners.load(Ordering::Acquire) != 0
        {
            let values = crate::discovery::validate_edits(
                &g.schema,
                overrides,
                touched.iter().map(String::as_str),
            )?;
            g.deliver_settings(values, None);
        }
        Ok(())
    }
    pub fn diagnostics(&self) -> DiagnosticsSnapshot {
        self.snapshot(|_| true)
    }

    /// 仅在详情读配置失败时取回已投递的 Settings，不能把接任代的值套到旧 Header 上。
    pub fn delivered_settings(&self, plugin: &PluginDiagnostics) -> Option<toml::Table> {
        let g = self.generation(&plugin.spec.id)?;
        if Some(g.handle) != plugin.generation || !g.is_active() {
            return None;
        }
        g.delivered_settings
            .lock()
            .expect("delivered Settings")
            .as_ref()
            .map(|(_, values)| values.clone())
    }

    fn snapshot(&self, include_log: impl Fn(&str) -> bool) -> DiagnosticsSnapshot {
        let (entries, quarantine, mut snapshot) = {
            let c = self.diagnostics.catalog.read().expect("plugin catalog");
            (
                c.entries.values().cloned().collect::<Vec<_>>(),
                c.quarantine.clone(),
                DiagnosticsSnapshot {
                    scanning: !c.scan_complete,
                    rejected: c.rejected.clone(),
                    config_error: c.config_error.clone(),
                    globals: c.globals.clone(),
                    undo: c.undo.clone(),
                    writer_error: c.writer_error.clone(),
                    ..Default::default()
                },
            )
        };
        snapshot.placements = self
            .diagnostics
            .placements
            .read()
            .expect("Placements")
            .clone();
        let detached: BTreeSet<_> = snapshot
            .placements
            .iter()
            .flat_map(|g| &g.members)
            .map(|a| (a.plugin.as_ref(), a.id.as_ref()))
            .collect();
        snapshot.plugins = entries
            .into_iter()
            .map(|entry| {
                let id = &entry.spec.id;
                let (generation, visible) = self.presentations(id);
                // 目录快照与路由分两次读取。换源交接期间不能把新 VM 的能力挂到旧 Header。
                let current = generation
                    .as_deref()
                    .filter(|g| Arc::ptr_eq(&entry.history, &g.history));
                let active = current.filter(|g| g.is_active());
                let (activities, commands) = active
                    .map(|g| {
                        let published = g.observations.published();
                        let activities = published
                            .activities
                            .iter()
                            .map(|(local, requested)| {
                                let (channel, resident) =
                                    entry.spec.policy.activity_channel(requested);
                                // 折叠或 Hidden 时也可能没有 Presentation，不能据此丢弃有效分组。
                                let enabled = resident != Residency::Off;
                                Activity {
                                    id: local.clone(),
                                    channel,
                                    detached: enabled
                                        && detached.contains(&(id.as_str(), local.as_ref())),
                                    presentation: visible.get(local).copied().filter(|_| enabled),
                                }
                            })
                            .collect();
                        (activities, published.commands.clone())
                    })
                    .unwrap_or_default();
                let log = entry.history.log.lock().expect("plugin log");
                let health = if !entry.spec.policy.enabled {
                    PluginHealth::Disabled
                } else if let Some((_, health)) =
                    quarantine.as_ref().filter(|(plugin, _)| plugin == id)
                {
                    health.clone()
                } else {
                    health(current, &entry, &log)
                };
                let detail = include_log(id);
                let recent_log = if detail {
                    log.iter().cloned().collect()
                } else {
                    Vec::new()
                };
                drop(log);
                let reported_priority = self
                    .diagnostics
                    .priorities
                    .read()
                    .expect("reported Priorities")
                    .get(id)
                    .copied();
                let (notification_sources, notification_defaults) = active
                    .filter(|_| detail)
                    .map(|g| g.notifications.choices(g.handle))
                    .unwrap_or_default();
                PluginDiagnostics {
                    spec: entry.spec,
                    health,
                    activities,
                    commands,
                    reported_priority,
                    recent_log,
                    generation: current.map(|g| g.handle),
                    notification_sources,
                    notification_defaults,
                    settings_revision: active.map_or(0, GenerationState::settings_revision),
                    capabilities: active.map(|g| g.inbox.capabilities()).unwrap_or_default(),
                    listens_to_settings: active
                        .is_some_and(|g| g.settings_listeners.load(Ordering::Acquire) > 0),
                }
            })
            .collect();
        snapshot
    }

    /// Supply the remembered defaults before starting the installed plugins.
    pub fn restore_priorities(&self, priorities: BTreeMap<String, u8>) {
        *self
            .diagnostics
            .priorities
            .write()
            .expect("reported Priorities") = priorities;
        self.notify_diagnostics();
    }

    /// Wake a background reader on change. The publisher never waits for the reader.
    pub fn on_reported_priority(&self, wake: &Arc<SyncSender<()>>) -> bool {
        self.diagnostics
            .priority_wake
            .set(Arc::downgrade(wake))
            .is_ok()
    }

    /// Take the latest complete observation, even when the wake came from a retired generation.
    pub fn reported_priorities(&self) -> BTreeMap<String, u8> {
        self.diagnostics
            .priorities
            .read()
            .expect("reported Priorities")
            .clone()
    }

    pub fn set_placements(&self, groups: &[DetachedGroup]) {
        let mut saved = self.diagnostics.placements.write().expect("Placements");
        if *saved != groups {
            groups.clone_into(&mut saved);
            drop(saved);
            self.notify_diagnostics();
        }
    }
}

fn health(
    generation: Option<&GenerationState>,
    entry: &Entry,
    log: &VecDeque<PluginLogEntry>,
) -> PluginHealth {
    let fatal = generation
        .and_then(|g| g.observations.fatal.get())
        .or_else(|| {
            entry
                .launch_error
                .as_ref()
                .filter(|_| generation.is_none_or(|g| !g.is_active()))
        });
    if let Some(error) = fatal {
        return PluginHealth::Fatal {
            error: error.clone(),
        };
    }
    let Some(g) = generation else {
        return PluginHealth::Disabled;
    };
    if !g.is_active() {
        return PluginHealth::Fatal {
            error: "插件线程已退出".into(),
        };
    }
    let recent_errors = log
        .iter()
        .filter(|l| {
            l.level == LogLevel::Error
                && (l.generation == Some(g.handle)
                    || l.generation.is_none() && entry.launch_error.is_some())
        })
        .count();
    let watchdog_hits = g.observations.watchdog_hits.load(Ordering::Acquire);
    let abandoned_generations = entry.history.abandoned.load(Ordering::Acquire);
    if (recent_errors, watchdog_hits, abandoned_generations) == (0, 0, 0) {
        PluginHealth::Running
    } else {
        PluginHealth::Warning {
            recent_errors,
            watchdog_hits,
            abandoned_generations,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watchdog::Watchdog;
    use std::sync::mpsc;

    #[test]
    fn live_settings_win_over_a_scan_already_in_progress_but_not_a_later_external_edit() {
        use island_core::prefs::{SettingKind, SettingSpec, SettingValue, SettingsSchema};
        let schema = SettingsSchema::new(vec![(
            "n".into(),
            SettingSpec {
                label: "N".into(),
                description: None,
                group: None,
                default: SettingValue::Integer(1),
                kind: SettingKind::Number(Default::default()),
            },
        )])
        .unwrap();
        let watchdog = Watchdog::start().unwrap();
        let generation = GenerationState::register(
            "clock",
            schema,
            &watchdog,
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
        .unwrap();
        let values = |n: i64| {
            crate::discovery::validate_edits(&generation.schema, &toml::toml! { n = n }, ["n"])
                .unwrap()
        };
        let start = Instant::now();
        generation.deliver_settings(values(7), None);
        assert_eq!(
            generation.deliver_settings(values(1), Some(start)),
            values(7)
        );
        assert!(
            matches!(generation.inbox.pop(), Some(crate::PluginEvent::Settings(v)) if v == values(7))
        );
        assert!(generation.inbox.pop().is_none());
        let start = Instant::now();
        generation.deliver_settings(values(7), None);
        assert_eq!(
            generation.deliver_settings(values(1), Some(start)),
            values(7)
        );
        assert!(generation.inbox.pop().is_none());
        generation.deliver_settings(values(1), Some(Instant::now()));
        assert!(
            matches!(generation.inbox.pop(), Some(crate::PluginEvent::Settings(v)) if v == values(1))
        );
        generation.stop();
    }

    #[test]
    fn a_delayed_priority_notification_reads_the_successor_and_ignores_a_retired_report() {
        let router = PluginRouter::default();
        let watchdog = Watchdog::start().unwrap();
        let start = || {
            GenerationState::register(
                "clock",
                Default::default(),
                &watchdog,
                Arc::default(),
                router.diagnostics.clone(),
                Arc::default(),
            )
            .unwrap()
        };
        let (wake, changes) = mpsc::sync_channel(1);
        let wake = Arc::new(wake);
        assert!(router.on_reported_priority(&wake));
        let old = start();
        router.diagnostics.reported(&old, 10);
        old.stop();
        let new = start();
        router.diagnostics.reported(&new, 80);
        changes.try_recv().unwrap();
        router.diagnostics.reported(&old, 5);
        assert!(matches!(changes.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(
            router.reported_priorities(),
            BTreeMap::from([("clock".into(), 80)])
        );
        new.stop();
    }
}
