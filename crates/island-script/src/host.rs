use crate::{
    ConfigDiagnostic, DiscoveryError, GenerationState, PluginSpec, discover,
    mailbox::{Outbox, Retirement, Sender, wait_ms},
    prefs::{
        ConfigWriter, PendingPreview, PrefsCapabilities, PrefsSession, PrefsSessionId, PreviewJob,
        Selection,
    },
    pump::Worker,
    watchdog::Watchdog,
};
use island_core::{
    activity::{
        ActivityId, AlertEndReason, AlertId, HOST_ALERT_CHANNEL, HostCommand, Presentation,
    },
    arbiter::Owner,
    layout::{Identity, NodeId, ViewPath},
    prefs::{PrefsActionEvent, PreviewRequest},
    stage::{ButtonRepeat, CanvasHover, Input, PageChange, StageEvent, TextEdit},
    view::ButtonHold,
};
use std::{
    collections::HashMap,
    io,
    os::windows::io::{AsRawHandle, BorrowedHandle},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock, atomic::Ordering, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thiserror::Error;
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{SystemServices::MAXIMUM_WAIT_OBJECTS, Threading::WaitForMultipleObjects},
};

const UNLOAD_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Error)]
pub enum HostError {
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
    #[error("plugin {0} already has a generation; unload it before loading a successor")]
    AlreadyLoaded(String),
    #[error("unknown plugin {0}")]
    UnknownPlugin(String),
    #[error("all exactly representable IslandPlugin handles have been issued")]
    HandlesExhausted,
}

