//! Exercise the production coordinator, OS notifications, native loader and outbox.
#[path = "supervisor/batch.rs"]
mod batch;
#[path = "supervisor/commands.rs"]
mod commands;
#[path = "supervisor/dll_edits.rs"]
mod dll_edits;
#[path = "../src/fs_retry.rs"]
mod fs_retry;
#[path = "supervisor/grace.rs"]
mod grace;
#[path = "supervisor/managed.rs"]
mod managed;
#[path = "supervisor/menu.rs"]
mod menu;
#[path = "common/native_fixture.rs"]
mod native_fixture;
#[path = "supervisor/prefs.rs"]
mod prefs;

use island_core::{
    DockPosition, HotkeyConfig, IslandScale, MonitorPolicy, Stage,
    activity::{HostCommand, InterruptionLevel, Presentation, Residency},
    geometry::Viewport,
    hotkey::PAUSE,
    layout::Monospace,
    stage::{Foreground, HidePolicy, Input, ReducedMotionPolicy},
    view::{Rect, ViewKind},
};
use island_script::{PluginEvent, PluginRouter, RuntimePaths, Supervisor};
use std::{
    fs, io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    Storage::FileSystem::FILE_SHARE_READ,
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode},
        Threading::WaitForSingleObject,
    },
};

// The exception filter is process-wide. Each crash case below runs in a fresh process.
static SESSION: Mutex<()> = Mutex::new(());
const SECOND: Duration = Duration::from_secs(1);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let dir = std::env::temp_dir().join(format!(
                "Island supervisor {}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => panic!("creating fixture: {e}"),
            }
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs_retry::transient(|| fs::remove_dir_all(&self.0)).unwrap();
    }
}

fn entry(id: &str, body: &str) -> String {
    entry_with_header(id, "", body)
}

fn entry_with_header(id: &str, sections: &str, body: &str) -> String {
    format!(
        "--[[\n==IslandPlugin==\n@id {id}\n@name {id}\n@version 1\n@api 1\n==/IslandPlugin==\n{sections}]]\n{body}"
    )
}

fn write_entry(dir: &Path, filename: &str, id: &str, body: &str) {
    write_entry_with_header(dir, filename, id, "", body);
}

fn write_entry_with_header(dir: &Path, filename: &str, id: &str, sections: &str, body: &str) {
    let path = dir.join(filename);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, entry_with_header(id, sections, body)).unwrap();
}

struct Runtime {
    host: Option<Supervisor>,
    routes: PluginRouter,
    rx: mpsc::Receiver<Input>,
}

impl Runtime {
    fn open(root: &Path) -> Self {
        Self::start(root, PluginRouter::default(), |input, tx| {
            tx.send(input).is_ok()
        })
    }

    fn start(
        root: &Path,
        routes: PluginRouter,
        mut sink: impl FnMut(Input, &mpsc::Sender<Input>) -> bool + Send + 'static,
    ) -> Self {
        let development = root.join("config/plugins");
        fs::create_dir_all(&development).unwrap();
        let paths = RuntimePaths {
            config_dir: root.join("config"),
            development: Some(development),
            state_dir: root.join("state"),
            shadow_root: root.join("shadow"),
        };
        let (tx, rx) = mpsc::channel();
        // SAFETY: Only the controlled scripts and workspace DLLs in this temporary directory
        // can run. All deliberate faults execute in disposable child processes.
        let host =
            unsafe { Supervisor::start(paths, routes.clone(), move |input| sink(input, &tx)) }
                .unwrap();
        Self {
            host: Some(host),
            routes,
            rx,
        }
    }

    fn until(&self, predicate: impl FnMut(&Input) -> bool) -> Vec<Input> {
        receive_until(&self.rx, predicate)
    }

    // 插件独立初始化，首份快照可以按任意顺序到达。
    fn until_upserts(&self, expected: &[(&str, u8)]) -> Vec<Input> {
        let mut pending = expected.to_vec();
        self.until(|i| {
            pending.retain(|&(id, priority)| !upsert(i, id, priority));
            pending.is_empty()
        })
    }

    fn wait_for_scan(&self) {
        // 新代可先发布快照，等本轮扫描完成再核对退役目录。
        self.wait_for_diagnostics(|s| !s.scanning);
    }

    fn wait_for_diagnostics(&self, ready: impl Fn(&island_script::DiagnosticsSnapshot) -> bool) {
        let changes = self.routes.subscribe_diagnostics().unwrap();
        let handle = HANDLE(changes.wake_handle().as_raw_handle());
        let end = Instant::now() + 6 * SECOND;
        while !ready(&changes.try_take(None).unwrap()) {
            let remaining = end.saturating_duration_since(Instant::now()).as_millis() as u32;
            // SAFETY: 订阅持有事件直至等待结束。
            assert_eq!(
                unsafe { WaitForSingleObject(handle, remaining) },
                WAIT_OBJECT_0
            );
        }
    }

    fn post(&self, id: &str, event: &str) {
        assert!(self.routes.send(
            id,
            PluginEvent::Custom {
                name: event.into(),
                payload: None
            }
        ));
    }
}

fn receive_until<T: std::fmt::Debug>(
    rx: &mpsc::Receiver<T>,
    mut predicate: impl FnMut(&T) -> bool,
) -> Vec<T> {
    let end = Instant::now() + 6 * SECOND;
    let mut seen = Vec::new();
    loop {
        let event = rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("waiting for event: {e}; received {seen:?}"));
        let done = predicate(&event);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.host.take().unwrap().shutdown().unwrap();
    }
}

fn upsert(i: &Input, plugin: &str, priority: u8) -> bool {
    matches!(i, Input::Command(HostCommand::Upsert(a)) if a.id.plugin.as_ref() == plugin && a.priority == priority)
}

