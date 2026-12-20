use super::support::{Fixture, Gate, next, send_event, stage_event, test_stage};
use island_core::{
    activity::{ActivityId, AlertSnapshot, HOST_ALERT_CHANNEL, HostCommand, Presentation},
    view::ViewKind,
};
use island_script::{ISLAND_API, PluginEvent, PluginHost, SettingsUpdate, UnloadResult, discover};
use std::{
    ffi::CStr, fs, os::windows::io::AsRawHandle, ptr, sync::atomic::Ordering, thread,
    time::Duration,
};
use windows::Win32::{
    Foundation::{HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM},
    System::Threading::{SetEvent, WaitForSingleObject},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

const SETUP: &str = r#"
    local ffi = require "ffi"
    ffi.cdef [[
        void* CreateEventW(void*, int, int, const wchar_t*);
        int SetEvent(void*);
        unsigned long WaitForSingleObject(void*, unsigned long);
        int CloseHandle(void*);
        unsigned long GetCurrentThreadId(void);
    ]]
    local function signal(h) assert(ffi.C.SetEvent(ffi.cast("void*",h)) ~= 0) end
    local function wait(h) assert(ffi.C.WaitForSingleObject(ffi.cast("void*",h),10000) == 0) end
    local function publish(value, id)
        island.activity {id=id, view=function() return {minimal=island.ui.text(tostring(value))} end}
    end
"#;

fn plugin(f: &Fixture, body: &str) {
    f.plugin("test", &format!("{SETUP}\n{body}"));
}

fn text(host: &PluginHost) -> String {
    let command = next(host);
    let HostCommand::Upsert(a) = command else {
        panic!("expected Upsert, received {command:?}")
    };
    let ViewKind::Text(t) = &a.views.minimal.as_ref().unwrap().kind else {
        panic!("expected text")
    };
    t.content.to_string()
}

#[test]
fn notification_grants_are_origin_bound_and_callback_failures_are_private() {
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        local n = island.notifications
        assert(n.key:match("^test@Island%-file%-"))
        for _, opts in ipairs({{}, {source="*"}, {source="App",fallback=true},
                              {all="yes"}, {all=false}, {all=true,source="App"}, {all=true,fallback=true},
                              {all=true,activation_keys={"kind"}}, {all=true,activation_origins={"app://open"}},
                              {all=true,default_enabled=1},
                              {fallback=true,default_enabled=true}, {source="App",default_enabled="no"},
                              {fallback=true,activation_keys={"type"}}, {source="App",activation_keys={"*"}},
                              {fallback=true,activation_origins={}}, {source="App",activation_origins={"https://open"}},
                              {source="App",activation_origins={"c://open"}}, {source="App",activation_origins={"app://open/path"}}}) do
            assert(not pcall(n.watch, opts, function() end))
        end
        local first, sibling
        first = n.watch({source="App",activation_keys={"chatType"},activation_origins={"App://Open"}}, function(batch)
            first:cancel()
            sibling:cancel()
            error("sensitive text")
        end)
        sibling = n.watch({source="App"}, function() publish("late") end)
        local all
        all = n.watch({all=true}, function(batch)
            assert(next(batch.sources) == nil)
            all:cancel()
        end)
        n.watch({fallback=true}, function(batch)
            assert(next(batch.sources) == nil)
            assert(#batch.added + #batch.updated + #batch.removed == 0)
            publish("recovered")
        end)
    "#,
    );
    fs::write(
        f.dir.join("config.toml"),
        "[notification_sources]\n\"test@Island-file-other\"=['App']\nwrong='App'\nother=[1,'*','OK']",
    )
    .unwrap();
    let host = f.start();
    let diagnostics = host.diagnostics();
    assert_eq!(diagnostics.globals.notification_error_line, Some(3));
    assert!(diagnostics.rejected.is_empty() && diagnostics.config_error.is_none());
    assert!(matches!(next(&host), HostCommand::Alert(_)));
    assert_eq!(text(&host), "recovered");
    let info = &host.diagnostics().plugins[0];
    assert_eq!(info.recent_log.len(), 1);
    assert!(info.recent_log[0].message.contains("系统通知回调失败"));
    assert!(!info.recent_log[0].message.contains("sensitive text"));
    assert!(info.notification_sources.is_empty());
}

#[test]
fn notification_all_respects_saved_opt_out_and_does_not_expand_other_filters() {
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        local n = island.notifications
        n.watch({all=true,default_enabled=true}, function(batch)
            assert(next(batch.sources) == nil)
            publish("off")
        end)
    "#,
    );
    let key = discover(&f.dir).unwrap().plugins[0].notification_key();
    let config = f.dir.join("config.toml");
    fs::write(&config, format!("[notification_sources]\n\"{key}\"=[]")).unwrap();
    let host = f.start();
    assert_eq!(text(&host), "off");
    let diagnostics = host.diagnostics();
    assert_eq!(diagnostics.plugins[0].notification_defaults, ["*"]);
    assert!(!diagnostics.plugins[0].notification_sources["*"]);
    drop(host);

    plugin(
        &f,
        r#"
        local function check(batch)
            assert(next(batch.sources) == nil)
            publish("limited")
        end
        island.notifications.watch({source="App",default_enabled=true}, check)
        island.notifications.watch({fallback=true}, check)
    "#,
    );
    fs::write(
        &config,
        format!("[notification_sources]\n\"{key}\"=['*','*-App']"),
    )
    .unwrap();
    let host = f.start();
    assert_eq!(text(&host), "limited");
    let diagnostics = host.diagnostics();
    assert_eq!(diagnostics.globals.notification_error_line, None);
    assert!(!diagnostics.plugins[0].notification_sources["App"]);
}