#[derive(Clone, Debug)]
pub enum PluginEvent {
    Command(Arc<str>, u64),
    Click {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        toggle: Option<bool>,
    },
    ButtonHold {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        hold: ButtonHold,
        repeat: Option<ButtonRepeat>,
    },
    SliderCommit {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        value: f32,
    },
    CanvasHover(CanvasHover),
    PageChanged(PageChange),
    TextEditor(TextEdit),
    AlertEnded(AlertId, u64, AlertEndReason),
    TransientExpanded(ActivityId),
    TransientEnded(ActivityId),
    Presentation(Arc<str>, Option<Presentation>),
    /// 只投递按目标代次 Header 合并并校验过的完整 Settings，不能直接传入配置覆盖表。
    Settings(toml::Table),
    /// 仅置脏；内容在插件线程取出时按当前授权和代次计算。
    Notifications,
    /// 只合并唤醒，未分发的 HTTP 回执仍可逐个取消。
    HttpReady,
    PrefsOpen(PrefsSessionId),
    PrefsAction(PrefsSessionId, PrefsActionEvent),
    PrefsClose(PrefsSessionId),
    Preview(PreviewJob),
    Custom {
        name: String,
        payload: Option<Vec<u8>>,
    },
    Unload,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnloadResult {
    Exited,
    Abandoned,
    NotLoaded,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SettingsUpdate {
    Applied,
    /// Apply Input::Reload to the Stage before draining the successor's first snapshots.
    Reloaded(UnloadResult),
}

pub(crate) struct Generation {
    state: Arc<GenerationState>,
    out: Sender,
    thread: JoinHandle<()>,
    native_dir: PathBuf,
}

/// Runs explicitly managed generations and exposes their command mailbox.
/// [`crate::Supervisor`] 管理代次的影子目录、配置热更与 Safe Mode。
pub struct PluginHost {
    plugins: Vec<PluginSpec>,
    running: HashMap<String, Generation>,
    pub(crate) out: Arc<Outbox>,
    pub(crate) router: PluginRouter,
    pub(crate) session: Option<Arc<crate::supervisor::Session>>,
    watchdog: Arc<Watchdog>,
    pub(crate) notifications: Arc<crate::notifications::Hub>,
}

impl PluginHost {
    pub fn new() -> Result<Self, HostError> {
        Self::with_router(PluginRouter::default())
    }

    pub fn with_router(router: PluginRouter) -> Result<Self, HostError> {
        Ok(Self {
            plugins: Vec::new(),
            running: HashMap::new(),
            out: Arc::new(Outbox::new()?),
            router,
            session: None,
            watchdog: Watchdog::start()?,
            notifications: Arc::default(),
        })
    }

    /// 无头开发夹具：只从 `config_dir/plugins` 发现插件，异步启动已启用的 VM。
    ///
    /// # Safety
    /// All discovered scripts and native modules must be trusted and uphold Rust memory safety.
    pub unsafe fn open(config_dir: &Path) -> Result<Self, HostError> {
        let mut discovery = discover(config_dir)?;
        let mut host = Self::new()?;
        host.router.diagnostics.scanned(&mut discovery);
        host.notifications.configure(discovery.notification_sources);
        for spec in discovery.plugins {
            // SAFETY: open's caller trusts every discovered plugin.
            unsafe { host.load(spec, None)? };
        }
        host.router.diagnostics.scan_complete(true);
        Ok(host)
    }

    /// Install a discovered policy and start its VM if enabled. Supply the generation's
    /// shadow directory here when native DLLs have been copied. Lua source modules and
    /// image paths always resolve against the original source directory.
    ///
    /// # Safety
    /// The script and modules reachable through its source and native paths must be trusted.
    pub unsafe fn load(
        &mut self,
        spec: PluginSpec,
        native_dir: Option<&Path>,
    ) -> Result<(), HostError> {
        // SAFETY: Inherits the caller's trust in the discovered script and its modules.
        unsafe { self.start_generation(spec, native_dir, None) }
    }

    pub(crate) unsafe fn start_generation(
        &mut self,
        spec: PluginSpec,
        native_dir: Option<&Path>,
        initialized: Option<crate::supervisor::Initialization>,
    ) -> Result<(), HostError> {
        if self.running.contains_key(&spec.id) {
            return Err(HostError::AlreadyLoaded(spec.id));
        }
        if spec.policy.enabled {
            let source_dir = spec.source.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "missing plugin directory")
            })?;
            let native_dir = std::path::absolute(native_dir.unwrap_or(source_dir))?;
            let diagnostics = &self.router.diagnostics;
            let state = GenerationState::register(
                &spec.id,
                spec.schema.clone(),
                &self.watchdog,
                diagnostics.remember(&spec),
                diagnostics.clone(),
                self.notifications.clone(),
            )?;
            diagnostics.launch_error(&spec.id, None);
            let mut out = self.out.sender(state.clone());
            // 无头 PluginHost 只消费 HostCommand；全局注册随 Supervisor 的输入转发启用。
            out.commands = self.session.is_some();
            self.watchdog.register(out.clone());
            let worker = Worker::new(
                state.clone(),
                out.clone(),
                self.router.config_writer.clone(),
                self.router.host_action_handler.clone(),
            );
            let spec = spec.clone();
            let id = spec.id.clone();
            let worker_native_dir = native_dir.clone();
            let session = self.session.clone();
            // Install routing before Lua can send the first snapshot and receive a click.
            self.router.attach(&id, out.clone());
            // The closure owns Worker before spawn. Its Drop unregisters the handle even
            // if thread creation fails or the plugin thread unwinds.
            let thread = thread::Builder::new()
                .name(format!("island-plugin-{id}"))
                .spawn(move || {
                    let _shadow_lease = session.as_ref().map(|s| s.shadow_lease.clone());
                    let registration = match session
                        .as_ref()
                        .map(|s| s.crash.enter(&spec.id))
                        .transpose()
                    {
                        Ok(registration) => registration,
                        Err(error) => {
                            let message = error.to_string();
                            worker.start_failed(&message);
                            tracing::error!(plugin = %spec.id, %error, "registering plugin thread");
                            return;
                        }
                    };
                    drop(session);
                    if let Some(thread) = &registration {
                        // 重载或启用不重开健康窗，但退出时仍须纠正其他插件留下的唯一候选。
                        crate::crash::watch_exit(
                            initialized.as_ref().map(|i| i.token.clone()),
                            thread,
                        );
                    }
                    worker.run(spec, &worker_native_dir, initialized);
                })
                .inspect_err(|_| {
                    self.router.detach(&id, Retirement::Unload);
                })?;
            self.running.insert(
                id,
                Generation {
                    state,
                    out,
                    thread,
                    native_dir,
                },
            );
        }
        self.remember(spec);
        Ok(())
    }

    pub(crate) fn remember(&mut self, spec: PluginSpec) {
        self.router.diagnostics.remember(&spec);
        if let Some(old) = self.plugins.iter_mut().find(|p| p.id == spec.id) {
            *old = spec;
        } else {
            self.plugins.push(spec);
        }
    }

    pub(crate) fn forget(&mut self, plugin: &str) {
        self.router.diagnostics.forget(plugin);
        self.plugins.retain(|spec| spec.id != plugin);
    }

    pub(crate) fn transition<const N: usize>(
        &mut self,
        plugin: &str,
        reason: Retirement,
        controls: [Input; N],
    ) -> Option<Generation> {
        if let Some(g) = self.running.remove(plugin) {
            self.router.detach(plugin, reason);
            g.out.transition(reason, controls);
            Some(g)
        } else {
            for input in controls {
                self.out.control(input);
            }
            None
        }
    }

    /// 调用方须先按当前 Header 生成完整的生效 Settings（见 [`PluginSpec::validate_settings`]）。
    /// 此处不重复校验：已监听的插件接收事件，其余运行中的插件以新 Settings 重启。
    ///
    /// # Safety
    /// On replacement, the script and modules must still be trusted. A supplied native
    /// directory belongs to the successor. Otherwise the current directory is reused.
    pub unsafe fn update_settings(
        &mut self,
        plugin: &str,
        settings: toml::Table,
        native_dir: Option<&Path>,
    ) -> Result<SettingsUpdate, HostError> {
        let spec = self
            .plugins
            .iter_mut()
            .find(|p| p.id == plugin)
            .ok_or_else(|| HostError::UnknownPlugin(plugin.into()))?;
        if crate::discovery::same_settings(&spec.settings, &settings) {
            return Ok(SettingsUpdate::Applied);
        }
        let Some(g) = self.running.get(plugin).filter(|g| g.state.is_active()) else {
            spec.settings = settings;
            self.router.diagnostics.remember(spec);
            return Ok(SettingsUpdate::Applied);
        };
        if g.state.settings_listeners.load(Ordering::Acquire) != 0 {
            spec.settings = g.state.deliver_settings(settings, None);
            self.router.diagnostics.remember(spec);
            return Ok(SettingsUpdate::Applied);
        }
        let mut replacement = spec.clone();
        replacement.settings = settings;
        let dir = native_dir.unwrap_or(&g.native_dir).to_owned();
        // SAFETY: The caller trusts this generation's source and native directory.
        unsafe { self.reload(replacement, Some(&dir)) }.map(SettingsUpdate::Reloaded)
    }

    /// Replace a generation after Input::Reload; the Stage owns the Activity grace period.
    /// Disabled replacements retract the plugin's published Activities and Alerts immediately.
    /// The return value tells the coordinator whether the old native directory is still in use.
    ///
    /// # Safety
    /// As for [Self::load], the replacement's source and native modules must be trusted.
    pub unsafe fn reload(
        &mut self,
        spec: PluginSpec,
        native_dir: Option<&Path>,
    ) -> Result<UnloadResult, HostError> {
        let reason = if spec.policy.enabled {
            Retirement::Reload
        } else {
            Retirement::Unload
        };
        let previous = self.stop(&spec.id, UNLOAD_TIMEOUT, reason);
        // SAFETY: reload's caller trusts the new plugin generation.
        unsafe { self.load(spec, native_dir)? };
        Ok(previous)
    }

    pub fn plugins(&self) -> &[PluginSpec] {
        &self.plugins
    }
    pub fn diagnostics(&self) -> crate::DiagnosticsSnapshot {
        self.router.diagnostics()
    }

    pub fn router(&self) -> PluginRouter {
        self.router.clone()
    }
    pub fn generation(&self, plugin: &str) -> Option<Arc<GenerationState>> {
        self.running.get(plugin).map(|g| g.state.clone())
    }

    /// Notify a plugin without waiting for its VM. Unload also invalidates its ABI handle
    /// and output, so the coordinator can wait separately using [Self::unload_with_timeout].
    pub fn send(&self, plugin: &str, event: PluginEvent) -> bool {
        self.router.send(plugin, event)
    }

    /// Route core events on the UI thread. Stage separately exposes net Presentation changes.
    pub fn route(&self, event: StageEvent) -> bool {
        self.router.route(event)
    }
}

