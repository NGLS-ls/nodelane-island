//! Production lifecycle. File I/O and timed joins run on the coordinator. A
//! separate outbox consumer continues forwarding healthy snapshots during a join.
use crate::{
    HostError, PluginHost, PluginRouter, PluginSpec,
    crash::CrashState,
    discovery::{discover_watching, same_settings},
    host::Generation,
    mailbox::Retirement,
    managed, shadow,
    watch::{Change, Changes, Notifications, Wake, WatchSet},
};
use island_core::{
    DockPosition, IslandScale, MinimalThreshold, MonitorPolicy,
    hotkey::Bindings,
    stage::{HidePolicy, Input, ReducedMotionPolicy},
};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak, atomic::Ordering, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub struct RuntimePaths {
    pub config_dir: PathBuf,
    /// 仅显式开发入口指定源码目录。
    pub development: Option<PathBuf>,
    pub state_dir: PathBuf,
    /// A dedicated directory containing only Island's plugin generations.
    pub shadow_root: PathBuf,
}

pub(crate) fn app_dir(var: &str) -> io::Result<PathBuf> {
    std::env::var_os(var)
        .map(|v| PathBuf::from(v).join("Island"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{var} missing")))
}

impl RuntimePaths {
    fn installed() -> io::Result<Self> {
        let local = app_dir("LOCALAPPDATA")?;
        Ok(Self {
            config_dir: app_dir("APPDATA")?,
            development: None,
            state_dir: local.join("state"),
            shadow_root: local.join("shadow"),
        })
    }
}

#[derive(Default)]
struct Initializers {
    pending: Vec<Arc<str>>,
    started: usize,
    retry: bool,
}

pub(crate) struct Session {
    pub crash: CrashState,
    // 每个待完成代次独占一个标记，健康窗关闭后迟到的完成事件失效。
    initializing: Mutex<Initializers>,
    // An abandoned thread retains this lease. Even a second supervisor in the
    // same process must not sweep its generation while it might still be in Lua.
    pub shadow_lease: Arc<File>,
}

impl Session {
    fn open(paths: &RuntimePaths) -> Result<Self, HostError> {
        fs::create_dir_all(&paths.shadow_root)?;
        fs::create_dir_all(&paths.state_dir)?;
        let lease = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(paths.shadow_root.join(".session"))?;
        let crash = CrashState::open(&paths.state_dir, &paths.shadow_root)?;
        for entry in fs::read_dir(&paths.shadow_root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                remove_shadow(&entry.path());
            }
        }
        Ok(Self {
            crash,
            initializing: Mutex::default(),
            shadow_lease: Arc::new(lease),
        })
    }

    fn begin(self: &Arc<Self>, id: &str, retry: bool) -> io::Result<Initialization> {
        let mut batch = self.initializing.lock().expect("startup markers");
        // 没有线程归因时只记录唯一候选；并发执行时不能按启动顺序猜测肇事插件。
        if retry || batch.pending.is_empty() {
            self.crash.mark_initializing(id)?;
        } else if batch.pending.len() == 1 {
            self.crash.awaiting_health()?;
        }
        let id: Arc<str> = id.into();
        let token = Arc::downgrade(&id);
        batch.pending.push(id);
        batch.started += 1;
        batch.retry = retry;
        Ok(Initialization {
            session: Arc::downgrade(self),
            token,
        })
    }

    fn finished(&self, id: &str) {
        let mut batch = self.initializing.lock().expect("startup markers");
        let Some(index) = batch.pending.iter().position(|p| &**p == id) else {
            return;
        };
        batch.pending.swap_remove(index);
        // 唯一启动项和用户显式重试的标记保留整个健康窗，不被其他代次的完成事件覆盖。
        if batch.retry || batch.started == 1 {
            return;
        }
        let result = match &batch.pending[..] {
            [other] => self.crash.mark_initializing(other),
            [] => self.crash.awaiting_health(),
            _ => return,
        };
        if let Err(error) = result {
            tracing::error!(plugin = id, %error, "recording completed plugin initialization");
        }
    }

    fn healthy(&self) -> io::Result<()> {
        let mut initializing = self.initializing.lock().expect("startup markers");
        *initializing = Initializers::default();
        self.crash.clear_initializing()
    }
}

/// Dropped on return from top-level Lua, including errors and failed starts.
pub(crate) struct Initialization {
    session: Weak<Session>,
    pub token: Weak<str>,
}

impl Drop for Initialization {
    fn drop(&mut self) {
        if let Some(session) = self.session.upgrade()
            && let Some(id) = self.token.upgrade()
        {
            session.finished(&id);
        }
    }
}

pub(crate) fn remove_shadow(dir: &Path) {
    remove_shadow_until(dir, Instant::now() + crate::fs_retry::WINDOW);
}

pub(crate) fn remove_shadow_until(dir: &Path, deadline: Instant) {
    if let Err(error) = crate::fs_retry::until(deadline, || fs::remove_dir_all(dir))
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %dir.display(), %error, "removing retired shadow directory");
    }
}

