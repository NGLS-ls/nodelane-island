use super::*;
use crate::runtime_state::{load_priorities, priorities_path, save_priorities};
use std::{
    io::Read,
    os::windows::fs::OpenOptionsExt,
    sync::{Arc, Barrier, atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<Self> {
        static ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "Island preferences {}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn int(n: i64) -> Value {
    Value::Integer(n)
}

fn set_number(key: &str, n: i64) -> ConfigEdit {
    ConfigEdit::setting("meter", key, &int(0), Some(&int(n)))
}

#[test]
fn change_preserves_original_bytes_including_bom_mixed_eol_and_final_line() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let original = concat!(
        "\u{feff}# 手工配置\r\n",
        "a.x = 0xA\r\nspare='x'\na.y= 0b11\r\n",
        "['plugins' . 'meter'.settings]  # 自定义值\r\n",
        " 'a.b'   = 0x10   # 数值\r\n",
        "message = '''\n# 这是字符串里的数据\r\n[keep]\n'''\r\n",
        "\r\n[ plugins . 'sibling' ] # 保留整段\npriority=+70 # 无末行换行"
    );
    fs::write(&path, original)?;
    assert!(!write_setting(
        &path,
        "meter",
        "a.b",
        &int(10),
        Some(&int(16))
    )?);
    assert_eq!(fs::read_to_string(&path)?, original);
    assert!(write_setting(
        &path,
        "meter",
        "a.b",
        &int(10),
        Some(&int(17))
    )?);
    assert_eq!(fs::read_to_string(&path)?, original.replace("0x10", "17"));
    Ok(())
}

#[test]
fn reset_keeps_comments_and_blank_lines_but_prunes_only_newly_empty_tables() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let original = concat!(
        "# 首行\r\n[plugins]  # 所有插件\r\n",
        "\r\n[plugins.meter] # 插件说明\r\n",
        "# Settings 说明\r\n[plugins.meter.settings] # 参数说明\r\n",
        "\r\n# 账号说明\r\naccounts = [\r\n",
        "    { name = 'not # a comment', token_slot='cred-1' }, # 第一个账号\r\n",
        "\r\n    # 第二个账号\r\n    { name = 'example' },\r\n] # 整个集合\r\n",
        "\r\n[unused] # 原有空表"
    );
    fs::write(&path, original)?;
    let empty = Value::Array(vec![]);
    assert!(write_setting(
        &path,
        "meter",
        "accounts",
        &empty,
        Some(&empty)
    )?);
    let got = fs::read_to_string(&path)?;
    let expected = concat!(
        "# 首行\r\n# 所有插件\r\n\r\n# 插件说明\r\n# Settings 说明\r\n# 参数说明\r\n",
        "\r\n# 账号说明\r\n # 第一个账号\r\n\r\n    # 第二个账号\r\n# 整个集合\r\n\r\n[unused] # 原有空表"
    );
    assert_eq!(got, expected);
    assert!(!write_setting(&path, "meter", "accounts", &empty, None)?);
    let missing = f.0.join("missing/config.toml");
    assert!(!write_setting(&missing, "meter", "accounts", &empty, None)?);
    assert!(!missing.parent().unwrap().exists());
    Ok(())
}

#[test]
fn host_plugin_channel_and_priority_batch_uses_literal_keys_and_header_defaults() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let original = "[plugins.left]\r\npriority = 90 # keep\r\n[plugins.right]\r\npriority = 70\r\n";
    fs::write(&path, original)?;
    let edits = [
        ConfigEdit::new(&["auto_hide_dock"], Some(&false.into()), Some(&true.into())),
        ConfigEdit::new(
            &["plugins", "moved", "priority"],
            Some(&int(50)),
            Some(&int(80)),
        ),
        ConfigEdit::new(
            &["plugins", "moved", "enabled"],
            Some(&true.into()),
            Some(&false.into()),
        ),
        ConfigEdit::new(
            &["plugins", "moved", "channels", "bat.\"low", "level"],
            Some(&"banner".into()),
            Some(&"prominent".into()),
        ),
        ConfigEdit::new(
            &[
                "plugins",
                "moved",
                "channels",
                "bat.\"low",
                "break_fullscreen",
            ],
            Some(&false.into()),
            Some(&true.into()),
        ),
    ];
    assert!(write_config(&path, &edits)?);
    let text = fs::read_to_string(&path)?;
    assert!(text.contains(original));
    assert!(!text.replace("\r\n", "").contains('\n'));
    let data: Table = text.parse()?;
    let moved = &data["plugins"]["moved"];
    assert_eq!(moved["priority"], int(80));
    assert_eq!(moved["enabled"], false.into());
    assert_eq!(moved["channels"]["bat.\"low"]["level"], "prominent".into());
    assert_eq!(data["auto_hide_dock"], true.into());
    assert!(!write_config(&path, &edits)?);
    let resets: Vec<_> = edits
        .into_iter()
        .map(|mut e| {
            e.value = None;
            e
        })
        .collect();
    assert!(write_config(&path, &resets)?);
    assert_eq!(fs::read_to_string(&path)?, original);
    let priority = ["plugins", "moved", "priority"];
    assert!(write_config(
        &path,
        &[ConfigEdit::new(&priority, None, Some(&int(50)))]
    )?);
    assert!(write_config(
        &path,
        &[ConfigEdit::new(&priority, Some(&int(50)), Some(&int(50)))]
    )?);
    assert_eq!(fs::read_to_string(&path)?, original);
    Ok(())
}

#[test]
fn syntax_and_shape_errors_protect_whole_file_and_unlock_after_repair() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let bad = "\u{feff}# 设置\r\n[plugins.meter.settings]\r\nlow = ???\r\n";
    fs::write(&path, bad)?;
    let err = write_setting(&path, "meter", "low", &int(20), None).unwrap_err();
    assert_eq!(err.downcast_ref::<SyntaxError>().unwrap().line, 3);
    assert_eq!(fs::read_to_string(&path)?, bad);
    let bad_encoding = b"ok = true\r\nbad = '\xff'";
    fs::write(&path, bad_encoding)?;
    let err = write_config(&path, &[set_number("low", 15)]).unwrap_err();
    assert_eq!(err.downcast_ref::<SyntaxError>().unwrap().line, 2);
    assert_eq!(fs::read(&path)?, bad_encoding);
    fs::write(&path, "plugins = false")?;
    assert!(
        write_config(
            &path,
            &[
                ConfigEdit::new(&["auto_hide_dock"], Some(&false.into()), Some(&true.into())),
                set_number("low", 15)
            ]
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(&path)?, "plugins = false");
    fs::write(&path, "# 修复\r\n")?;
    write_config(&path, &[set_number("low", 15)])?;
    assert_eq!(
        fs::read_to_string(path)?,
        "# 修复\r\n[plugins.meter.settings]\r\nlow = 15\r\n"
    );
    Ok(())
}