pub enum HostAction {
    Alert(Arc<str>),
    Settings(Arc<str>),
}

pub(crate) type HostActions = Arc<OnceLock<Box<dyn Fn(HostAction) + Send + Sync>>>;
type PolicySource = dyn Fn(Option<&str>) -> Result<Option<String>, ConfigDiagnostic> + Send + Sync;

/// UI-thread routes. The lifecycle coordinator only holds this lock to replace
/// a sender; file operations, plugin shutdown and Lua run outside it.
#[derive(Clone, Default)]
pub struct PluginRouter {
    routes: Arc<RwLock<HashMap<String, Route>>>,
    pub(crate) diagnostics: Arc<crate::diagnostics::Diagnostics>,
    host_action_handler: HostActions,
    config_writer: ConfigWriter,
    pub(crate) policy_source: Option<Arc<PolicySource>>,
    pub(crate) after_scan: Option<Arc<dyn Fn() + Send + Sync>>,
    selection: Selection,
}

#[derive(Default)]
struct Route {
    sender: Option<Sender>,
    visible: HashMap<Arc<str>, Presentation>,
}

impl PluginRouter {
    /// 供所有路由副本共用；在 Island UI 或插件线程调用，只能投递打开请求。
    pub fn set_host_action_handler(
        &self,
        handler: impl Fn(HostAction) + Send + Sync + 'static,
    ) -> bool {
        self.host_action_handler.set(Box::new(handler)).is_ok()
    }

