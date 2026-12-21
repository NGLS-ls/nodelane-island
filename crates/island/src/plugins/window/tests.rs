use super::*;
use crate::config_writer::update_file;
use crate::plugins::{
    Request, Services,
    tests::{isolated_installation, start_runtime},
};
use island_core::{
    DockPosition, IslandScale, MinimalThreshold, MonitorPolicy, ReducedMotionPolicy,
    activity::{ActivityId, ChannelId, ChannelPolicy, InterruptionLevel, Residency},
    prefs::{
        ActionId, PluginHealth, PrefsActionEvent, PrefsNode, PreviewUnavailable, SettingValue,
        window::{ChannelEdit, SecretSlot},
    },
    stage::{MenuAction, WindowMode},
    view::Color,
};
use island_script::Credentials;
use std::{
    env, fs, process, thread,
    time::{Duration, Instant},
};

const PLUGIN: &str = r##"--[[
==IslandPlugin==
@id probe
@name 偏好探针
@api 1
@version 1
==/IslandPlugin==
==Settings==
count = { type = "number", label = "数量", min = 1, max = 10, default = 1 }
==/Settings==
==Channels==
empty = { kind = "activity" }
live = { kind = "activity" }
second = { kind = "activity" }
notice = { kind = "alert", level = "peek" }
unavailable = { kind = "alert" }
==/Channels==
]]
local ui, p = island.ui, island.prefs
island.notifications.watch({source="Island.Test.Mail", default_enabled=true}, function() end)
local function alert(label)
  local text = ui.text(label)
  return {view = {compact = {leading = text}, expanded = {center = text}}}
end
local count = 1
island.on("settings", function(s) count = s.count end)
island.preferences {
  mount = function(ctx)
    local draft = 0
    return {
      actions = {
        edit = function(n) draft = n; ctx.session:set({}) end,
        remove = function()
          ctx.config.commit {
            settings = {count=1},
            remove = {title="条目", slots={}},
          }
        end,
        fail = function() error("action failed") end,
      },
      view = function()
        return p.page { tabs = {{id="main", title="草稿" .. draft, children = {
          p.number {value=draft, on_change="edit"},
          p.action {label="保存", on_click=function() ctx.config.commit {settings={count=draft}} end},
          p.action {label="移除", on_click="remove"},
          p.action {label="出错", on_click="fail"},
        }}} }
      end,
    }
  end,
  preview = function(r)
    if r.channel == "empty" or r.channel == "unavailable" then return nil end
    if r.channel == "alert" then
      assert(r.kind == "alert" and r.level == "banner")
      return alert("隐含试发")
    end
    if r.kind == "alert" then
      if r.channel == "notice" and r.level == "peek" then
        return alert("轻扫")
      end
      assert(r.channel == "notice" and r.level == "prominent")
      return alert("试发")
    end
    assert(r.channel == "live" or r.channel == "second" or r.channel == "default")
    return {accent = count == 7 and "#abcdef" or "#123456", view = {minimal = ui.text("预览")}}
  end,
}
island.activity { id = "ready", channel = "live", priority = 26 }
island.activity { id = "another", channel = "second", priority = 26 }
"##;

#[track_caller]
fn until(window: &mut Window, check: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = window.snapshot();
        if check(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < end,
            "等待插件快照超时：{:?}，{:?}，{:?}",
            snapshot.error,
            snapshot.rejected,
            snapshot.plugins.first().map(|p| (&p.health, &p.log))
        );
        thread::yield_now();
    }
}

fn title(snapshot: &Snapshot) -> Option<&str> {
    Some(&snapshot.session.as_ref()?.page.as_ref()?.tabs[0].title)
}

fn accent(snapshot: &Snapshot) -> Option<Color> {
    snapshot
        .previews
        .values()
        .find_map(|r| r.as_ref().ok()?.accent)
}

fn finish_trial(window: &mut Window) {
    let end = Instant::now() + Duration::from_secs(5);
    while window.trial.is_some() {
        assert!(Instant::now() < end, "试发结果超时");
        window.snapshot();
        thread::yield_now();
    }
    assert!(window.snapshot().trial_error.is_none());
}

fn global_trial_across_reload(window: &mut Window, source: &std::path::Path) -> Result<()> {
    window.dispatch(Command::Select(None))?;
    let trial = Command::TestAlert(ChannelId::new("probe", "unavailable"));
    window.dispatch(trial.clone())?;
    let failed = until(window, |s| s.trial_error.is_some());
    let old = failed.plugins[0].generation;
    window.runtime.routes.notify_diagnostics();
    assert_eq!(window.snapshot().trial_error, failed.trial_error);

    // 全局页没有选中插件，补齐原本返回 nil 的渠道后也应能再次试发。
    // 发现期间读取句柄禁止原地写入，模拟编辑器用完整新文件原子替换源码和配置。
    update_file(source, |_| {
        Ok(Some(PLUGIN.replace(
            r#"if r.channel == "empty" or r.channel == "unavailable" then return nil end"#,
            r#"if r.channel == "empty" then return nil end
               if r.channel == "unavailable" then return alert("已支持") end"#,
        )))
    })?;
    let loaded = until(window, |s| {
        s.plugins[0].generation != old && s.plugins[0].preview
    });
    assert!(loaded.trial_error.is_none(), "{:?}", loaded.trial_error);
    window.dispatch(trial.clone())?;
    finish_trial(window);

    // 故意到下一代就绪后才消费旧请求；旧代的 NotRunning 不得再次置灰新行。
    window.dispatch(trial)?;
    window.dispatch(Command::Reload("probe".into()))?;
    let routes = &window.runtime.routes;
    let end = Instant::now() + Duration::from_secs(5);
    while !routes.generation("probe").is_some_and(|g| {
        Some(g.handle) != loaded.plugins[0].generation
            && routes
                .prefs_capabilities("probe")
                .is_some_and(|c| c.preview)
    }) {
        assert!(Instant::now() < end, "等待重载超时");
        thread::yield_now();
    }
    assert!(window.snapshot().trial_error.is_none());
    Ok(())
}

