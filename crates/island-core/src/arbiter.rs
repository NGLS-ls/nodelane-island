//! Event-driven arbitration of the Dock and its single attached expansion (ADR-0008).
use crate::{activity::*, prefs::ChannelMeta, scene::Anchor};
use std::{collections::BTreeMap, mem::discriminant, sync::Arc, time::Duration};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Activity(ActivityId),
    Alert(AlertId),
    Overflow(Anchor),
}

pub(crate) enum WheelSeat {
    Residents,
    Activity(ActivityId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Visibility {
    #[default]
    Visible,
    Fullscreen,
    Paused,
}

impl Visibility {
    fn allows_alert(self, break_fullscreen: bool) -> bool {
        match self {
            Self::Visible => true,
            Self::Fullscreen => break_fullscreen,
            Self::Paused => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Visible Dock members in horizontal order, before density is applied.
    pub dock: Vec<Owner>,
    pub expanded: Option<Owner>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    AlertEnded(AlertId, u64, AlertEndReason),
    TransientEnded(ActivityId),
    UndeclaredChannel(ChannelId),
}

impl Notice {
    fn ended(snapshot: &AlertSnapshot, reason: AlertEndReason) -> Self {
        Self::AlertEnded(snapshot.id.clone(), snapshot.revision, reason)
    }
}

/// A user setting overrides only the fields it supplies.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChannelOverride {
    pub resident: Option<Residency>,
    pub level: Option<InterruptionLevel>,
    pub enabled: Option<bool>,
    pub break_fullscreen: Option<bool>,
}

impl ChannelOverride {
    pub fn apply(self, base: ChannelPolicy) -> ChannelPolicy {
        match base {
            ChannelPolicy::Activity { resident } => ChannelPolicy::Activity {
                resident: self.resident.unwrap_or(resident),
            },
            ChannelPolicy::Alert { level, enabled } => ChannelPolicy::Alert {
                level: self.level.unwrap_or(level),
                enabled: self.enabled.unwrap_or(enabled),
            },
        }
    }

    pub(crate) fn breaks_fullscreen(self, policy: ChannelPolicy) -> bool {
        self.break_fullscreen == Some(true) && policy.is_prominent()
    }
}

#[derive(Clone, Debug)]
pub struct PluginPolicy {
    /// Display name from the plugin Header. Unnamed plugins use their id.
    pub name: Option<Arc<str>>,
    pub enabled: bool,
    pub priority: Option<u8>,
    pub channels: BTreeMap<Arc<str>, ChannelPolicy>,
    pub channel_meta: BTreeMap<Arc<str>, ChannelMeta>,
    pub overrides: BTreeMap<Arc<str>, ChannelOverride>,
}

impl Default for PluginPolicy {
    fn default() -> Self {
        Self {
            name: None,
            enabled: true,
            priority: None,
            channels: BTreeMap::new(),
            channel_meta: BTreeMap::new(),
            overrides: BTreeMap::new(),
        }
    }
}

struct Activity {
    snapshot: Box<ActivitySnapshot>,
    arrival: u64,
    resident: Residency,
    priority: u8,
    detached: bool,
    grace: Option<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stay {
    Queued(Duration),
    Until(Duration),
    Paused(Duration),
}

impl Stay {
    fn remaining(self, now: Duration) -> Duration {
        match self {
            Self::Until(at) => at.saturating_sub(now),
            Self::Queued(left) | Self::Paused(left) => left,
        }
    }
}

struct Alert {
    snapshot: Box<AlertSnapshot>,
    channel: Arc<str>,
    level: InterruptionLevel,
    break_fullscreen: bool,
    expires: Duration,
    stay: Stay,
    shown: bool,
}

impl Alert {
    fn active(&self) -> bool {
        !matches!(self.stay, Stay::Queued(_))
    }

    fn deadline(&self) -> Option<Duration> {
        match self.stay {
            Stay::Until(at) => Some(at),
            Stay::Queued(_) if self.level == InterruptionLevel::Banner => Some(self.expires),
            _ => None,
        }
    }
}

pub(crate) struct Transient {
    pub id: ActivityId,
    channel: Arc<str>,
    pub pending: Option<Box<ActivitySnapshot>>,
    pub expanded: bool,
}

#[derive(Default)]
pub struct Arbiter {
    policies: BTreeMap<Arc<str>, PluginPolicy>,
    activities: BTreeMap<ActivityId, Activity>,
    pub(crate) transient: Option<Transient>,
    // Within a level, storage order is FIFO. A paused banner keeps its position at the head.
    alerts: Vec<Alert>,
    arrival: u64,
    // 候选按 Priority 排序；临时显示项另存，整组归位时可能同时显示多项。
    demand_candidates: Vec<ActivityId>,
    on_demand: Vec<ActivityId>,
    return_at: Option<Duration>,
    dock_inside: bool,
    dock_order: Vec<ActivityId>,
    user_expanded: Option<Owner>,
    visibility: Visibility,
    notices: Vec<Notice>,
    decision: Decision,
}

enum Publication<'a> {
    Activity(&'a Arc<str>),
    Alert(&'a AlertId, &'a Arc<str>),
}

struct Resolved<'a> {
    requested: &'a Arc<str>,
    name: &'a str,
    policy: ChannelPolicy,
    break_fullscreen: bool,
}

impl Resolved<'_> {
    fn channel(&self) -> Arc<str> {
        if self.name == self.requested.as_ref() {
            self.requested.clone()
        } else {
            self.name.into()
        }
    }
}

impl PluginPolicy {
    /// 编辑和预览按名称取默认值与用户覆盖；同名声明即使类型相反也优先。
    pub fn channel_config(&self, name: &str) -> Option<(ChannelPolicy, ChannelOverride)> {
        let base = self.channels.get(name).copied().or_else(|| {
            ChannelPolicy::IMPLICIT
                .into_iter()
                .find_map(|(key, policy)| (key == name).then_some(policy))
        })?;
        Some((base, self.channel_override(name)))
    }

    pub(crate) fn channel_override(&self, name: &str) -> ChannelOverride {
        self.overrides.get(name).copied().unwrap_or_default()
    }

    /// 诊断与紧凑菜单使用同一套回退和覆盖规则，不把插件的原始引用当成可配置的渠道。
    pub fn activity_channel(&self, requested: &Arc<str>) -> (Arc<str>, Residency) {
        let resolved = resolve(Some(self), Publication::Activity(requested));
        let ChannelPolicy::Activity { resident } = resolved.policy else {
            unreachable!()
        };
        (resolved.channel(), resident)
    }

    /// 回调送达时与舞台共用渠道回退和用户覆盖；停用的提醒没有可交互呈现。
    pub fn alert_level(&self, id: &AlertId, requested: &Arc<str>) -> Option<InterruptionLevel> {
        match resolve(Some(self), Publication::Alert(id, requested)).policy {
            ChannelPolicy::Alert {
                level,
                enabled: true,
            } => Some(level),
            _ => None,
        }
    }
}

fn resolve<'a>(plugin: Option<&PluginPolicy>, source: Publication<'a>) -> Resolved<'a> {
    let (requested, (default, fallback)) = match source {
        Publication::Activity(key) => (key, ChannelPolicy::IMPLICIT_ACTIVITY),
        Publication::Alert(_, channel) => (channel, ChannelPolicy::IMPLICIT_ALERT),
    };
    let key = requested.as_ref();
    let host = key == HOST_ALERT_CHANNEL
        && matches!(source, Publication::Alert(id, _) if id.plugin.as_ref() == HOST_ALERT_CHANNEL);
    // 发布只认同类声明；插件引用保留名或未知渠道时，连同用户覆盖一起回退。
    let declared = |name: &str| {
        plugin?
            .channels
            .get(name)
            .copied()
            .filter(|policy| discriminant(policy) == discriminant(&fallback))
    };
    let (name, base) = if host {
        (key, fallback)
    } else if key != default
        && key != HOST_ALERT_CHANNEL
        && let Some(policy) = declared(key)
    {
        (key, policy)
    } else {
        (default, declared(default).unwrap_or(fallback))
    };
    // 宿主提示固定为 banner；停用只压制呈现，不改写偏好窗口读取的策略。
    let mut settings = plugin.map(|p| p.channel_override(name)).unwrap_or_default();
    if host {
        settings.level = Some(InterruptionLevel::Banner);
    }
    if plugin.is_some_and(|p| !p.enabled) {
        settings.resident = Some(Residency::Off);
        settings.enabled = Some(false);
    }
    let policy = settings.apply(base);
    Resolved {
        requested,
        name,
        policy,
        break_fullscreen: settings.breaks_fullscreen(policy),
    }
}