#[test]
fn writing_an_effective_custom_table_keeps_unchanged_descendants_inherited() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = fixture.config();
    let default = Value::Table("nested = { limit=5, enabled=true }\nowner='defaults'".parse()?);
    let mut effective = default.clone();
    effective["nested"]["limit"] = int(7);
    fs::write(&file, "# owned by the user\n")?;
    assert!(write_setting(
        &file,
        "quota",
        "rules",
        &default,
        Some(&effective)
    )?);
    let saved: Table = fs::read_to_string(&file)?.parse()?;
    let expected: Table = "nested.limit=7".parse()?;
    assert_eq!(
        saved["plugins"]["quota"]["settings"]["rules"],
        Value::Table(expected)
    );
    assert!(write_setting(
        &file,
        "quota",
        "rules",
        &default,
        Some(&default)
    )?);
    assert!(fs::read_to_string(file)?.contains("# owned by the user"));
    Ok(())
}

#[test]
fn structured_accounts_keep_nested_table_arrays_and_unrelated_sections_in_place() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let original = concat!(
        "[[plugins.meter.settings.accounts]] # first\n",
        "name = 'a'\nenabled = true # toggle\nsecret_slot='a-key'\n",
        "[plugins.meter.settings.accounts.endpoint]\nurl='https://a.invalid'\n",
        "[[plugins.meter.settings.accounts.tags]]\nname='personal' # first tag\n",
        "[plugins.other]\npriority=+82  # untouched\n",
        "[[plugins.meter.settings.accounts]] # second\nname='b'\n",
        "[unrelated]\nx=1 # tail"
    );
    fs::write(&path, original)?;
    let data: Table = original.parse()?;
    let mut accounts = data["plugins"]["meter"]["settings"]["accounts"].clone();
    let default = Value::Array(Vec::new());
    accounts[0]["enabled"] = false.into();
    assert!(write_setting(
        &path,
        "meter",
        "accounts",
        &default,
        Some(&accounts)
    )?);
    assert_eq!(
        fs::read_to_string(&path)?,
        original.replace("= true", "= false")
    );
    let rows = accounts.as_array_mut().unwrap();
    let mut third = rows[1].clone();
    third["name"] = "c".into();
    rows.insert(1, third);
    rows[0]["tags"]
        .as_array_mut()
        .unwrap()
        .push(Value::Table(Table::from_iter([(
            "name".into(),
            "work".into(),
        )])));
    write_setting(&path, "meter", "accounts", &default, Some(&accounts))?;
    let edited = fs::read_to_string(&path)?;
    assert!(edited.contains("[plugins.other]\npriority=+82  # untouched\n"));
    assert!(edited.contains("[[plugins.meter.settings.accounts]] # second\nname='b'\n"));
    assert!(edited.ends_with("[unrelated]\nx=1 # tail"));
    assert!(!write_setting(
        &path,
        "meter",
        "accounts",
        &default,
        Some(&accounts)
    )?);
    accounts.as_array_mut().unwrap().remove(0);
    write_setting(&path, "meter", "accounts", &default, Some(&accounts))?;
    let edited = fs::read_to_string(path)?;
    assert!(edited.contains("# first tag\n"));
    assert_eq!(
        edited.parse::<Table>()?["plugins"]["meter"]["settings"]["accounts"],
        accounts
    );
    Ok(())
}

#[test]
fn inline_tables_dotted_keys_and_multiline_arrays_survive_structural_edits() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let original = concat!(
        "plugins.meter.settings = { labels.x=0x1, accounts = [\r\n",
        "  {id='a', limits.daily = 1, spare=+9}, # hand written\r\n",
        "  {id='b'},\r\n], labels.'y'=3 } # outer"
    );
    fs::write(&path, original)?;
    let old: Table = original.parse()?;
    let default = Value::Array(vec![]);
    let mut accounts = old["plugins"]["meter"]["settings"]["accounts"].clone();
    let first = accounts[0].as_table_mut().unwrap();
    first.remove("spare");
    first["limits"]
        .as_table_mut()
        .unwrap()
        .insert("weekly".into(), int(10));
    first.insert("enabled".into(), true.into());
    accounts.as_array_mut().unwrap().remove(1);
    write_setting(&path, "meter", "accounts", &default, Some(&accounts))?;
    let result = fs::read_to_string(&path)?;
    assert!(result.starts_with(
        "plugins.meter.settings = { labels.x=0x1, accounts = [\r\n  {id='a', limits.daily = 1"
    ));
    assert!(result.contains("# hand written\r\n"));
    assert!(result.ends_with("], labels.'y'=3 } # outer"));
    write_setting(&path, "meter", "accounts", &default, None)?;
    assert_eq!(
        fs::read_to_string(&path)?.matches("# hand written").count(),
        1
    );
    write_setting(&path, "meter", "labels", &Value::Table(Table::new()), None)?;
    assert!(fs::read_to_string(path)?.parse::<Table>()?.is_empty());
    Ok(())
}

#[test]
fn adding_an_account_field_and_prepending_a_nested_row_at_the_same_offset() -> Result<()> {
    let original = "[[accounts]]\r\nid='a'\r\n# production endpoint\r\n[[accounts.endpoints]]\r\nhost='prod'\r\n";
    let doc = ImDocument::parse(original)?;
    let before = values(doc.clone())?;
    let mut after = before.clone();
    let account = after["accounts"][0].as_table_mut().unwrap();
    account.insert("enabled".into(), true.into());
    account["endpoints"].as_array_mut().unwrap().insert(
        0,
        Value::Table(Table::from_iter([("host".into(), "dev".into())])),
    );
    let wrote = edit::render(&doc, &before, &after)?.unwrap();
    assert!(wrote.contains("id='a'\r\nenabled = true\r\n[[accounts.endpoints]]"));
    assert!(wrote.ends_with("# production endpoint\r\n[[accounts.endpoints]]\r\nhost='prod'\r\n"));
    Ok(())
}