fn stale_secret_commands(
    window: &mut Window,
    plugin: &str,
    config: &std::path::Path,
) -> Result<()> {
    let spec = window.runtime.routes.plugin_spec(plugin).unwrap();
    let store = Credentials::for_plugin(&spec)?;
    assert!(!store.has("token")? && !store.has("other")?);
    let queued = |slot: &str| {
        [None, Some("private-draft".into())].map(|value| Command::Secret {
            plugin: plugin.into(),
            key: "token".into(),
            expected_slot: SecretSlot {
                origin: spec.origin.clone(),
                name: slot.into(),
            },
            value,
        })
    };
    let reject = |window: &mut Window, commands| -> Result<()> {
        for command in commands {
            assert_eq!(
                window.command(command).unwrap_err(),
                "凭据引用已变更，请重新确认后操作"
            );
        }
        assert!(!store.has("token")? && !store.has("other")?);
        Ok(())
    };
    // 空引用解析为键名；两条命令均已入队，外部改指新槽后不消费任何窗口快照。
    let from_header = queued("token");
    let mut stale = queued("token")[0].clone();
    if let Command::Secret { expected_slot, .. } = &mut stale {
        expected_slot.origin = "other".into();
    }
    assert!(window.command(stale).unwrap_err().contains("来源已变更"));
    update_file(config, |bytes| {
        let text = std::str::from_utf8(bytes)?;
        Ok(Some(format!(
            "{text}[plugins.{plugin}.settings]\ntoken = \"other\"\n"
        )))
    })?;
    reject(window, from_header)?;
    window.dispatch(Command::Select(Some(plugin.into())))?;
    until(window, |s| {
        s.plugins.iter().any(|p| {
            p.id.as_ref() == plugin && p.settings["token"] == SettingValue::String("other".into())
        })
    });
    // 反向复原仍在写入队列，磁盘和上次发现结果都指向旧槽。
    let from_file = queued("other");
    window
        .runtime
        .writers
        .config
        .set_setting(plugin, "token", &"".into(), None)?;
    reject(window, from_file)
}