pub struct Supervisor {
    router: PluginRouter,
    notifications: Arc<Notifications>,
    worker: Option<JoinHandle<Result<(), HostError>>>,
}

impl Supervisor {
    /// 正式运行只从安装记录发现插件，文件监听仅覆盖 config.toml。
    pub fn installed(
        router: PluginRouter,
        send: impl FnMut(Input) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn(RuntimePaths::installed()?, router, send)
    }

    /// 开发构建显式加载并监听指定的可信源码目录。同 ID 的受管安装优先。
    pub fn development(
        router: PluginRouter,
        dir: PathBuf,
        send: impl FnMut(Input) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        if !cfg!(any(debug_assertions, feature = "dev-tools", test)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "仅开发构建支持源码目录",
            ));
        }
        let mut paths = RuntimePaths::installed()?;
        paths.development = Some(dir);
        Self::spawn(paths, router, send)
    }

    /// Start a headless supervisor with the same lifecycle as the desktop installation.
    /// Return false from the sink when the Stage disconnects.
    ///
    /// # Safety
    /// All scripts and modules in the configured paths, including future edits, must
    /// be trusted. The supervisor owns and cleans every generation under shadow_root.
    pub unsafe fn start(
        paths: RuntimePaths,
        router: PluginRouter,
        send: impl FnMut(Input) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn(paths, router, send)
    }

    fn spawn(
        paths: RuntimePaths,
        router: PluginRouter,
        send: impl FnMut(Input) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let notifications = Arc::new(Notifications::default());
        let changes = notifications.clone();
        let (armed, started) = mpsc::channel();
        let routes = router.clone();
        let worker = thread::Builder::new()
            .name("Island plugin lifecycle".into())
            .spawn(move || {
                supervise(paths, router, send, changes, armed).inspect_err(|error| {
                    tracing::error!(%error, "plugin supervisor stopped");
                })
            })?;
        // Desktop startup calls from its bootstrap thread. Only the initial OS
        // handles and directory watches must be ready before returning success.
        if started.recv().is_err() {
            return Err(match worker.join() {
                Ok(Err(error)) => io::Error::other(error),
                _ => io::Error::other("plugin supervisor stopped during startup"),
            });
        }
        Ok(Self {
            router: routes,
            notifications,
            worker: Some(worker),
        })
    }

    /// Rediscover plugins and replace every enabled generation on the lifecycle thread.
    pub fn reload_all(&self) {
        self.notifications.reload_all();
    }

    /// 应用最新安装记录和策略，避免重载未受影响的 VM。
    pub fn refresh_preferences(&self) {
        self.notifications.refresh_preferences();
    }

    /// 后台安装任务只持有唤醒通道，不延长 Supervisor 生命周期。
    pub fn refresher(&self) -> impl Fn() + Send + Sync + 'static + use<> {
        let notifications = self.notifications.clone();
        move || notifications.refresh_preferences()
    }

    pub fn diagnostics(&self) -> crate::DiagnosticsSnapshot {
        self.router.diagnostics()
    }

    /// Queue a retry on the lifecycle thread. Only the current session's suspect can be released.
    pub fn clear_safe_mode_and_reload(&self, plugin_id: &str) -> bool {
        if self.router.diagnostics.is_quarantined(plugin_id) {
            self.notifications.retry(plugin_id);
            true
        } else {
            false
        }
    }

    /// Rediscover the selected plugin before retiring its current generation.
    pub fn reload_plugin(&self, plugin: impl Into<Arc<str>>) {
        self.notifications.reload_plugin(plugin.into());
    }

    /// Call after disconnecting the UI receiver, so a producer waiting for space can exit.
    pub fn shutdown(mut self) -> Result<(), HostError> {
        self.notifications.stop();
        self.worker
            .take()
            .expect("supervisor owns its worker")
            .join()
            .map_err(|_| io::Error::other("plugin supervisor panicked"))?
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.notifications.stop();
    }
}