    pub(crate) fn presentations(
        &self,
        plugin: &str,
    ) -> (
        Option<Arc<GenerationState>>,
        HashMap<Arc<str>, Presentation>,
    ) {
        self.routes
            .read()
            .expect("plugin routes")
            .get(plugin)
            .map(|r| (r.sender.as_ref().map(Sender::state), r.visible.clone()))
            .unwrap_or_default()
    }
    /// Run the injected schema/writeback operation on the plugin thread. None resets
    /// the override. Return the validated effective value, including on reset.
    pub fn with_config_writer(
        writer: impl Fn(&PluginSpec, &str, Option<toml::Value>) -> Result<toml::Value, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let mut router = Self::default();
        router.set_config_writer(writer);
        router
    }

    /// Install on the router passed to the lifecycle coordinator. Existing Stage-side
    /// clones continue to share routes and the active selection.
    pub fn set_config_writer(
        &mut self,
        writer: impl Fn(&PluginSpec, &str, Option<toml::Value>) -> Result<toml::Value, String>
        + Send
        + Sync
        + 'static,
    ) {
        self.config_writer.edit = Some(Arc::new(writer));
    }

    /// 草稿必须由宿主一次提交，不能降级为多次单键写入。
    pub fn set_draft_writer(
        &mut self,
        writer: impl Fn(crate::PreferenceDraft) -> Result<toml::Table, String> + Send + Sync + 'static,
    ) {
        self.config_writer.commit = Some(Arc::new(writer));
    }

    /// 重试时传入隔离插件 ID，取它尚未推送的编辑。读取失败保留上次有效配置。
    pub fn set_policy_source(
        &mut self,
        source: impl Fn(Option<&str>) -> Result<Option<String>, ConfigDiagnostic>
        + Send
        + Sync
        + 'static,
        after_scan: impl Fn() + Send + Sync + 'static,
    ) {
        self.policy_source = Some(Arc::new(source));
        self.after_scan = Some(Arc::new(after_scan));
    }

    pub fn prefs_capabilities(&self, plugin: &str) -> Option<PrefsCapabilities> {
        self.generation(plugin)
            .filter(|g| g.is_active())
            .map(|g| g.inbox.capabilities())
    }

    /// Switch the preference window to this plugin. None means the plugin is not running.
    pub fn open_preferences(&self, plugin: &str) -> Result<Option<PrefsSession>, HostError> {
        self.selection.open(self.generation(plugin))
    }

    pub fn request_preview(
        &self,
        plugin: &str,
        request: PreviewRequest,
    ) -> Result<PendingPreview, HostError> {
        PendingPreview::request(self.generation(plugin), request)
    }

    fn attach(&self, plugin: &str, sender: Sender) {
        let mut routes = self.routes.write().expect("plugin routes");
        let route = routes.entry(plugin.to_owned()).or_default();
        // A grace-period Activity can keep its Presentation across a VM replacement.
        // Seed the new inbox before the thread starts and before any later Stage event.
        for (id, p) in &route.visible {
            sender.post(PluginEvent::Presentation(id.clone(), Some(*p)));
        }
        route.sender = Some(sender);
        drop(routes);
        self.notify_diagnostics();
    }

    fn detach(&self, plugin: &str, reason: Retirement) {
        let mut routes = self.routes.write().expect("plugin routes");
        match reason {
            Retirement::Unload => {
                routes.remove(plugin);
            }
            Retirement::Reload => {
                if let Some(route) = routes.get_mut(plugin) {
                    route.sender = None;
                }
            }
        }
        drop(routes);
        self.notify_diagnostics();
    }