#[test]
fn custom_values_round_trip_across_inline_dotted_and_section_representations() -> Result<()> {
    let new_values: Table = concat!(
        "float = nan\nstamp = 2026-04-01T10:22:30-08:00\n",
        "text = \"a\\r\\nb\\n# not a comment\\r\"\n",
        "nested = { 'a.b' = [{x = [1, 2]}] }\nmixed = [1, 'two', {three = true}]\n",
        "empty = {}\nempty_array = []"
    )
    .parse()?;
    for shape in [
        "key=+40",
        "key=['a', {field=2},]",
        "key = { x.a=1, y=2, x.b=3 }",
        "key.x=1\r\nkey.y=2",
        "[key.x]\r\ny='inner'",
        "[[key]]\r\nx=10\r\n[[key]]\r\nx=3",
    ] {
        let source = format!("# manual\r\n{shape}\r\n[unchanged] # tail\nx=0x44");
        let doc = ImDocument::parse(&source[..])?;
        let before = values(doc.clone())?;
        for v in new_values.values() {
            let mut after = before.clone();
            after.insert("key".into(), v.clone());
            let got = edit::render(&doc, &before, &after)
                .with_context(|| format!("converting {shape} to {v}"))?
                .unwrap();
            assert!(got.contains("[unchanged] # tail\nx=0x44"));
            assert!(same(&got.parse::<Table>()?["key"], v));
        }
    }
    Ok(())
}

#[test]
fn concurrent_writers_merge_from_disk_and_locked_replacement_is_retryable() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    fs::write(&path, "# before")?;
    let mut old_handle = File::open(&path)?;
    let start = Barrier::new(8);
    thread::scope(|s| {
        let joins: Vec<_> = (0..8)
            .map(|i| {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    write_config(path, &[set_number(&format!("key-{i}"), i + 1)])
                })
            })
            .collect();
        for join in joins {
            assert!(join.join().unwrap().unwrap());
        }
    });
    let mut old = String::new();
    old_handle.read_to_string(&mut old)?;
    assert_eq!(old, "# before");
    let saved = fs::read_to_string(&path)?;
    assert_eq!(
        saved.parse::<Table>()?["plugins"]["meter"]["settings"]
            .as_table()
            .unwrap()
            .len(),
        8
    );
    let lock = File::options().read(true).share_mode(1).open(&path)?;
    assert!(!write_config(&path, &[set_number("key-0", 1)])?);
    assert!(write_config(&path, &[set_number("key-0", 9)]).is_err());
    assert_eq!(fs::read_to_string(&path)?, saved);
    assert_eq!(f.0.read_dir()?.count(), 1);
    drop(lock);
    assert!(write_config(&path, &[set_number("key-0", 9)])?);
    Ok(())
}

#[test]
fn notification_grants_never_replay_an_old_source_list() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let writer = ConfigWriter::start(path.clone(), thresholds, |_, _| {}, |_| {})?;
    let toggle = |on| {
        writer.notification_source(
            "p".into(),
            "Mail".into(),
            on,
            [("Chat".into(), true), ("Mail".into(), true)].into(),
        )
    };
    toggle(false)?;
    let saved: Table = fs::read_to_string(&path)?.parse()?;
    assert_eq!(
        saved["notification_sources"]["p"],
        Value::from(vec!["Chat"])
    );
    fs::write(&path, "[notification_sources]\np=['Chat']")?;
    // 锁定文件使授权失败；之后外部撤销 Chat，不能在下次写盘时补写旧数组。
    let pinned = File::options().read(true).share_mode(3).open(&path)?;
    assert!(toggle(true).is_err());
    drop(pinned);
    fs::write(&path, "[notification_sources]\np=['News']")?;
    assert!(!writer.flush()?);
    toggle(true)?;
    toggle(false)?;
    let saved: Table = fs::read_to_string(&path)?.parse()?;
    assert_eq!(
        saved["notification_sources"]["p"],
        Value::from(vec!["News"])
    );
    let toggle_mixed = |source: &str, enabled| {
        writer.notification_source(
            "p".into(),
            source.into(),
            enabled,
            [("Mail".into(), false), ("*".into(), false)].into(),
        )
    };
    toggle_mixed("*", true)?;
    let saved: Table = fs::read_to_string(&path)?.parse()?;
    assert_eq!(
        saved["notification_sources"]["p"],
        Value::from(vec!["News", "*", "*-Mail"])
    );
    toggle_mixed("Mail", true)?;
    let saved: Table = fs::read_to_string(path)?.parse()?;
    assert_eq!(
        saved["notification_sources"]["p"],
        Value::from(vec!["News", "*", "Mail"])
    );
    Ok(())
}

#[test]
fn plugin_sources_check_the_original_only_at_acceptance() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let writer = ConfigWriter::start(path.clone(), thresholds, |_, _| {}, |_| {})?;
    let sources = |names: &[&str]| {
        Value::Array(
            names
                .iter()
                .map(|name| {
                    Value::Table(Table::from_iter([
                        ("name".into(), Value::from(*name)),
                        ("url".into(), Value::from(format!("https://{name}.example"))),
                    ]))
                })
                .collect(),
        )
    };
    let change = |names: &[&str]| ConfigEdit::new(&["plugin_sources"], None, Some(&sources(names)));
    fs::write(
        &path,
        "plugin_sources = [{name='A',url='https://A.example'}, {name='B',url='https://B.example'}]",
    )?;
    let original = writer.overrides()?.remove("plugin_sources");
    assert_eq!(original, Some(sources(&["A", "B"])));
    // 模拟后台测试新源期间，用户已在文件中移除 A。
    let stale = change(&["A", "B", "C"]);
    fs::write(
        &path,
        "plugin_sources = [{name='B',url='https://B.example'}]",
    )?;
    let result = writer.submit_if_current(stale, original);
    assert_eq!(writer.overrides()?["plugin_sources"], sources(&["B"]));
    assert!(result.unwrap_err().to_string().contains("重试"));
    assert!(writer.submit_if_current(change(&["C"]), None).is_err());
    assert!(!writer.flush()?);

    // 允许手写，阻止防抖到期时替换文件，确保第二次核对看到的是待写编辑。
    let pinned = File::options().read(true).share_mode(3).open(&path)?;
    let current = writer.overrides()?.remove("plugin_sources");
    writer.submit_if_current(change(&["B", "C"]), current.clone())?;
    assert!(writer.submit_if_current(change(&["D"]), current).is_err());
    fs::write(&path, "plugin_sources = []\nmanual = true")?;
    drop(pinned);
    writer.flush()?;
    let saved: Table = fs::read_to_string(path)?.parse()?;
    assert_eq!(saved["plugin_sources"], sources(&["B", "C"]));
    assert_eq!(saved["manual"].as_bool(), Some(true));
    Ok(())
}