#[test]
fn deleting_a_plugin_after_its_first_shadow_failure_retires_its_diagnostics() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    let bad = plugins.join("bad");
    write_entry(&bad, "init.lua", "bad", "");
    fs::write(bad.join("broken.dll"), b"not a DLL").unwrap();
    let rt = Runtime::open(&root.0);
    rt.until(|i| banner(i, &["bad", "启动失败"]));
    assert!(rt.routes.generation("bad").is_none());
    assert!(matches!(
        rt.routes.diagnostics().plugin("bad").unwrap().health,
        island_core::prefs::PluginHealth::Fatal { .. }
    ));
    assert!(rt.routes.plugin_spec("bad").is_some());

    fs::remove_file(bad.join("init.lua")).unwrap();
    write_entry(&plugins, "ok.lua", "ok", "island.activity {priority=21}");
    rt.until(|i| upsert(i, "ok", 21));
    assert!(rt.routes.diagnostics().plugin("bad").is_none());
    assert!(rt.routes.plugin_spec("bad").is_none());
}

#[test]
fn failed_source_replacement_keeps_the_running_generations_origin() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    write_entry(
        &plugins,
        "old.lua",
        "shared",
        "island.activity {priority=20}",
    );
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "shared", 20));
    let old = rt.routes.plugin_spec("shared").unwrap();
    let generation = rt.routes.generation("shared").unwrap().handle;

    // 排序在前的同 ID 目录接管失败；修复 DLL 后才应同时更换代次和凭据空间。
    let new = plugins.join("new");
    fs::create_dir(&new).unwrap();
    fs::write(new.join("broken.dll"), b"not a DLL").unwrap();
    write_entry(&new, "init.lua", "shared", "island.activity {priority=80}");
    rt.until(|i| banner(i, &["shared", "启动失败"]));
    assert_eq!(rt.routes.generation("shared").unwrap().handle, generation);
    assert_eq!(rt.routes.plugin_spec("shared").unwrap().origin, old.origin);
    let failed = rt.routes.diagnostics();
    assert_eq!(failed.rejected.len(), 1);
    assert_eq!(failed.rejected[0].path, new.join("init.lua"));
    assert!(failed.rejected[0].reason.contains("old.lua"));
    assert!(!failed.plugins[0].recent_log.is_empty());
    fs::remove_file(new.join("broken.dll")).unwrap();
    rt.until(|i| upsert(i, "shared", 80));
    assert_ne!(rt.routes.plugin_spec("shared").unwrap().origin, old.origin);
    let switched = rt.routes.diagnostics();
    assert_eq!(switched.rejected[0].path, old.source);
    assert!(switched.plugins[0].recent_log.is_empty());
}

#[test]
fn safe_mode_retry_keeps_config_and_rearms_the_five_second_health_window() {
    use island_core::prefs::PluginHealth;
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let dir = config.join("plugins");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("initializing.plugin"), "suspect\n").unwrap();
    for id in ["disabled", "suspect", "witness"] {
        write_entry(
            &dir,
            &format!("{id}.lua"),
            id,
            "island.on('settings', function() end); island.activity { priority=28 }",
        );
    }
    fs::write(dir.join("broken.lua"), "return 42").unwrap();
    let file = config.join("config.toml");
    let original = b"# hand edited\r\n[plugins.disabled]\r\nenabled=false\r\n[plugins.suspect.channels.default]\r\nresident='on_demand'\r\n";
    fs::write(&file, original).unwrap();
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "witness", 28));
    let supervisor = rt.host.as_ref().unwrap();
    let scan = supervisor.diagnostics();
    assert!(matches!(scan.plugins[0].health, PluginHealth::Disabled));
    assert!(
        matches!(&scan.plugins[1].health, PluginHealth::SafeMode { reason, module_path: None } if reason.contains("初始化"))
    );
    assert!(scan.plugins[1].spec.policy.enabled);
    // 紧凑菜单和偏好窗口都通过重扫应用策略；刷新不能解除 Safe Mode。
    supervisor.refresh_preferences();
    rt.until(|i| {
        matches!(i, Input::Configure(id, policy) if &**id == "suspect" && !policy.enabled
        && policy.overrides["default"].resident == Some(Residency::OnDemand))
    });
    assert!(rt.routes.generation("suspect").is_none());
    let rejected = PluginHealth::from(scan.rejected.into_iter().next().unwrap());
    assert!(
        matches!(rejected, PluginHealth::Unloaded { path, .. } if path.ends_with("broken.lua"))
    );
    let witness = scan.plugins[2].generation;
    assert!(!supervisor.clear_safe_mode_and_reload("witness"));
    // 重试优先于文件通知；错误的 Settings 不能被默认值替代后带出隔离。
    fs::write(&file, "plugins.suspect.settings = 42\n").unwrap();
    assert!(supervisor.clear_safe_mode_and_reload("suspect"));
    rt.until(|i| banner(i, &["suspect", "无效的插件设置"]));
    assert!(rt.routes.generation("suspect").is_none());
    fs::write(&file, original).unwrap();
    assert!(supervisor.clear_safe_mode_and_reload("suspect"));
    rt.until(|i| upsert(i, "suspect", 28));
    let scan = supervisor.diagnostics();
    let recovered = &scan.plugins[1];
    assert!(matches!(recovered.health, PluginHealth::Running));
    assert_eq!(
        recovered.spec.policy.overrides["default"].resident,
        Some(Residency::OnDemand)
    );
    assert!(recovered.listens_to_settings);
    assert_eq!(recovered.reported_priority, Some(28));
    assert_eq!(recovered.activities[0].channel.as_ref(), "default");
    assert_eq!(scan.plugins[2].generation, witness);
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(!supervisor.clear_safe_mode_and_reload("suspect"));
    assert_eq!(
        fs::read(state.join("initializing.plugin")).unwrap(),
        b"suspect\n"
    );
    std::thread::sleep(Duration::from_millis(5200));
    assert!(
        fs::read(state.join("initializing.plugin"))
            .unwrap()
            .is_empty()
    );
}