#[test]
fn transient_coalesces_its_first_snapshot_and_ignores_work_after_close() {
    let f = Fixture::new();
    let published = Gate::new();
    let resume = Gate::new();
    plugin(
        &f,
        &r#"
        local function view(value)
            local label = island.ui.text(value)
            return {compact = {leading = label}, expanded = {center = label}}
        end
        local t = island.transient {
            view = view("a"),
            on_expand = function() publish("stale expansion", "stale") end,
            on_end = function() publish("closed") end,
        }
        t:update {view = view("b")}
        signal(PUBLISHED)
        wait(RESUME)
        t:update {view = view("late")}
        "#
        .replace("PUBLISHED", &published.raw().to_string())
        .replace("RESUME", &resume.raw().to_string()),
    );
    let host = f.start();
    published.wait();
    let HostCommand::Transient(first) = next(&host) else {
        panic!("the initial publish must not turn into an update")
    };
    assert!(host.diagnostics().plugins[0].activities.is_empty());
    assert!(
        matches!(&first.views.compact_leading.unwrap().kind, ViewKind::Text(t) if &*t.content == "b")
    );
    assert!(
        host.route(island_core::stage::StageEvent::TransientExpanded(
            first.id.clone()
        ))
    );
    assert!(host.route(island_core::stage::StageEvent::TransientEnded(first.id)));
    resume.open();
    assert_eq!(text(&host), "closed");
    assert!(host.try_recv().is_none());
}

#[test]
fn transient_pager_coalesces_pending_turns_before_the_plugin_resumes() {
    use island_core::{
        geometry::Point,
        stage::{Gesture, Input},
    };
    let f = Fixture::new();
    let resume = Gate::new();
    plugin(
        &f,
        &r#"
        local ui, pages = island.ui, {}
        local bottom = ui.pager {
            initial_page = 2,
            ui.text("a"), ui.text("b"), ui.text("c"), ui.text("d", {key="end"}),
            on_change = function(n, key) table.insert(pages, n..":"..tostring(key)) end,
        }
        island.transient {view={compact={leading=ui.text("open")}, expanded={bottom=bottom}}}
        island.on("report", function() publish(table.concat(pages, ",")) end)
        wait(RESUME)
        "#
        .replace("RESUME", &resume.raw().to_string()),
    );
    let host = f.start();
    let (mut main, mut child) = (test_stage(false), test_stage(false));
    let origin = Point::new(300., 300.);
    let mut now = Duration::ZERO;
    main.handle(Input::Command(next(&host)), now);
    assert!(main.sync_transient(&mut child, origin, now));
    // 主窗口转投临时岛上的真实滚轮输入，插件尚未消费展开和翻页通知。
    for i in 0..3 {
        for _ in 0..60 {
            now += Duration::from_millis(20);
            child.advance(0.02, now);
        }
        let point = child.frame().blobs[0].contour.center;
        if i == 0 {
            child.handle(Input::Down(point, Gesture::Left), now);
            child.handle(Input::Up(point), now);
        } else {
            child.handle(Input::Wheel { point, delta: -120 }, now);
        }
        assert!(main.sync_transient(&mut child, origin, now));
        assert!(host.route(stage_event(&mut main)));
    }
    assert!(custom(&host, "report", None));
    resume.open();
    assert_eq!(text(&host), "4:end");
}

#[test]
fn diagnostics_resolve_activity_channels_before_reporting_detached_members() {
    use island_core::activity::{DetachedGroup, Placement};
    let f = Fixture::new();
    f.plugin_with_header(
        "test",
        "==Channels==\nnews={kind='alert'}\nlive={kind='activity',resident='on_demand'}\n==/Channels==\n",
        r#"for _, name in ipairs({'live', 'missing', 'news'}) do
            island.activity {id=name, channel=name}
        end"#,
    );
    fs::write(
        f.dir.join("config.toml"),
        "[plugins.test.channels.default]\nresident='off'",
    )
    .unwrap();
    let host = f.start();
    let group = DetachedGroup {
        members: ["live", "missing", "news"]
            .map(|name| ActivityId::new("test", name))
            .into(),
        placement: Placement::clamped(0.2, 0.8),
    };
    for _ in &group.members {
        assert!(matches!(next(&host), HostCommand::Upsert(_)));
    }
    host.router().set_placements(std::slice::from_ref(&group));
    // 呈现通知可晚于策略重扫；关闭后不能再用旧通知或记忆的 Placement 报告活跃。
    assert!(host.send(
        "test",
        PluginEvent::Presentation("news".into(), Some(Presentation::Compact))
    ));
    let snapshot = host.diagnostics();
    assert_eq!(snapshot.placements, [group]);
    let activities = &snapshot.plugins[0].activities;
    assert_eq!(activities.len(), 3);
    for a in activities {
        let live = &*a.id == "live";
        assert_eq!(a.detached, live, "{}", a.id);
        assert_eq!(&*a.channel, if live { "live" } else { "default" });
        assert!(a.presentation.is_none());
    }
}

