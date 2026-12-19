//! 紧凑菜单与偏好窗口共用的配置入口。所有调用都在后台线程。
use super::Runtime;
use crate::config_writer::ConfigEdit;
use anyhow::{Context, Result, bail, ensure};
use island_core::{
    DockPosition, Hotkey, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy,
    ReducedMotionPolicy,
    activity::{ChannelId, ChannelPolicy, InterruptionLevel, Residency},
    prefs::{SettingKind, SettingValue, window::ChannelEdit},
    stage::{HidePolicy, WindowMode},
};
use island_script::{PluginSpec, dock_position_to_toml, setting_to_toml};
use island_win::{HotkeyStatus, InputSender};
use std::{path::Path, sync::Arc};
use toml::Value;

pub(super) fn active_hotkey(status: HotkeyStatus) -> Option<Hotkey> {
    match status {
        HotkeyStatus::Registered(key) => Some(key),
        HotkeyStatus::Conflict { active, .. } => active,
        HotkeyStatus::Disabled => None,
    }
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
        let value = match policy {
            MonitorPolicy::Primary => "primary",
            MonitorPolicy::Cursor => "cursor",
            MonitorPolicy::Foreground => "foreground",
        };
        self.submit(vec![edit(&["monitor_policy"], "cursor", value)])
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

    pub(super) fn hotkey(&self, ui: &InputSender, next: HotkeyConfig) -> Result<()> {
        self.writable()?;
        let previous = active_hotkey(ui.hotkey_status());
        if matches!(ui.apply_hotkey(next)?, HotkeyStatus::Conflict { .. }) {
            // 注册状态订阅已把冲突交给录制器原地提示，不提交也不重复弹出全局错误。
            return Ok(());
        }
        // 先握手再写入。注册成功到提交之间若配置被锁定，回退到之前实际持有的键。
        self.submit(vec![
            edit(&["hotkey_enabled"], true, next.enabled),
            edit(
                &["hotkey"],
                HotkeyConfig::default().binding.to_string(),
                next.binding.to_string(),
            ),
        ])
        .inspect_err(|_| {
            let _ = ui.apply_hotkey(HotkeyConfig {
                enabled: previous.is_some(),
                binding: previous.unwrap_or_default(),
            });
        })
    }
}