fn banner(i: &Input, words: &[&str]) -> bool {
    matches!(i, Input::Command(HostCommand::Alert(a)) if a.id.plugin.as_ref() == "host" && a.channel.as_ref() == "host" &&
        matches!(a.views.expanded.center.as_ref().map(|v| &v.kind), Some(ViewKind::Text(t)) if words.iter().all(|w| t.content.contains(w))))
}

fn generation_dirs(root: &Path, id: &str) -> Vec<PathBuf> {
    fs::read_dir(root.join("shadow").join(id))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect()
}

#[test]
fn reload_all_replaces_unchanged_enabled_generations_and_keeps_disabled_plugins_stopped() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let enabled = ["first", "second"];
    for id in ["first", "second", "disabled"] {
        write_entry(
            &config.join("plugins"),
            &format!("{id}.lua"),
            id,
            "island.activity {priority=41}",
        );
    }
    fs::write(
        config.join("config.toml"),
        "[plugins.disabled]\nenabled=false",
    )
    .unwrap();
    let rt = Runtime::open(&root.0);
    let wait_for_both = || rt.until_upserts(&enabled.map(|id| (id, 41)));
    wait_for_both();
    let old = enabled.map(|id| rt.routes.generation(id).unwrap().handle);
    rt.host.as_ref().unwrap().reload_all();
    let received = wait_for_both();
    for (id, handle) in enabled.into_iter().zip(old) {
        assert!(
            received
                .iter()
                .any(|i| matches!(i, Input::Reload(p) if &**p == id))
        );
        assert_ne!(rt.routes.generation(id).unwrap().handle, handle);
    }
    assert!(rt.routes.generation("disabled").is_none());
    assert!(!root.0.join("shadow/disabled").exists());
}

#[test]
fn overwriting_both_dlls_and_lua_replaces_the_activity_within_300_ms() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugin = root.0.join("config/plugins/native");
    native_fixture::install(&plugin).unwrap();
    let body = |priority| {
        format!(
            r#"
        local m = require "island_native_fixture"
        local ffi = require "ffi"
        ffi.cdef "unsigned int fixture_next(void);"
        local lib = ffi.load(island.native("island_native_fixture.dll"))
        assert(m.next() == 1 and lib.fixture_next() == 2)
        keep = m.guard(function(n)
            local f = assert(io.open([==[{}]==], "w")); f:write(tostring(n)); f:close()
        end)
        island.activity {{priority={priority}}}
    "#,
            root.0.join("finalized").display()
        )
    };
    write_entry(&plugin, "init.lua", "native", &body(41));
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "native", 41));
    let old = generation_dirs(&root.0, "native").pop().unwrap();
    let files = ["island_native_fixture.dll", "island_native_dep.dll"].map(|name| {
        let path = plugin.join(name);
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(fs::read(old.join(name)).unwrap(), bytes);
        // A PE overlay changes the linked file while preserving its exports.
        bytes.extend_from_slice(b"Island fixture build 2");
        (name, bytes)
    });
    let script = entry("native", &body(42));
    let start = Instant::now();
    for (name, bytes) in &files {
        fs::write(plugin.join(name), bytes).expect("original DLL must be writable");
    }
    fs::write(plugin.join("init.lua"), script).unwrap();
    let seen = rt.until(|i| upsert(i, "native", 42));
    let elapsed = start.elapsed();
    println!("DLL + Lua save to Upsert: {elapsed:?}");
    assert!(elapsed <= Duration::from_millis(300), "{elapsed:?}");
    let configure = seen
        .iter()
        .position(|i| matches!(i, Input::Configure(id, _) if &**id == "native"))
        .unwrap();
    let reload = seen
        .iter()
        .position(|i| matches!(i, Input::Reload(id) if &**id == "native"))
        .unwrap();
    assert!(configure < reload && reload < seen.len() - 1);
    assert!(
        !seen
            .iter()
            .any(|i| matches!(i, Input::Unload(_) | Input::Command(HostCommand::End(_))))
    );
    rt.wait_for_scan();
    assert!(!old.exists());
    let [current]: [PathBuf; 1] = generation_dirs(&root.0, "native").try_into().unwrap();
    for (name, bytes) in &files {
        assert_eq!(&fs::read(current.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(root.0.join("finalized")).unwrap(), "3");
    let grace = Instant::now() + SECOND;
    while let Ok(input) = rt
        .rx
        .recv_timeout(grace.saturating_duration_since(Instant::now()))
    {
        assert!(
            !matches!(
                input,
                Input::Unload(_) | Input::Command(HostCommand::End(_))
            ),
            "the successor lost its Activity during the reload grace period: {input:?}"
        );
    }

    // A rebuild of just the imported sibling must also restart this directory plugin.
    let [_, (name, mut dependency)] = files;
    dependency.extend_from_slice(b"Island fixture build 3");
    let start = Instant::now();
    fs::write(plugin.join(name), &dependency).unwrap();
    let seen = rt.until(|i| upsert(i, "native", 42));
    let elapsed = start.elapsed();
    println!("dependency DLL save to Upsert: {elapsed:?}");
    assert!(elapsed <= Duration::from_millis(300), "{elapsed:?}");
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "native"))
    );
    rt.wait_for_scan();
    assert!(!current.exists());
    let [successor]: [PathBuf; 1] = generation_dirs(&root.0, "native").try_into().unwrap();
    assert_eq!(fs::read(successor.join(name)).unwrap(), dependency);
}