#[test]
fn diagnostics_coalesce_changes_and_route_faults_after_the_generation_exits() {
    use island_core::{
        activity::{DetachedGroup, Placement},
        arbiter::Owner,
        layout::{Identity, NodeId, Slot, ViewPath},
        prefs::PluginHealth,
        stage::StageEvent,
    };
    let f = Fixture::new();
    f.install_fault_module();
    fs::write(
        f.dir.join("config.toml"),
        "auto_hide_dock = true\n[shortcuts]\n'host.pause' = 'Win+L'",
    )
    .unwrap();
    plugin(
        &f,
        r#"
        local ticket = island.on("settings", function() end)
        island.preview(function() return { view={ minimal=island.ui.text("real") } } end)
        island.on("fail", function()
            ticket:cancel()
            require "fault"
        end)
        publish("ready")
    "#,
    );
    let mut host = f.start();
    assert_eq!(text(&host), "ready");
    let router = host.router();
    let changes = router.subscribe_diagnostics().unwrap();
    let handle = HANDLE(changes.wake_handle().as_raw_handle());
    let next_snapshot = || {
        // SAFETY: 订阅持有手动复位事件；等待本身不能消费更新。
        assert_eq!(unsafe { WaitForSingleObject(handle, 5000) }, WAIT_OBJECT_0);
        changes.try_take(Some("test")).unwrap()
    };
    let first = next_snapshot();
    assert!(!first.scanning && first.globals.auto_hide_dock);
    assert_eq!(first.globals.hotkey_error.unwrap().line, Some(2));
    assert!(first.plugins[0].capabilities.preview);
    assert!(first.plugins[0].listens_to_settings);
    assert!(changes.try_take(None).is_none());

    let group = DetachedGroup {
        members: vec![
            ActivityId::new("test", "main"),
            ActivityId::new("offline", "old"),
        ],
        placement: Placement::clamped(0.2, 0.8),
    };
    router.set_placements(std::slice::from_ref(&group));
    let present = || PluginEvent::Presentation("main".into(), Some(Presentation::Minimal));
    assert!(host.send("test", present()));
    let visible = next_snapshot();
    assert_eq!(visible.placements, [group]);
    let main = &visible.plugins[0].activities[0];
    assert!(main.detached);
    assert_eq!(main.presentation, Some(Presentation::Minimal));
    assert!(host.send("test", present()));
    assert!(changes.try_take(None).is_none());
    assert!(custom(&host, "fail", None));
    let banner = loop {
        if let HostCommand::Alert(alert) = next(&host) {
            break alert;
        }
    };
    assert!(matches!(
        next_snapshot().plugins[0].health,
        PluginHealth::Fatal { .. }
    ));
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    assert!(next_snapshot().plugins[0].generation.is_none());
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(router.set_host_action_handler(move |action| tx.send(action).unwrap()));
    let button = banner.views.expanded.bottom.unwrap();
    assert!(matches!(button.kind, ViewKind::Button { .. }));
    assert!(host.route(StageEvent::Click {
        owner: Owner::Alert(banner.id),
        toggle: None,
        node: NodeId::Stable(Identity::Key(button.common.key.unwrap())),
        path: ViewPath {
            generation: 0,
            slot: Slot::Bottom,
            children: Default::default()
        },
    }));
    assert!(
        matches!(rx.try_recv().unwrap(), island_script::HostAction::Alert(id) if &*id == "test")
    );
}

fn custom(host: &PluginHost, name: &str, payload: Option<Vec<u8>>) -> bool {
    host.send(
        "test",
        PluginEvent::Custom {
            name: name.into(),
            payload,
        },
    )
}

fn post(handle: u64, name: &CStr, bytes: Option<&[u8]>) -> i32 {
    let (ptr, len) = bytes.map_or((ptr::null(), 0), |b| (b.as_ptr().cast(), b.len()));
    // SAFETY: Event is terminated. Optional bytes stay readable until post has copied them.
    unsafe { (ISLAND_API.post)(handle, name.as_ptr(), ptr, len) }
}

#[test]
fn native_posts_and_a_registered_win32_event_wake_the_plugin_thread() {
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        local event = ffi.C.CreateEventW(nil,0,0,nil)
        assert(event ~= nil)
        local owner = ffi.C.GetCurrentThreadId()
        island.wait(-1, function() error("unexpected process exit") end):cancel()
        local ticket
        ticket = island.wait(event, function()
            assert(ffi.C.GetCurrentThreadId() == owner)
            ticket:cancel()
            publish("signaled")
        end)
        island.on("bytes", function(p)
            assert(ffi.C.GetCurrentThreadId() == owner)
            if p == nil then publish("nil")
            elseif #p == 0 then publish("empty")
            else assert(p == "\0\255bin"); publish("bytes") end
        end)
        island.on("unload",function() assert(ffi.C.CloseHandle(event) ~= 0) end)
        publish(tonumber(ffi.cast("uintptr_t",event)))
    "#,
    );
    let mut host = f.start();
    let event = text(&host).parse::<usize>().unwrap();
    let g = host.generation("test").unwrap();
    assert!((1..1 << 53).contains(&g.handle));
    assert_eq!(ISLAND_API.abi_version, 2);
    assert_eq!(ISLAND_API.size as usize, size_of_val(&ISLAND_API));
    assert_ne!(g.thread_id.load(Ordering::Acquire), 0);
    thread::spawn(move || {
        // SAFETY: The plugin retains this event until unload, which follows all assertions.
        unsafe { SetEvent(HANDLE(event as *mut _)) }.unwrap();
    })
    .join()
    .unwrap();
    assert_eq!(text(&host), "signaled");
    for (payload, expected) in [
        (None, "nil"),
        (Some(&b""[..]), "empty"),
        (Some(&b"\0\xffbin"[..]), "bytes"),
    ] {
        assert_eq!(post(g.handle, c"bytes", payload), 0);
        assert_eq!(text(&host), expected);
    }
    // SAFETY: A null pointer with a positive length is an invalid ABI argument, checked before copying.
    assert!((unsafe { (ISLAND_API.post)(g.handle, c"bytes".as_ptr(), ptr::null(), 1) }) < 0);
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    assert!(post(g.handle, c"bytes", None) < 0);
    assert!(!g.is_active() && !g.abandoned.load(Ordering::Acquire));
}