    pub fn send(&self, plugin: &str, event: PluginEvent) -> bool {
        if let PluginEvent::Presentation(id, value) = &event {
            let mut routes = self.routes.write().expect("plugin routes");
            let Some(route) = routes.get_mut(plugin) else {
                return false;
            };
            let previous = if let Some(p) = value {
                route.visible.insert(id.clone(), *p)
            } else {
                route.visible.remove(id)
            };
            let changed = previous != *value;
            let sent = route.sender.as_ref().is_some_and(|s| s.post(event));
            drop(routes);
            if changed {
                self.notify_diagnostics();
            }
            return sent;
        }
        self.sender(plugin).is_some_and(|s| s.post(event))
    }

    fn sender(&self, plugin: &str) -> Option<Sender> {
        self.routes
            .read()
            .expect("plugin routes")
            .get(plugin)
            .and_then(|r| r.sender.clone())
    }

    pub fn generation(&self, plugin: &str) -> Option<Arc<GenerationState>> {
        self.sender(plugin).map(|sender| sender.state)
    }

    pub fn route(&self, event: StageEvent) -> bool {
        let control = |owner: &Owner| match owner {
            Owner::Activity(id) | Owner::Alert(id) => self.sender(&id.plugin),
            Owner::Overflow(_) => None,
        };
        let (sender, event) = match event {
            StageEvent::Command {
                plugin,
                generation,
                id,
                serial,
            } => (
                self.sender(&plugin)
                    .filter(|s| s.state.handle == generation && s.state.is_active()),
                PluginEvent::Command(id, serial),
            ),
            // 看门狗的 Alert id 只含代次和序号；按钮 Key 固定指向出错插件，换代后仍可定位。
            StageEvent::Click {
                owner: Owner::Alert(id),
                node: NodeId::Stable(Identity::Key(key)),
                ..
            } if id.plugin.as_ref() == HOST_ALERT_CHANNEL => {
                let Some(open) = self.host_action_handler.get() else {
                    return false;
                };
                open(HostAction::Alert(key.0));
                return true;
            }
            StageEvent::Click {
                owner,
                node,
                path,
                toggle,
            } => (
                control(&owner),
                PluginEvent::Click {
                    owner,
                    node,
                    path,
                    toggle,
                },
            ),
            StageEvent::ButtonHold {
                owner,
                node,
                path,
                hold,
                repeat,
            } => (
                control(&owner),
                PluginEvent::ButtonHold {
                    owner,
                    node,
                    path,
                    hold,
                    repeat,
                },
            ),
            StageEvent::SliderCommit {
                owner,
                node,
                path,
                value,
            } => (
                control(&owner),
                PluginEvent::SliderCommit {
                    owner,
                    node,
                    path,
                    value,
                },
            ),
            StageEvent::CanvasHover(hover) => {
                (control(&hover.owner), PluginEvent::CanvasHover(hover))
            }
            StageEvent::PageChanged(page) => {
                (self.sender(&page.id.plugin), PluginEvent::PageChanged(page))
            }
            StageEvent::TextEditor(edit) => {
                (self.sender(&edit.id.plugin), PluginEvent::TextEditor(edit))
            }
            StageEvent::AlertEnded(id, revision, reason) => (
                self.sender(&id.plugin),
                PluginEvent::AlertEnded(id, revision, reason),
            ),
            StageEvent::TransientExpanded(id) => {
                (self.sender(&id.plugin), PluginEvent::TransientExpanded(id))
            }
            StageEvent::TransientEnded(id) => {
                (self.sender(&id.plugin), PluginEvent::TransientEnded(id))
            }
            StageEvent::UndeclaredChannel(id) => {
                tracing::warn!(plugin = %id.plugin, channel = %id.channel, "undeclared Channel");
                return false;
            }
            StageEvent::Placements(groups) => {
                self.set_placements(&groups);
                return true;
            }
            StageEvent::Menu(_) | StageEvent::HostAlertShown(_) | StageEvent::TogglePause => {
                return false;
            }
        };
        sender.is_some_and(|s| s.post(event))
    }
}

