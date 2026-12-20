//! Publication state owned by a single plugin thread.
use crate::{
    host::{HostAction, HostActions},
    mailbox::{Sender, TRANSIENT_PREFIX, next_revision},
    ui::{self, Action, Actions},
};
use island_core::{
    activity::{
        ActivityId, ActivitySnapshot, AlertEndReason, AlertId, AlertSnapshot,
        DEFAULT_ACTIVITY_CHANNEL, DEFAULT_ALERT_CHANNEL, DEFAULT_ALERT_TTL, HostCommand,
        InterruptionLevel,
    },
    arbiter::Owner,
    layout::{NodeId, ViewPath},
    view::{Color, Key},
};
use mlua::{Error, Function, Lua, Result, Table, UserData, UserDataFields, UserDataMethods, Value};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, hash_map::Entry},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

struct Publication<T> {
    spec: T,
    actions: Actions,
}

type Live<T> = Rc<RefCell<Publication<T>>>;

struct Registry<T> {
    live: RefCell<HashMap<ActivityId, Live<T>>>,
    out: Sender,
}

impl<T> Registry<T> {
    fn new(out: Sender) -> Rc<Self> {
        Rc::new(Self {
            live: RefCell::default(),
            out,
        })
    }

    fn insert(
        self: &Rc<Self>,
        id: ActivityId,
        spec: T,
        (command, actions): (HostCommand, Actions),
    ) -> Handle<T> {
        let live = Rc::new(RefCell::new(Publication { spec, actions }));
        let handle = Handle {
            id: id.clone(),
            registry: Rc::downgrade(self),
            live: Rc::downgrade(&live),
        };
        self.live.borrow_mut().insert(id, live);
        self.out.send(command);
        handle
    }
}

// Only the registry owns a live publication. A callback may capture its Lua handle,
// finish it, or publish its replacement while a View is being evaluated.
struct Handle<T> {
    id: ActivityId,
    registry: Weak<Registry<T>>,
    live: Weak<RefCell<Publication<T>>>,
}

impl<T: Clone> Handle<T> {
    fn spec(&self) -> Option<T> {
        Some(self.live.upgrade()?.borrow().spec.clone())
    }

    fn update(&self, spec: T, (command, actions): (HostCommand, Actions)) {
        if let (Some(live), Some(registry)) = (self.live.upgrade(), self.registry.upgrade()) {
            live.replace(Publication { spec, actions });
            registry.out.send(command);
        }
    }

    fn withdraw(&self, command: fn(ActivityId) -> HostCommand) {
        if self.live.strong_count() != 0
            && let Some(registry) = self.registry.upgrade()
        {
            registry.live.borrow_mut().remove(&self.id);
            registry.out.send(command(self.id.clone()));
        }
    }
}

pub(crate) fn merge(lua: &Lua, base: &Table, patch: Option<&Table>) -> Result<Table> {
    let merged = lua.create_table()?;
    for source in std::iter::once(base).chain(patch) {
        source.for_each(|k: Value, v: Value| merged.raw_set(k, v))?;
    }
    merged.set_metatable(base.metatable())?;
    Ok(merged)
}

fn accent(spec: &Table) -> Result<Option<Color>> {
    spec.get::<Option<String>>("accent")?
        .as_deref()
        .map(ui::color)
        .transpose()
}

#[derive(Clone)]
struct Activity {
    icon: Option<island_core::view::View>,
    // view 可重入 set。各层状态副本共享当前文档，按实际发布顺序续接代次。
    editor: Rc<Cell<Option<(Key, u64)>>>,
    channel: Arc<str>,
    priority: u8,
    accent: Option<Color>,
    state: Table,
    view: Option<Function>,
}