#[test]
fn policy_rescan_keeps_the_last_delivered_value_until_the_next_push() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    fs::write(&path, "[plugins.meter.settings]\nlow=11\n")?;
    let (tx, rx) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        thresholds,
        move |_, live| tx.send(live.effective["low"].clone()).unwrap(),
        |error| panic!("{error:#}"),
    )?;
    writer.submit(vec![set_number("low", 17)])?;
    assert_eq!(rx.recv_timeout(Duration::from_secs(5))?, int(17));
    writer.submit(vec![set_number("low", 18)])?;
    writer.submit(vec![set_number("low", 19)])?;
    let projected = |retry| -> Result<Value> {
        let source = writer
            .policy_source(retry)?
            .context("lost delivered override")?;
        Ok(source.parse::<Table>()?["plugins"]["meter"]["settings"]["low"].clone())
    };
    assert_eq!(projected(None)?, int(17));
    assert_eq!(writer.settings_overrides("meter")?["low"], int(19));
    // 隔离重试只提前交付当时的 19，下一次普通重扫不能退回 17，也不能抢先发布 16。
    assert_eq!(projected(Some("meter"))?, int(19));
    assert_eq!(projected(None)?, int(19));
    writer.submit(vec![set_number("low", 16)])?;
    assert_eq!(projected(None)?, int(19));
    assert_eq!(rx.recv_timeout(Duration::from_secs(5))?, int(16));
    writer.flush()?;
    assert_eq!(
        fs::read_to_string(path)?.parse::<Table>()?["plugins"]["meter"]["settings"]["low"],
        int(16)
    );
    Ok(())
}

#[test]
fn debounce_merges_keys_reads_pending_and_validates_against_latest_disk() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    fs::write(&path, "[plugins.meter.settings]\nexternal=1\n")?;
    let (tx, rx) = mpsc::channel();
    let (live, delivered) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        move |id, table, keys| {
            let result = thresholds(id, table, keys)?;
            if table.get("external") == Some(&int(11)) && result["low"] == int(12) {
                tx.send((Instant::now(), table.clone()))?;
            }
            Ok(result)
        },
        move |id, live_settings| {
            live.send((Instant::now(), id.to_owned(), live_settings))
                .unwrap()
        },
        |e| panic!("{e:#}"),
    )?;
    let first = Instant::now();
    assert_eq!(
        writer.set_setting("meter", "low", &int(20), Some(&int(15)))?,
        int(15)
    );
    writer.submit(vec![set_number("critical", 11)])?;
    let last = Instant::now();
    writer.submit(vec![set_number("low", 12)])?;
    writer.scanned();
    let pending = writer.settings_overrides("meter")?;
    assert_eq!(pending["critical"], int(11));
    assert_eq!(pending["low"], int(12));
    fs::write(
        &path,
        "[plugins.meter.settings]\nexternal=9 # external edit\n",
    )?;
    let (live_at, id, snapshot) = delivered.recv_timeout(Duration::from_secs(5))?;
    assert!(live_at.duration_since(first) >= Duration::from_millis(120));
    assert_eq!(id, "meter");
    assert_eq!(snapshot.overrides["external"], int(9));
    assert_eq!(snapshot.effective, toml::toml! { low = 12 critical = 11 });
    fs::write(
        &path,
        "[plugins.meter.settings]\nexternal=11 # second external edit\n",
    )?;
    let (when, persisted) = rx.recv_timeout(Duration::from_secs(5))?;
    assert!(when.duration_since(last) >= Duration::from_millis(400));
    assert!(when >= live_at);
    assert_eq!(persisted["external"], int(11));
    assert!(!writer.flush()?);
    assert!(rx.try_recv().is_err());
    assert!(fs::read_to_string(&path)?.contains("external=11 # second external edit\n"));
    assert_eq!(writer.settings_overrides("meter")?, persisted);
    assert!(delivered.try_recv().is_err());
    Ok(())
}

// 写入器夹具用默认值表表示 Header 声明的顶层键。
fn mock_settings(mut defaults: Table, overrides: &Table) -> Table {
    for (key, value) in &mut defaults {
        if let Some(patch) = overrides.get(key) {
            value.clone_from(patch);
        }
    }
    defaults
}

fn thresholds(id: &str, overrides: &Table, _: &[&str]) -> Result<Table> {
    if id == "b" {
        return Ok(mock_settings(
            toml::toml! { coupled = 0 free = 0 },
            overrides,
        ));
    }
    let merged = mock_settings(toml::toml! { low = 20 critical = 10 }, overrides);
    ensure!(
        merged["low"].as_integer() >= merged["critical"].as_integer(),
        "low < critical"
    );
    Ok(merged)
}