fn duration(snapshot: &AlertSnapshot, level: InterruptionLevel) -> Duration {
    match level {
        InterruptionLevel::Peek => PEEK_DURATION,
        InterruptionLevel::Banner => snapshot.duration.unwrap_or(BANNER_DURATION),
        InterruptionLevel::Prominent => snapshot
            .duration
            .unwrap_or(PROMINENT_MAX_DURATION)
            .min(PROMINENT_MAX_DURATION),
    }
}

impl Arbiter {
    pub fn decision(&self) -> &Decision {
        &self.decision
    }
    pub fn hidden(&self) -> bool {
        self.visibility != Visibility::Visible
    }
    pub(crate) fn visibility(&self) -> Visibility {
        self.visibility
    }
    pub fn activity(&self, id: &ActivityId) -> Option<&ActivitySnapshot> {
        self.activities.get(id).map(|a| a.snapshot.as_ref())
    }

    /// 重载宽限期只保留外观，旧插件已不能接收用户正文。
    pub(crate) fn activity_live(&self, id: &ActivityId) -> bool {
        self.activities.get(id).is_some_and(|a| a.grace.is_none())
    }

    pub(crate) fn can_open_activity(&self, id: &ActivityId) -> bool {
        self.allows_anchor_click()
            && self
                .activities
                .get(id)
                .is_some_and(|a| a.grace.is_none() && a.resident != Residency::Off)
    }