#[test]
fn retirement_retries_a_temporarily_open_file_without_another_save() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    write_entry(
        &plugins,
        "test.lua",
        "test",
        "island.activity {priority=41}",
    );
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "test", 41));
    let old = generation_dirs(&root.0, "test").pop().unwrap();
    let path = old.join("open-file");
    fs::write(&path, []).unwrap();
    let reader = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&path)
        .unwrap();
    write_entry(
        &plugins,
        "test.lua",
        "test",
        "island.activity {priority=42}",
    );
    rt.until(|i| matches!(i, Input::Reload(id) if &**id == "test"));
    std::thread::sleep(Duration::from_millis(60));
    drop(reader);
    rt.until(|i| upsert(i, "test", 42));
    rt.wait_for_scan();
    assert!(!old.exists());
}

#[test]
fn startup_reports_an_unusable_state_directory_to_its_caller() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let state_dir = root.0.join("state");
    fs::write(&state_dir, []).unwrap();
    let development = root.0.join("config/plugins");
    fs::create_dir_all(&development).unwrap();
    let paths = RuntimePaths {
        state_dir,
        config_dir: root.0.join("config"),
        development: Some(development),
        shadow_root: root.0.join("shadow"),
    };
    // SAFETY: All paths belong to this empty fixture. Only initialization is exercised.
    assert!(unsafe { Supervisor::start(paths, PluginRouter::default(), |_| true) }.is_err());
}

fn display_fixture(root: &Path) -> (PathBuf, Stage<Monospace>) {
    let config = root.join("config");
    write_entry(
        &config.join("plugins"),
        "sample.lua",
        "sample",
        "island.activity {priority=12}",
    );
    let monitor = Rect::new(0., 0., 1920., 1080.);
    let stage = Stage::new(
        Viewport {
            monitor,
            work: monitor,
        },
        false,
        Monospace,
    );
    (config.join("config.toml"), stage)
}

// 保留实际派发顺序和重复项，避免只核对末值时漏掉首帧用错动效或重复热加载。
fn apply_display_inputs(
    stage: &mut Stage<Monospace>,
    inputs: Vec<Input>,
    now: Duration,
) -> Vec<Input> {
    let mut policies = Vec::new();
    for input in inputs {
        if matches!(
            input,
            Input::MonitorPolicy(_)
                | Input::Scale(_)
                | Input::ReducedMotionPolicy(_)
                | Input::HidePolicy(..)
                | Input::DockPosition(_)
                | Input::MinimalThreshold(_)
        ) {
            policies.push(input.clone());
        }
        stage.handle(input, now);
    }
    policies
}

fn assert_display_defaults(inputs: &[Input]) {
    assert!(
        matches!(inputs, [
            Input::MonitorPolicy(MonitorPolicy::Cursor),
            Input::Scale(scale),
            Input::ReducedMotionPolicy(ReducedMotionPolicy::System),
            Input::HidePolicy(policy, None),
            Input::DockPosition(DockPosition::TopCenter),
            Input::MinimalThreshold(threshold)
        ] if *policy == HidePolicy::default() && *scale == IslandScale::default() && threshold.percent().is_none()),
        "{inputs:?}"
    );
}

fn assert_reduced_display(inputs: &[Input], percent: u8, position: DockPosition) {
    assert!(
        matches!(inputs, [
            Input::MonitorPolicy(MonitorPolicy::Primary),
            Input::Scale(scale),
            Input::ReducedMotionPolicy(ReducedMotionPolicy::Reduced),
            Input::HidePolicy(HidePolicy { fullscreen: false, .. }, None),
            Input::DockPosition(dock),
            Input::MinimalThreshold(threshold)
        ] if scale.percent() == Some(percent) && *dock == position && threshold.percent() == Some(30)),
        "{inputs:?}"
    );
}

#[test]
fn display_policies_reach_the_stage_on_startup_edits_and_config_removal() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let (file, mut stage) = display_fixture(&root.0);
    let rt = Runtime::open(&root.0);
    stage.handle(Input::Foreground(Foreground::Fullscreen), Duration::ZERO);
    let mut apply = |inputs: Vec<Input>, hidden: bool| {
        let policies = apply_display_inputs(&mut stage, inputs, SECOND);
        assert_eq!(stage.arbiter().hidden(), hidden);
        policies
    };
    assert_display_defaults(&apply(rt.until(|i| upsert(i, "sample", 12)), true));
    let rescan = || rt.until(|i| matches!(i, Input::Configure(id, _) if &**id == "sample"));
    fs::write(
        &file,
        "monitor_policy = 'primary'\ndock_position = 'bottom_left'\nscale_percent = 75\nminimal_threshold_percent = 30\nreduced_motion = 'reduced'\nfullscreen_hide = false",
    )
    .unwrap();
    assert_reduced_display(&apply(rescan(), false), 75, DockPosition::BottomLeft);
    fs::write(
        &file,
        "monitor_policy = 'monitor:A3F109c2'\ndock_position = 'bottom_left'\nscale_percent = 75\nminimal_threshold_percent = 30\nreduced_motion = 'full'\nfullscreen_hide = false",
    )
    .unwrap();
    assert!(matches!(
        apply(rescan(), false).as_slice(),
        [
            Input::MonitorPolicy(MonitorPolicy::Monitor(0xa3f1_09c2)),
            Input::ReducedMotionPolicy(ReducedMotionPolicy::Full)
        ]
    ));
    fs::write(
        &file,
        "monitor_policy = 'foreground'\ndock_position = 'bottom_left'\nscale_percent = 75\nminimal_threshold_percent = 30\nreduced_motion = 'full'\nfullscreen_hide = false",
    )
    .unwrap();
    assert!(matches!(
        apply(rescan(), false).as_slice(),
        [Input::MonitorPolicy(MonitorPolicy::Foreground)]
    ));
    fs::remove_file(&file).unwrap();
    assert_display_defaults(&apply(rescan(), true));
}

