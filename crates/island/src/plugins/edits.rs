//! 紧凑菜单与偏好窗口共用的配置入口。所有调用都在后台线程。
use super::Runtime;
use crate::config_writer::ConfigEdit;
use anyhow::{Context, Result, bail, ensure};
use island_core::{
    DockPosition, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy, ReducedMotionPolicy,
    activity::{ChannelId, ChannelPolicy, InterruptionLevel, Residency},
    hotkey::Bindings,
    prefs::{
        SettingKind, SettingValue,
        window::{ChannelEdit, ShortcutSelection},
    },
    stage::{HidePolicy, WindowMode},
};
use island_script::{PluginSpec, dock_position_to_toml, monitor_policy_to_toml, setting_to_toml};
use island_win::{HotkeyStatus, InputSender};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use toml::Value;

fn shortcut_edit(key: &str, next: Option<HotkeyConfig>) -> ConfigEdit {
    let value = next.map(|c| {
        if c.enabled {
            Value::String(c.binding.to_string())
        } else {
            Value::Table(toml::Table::from_iter([
                ("binding".to_owned(), c.binding.to_string().into()),
                ("enabled".to_owned(), false.into()),
            ]))
        }
    });
    ConfigEdit::new(&["shortcuts", key], None, value.as_ref())
}

fn shortcut_edits(
    original: &Bindings,
    status: &BTreeMap<Arc<str>, HotkeyStatus>,
    (key, previous): &ShortcutSelection,
    next: Option<HotkeyConfig>,
    replace: Option<ShortcutSelection>,
) -> Result<Vec<ConfigEdit>> {
    ensure!(
        original.get(key) == previous.as_ref(),
        "快捷键已变更，请重试"
    );
    ensure!(next.is_some() || previous.is_some(), "命令未绑定快捷键");
    let conflict = next.and_then(|c| {
        let configured = original.iter().map(|(id, c)| (id, Some(*c), None));
        let active = status.iter().map(|(id, s)| (id, None, s.active()));
        c.binding
            .owner(configured.chain(active))
            .filter(|id| *id != key)
            .map(|id| (id.clone(), original.get(id).copied()))
    });
    ensure!(conflict == replace, "快捷键归属已变更，请重新确认");
    let mut edits = Vec::new();
    // 只转移回退键时，不删除原命令另行配置的新键。
    if let Some((id, Some(old))) = replace
        && next.is_some_and(|c| c.binding == old.binding)
    {
        edits.push(shortcut_edit(&id, None));
    }
    edits.push(shortcut_edit(key, next));
    Ok(edits)
}