#[test]
fn stale_header_retires_the_whole_submission_and_other_transactions_reach_disk() -> Result<()> {
    #[derive(Clone, Copy)]
    enum Change {
        RemovedPlugin,
        DeletedKey,
        Tightened,
    }
    for change in [Change::RemovedPlugin, Change::DeletedKey, Change::Tightened] {
        let f = Fixture::new()?;
        let path = f.config();
        fs::write(
            &path,
            "[plugins.a.settings]\nlimit=12 # manual\nunrelated='keep'\n",
        )?;
        let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let schema = Arc::clone(&changed);
        let (errors, reported) = mpsc::channel();
        let (live, received) = mpsc::channel();
        let writer = ConfigWriter::start(
            path.clone(),
            move |plugin, overrides, touched| {
                let updated = schema.load(Ordering::SeqCst);
                let style = if updated { 2 } else { 1 };
                let mut defaults = toml::toml! { style = style };
                if plugin == "a" {
                    if updated {
                        match change {
                            Change::RemovedPlugin => anyhow::bail!("plugin was uninstalled"),
                            Change::DeletedKey => {
                                ensure!(!touched.contains(&"limit"), "limit no longer declared")
                            }
                            Change::Tightened => ensure!(
                                overrides
                                    .get("limit")
                                    .and_then(Value::as_integer)
                                    .unwrap_or(10)
                                    <= 40,
                                "new maximum is 40"
                            ),
                        }
                    }
                    if !updated || !matches!(change, Change::DeletedKey) {
                        defaults.insert("limit".into(), int(10));
                    }
                } else {
                    defaults.extend(toml::toml! { shared = 0 independent = 0 confirmed = 0 });
                }
                let merged = mock_settings(defaults, overrides);
                if plugin == "b" {
                    let independent = merged["independent"].as_integer().unwrap();
                    ensure!(
                        independent + merged["shared"].as_integer().unwrap() <= 10,
                        "B limit exceeded"
                    );
                }
                Ok(merged)
            },
            move |id, snapshot| live.send((id.to_owned(), snapshot)).unwrap(),
            move |e| errors.send(e).unwrap(),
        )?;
        let limit = int(80);
        let value = if matches!(change, Change::DeletedKey) {
            None
        } else {
            Some(&limit)
        };
        writer.submit(vec![
            ConfigEdit::setting("a", "limit", &int(10), value),
            ConfigEdit::setting("b", "shared", &int(0), Some(&int(9))),
            ConfigEdit::setting("b", "confirmed", &int(0), Some(&int(3))),
            ConfigEdit::new(&["host_coupled"], None, Some(&true.into())),
        ])?;
        // This standalone submit repeats the pending value from the cross-plugin submit.
        writer.set_setting("b", "confirmed", &int(0), Some(&int(3)))?;
        changed.store(true, Ordering::SeqCst);
        writer.submit(vec![
            ConfigEdit::setting("b", "independent", &int(0), Some(&int(7))),
            ConfigEdit::new(&["auto_hide_dock"], None, Some(&true.into())),
        ])?;
        let error = reported.recv_timeout(Duration::from_secs(5))?;
        let Some(TransactionError::SchemaChanged { paths, .. }) = error.downcast_ref() else {
            panic!("{error:#}")
        };
        assert_eq!(
            paths,
            &[
                "plugins.a.settings.limit",
                "plugins.b.settings.shared",
                "plugins.b.settings.confirmed",
                "host_coupled"
            ]
        );
        let reason = match change {
            Change::RemovedPlugin => "uninstalled",
            Change::DeletedKey => "no longer declared",
            Change::Tightened => "maximum is 40",
        };
        assert!(error.to_string().contains(reason));
        let (id, snapshot) = received.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(id, "b");
        assert_eq!(snapshot.touched, ["confirmed", "independent"]);
        assert_eq!(snapshot.effective["style"], int(2));
        assert_eq!(snapshot.effective["shared"], int(0));
        assert!(received.try_recv().is_err());
        assert!(!writer.flush()?);
        assert!(reported.try_recv().is_err());
        let saved = fs::read_to_string(path)?;
        assert!(saved.contains("limit=12 # manual\nunrelated='keep'"));
        let saved: Table = saved.parse()?;
        assert!(!saved.contains_key("host_coupled"));
        assert_eq!(saved["auto_hide_dock"], true.into());
        assert_eq!(
            saved["plugins"]["b"]["settings"].as_table().unwrap(),
            &Table::from_iter([("confirmed".into(), int(3)), ("independent".into(), int(7))])
        );
    }
    Ok(())
}

#[test]
fn a_later_valid_value_cannot_publish_half_an_obsolete_batch_and_io_is_retryable() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    fs::write(&path, "# original\n")?;
    let maximum = Arc::new(AtomicU64::new(100));
    let current_maximum = Arc::clone(&maximum);
    let (errors, reported) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        move |id, overrides, _| {
            if id == "a"
                && let Some(limit) = overrides.get("limit").and_then(Value::as_integer)
            {
                ensure!(
                    limit <= current_maximum.load(Ordering::SeqCst) as i64,
                    "limit too high"
                );
            }
            let defaults = if id == "a" {
                toml::toml! { limit = 0 color = 0 }
            } else {
                toml::toml! { coupled = 0 free = 0 }
            };
            Ok(mock_settings(defaults, overrides))
        },
        |_, _| {},
        move |e| errors.send(e).unwrap(),
    )?;
    let edit = |id, key, value| ConfigEdit::setting(id, key, &int(0), Some(&int(value)));
    writer.submit(vec![edit("a", "limit", 80), edit("b", "coupled", 1)])?;
    // This submission saw limit=80 at acceptance, but neither member depends on it.
    writer.submit(vec![edit("a", "color", 6), edit("b", "free", 7)])?;
    writer.submit(vec![edit("a", "limit", 30)])?;
    maximum.store(40, Ordering::SeqCst);

    let lock = File::options().read(true).share_mode(1).open(&path)?;
    assert!(writer.flush().unwrap_err().is::<io::Error>());
    assert_eq!(fs::read_to_string(&path)?, "# original\n");
    assert_eq!(writer.settings_overrides("b")?["coupled"], int(1));
    assert!(reported.try_recv().is_err());
    drop(lock);

    writer.scanned();
    writer.overrides()?;
    let error = reported.try_recv()?;
    let Some(TransactionError::SchemaChanged { paths, .. }) = error.downcast_ref() else {
        panic!("{error:#}");
    };
    assert_eq!(
        paths,
        &["plugins.a.settings.limit", "plugins.b.settings.coupled"]
    );
    assert!(error.to_string().contains("limit too high"));
    assert!(reported.try_recv().is_err());
    let saved: Table = fs::read_to_string(path)?.parse()?;
    assert_eq!(saved["plugins"]["a"]["settings"]["limit"], int(30));
    assert_eq!(saved["plugins"]["a"]["settings"]["color"], int(6));
    assert_eq!(
        saved["plugins"]["b"]["settings"].as_table().unwrap(),
        &Table::from_iter([("free".into(), int(7))])
    );
    assert!(!writer.flush()?);
    Ok(())
}