#[test]
fn invalid_display_edits_keep_the_policies_and_removing_just_the_keys_restores_defaults() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let (file, mut stage) = display_fixture(&root.0);
    let policies = "monitor_policy = 'primary'\ndock_position = 'bottom_right'\nscale_percent = 125\nminimal_threshold_percent = 30\nreduced_motion = 'reduced'\nfullscreen_hide = false\n[shortcuts]\n'host.pause' = {binding='Ctrl+Alt+Space',enabled=false}\n";
    let settings = |priority| format!("[plugins.sample]\npriority = {priority}\n");
    let mut other = settings(40);
    fs::write(&file, format!("{policies}{other}")).unwrap();
    let rt = Runtime::open(&root.0);
    let mut now = SECOND;
    let initial = rt.until(|i| upsert(i, "sample", 12));
    assert!(initial.iter().any(|i| matches!(i, Input::Hotkeys(c)
        if !c[PAUSE].enabled && c[PAUSE].binding == "Ctrl+Alt+Space".parse().unwrap())));
    assert_reduced_display(
        &apply_display_inputs(&mut stage, initial, now),
        125,
        DockPosition::BottomRight,
    );
    // 冷启动时系统允许动画、偏好降低动态，首帧即应位于下右。
    let rect = stage.frame().blobs[0].contour.rect();
    assert_eq!((rect.right(), rect.bottom()), (1912., 1072.));
    stage.handle(Input::Foreground(Foreground::Fullscreen), now);
    let dock = stage.frame().blobs[0].id;
    stage.handle(Input::Move(stage.frame().blobs[0].contour.center), now);
    let reduced_hover = |stage: &Stage<Monospace>| {
        let mut bright = false;
        stage.segment_surfaces(&dock, |_, alpha| bright |= alpha > 0.);
        bright
    };

    let configured = |priority| {
        rt.until(|i| match i {
            Input::Configure(id, p) => id.as_ref() == "sample" && p.priority == Some(priority),
            _ => false,
        })
    };
    for (bad, marker, revision) in [
        (
            "reduced_motion = 'invalid-motion'\nfullscreen_hide = true",
            "invalid-motion",
            41,
        ),
        (
            "reduced_motion = 'full'\nfullscreen_hide = 'invalid-hide'",
            "invalid-hide",
            42,
        ),
        ("monitor_policy = 'invalid-monitor'", "invalid-monitor", 43),
        ("monitor_policy = 'monitor:1234'", "monitor:1234", 48),
        (
            "monitor_policy = 'monitor:1234567g'",
            "monitor:1234567g",
            49,
        ),
        ("scale_percent = 130", "scale_percent", 44),
        ("dock_position = 'invalid-dock'", "invalid-dock", 45),
        (
            "minimal_threshold_percent = 33",
            "minimal_threshold_percent",
            46,
        ),
        (
            "maximized_hide = true\nmaximized_allowlist = ['*.exe']",
            "白名单",
            47,
        ),
    ] {
        fs::write(&file, format!("{bad}\n{other}")).unwrap();
        // 无效配置不向舞台发送输入，直接等偏好窗口订阅的诊断。
        rt.wait_for_diagnostics(|s| {
            s.config_error
                .as_ref()
                .is_some_and(|e| e.path == file && e.reason.contains(marker))
        });
        // 新顺位确认修复已生效，此前不能重发任何显示策略。
        other = settings(revision);
        fs::write(&file, format!("{policies}{other}")).unwrap();
        now += SECOND;
        let repaired = configured(revision);
        assert!(!rt.routes.has_config_error());
        assert!(!repaired.iter().any(|i| matches!(i, Input::Hotkeys(_))));
        assert!(apply_display_inputs(&mut stage, repaired, now).is_empty());
        assert!(!stage.arbiter().hidden(), "fullscreen Dock after {marker}");
        stage.advance(0.016, now);
        assert!(reduced_hover(&stage), "single-Segment hover after {marker}");
    }

    fs::write(&file, &other).unwrap();
    let mut inputs = rt.until(|i| matches!(i, Input::HidePolicy(policy, _) if policy.fullscreen));
    inputs.extend(configured(47));
    assert!(
        inputs
            .iter()
            .any(|i| matches!(i, Input::Hotkeys(c) if c.is_empty()))
    );
    now += SECOND;
    assert_display_defaults(&apply_display_inputs(&mut stage, inputs, now));
    assert!(stage.arbiter().hidden());
    stage.handle(Input::Foreground(Foreground::Normal), now);
    now += SECOND;
    stage.expire(now);
    stage.handle(Input::Move(stage.frame().blobs[0].contour.center), now);
    now += SECOND;
    stage.advance(0.016, now);
    assert!(!reduced_hover(&stage));
    stage.handle(Input::ReducedMotion(true), now);
    stage.advance(0.016, now + Duration::from_millis(16));
    assert!(
        reduced_hover(&stage),
        "System follows the new Windows setting"
    );
}