#[test]
fn shortcut_reassignment_commits_host_and_plugin_values_together() -> Result<()> {
    use super::tests::{isolated_installation, start_runtime};
    use island_core::{
        hotkey::{PAUSE, PREFERENCES},
        stage::Input,
    };
    use std::{sync::mpsc, time::Duration};
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    let file = dir.join("config.toml");
    std::fs::write(
        &file,
        "# 快捷键\n[shortcuts]\n'host.pause' = { binding = 'Ctrl+Alt+T', enabled = false }\n",
    )?;
    std::fs::write(
        dir.join("plugins/timer.lua"),
        r#"--[[
==IslandPlugin==
@id timer
@name 计时器
@version 1
@api 1
==/IslandPlugin==
]]
local act = island.activity {}
island.on("hide", function() act:finish() end)"#,
    )?;
    let (tx, rx) = mpsc::channel();
    let runtime = start_runtime(move |input| match input {
        Input::Commands(_, _, targets) => tx.send(targets).is_ok(),
        _ => true,
    })?;
    let targets = rx.recv_timeout(Duration::from_secs(5))?;
    let plugin = targets.first_key_value().unwrap().0.as_ref();
    let writer = &runtime.writers.config;
    let original = island_script::discover(&dir)?.hotkey?;
    let previous = original[PAUSE];
    let binding = HotkeyConfig {
        enabled: true,
        ..previous
    };
    let transfer = shortcut_edits(
        &original,
        &BTreeMap::new(),
        &(plugin.into(), None),
        Some(binding),
        Some((PAUSE.into(), Some(previous))),
    )?;
    let current = writer.save_shortcuts(transfer.clone(), original.clone())?;
    assert!(writer.save_shortcuts(transfer, original).is_err());
    assert!(!current.contains_key(PAUSE));
    // 插件配置了 Ctrl+Alt+T，但因冲突仍用旧键。仅转让旧键时须保留插件的自定义配置。
    let fallback = HotkeyConfig {
        binding: "Ctrl+Alt+M".parse()?,
        enabled: true,
    };
    let status = [(
        plugin.into(),
        HotkeyStatus::Conflict {
            requested: binding.binding,
            active: Some(fallback.binding),
        },
    )]
    .into();
    let target = (PREFERENCES.into(), None);
    let reassign = |replace| shortcut_edits(&current, &status, &target, Some(fallback), replace);
    assert!(reassign(None).is_err());
    let transfer = reassign(Some((plugin.into(), Some(binding))))?;
    let current = writer.save_shortcuts(transfer, current)?;
    assert_eq!(current[plugin], binding);
    assert_eq!(current[PREFERENCES], fallback);
    assert_eq!(island_script::discover(&dir)?.hotkey?, current);

    let disable = vec![shortcut_edit(plugin, Some(previous))];
    let disabled = writer.save_shortcuts(disable, current.clone())?;
    let saved = std::fs::read_to_string(&file)?;
    assert!(saved.contains("# 快捷键"));
    let keys = island_script::discover(&dir)?.hotkey?;
    assert!(!keys[plugin].enabled && !keys.contains_key(PAUSE));
    let clear = vec![shortcut_edit(plugin, None)];
    assert!(writer.save_shortcuts(clear.clone(), current).is_err());
    let before = writer.save_shortcuts(clear, disabled)?;
    assert_eq!(before, Bindings::from([(PREFERENCES.into(), fallback)]));
    // 模拟预注册成功，转让事务等到写入线程受理时，活动已被撤回。
    let claim = |key: &str| {
        shortcut_edits(
            &before,
            &BTreeMap::new(),
            &(key.into(), None),
            Some(fallback),
            Some((PREFERENCES.into(), Some(fallback))),
        )
    };
    let stale = claim(plugin)?;
    assert!(runtime.routes.has_command(plugin));
    assert!(runtime.routes.send(
        "timer",
        island_script::PluginEvent::Custom {
            name: "hide".into(),
            payload: None,
        }
    ));
    assert!(rx.recv_timeout(Duration::from_secs(5))?.is_empty());
    let error = writer.save_shortcuts(stale, before.clone()).unwrap_err();
    assert!(error.to_string().contains("活动暂未发布"));
    let removed = claim("timer.removed@test")?;
    assert!(writer.save_shortcuts(removed, before.clone()).is_err());
    assert_eq!(island_script::discover(&dir)?.hotkey?, before);

    runtime.supervisor.shutdown()?;
    Ok(())
}

fn local_plugin_key(path: &Path) -> String {
    let resolved = path
        .canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_lowercase()
}

fn edit(path: &[&str], default: impl Into<Value>, value: impl Into<Value>) -> ConfigEdit {
    ConfigEdit::new(path, Some(&default.into()), Some(&value.into()))
}

