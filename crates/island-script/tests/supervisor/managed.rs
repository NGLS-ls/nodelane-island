use super::{
    Input, Runtime, SESSION, Temp, banner, entry_with_header, healthy, run_child, upsert,
    write_entry,
};
use island_core::prefs::PluginHealth;
use island_script::managed::{self, Mode, Record, Release, scan, uninstall};
use island_script::{PluginRouter, Supervisor};
use std::{fs, io, path::Path};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
    },
    core::Owned,
};

fn release(id: &str, major: u8) -> Release {
    Release {
        id: id.into(),
        version: format!("{major}.0.0"),
        key: "Key-A".into(),
        sha256: format!("{major:064x}"),
        source: "local".into(),
        manifest: format!("header.{id}.{major}"),
    }
}

fn install(root: &Path, package: &Release, mode: Mode, body: &str) {
    let text = entry_with_header(
        &package.id,
        "==Settings==\nn = { type='number', label='Value', default=3 }\n==/Settings==\n",
        body,
    )
    .replace("@version 1", &format!("@version {}", package.version));
    assert!(
        managed::install(root, package.clone(), mode, |dest| {
            fs::create_dir(dest)?;
            fs::write(dest.join("init.lua"), text)
        })
        .unwrap()
    );
}

fn record(root: &Path) -> Record {
    let [record] = scan(root).unwrap().try_into().unwrap();
    record
}

fn running(rt: &Runtime, root: &Path, release: &Release, priority: u8) {
    rt.until(|i| upsert(i, &release.id, priority));
    assert_eq!(record(root).current.as_ref(), Some(release));
    assert_eq!(
        rt.routes.plugin_spec(&release.id).unwrap().version,
        release.version
    );
}

fn blocked(event: HANDLE) -> String {
    format!(
        r#"
        local ffi = require "ffi"
        ffi.cdef "unsigned long WaitForSingleObject(void *, unsigned long);"
        island.activity {{priority=22}}
        assert(ffi.C.WaitForSingleObject(ffi.cast("void *", {}), 6000) == 0)
        "#,
        event.0 as usize
    )
}

#[test]
fn hot_reload_uses_the_installed_version_and_credentials_follow_the_key_across_sources() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let config = fixture.0.join("config");
    let local = config.join("plugins");
    write_entry(&local, "local.lua", "demo", "island.activity {priority=13}");
    let settings = "[plugins.demo.settings]\nn=41";
    fs::write(config.join("config.toml"), settings).unwrap();
    // 同一 ID 下没有登记的目录也不能复用或回收，即使名称恰好与首个目标相同。
    let unrelated = root.join("p-demo/v1.0.0-1/user.txt");
    fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
    fs::write(&unrelated, "preserve").unwrap();
    let a = release("demo", 1);
    install(
        &root,
        &a,
        Mode::Initial,
        "island.activity {priority=island.settings.n}",
    );
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 41);
    let host = rt.host.as_ref().unwrap();
    let original = rt.routes.plugin_spec("demo").unwrap();
    assert_eq!(host.diagnostics().rejected.len(), 1);
    assert_eq!(host.diagnostics().rejected[0].path, local.join("local.lua"));
    let mut b = release("demo", 2);
    b.source = "https://mirror.example/v3/index.json".into();
    // SAFETY: 测试持有事件，Lua 只在本次初始化期间借用其句柄。
    let event = unsafe { Owned::new(CreateEventW(None, true, false, None).unwrap()) };
    install(&root, &b, Mode::Manual, &blocked(*event));
    assert_eq!(record(&root).current.as_ref(), Some(&b));
    host.refresh_preferences();
    running(&rt, &root, &b, 22);
    rt.wait_for_scan();
    assert!(!original.source.exists());
    // SAFETY: 仅允许此代 Lua 顶层返回。
    unsafe { SetEvent(*event).unwrap() };
    assert_eq!(
        rt.routes.plugin_spec("demo").unwrap().origin,
        original.origin
    );
    let mut c = release("demo", 3);
    c.key = "key-a".into();
    install(
        &root,
        &c,
        Mode::Manual,
        "island.activity {priority=island.settings.n}",
    );
    host.refresh_preferences();
    running(&rt, &root, &c, 41);
    let switched = rt.routes.plugin_spec("demo").unwrap();
    assert_ne!(switched.origin, original.origin);
    assert!(uninstall(&root, "demo").unwrap());
    host.refresh_preferences();
    rt.until(|i| upsert(i, "demo", 13));
    rt.wait_for_scan();
    assert!(!switched.source.exists());
    assert_eq!(fs::read_to_string(&unrelated).unwrap(), "preserve");
    assert!(
        rt.routes
            .plugin_spec("demo")
            .unwrap()
            .origin
            .starts_with("Island-file-")
    );
    drop(rt);
    let removed = record(&root);
    assert!(removed.current.is_none());
    assert!(!managed::install(&root, a, Mode::Initial, |_| panic!("卸载后不得复装")).unwrap());
    let rt = Runtime::open(&fixture.0);
    rt.until(|i| upsert(i, "demo", 13));
    assert_eq!(
        fs::read_to_string(config.join("config.toml")).unwrap(),
        settings
    );
}