fn supervise(
    paths: RuntimePaths,
    router: PluginRouter,
    send: impl FnMut(Input) -> bool + Send + 'static,
    changes: Arc<Notifications>,
    armed: mpsc::Sender<()>,
) -> Result<(), HostError> {
    let session = Arc::new(Session::open(&paths)?);
    let mut host = PluginHost::with_router(router)?;
    host.session = Some(session.clone());
    let out = host.out.clone();
    let disconnected = changes.clone();
    let forward = thread::Builder::new()
        .name("Island plugin output".into())
        .spawn(move || {
            out.forward(send);
            disconnected.stop();
        })?;
    let mut coordinator = Coordinator {
        host,
        paths,
        session,
        changes,
        watches: WatchSet::default(),
        deferred: Changes::default(),
        reload_all: false,
        reload_plugins: BTreeSet::new(),
        generation: 0,
        auto_hide_dock: None,
        avoid_close_buttons: None,
        expand_on_hover: None,
        monitor_policy: None,
        dock_position: None,
        scale: None,
        minimal_threshold: None,
        reduced_motion: None,
        hide_policy: None,
        hotkey: None,
    };
    let result = coordinator.run(armed);
    coordinator.stop();
    drop(coordinator);
    forward
        .join()
        .map_err(|_| io::Error::other("plugin output panicked"))?;
    result
}

struct Coordinator {
    host: PluginHost,
    session: Arc<Session>,
    paths: RuntimePaths,
    watches: WatchSet,
    changes: Arc<Notifications>,
    // A failed discovery keeps the last configuration and all edits since it was read.
    deferred: Changes,
    reload_all: bool,
    reload_plugins: BTreeSet<Arc<str>>,
    generation: u64,
    auto_hide_dock: Option<bool>,
    avoid_close_buttons: Option<bool>,
    expand_on_hover: Option<bool>,
    monitor_policy: Option<MonitorPolicy>,
    dock_position: Option<DockPosition>,
    scale: Option<IslandScale>,
    minimal_threshold: Option<MinimalThreshold>,
    reduced_motion: Option<ReducedMotionPolicy>,
    hide_policy: Option<HidePolicy>,
    hotkey: Option<Bindings>,
}

struct Launch {
    spec: PluginSpec,
    dir: PathBuf,
    generation: u64,
}

enum Start {
    Startup,
    Retry,
    Enable,
    Reload,
}

enum Scan<'a> {
    Startup,
    Changes { preferences: bool },
    Retry(&'a str),
}

#[derive(Default)]
struct Batch {
    reloads: Vec<Launch>,
    retiring: Vec<(Generation, Option<Launch>)>,
}

