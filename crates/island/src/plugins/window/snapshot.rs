use super::{Window, autostart};
use island_core::{
    hotkey::{Bindings, CommandTarget, activity_binding},
    prefs::window::{Plugin, Shortcut},
};
use island_script::{
    Credentials, DiagnosticsSnapshot, LogLevel, PluginDiagnostics, PluginRouter, PluginSpec,
    setting_from_toml,
};
use island_win::HotkeyStatus;
use std::{collections::BTreeSet, fmt::Write, sync::Arc, time::UNIX_EPOCH};
use toml::{Table, Value};

fn config_error(line: Option<usize>) -> String {
    let reason = line.map_or_else(
        || "无法读取".into(),
        |n| format!("存在语法错误（第 {n} 行）"),
    );
    format!("config.toml {reason}，当前沿用上次有效配置")
}

fn effective(spec: &PluginSpec, file: &Table) -> Option<Table> {
    let overrides = file
        .get("plugins")
        .and_then(|plugins| plugins.get(&spec.id))
        .and_then(|plugin| plugin.get("settings"))
        .and_then(Value::as_table);
    // 也要覆盖“复原最后一项”产生的空表。外部非法值沿用发现阶段逐项校正的结果。
    spec.validate_settings(overrides.unwrap_or(&Table::new()))
        .ok()
}

fn plugin(
    routes: &PluginRouter,
    diagnostic: PluginDiagnostics,
    file: Option<&Table>,
    last: Option<&Plugin>,
    detail: bool,
) -> Plugin {
    let spec = &diagnostic.spec;
    let mut log = String::new();
    if detail {
        for issue in &spec.settings_diagnostics {
            let _ = writeln!(log, "Settings {}：{}\r", issue.key, issue.reason);
        }
    }
    for entry in diagnostic.recent_log.iter().rev() {
        let time = entry.time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let level = match entry.level {
            LogLevel::Warning => "警告",
            LogLevel::Error => "错误",
        };
        let _ = write!(
            log,
            "{}.{:03} {level}",
            time.as_secs(),
            time.subsec_millis()
        );
        if let Some(generation) = entry.generation {
            let _ = write!(log, " #{generation}");
        }
        let _ = writeln!(log, " {}\r", entry.message);
    }
    // 相同代次的运行状态与日志更新无需反复读文件、解码图标。
    let image = match last.filter(|p| {
        p.generation == diagnostic.generation && p.source == spec.source && p.icon == spec.icon
    }) {
        Some(old) => old.image.clone(),
        None => spec.decode_icon(32.).unwrap_or_default(),
    };
    if detail
        && image.is_none()
        && let Some(island_core::prefs::PluginIcon::Asset(path)) = &spec.icon
    {
        let _ = writeln!(log, "无法读取插件图标：{path}\r");
    }
    let schema = if detail {
        spec.schema.clone()
    } else {
        Default::default()
    };
    let settings = if schema.is_empty() {
        Default::default()
    } else {
        // 详情可能比文件监听先发现语法错误。优先用本代已投递值，离线时才沿用同来源的缓存。
        let merged = match file {
            Some(file) => effective(spec, file),
            None => routes.delivered_settings(&diagnostic),
        };
        if file.is_none()
            && merged.is_none()
            && let Some(old) = last.filter(|p| {
                p.origin == spec.origin && p.source == spec.source && p.schema == schema
            })
        {
            old.settings.clone()
        } else {
            let values = merged.as_ref().unwrap_or(&spec.settings);
            schema
                .iter()
                .map(|(key, declaration)| {
                    let value = values
                        .get(key)
                        .map(setting_from_toml)
                        .unwrap_or_else(|| declaration.default.clone());
                    (key.to_owned(), value)
                })
                .collect()
        }
    };
    let mut secrets = BTreeSet::new();
    for (key, declaration) in schema.iter() {
        // 页面只接收槽是否存在，不读取凭据内容。
        if let Some(slot) = declaration.secret_slot(key, &settings[key]) {
            match Credentials::for_plugin(spec).and_then(|store| store.has(slot)) {
                Ok(true) => {
                    secrets.insert(key.to_owned());
                }
                Ok(false) => {}
                Err(_) => {
                    let _ = writeln!(log, "无法读取本机凭据状态\r");
                }
            }
        }
    }
    // 停用策略可能先于旧代退役到达，不能再向窗口公布它的动态页或预览能力。
    let running = diagnostic.health.running();
    Plugin {
        id: spec.id.as_str().into(),
        origin: spec.origin.clone(),
        name: spec.name.clone(),
        version: spec.version.clone(),
        author: spec.author.clone(),
        description: spec.description.clone(),
        source: spec.source.clone(),
        source_kind: spec.source_kind(),
        directory_plugin: spec.directory_plugin,
        icon: spec.icon.clone(),
        image,
        policy: spec.policy.clone(),
        schema,
        settings,
        secrets,
        notification_sources: diagnostic.notification_sources,
        reported_priority: diagnostic.reported_priority,
        activities: diagnostic.activities,
        health: diagnostic.health,
        generation: diagnostic.generation,
        listens_to_settings: diagnostic.listens_to_settings,
        dynamic_preferences: running && diagnostic.capabilities.preferences,
        preview: running && diagnostic.capabilities.preview,
        settings_revision: diagnostic.settings_revision,
        log,
    }
}