#[test]
fn settings_edits_leave_failed_top_level_require_offline_until_explicit_reload() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let dir = config.join("plugins");
    write_entry_with_header(
        &dir,
        "p.lua",
        "p",
        "==Settings==\nn = { type='number', label='Priority', default=8 }\n==/Settings==\n",
        "if island.settings.n == 8 then require 'missing' end; island.activity { priority=island.settings.n }",
    );
    write_entry(&dir, "witness.lua", "witness", "");
    let rt = Runtime::open(&root.0);
    rt.until(|i| banner(i, &["启动失败", "「重载」", "missing"]));
    let failed = rt.routes.generation("p").unwrap();
    assert!(!failed.is_active());
    fs::write(
        config.join("config.toml"),
        "[plugins.p.settings]\nn=9\n[plugins.witness]\npriority=11",
    )
    .unwrap();
    let edited = rt.until(
        |i| matches!(i, Input::Configure(id, p) if &**id == "witness" && p.priority == Some(11)),
    );
    assert!(!edited.iter().any(|i| matches!(i, Input::Reload(_))));
    let snapshot = rt.routes.diagnostics();
    assert!(matches!(
        &snapshot.plugins[0].health,
        island_core::prefs::PluginHealth::Fatal { error } if error.contains("启动失败")
    ));
    assert_eq!(snapshot.plugins[0].spec.settings["n"].as_integer(), Some(9));
    rt.host.as_ref().unwrap().reload_plugin("p");
    rt.until(|i| upsert(i, "p", 9));
    assert_ne!(rt.routes.generation("p").unwrap().handle, failed.handle);
    assert_eq!(
        rt.routes.diagnostics().plugins[0].health,
        island_core::prefs::PluginHealth::Running
    );
}

#[test]
fn unrelated_preferences_do_not_restart_plugins_with_nested_nan_settings() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let dir = config.join("plugins");
    write_entry_with_header(
        &dir,
        "p.lua",
        "p",
        "==Settings==\ncustom = { type='custom', label='Data', default=[] }\n==/Settings==\n",
        "island.activity {priority=8}",
    );
    write_entry(&dir, "witness.lua", "witness", "");
    let file = config.join("config.toml");
    let settings = "[plugins.p.settings]\ncustom=[{ value=nan }]";
    fs::write(&file, settings).unwrap();
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "p", 8));
    let first = rt.routes.generation("p").unwrap().handle;
    fs::write(
        &file,
        format!("[plugins.witness]\npriority=11\n{settings}\nunknown=true"),
    )
    .unwrap();
    rt.until(
        |i| matches!(i, Input::Configure(id, p) if &**id == "witness" && p.priority == Some(11)),
    );
    assert_eq!(rt.routes.generation("p").unwrap().handle, first);
    fs::write(file, settings.replace("nan", "1.0")).unwrap();
    rt.until(|i| upsert(i, "p", 8));
    assert_ne!(rt.routes.generation("p").unwrap().handle, first);
}

#[test]
fn explicit_disable_stops_retained_plugins_even_with_a_bad_header_or_channel() {
    use island_core::prefs::PluginHealth;
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let dir = config.join("plugins");
    let file = config.join("config.toml");
    for id in ["header", "channel", "witness"] {
        write_entry(
            &dir,
            &format!("{id}.lua"),
            id,
            "island.activity {priority=8}",
        );
    }
    let rt = Runtime::open(&root.0);
    let mut pending = vec!["header", "channel", "witness"];
    rt.until(|i| {
        pending.retain(|id| !upsert(i, id, 8));
        pending.is_empty()
    });
    let witness = rt.routes.generation("witness").unwrap().handle;
    fs::write(dir.join("header.lua"), "broken header").unwrap();
    let invalid = "[plugins.channel.channels.default]\nresident='typo'";
    let save = |priority, body: &str| {
        fs::write(
            &file,
            format!("[plugins.witness]\npriority={priority}\n{body}"),
        )
        .unwrap();
        rt.until(|i| matches!(i, Input::Configure(id, p) if &**id == "witness" && p.priority == Some(priority)))
    };
    // 等本轮策略到达，验证错误字段和字符串 'false' 不会误停旧代。
    save(11, &format!("[plugins.header]\nenabled='false'\n{invalid}"));
    assert!(rt.routes.generation("header").is_some());
    assert!(rt.routes.generation("channel").is_some());
    let disabled = "[plugins.header]\nenabled=false\n[plugins.channel]\nenabled=false";
    let inputs = save(12, &format!("{disabled}\n{invalid}"));
    let snapshot = rt.routes.diagnostics();
    assert_eq!(snapshot.rejected.len(), 2);
    for id in ["header", "channel"] {
        assert!(
            inputs
                .iter()
                .any(|i| matches!(i, Input::Unload(p) if &**p == id)),
            "{id}"
        );
        assert!(rt.routes.generation(id).is_none());
        let p = snapshot.plugins.iter().find(|p| p.spec.id == id).unwrap();
        assert!(matches!(p.health, PluginHealth::Disabled));
    }
    assert_eq!(rt.routes.generation("witness").unwrap().handle, witness);
    write_entry(&dir, "header.lua", "header", "island.activity {priority=9}");
    save(13, disabled);
    assert!(rt.routes.generation("header").is_none());
    assert!(rt.routes.generation("channel").is_none());
    fs::remove_file(file).unwrap();
    rt.until(|i| upsert(i, "header", 9));
}