fn channel_edits(spec: &PluginSpec, id: &str, change: ChannelEdit) -> Result<Vec<ConfigEdit>> {
    use ChannelEdit::*;
    let field = |key| ["plugins", spec.id.as_str(), "channels", id, key];
    let (base, prefs) = spec.policy.channel_config(id).context("该渠道已不存在")?;
    let resident = |value| match value {
        Residency::Always => "always",
        Residency::OnDemand => "on_demand",
        Residency::Off => "off",
    };
    let level = |value| match value {
        InterruptionLevel::Peek => "peek",
        InterruptionLevel::Banner => "banner",
        InterruptionLevel::Prominent => "prominent",
    };
    Ok(vec![match (base, change) {
        (ChannelPolicy::Activity { resident: default }, Resident(next)) => {
            edit(&field("resident"), resident(default), resident(next))
        }
        (ChannelPolicy::Alert { enabled, .. }, Enabled(next)) => {
            edit(&field("enabled"), enabled, next)
        }
        (ChannelPolicy::Alert { level: default, .. }, Level(next)) => {
            edit(&field("level"), level(default), level(next))
        }
        (ChannelPolicy::Alert { .. }, BreakFullscreen(next)) => {
            ensure!(
                !next || prefs.apply(base).is_prominent(),
                "仅强提醒支持全屏穿透"
            );
            edit(&field("break_fullscreen"), false, next)
        }
        // 只复原宿主管理的字段，保留用户在本渠道手写的其他键及注释。
        (_, Reset) => {
            return Ok(["resident", "enabled", "level", "break_fullscreen"]
                .map(|name| ConfigEdit::new(&field(name), None, None))
                .into());
        }
        _ => bail!("渠道类型已变更"),
    }])
}

impl Runtime {
    fn spec(&self, id: &str) -> Result<Arc<PluginSpec>> {
        self.routes.plugin_spec(id).context("插件已移除")
    }

    pub(super) fn writable(&self) -> Result<()> {
        ensure!(!self.routes.has_config_error(), "请先修复 config.toml");
        Ok(())
    }