fn shortcuts(
    plugins: &[PluginDiagnostics],
    mut bindings: Bindings,
    ui: &island_win::InputSender,
) -> Arc<[Shortcut]> {
    let status = ui.hotkey_status();
    let mut rows = Shortcut::host();
    for plugin in plugins {
        let spec = &plugin.spec;
        let mut add = |key, label, description, missing: bool| {
            rows.push(Shortcut {
                key,
                plugin: Some(spec.id.as_str().into()),
                label,
                description,
                binding: None,
                active: None,
                error: missing.then(|| "活动暂未发布，再次发布后沿用此设置".into()),
                removed: missing,
            });
        };
        for (key, target) in plugin.commands.iter() {
            if let CommandTarget::Activity(id) = target {
                let label = if plugin.activities.len() == 1 {
                    format!("展开或收起{}", spec.name)
                } else {
                    format!("展开或收起{} · {}", spec.name, id.escape_debug())
                };
                add(key.clone(), label.into(), None, false);
            }
        }
        for command in spec.commands.iter() {
            add(
                command.key.clone(),
                command.label.clone(),
                command.description.clone(),
                false,
            );
        }
        // 暂未发布和更换来源分开显示；前者仍归本插件，允许清除但不再接受改绑。
        use std::ops::Bound::{Included, Unbounded};
        let prefix = spec.activity_key_prefix();
        for (key, _) in bindings.range::<str, _>((Included(prefix.as_str()), Unbounded)) {
            let Some(id) = key.strip_prefix(&prefix) else {
                break;
            };
            if !plugin.commands.contains_key(key) {
                add(
                    key.clone(),
                    format!("展开或收起{} · {id}", spec.name).into(),
                    None,
                    true,
                );
            }
        }
    }
    for row in &mut rows {
        row.binding = bindings.remove(&row.key);
        if row.removed {
            continue;
        }
        let state = status.get(&row.key).copied().unwrap_or_default();
        row.active = state.active();
        if let HotkeyStatus::Conflict { requested, active } = state {
            let suffix =
                active.map_or_else(|| "当前未注册".into(), |key| format!("保留原快捷键 {key}"));
            row.error = Some(format!(
                "{requested} 无法注册，可能已被系统或其他应用占用。{suffix}"
            ));
        }
    }
    // 不再声明或来源改变的命令保留供清理，不交给同名的新命令。
    for (key, binding) in bindings {
        let label = match activity_binding(&key) {
            Some((plugin, id)) => format!("{plugin} · {id}").into(),
            None => key.split('@').next().unwrap_or(&key).into(),
        };
        rows.push(Shortcut {
            key,
            plugin: None,
            label,
            description: None,
            binding: Some(binding),
            active: None,
            error: Some("命令已移除或来源已变更".into()),
            removed: true,
        });
    }
    rows.into()
}