fn exercise(controls: Arc<tray::Tray>, dir: PathBuf) -> Result<()> {
    let config = dir.join("config.toml");
    let state = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap()).join("Island/state");
    fs::create_dir_all(&state)?;
    fs::write(state.join("initializing.plugin"), "suspect\n")?;
    fs::write(dir.join("plugins/probe.lua"), PLUGIN)?;
    let credential_plugin = format!("z-island-window-test-{}", process::id());
    fs::write(
        dir.join("plugins/credentials.lua"),
        format!(
            "--[[\n==IslandPlugin==\n@id {credential_plugin}\n@name 凭据探针\n@api 1\n@version 1\n==/IslandPlugin==\n==Settings==\ntoken = {{type='secret_ref', label='凭据', default=''}}\n==/Settings==\n]]"
        ),
    )?;
    fs::write(
        dir.join("plugins/suspect.lua"),
        "--[[\n==IslandPlugin==\n@id suspect\n@name 隔离探针\n@api 1\n@version 1\n==/IslandPlugin==\n==Settings==\ncount = {type='number', label='数量', default=8}\n==/Settings==\n]]\nerror('初始化失败:' .. island.settings.count)",
    )?;
    fs::write(
        dir.join("plugins/bad.lua"),
        "--[[\n==IslandPlugin==\n@api invalid\n==/IslandPlugin==\n]]",
    )?;
    fs::write(
        &config,
        format!(
            "# user comment\n[plugins.probe.channels.live]\nextra = 9 # keep\n[plugins.{credential_plugin}]\nenabled = false\n"
        ),
    )?;
    let runtime = Ok(Arc::new(start_runtime(|_| true)?));
    let services = Services {
        window: installed(controls.clone(), &runtime),
        controls: controls.clone(),
        tray: Ok(None),
        runtime,
    };
    let mut window = Window::connect(controls, services.runtime.as_ref().unwrap().clone())?;
    let first = until(&mut window, |s| {
        s.plugins
            .iter()
            .any(|p| p.preview && p.reported_priority == Some(26))
            && s.plugins
                .iter()
                .any(|p| matches!(p.health, PluginHealth::SafeMode { .. }))
            && s.plugins.iter().any(|p| p.id.as_ref() == credential_plugin)
    });
    assert_eq!(first.plugins[0].health, PluginHealth::Running);
    assert_eq!(first.dev_root, Some(dir.join("plugins")));
    assert!(first.detail.is_none() && first.session.is_none());
    assert!(
        first
            .plugins
            .iter()
            .all(|p| p.settings.is_empty() && p.secrets.is_empty() && p.log.is_empty())
    );
    assert!(
        matches!(first.rejected.as_ref(), [PluginHealth::Unloaded{reason, ..}] if reason.contains("行"))
    );
    assert!(first.plugins[0].dynamic_preferences);
    assert_eq!(window.handles().len(), 1);
    // 普通诊断刷新沿用失败事件；相同文案的下一次异步写入失败必须单独通知。
    let routes = window.runtime.routes.clone();
    routes.report_writer_error(Some("写入失败".into()));
    let error = window.snapshot().error.unwrap();
    routes.notify_diagnostics();
    assert!(Arc::ptr_eq(&error, &window.snapshot().error.unwrap()));
    routes.report_writer_error(Some("写入失败".into()));
    assert!(!Arc::ptr_eq(&error, &window.snapshot().error.unwrap()));
    routes.report_writer_error(None);
    assert!(window.snapshot().error.is_none());
    assert!(window.dispatch(Command::Retry("probe".into())).is_err());
    // 在实时推送和落盘前立即重试；首次执行必须看到刚接受的离线修改。
    window.dispatch(Command::Setting {
        plugin: "suspect".into(),
        key: "count".into(),
        value: Some(SettingValue::Integer(9)),
    })?;
    window.dispatch(Command::Retry("suspect".into()))?;
    let retried = until(&mut window, |s| {
        s.plugins
            .iter()
            .any(|p| matches!(p.health, PluginHealth::Fatal { .. }) && !p.preview)
    });
    assert!(
        matches!(&retried.plugins[1].health, PluginHealth::Fatal { error }
        if error.contains("初始化失败:9"))
    );
    assert_eq!(retried.plugins[0].generation, first.plugins[0].generation);
    stale_secret_commands(&mut window, &credential_plugin, &config)?;
    services.dispatch(Request::Menu(MenuAction::HideIsland))?;
    assert!(window.snapshot().hidden);
    window.dispatch(Command::Resume)?;
    assert!(!window.snapshot().hidden);
    let select = Command::Select(Some("probe".into()));
    let live = ChannelId::new("probe", "live");
    let empty = ChannelId::new("probe", "empty");
    let notice = ChannelId::new("probe", "notice");
    // 在消费回包前滚出前四张，迟到的结果不能进入新视口，也不能占用等待句柄。
    let visible = [
        "default",
        "second",
        "alert",
        "unavailable",
        "live",
        "empty",
        "notice",
    ]
    .map(|name| ChannelId::new("probe", name));
    window.dispatch(Command::VisibleChannels(visible.into()))?;
    window.drain_previews();
    assert_eq!(window.handles().len(), 1 + 4);
    window.dispatch(Command::VisibleChannels(vec![
        live.clone(),
        empty.clone(),
        notice.clone(),
    ]))?;
    let peek = until(&mut window, |s| s.previews.len() == 3);
    assert!(
        peek.previews[&notice]
            .as_ref()
            .unwrap()
            .views
            .compact_leading
            .is_some()
    );
    assert_eq!(window.handles().len(), 1);
    window.dispatch(Command::VisibleChannels(vec![live.clone(), empty.clone()]))?;
    let cards = until(&mut window, |s| s.previews.len() == 2);
    assert!(cards.session.is_none());
    assert_eq!(
        cards.previews[&empty],
        Err(PreviewUnavailable::NotImplemented)
    );
    assert!(cards.previews[&live].is_ok());
    assert!(!cards.previews.contains_key(&notice));
    assert!(
        window
            .dispatch(Command::Return(vec![
                ActivityId::new("probe", "ready"),
                ActivityId::new(&credential_plugin, "hidden")
            ]))
            .is_err()
    );
    window.dispatch(Command::VisibleChannels(vec![live.clone()]))?;
    window.dispatch(Command::Inspect("probe".into()))?;
    let diagnostics = until(&mut window, |s| s.detail.as_deref() == Some("probe"));
    assert!(diagnostics.session.is_none() && window.session.is_none());
    window.dispatch(select.clone())?;
    let first = until(&mut window, |s| {
        title(s) == Some("草稿0") && accent(s) == Some(Color::rgb(0x123456))
    });
    assert_eq!(first.previews.len(), 1);
    assert!(Arc::ptr_eq(&first.plugins, &window.state.plugins));
    assert_eq!(window.handles().len(), 2);
    let mail = "Island.Test.Mail";
    let generation = first.plugins[0].generation.unwrap();
    let toggle = |id, source: &str, on| Command::NotificationSource(id, source.into(), on);
    assert!(first.plugins[0].notification_sources[mail]);
    for (id, source) in [(generation, "Other"), (0, mail)] {
        assert!(window.dispatch(toggle(id, source, true)).is_err());
    }
    for enabled in [false, true, false] {
        window.dispatch(toggle(generation, mail, enabled))?;
        assert_eq!(fs::read_to_string(&config)?.contains(mail), enabled);
        until(&mut window, |s| {
            s.plugins[0].notification_sources.get(mail) == Some(&enabled)
        });
    }
    let action = |session, id: &str, payload| Command::Action {
        session,
        event: PrefsActionEvent {
            id: ActionId::Named(id.into()),
            payload,
        },
    };
    let session = first.session.unwrap();
    let old = session.id;
    let page = session.page.unwrap();
    let PrefsNode::Action(save) = &page.tabs[0].children[1] else {
        panic!("缺少内联保存动作");
    };
    window.dispatch(action(old, "edit", Some(SettingValue::Integer(4))))?;
    until(&mut window, |s| title(s) == Some("草稿4"));
    // 失焦先重绘，再送达同一会话上一页的保存；不得执行新页回调或丢掉草稿。
    let save = Command::Action {
        session: old,
        event: PrefsActionEvent {
            id: save.on_click.clone(),
            payload: None,
        },
    };
    window.dispatch(save.clone())?;
    let stale = until(&mut window, |s| {
        s.session.as_ref().is_some_and(|p| p.error.is_some())
    });
    assert_eq!(title(&stale), Some("草稿4"));
    let error = stale.session.unwrap().error.unwrap();
    assert_eq!(&*error, "偏好页操作未完成，请重新确认后重试");
    window.dispatch(save.clone())?;
    let repeated = until(&mut window, |s| {
        s.session
            .as_ref()
            .and_then(|s| s.error.as_ref())
            .is_some_and(|e| !Arc::ptr_eq(&error, e))
    });
    assert_eq!(repeated.session.unwrap().error.unwrap(), error);
    assert_eq!(stale.plugins[0].health, PluginHealth::Running);
    assert!(
        window
            .runtime
            .writers
            .config
            .settings_overrides("probe")?
            .is_empty()
    );
    window.dispatch(Command::Select(None))?;
    assert_eq!(window.handles().len(), 1);
    window.dispatch(select.clone())?;
    let before_rejection = until(&mut window, |s| title(s) == Some("草稿0"))
        .session
        .unwrap()
        .id;
    assert_ne!(old, before_rejection);
    assert!(window.dispatch(save).is_err());
    // 输入被 VM 拒绝后，即便旧保存仍在偏好服务中排队也不能越过错误。
    window.dispatch(action(
        before_rejection,
        "removed",
        Some(SettingValue::Integer(1)),
    ))?;
    let rejected = until(&mut window, |s| {
        s.session
            .as_ref()
            .is_some_and(|p| p.id != before_rejection && p.error.is_some())
    });
    assert_eq!(title(&rejected), Some("草稿0"));
    assert!(
        window
            .dispatch(action(before_rejection, "remove", None))
            .is_err()
    );
    let current = rejected.session.unwrap().id;
    window.dispatch(action(current, "fail", None))?;
    let failed = until(&mut window, |s| {
        s.session.as_ref().is_some_and(|p| p.error.is_some())
            && matches!(s.plugins[0].health, PluginHealth::Warning { .. })
    });
    assert_eq!(title(&failed), Some("草稿0"));
    assert!(failed.plugins[0].preview);
    assert_eq!(
        failed.session.unwrap().error.as_deref(),
        Some("偏好页操作未完成，请重新确认后重试")
    );
    let setting = |n| Command::Setting {
        plugin: "probe".into(),
        key: "count".into(),
        value: Some(SettingValue::Integer(n)),
    };
    assert!(window.dispatch(setting(22)).is_err());
    window.dispatch(setting(7))?;
    assert_eq!(
        window.snapshot().plugins[0].settings["count"],
        SettingValue::Integer(7)
    );
    until(&mut window, |s| accent(s) == Some(Color::rgb(0xabcdef)));
    let secret = "debug-must-never-show-this";
    let error = window
        .command(Command::Secret {
            plugin: "probe".into(),
            key: "count".into(),
            expected_slot: SecretSlot {
                origin: failed.plugins[0].origin.clone(),
                name: "count".into(),
            },
            value: Some(secret.into()),
        })
        .unwrap_err();
    assert!(!error.contains(secret));
    window.dispatch(Command::VisibleChannels(vec![live.clone(), notice.clone()]))?;
    until(&mut window, |s| {
        s.previews.get(&notice).is_some_and(Result::is_ok)
    });
    services.dispatch(Request::Menu(MenuAction::SetResidency(
        live.clone(),
        Residency::OnDemand,
    )))?;
    window.dispatch(Command::Channel(
        ChannelId::new("probe", "second"),
        ChannelEdit::Resident(Residency::OnDemand),
    ))?;
    services.dispatch(Request::Menu(MenuAction::AutoHideDock(true)))?;
    window.dispatch(Command::Channel(
        notice.clone(),
        ChannelEdit::Level(InterruptionLevel::Prominent),
    ))?;
    window.dispatch(Command::Priorities(vec![("probe".into(), Some(42))]))?;
    window.dispatch(Command::Monitor(MonitorPolicy::Foreground))?;
    window.dispatch(Command::DockPosition(DockPosition::BottomRight))?;
    window.dispatch(Command::Scale(IslandScale::fixed(125).unwrap()))?;
    window.dispatch(Command::MinimalThreshold(
        MinimalThreshold::fixed(35).unwrap(),
    ))?;
    window.dispatch(Command::AvoidCloseButtons(false))?;
    window.dispatch(Command::ExpandOnHover(true))?;
    window.dispatch(Command::Motion(ReducedMotionPolicy::Reduced))?;
    window.dispatch(Command::WindowHide(WindowMode::Fullscreen, false))?;
    window.dispatch(Command::WindowHide(WindowMode::Maximized, true))?;
    window.dispatch(Command::ScreenshotHide(true))?;
    let app = |mode, name: &str, enabled| Command::AllowApp(mode, name.into(), enabled);
    assert!(
        window
            .dispatch(app(WindowMode::Fullscreen, "*.exe", true))
            .is_err()
    );
    let too_long = format!("{}.exe", "İ".repeat(126));
    assert!(
        window
            .dispatch(app(WindowMode::Maximized, &too_long, true))
            .is_err()
    );
    window.dispatch(app(WindowMode::Maximized, "Editor.exe", true))?;
    window.dispatch(app(WindowMode::Maximized, "Browser.EXE", true))?;
    window.dispatch(app(WindowMode::Maximized, "browser.exe", true))?;
    window.dispatch(app(WindowMode::Fullscreen, "editor.exe", true))?;
    window.dispatch(app(WindowMode::Maximized, "EDITOR.EXE", false))?;
    until(&mut window, |s| {
        let p = &s.plugins[0].policy;
        p.priority == Some(42)
            && p.overrides.get("live").and_then(|o| o.resident) == Some(Residency::OnDemand)
            && p.overrides.get("second").and_then(|o| o.resident) == Some(Residency::OnDemand)
            && p.overrides.get("notice").and_then(|o| o.level) == Some(InterruptionLevel::Prominent)
            && !s.environment.monitors.is_empty()
            && s.environment.monitors[0].primary
            && s.environment.monitor_policy == MonitorPolicy::Foreground
            && s.environment.dock_position == DockPosition::BottomRight
            && s.environment.scale.percent() == Some(125)
            && s.environment.minimal_threshold.percent() == Some(35)
            && !s.environment.avoid_close_buttons
            && s.environment.expand_on_hover
            && s.environment.reduced_motion == ReducedMotionPolicy::Reduced
            && s.environment.auto_hide_dock
            && !s.environment.hide_policy.fullscreen
            && s.environment.hide_policy.maximized
            && s.environment.hide_policy.screenshot
            && *s.environment.hide_policy.maximized_allowlist == ["browser.exe"]
            && *s.environment.hide_policy.fullscreen_allowlist == ["editor.exe"]
    });
    // 紧凑菜单和偏好窗口连续设置两个按需渠道：从磁盘重新发现也必须同时生效。
    window.runtime.writers.config.flush()?;
    let saved = island_script::discover(&dir)?;
    assert_eq!(saved.scale.percent(), Some(125));
    assert_eq!(saved.minimal_threshold.percent(), Some(35));
    assert_eq!(saved.dock_position, DockPosition::BottomRight);
    assert!(!saved.avoid_close_buttons);
    assert!(saved.expand_on_hover);
    assert!(saved.auto_hide_dock);
    assert!(saved.hide_policy.screenshot);
    assert_eq!(&*saved.hide_policy.maximized_allowlist, &["browser.exe"]);
    assert_eq!(&*saved.hide_policy.fullscreen_allowlist, &["editor.exe"]);
    let dragged = DockPosition::Custom {
        edge: island_core::DockEdge::Right,
        offset: 3500,
    };
    for (position, saved) in [
        (dragged, "right:3500"),
        (DockPosition::TaskbarLeft, "taskbar_left"),
        (DockPosition::TaskbarRight, "taskbar_right"),
    ] {
        services.dispatch(Request::Menu(MenuAction::DockPosition(position)))?;
        until(&mut window, |s| s.environment.dock_position == position);
        window.runtime.writers.config.flush()?;
        let file = fs::read_to_string(&config)?.parse::<toml::Table>()?;
        assert_eq!(file["dock_position"].as_str(), Some(saved));
    }
    let pinned_monitor = MonitorPolicy::Monitor(0x00ab_cdef);
    window.dispatch(Command::Monitor(pinned_monitor))?;
    until(&mut window, |s| {
        s.environment.monitor_policy == pinned_monitor
    });
    window.runtime.writers.config.flush()?;
    let file = fs::read_to_string(&config)?.parse::<toml::Table>()?;
    assert_eq!(file["monitor_policy"].as_str(), Some("monitor:00abcdef"));
    assert_eq!(
        island_script::discover(&dir)?.monitor_policy,
        pinned_monitor
    );
    window.dispatch(Command::Monitor(MonitorPolicy::Cursor))?;
    until(&mut window, |s| {
        s.environment.monitor_policy == MonitorPolicy::Cursor
    });
    window.runtime.writers.config.flush()?;
    let file = fs::read_to_string(&config)?.parse::<toml::Table>()?;
    assert!(!file.contains_key("monitor_policy"));

    window.dispatch(Command::DockPosition(DockPosition::TopCenter))?;
    window.dispatch(Command::Scale(IslandScale::default()))?;
    window.dispatch(Command::MinimalThreshold(MinimalThreshold::default()))?;
    window.dispatch(Command::AvoidCloseButtons(true))?;
    window.dispatch(Command::ExpandOnHover(false))?;
    window.dispatch(Command::AutoHideDock(false))?;
    until(&mut window, |s| {
        s.environment.scale.percent().is_none()
            && s.environment.minimal_threshold.percent().is_none()
            && s.environment.dock_position == DockPosition::TopCenter
            && s.environment.avoid_close_buttons
            && !s.environment.expand_on_hover
            && !s.environment.auto_hide_dock
    });
    window.runtime.writers.config.flush()?;
    let reset = island_script::discover(&dir)?;
    assert_eq!(reset.scale, IslandScale::default());
    assert_eq!(reset.minimal_threshold, MinimalThreshold::default());
    assert_eq!(reset.dock_position, DockPosition::default());
    assert!(reset.avoid_close_buttons);
    assert!(!reset.expand_on_hover);
    assert!(!reset.auto_hide_dock);
    let probe = saved.plugins.iter().find(|p| p.id == "probe").unwrap();
    for name in ["live", "second"] {
        assert_eq!(
            probe.policy.overrides[name].resident,
            Some(Residency::OnDemand)
        );
    }
    let cards = until(&mut window, |s| {
        s.previews.get(&notice).is_some_and(Result::is_ok)
    });
    assert!(
        cards.previews[&notice]
            .as_ref()
            .unwrap()
            .views
            .expanded
            .center
            .is_some()
    );
    assert!(cards.trial_error.is_none() && window.trial.is_none());
    window.dispatch(Command::TestAlert(notice.clone()))?;
    assert!(window.trial.is_some());
    window.dispatch(Command::Channel(notice.clone(), ChannelEdit::Enabled(true)))?;
    assert!(window.trial.is_none());
    window.dispatch(Command::TestAlert(notice.clone()))?;
    finish_trial(&mut window);
    assert_eq!(accent(&window.snapshot()), Some(Color::rgb(0xabcdef)));
    let unavailable = ChannelId::new("probe", "unavailable");
    window.dispatch(Command::TestAlert(unavailable.clone()))?;
    let failed_trial = until(&mut window, |s| s.trial_error.is_some());
    assert_eq!(accent(&failed_trial), Some(Color::rgb(0xabcdef)));
    assert_eq!(
        failed_trial.trial_error,
        Some((unavailable, PreviewUnavailable::NotImplemented))
    );
    // 不消费旧试发直到同代 Settings 已生效；撤销后不得重新发起桌面请求。
    window.dispatch(Command::TestAlert(notice.clone()))?;
    let generation = window.runtime.routes.generation("probe").unwrap();
    let revision = generation.settings_revision();
    window.dispatch(setting(5))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while generation.settings_revision() == revision {
        assert!(Instant::now() < deadline, "等待插件应用 Settings 超时");
        thread::yield_now();
    }
    window.update(window.runtime.routes.diagnostics());
    assert!(window.trial.is_none());
    let refreshed = until(&mut window, |s| accent(s) == Some(Color::rgb(0x123456)));
    assert!(refreshed.previews.contains_key(&live));
    assert!(refreshed.trial_error.is_none());
    window.dispatch(setting(7))?;
    until(&mut window, |s| accent(s) == Some(Color::rgb(0xabcdef)));
    let old_policy = window.runtime.routes.plugin_spec("probe").unwrap();
    let requested = ChannelPolicy::Alert {
        enabled: true,
        level: InterruptionLevel::Prominent,
    };
    assert!(old_policy.allows_trial(
        "notice",
        requested,
        &window.runtime.writers.config.overrides()?
    ));
    services.dispatch(Request::Menu(MenuAction::DisableAlerts(notice.clone())))?;
    // 即使 Supervisor 尚未换掉旧路由，显式试发也必须服从刚受理的关闭。
    let disabled = window.runtime.writers.config.overrides()?;
    assert!(!old_policy.allows_trial("notice", requested, &disabled));
    until(&mut window, |s| {
        s.plugins[0].policy.overrides["notice"].enabled == Some(false)
    });
    let new_policy = window.runtime.routes.plugin_spec("probe").unwrap();
    assert!(!new_policy.allows_trial("notice", requested, &disabled));
    window.dispatch(Command::TestAlert(notice.clone()))?;
    assert!(
        matches!(window.snapshot().trial_error, Some((id, PreviewUnavailable::Failed(_))) if id == notice)
    );
    assert_eq!(accent(&window.snapshot()), Some(Color::rgb(0xabcdef)));
    // 真实事务只查询当前临时目录独有的空槽，无需写入任何凭据；撤销应独立于页面会话。
    window.dispatch(action(current, "remove", None))?;
    let removed = until(&mut window, |s| s.undo.is_some());
    let (id, label) = removed.undo.unwrap();
    assert_eq!(label, "条目");
    assert_eq!(
        removed.plugins[0].settings["count"],
        SettingValue::Integer(1)
    );
    window.dispatch(Command::Select(None))?;
    assert!(window.dispatch(Command::Undo(id + 1)).is_err());
    window.dispatch(Command::Undo(id))?;
    let restored = window.snapshot();
    assert!(restored.undo.is_none());
    assert!(restored.detail.is_none() && restored.plugins[0].settings.is_empty());
    window.dispatch(select.clone())?;
    assert_eq!(
        window.snapshot().plugins[0].settings["count"],
        SettingValue::Integer(7)
    );
    let before = until(&mut window, |s| title(s).is_some())
        .session
        .unwrap()
        .id;
    window.dispatch(Command::Reload("probe".into()))?;
    until(&mut window, |s| {
        s.session
            .as_ref()
            .is_some_and(|s| s.id != before && s.page.is_some())
    });
    assert!(window.dispatch(action(before, "remove", None)).is_err());
    global_trial_across_reload(&mut window, &dir.join("plugins/probe.lua"))?;
    window.dispatch(select)?;
    let implicit = ChannelId::new("probe", "default");
    window.dispatch(Command::VisibleChannels(vec![implicit.clone()]))?;
    let preview = until(&mut window, |s| s.previews.contains_key(&implicit));
    assert!(accent(&preview).is_some());
    window.dispatch(Command::TestAlert(ChannelId::new("probe", "alert")))?;
    finish_trial(&mut window);
    window.dispatch(Command::Channel(live, ChannelEdit::Reset))?;
    window.dispatch(Command::Enable("probe".into(), false))?;
    let offline = until(&mut window, |s| {
        matches!(s.plugins[0].health, PluginHealth::Disabled) && s.session.is_none()
    });
    assert!(offline.previews.is_empty());
    assert!(!offline.plugins[0].dynamic_preferences);
    assert!(
        window
            .dispatch(Command::Priorities(vec![("probe".into(), None)]))
            .is_err()
    );
    window.dispatch(setting(3))?;
    assert_eq!(
        window.snapshot().plugins[0].settings["count"],
        SettingValue::Integer(3)
    );
    window.runtime.writers.config.flush()?;
    let text = fs::read_to_string(&config)?;
    // 新增的根字段必须排在表之前，原表的前置注释和行尾注释仍附着在原位置。
    assert!(
        text.contains("# user comment\n[plugins.probe.channels.live]\nextra = 9 # keep"),
        "{text}"
    );
    assert!(!text.contains(secret));
    let file = text.parse::<toml::Table>()?;
    let plugin = &file["plugins"]["probe"];
    assert_eq!(plugin["settings"]["count"].as_integer(), Some(3));
    assert_eq!(
        plugin["channels"]["notice"]["enabled"].as_bool(),
        Some(false)
    );
    assert!(plugin["channels"]["live"].get("resident").is_none());
    assert_eq!(
        plugin["channels"]["second"]["resident"].as_str(),
        Some("on_demand")
    );
    update_file(&config, |_| Ok(Some("# broken\nbad = ]\n".into())))?;
    let locked = until(&mut window, |s| {
        s.config_error
            .as_ref()
            .is_some_and(|e| e.contains("第 2 行"))
    });
    assert_eq!(
        locked.plugins[0].settings["count"],
        SettingValue::Integer(3)
    );
    assert!(window.dispatch(setting(6)).is_err());
    assert!(
        services
            .dispatch(Request::Menu(MenuAction::AutoHideDock(true)))
            .is_err()
    );
    assert_eq!(fs::read_to_string(config)?, "# broken\nbad = ]\n");
    drop(window);
    assert!(services.shutdown()?.is_none());
    Ok(())
}