#[test]
fn failed_shortcut_transfer_can_be_repaired_without_replaying_the_old_confirmation() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let writer = ConfigWriter::start(path.clone(), thresholds, |_, _| {}, |e| panic!("{e:#}"))?;
    let read = || -> Result<_> {
        Ok(island_script::bindings_from_overrides(&writer.overrides()?).unwrap())
    };
    fs::write(&path, "[shortcuts]\n'host.pause'='Ctrl+Alt+P'\n")?;
    let original = read()?;
    let transfer = vec![
        ConfigEdit::new(&["shortcuts", "host.pause"], None, None),
        ConfigEdit::new(
            &["shortcuts", "host.preferences"],
            None,
            Some(&"Ctrl+Alt+P".into()),
        ),
    ];
    writer.submit(vec![ConfigEdit::new(
        &["auto_hide_dock"],
        None,
        Some(&true.into()),
    )])?;
    fs::write(
        &path,
        "hotkey='Ctrl+Alt+P'\n[shortcuts]\n'host.pause'='Ctrl+Alt+T'\n'other.action@test'='Alt+Ctrl+P'\n",
    )?;
    assert!(writer.save_shortcuts(transfer.clone(), original).is_err());
    let current = read()?;
    assert!(writer.save_shortcuts(transfer, current.clone()).is_err());
    let clear = vec![ConfigEdit::new(&["shortcuts", "host.pause"], None, None)];
    // 文件被占用时也不能留下等待稍后重放的转让或清除。
    let lock = File::options().read(true).share_mode(1).open(&path)?;
    assert!(
        writer
            .save_shortcuts(clear.clone(), current.clone())
            .is_err()
    );
    assert_eq!(read()?, current);
    drop(lock);
    let repaired = writer.save_shortcuts(clear, current)?;
    assert!(!repaired.contains_key("host.pause"));
    writer.flush()?;
    let saved: Table = fs::read_to_string(&path)?.parse()?;
    assert_eq!(saved["auto_hide_dock"], true.into());
    assert_eq!(saved["hotkey"].as_str(), Some("Ctrl+Alt+P"));
    assert_eq!(
        island_script::bindings_from_overrides(&saved).unwrap(),
        repaired
    );
    assert_eq!(repaired.len(), 1);
    Ok(())
}

#[test]
fn external_conflict_preserves_cross_plugin_transaction_while_independent_edits_commit()
-> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let writer = ConfigWriter::start(path.clone(), thresholds, |_, _| {}, |e| panic!("{e:#}"))?;
    writer.submit(vec![
        ConfigEdit::setting("a", "critical", &int(10), Some(&int(18))),
        ConfigEdit::setting("b", "coupled", &int(0), Some(&int(3))),
        ConfigEdit::new(&["host_coupled"], None, Some(&true.into())),
    ])?;
    fs::write(&path, "[plugins.a.settings]\nlow=11\n")?;
    writer.submit(vec![
        ConfigEdit::setting("b", "free", &int(0), Some(&int(9))),
        ConfigEdit::new(&["auto_hide_dock"], None, Some(&true.into())),
    ])?;
    let error = writer.flush().unwrap_err();
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::ExternalConflict { .. })
    ));
    assert!(error.to_string().contains("low < critical"));
    let saved: Table = fs::read_to_string(&path)?.parse()?;
    assert_eq!(saved["plugins"]["b"]["settings"]["free"], int(9));
    assert_eq!(saved["auto_hide_dock"], true.into());
    assert!(!saved.contains_key("host_coupled"));
    assert!(saved["plugins"]["b"]["settings"].get("coupled").is_none());
    assert_eq!(writer.settings_overrides("a")?["critical"], int(18));
    write_setting(&path, "a", "low", &int(20), Some(&int(19)))?;
    writer.scanned();
    writer.overrides()?;
    let saved: Table = fs::read_to_string(path)?.parse()?;
    assert_eq!(saved["plugins"]["a"]["settings"]["critical"], int(18));
    assert_eq!(saved["plugins"]["b"]["settings"]["coupled"], int(3));
    assert_eq!(saved["host_coupled"], true.into());
    Ok(())
}

#[test]
fn changed_header_defaults_prune_only_the_submitted_paths_before_live_and_disk() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let manual = "manual = +12 # keep\r\noptions.sibling = +12 # keep nested\r\n";
    fs::write(
        &path,
        format!("[plugins.a.settings]\r\namount=8\r\noptions.limit=8\r\n{manual}"),
    )?;
    let amount = AtomicU64::new(5);
    let (live, received) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        move |_, overrides, _| {
            // The acceptance sees 5. Every later read of this Header sees 12.
            let default = int(amount.swap(12, Ordering::SeqCst) as i64);
            let mut options = Table::from_iter([
                ("limit".into(), default.clone()),
                ("sibling".into(), int(12)),
            ]);
            if let Some(Value::Table(values)) = overrides.get("options") {
                options.extend(values.clone());
            }
            let defaults =
                Table::from_iter([("amount".into(), default), ("manual".into(), int(12))]);
            let mut effective = mock_settings(defaults, overrides);
            effective.insert("options".into(), Value::Table(options));
            Ok(effective)
        },
        move |_, snapshot| live.send(snapshot).unwrap(),
        |e| panic!("{e:#}"),
    )?;
    writer.submit(vec![
        ConfigEdit::setting("a", "amount", &int(5), Some(&int(12))),
        ConfigEdit::new(
            &["plugins", "a", "settings", "options", "limit"],
            Some(&int(5)),
            Some(&int(12)),
        ),
    ])?;
    let snapshot = received.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(snapshot.effective["amount"], int(12));
    assert_eq!(snapshot.effective["options"]["limit"], int(12));
    assert_eq!(snapshot.touched, ["amount", "options"]);
    assert!(!snapshot.overrides.contains_key("amount"));
    assert!(snapshot.overrides["options"].get("limit").is_none());
    assert_eq!(snapshot.overrides["options"]["sibling"], int(12));
    writer.flush()?;
    assert_eq!(
        fs::read_to_string(path)?,
        format!("[plugins.a.settings]\r\n{manual}")
    );
    Ok(())
}

#[test]
fn live_validation_uses_current_defaults_even_after_an_explicit_disk_flush() -> Result<()> {
    let f = Fixture::new()?;
    let version = Arc::new(AtomicU64::new(1));
    let schema = Arc::clone(&version);
    let (live, received) = mpsc::channel();
    let writer = ConfigWriter::start(
        f.config(),
        move |_, overrides, keys| {
            ensure!(
                keys.is_empty() || keys == ["speed"],
                "unexpected touched keys"
            );
            let style = schema.load(Ordering::SeqCst) as i64;
            Ok(mock_settings(
                toml::toml! { speed = 0 style = style },
                overrides,
            ))
        },
        move |_, snapshot| live.send(snapshot).unwrap(),
        |e| panic!("{e:#}"),
    )?;
    writer.set_setting("a", "speed", &int(0), Some(&int(5)))?;
    writer.flush()?;
    version.store(2, Ordering::SeqCst);
    let snapshot = received.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(snapshot.effective["style"], int(2));
    assert_eq!(snapshot.touched, ["speed"]);
    assert_eq!(
        snapshot.overrides,
        Table::from_iter([("speed".into(), int(5))])
    );
    Ok(())
}