#[test]
fn update_keeps_the_new_version_and_its_initialization_error() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    let b = release("demo", 2);
    let rt = Runtime::open(&fixture.0);
    rt.wait_for_scan();
    install(&root, &a, Mode::Manual, "island.activity {priority=11}");
    rt.host.as_ref().unwrap().refresh_preferences();
    running(&rt, &root, &a, 11);
    let original = rt.routes.plugin_spec("demo").unwrap();
    install(&root, &b, Mode::Manual, "error('bad top level')");
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| banner(i, &["demo", "启动失败"]));
    rt.wait_for_scan();
    assert!(!original.source.exists());
    assert_eq!(record(&root).current.as_ref(), Some(&b));
    let snapshot = rt.routes.diagnostics();
    let plugin = snapshot.plugin("demo").unwrap();
    assert_eq!(plugin.spec.version, b.version);
    assert!(
        matches!(&plugin.health, PluginHealth::Fatal {error} if error.contains("bad top level"))
    );
    let fix = release("demo", 3);
    install(&root, &fix, Mode::Manual, "island.activity {priority=21}");
    rt.host.as_ref().unwrap().refresh_preferences();
    running(&rt, &root, &fix, 21);
}

#[test]
fn a_damaged_index_cannot_retire_the_current_entry_or_trigger_a_fresh_install() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    install(&root, &a, Mode::Initial, "island.activity {priority=11}");
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 11);
    drop(rt);

    install(&root, &a, Mode::Manual, "island.activity {priority=22}");
    let path = root.join("index.toml");
    let mut index: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let demo = &mut index["records"]["demo"];
    demo["retired"][0][0] = demo["revision"].clone();
    let damaged = toml::to_string(&index).unwrap();
    fs::write(&path, &damaged).unwrap();
    assert_eq!(scan(&root).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(managed::install(&root, a, Mode::Initial, |_| panic!("索引损坏不能复装")).is_err());
    let rt = Runtime::open(&fixture.0);
    rt.wait_for_scan();
    assert!(rt.routes.diagnostics().config_error.is_some());
    assert!(rt.routes.generation("demo").is_none());
    assert_eq!(fs::read_to_string(path).unwrap(), damaged);
}

#[test]
fn failed_extraction_or_index_write_preserves_the_running_version() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    let b = release("demo", 2);
    install(&root, &a, Mode::Initial, "island.activity {priority=11}");
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 11);
    let handle = rt.routes.generation("demo").unwrap().handle;
    let index = root.join("index.toml");
    let before = fs::read(&index).unwrap();
    assert!(
        managed::install(&root, b.clone(), Mode::Manual, |dest| {
            fs::create_dir(dest)?;
            fs::write(dest.join("init.lua"), "partial")?;
            Err(io::Error::other("interrupted extraction"))
        })
        .is_err()
    );
    assert_eq!(fs::read(&index).unwrap(), before);
    // 保持可读但禁止原子替换，验证写入失败时也没有换代。
    let lock = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&index)
        .unwrap();
    assert!(
        managed::install(&root, b, Mode::Manual, |dest| {
            fs::create_dir(dest)?;
            fs::write(
                dest.join("init.lua"),
                super::entry("demo", "").replace("@version 1", "@version 2.0.0"),
            )
        })
        .is_err()
    );
    assert_eq!(fs::read(&index).unwrap(), before);
    drop(lock);
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| matches!(i, Input::Configure(id, _) if &**id == "demo"));
    assert_eq!(record(&root).current, Some(a));
    assert_eq!(rt.routes.generation("demo").unwrap().handle, handle);
    assert_eq!(fs::read_dir(root.join("p-demo")).unwrap().count(), 1);
}