#[test]
fn write_protection_keeps_delivered_settings_when_reopening_detail() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    isolated_window(|controls, dir| {
        let config = dir.join("config.toml");
        fs::write(&config, "")?;
        // 允许模拟外部编辑，但阻止写入器在制造语法错误之前用原子替换完成落盘。
        let pin = fs::File::options().read(true).share_mode(3).open(&config)?;
        fs::write(dir.join("plugins/probe.lua"), PLUGIN)?;
        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;
        let detail = Command::Select(Some("probe".into()));
        window.dispatch(detail.clone())?;
        until(&mut window, |s| title(s).is_some());
        window.dispatch(Command::Setting {
            plugin: "probe".into(),
            key: "count".into(),
            value: Some(SettingValue::Integer(7)),
        })?;
        until(&mut window, |s| s.plugins[0].settings_revision > 0);
        window.dispatch(Command::Select(None))?;
        assert!(window.snapshot().plugins[0].settings.is_empty());
        // 固定监听器尚未报告错误的快照，先让详情自己撞到坏文件。
        let before = runtime.routes.diagnostics();
        assert!(before.config_error.is_none());
        fs::write(&config, "[unfinished")?;
        window.dispatch(detail.clone())?;
        window.update(before);
        assert!(window.state.config_error.is_some());
        assert_eq!(
            window.state.plugins[0].settings["count"],
            SettingValue::Integer(7)
        );
        until(&mut window, |_| runtime.routes.has_config_error());
        assert_eq!(
            window.snapshot().plugins[0].settings["count"],
            SettingValue::Integer(7)
        );
        window.dispatch(Command::Select(None))?;
        assert!(window.snapshot().plugins[0].settings.is_empty());
        window.dispatch(detail)?;
        assert_eq!(
            window.snapshot().plugins[0].settings["count"],
            SettingValue::Integer(7)
        );
        drop(pin);
        fs::write(config, "")?;
        until(&mut window, |s| s.config_error.is_none());
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

#[test]
fn unavailable_disk_log_keeps_preferences_and_in_memory_diagnostics() -> Result<()> {
    isolated_window(|controls, dir| {
        let local = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap());
        fs::create_dir_all(local.join("Island/logs/island.log"))?;
        fs::write(
            dir.join("plugins/probe.lua"),
            PLUGIN.replace(
                "local count = 1",
                "local count = 1; island.log.warn('memory-only')",
            ),
        )?;
        let runtime = Arc::new(start_runtime(|_| true)?);
        let routes = runtime.routes.clone();
        let log = crate::logging::Log::start(move || routes.notify_diagnostics()).unwrap();
        let mut window = Window::connect(controls, runtime.clone())?;
        window.dispatch(Command::Select(Some("probe".into())))?;
        until(&mut window, |s| {
            s.environment.log_failed
                && s.plugins
                    .first()
                    .is_some_and(|p| p.log.contains("memory-only"))
                && title(s).is_some()
        });
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(log.finish()?)
    })
}

#[test]
fn shortcut_catalog_keeps_removed_bindings_and_rejects_stale_confirmation() -> Result<()> {
    use island_core::{HotkeyConfig, hotkey::PREFERENCES};
    isolated_window(|controls, dir| {
        let source = dir.join("plugins/probe.lua");
        fs::write(&source, PLUGIN)?;
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "[shortcuts]\n'probe.activity@old/ready'='Ctrl+Alt+P'\n",
        )?;
        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;
        let ready = until(&mut window, |s| s.environment.shortcuts.len() == 5);
        let rows = &ready.environment.shortcuts;
        assert_eq!(rows[0].key.as_ref(), PREFERENCES);
        assert_eq!(rows[1].key.as_ref(), "host.pause");
        assert!(rows[..2].iter().all(|row| row.binding.is_none()));
        let live = rows
            .iter()
            .find(|r| r.plugin.as_deref() == Some("probe") && r.key.ends_with("/ready"))
            .unwrap();
        assert!(live.label.contains("ready") && runtime.routes.has_command(&live.key));
        assert!(
            rows.iter()
                .any(|r| r.label.contains("another") && r.key != live.key)
        );
        let old = rows.iter().find(|r| r.removed).unwrap();
        assert_eq!(old.label.as_ref(), "probe · ready");
        assert!(live.binding.is_none() && old.active.is_none() && old.error.is_some());
        let claim = Command::Hotkey {
            target: (PREFERENCES.into(), None),
            next: old.binding,
            replace: Some(old.selection()),
        };
        // 确认期间即便只修改原命令的启停状态，也不能沿用旧确认删除绑定。
        for changed in [
            "[shortcuts]\n'probe.activity@old/ready'={binding='Ctrl+Alt+P',enabled=false}\n",
            "[shortcuts]\n'probe.activity@old/ready'='Ctrl+Alt+Q'\n'host.pause'='Ctrl+Alt+P'\n",
        ] {
            update_file(&path, |_| Ok(Some(changed.into())))?;
            assert!(
                window
                    .dispatch(claim.clone())
                    .unwrap_err()
                    .to_string()
                    .contains("归属")
            );
            assert_eq!(fs::read_to_string(&path)?, changed);
        }
        let clear = |previous| Command::Hotkey {
            target: (old.key.clone(), previous),
            next: None,
            replace: None,
        };
        assert!(window.dispatch(clear(old.binding)).is_err());
        window.dispatch(clear(Some(HotkeyConfig {
            binding: "Ctrl+Alt+Q".parse()?,
            enabled: true,
        })))?;
        let cleaned = until(&mut window, |s| s.environment.shortcuts.len() == 4);
        assert!(
            cleaned
                .environment
                .shortcuts
                .iter()
                .any(|r| r.key.as_ref() == "host.pause" && r.binding == old.binding)
        );
        // 目标暂时消失时留在原插件下，可以清除；同来源恢复后无需重新绑定。
        window.dispatch(Command::Hotkey {
            target: live.selection(),
            next: Some(HotkeyConfig {
                binding: "Ctrl+Alt+R".parse()?,
                enabled: false,
            }),
            replace: None,
        })?;
        let bound = |s: &Snapshot, missing| {
            s.environment.shortcuts.iter().any(|r| {
                r.key == live.key
                    && r.plugin == live.plugin
                    && r.binding.is_some()
                    && r.removed == missing
            })
        };
        until(&mut window, |s| bound(s, false));
        fs::write(&source, PLUGIN.replace("\"ready\"", "\"replacement\""))?;
        until(&mut window, |s| {
            bound(s, true)
                && s.environment
                    .shortcuts
                    .iter()
                    .any(|r| r.key.ends_with("/replacement") && r.binding.is_none())
        });
        assert!(!runtime.routes.has_command(&live.key));
        fs::write(&source, PLUGIN)?;
        until(&mut window, |s| bound(s, false));
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

#[test]
fn installed_window_tracks_sessions_previews_and_shared_writes() -> Result<()> {
    isolated_window(exercise)
}

#[test]
fn implicit_activity_accepts_the_same_priority_as_a_declared_channel() -> Result<()> {
    isolated_window(|controls, dir| {
        fs::write(
            dir.join("plugins/probe.lua"),
            r#"--[[
==IslandPlugin==
@id probe
@name 隐含渠道
@api 1
@version 1
==/IslandPlugin==
==Channels==
notice = { kind = "alert" }
==/Channels==
]]
island.activity { id = "implicit" }
"#,
        )?;
        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;
        let shown = until(&mut window, |s| {
            s.plugins.first().is_some_and(|p| !p.activities.is_empty())
        });
        assert!(shown.plugins[0].channels(None).any(|c| c.name == "default"));
        window.dispatch(Command::Priorities(vec![("probe".into(), Some(73))]))?;
        until(&mut window, |s| s.plugins[0].policy.priority == Some(73));
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

#[test]
fn imported_package_hot_reloads_after_install_and_unloads_on_uninstall() -> Result<()> {
    use island_core::prefs::store::{Action, Status};
    isolated_window(|controls, dir| {
        // 已卸载插件可能留下停用覆盖；再次主动安装要启用，但仍保留用户的排序。
        fs::write(
            dir.join("config.toml"),
            "plugin_sources=[]\n[plugins.probe]\nenabled=false\npriority=42\n[notification_sources]\nwrong='App'\n",
        )?;
        let input = dir.join("probe.lua");
        let path = dir.join("probe.island");
        let pack = |version: &str, script: &str, seed: u8| -> Result<()> {
            fs::write(
                &input,
                format!(
                    "--[[\n==IslandPlugin==\n@id probe\n@name 计时\n@version {version}\n@api 1\n==/IslandPlugin==\n]]\n{script}"
                ),
            )?;
            fs::write(
                &path,
                island_script::package::pack(&input, &[seed; 32], |_| unreachable!())?,
            )?;
            Ok(())
        };
        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;
        pack("1.0.0", "", 1)?;
        window.dispatch(Command::Store(Action::Import(path.clone())))?;
        let first = until(&mut window, |s| s.store.detail.is_some());
        assert!(first.plugins.is_empty());
        let item = first.store.detail.as_ref().unwrap();
        assert_eq!(item.status, Status::Install);
        assert_eq!(item.source, "probe.island");
        window.dispatch(Command::Store(Action::Install(item.ticket.clone())))?;
        let installed = until(&mut window, |s| {
            s.plugins.first().is_some_and(|p| p.health.running())
                && s.store
                    .detail
                    .as_ref()
                    .is_some_and(|d| d.status == Status::Installed)
        });
        let origin = installed.plugins[0].origin.clone();
        for (v, body) in [("1.1.0", "error('初始化失败')"), ("1.2.0", "")] {
            pack(v, body, 2)?;
            window.dispatch(Command::Store(Action::Import(path.clone())))?;
            let preview = until(&mut window, |s| {
                s.store.detail.as_ref().is_some_and(|d| d.version == v)
            });
            let next = preview.store.detail.as_ref().unwrap();
            assert_eq!(next.status, Status::Update);
            window.dispatch(Command::Store(Action::Install(next.ticket.clone())))?;
            if !body.is_empty() {
                let failed = until(&mut window, |s| {
                    s.store.detail.as_ref().is_some_and(|d| d.status == Status::Installed && d.installed.as_deref() == Some(v))
                        && s.plugins.first().is_some_and(|p| matches!(&p.health, PluginHealth::Fatal { error } if error.contains("初始化失败")))
                });
                assert_eq!(failed.plugins[0].version, v);
                assert_ne!(failed.plugins[0].origin, origin);
                assert!(failed.store.detail.as_ref().unwrap().error.is_none());
            }
        }
        let updated = until(&mut window, |s| {
            s.plugins
                .first()
                .is_some_and(|p| p.version == "1.2.0" && p.health.running())
        });
        assert_ne!(updated.plugins[0].origin, origin);
        window.dispatch(Command::Enable("probe".into(), false))?;
        until(&mut window, |s| {
            s.plugins.first().is_some_and(|p| !p.health.running())
        });
        pack("1.3.0", "error('停用时不得运行')", 2)?;
        window.dispatch(Command::Store(Action::Import(path.clone())))?;
        let saved = until(&mut window, |s| {
            s.store
                .detail
                .as_ref()
                .is_some_and(|d| d.version == "1.3.0")
        });
        window.dispatch(Command::Store(Action::Install(
            saved.store.detail.as_ref().unwrap().ticket.clone(),
        )))?;
        let stopped = until(&mut window, |s| {
            s.plugins
                .first()
                .is_some_and(|p| p.version == "1.3.0" && p.health == PluginHealth::Disabled)
        });
        assert_eq!(stopped.store.detail.as_ref().unwrap().error, None);
        window.dispatch(Command::Store(Action::Uninstall("probe".into())))?;
        let removed = until(&mut window, |s| {
            !s.scanning && s.store.managed.is_empty() && s.plugins.is_empty()
        });
        // 单条通知配置写错不代表插件加载失败，不能挡住卸载或清理失效位置。
        assert!(removed.environment.notification_error.is_some());
        assert!(removed.rejected.is_empty() && removed.config_error.is_none());
        window.dispatch(Command::Prune(Vec::new()))?;
        assert!(input.exists() && path.exists());
        let config = runtime.writers.config.overrides()?;
        assert_eq!(
            config["plugins"]["probe"]["priority"].as_integer(),
            Some(42)
        );
        assert_eq!(config["plugins"]["probe"]["enabled"].as_bool(), Some(false));
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

#[test]
fn source_commands_preserve_manual_edits_and_an_explicit_empty_list() -> Result<()> {
    use island_core::prefs::store::Action;
    isolated_window(|controls, dir| {
        let config = dir.join("config.toml");
        fs::write(
            &config,
            "plugin_sources = [{ name='开发源', url='http://127.0.0.1:1', enabled=false }]",
        )?;
        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;
        let snapshot = until(&mut window, |s| {
            !s.store.sources.is_empty() && !s.store.busy
        });
        let url = snapshot.store.sources[0].url.clone();
        assert_eq!(url, "http://127.0.0.1:1/v3/index.json");
        update_file(&config, |_| {
            Ok(Some("# 手写字段\nauto_hide_dock = true\nplugin_sources = [{name='重命名', url='http://127.0.0.1:1', enabled=false}]".into()))
        })?;
        window.dispatch(Command::Store(Action::RemoveSource(url)))?;
        until(&mut window, |s| s.store.sources.is_empty() && !s.store.busy);
        let saved = fs::read_to_string(&config)?;
        assert!(saved.starts_with("# 手写字段\nauto_hide_dock = true"));
        assert!(
            saved.parse::<toml::Table>()?["plugin_sources"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

#[test]
fn local_plugin_commands_validate_persist_and_preserve_sources() -> Result<()> {
    isolated_window(|controls, dir| {
        let locals = dir.parent().unwrap().join("locals");
        fs::create_dir_all(&locals)?;
        let file = locals.join("extra.lua");
        let script = "--[[\n==IslandPlugin==\n@id local-extra\n@name 本地扩展\n@version 0.1.0\n@api 1\n==/IslandPlugin==\n]]\nisland.activity { priority = 18 }\n";
        fs::write(&file, script)?;
        let empty_dir = locals.join("missing-init");
        fs::create_dir_all(&empty_dir)?;
        let bad = locals.join("broken.lua");
        fs::write(&bad, "--[[ not a header ]]")?;
        let plugin_dir = locals.join("dir-ext");
        fs::create_dir_all(&plugin_dir)?;
        fs::write(
            plugin_dir.join("init.lua"),
            "--[[\n==IslandPlugin==\n@id local-dir-ext\n@name 目录扩展\n@version 0.1.0\n@api 1\n==/IslandPlugin==\n]]\nisland.activity { priority = 19 }\n",
        )?;

        let runtime = Arc::new(start_runtime(|_| true)?);
        let mut window = Window::connect(controls, runtime.clone())?;

        assert!(
            window
                .command(Command::AddLocalPlugin(empty_dir))
                .unwrap_err()
                .contains("init.lua")
        );
        assert!(window.command(Command::AddLocalPlugin(bad)).is_err());

        window.dispatch(Command::AddLocalPlugin(file.clone()))?;
        let snap = until(&mut window, |s| {
            s.plugins.iter().any(|p| p.id.as_ref() == "local-extra")
        });
        assert_eq!(snap.local_plugins.len(), 1);
        assert!(matches!(
            &snap.plugins.iter().find(|p| p.id.as_ref() == "local-extra").unwrap().source_kind,
            PluginSource::Local(entry) if entry == &file
        ));
        assert!(
            window
                .command(Command::AddLocalPlugin(file.clone()))
                .unwrap_err()
                .contains("已添加")
        );

        window.dispatch(Command::AddLocalPlugin(plugin_dir.clone()))?;
        until(&mut window, |s| {
            s.plugins.iter().any(|p| p.id.as_ref() == "local-dir-ext")
        });

        let saved = runtime.writers.config.overrides()?;
        assert_eq!(saved["local_plugins"].as_array().unwrap().len(), 2);

        window.dispatch(Command::RemoveLocalPlugin(file.clone()))?;
        let snap = until(&mut window, |s| {
            !s.plugins.iter().any(|p| p.id.as_ref() == "local-extra") && s.local_plugins.len() == 1
        });
        assert_eq!(snap.local_plugins.len(), 1);
        assert!(file.is_file());

        window.dispatch(Command::RemoveLocalPlugin(plugin_dir.clone()))?;
        until(&mut window, |s| s.local_plugins.is_empty());
        assert!(plugin_dir.join("init.lua").is_file());

        // 未登记的 .lua 文件禁止经 Open::Source 打开
        assert!(
            window
                .command(Command::Open(Open::Source(file)))
                .unwrap_err()
                .contains("仅可打开")
        );

        drop(window);
        Arc::into_inner(runtime).unwrap().supervisor.shutdown()?;
        Ok(())
    })
}

fn isolated_window(exercise: fn(Arc<tray::Tray>, PathBuf) -> Result<()>) -> Result<()> {
    let Some(dir) = isolated_installation()? else {
        return Ok(());
    };
    // 只借用消息队列；首帧前退出，既不显示窗口，也不注册快捷键。插件输出交给无头接收端。
    let mut result = None;
    island_win::run(
        island_win::Options {
            skip_global_hotkey: true,
            ..Default::default()
        },
        |ui| {
            ui.quit()?;
            result = Some(
                thread::spawn(move || exercise(Arc::new(tray::Tray::new(ui)), dir))
                    .join()
                    .unwrap(),
            );
            Ok(|_| {})
        },
    )?;
    result.unwrap()
}