#[test]
fn concurrent_related_settings_validate_and_acknowledge_on_one_worker() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let (live, received) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        thresholds,
        move |id, snapshot| live.send((id.to_owned(), snapshot.effective)).unwrap(),
        |e| panic!("{e:#}"),
    )?;
    let barrier = Barrier::new(2);
    let (low, critical) = thread::scope(|s| {
        let low = s.spawn(|| {
            barrier.wait();
            writer.set_setting("meter", "low", &int(20), Some(&int(12)))
        });
        barrier.wait();
        let critical = writer.set_setting("meter", "critical", &int(10), Some(&int(19)));
        (low.join().unwrap(), critical)
    });
    // Each edit is valid in isolation, but 12 < 19. Exactly one can be acknowledged.
    let (key, accepted, default) = match (low, critical) {
        (Ok(v), Err(e)) => {
            assert!(format!("{e:#}").contains("low < critical"));
            ("low", v, int(20))
        }
        (Err(e), Ok(v)) => {
            assert!(format!("{e:#}").contains("low < critical"));
            ("critical", v, int(10))
        }
        (a, b) => panic!("inconsistent edit results {a:?} {b:?}"),
    };
    assert_eq!(
        writer.settings_overrides("meter")?,
        Table::from_iter([(key.into(), accepted.clone())])
    );
    assert_eq!(
        writer.set_setting("second", "low", &int(20), Some(&int(30)))?,
        int(30)
    );
    let mut snapshots = BTreeMap::new();
    for _ in 0..2 {
        let (id, snapshot) = received.recv_timeout(Duration::from_secs(5))?;
        snapshots.insert(id, snapshot);
    }
    assert_eq!(snapshots["meter"][key], accepted);
    assert_eq!(snapshots["second"]["critical"], int(10));
    assert_eq!(snapshots["second"]["low"], int(30));
    assert_eq!(writer.set_setting("meter", key, &default, None)?, default);
    assert!(writer.settings_overrides("meter")?.is_empty());
    for value in [Some(&int(2)), None] {
        assert!(
            writer
                .set_setting("meter", "undeclared", &int(1), value)
                .is_err()
        );
    }
    writer.flush()?;
    assert!(
        fs::read_to_string(path)?.parse::<Table>()?["plugins"]
            .get("meter")
            .is_none()
    );
    Ok(())
}

#[test]
fn failed_batch_reports_line_or_constraint_and_keeps_pending_until_repair() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let (errors, rx) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        thresholds,
        |_, _| {},
        move |e| {
            errors.send(e).unwrap();
        },
    )?;
    assert!(
        writer
            .submit(vec![set_number("critical", 18), set_number("low", 8)])
            .is_err()
    );
    assert!(writer.settings_overrides("meter")?.is_empty());
    writer.submit(vec![set_number("critical", 18)])?;
    let invalid = "# 用户编辑\n[invalid\n";
    fs::write(&path, invalid)?;
    assert_eq!(
        writer
            .set_setting("meter", "low", &int(20), None)
            .unwrap_err()
            .downcast_ref::<SyntaxError>()
            .unwrap()
            .line,
        2
    );
    let error = rx.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(error.downcast_ref::<SyntaxError>().unwrap().line, 2);
    assert_eq!(fs::read_to_string(&path)?, invalid);
    fs::write(
        &path,
        "[plugins.meter.settings]\nlow = 11 # manual change\n",
    )?;
    writer.scanned();
    let error = rx.recv_timeout(Duration::from_secs(5))?;
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::ExternalConflict { .. })
    ));
    assert!(format!("{error:#}").contains("low < critical"));
    assert_eq!(
        fs::read_to_string(&path)?,
        "[plugins.meter.settings]\nlow = 11 # manual change\n"
    );
    assert_eq!(writer.settings_overrides("meter")?["critical"], int(18));
    writer.submit(vec![set_number("low", 19)])?;
    drop(writer); // shutdown drains the last group without waiting out the debounce
    assert_eq!(
        fs::read_to_string(path)?.parse::<Table>()?["plugins"]["meter"]["settings"]["low"],
        int(19)
    );
    Ok(())
}

#[test]
fn repairing_syntax_delivers_settings_withheld_at_the_live_deadline() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let (live, received) = mpsc::channel();
    let (errors, reported) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        thresholds,
        move |_, snapshot| live.send(snapshot).unwrap(),
        move |e| errors.send(e).unwrap(),
    )?;
    writer.set_setting("meter", "low", &int(20), Some(&int(18)))?;
    fs::write(&path, "# user edit\n[unfinished")?;
    assert_eq!(
        reported
            .recv_timeout(Duration::from_secs(5))?
            .downcast_ref::<SyntaxError>()
            .unwrap()
            .line,
        2
    );
    assert!(received.try_recv().is_err());

    // 同键的两个值均合法时，已接受的界面值优先；其它手写键和原注释必须保留。
    fs::write(
        &path,
        "[plugins.meter.settings]\nlow=15 # 阈值\ncritical=14 # 保留\n",
    )?;
    writer.scanned();
    // 用下一条只读命令等写入线程处理完重扫，不能靠显式写盘或退出触发恢复。
    let pending = writer.settings_overrides("meter")?;
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("low=18 # 阈值\ncritical=14 # 保留"));
    assert_eq!(
        saved.parse::<Table>()?["plugins"]["meter"]["settings"],
        Value::Table(pending)
    );
    let snapshot = received.try_recv()?;
    assert_eq!(snapshot.touched, ["low"]);
    assert_eq!(snapshot.effective["critical"], int(14));
    assert_eq!(snapshot.overrides["low"], int(18));
    writer.scanned();
    writer.overrides()?;
    assert!(reported.try_recv().is_err());
    assert!(received.try_recv().is_err());
    Ok(())
}