#[test]
fn a_signaled_manual_reset_wait_yields_to_another_handle_and_unload() {
    let second = Gate::new();
    let unloaded = Gate::new();
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        local hot = ffi.C.CreateEventW(nil,1,1,nil)
        assert(hot ~= nil)
        local ack = "first"
        island.wait(hot, function()
            if ack then publish(ack); ack = nil end
        end)
        assert(ffi.C.CloseHandle(hot) ~= 0) -- island.wait retains its signaled duplicate
        island.wait({second}, function() ack = "first after second" end)
        island.on("unload", function() signal({unloaded}) end)
    "#,
            second = second.raw(),
            unloaded = unloaded.raw(),
        ),
    );
    let mut host = f.start();
    assert_eq!(text(&host), "first");
    second.open();
    assert_eq!(text(&host), "first after second");
    assert!(host.send("test", PluginEvent::Unload));
    unloaded.wait();
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn a_continuously_refilled_win32_queue_yields_to_a_timer_and_the_inbox() {
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        ffi.cdef [[
            typedef intptr_t (*WndProc)(void*, unsigned int, uintptr_t, intptr_t);
            typedef struct { unsigned int style; WndProc proc; int clsExtra, wndExtra;
                void *instance, *icon, *cursor, *background;
                const char *menu, *name; } TestClass;
            void* GetModuleHandleA(const char*);
            unsigned short RegisterClassA(const TestClass*);
            int UnregisterClassA(const char*,void*);
            void* CreateWindowExA(unsigned long,const char*,const char*,unsigned long,
                int,int,int,int,void*,void*,void*,void*);
            intptr_t DefWindowProcA(void*,unsigned int,uintptr_t,intptr_t);
            int PostMessageA(void*,unsigned int,uintptr_t,intptr_t);
            int DestroyWindow(void*);
        ]]
        local user = ffi.load("user32")
        local owner = ffi.C.GetCurrentThreadId()
        local className = "IslandRuntimeTest"..island.native_handle()
        local instance = ffi.C.GetModuleHandleA(nil)
        local received = false
        island.on("ping", function() received = true end)
        local proc = ffi.cast("WndProc", function(hwnd, msg, w, l)
            local ok, result = pcall(function()
                if msg == 0x8001 then
                    assert(ffi.C.GetCurrentThreadId() == owner)
                    if received then
                        publish("inbox")
                    else
                        -- Queue the successor before returning, including on the first dispatch.
                        assert(user.PostMessageA(hwnd,msg,0,0) ~= 0)
                        if w ~= 0 then
                            island.after(0, function() publish("timer "..tonumber(w)) end)
                        end
                    end
                    return 0
                end
                return user.DefWindowProcA(hwnd,msg,w,l)
            end)
            return ok and result or 0
        end)
        local function create()
            local class = ffi.new("TestClass")
            class.proc, class.name, class.instance = proc, className, instance
            assert(user.RegisterClassA(class) ~= 0)
            return user.CreateWindowExA(0,className,"",0,0,0,0,0,ffi.cast("void*",-3),nil,instance,nil)
        end
        jit.off(create,true)
        local hwnd = create()
        assert(hwnd ~= nil)
        local function cleanup()
            assert(user.DestroyWindow(hwnd) ~= 0)
            assert(user.UnregisterClassA(className,instance) ~= 0)
            proc:free()
        end
        jit.off(cleanup,true)
        island.on("unload",cleanup)
        publish(tonumber(ffi.cast("uintptr_t",hwnd)))
    "#,
    );
    let mut host = f.start();
    let hwnd = HWND(text(&host).parse::<usize>().unwrap() as *mut _);
    // SAFETY: This is our plugin's live message-only window. No pointer payload crosses threads.
    unsafe { PostMessageW(Some(hwnd), WM_APP + 1, WPARAM(42), LPARAM(0)) }.unwrap();
    assert_eq!(text(&host), "timer 42");
    assert!(custom(&host, "ping", None));
    assert_eq!(text(&host), "inbox");
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn both_mailboxes_coalesce_and_the_outbox_event_tracks_readiness() {
    let (ready, release) = (Gate::new(), Gate::new());
    let f = Fixture::new();
    f.plugin_with_header(
        "test",
        "==Settings==\nkey = { type='text', label='Key', default='' }\n==/Settings==\n",
        &format!(
            r#"{SETUP}
        local a = island.activity {{state={{n=0}}, view=function(s)
            return {{minimal=island.ui.text(tostring(s.n))}} end}}
        for i=1,1000 do a:set {{n=i}} end
        local seen = {{}}
        island.on("presentation",function(id,p) table.insert(seen, id.."="..tostring(p)) end)
        island.on("settings",function(t)
            assert(t == island.settings); table.insert(seen, t.key)
        end)
        island.on("flush",function() publish(table.concat(seen,",")); seen={{}} end)
        signal({}); wait({})
    "#,
            ready.raw(),
            release.raw()
        ),
    );
    let host = f.start();
    ready.wait();
    let wake = HANDLE(host.wake_handle().as_raw_handle());
    // SAFETY: PluginHost owns this manual-reset event throughout the test.
    assert_eq!(unsafe { WaitForSingleObject(wake, 0) }, WAIT_OBJECT_0);
    assert_eq!(text(&host), "1000");
    assert!(host.drain().is_empty());
    // SAFETY: Same live event, now with no pending output.
    assert_eq!(unsafe { WaitForSingleObject(wake, 0) }, WAIT_TIMEOUT);
    let present = |id: &str, p| assert!(host.send("test", PluginEvent::Presentation(id.into(), p)));
    let settings = |value: &str| {
        let t = host.plugins()[0]
            .validate_settings(&toml::toml! { key = value })
            .unwrap();
        assert!(host.send("test", PluginEvent::Settings(t)));
    };
    for i in 0..1000 {
        present(
            "main",
            Some(if i % 2 == 0 {
                Presentation::Compact
            } else {
                Presentation::Minimal
            }),
        );
    }
    present("other", Some(Presentation::Expanded));
    settings("old");
    settings("new");
    assert!(custom(&host, "flush", None));
    release.open();
    assert_eq!(text(&host), "main=minimal,other=expanded,new");
    present("main", Some(Presentation::Compact));
    present("other", None);
    assert!(custom(&host, "flush", None));
    assert_eq!(text(&host), "main=compact,other=nil");
}