impl Window {
    pub(super) fn update(&mut self, snapshot: DiagnosticsSnapshot) {
        let state = &mut self.state;
        state.error = snapshot.writer_error;
        state.config_error = snapshot.config_error.map(|e| config_error(e.line));
        let environment = &mut state.environment;
        if environment.version.is_empty() {
            environment.version = env!("CARGO_PKG_VERSION").into();
            environment.luajit =
                island_script::verify_runtime().unwrap_or_else(|_| "无法读取".into());
            match autostart::enabled() {
                Ok(enabled) => environment.autostart = enabled,
                Err(_) => state.error = Some("读取开机自动启动状态失败".into()),
            }
        }
        let globals = snapshot.globals;
        let display_generation = self.controls.ui.display_generation();
        if self.display_generation != display_generation {
            self.display_generation = display_generation;
            environment.monitors = island_win::attached_monitors().into();
        }
        environment.monitor_policy = globals.monitor_policy;
        environment.dock_position = globals.dock_position;
        environment.scale = globals.scale;
        environment.minimal_threshold = globals.minimal_threshold;
        environment.auto_hide_dock = globals.auto_hide_dock;
        environment.avoid_close_buttons = globals.avoid_close_buttons;
        environment.expand_on_hover = globals.expand_on_hover;
        environment.reduced_motion = globals.reduced_motion;
        environment.hide_policy = globals.hide_policy;
        environment.log_failed = crate::logging::Log::failed();
        environment.notification_error = globals.notification_error_line.map(|line| {
            format!("config.toml 第 {line} 行的系统通知来源无效。notification_sources 应按插件列出应用 ID 数组，\"*\" 表示全应用订阅。已忽略无效项。")
        });
        environment.local_plugins_error = globals.local_plugins_error_line.map(|line| {
            format!("config.toml 第 {line} 行的 local_plugins 无效。local_plugins 应为绝对路径字符串数组，已忽略无效项。")
        });
        state.local_plugins = globals.local_plugins.into();
        environment.shortcuts = shortcuts(&snapshot.plugins, globals.hotkey, &self.controls.ui);
        environment.captured_hotkey = self.controls.ui.captured_hotkey();
        environment.hotkey_error = globals.hotkey_error.map(|error| {
            let at = error
                .line
                .map_or_else(String::new, |line| format!("（第 {line} 行）"));
            format!("config.toml 中的快捷键无效{at}，沿用上次有效快捷键。请修复后再编辑。")
        });
        // 到期和撤销都由写入线程主动通知，关窗无需转移计时器。
        state.undo = snapshot.undo.map(|notice| (notice.id, notice.title));
        state.scanning = snapshot.scanning;
        state.placements = snapshot.placements.into();
        state.rejected = snapshot.rejected.into_iter().map(Into::into).collect();
        // 库、总览和渠道只消费摘要，避免为非选中插件读文档、验证 Settings 或查询 CredMan。
        let selected = self
            .selected
            .as_deref()
            .and_then(|id| snapshot.plugins.iter().find(|p| p.spec.id == id));
        state.detail = selected.and(self.selected.clone());
        let file = if state.config_error.is_none()
            && selected.is_some_and(|p| !p.spec.schema.is_empty())
        {
            match self.runtime.writers.config.overrides() {
                Ok(file) => Some(file),
                Err(error) => {
                    if let Some(syntax) = error.downcast_ref::<crate::config_writer::SyntaxError>()
                    {
                        state.config_error = Some(config_error(Some(syntax.line)));
                    } else {
                        state.error = Some("读取待保存的偏好失败".into());
                    }
                    None
                }
            }
        } else {
            None
        };
        // 新旧列表都按诊断 id 升序，新增插件不消耗后面的历史。
        let mut history = state.plugins.iter().peekable();
        let plugins: Arc<[_]> = snapshot
            .plugins
            .into_iter()
            .map(|p| {
                let id = p.spec.id.as_str();
                while history.next_if(|old| old.id.as_ref() < id).is_some() {}
                let last = history.next_if(|old| old.id.as_ref() == id);
                let detail = state.detail.as_deref() == Some(id);
                plugin(&self.runtime.routes, p, file.as_ref(), last, detail)
            })
            .collect();
        // 全局「打扰与渠道」没有选中会话；试发失败只随发起它的运行代次保留。
        if let Some((id, _)) = &state.trial_error {
            let generation = |list: &[Plugin]| {
                list.iter()
                    .find(|p| p.id == id.plugin && p.preview)
                    .and_then(|p| p.generation)
            };
            if generation(&plugins).is_none_or(|g| Some(g) != generation(&state.plugins)) {
                state.trial_error = None;
            }
        }
        // 仅在插件已应用 Settings 后才刷新预览；切等级不能复用上一档的视图。
        let current = |id: &island_core::activity::ChannelId| {
            let key = |list: &[Plugin]| {
                let p = list.iter().find(|p| p.id == id.plugin && p.preview)?;
                let (base, prefs) = p.policy.channel_config(&id.channel)?;
                Some((p.generation?, p.settings_revision, prefs.apply(base)))
            };
            key(&plugins).is_some_and(|k| Some(k) == key(&state.plugins))
        };
        state.previews.retain(|id, _| current(id));
        self.cards.retain(|job| current(&job.channel));
        // 已发出的试发随输入失效直接撤销，绝不自动重试。
        self.trial.take_if(|job| !current(&job.channel));
        state.plugins = plugins;
    }
}
