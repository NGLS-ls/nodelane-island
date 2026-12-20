use super::{Runtime, SESSION, Temp, generation_dirs, native_fixture, upsert, write_entry};
use island_core::stage::Input;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::Duration,
};

const DEP: &str = "island_native_dep.dll";
const PLUGIN: &str = r#"
    local module = require "island_native_fixture"
    island.activity {priority = module.next()}
"#;

// The original imported DLL returns 1 on its first call. Build a replacement with
// the same export outside the watched directory so only copying the DLL is a save.
fn rebuild_dependency(root: &Path) -> PathBuf {
    let source = root.join("island_native_dep.rs");
    fs::write(
        &source,
        r#"
        // SAFETY: The fixture imports this symbol with the same C calling convention.
        #[unsafe(no_mangle)]
        pub extern "C" fn fixture_dep_next() -> u32 { 42 }
    "#,
    )
    .unwrap();
    let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args([
            "--edition=2024",
            "--crate-type=cdylib",
            "--target",
            "x86_64-pc-windows-msvc",
            "--out-dir",
        ])
        .arg(root)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    root.join(DEP)
}

#[test]
fn dll_rebuilt_during_invalid_configuration_is_reloaded_on_recovery() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let config = root.0.join("config/config.toml");
    let plugins = root.0.join("config/plugins");
    let native = plugins.join("native");
    native_fixture::install(&native).unwrap();
    write_entry(&native, "init.lua", "native", PLUGIN);
    write_entry(
        &plugins,
        "untouched.lua",
        "untouched",
        "island.activity {priority=15}",
    );
    let valid = "auto_hide_dock = false";
    fs::write(&config, valid).unwrap();
    let rt = Runtime::open(&root.0);
    // 活动首帧可早于入口返回，收齐两代初始化后的快捷键目录再检查静默期。
    let initial = rt.until_upserts(&[("native", 1), ("untouched", 15)]);
    let mut pending = vec!["native", "untouched"];
    let mut ready = |i: &Input| {
        if let Input::Commands(id, _, _) = i {
            pending.retain(|plugin| *plugin != id.as_ref());
        }
        pending.is_empty()
    };
    if !initial.iter().any(&mut ready) {
        rt.until(ready);
    }
    let generation = |id| rt.routes.generation(id).unwrap().handle;
    let old = generation("native");
    let untouched = generation("untouched");

    fs::write(&config, "[").unwrap();
    fs::copy(rebuild_dependency(&root.0), native.join(DEP)).unwrap();
    // Keep the invalid TOML across separate debounce windows. A later failed scan
    // containing only a configuration edit must keep the earlier DLL edit as well.
    let quiet = || {
        assert!(matches!(
            rt.rx.recv_timeout(Duration::from_millis(600)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ))
    };
    quiet();
    fs::write(&config, "[plugins.").unwrap();
    quiet();
    assert_eq!(generation("native"), old);

    fs::write(&config, valid).unwrap();
    let seen = rt.until(|i| upsert(i, "native", 42));
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "native"))
    );
    let current = generation("native");
    assert_ne!(current, old);
    assert_eq!(generation("untouched"), untouched);

    // 未换代的策略按发现顺序发出；若重复消费 DLL 编辑，native 会推迟到批量交接时才配置。
    fs::write(&config, "auto_hide_dock = true").unwrap();
    rt.until(|i| matches!(i, Input::AutoHideDock(true)));
    let seen = rt.until(|i| matches!(i, Input::Configure(id, _) if &**id == "untouched"));
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Configure(id, _) if &**id == "native"))
    );
    assert_eq!(generation("native"), current);
}

#[test]
fn single_file_plugin_reloads_for_a_sibling_dll_and_ignores_dot_dll() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    native_fixture::install(&plugins).unwrap();
    let dot = plugins.join(".dot.dll");
    write_entry(&plugins, "single.lua", "single", PLUGIN);
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "single", 1));
    let rebuilt = rebuild_dependency(&root.0);
    write_entry(
        &plugins,
        "witness/init.lua",
        "witness",
        "island.activity {priority=15}",
    );
    rt.until(|i| upsert(i, "witness", 15));
    let old = rt.routes.generation("single").unwrap().handle;

    fs::copy(plugins.join(DEP), &dot).unwrap();
    fs::copy(&rebuilt, dot).unwrap();
    // This later edit on the same parent watch acknowledges the scan, even when
    // no Stage input is produced for the single-file plugin.
    write_entry(
        &plugins,
        "witness/init.lua",
        "witness",
        "island.activity {priority=16}",
    );
    let seen = rt.until(|i| upsert(i, "witness", 16));
    assert!(
        !seen
            .iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "single"))
    );
    assert_eq!(rt.routes.generation("single").unwrap().handle, old);

    fs::copy(&rebuilt, plugins.join(DEP)).unwrap();
    let seen = rt.until(|i| upsert(i, "single", 42));
    assert!(
        seen.iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "single"))
    );
    assert_ne!(rt.routes.generation("single").unwrap().handle, old);
    rt.wait_for_scan();
    let [shadow]: [PathBuf; 1] = generation_dirs(&root.0, "single").try_into().unwrap();
    assert!(!shadow.join(".dot.dll").exists());
}

#[test]
fn directory_timestamp_writes_preserve_the_generation_until_a_subdirectory_moves() {
    use std::{os::windows::fs::OpenOptionsExt, time::SystemTime};
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};

    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    let assets = plugins.join("sample/assets");
    fs::create_dir_all(&assets).unwrap();
    write_entry(
        &plugins,
        "sample/init.lua",
        "sample",
        "island.activity {priority=11}",
    );
    let rt = Runtime::open(&root.0);
    rt.until(|i| upsert(i, "sample", 11));
    let generation = || rt.routes.generation("sample").unwrap().handle;
    let before = generation();

    fs::write(assets.join("state.tmp"), b"{}").unwrap();
    fs::rename(assets.join("state.tmp"), assets.join("state.json")).unwrap();
    // Make the NTFS last-write notification explicit even on a cached volume.
    fs::File::options()
        .access_mode(FILE_WRITE_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&assets)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    write_entry(
        &plugins,
        "witness.lua",
        "witness",
        "island.activity {priority=15}",
    );
    let seen = rt.until(|i| upsert(i, "witness", 15));
    assert!(
        !seen
            .iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "sample"))
    );
    assert_eq!(generation(), before);

    fs::rename(&assets, assets.with_file_name("archive")).unwrap();
    rt.until(|i| upsert(i, "sample", 11));
    assert_ne!(generation(), before);
}