#[test]
fn settings_and_policies_follow_configuration_events() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config");
    let plugins = config.join("plugins");
    fs::create_dir_all(&plugins).unwrap();
    let sample = entry_with_header(
        "sample",
        "==Settings==\nn = { type='number', label='Priority', default=12 }\n==/Settings==\n",
        r#"
        local s
        s = island.on("settings", function(t)
            assert(t == island.settings)
            s:cancel()
            island.activity {priority=t.n}
        end)
        island.activity {priority=island.settings.n}
    "#,
    );
    fs::write(plugins.join("sample.lua"), sample).unwrap();
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "sample", 12));
    let old = rt.routes.generation("sample").unwrap().handle;
    let file = config.join("config.toml");
    let update = r#"
        auto_hide_dock = true
        [plugins.sample]
        priority = 89
        [plugins.sample.channels.default]
        resident = "on_demand"
        [plugins.sample.channels.alert]
        level = "prominent"
        enabled = true
        break_fullscreen = true
        [plugins.sample.settings]
        n = 22
    "#;
    fs::write(&file, update).unwrap();
    let seen = rt.until(|i| upsert(i, "sample", 22));
    assert!(seen.iter().any(|i| matches!(i, Input::AutoHideDock(true))));
    assert!(seen.iter().any(|i| matches!(i, Input::Configure(id,p) if id.as_ref()=="sample" &&
        p.priority==Some(89) && p.overrides["default"].resident==Some(Residency::OnDemand) &&
        p.overrides["alert"].level==Some(InterruptionLevel::Prominent) &&
        p.overrides["alert"].enabled==Some(true) && p.overrides["alert"].break_fullscreen==Some(true))));
    assert!(!seen.iter().any(|i| matches!(i, Input::Reload(_))));
    assert_eq!(rt.routes.generation("sample").unwrap().handle, old);

    write_entry(
        &plugins,
        "nested/init.lua",
        "extra",
        "island.activity {priority=15}",
    );
    rt.until(|i| upsert(i, "extra", 15));
    fs::write(&file, update.replace("n = 22", "n = 23")).unwrap();
    let seen = rt.until(|i| upsert(i, "sample", 23));
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id=="sample"))
    );
    assert_ne!(rt.routes.generation("sample").unwrap().handle, old);
    fs::write(&file, format!("{update}\n[plugins.extra]\nenabled=false\n")).unwrap();
    rt.until(|i| matches!(i, Input::Unload(id) if &**id=="extra"));
    fs::remove_file(plugins.join("sample.lua")).unwrap();
    rt.until(|i| matches!(i, Input::Unload(id) if &**id=="sample"));
}

fn run_child(root: &Path, case: &str) -> i32 {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_entry", "--nocapture"])
        .env("ISLAND_SUPERVISOR_CASE", case)
        .env("ISLAND_SUPERVISOR_ROOT", root)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    // SAFETY: Child retains this process handle until wait/kill completes.
    if unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 20_000) } != WAIT_OBJECT_0 {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("child case {case} timed out");
    }
    child.wait().unwrap().code().unwrap()
}

#[test]
fn child_entry() {
    let Ok(case) = std::env::var("ISLAND_SUPERVISOR_CASE") else {
        return;
    };
    let root = PathBuf::from(std::env::var_os("ISLAND_SUPERVISOR_ROOT").unwrap());
    // SAFETY: This disposable child owns its process-wide Windows error-dialog policy.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    if case == "batch" {
        return batch::check_batch(&root);
    }
    if case == "overlap-init" {
        return batch::interrupt_initializer(&root);
    }
    if case == "callback-exit" || case == "reload-exit" {
        return batch::exit_in_callback(&root, case == "reload-exit");
    }
    let rt = Runtime::open(&root);
    rt.until(|i| upsert(i, "healthy", 31));
    match case.as_str() {
        "healthy" => {
            assert_eq!(
                fs::read(root.join("state/initializing.plugin")).unwrap(),
                b"healthy\n"
            );
            std::thread::sleep(Duration::from_millis(5350));
            assert!(
                fs::read(root.join("state/initializing.plugin"))
                    .unwrap()
                    .is_empty()
            );
            std::process::exit(37); // Skip Drop so only the one-shot healthy deadline can clear it.
        }
        "unattributed" => {
            assert!(rt.routes.send(
                "healthy",
                PluginEvent::Presentation("main".into(), Some(Presentation::Expanded))
            ));
            rt.until(|i| upsert(i, "healthy", 32));
            rt.post("fault", "halt");
            std::thread::sleep(2 * SECOND);
            panic!("expected fixture process exit");
        }
        "hang" => {
            let old = rt.routes.generation("fault").unwrap();
            let old_dir = generation_dirs(&root, "fault").pop().unwrap();
            rt.post("fault", "trigger");
            rt.until(|i| banner(i, &["fault"]));
            let start = Instant::now();
            write_entry(
                &root.join("config/plugins"),
                "fault.lua",
                "fault",
                "island.activity {priority=47}",
            );
            rt.until(|i| matches!(i, Input::Reload(id) if &**id=="fault"));
            assert!(rt.routes.send(
                "healthy",
                PluginEvent::Presentation("main".into(), Some(Presentation::Expanded))
            ));
            rt.until(|i| upsert(i, "healthy", 32));
            assert!(
                start.elapsed() < SECOND,
                "healthy output stalled during the old generation's join"
            );
            rt.until(|i| upsert(i, "fault", 47));
            let elapsed = start.elapsed();
            println!("abandoned generation to successor (including debounce): {elapsed:?}");
            assert!((SECOND..3 * SECOND).contains(&elapsed));
            assert!(old.abandoned.load(Ordering::Acquire));
            assert!(old_dir.is_dir());
            fs::write(old_dir.join("abandoned"), []).unwrap();
            assert_eq!(generation_dirs(&root, "fault").len(), 2);
        }
        "dll" | "native-thread" | "ffi" => {
            rt.post("fault", "trigger");
            std::thread::sleep(3 * SECOND);
            panic!("expected an unhandled access violation");
        }
        "init" | "slow-init" => {
            if case == "slow-init" {
                // 收到回调的快照时 healthy 必已返回，磁盘上应只剩唯一未完成的入口。
                assert!(rt.routes.send(
                    "healthy",
                    PluginEvent::Presentation("main".into(), Some(Presentation::Expanded))
                ));
                rt.until(|i| upsert(i, "healthy", 32));
                assert_eq!(
                    fs::read(root.join("state/initializing.plugin")).unwrap(),
                    b"fault\n"
                );
            }
            // healthy 可以先发布；等 fault 自己结束进程，不能提前触发 Runtime 的正常卸载。
            rt.until(|_| false);
        }
        _ => panic!("unknown child case {case}"),
    }
}

fn healthy(root: &Path) {
    write_entry(
        &root.join("config/plugins"),
        "healthy.lua",
        "healthy",
        r#"
        island.on("presentation", function(_, p) if p == "expanded" then island.activity {priority=32} end end)
        island.activity {priority=31}
    "#,
    );
}