impl Activity {
    fn new(lua: &Lua, spec: Table) -> Result<Self> {
        let state = match spec.get::<Option<Table>>("state")? {
            Some(state) => merge(lua, &state, None)?,
            None => lua.create_table()?,
        };
        Ok(Self {
            editor: Rc::default(),
            icon: lua
                .app_data_ref::<island_core::view::View>()
                .map(|icon| icon.clone()),
            channel: spec
                .get::<Option<String>>("channel")?
                .as_deref()
                .unwrap_or(DEFAULT_ACTIVITY_CHANNEL)
                .into(),
            priority: spec
                .get::<Option<i64>>("priority")?
                .unwrap_or(50)
                .clamp(0, 100) as u8,
            accent: accent(&spec)?,
            state,
            view: spec.get("view")?,
        })
    }

    fn snapshot(&self, id: &ActivityId) -> Result<(HostCommand, Actions)> {
        let (active, mut views, mut actions) = match &self.view {
            Some(view) => {
                let table = view.call(&self.state)?;
                let active = ui::flag(&table, "active")?.unwrap_or(false);
                let (views, actions) = ui::views(table)?;
                (active, views, actions)
            }
            None => Default::default(),
        };
        let document = actions.bind_editor(views.expanded.bottom.as_mut(), self.editor.take());
        self.editor.set(document);
        views.plugin_icon = self.icon.clone();
        let snapshot = ActivitySnapshot {
            id: id.clone(),
            channel: self.channel.clone(),
            priority: self.priority,
            active,
            accent: self.accent,
            views,
        };
        Ok((HostCommand::Upsert(Box::new(snapshot)), actions))
    }
}

impl UserData for Handle<Activity> {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("state", |lua, this| {
            this.spec().map(|a| merge(lua, &a.state, None)).transpose()
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("set", |lua, this, patch: Table| {
            if let Some(mut activity) = this.spec() {
                activity.state = merge(lua, &activity.state, Some(&patch))?;
                let snapshot = activity.snapshot(&this.id)?;
                this.update(activity, snapshot);
            }
            Ok(())
        });
        methods.add_method("finish", |_, this, ()| {
            this.withdraw(HostCommand::End);
            Ok(())
        });
    }
}

/// 只接受本 VM 的有效 Activity。回调返回前若已结束或同 ID 被替换，撤销本次请求。
pub(crate) fn command(lua: &Lua, callback: &Function, out: &Sender, serial: u64) -> Result<()> {
    let request = RefCell::new(None);
    lua.scope(|scope| {
        let ctx = lua.create_table()?;
        ctx.set(
            "expand",
            scope.create_function(|_, (_, handle): (Table, mlua::AnyUserData)| {
                let activity = handle.borrow::<Handle<Activity>>()?;
                if activity.live.strong_count() == 0
                    || activity.id.plugin.as_ref() != out.state.plugin
                {
                    return Err(Error::runtime("只能请求展开本插件仍在发布的 Activity"));
                }
                let mut request = request.borrow_mut();
                if request.is_some() {
                    return Err(Error::runtime("一次命令只能请求展开一次"));
                }
                *request = Some((activity.id.clone(), activity.live.clone()));
                Ok(())
            })?,
        )?;
        callback.call::<()>(ctx)
    })?;
    if let Some((id, live)) = request.into_inner()
        && live.strong_count() > 0
    {
        out.expand(id, serial);
    }
    Ok(())
}

#[derive(Clone)]
struct Transient {
    channel: Arc<str>,
    accent: Option<Color>,
    on_expand: Option<Function>,
    on_end: Option<Function>,
}

impl Transient {
    fn snapshot(&self, id: &ActivityId, spec: &Table) -> Result<(Box<ActivitySnapshot>, Actions)> {
        let (views, actions) = ui::transient_views(spec.get("view")?)?;
        let snapshot = ActivitySnapshot {
            id: id.clone(),
            channel: self.channel.clone(),
            priority: 50,
            active: false,
            accent: self.accent,
            views,
        };
        Ok((Box::new(snapshot), actions))
    }
}

impl UserData for Handle<Transient> {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("update", |_, this, patch: Table| {
            if let Some(spec) = this.spec() {
                let (snapshot, actions) = spec.snapshot(&this.id, &patch)?;
                this.update(spec, (HostCommand::UpdateTransient(snapshot), actions));
            }
            Ok(())
        });
        methods.add_method("dismiss", |_, this, ()| {
            this.withdraw(HostCommand::End);
            Ok(())
        });
    }
}