#[test]
fn reload_delivers_a_pending_finish_before_the_successors_upsert() {
    let f = Fixture::new();
    let finished = Gate::new();
    plugin(
        &f,
        &format!(
            r#"
        local a = island.activity {{id = "finished"}}
        island.activity {{id = "kept"}}
        island.on("finish", function()
            a:finish()
            island.activity {{id = "never-shown"}}:finish()
            signal({})
        end)
    "#,
            finished.raw()
        ),
    );
    let mut host = f.start();
    for id in ["finished", "kept"] {
        assert!(matches!(next(&host), HostCommand::Upsert(a) if &*a.id.id == id));
    }
    assert!(custom(&host, "finish", None));
    finished.wait();
    f.plugin("test", "island.activity {id = 'finished'}");
    let successor = discover(&f.dir).unwrap().plugins.pop().unwrap();
    // SAFETY: The successor is the trusted single-Activity script written above.
    let previous = unsafe { host.reload(successor, None) }.unwrap();
    assert_eq!(previous, UnloadResult::Exited);
    assert_eq!(
        next(&host),
        HostCommand::End(ActivityId::new("test", "finished"))
    );
    assert!(matches!(next(&host), HostCommand::Upsert(a) if &*a.id.id == "finished"));
    assert!(host.try_recv().is_none());
}

#[test]
fn a_stalled_plugin_evicts_the_oldest_ordinary_events() {
    let (ready, release) = (Gate::new(), Gate::new());
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        local first, last, n = nil, nil, 0
        island.on("n",function(payload)
            first = first or payload; last = payload; n = n+1
        end)
        island.on("flush",function() publish(first..","..last..","..n) end)
        signal({}); wait({})
    "#,
            ready.raw(),
            release.raw()
        ),
    );
    let host = f.start();
    ready.wait();
    for i in 0..1000 {
        assert!(custom(&host, "n", Some(i.to_string().into_bytes())));
    }
    assert!(custom(&host, "flush", None));
    release.open();
    assert_eq!(text(&host), "745,999,255");
}

#[test]
fn clock_at_defers_expired_targets_and_recovers_after_a_callback_error() {
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        local paused = island.clock{position_ms=10, rate=0}
        local ready, sibling
        local calls = 0
        paused:at(10, function()
            assert(ready)
            calls = calls + 1
            sibling:cancel()
            local live = island.clock{position_ms=20, rate=2}
            live:at(30, function()
                assert(live:now_ms() >= 30)
                publish("recovered "..calls)
            end)
            error("clock callback failed once")
        end)
        sibling = paused:at(9, function() calls = calls + 10 end)
        ready = true
    "#,
    );
    let mut host = f.start();
    assert!(matches!(next(&host), HostCommand::Alert(_)));
    assert_eq!(text(&host), "recovered 1");
    let logs = &host.diagnostics().plugins[0].recent_log;
    assert_eq!(logs.len(), 1);
    assert!(logs[0].message.contains("clock callback failed once"));
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn blocking_sections_suspend_and_restart_the_monotonic_execution_clock() {
    let step = Gate::new();
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        ffi.cdef [[typedef struct {{
            uint32_t abi_version, size; void* post; void* log;
            void (*busy_begin)(uint64_t); void (*busy_end)(uint64_t);
        }} TestApi;]]
        local api = ffi.cast("const TestApi*",island.native_api())
        local h = island.native_handle()
        assert(api.abi_version == 2 and api.size == ffi.sizeof("TestApi"))
        api.busy_begin(h); api.busy_begin(h); publish("nested"); wait({gate})
        api.busy_end(h); publish("outer"); wait({gate})
        api.busy_end(h); api.busy_end(h); publish("running"); wait({gate})
        local t
        t = island.after(0,function() t:cancel(); publish("timer") end)
    "#,
            gate = step.raw()
        ),
    );
    let mut host = f.start();
    let g = host.generation("test").unwrap();
    for (label, depth) in [("nested", 2), ("outer", 1), ("running", 0)] {
        assert_eq!(text(&host), label);
        assert_eq!(g.busy_depth.load(Ordering::Acquire), depth);
        assert_eq!(g.busy_for().is_some(), depth == 0);
        step.open();
    }
    assert_eq!(text(&host), "timer");
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    assert!(g.busy_for().is_none());
}