#[test]
fn a_hung_generation_is_abandoned_and_next_process_sweeps_its_shadow() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    healthy(&root.0);
    write_entry(
        &root.0.join("config/plugins"),
        "fault.lua",
        "fault",
        "island.on('trigger',function() while true do end end)",
    );
    assert_eq!(run_child(&root.0, "hang"), 0);
    let old = generation_dirs(&root.0, "fault");
    assert!(old.iter().any(|p| p.join("abandoned").exists()));
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "healthy", 31));
    assert!(old.iter().all(|p| !p.join("abandoned").exists()));
}

#[test]
fn safe_mode_attributes_a_faulting_native_background_thread_by_module() {
    check_recovery("dll");
}

#[test]
fn safe_mode_attributes_the_native_fixture_on_the_plugin_thread() {
    check_recovery("native-thread");
}

#[test]
fn safe_mode_attributes_a_luajit_ffi_access_violation_by_plugin_thread() {
    check_recovery("ffi");
}

#[test]
fn safe_mode_identifies_an_interrupted_top_level_initialization() {
    check_recovery("init");
}

#[test]
fn a_slow_initializer_does_not_leave_a_healthy_siblings_marker() {
    check_recovery("slow-init");
}

fn check_recovery(case: &str) {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    // Crash attribution must still find the actual shadow root through native loading.
    let root = fixture.0.join("插件 %TEMP%");
    healthy(&root);
    let plugin = root.join("config/plugins/fault");
    let body = match case {
        "dll" => {
            native_fixture::install(&plugin).unwrap();
            r#"local ffi = require "ffi"
                ffi.cdef "void fixture_av_background_thread(void);"
                local lib = ffi.load(island.native("island_native_fixture.dll"))
                island.on("trigger", function() lib.fixture_av_background_thread() end)"#
        }
        "native-thread" => {
            native_fixture::install(&plugin).unwrap();
            r#"local ffi = require "ffi"
                ffi.cdef "void fixture_av_current_thread(void);"
                local lib = ffi.load(island.native("island_native_fixture.dll"))
                island.on("trigger", function() lib.fixture_av_current_thread() end)"#
        }
        "ffi" => {
            r#"local ffi = require "ffi"
                island.on("trigger", function() ffi.cast("int*", 0)[0] = 1 end)"#
        }
        "slow-init" => {
            r#"local ffi = require "ffi"
                ffi.cdef "void Sleep(unsigned long); void ExitProcess(unsigned int);"
                ffi.C.Sleep(1700)
                ffi.C.ExitProcess(36)"#
        }
        _ => {
            r#"local ffi = require "ffi"
                ffi.cdef "void ExitProcess(unsigned int);"
                ffi.C.ExitProcess(36)"#
        }
    };
    write_entry(&plugin, "init.lua", "fault", body);
    let code = run_child(&root, case) as u32;
    println!("{case}: child exit 0x{code:08X}");
    assert_eq!(
        code,
        if case.ends_with("init") {
            36
        } else {
            0xc0000005
        }
    );
    if case.ends_with("init") {
        // 即使归因回归也只能让断言失败，不能让夹具在测试主进程里再次执行 ExitProcess。
        write_entry(&plugin, "init.lua", "fault", "");
    }
    let rt = Runtime::open(&root);
    let seen = rt.until(|i| upsert(i, "healthy", 31));
    assert!(
        seen.iter().any(|i| banner(i, &["Safe Mode", "fault"])),
        "{case}: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Configure(id,p) if &**id=="fault" && !p.enabled))
    );
    assert!(rt.routes.generation("fault").is_none());
    assert!(rt.routes.generation("healthy").is_some());
    write_entry(
        &plugin,
        "init.lua",
        "fault",
        "island.activity {priority=49}",
    );
    fs::write(root.join("config/config.toml"), "auto_hide_dock=true").unwrap();
    rt.until(|i| matches!(i, Input::AutoHideDock(true)));
    assert!(
        rt.routes.generation("fault").is_none(),
        "Safe Mode lasts for this session"
    );
    let healthy = rt.routes.generation("healthy").unwrap().handle;
    rt.host.as_ref().unwrap().reload_all();
    rt.until(|i| upsert(i, "healthy", 31));
    assert_ne!(rt.routes.generation("healthy").unwrap().handle, healthy);
    assert!(
        rt.routes.generation("fault").is_none(),
        "reloading healthy siblings must preserve Safe Mode"
    );
    drop(rt);
    let recovered = Runtime::open(&root);
    recovered.until(|i| upsert(i, "fault", 49));
}

#[test]
fn five_healthy_seconds_clear_the_marker_even_without_orderly_shutdown() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    healthy(&root.0);
    assert_eq!(run_child(&root.0, "healthy"), 37);
    let rt = Runtime::open(&root.0);
    let seen = rt.until(|i| upsert(i, "healthy", 31));
    assert!(!seen.iter().any(|i| banner(i, &["Safe Mode"])));
}

#[test]
fn non_exception_exit_after_startup_does_not_quarantine_the_last_healthy_sibling() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    healthy(&root.0);
    write_entry(
        &root.0.join("config/plugins"),
        "fault.lua",
        "fault",
        r#"local ffi = require "ffi"
           ffi.cdef "void ExitProcess(unsigned int);"
           island.on("halt", function() ffi.C.ExitProcess(38) end)"#,
    );
    assert_eq!(run_child(&root.0, "unattributed"), 38);
    assert_eq!(
        fs::read(root.0.join("state/initializing.plugin")).unwrap(),
        b"\n"
    );
    let rt = Runtime::open(&root.0);
    let seen = rt.until(|i| upsert(i, "healthy", 31));
    assert!(seen.iter().all(|i| !banner(i, &["Safe Mode"])));
}