#[test]
fn a_superseded_package_cannot_enter_lua_during_handoff() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    let b = release("demo", 2);
    // SAFETY: 事件由本测试持有到所有代次退出。
    let (resume, executed) = unsafe {
        (
            Owned::new(CreateEventW(None, true, false, None).unwrap()),
            Owned::new(CreateEventW(None, true, false, None).unwrap()),
        )
    };
    install(
        &root,
        &a,
        Mode::Initial,
        &format!(
            r#"
        local ffi = require "ffi"
        ffi.cdef "unsigned long WaitForSingleObject(void *, unsigned long);"
        island.on('unload', function() ffi.C.WaitForSingleObject(ffi.cast("void *", {}), 3000) end)
        island.activity {{priority=11}}
    "#,
            resume.0 as usize
        ),
    );
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 11);
    install(
        &root,
        &b,
        Mode::Manual,
        &format!(
            r#"
        local ffi = require "ffi"
        ffi.cdef "int SetEvent(void *);"
        ffi.C.SetEvent(ffi.cast("void *", {}))
    "#,
            executed.0 as usize
        ),
    );
    let refresh = rt.host.as_ref().unwrap().refresher();
    refresh();
    rt.until(|i| matches!(i, Input::Reload(id) if &**id == "demo"));
    let c = release("demo", 3);
    install(&root, &c, Mode::Manual, "island.activity {priority=33}");
    refresh();
    // SAFETY: 放行旧代卸载，等待 Supervisor 使用最新入口。
    unsafe { SetEvent(*resume).unwrap() };
    running(&rt, &root, &c, 33);
    // SAFETY: 只检查新包是否曾执行到顶层，不等待事件。
    let observed = unsafe { WaitForSingleObject(*executed, 0) };
    assert_eq!(observed, windows::Win32::Foundation::WAIT_TIMEOUT);
}

#[test]
fn failed_shadow_preparation_stops_the_old_vm_and_preserves_other_plugins() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("alpha", 1);
    let other = release("other", 1);
    install(
        &root,
        &other,
        Mode::Initial,
        "island.activity {priority=12}",
    );
    install(&root, &a, Mode::Initial, "island.activity {priority=11}");
    let rt = Runtime::open(&fixture.0);
    rt.until_upserts(&[("alpha", 11), ("other", 12)]);
    let sibling = rt.routes.generation("other").unwrap().handle;
    let mut b = release("alpha", 2);
    b.key = "replacement".into();
    assert!(
        managed::install(&root, b.clone(), Mode::Manual, |dest| {
            fs::create_dir(dest)?;
            fs::write(
                dest.join("init.lua"),
                super::entry("alpha", "").replace("@version 1", "@version 2.0.0"),
            )?;
            fs::write(dest.join("broken.dll"), b"not a DLL")
        })
        .unwrap()
    );
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| banner(i, &["alpha", "启动失败"]));
    rt.wait_for_scan();
    let records = scan(&root).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].current.as_ref(), Some(&b));
    assert_eq!(records[1].current.as_ref(), Some(&other));
    assert!(rt.routes.generation("alpha").is_none());
    let snapshot = rt.routes.diagnostics();
    let failed = snapshot.plugin("alpha").unwrap();
    assert_eq!(failed.spec.version, b.version);
    assert!(matches!(failed.health, PluginHealth::Fatal { .. }));
    assert_eq!(rt.routes.generation("other").unwrap().handle, sibling);
}

#[test]
fn initialization_errors_are_diagnostics_and_uninstall_removes_the_entry() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    install(&root, &a, Mode::Initial, "require 'missing_dependency'");
    let rt = Runtime::open(&fixture.0);
    rt.until(|i| banner(i, &["demo", "启动失败"]));
    assert_eq!(record(&root).current, Some(a));
    assert!(
        matches!(&rt.routes.diagnostics().plugin("demo").unwrap().health,
        PluginHealth::Fatal { error } if error.contains("missing_dependency"))
    );
    assert!(uninstall(&root, "demo").unwrap());
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| matches!(i, Input::Unload(id) if &**id == "demo"));
    rt.wait_for_scan();
    assert!(rt.routes.plugin_spec("demo").is_none());
}