#[test]
fn configuration_updates_a_listener_in_place_then_reloads_after_cancellation() {
    let f = Fixture::new();
    f.plugin_with_header(
        "test",
        "==Settings==\nvalue = { type='text', label='Value', default='first' }\n==/Settings==\n",
        &format!(
            r#"{SETUP}
        local sub
        sub = island.on("settings",function(s)
            sub:cancel(); sub:cancel()
            assert(s == island.settings)
            publish("changed "..s.value)
        end)
        island.on("confirm", function() publish("confirmed") end)
        publish(island.settings.value)
    "#
        ),
    );
    let mut host = f.start();
    assert_eq!(text(&host), "first");
    let first = host.generation("test").unwrap().handle;
    let settings = host.plugins()[0]
        .validate_settings(&toml::toml! { value = "second" })
        .unwrap();
    // SAFETY: Only this test's source and native paths participate in either update.
    let updated = unsafe { host.update_settings("test", settings, None) }.unwrap();
    assert_eq!(updated, SettingsUpdate::Applied);
    assert_eq!(text(&host), "changed second");
    assert!(custom(&host, "confirm", None));
    assert_eq!(text(&host), "confirmed");
    let info = &host.diagnostics().plugins[0];
    assert_eq!(info.settings_revision, 1);
    assert!(!info.listens_to_settings);
    assert_eq!(host.generation("test").unwrap().handle, first);
    let settings = host.plugins()[0]
        .validate_settings(&toml::toml! { value = "third" })
        .unwrap();
    // SAFETY: Re-run the same trusted fixture after it cancels its last settings listener.
    let updated = unsafe { host.update_settings("test", settings, None) }.unwrap();
    assert_eq!(updated, SettingsUpdate::Reloaded(UnloadResult::Exited));
    assert!(host.generation("test").unwrap().handle > first);
    assert!(post(first, c"stale", None) < 0);
    assert_eq!(
        text(&host),
        "third",
        "the old Activity must remain for Stage's reload grace"
    );
    assert!(host.drain().is_empty());
}

#[test]
fn unload_runs_remaining_listeners_after_an_error_and_closes_lua_on_the_owner() {
    let finalizer = Gate::new();
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        local order, thread = "", ffi.C.GetCurrentThreadId()
        local function same_thread() assert(thread == ffi.C.GetCurrentThreadId()) end
        island.on("unload",function() same_thread(); order = order.."1"; error("unload failed") end)
        island.on("unload",function() same_thread(); order = order.."2"; error("another error") end)
        keep = newproxy(true)
        getmetatable(keep).__gc = function()
            if ffi.C.GetCurrentThreadId() == thread and order == "12" then signal({}) end
        end
        publish("ready")
    "#,
            finalizer.raw()
        ),
    );
    let mut host = f.start();
    assert_eq!(text(&host), "ready");
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    finalizer.wait();
    let commands = host.drain();
    assert_eq!(commands.len(), 2);
    assert!(commands.contains(&HostCommand::End(ActivityId::new("test", "main"))));
    assert!(
        commands
            .iter()
            .any(|c| matches!(c,HostCommand::Alert(a) if &*a.channel == "host"))
    );
}