impl Coordinator {
    fn run(&mut self, armed: mpsc::Sender<()>) -> Result<(), HostError> {
        let config = std::path::absolute(&self.paths.config_dir)?;
        self.paths.config_dir = config.clone();
        self.paths.state_dir = std::path::absolute(&self.paths.state_dir)?;
        fs::create_dir_all(&config)?;
        // 配置先布防；只有开发入口或本地插件会在发现时再订阅对应路径。
        self.watches
            .update(&config, None, &[], &self.deferred, &self.changes)?;
        let _ = armed.send(());
        self.host
            .router
            .diagnostics
            .quarantine(self.session.crash.quarantine());
        if let Some(id) = self.session.crash.suspect() {
            tracing::warn!(plugin = id, "Safe Mode disabled plugin for this session");
            self.host
                .out
                .control(Input::Command(crate::diagnostic_banner(
                    &format!("safe-mode/{id}"),
                    id,
                    &format!("Safe Mode 已停用插件 {id}"),
                )));
        }
        self.rescan(Scan::Startup);
        let mut healthy = (self
            .session
            .initializing
            .lock()
            .expect("startup markers")
            .started
            > 0)
        .then(|| Instant::now() + Duration::from_secs(5));
        loop {
            match self.changes.wait(healthy) {
                Wake::Stop => return Ok(()),
                Wake::Retry(id) => {
                    // 隔离期间 Header、启用状态和待写 Settings 都可能变化，不能重启上次缓存的入口。
                    if self.session.crash.suspect() != Some(&id) {
                        continue;
                    }
                    let Some(spec) = self.rescan(Scan::Retry(&id)) else {
                        continue;
                    };
                    // 普通发现会为非法覆盖回退默认值；显式解除隔离不能悄悄换掉用户的修复。
                    if !spec.settings_diagnostics.is_empty() {
                        let error = io::Error::other("请先修复无效的插件设置，再解除隔离");
                        self.launch_error(&id, &error.into());
                        continue;
                    }
                    let launch = match self.prepare(spec) {
                        Ok(launch) => launch,
                        Err(error) => {
                            self.launch_error(&id, &error);
                            continue;
                        }
                    };
                    if self.session.crash.release(&id) {
                        self.host.router.diagnostics.quarantine(None);
                        if let Err(error) = self.start(launch, Start::Retry) {
                            self.launch_error(&id, &error);
                        }
                        healthy = Some(Instant::now() + Duration::from_secs(5));
                    } else {
                        remove_shadow(&launch.dir);
                    }
                }
                Wake::Healthy => {
                    self.session.healthy()?;
                    healthy = None;
                }
                Wake::Rescan {
                    changes,
                    preferences,
                    reload_all,
                    mut reload_plugins,
                } => {
                    self.deferred.merge(changes);
                    self.reload_all |= reload_all;
                    self.reload_plugins.append(&mut reload_plugins);
                    self.rescan(Scan::Changes { preferences });
                }
            }
        }
    }