impl PluginHost {
    /// Manual-reset event. The UI includes it in its wait set and drains available commands.
    pub fn wake_handle(&self) -> BorrowedHandle<'_> {
        self.out.handle()
    }
    pub fn try_recv(&self) -> Option<HostCommand> {
        self.out.try_recv()
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Option<HostCommand> {
        self.out.recv_timeout(timeout)
    }
    pub fn drain(&self) -> Vec<HostCommand> {
        self.out.drain()
    }

    /// On the lifecycle coordinator thread, allow up to one second for unload and lua_close.
    pub fn unload(&mut self, plugin: &str) -> UnloadResult {
        self.unload_with_timeout(plugin, UNLOAD_TIMEOUT)
    }

    pub fn unload_with_timeout(&mut self, plugin: &str, timeout: Duration) -> UnloadResult {
        self.stop(plugin, timeout, Retirement::Unload)
    }

    fn stop(&mut self, plugin: &str, timeout: Duration, reason: Retirement) -> UnloadResult {
        let Some(g) = self.transition(plugin, reason, []) else {
            return UnloadResult::NotLoaded;
        };
        let exited = wait_any(&[g.handle()], Instant::now(), timeout).is_some();
        let Some(dir) = g.finish(exited) else {
            return UnloadResult::Abandoned;
        };
        if self.session.is_some() {
            crate::supervisor::remove_shadow(&dir);
        }
        UnloadResult::Exited
    }
}

impl Generation {
    fn handle(&self) -> HANDLE {
        HANDLE(self.thread.as_raw_handle())
    }

    // 只有线程已退出，才交出可回收的目录。
    fn finish(self, exited: bool) -> Option<PathBuf> {
        let plugin = &self.state.plugin;
        if !exited {
            self.out.abandon();
            tracing::warn!(%plugin, handle = self.state.handle, "abandoned plugin generation");
            return None;
        }
        if self.thread.join().is_err() {
            tracing::error!(%plugin, "plugin thread panicked");
        }
        tracing::debug!(%plugin, handle = self.state.handle, "plugin generation exited");
        Some(self.native_dir)
    }

    /// 同批先全部通知，再按线程退出顺序交接，避免卡死的旧代耗尽健康插件的 Activity 宽限期。
    pub(crate) fn finish_batch<T: Send>(batch: Vec<(Self, T)>, mut ready: impl FnMut(T)) {
        let start = Instant::now();
        let mut retired = Vec::with_capacity(batch.len());
        let mut finish = |(generation, next): (Self, T), exited| {
            if let Some(dir) = generation.finish(exited) {
                retired.push(dir);
            }
            ready(next);
        };
        const LIMIT: usize = MAXIMUM_WAIT_OBJECTS as usize;
        if batch.len() <= LIMIT {
            Self::wait_group(batch, start, finish);
        } else {
            // Win32 单次最多等待 64 个句柄。超限才分组并行等，所有组仍共用同一起点。
            thread::scope(|scope| {
                let (tx, rx) = mpsc::channel();
                let mut remaining = batch.into_iter();
                while remaining.len() != 0 {
                    let group = remaining.by_ref().take(LIMIT).collect();
                    let tx = tx.clone();
                    scope.spawn(move || {
                        Self::wait_group(group, start, |item, exited| {
                            let _ = tx.send((item, exited));
                        });
                    });
                }
                drop(tx);
                for (item, exited) in rx {
                    finish(item, exited);
                }
            });
        }
        // 先交接整批，再共用一次清理重试窗口，且不延长退出期限。
        let deadline = (start + UNLOAD_TIMEOUT).min(Instant::now() + crate::fs_retry::WINDOW);
        for dir in retired {
            crate::supervisor::remove_shadow_until(&dir, deadline);
        }
    }

    fn wait_group<T>(
        mut group: Vec<(Self, T)>,
        start: Instant,
        mut finish: impl FnMut((Self, T), bool),
    ) {
        let mut handles: Vec<_> = group.iter().map(|(g, _)| g.handle()).collect();
        while !handles.is_empty() {
            let Some(index) = wait_any(&handles, start, UNLOAD_TIMEOUT) else {
                // 整组都未退出，只放弃剩余线程，不跨线程关闭 VM 或删除影子目录。
                for item in group {
                    finish(item, false);
                }
                return;
            };
            handles.swap_remove(index);
            finish(group.swap_remove(index), true);
        }
    }
}

fn wait_any(handles: &[HANDLE], start: Instant, timeout: Duration) -> Option<usize> {
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        // SAFETY: 每个句柄由对应的 JoinHandle 持有，直到退出或本批等待截止。
        let result = unsafe { WaitForMultipleObjects(handles, false, wait_ms(left)) };
        if result == WAIT_TIMEOUT && start.elapsed() < timeout {
            continue;
        }
        let index = (result.0 - WAIT_OBJECT_0.0) as usize;
        return (index < handles.len()).then_some(index);
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        // Drop may run on the UI thread. Invalidate all generations and let each OS thread
        // run unload and close its own VM; only the explicit coordinator method waits.
        self.out.close();
        self.watchdog.close();
        for g in self.running.values() {
            g.out.retire();
        }
    }
}