#[test]
fn timeout_revokes_output_and_abi_before_a_successor_starts() {
    let (entered, release, collected) = (Gate::new(), Gate::new(), Gate::new());
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        -- Only lua_close can finalize this reachable proxy.
        sentinel = newproxy(true)
        getmetatable(sentinel).__gc = function() signal({}) end
        island.on("unload", function()
            signal({}); wait({}); publish("late","obsolete")
        end)
        publish("original")
    "#,
            collected.raw(),
            entered.raw(),
            release.raw()
        ),
    );
    let mut host = f.start();
    assert_eq!(text(&host), "original");
    let old = host.generation("test").unwrap();
    assert!(host.send("test", PluginEvent::Unload));
    entered.wait();
    assert!(old.busy_for().is_some());
    assert!(post(old.handle, c"late", None) < 0);
    assert_eq!(
        host.unload_with_timeout("test", Duration::from_millis(10)),
        UnloadResult::Abandoned
    );
    assert!(old.abandoned.load(Ordering::Acquire));
    assert_eq!(
        next(&host),
        HostCommand::End(ActivityId::new("test", "main"))
    );
    plugin(&f, "publish('successor')");
    let spec = discover(&f.dir).unwrap().plugins.pop().unwrap();
    // SAFETY: This generation runs only the replacement script above.
    unsafe { host.load(spec, None) }.unwrap();
    assert_eq!(text(&host), "successor");
    assert!(host.generation("test").unwrap().handle > old.handle);
    release.open();
    collected.wait();
    assert!(
        host.try_recv().is_none(),
        "abandoned output reached the new generation"
    );
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn settings_reload_reports_an_abandoned_native_generation() {
    let (release, collected) = (Gate::new(), Gate::new());
    let f = Fixture::new();
    f.plugin_with_header(
        "test",
        "==Settings==\nupdated = { type='toggle', label='Updated', default=false }\n==/Settings==\n",
        &format!(
            r#"{SETUP}
        if not island.settings.updated then
            sentinel = newproxy(true)
            getmetatable(sentinel).__gc = function() signal({}) end
            island.on("unload", function() error("old generation's queued alert") end)
            island.on("unload", function() wait({}) end)
        end
        publish(island.settings.updated and "new" or "old")
    "#,
            collected.raw(),
            release.raw()
        ),
    );
    let mut host = f.start();
    assert_eq!(text(&host), "old");
    let previous = host.generation("test").unwrap();
    let settings = host.plugins()[0]
        .validate_settings(&toml::toml! { updated = true })
        .unwrap();
    // SAFETY: Both generations use the controlled Lua source and wait handles above.
    let result = unsafe { host.update_settings("test", settings, None) }.unwrap();
    assert_eq!(result, SettingsUpdate::Reloaded(UnloadResult::Abandoned));
    assert!(previous.abandoned.load(Ordering::Acquire));
    assert!(post(previous.handle, c"stale", None) < 0);
    assert_eq!(text(&host), "new");
    assert!(matches!(
        host.diagnostics().plugins[0].health,
        island_core::prefs::PluginHealth::Warning {
            abandoned_generations: 1,
            ..
        }
    ));
    release.open();
    collected.wait();
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn unloading_releases_a_producer_waiting_for_outbox_space() {
    let ready = Gate::new();
    let f = Fixture::new();
    plugin(
        &f,
        &format!(
            r#"
        for i=1,256 do island.activity {{id=tostring(i)}} end
        signal({}); island.activity {{id="overflow"}}
        island.on("unload",function() end)
    "#,
            ready.raw()
        ),
    );
    let mut host = f.start();
    ready.wait();
    for _ in 0..300 {
        assert!(custom(&host, "unused", None));
    }
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    assert!(
        host.drain().is_empty(),
        "none of this generation's snapshots reached the host"
    );
}

#[test]
fn failed_top_level_stops_dispatch_but_runs_registered_cleanup() {
    use island_core::prefs::PluginHealth;
    let f = Fixture::new();
    let closed = Gate::new();
    for body in ["local =", "error('incomplete startup')"] {
        plugin(
            &f,
            &format!(
                r#"
                island.on("unload", function() signal({}); error("cleanup") end)
                island.preview(function() return nil end)
                island.after(0, function() publish("timer") end)
                {body}
            "#,
                closed.raw()
            ),
        );
        let mut host = f.start();
        let HostCommand::Alert(alert) = next(&host) else {
            panic!("expected startup failure")
        };
        let ViewKind::Text(banner) = &alert.views.expanded.center.unwrap().kind else {
            panic!()
        };
        assert!(banner.content.contains("启动失败") && banner.content.contains("「重载」"));
        let info = &host.diagnostics().plugins[0];
        assert!(matches!(&info.health, PluginHealth::Fatal { error }
            if error.contains("启动失败") && !error.contains("cleanup")));
        assert!(!info.capabilities.preview);
        assert!(!custom(&host, "late", None));
        assert_eq!(host.unload("test"), UnloadResult::Exited);
        assert!(host.drain().is_empty());
    }
    closed.wait();
}

#[test]
fn lua_text_and_tracebacks_cannot_turn_a_callback_into_a_native_failure() {
    use island_core::prefs::PluginHealth;
    let f = Fixture::new();
    plugin(
        &f,
        r#"
        island.on("fail", function() error("C++ exception") end)
        island.on("fail", function() error("C++ exception", 0) end)
        island.on("fail", function() error("C++ exception\nstack traceback:\nordinary", 0) end)
        island.on("fail", assert(loadstring([[
            island.ui.canvas(1, 1, function() error("ordinary") end)
        ]], "@C++ exception.lua")))
        island.on("fail", function() publish("still running") end)
    "#,
    );
    let mut host = f.start();
    assert!(custom(&host, "fail", None));
    assert!(matches!(next(&host), HostCommand::Alert(_)));
    assert!(host.generation("test").unwrap().is_active());
    assert_eq!(text(&host), "still running");
    assert!(matches!(
        host.diagnostics().plugins[0].health,
        PluginHealth::Warning {
            recent_errors: 4,
            ..
        }
    ));
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}

#[test]
fn a_fatal_callback_after_a_lua_error_reports_and_retires_only_its_generation() {
    fn banner_text(alert: &AlertSnapshot) -> &str {
        assert_eq!(alert.id, ActivityId::new(HOST_ALERT_CHANNEL, "test"));
        assert_eq!(&*alert.channel, HOST_ALERT_CHANNEL);
        let ViewKind::Text(text) = &alert.views.expanded.center.as_ref().unwrap().kind else {
            panic!("expected a text banner")
        };
        &text.content
    }

    let done = Gate::new();
    let f = Fixture::new();
    f.install_fault_module();
    plugin(
        &f,
        &format!(
            r#"
        island.on("fail",function() error("recoverable callback") end)
        island.on("fault",function() require "fault" end)
        island.on("fault",function() publish("should never run") end)
        island.on("unload",function() error("cleanup failed") end)
        island.on("unload",function() error("secondary cleanup C++ exception") end)
        island.on("unload",function() signal({}) end)
        publish("ready")
    "#,
            done.raw()
        ),
    );
    f.plugin(
        "healthy",
        "island.on('ping',function() island.activity {} end)",
    );
    for prior_lua_error in [true, false] {
        let mut host = f.start();
        assert_eq!(text(&host), "ready");
        let old = host.generation("test").unwrap();
        if prior_lua_error {
            assert!(custom(&host, "fail", None));
            let HostCommand::Alert(error) = next(&host) else {
                panic!("expected the recoverable error Alert")
            };
            assert!(banner_text(&error).contains("recoverable callback"));
            let info = host
                .diagnostics()
                .plugins
                .into_iter()
                .find(|p| p.spec.id == "test")
                .unwrap();
            assert!(matches!(
                info.health,
                island_core::prefs::PluginHealth::Warning {
                    recent_errors: 1,
                    ..
                }
            ));
            assert!(
                info.recent_log
                    .last()
                    .unwrap()
                    .message
                    .contains("recoverable callback")
            );
            assert!(old.is_active());
        }
        assert!(custom(&host, "fault", None));
        done.wait();
        assert!(!old.is_active());
        let info = host.diagnostics();
        assert!(
            matches!(&info.plugins.iter().find(|p| p.spec.id == "test").unwrap().health,
            island_core::prefs::PluginHealth::Fatal { error } if error.contains("C++ 异常") && !error.contains("secondary cleanup"))
        );
        assert!(
            info.plugins
                .iter()
                .find(|p| p.spec.id == "healthy")
                .unwrap()
                .recent_log
                .is_empty()
        );
        assert!(post(old.handle, c"fault", None) < 0);
        assert_eq!(host.unload("test"), UnloadResult::Exited);
        let commands = host.drain();
        assert_eq!(commands.len(), 2, "{commands:?}");
        assert!(commands.contains(&HostCommand::End(ActivityId::new("test", "main"))));
        let fatal = commands
            .iter()
            .find_map(|c| match c {
                HostCommand::Alert(a) => Some(banner_text(a)),
                _ => None,
            })
            .expect("fatal host Alert");
        assert!(
            fatal.contains("已停用") && fatal.contains("C++ 异常"),
            "{fatal}"
        );
        assert!(!fatal.contains("secondary cleanup"), "{fatal}");
        send_event(&host, "healthy", "ping");
        assert!(matches!(next(&host), HostCommand::Upsert(s) if &*s.id.plugin == "healthy"));
        assert_eq!(host.unload("healthy"), UnloadResult::Exited);
    }
}

#[test]
fn lua_modules_and_generation_native_paths_resolve_independently() {
    let f = Fixture::new();
    // 默认根中的分号与 canonicalize 产生的 \\?\ 均是路径字面量，不是 Lua 搜索模板。
    let source = f.dir.join("plugins/模块;runtime");
    fs::create_dir_all(source.join("inner")).unwrap();
    fs::write(
        source.join("inner/init.lua"),
        "return require('sibling') * 2",
    )
    .unwrap();
    fs::write(source.join("sibling.lua"), "return 21").unwrap();
    f.plugin(
        "test",
        &format!(
            r#"{SETUP}
        local value = require "inner"
        assert(value == 42)
        assert(require("./sibling") == 21)
        local ok, err = pcall(require, "missing.child")
        assert(not ok and tostring(err):find([[模块;runtime\missing\child.lua]], 1, true))
        local extra = [[{}]]
        package.path = package.path .. ";" .. extra
        assert(require([=[.\inner]=]) == 42 and require("mapped") == 21)
        package.path = extra .. ";" .. package.path
        package.loaded.sibling = nil
        assert(require("sibling") == 7)
        package.path = [[{}]]
        assert(require("other") == 21)
        -- 自定义搜索路径不应抢先加载或遮蔽可选的呈现模块。
        assert(package.loaded["island.presentation"] == nil)
        local p = require "island.presentation"
        assert(type(p.activity) == "function" and p == require "island.presentation")
        publish(table.concat({{package.cpath, island.native("./module.dll"),
            island.native("sub/child.dll")}}, "\n"))
    "#,
            f.dir.join("extra/?.lua").display(),
            f.dir.join("extra/mapped.lua").display()
        ),
    );
    fs::create_dir(f.dir.join("extra")).unwrap();
    fs::write(f.dir.join("extra/mapped.lua"), "return 21").unwrap();
    fs::write(f.dir.join("extra/sibling.lua"), "return 7").unwrap();
    fs::rename(f.dir.join("plugins/test.lua"), source.join("init.lua")).unwrap();
    let spec = discover(&f.dir.canonicalize().unwrap())
        .unwrap()
        .plugins
        .pop()
        .unwrap();
    let native = f.dir.join("shadow").join("test").join("42");
    let mut host = PluginHost::new().unwrap();
    // SAFETY: The fixture supplied the entire directory plugin and its Lua modules.
    unsafe { host.load(spec, Some(&native)) }.unwrap();
    assert_eq!(
        text(&host),
        format!(
            "{}\n{}\n{}",
            native.join("?.dll").display(),
            native.join("module.dll").display(),
            native.join("sub").join("child.dll").display()
        )
    );
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}
