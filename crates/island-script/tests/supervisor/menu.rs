use super::*;
use island_core::arbiter::PluginPolicy;
use std::sync::Arc;

#[test]
fn invalid_startup_toml_leaves_keys_free_and_uses_default_monitor_until_repair() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    write_entry(
        &config.join("plugins"),
        "p.lua",
        "p",
        "island.activity {priority=8}",
    );
    let file = config.join("config.toml");
    fs::write(&file, "unfinished = [").unwrap();
    let rt = Runtime::open(&root.0);
    rt.until(|i| matches!(i, Input::MonitorPolicy(MonitorPolicy::Cursor)));
    rt.until(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()));
    fs::write(
        &file,
        "monitor_policy = 'primary'\n[shortcuts]\n'host.pause'='Alt+F7'",
    )
    .unwrap();
    rt.until(|i| matches!(i, Input::MonitorPolicy(MonitorPolicy::Primary)));
    let repaired = rt.until(|i| upsert(i, "p", 8));
    assert!(repaired.iter().any(|i| matches!(i, Input::Hotkeys(c)
        if c[PAUSE].enabled && c[PAUSE].binding == "Alt+F7".parse().unwrap())));
}

#[test]
fn invalid_hotkeys_report_the_field_and_leave_other_settings_and_plugins_live() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let plugins = config.join("plugins");
    write_entry(&plugins, "p.lua", "p", "island.activity {priority=8}");
    let file = config.join("config.toml");
    let write = |fields, priority| {
        fs::write(&file, format!("{fields}\n[plugins.p]\npriority={priority}")).unwrap();
    };
    write("[shortcuts]\n'host.pause'='oops'", 11);
    let rt = Runtime::open(&root.0);
    let warning = |marker: &str, line| {
        let error = rt.routes.diagnostics().globals.hotkey_error.unwrap();
        assert_eq!(error.path, file);
        assert_eq!(error.line, Some(line));
        assert!(error.reason.contains(marker), "{error:?}");
    };
    let initial = rt.until(|i| upsert(i, "p", 8));
    warning("组合键无效", 1);
    let configured = |i: &Input, priority| {
        matches!(i, Input::Configure(id, policy)
        if id.as_ref() == "p" && policy.priority == Some(priority))
    };
    assert!(initial.iter().any(|i| configured(i, 11)));
    assert!(
        initial
            .iter()
            .any(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()))
    );
    let handle = rt.routes.generation("p").unwrap().handle;

    write("[shortcuts]\n'host.pause'='Ctrl+Alt+Space'", 12);
    let valid = rt.until(|i| configured(i, 12));
    assert!(valid.iter().any(|i| matches!(i, Input::Hotkeys(c)
        if c[PAUSE].enabled && c[PAUSE].binding == "Ctrl+Alt+Space".parse().unwrap())));
    for (bad, marker, line, priority) in [
        (
            "\n[shortcuts]\n'host.pause'={binding='Win+L',enabled=false}",
            "组合键无效",
            2,
            13,
        ),
        ("shortcuts=123", "应为命令表", 1, 14),
        (
            "[shortcuts]\n'host.pause'={binding='Ctrl+F9',enabled='invalid'}",
            "enabled",
            1,
            15,
        ),
    ] {
        write(bad, priority);
        let inputs = rt.until(|i| configured(i, priority));
        warning(marker, line);
        assert!(
            !inputs
                .iter()
                .any(|i| matches!(i, Input::Hotkeys(_) | Input::Reload(_)))
        );
        assert_eq!(rt.routes.generation("p").unwrap().handle, handle);
    }

    write_entry(&plugins, "p.lua", "p", "island.activity {priority=9}");
    rt.until(|i| upsert(i, "p", 9));
    assert_ne!(rt.routes.generation("p").unwrap().handle, handle);
    write("", 16);
    let restored = rt.until(|i| configured(i, 16));
    assert!(
        restored
            .iter()
            .any(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()))
    );
}