fn seconds(spec: &Table, key: &str) -> Result<Option<Duration>> {
    spec.get::<Option<f64>>(key)?
        .map(|value| {
            if !value.is_finite() {
                return Err(Error::runtime(format!("{key} must be finite")));
            }
            Duration::try_from_secs_f64(value.max(0.0)).map_err(Error::external)
        })
        .transpose()
}

#[derive(Clone)]
enum AlertView {
    Table(Table),
    Function(Function),
}

#[derive(Clone)]
struct Alert {
    revision: u64,
    channel: Arc<str>,
    duration: Option<Duration>,
    ttl: Duration,
    accent: Option<Color>,
    view: Option<AlertView>,
    on_click: Option<Function>,
    on_end: Option<Function>,
}

impl Default for Alert {
    fn default() -> Self {
        Self {
            revision: 0,
            channel: DEFAULT_ALERT_CHANNEL.into(),
            duration: None,
            ttl: DEFAULT_ALERT_TTL,
            accent: None,
            view: None,
            on_click: None,
            on_end: None,
        }
    }
}

impl Alert {
    fn patch(mut self, spec: Table) -> Result<Self> {
        if let Some(channel) = spec.get::<Option<String>>("channel")? {
            self.channel = channel.into();
        }
        self.duration = seconds(&spec, "duration")?.or(self.duration);
        self.ttl = seconds(&spec, "ttl")?.unwrap_or(self.ttl);
        self.accent = accent(&spec)?.or(self.accent);
        self.view = match spec.get("view")? {
            Value::Nil => self.view,
            Value::Function(f) => Some(AlertView::Function(f)),
            Value::Table(t) => Some(AlertView::Table(t)),
            _ => {
                return Err(Error::runtime(
                    "Alert.view must be a function or an IslandViews table",
                ));
            }
        };
        self.on_click = spec.get::<Option<Function>>("on_click")?.or(self.on_click);
        self.on_end = spec.get::<Option<Function>>("on_end")?.or(self.on_end);
        Ok(self)
    }

    fn snapshot(&mut self, id: &AlertId) -> Result<(HostCommand, Actions)> {
        let (views, actions) = match &self.view {
            Some(AlertView::Function(view)) => ui::views(view.call(())?)?,
            Some(AlertView::Table(table)) => ui::views(table.clone())?,
            None => return Err(Error::runtime("Alert.view required")),
        };
        ui::validate_alert(&views)?;
        self.revision = next_revision();
        let snapshot = AlertSnapshot {
            id: id.clone(),
            revision: self.revision,
            clickable: self.on_click.is_some(),
            channel: self.channel.clone(),
            duration: self.duration,
            ttl: self.ttl,
            accent: self.accent,
            views,
        };
        Ok((HostCommand::Alert(Box::new(snapshot)), actions))
    }
}

impl UserData for Handle<Alert> {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("update", |_, this, patch: Table| {
            if let Some(alert) = this.spec() {
                let mut alert = alert.patch(patch)?;
                let snapshot = alert.snapshot(&this.id)?;
                this.update(alert, snapshot);
            }
            Ok(())
        });
        methods.add_method("dismiss", |_, this, ()| {
            this.withdraw(HostCommand::Dismiss);
            Ok(())
        });
    }
}

pub(crate) struct Publications {
    activities: Rc<Registry<Activity>>,
    transients: Rc<Registry<Transient>>,
    alerts: Rc<Registry<Alert>>,
    pub(crate) user_action: Rc<Cell<bool>>,
}

impl Publications {
    pub(crate) fn action(
        &self,
        owner: &Owner,
        node: &NodeId,
        path: &ViewPath,
        action: Action,
        args: impl mlua::IntoLuaMulti,
    ) -> Result<()> {
        self.dispatch_action(owner, node, path, action, false, args)
    }

    pub(crate) fn canvas_hover(&self, hover: &island_core::stage::CanvasHover) -> Result<()> {
        self.dispatch_action(
            &hover.owner,
            &hover.node,
            &hover.path,
            Action::CanvasHover,
            hover.point.is_none(),
            hover.point.unzip(),
        )
    }