    fn rescan(&mut self, scan: Scan<'_>) -> Option<PluginSpec> {
        let started = Instant::now();
        let retry = match scan {
            Scan::Retry(id) => Some(id),
            _ => None,
        };
        self.host.router.diagnostics.scan_complete(false);
        let config = &self.paths.config_dir;
        let result = self
            .host
            .router
            .policy_source
            .as_ref()
            .map_or(Ok(None), |read| read(retry))
            .and_then(|pending| {
                discover_watching(
                    config,
                    Some(&self.paths.packages_dir()),
                    self.paths.development.as_deref(),
                    pending,
                    self.host.plugins(),
                    |development, locals| {
                        self.watches.update(
                            config,
                            development,
                            locals,
                            &self.deferred,
                            &self.changes,
                        )
                    },
                )
                .map_err(|error| (&error).into())
            });
        // 冷启动时即使配置损坏也要应用默认的光标跟随与关闭按钮避让；后续读取失败则保留上次有效选择。
        let (monitor, avoid_close) = match &result {
            Ok((found, _)) => (found.monitor_policy, None),
            Err(_) => (
                self.monitor_policy.unwrap_or_default(),
                Some(self.avoid_close_buttons.unwrap_or(true)),
            ),
        };
        if self.monitor_policy.replace(monitor) != Some(monitor) {
            self.host.out.control(Input::MonitorPolicy(monitor));
        }
        if let Some(enabled) = avoid_close
            && self.avoid_close_buttons.replace(enabled) != Some(enabled)
        {
            self.host.out.control(Input::AvoidCloseButtons(enabled));
        }
        let (mut found, removed) = match result {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(error = %error.reason, "keeping last plugin configuration");
                // 配置无效时不能沿用可能已被用户撤销的通知授权。
                self.host.notifications.configure(None);
                self.host.router.report_config_error(error);
                self.host.router.diagnostics.scan_complete(true);
                self.update_hotkey(None, false);
                return None;
            }
        };
        let edits = std::mem::take(&mut self.deferred);
        let config_changed = !matches!(scan, Scan::Changes { preferences: false })
            || self.reload_all
            || edits.affects(|p, _| {
                p.parent() == Some(config)
                    && p.file_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case("config.toml"))
            });
        let hotkey = found
            .hotkey
            .as_ref()
            .inspect_err(|error| {
                if config_changed || self.hotkey.is_none() {
                    tracing::warn!(%error, "keeping last valid keyboard shortcut");
                }
            })
            .ok();
        self.update_hotkey(hotkey, config_changed);
        let out = &self.host.out;
        if self.auto_hide_dock.replace(found.auto_hide_dock) != Some(found.auto_hide_dock) {
            out.control(Input::AutoHideDock(found.auto_hide_dock));
        }
        if self.expand_on_hover.replace(found.expand_on_hover) != Some(found.expand_on_hover) {
            out.control(Input::ExpandOnHover(found.expand_on_hover));
        }
        if self.scale.replace(found.scale) != Some(found.scale) {
            out.control(Input::Scale(found.scale));
        }
        if self.reduced_motion.replace(found.reduced_motion) != Some(found.reduced_motion) {
            out.control(Input::ReducedMotionPolicy(found.reduced_motion));
        }
        // 两个开关和白名单一起送达，避免一次配置修改产生中间状态。
        if self.hide_policy.as_ref() != Some(&found.hide_policy) {
            self.hide_policy = Some(found.hide_policy.clone());
            out.control(Input::HidePolicy(found.hide_policy.clone(), None));
        }
        // 同时改动多项时，用新动效和隐藏策略决定 Dock 是否直接落位。
        if self.dock_position.replace(found.dock_position) != Some(found.dock_position) {
            out.control(Input::DockPosition(found.dock_position));
        }
        // 先恢复停靠边，避免在非顶边启动时短暂开启按钮采集。
        if self.avoid_close_buttons.replace(found.avoid_close_buttons)
            != Some(found.avoid_close_buttons)
        {
            out.control(Input::AvoidCloseButtons(found.avoid_close_buttons));
        }
        if self.minimal_threshold.replace(found.minimal_threshold) != Some(found.minimal_threshold)
        {
            out.control(Input::MinimalThreshold(found.minimal_threshold));
        }
        let mut batch = Batch::default();
        for id in removed {
            self.unload(&id, &mut batch);
            self.host.forget(&id);
        }
        self.host.router.diagnostics.scanned(&mut found);
        self.host
            .notifications
            .configure(found.notification_sources);
        let mut candidate = None;
        for spec in found.plugins {
            if self.changes.stopped() {
                break;
            }
            let id = spec.id.clone();
            if retry == Some(&id) && spec.policy.enabled {
                candidate = Some(spec.clone());
            }
            if let Err(error) = self.apply(
                spec,
                &edits,
                config_changed,
                matches!(scan, Scan::Startup),
                started,
                &mut batch,
            ) {
                self.launch_error(&id, &error);
            }
        }
        // 影子拷贝可能等待链接器释放文件。全部准备完再发 Reload，避免占用其他 Activity 的宽限期。
        for launch in batch.reloads {
            let id = &launch.spec.id;
            let old = self
                .host
                .transition(
                    id,
                    Retirement::Reload,
                    [self.policy(&launch.spec), Input::Reload(id.as_str().into())],
                )
                .expect("running generation belongs to the coordinator");
            self.session.finished(id);
            batch.retiring.push((old, Some(launch)));
        }
        if self.changes.stopped() {
            self.retire_all(&mut batch.retiring);
        }
        Generation::finish_batch(batch.retiring, |next| {
            if let Some(launch) = next {
                let id = launch.spec.id.clone();
                if let Err(error) = self.start(launch, Start::Reload) {
                    self.launch_error(&id, &error);
                }
            }
        });
        if config_changed
            && let Err(error) = managed::cleanup(&self.paths.packages_dir(), self.host.plugins())
        {
            tracing::warn!(%error, "清理受管插件失败");
        }
        self.reload_all = false;
        self.reload_plugins.clear();
        self.host.router.diagnostics.scan_complete(true);
        if let Some(done) = &self.host.router.after_scan {
            done();
        }
        candidate
    }

    fn launch_error(&self, id: &str, error: &HostError) {
        tracing::warn!(plugin = id, %error, "updating plugin generation");
        self.host
            .router
            .diagnostics
            .launch_error(id, Some(error.to_string().into()));
        self.host
            .out
            .control(Input::Command(crate::diagnostic_banner(
                id,
                id,
                &format!("插件 {id} 启动失败：{error}"),
            )));
    }

    fn update_hotkey(&mut self, requested: Option<&Bindings>, config_changed: bool) {
        let changed =
            self.hotkey.is_none() || requested.is_some() && requested != self.hotkey.as_ref();
        if changed {
            self.hotkey = Some(requested.cloned().unwrap_or_default());
        }
        // 注册冲突时 Win32 仍持有旧键。保存配置或重载全部时重发有效请求，由 Win32 按实际绑定去重。
        let retry = config_changed && requested.is_some_and(|b| b.values().any(|c| c.enabled));
        if (changed || retry)
            && let Some(hotkey) = &self.hotkey
        {
            self.host.out.control(Input::Hotkeys(hotkey.clone()));
        }
    }

    fn policy(&self, spec: &PluginSpec) -> Input {
        let mut policy = spec.policy.clone();
        // Safe Mode 只覆盖发往舞台的策略，菜单操作也不能解除本次隔离。
        policy.enabled &= self.session.crash.suspect() != Some(&spec.id);
        Input::Configure(spec.id.as_str().into(), policy)
    }

    fn apply(
        &mut self,
        mut spec: PluginSpec,
        edits: &Changes,
        config_changed: bool,
        startup: bool,
        scan_start: Instant,
        batch: &mut Batch,
    ) -> Result<(), HostError> {
        let old = self.host.plugins().iter().find(|p| p.id == spec.id);
        let running = self.host.generation(&spec.id);
        if !spec.policy.enabled || self.session.crash.suspect() == Some(&spec.id) {
            let publish_policy = config_changed || old.is_none();
            if running.is_some() {
                self.unload(&spec.id, batch);
            }
            if publish_policy {
                self.host.out.control(self.policy(&spec));
            }
            self.host.remember(spec);
            return Ok(());
        }
        let source_changed = self.reload_all
            || self.reload_plugins.contains(spec.id.as_str())
            || old.is_none_or(|p| {
                p.origin != spec.origin || p.source != spec.source || p.script != spec.script
            })
            || touched(&spec, edits);
        let settings_changed = old.is_some_and(|p| !same_settings(&p.settings, &spec.settings))
            || config_changed
                && running.as_ref().is_some_and(|g| {
                    g.delivered_settings
                        .lock()
                        .expect("delivered Settings")
                        .as_ref()
                        .is_some_and(|(_, s)| !same_settings(s, &spec.settings))
                });
        // 致命异常已停用的代次只更新离线快照，不能把改 Settings 当作一次重试。
        if let Some(g) = &running
            && !source_changed
            && (!settings_changed
                || !g.is_active()
                || g.settings_listeners.load(Ordering::Acquire) > 0)
        {
            if config_changed {
                self.host.out.control(self.policy(&spec));
            }
            if settings_changed && g.is_active() {
                spec.settings = g.deliver_settings(spec.settings, Some(scan_start));
            }
            self.host.remember(spec);
            return Ok(());
        }

        // 受管包已完成替换。若新 DLL 准备失败，退役旧代，并将错误归给实际安装的版本。
        let replacement =
            (spec.managed() && running.is_some() && old.is_some_and(|p| p.source != spec.source))
                .then(|| spec.clone());
        if running.is_none() {
            self.host.remember(spec.clone());
        }
        let launch = self.prepare(spec).inspect_err(|_| {
            if let Some(spec) = replacement {
                self.unload(&spec.id, batch);
                self.host.remember(spec);
            }
        })?;
        if running.is_none() {
            return self.start(
                launch,
                if startup {
                    Start::Startup
                } else {
                    Start::Enable
                },
            );
        }
        batch.reloads.push(launch);
        Ok(())
    }

    fn prepare(&mut self, spec: PluginSpec) -> Result<Launch, HostError> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(HostError::HandlesExhausted)?;
        let dir = shadow::prepare(
            &self.paths.shadow_root,
            &spec,
            self.generation,
            spec.directory_plugin,
        )
        .inspect_err(|error| {
            if spec.managed() {
                return;
            }
            // 开发源码可能连续保存，先纠正实际未加载的入口。
            self.host.router.diagnostics.failed_replacement(&spec);
            if error.kind() == io::ErrorKind::InvalidData
                && fs::read_to_string(&spec.source).is_ok_and(|s| s != spec.script.as_ref())
            {
                // A second save raced discovery. Reparse its Header before touching
                // the old generation; a permanently invalid image never schedules a retry.
                self.changes.changed_path(spec.source.clone());
            }
        })?;
        Ok(Launch {
            spec,
            dir,
            generation: self.generation,
        })
    }

    fn start(&mut self, launch: Launch, kind: Start) -> Result<(), HostError> {
        let Launch {
            spec,
            dir,
            generation,
        } = launch;
        if self.changes.stopped() {
            remove_shadow(&dir);
            return Ok(());
        }
        let id = spec.id.clone();
        // 等待旧代退出期间可能已卸载或再次更新，过期的入口不能进入 Lua。
        if spec.managed() {
            let current = managed::is_current(&self.paths.packages_dir(), &spec);
            if !matches!(current, Ok(true)) {
                remove_shadow(&dir);
                return current.map(drop).map_err(Into::into);
            }
        }
        let result = (|| {
            let init = match kind {
                Start::Startup => Some(self.session.begin(&id, false)?),
                Start::Retry => Some(self.session.begin(&id, true)?),
                Start::Enable | Start::Reload => None,
            };
            // 重载的策略已与旧代输出撤销、Reload 在同一把邮箱锁内发布。
            if !matches!(kind, Start::Reload) {
                self.host.out.control(self.policy(&spec));
            }
            // SAFETY: The installed or explicitly trusted runtime paths supply this
            // generation's source, modules and subsequent edits. Lua stays on its thread.
            unsafe { self.host.start_generation(spec, Some(&dir), init) }
        })();
        if result.is_err() {
            remove_shadow(&dir);
        } else {
            tracing::info!(plugin = %id, generation, "plugin generation started");
        }
        result
    }

    fn unload(&mut self, id: &str, batch: &mut Batch) {
        if let Some(old) = self
            .host
            .transition(id, Retirement::Unload, [Input::Unload(id.into())])
        {
            self.session.finished(id);
            batch.retiring.push((old, None));
        }
    }

    fn retire_all(&mut self, batch: &mut Vec<(Generation, Option<Launch>)>) {
        let ids: Vec<_> = self.host.plugins().iter().map(|p| p.id.clone()).collect();
        for id in ids {
            if let Some(old) = self.host.transition(&id, Retirement::Unload, []) {
                batch.push((old, None));
            }
        }
    }

    fn stop(&mut self) {
        let mut batch = Vec::new();
        self.retire_all(&mut batch);
        Generation::finish_batch(batch, |_| {});
        if let Err(error) = self.session.healthy() {
            tracing::error!(%error, "clearing plugin initialization on orderly shutdown");
        }
    }
}

fn touched(spec: &PluginSpec, edits: &Changes) -> bool {
    // 文件通知只覆盖开发源码；受管插件按安装记录的入口变化换代。
    if spec.managed() {
        return false;
    }
    let dir = spec
        .source
        .parent()
        .expect("discovered entry has a directory");
    edits.affects(|path, change| {
        // Writes below a watched directory also change its own timestamp.
        if path == spec.source || change == Change::Entry && spec.source.starts_with(path) {
            return true;
        }
        if spec.directory_plugin {
            path.starts_with(dir)
                && match path.extension() {
                    Some(ext) => ext.eq_ignore_ascii_case("lua") || ext.eq_ignore_ascii_case("dll"),
                    None => change == Change::Entry,
                }
        } else {
            path.parent() == Some(dir)
                && path
                    .file_name()
                    .is_some_and(|n| !n.as_encoded_bytes().starts_with(b"."))
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        }
    })
}