#[test]
fn dock_preferences_survive_unrelated_edits_until_reset() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    write_entry(&config.join("plugins"), "p.lua", "p", "");
    let rt = Runtime::open(&root.0);
    let applied = |overridden: bool| {
        let avoid = !overridden;
        let inputs = rt.until(|i| matches!(i, Input::AvoidCloseButtons(v) if *v == avoid));
        assert!(
            inputs
                .iter()
                .any(|i| matches!(i, Input::AutoHideDock(v) if *v == overridden))
        );
        assert!(
            inputs
                .iter()
                .any(|i| matches!(i, Input::ExpandOnHover(v) if *v == overridden))
        );
    };
    applied(false);
    let file = config.join("config.toml");
    let overrides = "auto_hide_dock=true\navoid_close_buttons=false\nexpand_on_hover=true";
    fs::write(&file, overrides).unwrap();
    applied(true);
    fs::write(&file, format!("{overrides}\n[plugins.p]\npriority=32")).unwrap();
    let edit = rt
        .until(|i| matches!(i, Input::Configure(id, p) if &**id == "p" && p.priority == Some(32)));
    assert!(!edit.iter().any(|i| matches!(
        i,
        Input::AutoHideDock(_) | Input::AvoidCloseButtons(_) | Input::ExpandOnHover(_)
    )));
    fs::write(&file, "[plugins.p]\npriority=32").unwrap();
    applied(false);
}

#[test]
fn shortcut_edits_keep_the_binding_while_disabled_and_clear_it_on_removal() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    write_entry(
        &config.join("plugins"),
        "p.lua",
        "p",
        "island.activity {priority=8}",
    );
    let rt = Runtime::open(&root.0);
    let initial = rt.until(|i| upsert(i, "p", 8));
    assert!(
        initial
            .iter()
            .any(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()))
    );
    let handle = rt.routes.generation("p").unwrap().handle;
    let file = config.join("config.toml");
    let check = |enabled, binding: &str| {
        let config = HotkeyConfig {
            enabled,
            binding: binding.parse().unwrap(),
        };
        rt.until(|i| matches!(i, Input::Hotkeys(c) if c[PAUSE] == config));
        assert_eq!(rt.routes.generation("p").unwrap().handle, handle);
    };
    fs::write(&file, "[shortcuts]\n'host.pause'='Ctrl + Shift + F8'").unwrap();
    check(true, "Ctrl+Shift+F8");
    fs::write(
        &file,
        "[shortcuts]\n'host.pause'={binding='Ctrl+Shift+F8',enabled=false}",
    )
    .unwrap();
    check(false, "Ctrl+Shift+F8");
    fs::write(&file, "hotkey_enabled=true\nhotkey='Ctrl+Shift+F8'").unwrap();
    rt.until(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()));
    assert_eq!(rt.routes.generation("p").unwrap().handle, handle);
}

