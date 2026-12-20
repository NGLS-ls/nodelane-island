//! 一个窗口对应一个后台服务；关窗时连同订阅、会话和预览请求一起释放。
mod interaction;
mod snapshot;
#[cfg(test)]
mod tests;

use super::{Runtime, tray};
use crate::autostart;
use anyhow::{Context, Result, bail, ensure};
use interaction::Preview;
use island_core::{
    activity::ChannelId,
    prefs::window::{AppUpdate, Command, Open, PluginSource, Snapshot},
    stage::Input,
};
use island_script::{DiagnosticsSubscription, PrefsSession};
use island_win::{
    open_path, open_text_file,
    preferences::{Backend, Preferences},
};
use std::{
    os::windows::io::{AsHandle, BorrowedHandle},
    path::PathBuf,
    sync::Arc,
};

pub(super) fn installed(
    controls: Arc<tray::Tray>,
    runtime: &Result<Arc<Runtime>>,
) -> Arc<Preferences> {
    // 常驻工厂不持有运行时；仅打开的窗口阻止 Supervisor 退出。
    let source = runtime
        .as_ref()
        .map(Arc::downgrade)
        .map_err(|e| format!("插件运行时启动失败：{e}"));
    Arc::new(Preferences::new(move || {
        let start = || {
            let runtime = source
                .as_ref()
                .map_err(Clone::clone)?
                .upgrade()
                .ok_or("插件运行时已关闭")?;
            Window::connect(controls.clone(), runtime).map_err(|e| e.to_string())
        };
        match start() {
            Ok(service) => Box::new(service),
            Err(error) => Box::new(Unavailable {
                controls: controls.clone(),
                error: error.into(),
                mode: tray::Mode::Installed,
            }),
        }
    }))
}

#[cfg(any(debug_assertions, feature = "dev-tools"))]
pub(crate) fn demo_preferences(controls: Arc<tray::Tray>) -> Arc<Preferences> {
    Arc::new(Preferences::new(move || {
        Box::new(Unavailable {
            controls: controls.clone(),
            error: "演示模式未加载插件，偏好设置仅在正常启动时可用".into(),
            mode: tray::Mode::Demo,
        })
    }))
}

struct Unavailable {
    controls: Arc<tray::Tray>,
    error: Arc<str>,
    mode: tray::Mode,
}

impl Backend for Unavailable {
    fn snapshot(&mut self) -> Snapshot {
        Snapshot {
            hidden: self.controls.paused(),
            error: Some(self.error.clone()),
            ..Default::default()
        }
    }

    fn command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Resume => self.controls.set_paused(false),
            Command::Inspect(_) | Command::Select(_) => Ok(()),
            Command::Open(open) if matches!(self.mode, tray::Mode::Installed) => {
                open_location(open, None, &[])
            }
            _ => return Err(self.error.to_string()),
        }
        .map_err(|e| e.to_string())
    }

    fn handles(&self) -> Vec<BorrowedHandle<'_>> {
        Vec::new()
    }

    fn ui(&self) -> Option<&island_win::InputSender> {
        Some(&self.controls.ui)
    }
}

fn open_location(
    open: Open,
    dev_root: Option<&std::path::Path>,
    local_sources: &[PathBuf],
) -> Result<()> {
    match open {
        Open::Config => tray::edit_config()?,
        Open::Logs | Open::State => {
            let local =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA missing")?);
            let path = local.join("Island").join(if matches!(open, Open::Logs) {
                "logs"
            } else {
                "state"
            });
            std::fs::create_dir_all(&path)?;
            open_path(&path)?;
        }
        Open::Source(path) => {
            ensure!(
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
                    && (dev_root.is_some_and(|root| path.starts_with(root))
                        || local_sources.iter().any(|allowed| allowed == &path)),
                "仅可打开开发目录或已登记的本地插件源码"
            );
            open_text_file(&path)?;
        }
    }
    Ok(())
}

struct Window {
    controls: Arc<tray::Tray>,
    runtime: Arc<Runtime>,
    diagnostics: DiagnosticsSubscription,
    _hotkey: Box<dyn Send>,
    _displays: Box<dyn Send>,
    display_generation: u64,
    state: Snapshot,
    selected: Option<Arc<str>>,
    inspecting: bool,
    generation: Option<u64>,
    session: Option<PrefsSession>,
    sequence: u64,
    visible: Vec<ChannelId>,
    cards: Vec<Preview>,
    trial: Option<Preview>,
}