#[test]
fn disabled_and_safe_mode_entries_wait_for_user_enable_and_release() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let config = fixture.0.join("config/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "plugins.demo.enabled=false").unwrap();
    fs::create_dir(fixture.0.join("state")).unwrap();
    fs::write(fixture.0.join("state/initializing.plugin"), "demo\n").unwrap();
    let a = release("demo", 1);
    install(&root, &a, Mode::Initial, "island.activity {priority=48}");
    let rt = Runtime::open(&fixture.0);
    let host = rt.host.as_ref().unwrap();
    let disabled =
        |i: &Input| matches!(i, Input::Configure(id, policy) if &**id == "demo" && !policy.enabled);
    rt.until(disabled);
    assert!(!host.clear_safe_mode_and_reload("demo"));
    let b = release("demo", 2);
    install(&root, &b, Mode::Manual, "island.activity {priority=49}");
    host.refresh_preferences();
    rt.until(disabled);
    rt.wait_for_scan();
    assert_eq!(rt.routes.plugin_spec("demo").unwrap().version, b.version);
    assert!(rt.routes.generation("demo").is_none());
    fs::write(&config, "plugins.demo.enabled=true").unwrap();
    host.refresh_preferences();
    rt.until(disabled);
    rt.wait_for_scan();
    assert!(rt.routes.generation("demo").is_none());
    assert_eq!(record(&root).current.as_ref(), Some(&b));
    assert!(host.clear_safe_mode_and_reload("demo"));
    running(&rt, &root, &b, 49);
}

#[test]
fn safe_mode_isolates_the_installed_version_after_an_initialization_crash() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("fault", 1);
    let b = release("fault", 2);
    install(&root, &a, Mode::Initial, "island.activity {priority=19}");
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 19);
    drop(rt);
    healthy(&fixture.0);
    install(
        &root,
        &b,
        Mode::Manual,
        r#"
        if os.getenv("ISLAND_SUPERVISOR_CASE") == "init" then
            local ffi = require "ffi"
            ffi.cdef "void ExitProcess(unsigned int);"
            ffi.C.ExitProcess(36)
        end
        island.activity {priority=20}
    "#,
    );
    assert_eq!(run_child(&fixture.0, "init"), 36);
    assert_eq!(record(&root).current.as_ref(), Some(&b));
    let rt = Runtime::open(&fixture.0);
    let inputs = rt.until(|i| upsert(i, "healthy", 31));
    assert!(inputs.iter().any(|i| banner(i, &["Safe Mode", "fault"])));
    assert!(rt.routes.generation("fault").is_none());
    assert_eq!(rt.routes.plugin_spec("fault").unwrap().version, b.version);
    assert!(
        rt.host
            .as_ref()
            .unwrap()
            .clear_safe_mode_and_reload("fault")
    );
    running(&rt, &root, &b, 20);
}

#[test]
fn watchdog_reports_a_slow_initializer_without_changing_the_installed_version() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let a = release("demo", 1);
    let b = release("demo", 2);
    install(&root, &a, Mode::Initial, "island.activity {priority=11}");
    let rt = Runtime::open(&fixture.0);
    running(&rt, &root, &a, 11);
    install(
        &root,
        &b,
        Mode::Manual,
        r#"
        local ffi = require "ffi"
        ffi.cdef "void Sleep(unsigned long);"
        ffi.C.Sleep(2300)
        island.activity {priority=22}
    "#,
    );
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| banner(i, &["demo", "未返回消息泵"]));
    running(&rt, &root, &b, 22);
}