    fn dispatch_action(
        &self,
        owner: &Owner,
        node: &NodeId,
        path: &ViewPath,
        action: Action,
        leaving: bool,
        args: impl mlua::IntoLuaMulti,
    ) -> Result<()> {
        let callback = match owner {
            Owner::Activity(id) if id.id.starts_with(TRANSIENT_PREFIX) => self
                .transients
                .live
                .borrow()
                .get(id)
                .and_then(|t| t.borrow().actions.get(node, path, action, leaving)),
            Owner::Activity(id) => self
                .activities
                .live
                .borrow()
                .get(id)
                .and_then(|a| a.borrow().actions.get(node, path, action, leaving)),
            Owner::Alert(id) => self.alerts.live.borrow().get(id).and_then(|a| {
                let alert = a.borrow();
                // 渠道覆盖可热更而不重发 View；调整请求送达时再解析当前 Alert 的生效等级。
                // 热降级收起原画布后的离开通知仍须送达，以便插件清理悬停状态。
                let prominent = if leaving {
                    true
                } else if matches!(action, Action::Button | Action::Hold(_)) {
                    false
                } else {
                    let spec = self.alerts.out.state.diagnostics.plugin_spec(&id.plugin)?;
                    match spec.policy.alert_level(id, &alert.spec.channel)? {
                        InterruptionLevel::Peek
                            if action == Action::CanvasHover
                                && path.slot.presentation()
                                    == island_core::activity::Presentation::Compact =>
                        {
                            false
                        }
                        InterruptionLevel::Peek => return None,
                        InterruptionLevel::Banner => false,
                        InterruptionLevel::Prominent => true,
                    }
                };
                alert.actions.get(node, path, action, prominent)
            }),
            Owner::Overflow(_) => None,
        };
        let Some(callback) = callback else {
            return Ok(());
        };
        // 翻页、画布悬停和编辑通知都不授予打开设置或激活系统通知的权限。
        if matches!(
            action,
            Action::PageChanged | Action::CanvasHover | Action::Editor(_)
        ) {
            return callback.call(args);
        }
        self.invoke(callback, args)
    }

    fn invoke(&self, callback: Function, args: impl mlua::IntoLuaMulti) -> Result<()> {
        // 仅限岛上用户操作，回调报错也要收回，避免后台唤起窗口。
        self.user_action.set(true);
        let result = callback.call(args);
        self.user_action.set(false);
        result
    }

    pub(crate) fn transient_expanded(&self, id: &ActivityId) -> Result<()> {
        let callback = self
            .transients
            .live
            .borrow()
            .get(id)
            .and_then(|t| t.borrow_mut().spec.on_expand.take());
        if let Some(callback) = callback {
            callback.call::<()>(())?;
        }
        Ok(())
    }

    pub(crate) fn transient_ended(&self, id: &ActivityId) -> Result<()> {
        let retired = self.transients.live.borrow_mut().remove(id);
        if let Some(callback) = retired.and_then(|t| t.borrow_mut().spec.on_end.take()) {
            callback.call::<()>(())?;
        }
        Ok(())
    }

    pub(crate) fn ended(&self, id: &AlertId, revision: u64, reason: AlertEndReason) -> Result<()> {
        let (on_click, on_end) = {
            let mut alerts = self.alerts.live.borrow_mut();
            let Entry::Occupied(entry) = alerts.entry(id.clone()) else {
                return Ok(());
            };
            if entry.get().borrow().spec.revision != revision {
                return Ok(());
            }
            let alert = entry.remove();
            let spec = &mut alert.borrow_mut().spec;
            (spec.on_click.take(), spec.on_end.take())
        };
        // 普通错误仍回传结束；原生异常必须立即停代，不能再调用 Lua。
        let result = on_click
            .filter(|_| reason == AlertEndReason::Activated)
            .map_or(Ok(()), |click| self.invoke(click, ()));
        if result.as_ref().is_err_and(crate::pump::native_exception) {
            return result;
        }
        if let Some(on_end) = on_end {
            on_end.call::<()>(match reason {
                AlertEndReason::Timeout => "timeout",
                AlertEndReason::User | AlertEndReason::Activated => "user",
                AlertEndReason::Preempted => "preempted",
                AlertEndReason::Suppressed => "suppressed",
                AlertEndReason::Expired => "expired",
            })?;
        }
        result
    }
}