impl Window {
    fn connect(controls: Arc<tray::Tray>, runtime: Arc<Runtime>) -> Result<Self> {
        let routes = runtime.routes.clone();
        let diagnostics = routes.subscribe_diagnostics()?;
        let display_routes = routes.clone();
        let displays = controls
            .ui
            .subscribe_displays(move || display_routes.notify_diagnostics());
        let hotkey = controls
            .ui
            .subscribe_hotkey(move || routes.notify_diagnostics());
        Ok(Self {
            controls,
            state: Snapshot {
                dev_root: runtime.dev_root.clone(),
                ..Snapshot::default()
            },
            runtime,
            diagnostics,
            _hotkey: Box::new(hotkey),
            _displays: Box::new(displays),
            display_generation: 0,
            selected: None,
            inspecting: false,
            generation: None,
            session: None,
            sequence: 0,
            visible: Vec::new(),
            cards: Vec::new(),
            trial: None,
        })
    }

    fn dispatch(&mut self, command: Command) -> Result<()> {
        let runtime = &self.runtime;
        match command {
            Command::Store(action) => {
                // 排空商店后不能再开始新的下载；取消或失败时立即恢复。
                ensure!(
                    !matches!(runtime.updates.snapshot(), AppUpdate::Installing),
                    "正在更新 NodeLane Island"
                );
                runtime.store.send(action)?;
            }
            Command::CheckUpdate => runtime.updates.check(None),
            Command::DownloadUpdate(setup) => {
                runtime.updates.download(setup, self.controls.ui.clone())?
            }
            Command::CancelDownload(id) => runtime.updates.cancel(id),
            Command::UpdateOnExit(setup, enabled) => runtime.updates.schedule(&setup, enabled)?,
            Command::InstallUpdate(setup) => runtime.updates.install(
                setup,
                self.controls.ui.clone(),
                runtime.store.drained()?,
            )?,
            Command::Resume => self.controls.set_paused(false)?,
            Command::Reload(id) => runtime.supervisor.reload_plugin(id),
            Command::Retry(id) => ensure!(
                runtime.supervisor.clear_safe_mode_and_reload(&id),
                "插件已不在 Safe Mode 隔离中"
            ),
            Command::Enable(id, enabled) => {
                runtime.enable(&id, enabled)?;
                if !enabled {
                    self.trial.take_if(|trial| trial.channel.plugin == id);
                }
            }
            Command::AddLocalPlugin(path) => runtime.add_local_plugin(path)?,
            Command::RemoveLocalPlugin(path) => {
                if let Some(plugin) = self
                    .state
                    .plugins
                    .iter()
                    .find(|p| matches!(&p.source_kind, PluginSource::Local(e) if e == &path))
                {
                    let id = plugin.id.clone();
                    self.trial.take_if(|trial| trial.channel.plugin == id);
                }
                runtime.remove_local_plugin(path)?;
            }
            Command::NotificationSource(generation, source, enabled) => {
                runtime.notification_source(generation, source, enabled)?;
            }
            Command::Priorities(changes) => runtime.priorities(changes)?,
            Command::Return(members) => {
                // 点击后到执行前可能停用或卸载成员；Stage 另行防止归位刚合并的新组。
                let snapshot = runtime.routes.diagnostics();
                ensure!(
                    members.iter().all(|id| snapshot
                        .plugin(&id.plugin)
                        .is_some_and(|p| p.health.running())),
                    "停放组中有插件未运行，请先恢复后再归位"
                );
                self.controls.ui.send(Input::ReturnMembers(members))?;
            }
            Command::Prune(mut members) => {
                let snapshot = runtime.routes.diagnostics();
                // 安装记录或入口读取失败时，缺席不足以证明已卸载。
                ensure!(
                    !snapshot.scanning
                        && snapshot.config_error.is_none()
                        && snapshot.rejected.is_empty(),
                    "请在插件加载完成且无错误后清理失效的停放位置"
                );
                members.retain(|id| snapshot.plugin(&id.plugin).is_none());
                if !members.is_empty() {
                    self.controls.ui.send(Input::PruneMembers(members))?;
                }
            }
            Command::Channel(id, edit) => {
                runtime.channel(&id, edit)?;
                // 配置落盘和路由更新之间有间隔；已受理的策略变更立即撤销该渠道旧试发。
                self.trial.take_if(|trial| trial.channel == id);
            }
            Command::Inspect(id) => self.select(Some(id), true),
            Command::Select(plugin) => self.select(plugin, false),
            Command::Action { session, event } => {
                runtime.writable()?;
                ensure!(
                    self.state.session.as_ref().is_some_and(|s| s.id == session)
                        && self
                            .session
                            .as_ref()
                            .is_some_and(|s| s.action(event.id, event.payload)),
                    "偏好会话已过期或暂时繁忙"
                );
            }
            Command::VisibleChannels(ids) => self.visible = ids,
            Command::TestAlert(id) => self.test_alert(id),
            Command::Setting { plugin, key, value } => runtime.setting(&plugin, &key, value)?,
            Command::Secret {
                plugin,
                key,
                expected_slot,
                value,
            } => {
                runtime.writable()?;
                runtime
                    .writers
                    .config
                    .secret(plugin, key, expected_slot, value)?;
            }
            Command::Undo(id) => {
                runtime.writable()?;
                runtime.writers.config.undo(id)?;
            }
            Command::Monitor(policy) => runtime.monitor(policy)?,
            Command::DockPosition(position) => runtime.dock_position(position)?,
            Command::Scale(scale) => runtime.scale(scale)?,
            Command::MinimalThreshold(threshold) => runtime.minimal_threshold(threshold)?,
            Command::AutoHideDock(enabled) => runtime.auto_hide_dock(enabled)?,
            Command::AvoidCloseButtons(enabled) => runtime.avoid_close_buttons(enabled)?,
            Command::ExpandOnHover(enabled) => runtime.expand_on_hover(enabled)?,
            Command::Motion(policy) => runtime.motion(policy)?,
            Command::WindowHide(mode, hide) => runtime.window_hide(mode, hide)?,
            Command::ScreenshotHide(hide) => runtime.screenshot_hide(hide)?,
            Command::AllowApp(mode, name, enabled) => runtime.allow_app(mode, &name, enabled)?,
            Command::Autostart(enabled) => {
                runtime.writable()?;
                autostart::set_enabled(enabled).context("更改开机自动启动失败")?;
                self.state.environment.autostart = enabled;
            }
            Command::Hotkey {
                target,
                next,
                replace,
            } => runtime.hotkey(&self.controls.ui, target, next, replace)?,
            Command::Open(open) => {
                let mut local_sources: Vec<PathBuf> = self
                    .state
                    .plugins
                    .iter()
                    .filter(|p| matches!(p.source_kind, PluginSource::Local(_)))
                    .map(|p| p.source.clone())
                    .collect();
                for entry in self.state.local_plugins.iter() {
                    if entry
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
                    {
                        local_sources.push(entry.clone());
                    } else {
                        local_sources.push(entry.join("init.lua"));
                    }
                }
                open_location(open, runtime.dev_root.as_deref(), &local_sources)?;
            }
            Command::Accessibility => bail!("此操作需要偏好窗口"),
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // 商店服务跨窗口保留更新结果；本地导入文件只属于当前详情。
        let _ = self
            .runtime
            .store
            .send(island_core::prefs::store::Action::CloseDetail);
    }
}

impl Backend for Window {
    fn welcome_activated(&self) {
        if let Some(dir) = super::update::installation() {
            super::consume_welcome(dir);
        }
    }

    fn snapshot(&mut self) -> Snapshot {
        if let Some(snapshot) = self.diagnostics.try_take(self.selected.as_deref()) {
            self.update(snapshot);
            self.runtime.store.sync();
        }
        self.state.store = self.runtime.store.snapshot();
        self.state.environment.update = self.runtime.updates.snapshot();
        self.state.hidden = self.controls.paused();
        self.sync_selection();
        self.drain_previews();
        self.state.clone()
    }

    fn command(&mut self, command: Command) -> Result<(), String> {
        self.dispatch(command).map_err(|error| format!("{error:#}"))
    }

    fn handles(&self) -> Vec<BorrowedHandle<'_>> {
        let mut handles = vec![self.diagnostics.wake_handle()];
        // 以上一次下发的快照为准，快照之后才到达的完成信号也要接收。
        if self.state.environment.update.busy() {
            handles.push(self.runtime.updates.changed.as_handle());
        }
        if let Some(session) = &self.session {
            handles.push(session.wake_handle());
        }
        for preview in self.cards.iter().chain(&self.trial) {
            handles.push(preview.pending.wake_handle());
        }
        handles
    }

    fn ui(&self) -> Option<&island_win::InputSender> {
        Some(&self.controls.ui)
    }
}