    pub(crate) fn plugin_name<'a>(&'a self, id: &'a Arc<str>) -> &'a Arc<str> {
        self.policies
            .get(id)
            .and_then(|p| p.name.as_ref())
            .unwrap_or(id)
    }

    pub(crate) fn channel_label<'a>(&'a self, id: &'a ChannelId) -> &'a Arc<str> {
        self.policies
            .get(&id.plugin)
            .and_then(|p| p.channel_meta.get(&id.channel)?.label.as_ref())
            .unwrap_or(&id.channel)
    }

    /// Use the same implicit Channel fallback and effective policy as arbitration.
    pub(crate) fn channel(&self, owner: &Owner) -> Option<(ChannelId, ChannelPolicy)> {
        let (id, source) = match owner {
            Owner::Activity(id) => (id, Publication::Activity(&self.activity(id)?.channel)),
            Owner::Alert(id) => (id, Publication::Alert(id, &self.alert(id)?.0.channel)),
            Owner::Overflow(_) => return None,
        };
        let resolved = resolve(self.policies.get(&id.plugin), source);
        if resolved.name == HOST_ALERT_CHANNEL {
            return None;
        }
        Some((
            ChannelId {
                plugin: id.plugin.clone(),
                channel: resolved.channel(),
            },
            resolved.policy,
        ))
    }
    pub(crate) fn enabled(&self, id: &ActivityId) -> bool {
        self.activities
            .get(id)
            .is_some_and(|a| a.resident != Residency::Off)
    }
    pub fn alert(&self, id: &AlertId) -> Option<(&AlertSnapshot, InterruptionLevel)> {
        self.alerts
            .iter()
            .find(|a| &a.snapshot.id == id)
            .map(|a| (a.snapshot.as_ref(), a.level))
    }
    pub fn detached(&self) -> impl Iterator<Item = &ActivitySnapshot> {
        self.activities
            .values()
            .filter(|a| a.detached && a.resident != Residency::Off)
            .map(|a| a.snapshot.as_ref())
    }
    pub fn drain_notices(&mut self) -> impl Iterator<Item = Notice> + '_ {
        self.notices.drain(..)
    }

    pub fn command(&mut self, command: HostCommand, now: Duration) {
        self.expire(now);
        match command {
            HostCommand::Upsert(snapshot) => self.upsert(snapshot),
            HostCommand::Transient(snapshot) => {
                let policy = self.policies.get(&snapshot.id.plugin);
                let channel = resolve(policy, Publication::Activity(&snapshot.channel));
                self.warn_unknown(&snapshot.id, &channel);
                if !self.allows_anchor_click()
                    || matches!(
                        channel.policy,
                        ChannelPolicy::Activity {
                            resident: Residency::Off
                        }
                    )
                {
                    self.notices.push(Notice::TransientEnded(snapshot.id));
                } else {
                    self.end_transient();
                    self.transient = Some(Transient {
                        id: snapshot.id.clone(),
                        channel: snapshot.channel.clone(),
                        pending: Some(snapshot),
                        expanded: false,
                    });
                }
            }
            HostCommand::UpdateTransient(snapshot) => {
                if let Some(t) = &mut self.transient
                    && t.id == snapshot.id
                    && t.channel == snapshot.channel
                {
                    t.pending = Some(snapshot);
                }
                return;
            }
            HostCommand::End(id) => {
                self.transient.take_if(|t| t.id == id);
                self.activities.remove(&id);
            }
            HostCommand::Alert(snapshot) => self.receive_alert(snapshot, now),
            HostCommand::Dismiss(id) => self.alerts.retain(|a| a.snapshot.id != id),
        }
        self.reconcile(now);
    }

    pub(crate) fn end_transient(&mut self) {
        if let Some(t) = self.transient.take() {
            self.notices.push(Notice::TransientEnded(t.id));
        }
    }

    /// Store the snapshot before resolving its saved Placement. The Stage publishes
    /// a single ranking after it knows whether the Activity actually enters the Dock.
    pub(crate) fn upsert(&mut self, snapshot: Box<ActivitySnapshot>) {
        let plugin = self.policies.get(&snapshot.id.plugin);
        let priority = plugin.and_then(|p| p.priority).unwrap_or(snapshot.priority);
        let resolved = resolve(plugin, Publication::Activity(&snapshot.channel));
        self.warn_unknown(&snapshot.id, &resolved);
        let ChannelPolicy::Activity { resident } = resolved.policy else {
            unreachable!()
        };
        if let Some(a) = self.activities.get_mut(&snapshot.id) {
            if priority != a.priority {
                self.dock_order.retain(|id| *id != snapshot.id);
            }
            // 停止活跃时把用户正在操作的展开体交给原有的临时归还机制。
            if a.snapshot.active
                && !snapshot.active
                && matches!(&self.user_expanded, Some(Owner::Activity(id)) if id == &snapshot.id)
            {
                self.on_demand.push(snapshot.id.clone());
            }
            a.snapshot = snapshot;
            a.grace = None;
            a.resident = resident;
            a.priority = priority;
        } else {
            self.arrival += 1;
            self.activities.insert(
                snapshot.id.clone(),
                Activity {
                    snapshot,
                    resident,
                    priority,
                    arrival: self.arrival,
                    detached: false,
                    grace: None,
                },
            );
        }
    }

    pub(crate) fn on_demand(&self) -> &[ActivityId] {
        &self.on_demand
    }

    pub(crate) fn demand_candidates(&self) -> &[ActivityId] {
        &self.demand_candidates
    }

    pub(crate) fn priority(&self, owner: &Owner) -> u8 {
        match owner {
            Owner::Activity(id) => self.activities[id].priority,
            Owner::Alert(_) | Owner::Overflow(_) => u8::MAX,
        }
    }

    pub(crate) fn insert_in_dock(&mut self, members: &[ActivityId], before: Option<&ActivityId>) {
        self.dock_order = self
            .decision
            .dock
            .iter()
            .filter_map(|o| match o {
                Owner::Activity(id) if !members.contains(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        let at = before
            .and_then(|id| self.dock_order.iter().position(|i| i == id))
            .unwrap_or(self.dock_order.len());
        self.dock_order.splice(at..at, members.iter().cloned());
        self.reveal_returned(members);
    }

    pub(crate) fn reveal_returned(&mut self, members: &[ActivityId]) {
        for id in members {
            self.park(id, false);
            if !self.on_demand.contains(id) {
                self.on_demand.push(id.clone());
            }
        }
    }

    fn warn_unknown(&mut self, id: &ActivityId, channel: &Resolved<'_>) {
        if channel.name != channel.requested.as_ref() {
            self.notices.push(Notice::UndeclaredChannel(ChannelId {
                plugin: id.plugin.clone(),
                channel: channel.requested.clone(),
            }));
        }
    }

    fn receive_alert(&mut self, snapshot: Box<AlertSnapshot>, now: Duration) {
        let plugin = self.policies.get(&snapshot.id.plugin);
        let resolved = resolve(plugin, Publication::Alert(&snapshot.id, &snapshot.channel));
        self.warn_unknown(&snapshot.id, &resolved);
        let ChannelPolicy::Alert { level, enabled } = resolved.policy else {
            unreachable!()
        };
        let break_fullscreen = resolved.break_fullscreen;
        let existing = self
            .alerts
            .iter()
            .position(|a| a.snapshot.id == snapshot.id);
        if !enabled
            || !self.visibility.allows_alert(break_fullscreen)
            || (level == InterruptionLevel::Peek && self.decision.expanded.is_some())
        {
            if let Some(i) = existing {
                self.alerts.remove(i);
            }
            self.notices
                .push(Notice::ended(&snapshot, AlertEndReason::Suppressed));
            return;
        }
        let stay = Stay::Queued(duration(&snapshot, level));
        let expires = if let Some(i) = existing {
            let a = &mut self.alerts[i];
            if a.level == level && a.channel.as_ref() == resolved.name {
                if level == InterruptionLevel::Peek && a.active() {
                    a.stay = Stay::Until(now.saturating_add(PEEK_DURATION));
                }
                a.snapshot = snapshot;
                a.break_fullscreen = break_fullscreen;
                return;
            }
            self.alerts.remove(i).expires
        } else {
            now.saturating_add(snapshot.ttl)
        };
        self.enqueue(Alert {
            channel: resolved.channel(),
            snapshot,
            level,
            break_fullscreen,
            expires,
            stay,
            shown: false,
        });
    }

    fn enqueue(&mut self, alert: Alert) {
        let level = alert.level;
        if level == InterruptionLevel::Peek
            && let Some(i) = self.alerts.iter().position(|a| {
                a.level == level
                    && a.channel == alert.channel
                    && a.snapshot.id.plugin == alert.snapshot.id.plugin
            })
        {
            let old = std::mem::replace(&mut self.alerts[i], alert);
            self.notices
                .push(Notice::ended(&old.snapshot, AlertEndReason::Preempted));
        } else {
            self.alerts.push(alert);
        }
    }

    pub fn configure(&mut self, plugin: Arc<str>, policy: PluginPolicy, now: Duration) {
        self.expire(now);
        self.apply_policy(plugin, policy);
        self.reconcile(now);
    }

    pub(crate) fn apply_policy(&mut self, plugin: Arc<str>, policy: PluginPolicy) {
        if self.transient.as_ref().is_some_and(|t| {
            t.id.plugin == plugin && policy.activity_channel(&t.channel).1 == Residency::Off
        }) {
            self.end_transient();
        }
        for a in self
            .activities
            .values_mut()
            .filter(|a| a.snapshot.id.plugin == plugin)
        {
            let resolved = resolve(Some(&policy), Publication::Activity(&a.snapshot.channel));
            if let ChannelPolicy::Activity { resident } = resolved.policy {
                a.resident = resident;
            }
            let priority = policy.priority.unwrap_or(a.snapshot.priority);
            if priority != a.priority {
                self.dock_order.retain(|id| *id != a.snapshot.id);
                a.priority = priority;
            }
        }
        let mut changed = Vec::new();
        for mut a in std::mem::take(&mut self.alerts) {
            if a.snapshot.id.plugin != plugin {
                self.alerts.push(a);
                continue;
            }
            let resolved = resolve(
                Some(&policy),
                Publication::Alert(&a.snapshot.id, &a.snapshot.channel),
            );
            let ChannelPolicy::Alert { level, enabled } = resolved.policy else {
                unreachable!()
            };
            a.break_fullscreen = resolved.break_fullscreen;
            if !enabled || !self.visibility.allows_alert(a.break_fullscreen) {
                self.notices
                    .push(Notice::ended(&a.snapshot, AlertEndReason::Suppressed));
                continue;
            }
            if level != a.level || a.channel.as_ref() != resolved.name {
                a.channel = resolved.channel();
                a.stay = Stay::Queued(duration(&a.snapshot, level));
                a.shown = false;
                a.level = level;
                changed.push(a);
            } else {
                self.alerts.push(a);
            }
        }
        for a in changed {
            self.enqueue(a);
        }
        self.policies.insert(plugin, policy);
    }

    pub fn reload(&mut self, plugin: &str, now: Duration) {
        self.expire(now);
        self.transient.take_if(|t| t.id.plugin.as_ref() == plugin);
        for a in self
            .activities
            .values_mut()
            .filter(|a| a.snapshot.id.plugin.as_ref() == plugin)
        {
            // 只有同 ID 的新快照能接管 Activity；连续重载不能给无人接管的旧快照续期。
            a.grace
                .get_or_insert(now.saturating_add(Duration::from_secs(1)));
        }
        self.alerts
            .retain(|a| a.snapshot.id.plugin.as_ref() != plugin);
        self.reconcile(now);
    }

    pub fn unload(&mut self, plugin: &str, now: Duration) {
        self.expire(now);
        self.transient.take_if(|t| t.id.plugin.as_ref() == plugin);
        self.activities.retain(|id, _| id.plugin.as_ref() != plugin);
        self.alerts
            .retain(|a| a.snapshot.id.plugin.as_ref() != plugin);
        self.reconcile(now);
    }

    /// Apply a confirmed fullscreen context when driving the Arbiter directly.
    pub fn set_hidden(&mut self, hidden: bool, now: Duration) {
        let visibility = if hidden {
            Visibility::Fullscreen
        } else {
            Visibility::Visible
        };
        self.set_visibility(visibility, now);
    }

    pub(crate) fn set_visibility(&mut self, visibility: Visibility, now: Duration) {
        self.expire(now);
        self.visibility = visibility;
        if self.hidden() {
            self.end_transient();
            self.user_expanded = None;
            self.on_demand.clear();
            self.return_at = None;
            self.alerts.retain(|a| {
                let allowed = visibility.allows_alert(a.break_fullscreen);
                if !allowed {
                    self.notices
                        .push(Notice::ended(&a.snapshot, AlertEndReason::Suppressed));
                }
                allowed
            });
        }
        self.reconcile(now);
    }

    pub(crate) fn set_parked<'a>(&mut self, members: impl Iterator<Item = &'a ActivityId>) {
        for activity in self.activities.values_mut() {
            activity.detached = false;
        }
        for id in members {
            self.park(id, true);
        }
    }

    pub(crate) fn park(&mut self, id: &ActivityId, detached: bool) {
        if let Some(a) = self.activities.get_mut(id) {
            a.detached = detached;
        }
    }

    fn ranked(&self) -> Vec<&Activity> {
        let mut ranked: Vec<_> = self
            .activities
            .values()
            .filter(|a| !a.detached && a.resident != Residency::Off)
            .collect();
        ranked.sort_unstable_by_key(|a| std::cmp::Reverse((a.priority, a.arrival)));
        ranked
    }

    pub(crate) fn select_seat(
        &mut self,
        anchor: Anchor,
        residents: Vec<ActivityId>,
        current: Option<&ActivityId>,
        reverse: bool,
        now: Duration,
    ) -> Option<WheelSeat> {
        let mut seats: Vec<_> = residents.into_iter().map(WheelSeat::Activity).collect();
        let dock = anchor == Anchor::Dock;
        if dock {
            if seats.is_empty() {
                seats.push(WheelSeat::Residents);
            }
            seats.extend(
                self.demand_candidates
                    .iter()
                    .cloned()
                    .map(WheelSeat::Activity),
            );
        }
        let n = seats.len();
        if n < 2 {
            return None;
        }
        let current = if dock {
            self.on_demand.last().or(current)
        } else {
            current
        };
        let i = seats
            .iter()
            .position(|seat| matches!(seat, WheelSeat::Activity(id) if Some(id) == current))
            .unwrap_or(0);
        let next = seats.swap_remove(if reverse {
            (i + n - 1) % n
        } else {
            (i + 1) % n
        });
        if dock {
            self.show_dock_seat(&next, now);
        }
        Some(next)
    }

    pub(crate) fn show_dock_seat(&mut self, seat: &WheelSeat, now: Duration) {
        self.on_demand.clear();
        if let WheelSeat::Activity(id) = seat
            && self.demand_candidates.contains(id)
        {
            self.on_demand.push(id.clone());
        }
        self.return_at = None;
        self.dock_inside = true;
        self.reconcile(now);
    }

    pub fn dock_hover(&mut self, inside: bool, now: Duration) {
        self.expire(now);
        self.dock_inside = inside;
        self.update_return(now);
    }

    fn update_return(&mut self, now: Duration) {
        if !self.dock_inside && !self.on_demand.is_empty() {
            self.return_at
                .get_or_insert(now.saturating_add(ON_DEMAND_LEAVE_DELAY));
        } else {
            self.return_at = None;
        }
    }

    pub fn banner_hover(&mut self, inside: bool, now: Duration) {
        self.expire(now);
        if let Some(a) = self
            .alerts
            .iter_mut()
            .find(|a| a.level == InterruptionLevel::Banner && a.active())
        {
            match (a.stay, inside) {
                (Stay::Until(at), true) => a.stay = Stay::Paused(at.saturating_sub(now)),
                (Stay::Paused(left), false) => {
                    a.stay = Stay::Until(now.saturating_add(left.max(HOVER_RESUME_FLOOR)))
                }
                _ => {}
            }
        }
    }

    pub(crate) fn can_summon_on_demand(&self) -> bool {
        self.decision.dock.is_empty()
            && self.decision.expanded.is_none()
            && self.allows_anchor_click()
            && !self.demand_candidates.is_empty()
    }

    pub fn click_idle(&mut self, now: Duration) {
        self.expire(now);
        if self.allows_anchor_click() && self.decision.dock.is_empty() {
            if self.decision.expanded.is_some() {
                self.close(now);
            } else {
                self.select_seat(Anchor::Dock, Vec::new(), None, false, now);
            }
        }
    }

    pub(crate) fn allows_anchor_click(&self) -> bool {
        !self.hidden()
            && !self
                .alerts
                .iter()
                .any(|a| a.level == InterruptionLevel::Prominent && a.active())
    }

    pub fn click_activity(&mut self, id: &ActivityId, now: Duration) {
        self.expire(now);
        if !self.allows_anchor_click() {
            return;
        }
        if matches!(&self.user_expanded, Some(Owner::Activity(active)) if active == id) {
            self.close(now);
            return;
        }
        let visible = self.decision.dock.contains(&Owner::Activity(id.clone()))
            || self
                .activities
                .get(id)
                .is_some_and(|a| a.detached && a.resident != Residency::Off);
        if visible {
            self.user_expanded = Some(Owner::Activity(id.clone()));
            self.reconcile(now);
        }
    }

    pub(crate) fn open_more(&mut self, now: Duration) {
        // 更多与用户展开同级，banner 带剩余时长回队，prominent 抢占后不恢复。
        self.user_expanded = Some(Owner::Overflow(Anchor::Dock));
        self.reconcile(now);
    }

    pub fn close(&mut self, now: Duration) {
        self.expire(now);
        if let Some(Owner::Alert(id)) = self.decision.expanded.clone() {
            self.finish(&id, AlertEndReason::User, now);
        } else {
            self.user_expanded = None;
            self.reconcile(now);
        }
    }

    pub(crate) fn finish(&mut self, id: &AlertId, reason: AlertEndReason, now: Duration) {
        if let Some(i) = self.alerts.iter().position(|a| &a.snapshot.id == id) {
            let alert = self.alerts.remove(i);
            self.notices.push(Notice::ended(&alert.snapshot, reason));
        }
        self.reconcile(now);
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        self.alerts
            .iter()
            .filter_map(Alert::deadline)
            .chain(self.activities.values().filter_map(|a| a.grace))
            .chain(self.return_at)
            .min()
    }

    // 宿主只需要首次呈现回执，重排、抢占后恢复都不重复报告。
    pub(crate) fn record_host_alert(&mut self, visible: impl FnOnce() -> bool) -> Option<Arc<str>> {
        if let Some(Owner::Alert(id)) = &self.decision.expanded
            && id.plugin.as_ref() == HOST_ALERT_CHANNEL
            && let Some(a) = self.alerts.iter_mut().find(|a| a.snapshot.id == *id)
            && !a.shown
            && !id.id.starts_with(PREVIEW_ALERT_PREFIX)
            && visible()
        {
            a.shown = true;
            return Some(id.id.clone());
        }
        None
    }

    pub fn expire(&mut self, now: Duration) {
        while let Some(at) = self.next_deadline().filter(|at| *at <= now) {
            self.activities.retain(|_, a| a.grace != Some(at));
            if self.return_at == Some(at) {
                self.return_at = None;
                self.on_demand.clear();
            }
            self.alerts.retain(|a| {
                if a.deadline() != Some(at) {
                    return true;
                }
                let reason = if a.active() {
                    AlertEndReason::Timeout
                } else {
                    AlertEndReason::Expired
                };
                self.notices.push(Notice::ended(&a.snapshot, reason));
                false
            });
            self.decide(at);
        }
    }

    pub(crate) fn reconcile(&mut self, now: Duration) {
        self.decide(now);
        // A just-promoted Alert can have zero remaining stay. Drain this instant
        // before publishing either layer, including cascades of zero-duration Alerts.
        self.expire(now);
    }

    fn decide(&mut self, now: Duration) {
        self.dock_order
            .retain(|id| self.activities.contains_key(id));
        // 滚轮与更多共用同一次仲裁的顺序，手动排序仅作用于可见单元。
        let mut candidates = std::mem::take(&mut self.demand_candidates);
        candidates.clear();
        let mut members = Vec::new();
        for a in self.ranked() {
            // 全屏例外只允许提醒使用锚点，不能带出活跃或刚归位的按需项。
            if a.resident == Residency::OnDemand && self.hidden() {
                continue;
            }
            if a.resident == Residency::OnDemand && !a.snapshot.active {
                candidates.push(a.snapshot.id.clone());
                if !self.on_demand.contains(&a.snapshot.id) {
                    continue;
                }
            }
            members.push(a.snapshot.id.clone());
        }
        // 归位和停止活跃都能申请临时显示，只有本次仲裁的候选才需要归还。
        self.on_demand.retain(|id| candidates.contains(id));
        self.demand_candidates = candidates;
        if !self.dock_order.is_empty() {
            // Keep explicit drops in their relative order. New or reprioritized
            // Activities still occupy the seats assigned by their effective Priority.
            let ordered: Vec<_> = self
                .dock_order
                .iter()
                .filter(|id| members.contains(id))
                .collect();
            for (slot, id) in members
                .iter_mut()
                .filter(|slot| self.dock_order.contains(slot))
                .zip(ordered)
            {
                slot.clone_from(id);
            }
        }
        self.user_expanded = self.user_expanded.take().filter(|owner| match owner {
            Owner::Activity(id) => {
                members.contains(id)
                    || self
                        .activities
                        .get(id)
                        .is_some_and(|a| a.detached && a.resident != Residency::Off)
            }
            // 只有 Stage 知道当前宽度下实际折叠了哪些单元，由它校验入口和候选。
            Owner::Overflow(Anchor::Dock) => true,
            _ => false,
        });
        let prominent = self
            .alerts
            .iter()
            .any(|a| a.level == InterruptionLevel::Prominent);
        if prominent {
            self.end_transient();
            self.user_expanded = None;
        }
        let transient = self.transient.as_ref().is_some_and(|t| t.expanded);
        if transient {
            self.user_expanded = None;
        }
        let blocked = prominent || transient || self.user_expanded.is_some();
        if blocked {
            for a in self
                .alerts
                .iter_mut()
                .filter(|a| a.level == InterruptionLevel::Banner && a.active())
            {
                a.stay = Stay::Queued(a.stay.remaining(now));
            }
        }
        self.alerts.retain(|a| {
            if a.level == InterruptionLevel::Banner && !a.active() && a.expires <= now && blocked {
                self.notices
                    .push(Notice::ended(&a.snapshot, AlertEndReason::Expired));
                false
            } else {
                true
            }
        });
        let expanded = if transient {
            None
        } else if let Some(owner) = &self.user_expanded {
            Some(owner.clone())
        } else {
            let level = if prominent {
                InterruptionLevel::Prominent
            } else {
                InterruptionLevel::Banner
            };
            self.activate_first(level, now).map(Owner::Alert)
        };
        let peek = if transient || expanded.is_some() {
            self.alerts.retain(|a| {
                if a.level != InterruptionLevel::Peek {
                    return true;
                }
                self.notices
                    .push(Notice::ended(&a.snapshot, AlertEndReason::Suppressed));
                false
            });
            None
        } else {
            self.activate_first(InterruptionLevel::Peek, now)
        };
        let dock = if self.hidden() && expanded.is_none() {
            Vec::new()
        } else {
            peek.into_iter()
                .map(Owner::Alert)
                .chain(members.into_iter().map(Owner::Activity))
                .collect()
        };
        self.decision = Decision { dock, expanded };
        self.update_return(now);
    }

    fn activate_first(&mut self, level: InterruptionLevel, now: Duration) -> Option<AlertId> {
        let a = self.alerts.iter_mut().find(|a| a.level == level)?;
        if let Stay::Queued(left) = a.stay {
            a.stay = Stay::Until(now.saturating_add(left));
        }
        Some(a.snapshot.id.clone())
    }
}