    fn submit(&self, edits: Vec<ConfigEdit>) -> Result<()> {
        self.writable()?;
        self.writers.config.submit(edits)?;
        // 重扫叠加未落盘的策略，仍由 Supervisor 独占启停、Safe Mode 与 Stage 配置顺序。
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn channel(&self, channel: &ChannelId, change: ChannelEdit) -> Result<()> {
        let spec = self.spec(&channel.plugin)?;
        self.submit(channel_edits(&spec, &channel.channel, change)?)
    }

    pub(super) fn enable(&self, id: &str, enabled: bool) -> Result<()> {
        self.spec(id)?;
        self.submit(vec![edit(&["plugins", id, "enabled"], true, enabled)])
    }

    pub(super) fn add_local_plugin(&self, path: std::path::PathBuf) -> Result<()> {
        self.writable()?;
        let clean = std::path::absolute(&path).context("无效的本地插件路径")?;
        let spec = island_script::validate_local_plugin(
            &clean,
            island_script::managed::root().ok().as_deref(),
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let config = &self.writers.config;
        let original = config.overrides()?.remove("local_plugins");
        let mut entries = match &original {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .context("请先修复 config.toml 中的 local_plugins")?
                .clone(),
        };
        if entries.iter().any(|v| !v.is_str()) {
            bail!("请先修复 config.toml 中的 local_plugins");
        }
        let key = local_plugin_key(&clean);
        if entries
            .iter()
            .filter_map(Value::as_str)
            .any(|existing| local_plugin_key(Path::new(existing.trim())) == key)
        {
            bail!("该本地插件已添加");
        }
        if self.routes.plugin_spec(&spec.id).is_some() {
            bail!("@id {} 与已加载插件冲突", spec.id);
        }
        entries.push(Value::String(clean.to_string_lossy().into_owned()));
        let change = edit(
            &["local_plugins"],
            Value::Array(Vec::new()),
            Value::Array(entries),
        );
        config.submit_if_current(change, original)?;
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn remove_local_plugin(&self, path: std::path::PathBuf) -> Result<()> {
        self.writable()?;
        let target_text = path.to_string_lossy();
        let target_key = local_plugin_key(&path);
        let config = &self.writers.config;
        let original = config.overrides()?.remove("local_plugins");
        let Some(value) = &original else {
            return Ok(());
        };
        let mut entries = value
            .as_array()
            .context("config.toml 中的 local_plugins 应为路径数组")?
            .clone();
        let before = entries.len();
        entries.retain(|v| {
            let Some(existing) = v.as_str() else {
                return true;
            };
            let trimmed = existing.trim();
            trimmed != target_text && local_plugin_key(Path::new(trimmed)) != target_key
        });
        if entries.len() == before {
            return Ok(());
        }
        let change = edit(
            &["local_plugins"],
            Value::Array(Vec::new()),
            Value::Array(entries),
        );
        config.submit_if_current(change, original)?;
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn notification_source(
        &self,
        generation: u64,
        source: String,
        enabled: bool,
    ) -> Result<()> {
        // 由宿主按用户看到的代次找回身份，迟到的点击不能给换签后的插件授权。
        let snapshot = self.routes.diagnostics();
        let plugin = snapshot
            .plugins
            .into_iter()
            .find(|p| {
                p.generation == Some(generation) && p.notification_sources.contains_key(&source)
            })
            .context("插件订阅已变化，请重新打开设置")?;
        self.writable()?;
        self.writers.config.notification_source(
            plugin.spec.notification_key(),
            source,
            enabled,
            plugin
                .notification_sources
                .into_keys()
                .map(|s| {
                    let default = plugin.notification_defaults.contains(&s);
                    (s, default)
                })
                .collect(),
        )?;
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn priorities(&self, changes: Vec<(Arc<str>, Option<u8>)>) -> Result<()> {
        let catalog = self.routes.diagnostics();
        let mut edits = Vec::with_capacity(changes.len());
        for (id, priority) in changes {
            let plugin = catalog.plugin(&id).context("插件已移除，请重新排列")?;
            ensure!(plugin.health.running(), "插件已停止，请重新排列");
            ensure!(
                plugin
                    .spec
                    .policy
                    .preference_channels(&plugin.activities, None)
                    .any(|c| matches!(c.policy, ChannelPolicy::Activity { .. })),
                "纯 Alert 插件没有 Dock 顺位"
            );
            ensure!(priority.is_none_or(|p| p <= 100), "Priority 超出 0–100");
            // 从未自报时的 50 只是参考值，不能据此删除用户明确设置的 50。
            edits.push(ConfigEdit::new(
                &["plugins", &id, "priority"],
                plugin.reported_priority.map(Value::from).as_ref(),
                priority.map(Value::from).as_ref(),
            ));
        }
        self.submit(edits)
    }

    pub(super) fn setting(&self, id: &str, key: &str, value: Option<SettingValue>) -> Result<()> {
        self.writable()?;
        let spec = self.spec(id)?;
        let setting = spec.schema.get(key).context("设置项已移除")?;
        // secret_ref 在 TOML 中只能是引用；结构化数据只能由插件事务提交。
        ensure!(
            value.is_none()
                || !matches!(
                    setting.kind,
                    SettingKind::SecretRef { .. } | SettingKind::Custom
                ),
            "请使用此设置项的专用编辑器"
        );
        let value = value.as_ref().map(setting_to_toml).transpose()?;
        self.writers.config.set_setting(
            id,
            key,
            &setting_to_toml(&setting.default)?,
            value.as_ref(),
        )?;
        Ok(())
    }

    pub(super) fn auto_hide_dock(&self, enabled: bool) -> Result<()> {
        self.submit(vec![edit(&["auto_hide_dock"], false, enabled)])
    }

    pub(super) fn avoid_close_buttons(&self, enabled: bool) -> Result<()> {
        self.submit(vec![edit(&["avoid_close_buttons"], true, enabled)])
    }

    pub(super) fn expand_on_hover(&self, enabled: bool) -> Result<()> {
        self.submit(vec![edit(&["expand_on_hover"], false, enabled)])
    }

    pub(super) fn window_hide(&self, mode: WindowMode, hide: bool) -> Result<()> {
        let (key, default) = match mode {
            WindowMode::Fullscreen => ("fullscreen_hide", true),
            WindowMode::Maximized => ("maximized_hide", false),
        };
        self.submit(vec![edit(&[key], default, hide)])
    }

    pub(super) fn screenshot_hide(&self, hide: bool) -> Result<()> {
        self.submit(vec![edit(&["screenshot_hide"], false, hide)])
    }

    pub(super) fn allow_app(&self, mode: WindowMode, name: &str, enabled: bool) -> Result<()> {
        self.writable()?;
        let key = match mode {
            WindowMode::Fullscreen => "fullscreen_allowlist",
            WindowMode::Maximized => "maximized_allowlist",
        };
        let name = HidePolicy::app_name(name).context("请选择应用的 .exe 文件")?;
        // 按文件名增删，不用偏好窗口的旧快照覆盖连续操作或外部修改。
        let config = &self.writers.config;
        let original = config.overrides()?.remove(key);
        let mut apps = match &original {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .context("白名单应为应用文件名数组")?
                .clone(),
        };
        let matches = |v: &Value| v.as_str().is_some_and(|app| app.to_lowercase() == name);
        if apps.iter().any(matches) == enabled {
            return Ok(());
        }
        if enabled {
            apps.push(name.into());
        } else {
            apps.retain(|v| !matches(v));
        }
        let change = edit(&[key], Value::Array(Vec::new()), Value::Array(apps));
        config.submit_if_current(change, original)?;
        self.supervisor.refresh_preferences();
        Ok(())
    }

    pub(super) fn monitor(&self, policy: MonitorPolicy) -> Result<()> {
        self.submit(vec![edit(
            &["monitor_policy"],
            "cursor",
            monitor_policy_to_toml(policy),
        )])
    }

    pub(super) fn dock_position(&self, position: DockPosition) -> Result<()> {
        let value = dock_position_to_toml(position).context("停靠区位置超出工作区")?;
        self.submit(vec![edit(&["dock_position"], "top_center", value)])
    }

    pub(super) fn scale(&self, scale: IslandScale) -> Result<()> {
        let value = scale.percent().map(Value::from);
        let edit = ConfigEdit::new(&["scale_percent"], None, value.as_ref());
        self.submit(vec![edit])
    }

    pub(super) fn minimal_threshold(&self, threshold: MinimalThreshold) -> Result<()> {
        let value = threshold.percent().map(Value::from);
        let edit = ConfigEdit::new(&["minimal_threshold_percent"], None, value.as_ref());
        self.submit(vec![edit])
    }

    pub(super) fn motion(&self, policy: ReducedMotionPolicy) -> Result<()> {
        let value = match policy {
            ReducedMotionPolicy::System => "system",
            ReducedMotionPolicy::Reduced => "reduced",
            ReducedMotionPolicy::Full => "full",
        };
        self.submit(vec![edit(&["reduced_motion"], "system", value)])
    }

    pub(super) fn hotkey(
        &self,
        ui: &InputSender,
        target: ShortcutSelection,
        next: Option<HotkeyConfig>,
        replace: Option<ShortcutSelection>,
    ) -> Result<()> {
        self.writable()?;
        let config = &self.writers.config;
        let original = island_script::bindings_from_overrides(&config.overrides()?)
            .map_err(anyhow::Error::msg)?;
        let edits = shortcut_edits(&original, &ui.hotkey_status(), &target, next, replace)?;
        if let Some(config) = next.filter(|c| c.enabled)
            && matches!(
                ui.reserve_hotkey(target.0, config.binding)?,
                HotkeyStatus::Conflict { .. }
            )
        {
            // 注册状态订阅已把冲突交给录制器原地提示，不提交也不重复弹出全局错误。
            return Ok(());
        }
        // 只交接实际写入的绑定；写盘失败撤销预注册并按最新配置重扫。
        let result = match config.save_shortcuts(edits, original) {
            Ok(saved) => ui.finish_hotkeys(Some(saved)).map_err(Into::into),
            Err(error) => {
                ui.finish_hotkeys(None)?;
                Err(error)
            }
        };
        self.supervisor.refresh_preferences();
        result
    }
}