#[test]
fn only_config_saves_and_reload_all_retry_an_unchanged_shortcut() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let plugins = config.join("plugins");
    write_entry(&plugins, "p.lua", "p", "");
    let rt = Runtime::open(&root.0);
    let supervisor = rt.host.as_ref().unwrap();
    // 同一轮重扫先下发快捷键，再下发插件策略，用后者确认这一轮的请求已收齐。
    let requests = || {
        rt.until(|i| matches!(i, Input::Configure(..)))
            .into_iter()
            .filter_map(|i| match i {
                Input::Hotkeys(c) => Some(c),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(requests(), [island_core::hotkey::Bindings::new()]);
    let file = config.join("config.toml");
    let save = || fs::write(&file, "[shortcuts]\n'host.pause'='Ctrl+Alt+Space'").unwrap();
    let replacement = [island_core::hotkey::Bindings::from([(
        PAUSE.into(),
        HotkeyConfig {
            enabled: true,
            binding: "Ctrl+Alt+Space".parse().unwrap(),
        },
    )])];
    save();
    assert_eq!(requests(), replacement);

    supervisor.reload_plugin("p");
    assert!(requests().is_empty());
    write_entry(&plugins, "p.lua", "p", "-- edited");
    assert!(requests().is_empty());

    // 首次改绑可能冲突，原样保存和重载全部都应再次请求同一组合键。
    save();
    assert_eq!(requests(), replacement);
    supervisor.reload_all();
    assert_eq!(requests(), replacement);

    fs::write(&file, "[shortcuts]\n'host.pause'='Ctrl+F12'").unwrap();
    assert!(requests().is_empty());
    supervisor.reload_all();
    assert!(requests().is_empty());
}

#[test]
fn manual_reload_replaces_only_the_selected_enabled_plugin() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    for id in ["first", "second", "disabled"] {
        write_entry(
            &config.join("plugins"),
            &format!("{id}.lua"),
            id,
            "island.activity {priority=8}",
        );
    }
    fs::write(
        config.join("config.toml"),
        "[plugins.disabled]\nenabled=false",
    )
    .unwrap();
    let rt = Runtime::open(&root.0);
    let mut pending = vec!["first", "second"];
    rt.until(|i| {
        pending.retain(|id| !upsert(i, id, 8));
        pending.is_empty()
    });
    let handle = |id| rt.routes.generation(id).unwrap().handle;
    let (first, second) = (handle("first"), handle("second"));
    let supervisor = rt.host.as_ref().unwrap();
    supervisor.reload_plugin("disabled");
    supervisor.reload_plugin("missing");
    supervisor.reload_plugin("second");
    let received = rt.until(|i| upsert(i, "second", 8));
    let reloads: Vec<_> = received
        .iter()
        .filter_map(|i| match i {
            Input::Reload(id) => Some(id.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(reloads, ["second"]);
    assert_ne!(handle("second"), second);
    assert_eq!(handle("first"), first);
    assert!(rt.routes.generation("disabled").is_none());
    assert!(rt.routes.generation("missing").is_none());
}

#[test]
fn pending_channel_edits_survive_reload_until_the_writer_releases_them() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    write_entry(
        &config.join("plugins"),
        "p.lua",
        "p",
        "island.activity {priority=8}",
    );
    let file = config.join("config.toml");
    let original =
        "# user comment\n[plugins.p.channels.alert]\nlevel = 'peek'\nbreak_fullscreen = true\n";
    fs::write(&file, original).unwrap();
    let pending = Arc::new(Mutex::new(None));
    let source = pending.clone();
    let mut routes = PluginRouter::default();
    routes.set_policy_source(move |_| Ok(source.lock().unwrap().clone()), || {});
    let rt = Runtime::start(&root.0, routes, |input, tx| tx.send(input).is_ok());
    rt.until(|i| upsert(i, "p", 8));
    let handle = rt.routes.generation("p").unwrap().handle;
    let supervisor = rt.host.as_ref().unwrap();
    let configured = || {
        let inputs = rt.until(|i| matches!(i, Input::Configure(id, _) if &**id == "p"));
        let Some(Input::Configure(_, policy)) = inputs.into_iter().last() else {
            unreachable!("waited for the policy")
        };
        policy
    };
    let activity = "[plugins.p.channels.default]\nresident = 'on_demand'";
    *pending.lock().unwrap() = Some(format!("{original}{activity}"));
    supervisor.refresh_preferences();
    let policy = configured();
    assert_eq!(policy.name.as_deref(), Some("p"));
    assert_eq!(
        policy.overrides["default"].resident,
        Some(Residency::OnDemand)
    );
    assert_eq!(policy.overrides["alert"].enabled, None);

    let both = format!("{original}enabled = false\n{activity}");
    *pending.lock().unwrap() = Some(both.clone());
    supervisor.refresh_preferences();
    let check = |policy: &PluginPolicy| {
        assert_eq!(
            policy.overrides["default"].resident,
            Some(Residency::OnDemand)
        );
        let alert = policy.overrides["alert"];
        assert_eq!(alert.enabled, Some(false));
        assert_eq!(alert.level, Some(InterruptionLevel::Peek));
        assert_eq!(alert.break_fullscreen, Some(true));
    };
    check(&configured());
    assert_eq!(rt.routes.generation("p").unwrap().handle, handle);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    supervisor.reload_plugin("p");
    check(&configured());
    rt.until(|i| upsert(i, "p", 8));

    // 写入器落盘后退出覆盖；后续修改以文件为准，不再叠加会话内的旧菜单选择。
    *pending.lock().unwrap() = None;
    fs::write(&file, format!("auto_hide_dock = true\n{both}")).unwrap();
    check(&configured());
    fs::write(
        &file,
        format!("{original}enabled = true\n[plugins.p.channels.default]\nresident = 'always'"),
    )
    .unwrap();
    let edited = configured();
    assert_eq!(
        edited.overrides["default"].resident,
        Some(Residency::Always)
    );
    assert_eq!(edited.overrides["alert"].enabled, Some(true));
}