#[test]
fn installed_uses_records_only_and_development_watches_the_requested_directory() {
    use std::{env, process::Command, sync::mpsc};
    const CHILD: &str = "ISLAND_MANAGED_DESKTOP_FIXTURE";
    let Some(dir) = env::var_os(CHILD) else {
        // 子进程独占临时 exe、Roaming 和 Local；测试不能改全进程环境或真实安装。
        let fixture = Temp::new();
        let exe = fixture.0.join("fixture.exe");
        fs::copy(env::current_exe().unwrap(), &exe).unwrap();
        let status = Command::new(exe)
            .args(["--exact", "managed::installed_uses_records_only_and_development_watches_the_requested_directory"])
            .env(CHILD, &fixture.0)
            .env("APPDATA", fixture.0.join("Roaming"))
            .env("LOCALAPPDATA", fixture.0.join("Local"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let dir = Path::new(&dir);
    let config = dir.join("Roaming/Island");
    let root = dir.join("Local/Island/packages");
    assert_eq!(env::var_os("APPDATA").unwrap(), dir.join("Roaming"));
    assert_eq!(env::current_exe().unwrap().parent(), Some(dir));
    assert_eq!(island_script::managed::root().unwrap(), root);
    let default = config.join("plugins");
    let extra = config.join("extra");
    let dev = dir.join("dev");
    for (path, id) in [
        (dir.join("plugins"), "bundled"),
        (default.clone(), "legacy"),
        (extra, "extra"),
        (dev.clone(), "dev"),
    ] {
        write_entry(&path, "test.lua", id, "island.activity {priority=17}");
    }
    write_entry(&dev, "duplicate.lua", "demo", "error('duplicate')");
    // 放入有效的孤立记录及对应版本目录，缺少索引登记时一律忽略。
    let unregistered = dir.join("unregistered");
    install(
        &unregistered,
        &release("orphan", 1),
        Mode::Initial,
        "island.activity {priority=99}",
    );
    fs::create_dir_all(&root).unwrap();
    let dropped = root.join("p-orphan.toml");
    fs::write(&dropped, toml::to_string(&record(&unregistered)).unwrap()).unwrap();
    fs::rename(unregistered.join("p-orphan"), root.join("p-orphan")).unwrap();
    assert!(scan(&root).unwrap().is_empty());
    let file = config.join("config.toml");
    fs::write(&file, "plugin_dirs = ['extra']").unwrap();
    let a = release("demo", 1);
    install(&root, &a, Mode::Initial, "island.activity {priority=31}");
    let open = |development: Option<&Path>| {
        let routes = PluginRouter::default();
        let (tx, rx) = mpsc::channel();
        let send = move |input| tx.send(input).is_ok();
        let host = match development {
            Some(dev) => Supervisor::development(routes.clone(), dev.into(), send),
            None => Supervisor::installed(routes.clone(), send),
        }
        .unwrap();
        Runtime {
            host: Some(host),
            routes,
            rx,
        }
    };
    let rt = open(None);
    running(&rt, &root, &a, 31);
    let snapshot = rt.routes.diagnostics();
    assert_eq!(snapshot.plugins.len(), 1);
    assert!(snapshot.rejected.is_empty());
    assert!(!default.join(".island").exists() && !default.join(".luarc.json").exists());
    fs::write(&file, "plugin_dirs = 7\nauto_hide_dock=true").unwrap();
    rt.until(|i| matches!(i, Input::AutoHideDock(true)));
    let b = release("demo", 2);
    install(&root, &b, Mode::Manual, "island.activity {priority=32}");
    let refresh = rt.host.as_ref().unwrap().refresher();
    std::thread::spawn(refresh).join().unwrap();
    running(&rt, &root, &b, 32);
    assert_eq!(rt.routes.diagnostics().plugins.len(), 1);
    drop(rt);
    assert!(dropped.is_file() && root.join("p-orphan/v1.0.0-1/init.lua").is_file());
    assert!(default.join("test.lua").exists());
    if cfg!(any(debug_assertions, feature = "dev-tools")) {
        let rt = open(Some(&dev));
        rt.until_upserts(&[("demo", 32), ("dev", 17)]);
        assert_eq!(rt.routes.diagnostics().plugins.len(), 2);
        assert_eq!(
            rt.routes.diagnostics().rejected[0].path,
            dev.join("duplicate.lua")
        );
        write_entry(&dev, "test.lua", "dev", "island.activity {priority=23}");
        rt.until(|i| upsert(i, "dev", 23));
        drop(rt);
        fs::write(&file, "plugin_dirs = ['extra']").unwrap();
        let rt = open(Some(&default));
        // 即使显式选择原默认目录，也不附带加载旧 plugin_dirs 指向的目录。
        rt.until_upserts(&[("demo", 32), ("legacy", 17)]);
        let snapshot = rt.routes.diagnostics();
        assert_eq!(snapshot.plugins.len(), 2);
        assert!(!default.join(".island").exists() && !default.join(".luarc.json").exists());
    } else {
        assert!(matches!(
            Supervisor::development(PluginRouter::default(), dev, |_| true),
            Err(e) if e.kind() == io::ErrorKind::Unsupported
        ));
    }
}

#[test]
fn local_plugins_load_hot_reload_and_yield_to_managed_packages() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Temp::new();
    let root = fixture.0.join("packages");
    let config = fixture.0.join("config/config.toml");
    let locals = fixture.0.join("locals");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::create_dir_all(&locals).unwrap();

    // 单文件本地插件
    let single = locals.join("single.lua");
    write_entry(
        &locals,
        "single.lua",
        "local-single",
        "island.activity {priority=21}",
    );

    // 目录本地插件（含辅助 Lua 模块）
    let dir_plugin = locals.join("dir-plugin");
    fs::create_dir_all(&dir_plugin).unwrap();
    fs::write(dir_plugin.join("helper.lua"), "return 33\n").unwrap();
    fs::write(
        dir_plugin.join("init.lua"),
        entry_with_header(
            "local-dir",
            "",
            "local p = require('helper'); island.activity {priority=p}",
        ),
    )
    .unwrap();

    // 与受管插件冲突的本地插件
    let conflict = locals.join("conflict.lua");
    write_entry(
        &locals,
        "conflict.lua",
        "demo",
        "island.activity {priority=13}",
    );

    // 非法项：相对路径、受管目录内、缺少 init.lua、坏 Header
    let empty_dir = locals.join("empty-dir");
    fs::create_dir_all(&empty_dir).unwrap();
    let bad = locals.join("bad.lua");
    fs::write(&bad, "--[[bad]]").unwrap();
    let managed = release("demo", 1);
    install(
        &root,
        &managed,
        Mode::Initial,
        "island.activity {priority=44}",
    );

    let toml_path = |p: &Path| toml::Value::String(p.to_string_lossy().into_owned()).to_string();
    let write_cfg = |entries: &[String]| {
        fs::write(
            &config,
            format!(
                "auto_hide_dock = true\nlocal_plugins = [{}]\n",
                entries.join(", ")
            ),
        )
        .unwrap();
    };
    let inside_packages = root.join("p-demo/v1.0.0-1");
    write_cfg(&[
        toml_path(&single),
        toml_path(&dir_plugin),
        toml_path(&conflict),
        "\"relative.lua\"".into(),
        toml_path(&inside_packages),
        toml_path(&empty_dir),
        toml_path(&bad),
    ]);

    let rt = Runtime::open(&fixture.0);
    rt.until_upserts(&[("local-single", 21), ("local-dir", 33), ("demo", 44)]);
    let snap = rt.routes.diagnostics();
    assert!(snap.globals.auto_hide_dock);
    assert_eq!(snap.globals.local_plugins_error_line, None);
    assert_eq!(snap.plugins.len(), 3);
    assert!(
        rt.routes
            .plugin_spec("local-single")
            .unwrap()
            .origin
            .starts_with("Island-file-")
    );
    assert!(rt.routes.plugin_spec("local-dir").unwrap().directory_plugin);
    assert!(
        rt.routes
            .plugin_spec("demo")
            .unwrap()
            .origin
            .starts_with("Island-key-")
    );
    assert!(snap.rejected.iter().any(|r| r.path == conflict));
    assert!(
        snap.rejected
            .iter()
            .any(|r| r.path == Path::new("relative.lua"))
    );
    assert!(snap.rejected.iter().any(|r| r.path == inside_packages));
    assert!(snap.rejected.iter().any(|r| r.path == empty_dir));
    assert!(snap.rejected.iter().any(|r| r.path == bad));

    // 单文件热重载
    write_entry(
        &locals,
        "single.lua",
        "local-single",
        "island.activity {priority=29}",
    );
    rt.until(|i| upsert(i, "local-single", 29));

    // 目录插件辅助模块热重载
    fs::write(dir_plugin.join("helper.lua"), "return 37\n").unwrap();
    rt.until(|i| upsert(i, "local-dir", 37));

    // 卸载受管插件后，同 ID 本地插件接管
    assert!(uninstall(&root, "demo").unwrap());
    rt.host.as_ref().unwrap().refresh_preferences();
    rt.until(|i| upsert(i, "demo", 13));
    assert!(
        rt.routes
            .plugin_spec("demo")
            .unwrap()
            .origin
            .starts_with("Island-file-")
    );

    // local_plugins 类型错误不影响已加载插件与全局设置
    fs::write(&config, "auto_hide_dock = false\nlocal_plugins = 7\n").unwrap();
    rt.until(|i| matches!(i, Input::AutoHideDock(false)));
    rt.wait_for_scan();
    assert_eq!(
        rt.routes.diagnostics().globals.local_plugins_error_line,
        Some(2)
    );
    assert!(rt.routes.plugin_spec("local-single").is_none());
    // 源码文件绝不被宿主删除
    assert!(single.is_file() && dir_plugin.join("init.lua").is_file());
}