pub(crate) fn install(
    lua: &Lua,
    island: &Table,
    out: Sender,
    host_actions: HostActions,
) -> Result<Publications> {
    let user_action = Rc::new(Cell::new(false));
    let allowed = user_action.clone();
    let state = out.state();
    island.set(
        "open_settings",
        lua.create_function(move |_, ()| {
            if allowed.replace(false)
                && state.is_active()
                && let Some(open) = host_actions.get()
            {
                open(HostAction::Settings(state.plugin.as_str().into()));
            }
            Ok(())
        })?,
    )?;
    let activities = Registry::new(out.clone());
    let transients = Registry::new(out.clone());
    let alerts = Registry::new(out);
    let registry = Rc::downgrade(&activities);
    island.set(
        "activity",
        lua.create_function(move |lua, spec: Table| {
            let registry = registry
                .upgrade()
                .ok_or_else(|| Error::runtime("plugin unloaded"))?;
            let id = ActivityId::new(
                &registry.out.state.plugin,
                spec.get::<Option<String>>("id")?
                    .as_deref()
                    .unwrap_or("main"),
            );
            if id.id.starts_with(TRANSIENT_PREFIX) {
                return Err(Error::runtime("Activity id prefix reserved for Transient"));
            }
            let activity = Activity::new(lua, spec)?;
            let snapshot = activity.snapshot(&id)?;
            let state = &registry.out.state;
            state.diagnostics.reported(state, activity.priority);
            Ok(registry.insert(id, activity, snapshot))
        })?,
    )?;

    let registry = Rc::downgrade(&transients);
    island.set(
        "transient",
        lua.create_function(move |_, spec: Table| {
            let registry = registry
                .upgrade()
                .ok_or_else(|| Error::runtime("plugin unloaded"))?;
            let id = ActivityId::new(
                &registry.out.state.plugin,
                &format!("{TRANSIENT_PREFIX}{}", next_revision()),
            );
            let transient = Transient {
                channel: spec
                    .get::<Option<String>>("channel")?
                    .as_deref()
                    .unwrap_or(DEFAULT_ACTIVITY_CHANNEL)
                    .into(),
                accent: accent(&spec)?,
                on_expand: spec.get("on_expand")?,
                on_end: spec.get("on_end")?,
            };
            let (snapshot, actions) = transient.snapshot(&id, &spec)?;
            // Validate the replacement before revoking the old handle and its pending actions.
            for (old, _) in registry.live.borrow_mut().drain() {
                registry.out.send(HostCommand::End(old));
            }
            Ok(registry.insert(id, transient, (HostCommand::Transient(snapshot), actions)))
        })?,
    )?;

    let registry = Rc::downgrade(&alerts);
    let sequence = Cell::new(0_u64);
    island.set(
        "alert",
        lua.create_function(move |_, spec: Table| {
            let registry = registry
                .upgrade()
                .ok_or_else(|| Error::runtime("plugin unloaded"))?;
            let plugin = &registry.out.state.plugin;
            let id = match spec.get::<Option<String>>("id")? {
                Some(id) => AlertId::new(plugin, &id),
                None => loop {
                    let n = sequence.get() + 1;
                    sequence.set(n);
                    let id = AlertId::new(plugin, &format!("alert-{n}"));
                    if !registry.live.borrow().contains_key(&id) {
                        break id;
                    }
                },
            };
            let mut alert = Alert::default().patch(spec)?;
            let snapshot = alert.snapshot(&id)?;
            Ok(registry.insert(id, alert, snapshot))
        })?,
    )?;
    Ok(Publications {
        activities,
        transients,
        alerts,
        user_action,
    })
}