#[test]
fn repair_retries_only_live_settings_when_disk_was_flushed_early() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    let (live, received) = mpsc::channel();
    let (errors, reported) = mpsc::channel();
    let writer = ConfigWriter::start(
        path.clone(),
        thresholds,
        move |_, snapshot| live.send(snapshot).unwrap(),
        move |e| errors.send(e).unwrap(),
    )?;
    writer.submit(vec![
        set_number("low", 18),
        ConfigEdit::setting("second", "low", &int(20), Some(&int(19))),
    ])?;
    assert!(writer.flush()?);
    fs::write(&path, "[unfinished")?;
    assert!(
        reported
            .recv_timeout(Duration::from_secs(5))?
            .is::<SyntaxError>()
    );
    assert!(received.try_recv().is_err());

    // TOML 语法恢复时，一个插件的 Settings 仍可能不是表，不能拖累其余插件。
    let partial = "plugins.meter.settings = 0\nplugins.second.settings.low = 19\n";
    fs::write(&path, partial)?;
    writer.scanned();
    writer.overrides()?;
    assert_eq!(received.try_recv()?.effective["low"], int(19));
    assert!(
        reported
            .try_recv()?
            .to_string()
            .contains("must be a TOML table")
    );
    let repaired = partial.replace("settings = 0", "settings.low = 17 # 外部修改");
    fs::write(&path, &repaired)?;
    writer.scanned();
    writer.overrides()?;
    assert_eq!(received.try_recv()?.effective["low"], int(17));
    assert!(received.try_recv().is_err());
    assert_eq!(fs::read_to_string(path)?, repaired);
    Ok(())
}

#[test]
fn external_save_during_validation_is_never_replaced_with_the_stale_candidate() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.config();
    for already_on_disk in [false, true] {
        fs::write(&path, "# initially no override\n")?;
        let editor_path = path.clone();
        let armed = Arc::new(AtomicBool::new(false));
        let inject = armed.clone();
        let (live_tx, live_rx) = mpsc::channel();
        let writer = ConfigWriter::start(
            path.clone(),
            move |_, t, _| {
                if inject.swap(false, Ordering::AcqRel) {
                    fs::write(&editor_path, "# external\n[bad")?;
                }
                Ok(mock_settings(toml::toml! { low = 0 }, t))
            },
            move |_, _| {
                let _ = live_tx.send(());
            },
            |e| {
                if e.downcast_ref::<SyntaxError>().is_none() {
                    panic!("{e:#}");
                }
            },
        )?;
        writer.submit(vec![set_number("low", 8)])?;
        live_rx.recv_timeout(Duration::from_secs(2))?;
        if already_on_disk {
            fs::write(&path, "[plugins.meter.settings]\nlow=8\n")?;
        }
        armed.store(true, Ordering::Release);
        assert_eq!(
            writer
                .flush()
                .unwrap_err()
                .downcast_ref::<SyntaxError>()
                .unwrap()
                .line,
            2
        );
        assert_eq!(fs::read_to_string(&path)?, "# external\n[bad");
        fs::write(&path, "unrelated = true # repaired\n")?;
        writer.scanned();
        writer.overrides()?;
        assert!(live_rx.try_recv().is_err());
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("unrelated = true # repaired\n"));
        assert_eq!(
            saved.parse::<Table>()?["plugins"]["meter"]["settings"]["low"],
            int(8)
        );
    }
    Ok(())
}

#[test]
fn blocked_config_validation_does_not_hold_the_priority_cache_lock() -> Result<()> {
    let f = Fixture::new()?;
    let (entered, locked) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let (saved, done) = mpsc::channel();
    thread::scope(|scope| -> Result<()> {
        let config = f.config();
        let edit = scope.spawn(move || {
            update_config(&config, |_| {
                entered.send(())?;
                release.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })
        });
        locked.recv_timeout(Duration::from_secs(5))?;
        let path = f.0.join("priorities.toml");
        scope.spawn(move || {
            let write =
                crate::runtime_state::save_snapshot(&path, BTreeMap::from([("meter".into(), 50)]));
            let _ = saved.send(write);
        });
        let result = done.recv_timeout(Duration::from_secs(2));
        resume.send(())?;
        edit.join().unwrap()?;
        result??;
        Ok(())
    })
}

#[test]
fn priority_cache_merges_observations_without_writing_config_or_inventing_defaults() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.0.join("local/Island/state/priorities.toml");
    assert_eq!(
        priorities_path()?,
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
            .join("Island/state/priorities.toml")
    );
    assert!(load_priorities(&path)?.is_empty());
    assert!(!save_priorities(&path, [])?);
    assert!(!path.exists());
    assert!(save_priorities(&path, [("meter", 50), ("music", 80)])?);
    let before = fs::read_to_string(&path)?;
    let lock = File::options().read(true).share_mode(1).open(&path)?;
    assert!(!save_priorities(&path, [("meter", 23), ("meter", 50)])?);
    assert!(save_priorities(&path, [("meter", 0)]).is_err());
    assert_eq!(fs::read_to_string(&path)?, before);
    drop(lock);
    let path = Arc::new(path);
    thread::scope(|s| {
        for (plugin, priority) in [("meter", 0), ("timer", 100), ("cpu", 37)] {
            let path = Arc::clone(&path);
            s.spawn(move || assert!(save_priorities(&path, [(plugin, priority)]).unwrap()));
        }
    });
    let cache = load_priorities(&path)?;
    assert_eq!(
        (cache["meter"], cache["timer"], cache["music"], cache["cpu"]),
        (0, 100, 80, 37)
    );
    assert!(save_priorities(&path, [("meter", 40), ("bad", 101)]).is_err());
    assert_eq!(load_priorities(&path)?, cache);
    assert!(!f.config().exists());
    fs::write(&*path, "[priorities]\nbad=101\n")?;
    assert!(load_priorities(&path).is_err());
    assert!(!save_priorities(&path, [])?);
    let lock = File::options().read(true).share_mode(0).open(&*path)?;
    assert!(save_priorities(&path, [("cpu", 39)]).is_err());
    drop(lock);
    assert_eq!(fs::read_to_string(&*path)?, "[priorities]\nbad=101\n");
    assert!(save_priorities(&path, [("cpu", 39)])?);
    assert_eq!(
        load_priorities(&path)?,
        BTreeMap::from([("cpu".to_owned(), 39)])
    );
    Ok(())
}
