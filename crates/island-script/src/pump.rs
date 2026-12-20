use crate::{
    GenerationState, PluginEvent, PluginSpec,
    discovery::settings_table,
    host::HostActions,
    http::Http,
    mailbox::{Sender, diagnostic_banner},
    native,
    prefs::{ConfigWriter, Preferences},
    publication::{self, Publications},
    subscriptions::Subscriptions,
    trusted_vm, ui,
};
use island_core::{
    arbiter::Owner,
    layout::{Identity, NodeId},
};
use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table};
use std::{
    cell::{Cell, OnceCell},
    collections::HashMap,
    ops::ControlFlow,
    path::Path,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};
use windows::Win32::{
    Foundation::{WAIT_ABANDONED_0, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE,
        PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

type Flow = ControlFlow<()>;

pub(crate) struct Apartment;
impl Apartment {
    pub(crate) fn new() -> windows::core::Result<Self> {
        // SAFETY: This freshly spawned OS thread owns its COM initialization through Drop.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: This runs once on the initialized thread, after Lua and its WIC objects drop.
        unsafe { CoUninitialize() };
    }
}

// Windows x64 上 LuaJIT 捕获 C++ 异常时绕过 mlua 的 traceback 处理器，只留下裸错误。
// 只认解包后的完整运行时错误；Lua 的 error(..., 0) 仍带堆栈，不能按首行或子串判断。
pub(crate) fn native_exception(error: &mlua::Error) -> bool {
    matches!(
        error.chain().last().and_then(|cause| cause.downcast_ref()),
        Some(mlua::Error::RuntimeError(message)) if message == "C++ exception"
    )
}

pub(crate) fn error_message(error: &mlua::Error) -> String {
    // 外层回调的堆栈也可能含有插件输入，敏感错误不格式化整条错误链。
    if native_exception(error) {
        "原生模块抛出 C++ 异常".into()
    } else if error.downcast_ref::<crate::CredentialError>().is_some() {
        "凭据操作失败".into()
    } else {
        error.to_string()
    }
}

pub(crate) struct Worker {
    state: Arc<GenerationState>,
    out: Sender,
    callback_alerted: Cell<bool>,
    config_writer: ConfigWriter,
    host_actions: HostActions,
}

impl Worker {
    pub fn start_failed(&self, message: &str) {
        self.fatal(&format!(
            "启动失败，修复后请在插件详情中点击「重载」。{message}"
        ));
    }

    pub fn new(
        state: Arc<GenerationState>,
        out: Sender,
        config_writer: ConfigWriter,
        host_actions: HostActions,
    ) -> Self {
        Self {
            state,
            out,
            callback_alerted: Cell::new(false),
            config_writer,
            host_actions,
        }
    }

    pub fn run(
        &self,
        spec: PluginSpec,
        native_dir: &Path,
        initialized: Option<crate::supervisor::Initialization>,
    ) {
        let _com = match Apartment::new() {
            Ok(com) => com,
            Err(e) => {
                self.start_failed(&e.to_string());
                return;
            }
        };
        // SAFETY: Peek initializes this thread's queue; MSG is writable. Publish the ID only
        // after PostThreadMessageW can reach it.
        unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            self.state
                .thread_id
                .store(GetCurrentThreadId(), Ordering::Release);
        }
        if !self.state.is_active() {
            return;
        }
        // A module first requested by a finalizer also stays loaded until lua_close returns.
        let modules = Rc::new(native::Modules::default());
        // SAFETY: PluginHost's loader requires trusted plugins and native modules. Only this
        // OS thread enters, owns and closes this generation's VM.
        let lua = unsafe { trusted_vm() };
        if let Err(e) = self.run_vm(&lua, spec, native_dir, initialized, &modules) {
            self.start_failed(&error_message(&e));
        }
        self.out.retire();
        self.state.executing(|| {
            drop(lua);
            drop(modules);
        });
    }

    fn run_vm(
        &self,
        lua: &Lua,
        spec: PluginSpec,
        native_dir: &Path,
        initialized: Option<crate::supervisor::Initialization>,
        modules: &Rc<native::Modules>,
    ) -> mlua::Result<()> {
        let source_dir = spec
            .source
            .parent()
            .expect("discovered entry has a directory");
        let package: Table = lua.globals().get("package")?;
        // 按需加载内置 SDK，不使用的插件不编译源码，也无需额外搜索路径。
        let preload = package.get::<Table>("preload")?;
        let http = Http::install(lua, &preload, self.state.clone())?;
        for (name, source) in [
            (
                "presentation",
                include_str!("../../../sdk/lua/island/presentation.lua"),
            ),
            ("forms", include_str!("../../../sdk/lua/island/forms.lua")),
            (
                "forms.data",
                include_str!("../../../sdk/lua/island/forms/data.lua"),
            ),
            (
                "forms.rules",
                include_str!("../../../sdk/lua/island/forms/rules.lua"),
            ),
        ] {
            preload.set(
                format!("island.{name}"),
                lua.create_function(move |lua, ()| {
                    lua.load(source)
                        .set_name(format!("@island/{name}.lua"))
                        .eval::<Table>()
                })?,
            )?;
        }
        native::install_loaders(lua, package, source_dir, native_dir, modules)?;
        let island = lua.create_table()?;
        island.set("settings", settings_table(lua, &spec.settings)?)?;
        install_log(lua, &island, &self.state)?;
        let credentials = crate::Credentials::for_plugin(&spec).map_err(mlua::Error::external)?;
        island.set("secrets", credentials.lua_table(lua, &self.state)?)?;
        native::install(lua, &island, native_dir, self.state.handle)?;
        let subs =
            Subscriptions::install(lua, &island, self.state.clone(), spec.notification_key())?;
        island.set("ui", ui::install(lua, source_dir, self.state.handle)?)?;
        // 每代在插件线程解析一次 Header 图标，桌面与预览只消费已解码的快照。
        use island_core::{
            prefs::PluginIcon,
            view::{Size, View},
        };
        let icon = match &spec.icon {
            Some(PluginIcon::Symbol(id)) => Some(View::symbol(&id.glyph().to_string())),
            Some(PluginIcon::Asset(_)) => spec
                .decode_icon(22.)
                .ok()
                .flatten()
                .map(|image| View::image(image, Some(Size::new(22., 22.)), Some(6.))),
            None => None,
        };
        if let Some(icon) = icon {
            lua.set_app_data(icon);
        }
        let publications =
            publication::install(lua, &island, self.out.clone(), self.host_actions.clone())?;
        let commands = spec.commands.clone();
        let activity_prefix = spec.activity_key_prefix();
        let handlers = install_commands(lua, &island, &spec, &self.state)?;
        let script = spec.script.clone();
        let name = format!("@{}", spec.source.display());
        let prefs = Preferences::install(
            lua,
            &island,
            self.state.clone(),
            spec,
            self.config_writer.clone(),
            credentials,
        )?;
        lua.globals().set("island", &island)?;

        let pump = Pump {
            worker: self,
            lua,
            island,
            subs: &subs,
            http,
            publications,
            handlers,
            prefs,
        };
        // 顶层完整返回后才接收回调。失败也要走下方的卸载路径，让已启动的原生线程退出。
        if self.state.is_active() {
            match self.state.executing(|| {
                lua.load(script.trim_start_matches('\u{feff}'))
                    .set_name(name)
                    .exec()?;
                if pump.handlers.get().is_none() && !commands.is_empty() {
                    return Err(mlua::Error::runtime(
                        "请在初始化时用 island.commands 注册 action",
                    ));
                }
                Ok(())
            }) {
                Ok(()) => {
                    self.state.inbox.initialized();
                    self.out.enable_commands(activity_prefix, &commands);
                }
                Err(e) => self.start_failed(&error_message(&e)),
            }
        }
        drop(initialized);
        if self.state.is_active()
            && let Err(e) = pump.run()
        {
            self.fatal(&error_message(&e));
        }
        self.out.retire();
        let _ = self.call(|| pump.prefs.close());
        // Native workers must have the opportunity to stop before lua_close unloads their DLL.
        for id in subs.listeners("unload") {
            if let Some(f) = subs.callback(id) {
                let _ = self.call(|| f.call(()));
            }
        }
        Ok(())
    }

    fn fatal(&self, message: &str) {
        // 先撤销代次，再通知诊断；卸载期间的后续错误不能覆盖首个致命错误。
        let first = self.state.observations.fatal.set(message.into()).is_ok();
        self.out.retire();
        native::write_log(&self.state, 3, message);
        if first {
            let plugin = &self.state.plugin;
            self.out.send(diagnostic_banner(
                plugin,
                plugin,
                &format!("已停用本代插件 {plugin}。{message}"),
            ));
        }
    }

    fn report(&self, error: mlua::Error) -> Flow {
        let message = error_message(&error);
        if native_exception(&error) {
            self.fatal(&message);
            return Flow::Break(());
        }
        let plugin = &self.state.plugin;
        native::write_log(&self.state, 3, &message);
        if self.state.observations.fatal.get().is_none() && !self.callback_alerted.replace(true) {
            self.out.send(diagnostic_banner(
                plugin,
                plugin,
                &format!("{plugin}: {message}"),
            ));
        }
        Flow::Continue(())
    }

    fn call(&self, f: impl FnOnce() -> mlua::Result<()>) -> Flow {
        match self.state.executing(f) {
            Ok(()) => Flow::Continue(()),
            Err(e) => self.report(e),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.out.retire();
    }
}

struct Pump<'a> {
    worker: &'a Worker,
    lua: &'a Lua,
    island: Table,
    subs: &'a Subscriptions,
    http: Rc<Http>,
    publications: Publications,
    handlers: CommandHandlers,
    prefs: Preferences,
}

impl Pump<'_> {
    fn run(&self) -> mlua::Result<()> {
        let state = &self.worker.state;
        let mut last_wait = None;
        while state.is_active() {
            let (handles, ids, timeout) = self.subs.wait_set(state.inbox.handle(), last_wait);
            // SAFETY: All handles are owned by the inbox or this thread's registrations.
            // No callback mutates the registrations during this non-alertable wait.
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if result == WAIT_FAILED {
                return Err(mlua::Error::external(windows::core::Error::from_thread()));
            }
            if !state.is_active() {
                break;
            }
            let _dispatch = state.enter_dispatch();
            // The OS may return abandoned ownership for a registered mutex as well.
            let index = if result.0 >= WAIT_ABANDONED_0.0 && result != WAIT_TIMEOUT {
                result.0 - WAIT_ABANDONED_0.0
            } else {
                result.0 - WAIT_OBJECT_0.0
            };
            if let Some(&id) = ids.get(index as usize) {
                last_wait = Some(id);
                if let Some(f) = self.subs.callback(id)
                    && self.worker.call(|| f.call(())).is_break()
                {
                    break;
                }
            }
            // Service every ready source class even under continuous native events or messages.
            for _ in 0..state.inbox.batch_len() {
                if !state.is_active() {
                    return Ok(());
                }
                let Some(event) = state.inbox.pop() else {
                    break;
                };
                let flow = match self.dispatch(event) {
                    Ok(flow) => flow,
                    Err(e) => self.worker.report(e),
                };
                if flow.is_break() {
                    return Ok(());
                }
            }
            state.inbox.finish_batch();
            if self.messages().is_break() {
                break;
            }
            for id in self.subs.due(Instant::now()) {
                if !state.is_active() {
                    return Ok(());
                }
                if let Some(f) = self.subs.fire_timer(id)
                    && self.worker.call(|| f.call(())).is_break()
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn messages(&self) -> Flow {
        // A continuously refilled Windows queue must still yield to timers, input and unload.
        for _ in 0..64 {
            if !self.worker.state.is_active() {
                return Flow::Break(());
            }
            let message = self.worker.state.executing(|| {
                let mut msg = MSG::default();
                // SAFETY: Peek, Translate and Dispatch use the same initialized MSG on the
                // thread that owns all target windows and FFI callbacks.
                unsafe {
                    if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        return None;
                    }
                    if msg.message != WM_QUIT {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                Some(msg.message)
            });
            match message {
                None => break,
                Some(WM_QUIT) => return Flow::Break(()),
                _ => (),
            }
        }
        Flow::Continue(())
    }

    fn emit(&self, name: &str, args: impl IntoLuaMulti + Clone) -> Flow {
        for id in self.subs.listeners(name) {
            if !self.worker.state.is_active() {
                return Flow::Break(());
            }
            if let Some(f) = self.subs.callback(id) {
                self.worker.call(|| f.call(args.clone()))?;
            }
        }
        Flow::Continue(())
    }

    fn notifications(&self) -> Flow {
        let state = &self.worker.state;
        for id in self.subs.notifications() {
            if !state.is_active() {
                return Flow::Break(());
            }
            if let Some(f) = self.subs.callback(id)
                && let Some((batch, next)) = state.notifications.pending((state.handle, id))
            {
                // 插件可能用通知正文抛错；原生异常仍走停代路径。
                self.worker.call(|| {
                    let table = batch.table(self.lua, &self.publications.user_action)?;
                    if !state.notifications.accept((state.handle, id), next) {
                        return Ok(());
                    }
                    match f.call(table) {
                        Err(e) if !native_exception(&e) => {
                            Err(mlua::Error::runtime("系统通知回调失败"))
                        }
                        result => result,
                    }
                })?;
            }
        }
        Flow::Continue(())
    }

    fn dispatch(&self, event: PluginEvent) -> mlua::Result<Flow> {
        Ok(match event {
            PluginEvent::Command(id, serial) => self.worker.call(|| {
                if let Some(callback) = self.handlers.get().and_then(|h| h.get(id.as_ref())) {
                    publication::command(self.lua, callback, &self.worker.out, serial)?;
                }
                Ok(())
            }),
            PluginEvent::Custom { name, payload } => {
                // Allocating an argument can run a plugin's Lua finalizer, too.
                let payload = payload
                    .map(|b| self.worker.state.executing(|| self.lua.create_string(b)))
                    .transpose()?;
                self.emit(&name, payload)
            }
            PluginEvent::Presentation(id, p) => {
                self.emit("presentation", (&*id, p.map(|p| p.as_str())))
            }
            PluginEvent::Notifications => self.notifications(),
            PluginEvent::HttpReady => {
                for id in self.http.ready() {
                    if !self.worker.state.is_active()
                        || self
                            .worker
                            .call(|| self.http.dispatch(self.lua, id))
                            .is_break()
                    {
                        return Ok(Flow::Break(()));
                    }
                }
                Flow::Continue(())
            }
            PluginEvent::Settings(settings) => {
                let t = self.worker.state.executing(|| -> mlua::Result<Table> {
                    let t = settings_table(self.lua, &settings)?;
                    self.island.raw_set("settings", &t)?;
                    Ok(t)
                })?;
                self.prefs.settings(settings, &t)?;
                match self.emit("settings", t) {
                    Flow::Continue(()) => {
                        self.worker
                            .state
                            .observations
                            .settings_revision
                            .fetch_add(1, Ordering::Release);
                        self.worker.state.diagnostics.changed();
                        self.worker.call(|| self.prefs.refresh())
                    }
                    flow => flow,
                }
            }
            PluginEvent::PrefsOpen(id) => match self.worker.call(|| self.prefs.close_revoked()) {
                Flow::Continue(()) => self
                    .worker
                    .call(|| self.prefs.open(self.lua, &self.island, id)),
                flow => flow,
            },
            PluginEvent::PrefsAction(id, action) => {
                self.worker.call(|| self.prefs.action(self.lua, id, action))
            }
            PluginEvent::PrefsClose(_) => self.worker.call(|| self.prefs.close_revoked()),
            PluginEvent::Preview(job) => self.worker.call(|| self.prefs.preview(self.lua, job)),
            PluginEvent::Click {
                owner,
                node,
                path,
                toggle,
            } => self.worker.call(|| match (toggle, &node) {
                (Some(value), _) => {
                    self.publications
                        .action(&owner, &node, &path, ui::Action::Toggle(value), value)
                }
                (None, NodeId::Stable(Identity::Choice(_, key))) => self.publications.action(
                    &owner,
                    &node,
                    &path,
                    ui::Action::Choice,
                    key.0.as_ref(),
                ),
                _ => self
                    .publications
                    .action(&owner, &node, &path, ui::Action::Button, ()),
            }),
            PluginEvent::ButtonHold {
                owner,
                node,
                path,
                hold,
                repeat,
            } => self.worker.call(|| {
                if repeat.is_some_and(|r| !r.active()) {
                    return Ok(());
                }
                self.publications
                    .action(&owner, &node, &path, ui::Action::Hold(hold), ())
            }),
            PluginEvent::SliderCommit {
                owner,
                node,
                path,
                value,
            } => self.worker.call(|| {
                self.publications
                    .action(&owner, &node, &path, ui::Action::Slider, value)
            }),
            PluginEvent::CanvasHover(hover) => {
                self.worker.call(|| self.publications.canvas_hover(&hover))
            }
            PluginEvent::TextEditor(edit) => self.worker.call(|| {
                let selection = self.lua.create_table_from([
                    ("start", edit.selection.start),
                    ("length", edit.selection.length),
                ])?;
                self.publications.action(
                    &Owner::Activity(edit.id),
                    &edit.node,
                    &edit.path,
                    ui::Action::Editor(edit.kind),
                    (edit.text.as_ref(), selection),
                )
            }),
            PluginEvent::PageChanged(page) => self.worker.call(|| {
                self.publications.action(
                    &Owner::Activity(page.id),
                    &page.node,
                    &page.path,
                    ui::Action::PageChanged,
                    (page.index + 1, page.key.as_ref().map(|key| key.0.as_ref())),
                )
            }),
            PluginEvent::AlertEnded(id, revision, reason) => self
                .worker
                .call(|| self.publications.ended(&id, revision, reason)),
            PluginEvent::TransientExpanded(id) => self
                .worker
                .call(|| self.publications.transient_expanded(&id)),
            PluginEvent::TransientEnded(id) => {
                self.worker.call(|| self.publications.transient_ended(&id))
            }
            PluginEvent::Unload => Flow::Break(()),
        })
    }
}

type CommandHandlers = Rc<OnceCell<HashMap<String, Function>>>;

fn install_commands(
    lua: &Lua,
    island: &Table,
    spec: &PluginSpec,
    state: &Arc<GenerationState>,
) -> mlua::Result<CommandHandlers> {
    let handlers = CommandHandlers::default();
    let register = handlers.clone();
    let commands = spec.commands.clone();
    island.set(
        "commands",
        lua.create_function(move |_, table: Table| {
            // 拷贝回调引用，避免注册后修改 Lua 表绕过静态声明。
            let mut callbacks = HashMap::new();
            for pair in table.pairs::<mlua::LuaString, Function>() {
                let (id, callback) = pair?;
                let id = id.to_str()?;
                if !commands.iter().any(|c| c.id.as_ref() == &*id) {
                    return Err(mlua::Error::runtime(format!("未声明的 action: {id}")));
                }
                callbacks.insert(id.to_owned(), callback);
            }
            if let Some(missing) = commands
                .iter()
                .find(|c| !callbacks.contains_key(c.id.as_ref()))
            {
                return Err(mlua::Error::runtime(format!(
                    "缺少 action 回调: {}",
                    missing.id
                )));
            }
            register
                .set(callbacks)
                .map_err(|_| mlua::Error::runtime("island.commands 只能注册一次"))
        })?,
    )?;
    let commands = spec.commands.clone();
    let state = state.clone();
    island.set(
        "command_hotkey",
        lua.create_function(move |_, id: String| {
            let command = commands
                .iter()
                .find(|c| c.id.as_ref() == id)
                .ok_or_else(|| mlua::Error::runtime("未声明的命令"))?;
            Ok(state
                .diagnostics
                .command_hotkey(&command.key)
                .map(|key| key.to_string()))
        })?,
    )?;
    Ok(handlers)
}

fn install_log(lua: &Lua, island: &Table, state: &Arc<GenerationState>) -> mlua::Result<()> {
    let log = lua.create_table()?;
    let tostring: Function = lua.globals().get("tostring")?;
    for (level, name) in ["debug", "info", "warn", "error"].into_iter().enumerate() {
        let state = state.clone();
        let tostring = tostring.clone();
        let f = lua.create_function(move |_, args: MultiValue| {
            let mut parts = Vec::with_capacity(args.len());
            for arg in args {
                parts.push(tostring.call::<mlua::LuaString>(arg)?.to_string_lossy());
            }
            native::write_log(&state, level as i32, &parts.join("\t"));
            Ok(())
        })?;
        if name == "info" {
            lua.globals().set("print", &f)?;
        }
        log.set(name, f)?;
    }
    island.set("log", log)
}
