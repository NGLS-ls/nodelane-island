//! 普通事件和编辑通知分别有界合并，Alert 结局按在途版本留存，共用投递顺序。
//! A plugin producing many distinct snapshots can wait for outbox space. Revoking
//! its generation releases that wait even if the UI never consumes another command.
use crate::{
    GenerationState, PluginEvent,
    prefs::{PageSlot, PrefsCapabilities, PrefsSessionId, PrefsUpdate, PreviewSlot},
};
use island_core::{
    activity::{
        ActivityId, ActivityViews, AlertEndReason, AlertId, AlertSnapshot, ExpandedViews,
        HOST_ALERT_CHANNEL, HostCommand, PREVIEW_ALERT_PREFIX,
    },
    arbiter::Owner,
    hotkey::CommandTargets,
    layout::{Identity, NodeId},
    prefs::{PreviewResponse, PreviewUnavailable},
    stage::{Input, TextEdit},
    view::{EditorEvent, Key, TextStyle, View, ViewKind, Width},
};
use std::{
    collections::{HashMap, VecDeque, hash_map},
    ops::Range,
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForSingleObject},
};

const CAPACITY: usize = 256;
pub(crate) const INBOX_FULL: &str = "plugin inbox is full";
pub(crate) const TRANSIENT_PREFIX: &str = "\0island/transient/";

/// A Stage reply can arrive after an id has been reused, even in a successor VM.
pub(crate) fn next_revision() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .expect("exhausted all publication revisions")
}

/// 宿主专用 Channel。同一 id 更新原 Alert；按钮的 Key 独立标识动作。
pub fn host_alert(id: &str, expanded: ExpandedViews) -> HostCommand {
    let mut snapshot = banner_snapshot(id, expanded);
    snapshot.revision = next_revision();
    HostCommand::Alert(snapshot)
}

pub fn host_banner(id: &str, message: &str) -> HostCommand {
    host_alert(
        id,
        ExpandedViews {
            center: Some(View::text(message, TextStyle::Label)),
            ..Default::default()
        },
    )
}

/// 宿主诊断动作的目标独立于 Alert id；空目标表示打开宿主诊断入口。
pub fn diagnostic_banner(id: &str, plugin: &str, message: &str) -> HostCommand {
    host_alert(id, diagnostic_views(plugin, message))
}

/// 试发沿用插件的 Channel 和 Arbiter 策略，不复用业务 Alert 的身份或回调。
pub fn preview_alert(plugin: &str, channel: &str, response: PreviewResponse) -> HostCommand {
    let revision = next_revision();
    let id = AlertId::new(plugin, &format!("{PREVIEW_ALERT_PREFIX}{revision}"));
    let mut snapshot = AlertSnapshot::new(id, response.views);
    snapshot.channel = channel.into();
    snapshot.revision = revision;
    snapshot.accent = response.accent;
    HostCommand::Alert(Box::new(snapshot))
}

fn diagnostic_views(plugin: &str, message: &str) -> ExpandedViews {
    let mut button = View::button(View::text("查看与处理", TextStyle::Label)).key(plugin);
    button.common.frame.width = Width::Fill;
    ExpandedViews {
        center: Some(View::text(message, TextStyle::Label)),
        bottom: Some(button),
        ..Default::default()
    }
}

fn banner_snapshot(id: &str, expanded: ExpandedViews) -> Box<AlertSnapshot> {
    let views = ActivityViews {
        expanded,
        ..Default::default()
    };
    let mut snapshot = AlertSnapshot::new(AlertId::new(HOST_ALERT_CHANNEL, id), views);
    snapshot.channel = HOST_ALERT_CHANNEL.into();
    Box::new(snapshot)
}

pub(crate) fn event(manual: bool) -> windows::core::Result<OwnedHandle> {
    // SAFETY: The event is unnamed and returned owned. OwnedHandle closes it exactly once.
    unsafe {
        Ok(OwnedHandle::from_raw_handle(
            CreateEventW(None, manual, false, None)?.0,
        ))
    }
}

pub(crate) fn signal(event: &OwnedHandle) {
    // SAFETY: The borrowed event is live for the duration of SetEvent.
    unsafe { SetEvent(HANDLE(event.as_raw_handle())) }.expect("owned event is valid");
}

/// Round up so that a sub-millisecond timer does not spin. INFINITE is reserved for idle.
pub(crate) fn wait_ms(duration: Duration) -> u32 {
    duration
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(INFINITE - 1)) as u32
}

// 每代每个在途 Alert 只有一个槽。只有插件发布才能建槽，回执只能把当前版本转为终态。
enum AlertSlot {
    Live { revision: u64 },
    Ended { order: u64 },
}

#[derive(Default)]
struct Incoming {
    queue: VecDeque<(u64, PluginEvent)>,
    // 正文与偏好输入互不挤占。历史提交有上限，每个在途编辑框仍能交付最后一份全文。
    editors: HashMap<ActivityId, (Key, u64)>,
    edits: VecDeque<(u64, TextEdit)>,
    next_order: u64,
    alerts: HashMap<AlertId, AlertSlot>,
    ended: VecDeque<(u64, AlertId, u64, AlertEndReason)>,
    transient: Option<ActivityId>,
    transient_event: Option<(u64, PluginEvent)>,
    executing_preview: Weak<PreviewSlot>,
    closed: bool,
    selected: Option<Arc<PageSlot>>,
    capabilities: PrefsCapabilities,
    initialized: bool,
}

impl Incoming {
    fn is_empty(&self) -> bool {
        self.queue.is_empty()
            && self.edits.is_empty()
            && self.ended.is_empty()
            && self.transient_event.is_none()
    }

    // 迟到或已被覆盖的通知不入队，也不唤醒插件。
    fn enqueue_edit(&mut self, edit: TextEdit) -> bool {
        use EditorEvent::*;

        if !matches!((self.editors.get(&edit.id), &edit.node),
            (Some((key, generation)), NodeId::Stable(Identity::Key(node)))
            if node == key && edit.path.generation == *generation)
        {
            return false;
        }
        // 只合并相邻的同类快照，不能跨过按钮、焦点交接或显式确认。
        if matches!(edit.kind, Change | SelectionChange | Commit)
            && self.edits.back().is_some_and(|(last, old)| {
                *last + 1 == self.next_order && old.id == edit.id && old.kind == edit.kind
            })
        {
            self.edits.pop_back();
        } else if self.edits.len() >= CAPACITY {
            let transient = |kind| matches!(kind, SelectionChange | Focus);
            if let Some(i) = self.edits.iter().position(|(_, e)| transient(e.kind)) {
                self.edits.remove(i);
            } else if transient(edit.kind) {
                return false;
            } else if let Some(group) = self.superseded_edit(&edit.id, edit.kind) {
                // 同一序号区间中只撤销依赖该文档旧版本的动作，不影响后续版本。
                self.edits
                    .retain(|(at, old)| !group.contains(at) || old.id != edit.id);
                self.queue.retain(|(at, event)| match event {
                    PluginEvent::Click { owner, .. }
                    | PluginEvent::ButtonHold { owner, .. }
                    | PluginEvent::SliderCommit { owner, .. } => {
                        !group.contains(at)
                            || !matches!(owner, Owner::Activity(id) if id == &edit.id)
                    }
                    _ => true,
                });
            }
        }
        self.edits.push_back((self.next_order, edit));
        true
    }

    // 聚焦和选区已优先淘汰。按结束编辑时的通知顺序倒查，缺少订阅时仍视作同一组。
    // 只有整组各自都有更新值才能淘汰，不能让确认越过它所依赖的提交。
    fn superseded_edit(&self, id: &ActivityId, mut next: EditorEvent) -> Option<Range<u64>> {
        use EditorEvent::*;

        let mut group = self.next_order..self.next_order;
        let mut kinds = next.bit();
        let mut newer = 0;
        for (at, old) in self.edits.iter().rev() {
            if &old.id != id {
                continue;
            }
            if !matches!(
                (old.kind, next),
                (Change, Commit | Submit | Cancel | Blur)
                    | (Commit, Submit | Blur)
                    | (Submit | Cancel, Blur)
            ) {
                if kinds & !newer == 0 {
                    return Some(group);
                }
                newer |= kinds;
                kinds = 0;
                group.end = group.start;
            }
            group.start = *at;
            kinds |= old.kind.bit();
            next = old.kind;
        }
        (kinds & !newer == 0).then_some(group)
    }

    fn pop(&mut self) -> Option<PluginEvent> {
        // 空队列用尚未分配的下一序号，排在所有待处理事件之后。
        let ordinary = self.queue.front().map_or(self.next_order, |e| e.0);
        let edit = self.edits.front().map_or(self.next_order, |e| e.0);
        let ended = self.ended.front().map_or(self.next_order, |e| e.0);
        // 先撤销已关闭的 Transient，避免积压的异步结果继续发送用户内容。
        if let Some((first, event)) = &self.transient_event
            && (matches!(event, PluginEvent::TransientEnded(_))
                || *first < ordinary.min(edit).min(ended))
        {
            return self.transient_event.take().map(|(_, event)| event);
        }
        // 共用投递序号，确保按钮点击先于同一次操作产生的 Alert 结局。
        if ended < ordinary.min(edit) {
            let (_, id, revision, reason) = self.ended.pop_front().expect("已检查队首");
            self.alerts.remove(&id);
            return Some(PluginEvent::AlertEnded(id, revision, reason));
        }
        if edit < ordinary {
            return self
                .edits
                .pop_front()
                .map(|(_, e)| PluginEvent::TextEditor(e));
        }
        self.queue.pop_front().map(|(_, event)| event)
    }
}

pub(crate) struct Inbox {
    pending: Mutex<Incoming>,
    wake: OwnedHandle,
}

impl Inbox {
    pub fn new() -> windows::core::Result<Self> {
        Ok(Self {
            pending: Mutex::default(),
            wake: event(false)?,
        })
    }

    pub fn handle(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn track_alert(&self, id: &AlertId, revision: Option<u64>) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        if inbox.closed {
            return;
        }
        // 同名重发、更新或主动 dismiss 都撤销旧版本尚未消费的结局。
        let previous = match revision {
            Some(revision) => inbox
                .alerts
                .insert(id.clone(), AlertSlot::Live { revision }),
            None => inbox.alerts.remove(id),
        };
        if let Some(AlertSlot::Ended { order }) = previous {
            let index = inbox
                .ended
                .binary_search_by_key(&order, |e| e.0)
                .expect("终态与队列一一对应");
            inbox.ended.remove(index);
        }
        // 在发布线程按在途数量预留空间；桌面投递结局只追加，不分配树节点或扩容。
        if inbox.alerts.len() > inbox.ended.capacity() {
            let additional = inbox.alerts.len() - inbox.ended.len();
            inbox.ended.reserve(additional);
        }
    }

    fn track_transient(&self, id: Option<&ActivityId>) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        if !inbox.closed {
            inbox.transient = id.cloned();
            inbox.transient_event = None;
        }
    }

    fn track_editor(&self, id: &ActivityId, document: Option<(Key, u64)>) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        if inbox.closed || inbox.editors.get(id) == document.as_ref() {
            return;
        }
        // 文档切换或撤回后，不把旧草稿留到同名编辑框再次出现时交付。
        if inbox.editors.remove(id).is_some() {
            inbox.edits.retain(|(_, edit)| &edit.id != id);
        }
        if let Some(document) = document {
            inbox.editors.insert(id.clone(), document);
        }
    }

    pub fn push(&self, event: PluginEvent) -> bool {
        // Lifecycle changes must revoke the corresponding output slot atomically.
        if let PluginEvent::PrefsClose(id) = event {
            return self.close_prefs(id);
        }
        if let PluginEvent::PrefsOpen(id) = event {
            // open_prefs already queued the open for this opaque session id.
            return self.selected(id).is_some();
        }
        if let PluginEvent::PrefsAction(id, action) = event {
            return self.prefs_action(id, action);
        }
        let mut inbox = self.pending.lock().expect("inbox lock");
        self.enqueue(&mut inbox, event)
    }

    pub fn capabilities(&self) -> PrefsCapabilities {
        self.pending.lock().expect("inbox lock").capabilities
    }

    pub fn initialized(&self) {
        self.pending.lock().expect("inbox lock").initialized = true;
    }

    pub fn lacks_preview(&self) -> bool {
        let inbox = self.pending.lock().expect("inbox lock");
        inbox.initialized && !inbox.capabilities.preview
    }

    pub fn register_prefs(&self, preferences: bool, preview: bool) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        inbox.capabilities.preferences |= preferences;
        inbox.capabilities.preview |= preview;
    }

    pub fn open_prefs(&self, slot: Arc<PageSlot>) -> bool {
        let mut inbox = self.pending.lock().expect("inbox lock");
        if inbox.closed {
            return false;
        }
        let id = slot.id;
        if let Some(old) = inbox.selected.replace(slot) {
            old.publish(PrefsUpdate::Closed);
        }
        self.enqueue(&mut inbox, PluginEvent::PrefsOpen(id))
    }

    pub fn selected(&self, id: PrefsSessionId) -> Option<Arc<PageSlot>> {
        self.pending
            .lock()
            .expect("inbox lock")
            .selected
            .as_ref()
            .filter(|slot| slot.id == id)
            .cloned()
    }

    pub fn close_prefs(&self, id: PrefsSessionId) -> bool {
        let mut inbox = self.pending.lock().expect("inbox lock");
        self.revoke(&mut inbox, id)
    }

    fn revoke(&self, inbox: &mut Incoming, id: PrefsSessionId) -> bool {
        if let Some(slot) = inbox.selected.take_if(|slot| slot.id == id) {
            slot.publish(PrefsUpdate::Closed);
            return self.enqueue(inbox, PluginEvent::PrefsClose(id));
        }
        false
    }

    pub fn reject_input(&self, id: PrefsSessionId, reason: String) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        // 与入队共用锁。保留有效页面和其他事件，撤销可能用旧草稿保存的后续动作。
        let before = inbox.queue.len();
        inbox
            .queue
            .retain(|(_, e)| !matches!(e, PluginEvent::PrefsAction(s, _) if *s == id));
        if let Some(slot) = inbox.selected.as_ref().filter(|s| s.id == id) {
            // 仅结算被移除的动作；当前动作要等错误发布后才能结束。
            slot.finish_actions(before - inbox.queue.len());
            slot.publish(PrefsUpdate::InputFailed(reason));
        }
    }

    pub fn prefs_action(
        &self,
        id: PrefsSessionId,
        action: island_core::prefs::PrefsActionEvent,
    ) -> bool {
        let mut inbox = self.pending.lock().expect("inbox lock");
        // 分别给 Settings、通知变化、HTTP 回执、会话切换和一个可替换的普通事件留位。
        // 连偏好动作本身也积压到上限时撤销整份草稿，禁止保存越过被拒绝的输入。
        const MAX_ACTIONS: usize = CAPACITY - 5;
        if inbox.queue.len() >= MAX_ACTIONS
            && inbox
                .queue
                .iter()
                .filter(|(_, e)| matches!(e, PluginEvent::PrefsAction(..)))
                .count()
                >= MAX_ACTIONS
        {
            self.revoke(&mut inbox, id);
            return false;
        }
        // 持锁期间 selected 保证收件箱未关闭，计数成功后入队不会再被拒绝。
        inbox
            .selected
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.begin_action())
            && self.enqueue(&mut inbox, PluginEvent::PrefsAction(id, action))
    }

    fn enqueue(&self, inbox: &mut Incoming, event: PluginEvent) -> bool {
        if inbox.closed {
            return false;
        }
        let empty = inbox.is_empty();
        let order = inbox.next_order;
        if let PluginEvent::AlertEnded(id, revision, reason) = event {
            if let Some(slot) = inbox.alerts.get_mut(&id)
                && matches!(slot, AlertSlot::Live { revision: current } if *current == revision)
            {
                *slot = AlertSlot::Ended { order };
                debug_assert!(inbox.ended.len() < inbox.ended.capacity());
                inbox.ended.push_back((order, id, revision, reason));
            } else {
                // 路由仍有效，迟到或重复的回执不入队，也不唤醒插件。
                return true;
            }
        } else if let PluginEvent::TransientExpanded(id) | PluginEvent::TransientEnded(id) = &event
        {
            if inbox.transient.as_ref() != Some(id) {
                return true;
            }
            // 结束覆盖尚未消费的展开，避免插件恢复后才为已关闭的 Transient 发起工作。
            if matches!(event, PluginEvent::TransientEnded(_)) {
                inbox.transient = None;
            } else if inbox.transient_event.is_some() {
                return true;
            }
            inbox.transient_event = Some((order, event));
        } else if let PluginEvent::TextEditor(edit) = event {
            if !inbox.enqueue_edit(edit) {
                return true;
            }
        } else {
            Self::enqueue_ordinary(&mut inbox.queue, order, event);
        }
        inbox.next_order = order.checked_add(1).expect("exhausted all inbox positions");
        if empty {
            signal(&self.wake);
        }
        true
    }

    fn enqueue_ordinary(queue: &mut VecDeque<(u64, PluginEvent)>, order: u64, event: PluginEvent) {
        if matches!(
            event,
            PluginEvent::PrefsOpen(_) | PluginEvent::PrefsClose(_)
        ) {
            // Only the final selection can mount. Release payloads targeting a revoked page,
            // keeping a single non-evictable lifecycle event even under a stalled VM.
            queue.retain(|(_, event)| {
                !matches!(
                    event,
                    PluginEvent::PrefsOpen(_)
                        | PluginEvent::PrefsClose(_)
                        | PluginEvent::PrefsAction(..)
                )
            });
        }
        let previous = match &event {
            // 每次按压只保留一条待处理连发，不合并首次长按，也不借用上次按压的投递位置。
            PluginEvent::ButtonHold { repeat: Some(token), .. } => queue.iter().position(|(_, e)| {
                matches!(e, PluginEvent::ButtonHold { repeat: Some(other), .. } if other == token)
            }),
            // 快速翻页只保留同一发布、同一代分页器的最新目标页。
            PluginEvent::PageChanged(page) => queue.iter().position(|(_, e)| {
                matches!(e, PluginEvent::PageChanged(old)
                    if old.id == page.id && old.node == page.node && old.path == page.path)
            }),
            // 慢插件只保留同一画布的最新悬停坐标（含移出 nil）。
            PluginEvent::CanvasHover(hover) => queue.iter().position(|(_, e)| {
                matches!(e, PluginEvent::CanvasHover(old)
                    if old.owner == hover.owner
                        && old.node == hover.node
                        && match &hover.node {
                            NodeId::Path(_) => old.path == hover.path,
                            NodeId::Stable(_) => old.path.same_scope(&hover.path),
                        })
            }),
            PluginEvent::Presentation(id, _) => queue
                .iter()
                .position(|(_, e)| matches!(e, PluginEvent::Presentation(other, _) if other == id)),
            PluginEvent::Settings(_) => queue
                .iter()
                .position(|(_, e)| matches!(e, PluginEvent::Settings(_))),
            PluginEvent::Notifications => queue
                .iter()
                .position(|(_, e)| matches!(e, PluginEvent::Notifications)),
            PluginEvent::HttpReady => queue
                .iter()
                .position(|(_, e)| matches!(e, PluginEvent::HttpReady)),
            _ => None,
        };
        if let Some(index) = previous {
            // 合并保留最新投递序号，不能借被覆盖事件的位置越过 Alert 结束回执。
            queue.remove(index);
        } else if queue.len() == CAPACITY {
            let index = queue
                .iter()
                .position(|(_, e)| {
                    !matches!(
                        e,
                        PluginEvent::Settings(_)
                            | PluginEvent::Notifications
                            | PluginEvent::HttpReady
                            | PluginEvent::PrefsOpen(_)
                            | PluginEvent::PrefsClose(_)
                            | PluginEvent::PrefsAction(..)
                    )
                })
                .expect("队列为可替换事件保留了一个位置");
            if let Some((_, PluginEvent::Preview(job))) = queue.remove(index) {
                job.complete(Err(PreviewUnavailable::Failed(INBOX_FULL.into())));
            }
        }
        queue.push_back((order, event));
    }

    pub fn unload(&self) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        if inbox.closed {
            return;
        }
        inbox.closed = true;
        inbox.editors.clear();
        inbox.edits.clear();
        inbox.transient = None;
        inbox.transient_event = None;
        if let Some(slot) = inbox.selected.take() {
            slot.publish(PrefsUpdate::Closed);
        }
        let queued = std::mem::replace(&mut inbox.queue, [(0, PluginEvent::Unload)].into());
        let alerts = std::mem::take(&mut inbox.alerts);
        let ended = std::mem::take(&mut inbox.ended);
        let executing = std::mem::take(&mut inbox.executing_preview);
        signal(&self.wake);
        drop(inbox);
        drop((alerts, ended));

        if let Some(reply) = executing.upgrade() {
            reply.complete(Err(PreviewUnavailable::NotRunning));
        }
        for (_, event) in queued {
            if let PluginEvent::Preview(job) = event {
                job.complete(Err(PreviewUnavailable::NotRunning));
            }
        }
    }

    pub fn pop(&self) -> Option<PluginEvent> {
        let mut inbox = self.pending.lock().expect("inbox lock");
        let event = inbox.pop()?;
        // The single VM thread can still be inside this callback when the generation retires.
        inbox.executing_preview = match &event {
            PluginEvent::Preview(job) => job.reply.clone(),
            _ => Weak::new(),
        };
        Some(event)
    }

    pub fn batch_len(&self) -> usize {
        // 终态也计入每轮预算，剩余工作由 finish_batch 继续唤醒。
        let inbox = self.pending.lock().expect("inbox lock");
        (inbox.queue.len()
            + inbox.edits.len()
            + inbox.ended.len()
            + usize::from(inbox.transient_event.is_some()))
        .min(CAPACITY)
    }

    pub fn finish_batch(&self) {
        let mut inbox = self.pending.lock().expect("inbox lock");
        inbox.executing_preview = Weak::new();
        if inbox.is_empty() {
            // SAFETY: A different ready handle can win the wait while the inbox event
            // is also signaled. Clear that consumed signal under the producers' lock.
            unsafe { ResetEvent(self.handle()) }.expect("owned event is valid");
        } else {
            signal(&self.wake);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Subject {
    Activity(ActivityId),
    Transient(ActivityId),
    Alert(AlertId),
}

impl Subject {
    fn of(command: &HostCommand) -> Self {
        match command {
            HostCommand::Upsert(s) => Self::Activity(s.id.clone()),
            HostCommand::Transient(s) | HostCommand::UpdateTransient(s) => {
                Self::Transient(s.id.clone())
            }
            HostCommand::End(id) if id.id.starts_with(TRANSIENT_PREFIX) => {
                Self::Transient(id.clone())
            }
            HostCommand::End(id) => Self::Activity(id.clone()),
            HostCommand::Alert(s) => Self::Alert(s.id.clone()),
            HostCommand::Dismiss(id) => Self::Alert(id.clone()),
        }
    }

    fn is_host(&self) -> bool {
        matches!(self, Self::Alert(id) if &*id.plugin == HOST_ALERT_CHANNEL)
    }

    fn end(self) -> HostCommand {
        match self {
            Self::Activity(id) | Self::Transient(id) => HostCommand::End(id),
            Self::Alert(id) => HostCommand::Dismiss(id),
        }
    }
}

struct WatchdogBanners {
    generation: u64,
    episodes: Range<u64>,
    // Identical snapshots apart from the Alert id. Keep the last one ready to move.
    last: Box<AlertSnapshot>,
}

fn watchdog_id(generation: u64, episode: u64) -> String {
    format!("watchdog/{generation}/{episode}")
}

#[derive(Default)]
struct Outgoing {
    closed: bool,
    // 每个插件只保留最新的代次声明；全岛只有最后一次按键可请求展开。
    commands: VecDeque<Input>,
    command_batch: Option<usize>,
    expansion: Option<(ActivityId, u64, u64)>,
    // Only the lifecycle coordinator writes here. Policies and retirement must
    // reach the Stage before the first snapshot from a successor.
    controls: VecDeque<Input>,
    // One diagnostic slot per live generation, revoked on retirement. A stalled UI
    // can fill all snapshot slots without blocking the shared watchdog or losing a banner.
    watchdog: VecDeque<WatchdogBanners>,
    order: VecDeque<Subject>,
    pending: HashMap<Subject, (u64, HostCommand)>,
    // Track only delivered snapshots, with the last revision for Alerts.
    published: HashMap<u64, HashMap<Subject, u64>>,
    retiring: VecDeque<hash_map::IntoKeys<Subject, u64>>,
}

impl Outgoing {
    fn is_empty(&self) -> bool {
        self.controls.is_empty()
            && self.commands.is_empty()
            && self.expansion.is_none()
            && self.order.is_empty()
            && self.retiring.is_empty()
            && self.watchdog.is_empty()
    }

    fn discard_generation(&mut self, generation: u64, keep_host_alert: bool) {
        self.expansion.take_if(|(_, g, _)| *g == generation);
        self.watchdog.retain(|b| b.generation != generation);
        self.order.retain(|key| {
            if !(keep_host_alert && key.is_host())
                && self.pending.get(key).is_some_and(|(g, _)| *g == generation)
            {
                self.pending.remove(key);
                false
            } else {
                true
            }
        });
    }

    fn expansion(&mut self) -> Option<Input> {
        let (id, _, _) = self.expansion.as_ref()?;
        // 同一次回调可能刚刚创建或更新目标，先送达它的快照。
        if self.pending.contains_key(&Subject::Activity(id.clone())) {
            return None;
        }
        let (id, generation, serial) = self.expansion.take()?;
        Some(Input::ExpandCommand(id, generation, serial))
    }

    fn queue_commands(&mut self, plugin: &str, generation: u64, targets: Arc<CommandTargets>) {
        // 原位合并，不能让反复增删活动的插件凭 ID 排序一直抢在其他插件之前。
        for input in &mut self.commands {
            if let Input::Commands(id, g, commands) = input
                && id.as_ref() == plugin
            {
                *g = generation;
                *commands = targets;
                return;
            }
        }
        self.commands
            .push_back(Input::Commands(plugin.into(), generation, targets));
    }

    fn next_input(&mut self) -> Option<Input> {
        if let Some(control) = self.controls.pop_front() {
            // 换代后，先同步已排队的撤销，再投递新代快照。
            self.command_batch = None;
            return Some(control);
        }
        // 每轮只处理开始时已有的目录，期间新增的排到快照、撤回和看门狗之后。
        let remaining = self.command_batch.get_or_insert(self.commands.len());
        if *remaining > 0 {
            *remaining -= 1;
            return self.commands.pop_front();
        }
        self.command_batch = None;
        self.expansion()
            .or_else(|| self.pop().map(Input::Command))
            .or_else(|| self.commands.pop_front())
    }

    fn pop(&mut self) -> Option<HostCommand> {
        if let Some(mut banners) = self.watchdog.pop_front() {
            let episode = banners.episodes.next().expect("nonempty watchdog slot");
            let mut snapshot = if banners.episodes.is_empty() {
                banners.last
            } else {
                let mut snapshot = banners.last.clone();
                snapshot.id.id = watchdog_id(banners.generation, episode).into();
                self.watchdog.push_back(banners);
                snapshot
            };
            snapshot.revision = next_revision();
            return Some(HostCommand::Alert(snapshot));
        }
        if let Some(owners) = self.retiring.front_mut() {
            let command = owners.next().expect("nonempty retirement").end();
            if owners.len() == 0 {
                self.retiring.pop_front();
            }
            return Some(command);
        }
        let key = self.order.pop_front()?;
        let (generation, command) = self
            .pending
            .remove(&key)
            .expect("one command per queued id");
        if !key.is_host() {
            let ids = self.published.entry(generation).or_default();
            match &command {
                HostCommand::Upsert(_) | HostCommand::Transient(_) => {
                    ids.insert(key, 0);
                }
                HostCommand::UpdateTransient(_) => {}
                HostCommand::Alert(snapshot) => {
                    ids.insert(key, snapshot.revision);
                }
                _ => {
                    ids.remove(&key);
                }
            }
        }
        Some(command)
    }
}

pub(crate) struct Outbox {
    queue: Mutex<Outgoing>,
    space: Condvar,
    ready: OwnedHandle,
}

impl Outbox {
    pub fn new() -> windows::core::Result<Self> {
        Ok(Self {
            queue: Mutex::default(),
            space: Condvar::new(),
            ready: event(true)?,
        })
    }

    pub fn sender(self: &Arc<Self>, state: Arc<GenerationState>) -> Sender {
        Sender {
            out: Arc::downgrade(self),
            state,
            commands: false,
            retired: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn handle(&self) -> BorrowedHandle<'_> {
        self.ready.as_handle()
    }

    pub fn close(&self) {
        self.queue.lock().expect("outbox lock").closed = true;
        signal(&self.ready);
        self.space.notify_all();
    }

    pub fn control(&self, input: Input) {
        let q = self.queue.lock().expect("outbox lock");
        let mut q = self
            .space
            .wait_while(q, |q| !q.closed && q.controls.len() == CAPACITY)
            .expect("outbox lock");
        if !q.closed {
            let empty = q.is_empty();
            q.controls.push_back(input);
            if empty {
                signal(&self.ready);
            }
        }
    }

    pub fn forward(&self, mut send: impl FnMut(Input) -> bool) {
        loop {
            let mut q = self.queue.lock().expect("outbox lock");
            if q.closed {
                break;
            }
            if let Some(input) = q.next_input() {
                self.consumed(&q);
                drop(q);
                if !send(input) {
                    self.close();
                    break;
                }
            } else {
                drop(q);
                // SAFETY: Producers and close signal this owned manual-reset event.
                let result =
                    unsafe { WaitForSingleObject(HANDLE(self.ready.as_raw_handle()), INFINITE) };
                assert_eq!(result, WAIT_OBJECT_0, "owned outbox event");
            }
        }
    }

    fn consumed(&self, q: &Outgoing) {
        if q.is_empty() && !q.closed {
            // SAFETY: The queue lock serializes this reset with every empty-to-ready transition.
            unsafe { ResetEvent(HANDLE(self.ready.as_raw_handle())) }
                .expect("owned event is valid");
        }
        self.space.notify_all();
    }

    pub fn try_recv(&self) -> Option<HostCommand> {
        let mut q = self.queue.lock().expect("outbox lock");
        let command = q.pop()?;
        self.consumed(&q);
        Some(command)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<HostCommand> {
        let start = Instant::now();
        loop {
            if let Some(command) = self.try_recv() {
                return Some(command);
            }
            let left = timeout.checked_sub(start.elapsed())?;
            // SAFETY: ready remains open and signaled while any output is available.
            match unsafe { WaitForSingleObject(HANDLE(self.ready.as_raw_handle()), wait_ms(left)) }
            {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => (),
                _ => unreachable!("waiting on the owned outbox event"),
            }
        }
    }

    pub fn drain(&self) -> Vec<HostCommand> {
        let mut q = self.queue.lock().expect("outbox lock");
        let commands = std::iter::from_fn(|| q.pop()).collect();
        self.consumed(&q);
        commands
    }

    fn ended(&self, generation: u64, key: Subject, revision: u64) {
        if let Some(ids) = self
            .queue
            .lock()
            .expect("outbox lock")
            .published
            .get_mut(&generation)
            && let hash_map::Entry::Occupied(entry) = ids.entry(key)
            && *entry.get() == revision
        {
            entry.remove();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Sender {
    out: Weak<Outbox>,
    pub(crate) state: Arc<GenerationState>,
    pub(crate) commands: bool,
    retired: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retirement {
    Unload,
    /// The Stage owns the one-second Activity grace period during generation replacement.
    Reload,
}

impl Sender {
    pub(crate) fn enable_commands(&self, prefix: String, actions: &[crate::PluginCommand]) {
        if self.commands
            && let Some(out) = self.out.upgrade()
        {
            let mut q = out.queue.lock().expect("outbox lock");
            if !q.closed && !self.retired.load(Ordering::Acquire) {
                let mut published = self.state.observations.published();
                published.enable_commands(prefix, actions);
                if !published.commands.is_empty() {
                    q.queue_commands(
                        &self.state.plugin,
                        self.state.handle,
                        published.commands.clone(),
                    );
                    signal(&out.ready);
                    self.state.diagnostics.changed();
                }
            }
        }
    }

    pub(crate) fn expand(&self, id: ActivityId, serial: u64) {
        if self.commands
            && let Some(out) = self.out.upgrade()
        {
            let mut q = out.queue.lock().expect("outbox lock");
            if !q.closed
                && !self.retired.load(Ordering::Acquire)
                && q.expansion
                    .as_ref()
                    .is_none_or(|(_, _, last)| *last < serial)
            {
                q.expansion = Some((id, self.state.handle, serial));
                signal(&out.ready);
            }
        }
    }

    pub(crate) fn state(&self) -> Arc<GenerationState> {
        self.state.clone()
    }

    pub(crate) fn post(&self, event: PluginEvent) -> bool {
        if matches!(event, PluginEvent::Unload) {
            self.retire();
            return true;
        }
        match &event {
            PluginEvent::AlertEnded(id, revision, _) => {
                if let Some(out) = self.out.upgrade() {
                    out.ended(self.state.handle, Subject::Alert(id.clone()), *revision);
                }
            }
            PluginEvent::TransientEnded(id) => {
                if let Some(out) = self.out.upgrade() {
                    out.ended(self.state.handle, Subject::Transient(id.clone()), 0);
                }
            }
            _ => {}
        }
        self.state.is_active() && self.state.inbox.push(event)
    }

    /// Each expired interval gets its own Alert, even while the preceding banner is visible.
    pub fn report_watchdog(&self, episodes: Range<u64>) {
        let Some(out) = self.out.upgrade() else {
            return;
        };
        let plugin = &self.state.plugin;
        let handle = self.state.handle;
        let count = episodes.end - episodes.start;
        let last = banner_snapshot(
            &watchdog_id(handle, episodes.end - 1),
            diagnostic_views(plugin, &format!("插件 {plugin} 已有 2 秒未返回消息泵")),
        );
        let mut q = out.queue.lock().expect("outbox lock");
        if q.closed || self.retired.load(Ordering::Acquire) {
            return;
        }
        self.state
            .observations
            .watchdog_hits
            .fetch_add(count, Ordering::Release);
        self.state.history.record(
            Some(handle),
            crate::LogLevel::Warning,
            "插件已有 2 秒未返回消息泵",
        );
        self.state.diagnostics.changed();
        let empty = q.is_empty();
        if let Some(banners) = q.watchdog.iter_mut().find(|b| b.generation == handle) {
            debug_assert_eq!(banners.episodes.end, episodes.start);
            banners.episodes.end = episodes.end;
            banners.last = last;
        } else {
            q.watchdog.push_back(WatchdogBanners {
                generation: handle,
                episodes,
                last,
            });
            if empty {
                signal(&out.ready);
            }
        }
        drop(q);
        tracing::warn!(%plugin, handle, count, "plugin did not return to its message pump for two seconds");
    }

    pub fn send(&self, command: HostCommand) {
        let Some(out) = self.out.upgrade() else {
            return;
        };
        let key = Subject::of(&command);
        // 快照交给 Stage 前先登记版本；不持有收件箱锁等待发件箱空位。
        match &command {
            HostCommand::Alert(a) if !key.is_host() => {
                self.state.inbox.track_alert(&a.id, Some(a.revision));
            }
            HostCommand::Dismiss(id) => self.state.inbox.track_alert(id, None),
            HostCommand::Transient(a) => self.state.inbox.track_transient(Some(&a.id)),
            HostCommand::End(_) if matches!(key, Subject::Transient(_)) => {
                self.state.inbox.track_transient(None);
            }
            HostCommand::Upsert(a) => {
                let document = a.views.expanded.bottom.as_ref().and_then(|v| match v.kind {
                    ViewKind::TextEditor { generation, .. } => {
                        Some((v.common.key.clone()?, generation))
                    }
                    _ => None,
                });
                self.state.inbox.track_editor(&a.id, document);
            }
            HostCommand::End(id) => self.state.inbox.track_editor(id, None),
            _ => {}
        }
        // Unload callbacks may still fail and deserve the generation's one host Alert.
        // Once abandoned, even that diagnostic belongs only in the log.
        let writable = |q: &Outgoing| {
            !q.closed
                && if key.is_host() {
                    !self.state.abandoned.load(Ordering::Acquire)
                } else {
                    !self.retired.load(Ordering::Acquire)
                }
        };
        let full = |q: &Outgoing| q.pending.len() == CAPACITY && !q.pending.contains_key(&key);
        let mut q = out.queue.lock().expect("outbox lock");
        if full(&q) {
            q = self.state.waiting_for_space(|| {
                out.space
                    .wait_while(q, |q| writable(q) && full(q))
                    .expect("outbox lock")
            });
        }
        if !writable(&q) {
            return;
        }
        // 未送达的首帧可被更新合并；已关闭的 Transient 不得因异步结果重新出现。
        let command = match command {
            HostCommand::UpdateTransient(snapshot)
                if matches!(q.pending.get(&key), Some((_, HostCommand::Transient(_)))) =>
            {
                HostCommand::Transient(snapshot)
            }
            HostCommand::UpdateTransient(_)
                if !q
                    .published
                    .get(&self.state.handle)
                    .is_some_and(|ids| ids.contains_key(&key)) =>
            {
                return;
            }
            command => command,
        };
        let empty = q.is_empty();
        if matches!(key, Subject::Activity(_)) {
            let mut published = self.state.observations.published();
            // 单次发布只会增删一个 ID；仅渠道变化时不必重新同步注册。
            let before = published.commands.len();
            if published.update(&command) {
                if before != published.commands.len() {
                    q.queue_commands(
                        &self.state.plugin,
                        self.state.handle,
                        published.commands.clone(),
                    );
                }
                self.state.diagnostics.changed();
            }
        }
        let previous = q.pending.insert(key.clone(), (self.state.handle, command));
        if previous.is_none() {
            q.order.push_back(key);
        }
        if empty {
            signal(&out.ready);
        }
        drop(q);
        drop(previous);
    }

    pub fn abandon(&self) {
        let Some(out) = self.out.upgrade() else {
            return;
        };
        let mut q = out.queue.lock().expect("outbox lock");
        self.state.abandoned.store(true, Ordering::Release);
        self.state.history.abandoned.fetch_add(1, Ordering::Release);
        self.state.history.record(
            Some(self.state.handle),
            crate::LogLevel::Warning,
            "已放弃未退出的插件旧代线程",
        );
        self.state.diagnostics.changed();
        q.discard_generation(self.state.handle, false);
        out.consumed(&q);
    }

    pub fn retire(&self) {
        self.retire_as(Retirement::Unload);
    }

    pub fn retire_as(&self, reason: Retirement) {
        self.transition(reason, []);
    }

    pub(crate) fn transition<const N: usize>(&self, reason: Retirement, controls: [Input; N]) {
        let Some(out) = self.out.upgrade() else {
            self.state.stop();
            return;
        };
        let mut q = out.queue.lock().expect("outbox lock");
        if N != 0 {
            q = out
                .space
                .wait_while(q, |q| !q.closed && q.controls.len() + N > CAPACITY)
                .expect("outbox lock");
            if !q.closed {
                q.controls.extend(controls);
                signal(&out.ready);
            }
        }
        // Queue Configure/Reload (or Unload) and revoke the old output under one
        // lock. Only then can the old VM wake up and enter its unload callbacks.
        if self.retired.swap(true, Ordering::AcqRel) {
            drop(q);
            self.state.stop();
            return;
        }
        let generation = self.state.handle;
        if self.commands && !self.state.observations.published().commands.is_empty() {
            q.queue_commands(&self.state.plugin, generation, Arc::default());
        }
        if let Some(mut ids) = q.published.remove(&generation) {
            if reason == Retirement::Reload {
                // Grace applies to live Activities. Deliver an explicit finish even
                // when the Stage has not drained it before retirement.
                ids.retain(|id, _| {
                    matches!(id, Subject::Alert(_) | Subject::Transient(_))
                        || matches!(q.pending.get(id), Some((g, HostCommand::End(_))) if *g == generation)
                });
            }
            if !ids.is_empty() {
                q.retiring.push_back(ids.into_keys());
            }
        }
        q.discard_generation(generation, true);
        if !q.is_empty() {
            signal(&out.ready);
        }
        out.consumed(&q);
        drop(q);
        self.state.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_churn_cannot_starve_other_routes_or_publications() {
        let mut q = Outgoing::default();
        let id = ActivityId::new("other", "done");
        let key = Subject::Activity(id.clone());
        q.pending
            .insert(key.clone(), (3, HostCommand::End(id.clone())));
        q.order.push_back(key);
        q.queue_commands("a", 1, Arc::default());
        q.queue_commands("z", 2, Arc::default());
        // 每消费一条消息，首个插件都产生新目录；换代时只需投递最新的一份。
        assert!(matches!(q.next_input(), Some(Input::Commands(_, 1, _))));
        q.queue_commands("a", 1, Arc::default());
        assert!(matches!(q.next_input(), Some(Input::Commands(_, 2, _))));
        q.queue_commands("a", 4, Arc::default());
        assert!(
            matches!(q.next_input(), Some(Input::Command(HostCommand::End(current))) if current == id)
        );
        assert!(matches!(q.next_input(), Some(Input::Commands(_, 4, _))));
        assert!(q.is_empty());
    }

    #[test]
    fn editor_keeps_commits_across_actions_and_queue_pressure() {
        use island_core::layout::{Slot, ViewPath};
        let inbox = Inbox::new().unwrap();
        let id = ActivityId::new("test", "note");
        let key = Key::from("body");
        inbox.track_editor(&id, Some((key.clone(), 1)));
        let path = ViewPath {
            slot: Slot::Bottom,
            children: Arc::default(),
            generation: 1,
        };
        let emit = |kind, text: &str| {
            inbox.push(PluginEvent::TextEditor(TextEdit {
                id: id.clone(),
                node: NodeId::Stable(Identity::Key(key.clone())),
                path: path.clone(),
                text: text.into(),
                selection: Default::default(),
                kind,
            }))
        };
        let post = |text: &str| emit(EditorEvent::Commit, text);
        let save = || {
            inbox.push(PluginEvent::Click {
                owner: Owner::Activity(id.clone()),
                node: NodeId::Path(path.clone()),
                path: path.clone(),
                toggle: None,
            })
        };
        assert!(post("草稿") && post("甲") && save());
        assert!(post("乙"));
        assert!(matches!(inbox.pop(), Some(PluginEvent::TextEditor(e)) if &*e.text == "甲"));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Click { .. })));
        for i in 0..=CAPACITY {
            assert!(inbox.push(PluginEvent::Presentation(i.to_string().into(), None)));
        }
        assert!(matches!(inbox.pop(), Some(PluginEvent::TextEditor(e)) if &*e.text == "乙"));

        // 占满所有不可淘汰的输入槽后，新正文仍必须先于保存到达。
        while inbox.pop().is_some() {}
        for _ in 0..CAPACITY - 1 {
            assert!(post("旧") && save());
        }
        assert!(post("待送") && save() && post("最新") && save());
        assert!(emit(EditorEvent::SelectionChange, "下一次移焦"));
        let events: Vec<_> = std::iter::from_fn(|| inbox.pop()).collect();
        assert!(matches!(&events[events.len() - 2..],
            [PluginEvent::TextEditor(e), PluginEvent::Click { .. }] if &*e.text == "最新"));
        assert_eq!(events.len(), CAPACITY * 2);
        assert!(events.as_chunks::<2>().0.iter().all(|pair| matches!(
            pair,
            [PluginEvent::TextEditor(_), PluginEvent::Click { .. }]
        )));
        for kind in [
            EditorEvent::Blur,
            EditorEvent::Submit,
            EditorEvent::Cancel,
            EditorEvent::Change,
        ] {
            for _ in 0..CAPACITY {
                assert!(emit(kind, "旧") && save());
            }
            assert!(emit(kind, "最新") && save());
            let events: Vec<_> = std::iter::from_fn(|| inbox.pop()).collect();
            assert_eq!(events.len(), CAPACITY * 2);
            assert!(matches!(&events[events.len() - 2..],
                [PluginEvent::TextEditor(e), PluginEvent::Click { .. }] if e.kind == kind && &*e.text == "最新"));
        }
        // 显式确认填满历史后，Tab 只提交下一版。不能挤掉最后一次确认所依赖的正文。
        use EditorEvent::{Blur, Change, Commit, Submit};
        for kinds in [&[Commit, Submit][..], &[Change, Commit, Submit, Blur]] {
            let count = CAPACITY / kinds.len();
            for n in 1..=count {
                for &kind in kinds {
                    assert!(emit(kind, &n.to_string()));
                }
                assert!(save());
            }
            assert!(post("Tab"));
            let mut events = std::iter::from_fn(|| inbox.pop()).collect::<Vec<_>>();
            assert!(matches!(events.pop(), Some(PluginEvent::TextEditor(e)) if &*e.text == "Tab"));
            assert_eq!(events.len(), (count - 1) * (kinds.len() + 1));
            let mut last = 0;
            for group in events.chunks_exact(kinds.len() + 1) {
                let PluginEvent::TextEditor(first) = &group[0] else {
                    panic!()
                };
                let n = first.text.parse::<usize>().unwrap();
                assert!(n > last);
                last = n;
                for (event, kind) in group.iter().zip(kinds) {
                    assert!(
                        matches!(event, PluginEvent::TextEditor(e) if e.kind == *kind && e.text == first.text)
                    );
                }
                assert!(matches!(group.last(), Some(PluginEvent::Click { .. })));
            }
            assert_eq!(last, count);
        }
        assert!(emit(EditorEvent::Focus, "甲") && emit(EditorEvent::Change, "乙"));
        assert!(emit(EditorEvent::Change, "丙") && post("丙") && emit(EditorEvent::Blur, "丙"));
        for (kind, text) in [
            (EditorEvent::Focus, "甲"),
            (EditorEvent::Change, "丙"),
            (EditorEvent::Commit, "丙"),
            (EditorEvent::Blur, "丙"),
        ] {
            assert!(
                matches!(inbox.pop(), Some(PluginEvent::TextEditor(e)) if e.kind == kind && &*e.text == text)
            );
        }
        assert!(post("换文档"));
        inbox.track_editor(&id, Some((Key::from("other"), 2)));
        assert!(post("迟到的原文"));
        inbox.track_editor(&id, Some((key.clone(), 3)));
        assert!(post("同 Key 旧代迟到的原文"));
        assert!(inbox.pop().is_none());
        inbox.track_editor(&id, Some((key.clone(), 1)));
        assert!(post("撤回"));
        inbox.track_editor(&id, None);
        assert!(inbox.pop().is_none());
    }

    #[test]
    fn coalesced_wakes_survive_overflow_once() {
        let inbox = Inbox::new().unwrap();
        for _ in 0..10 {
            inbox.push(PluginEvent::Notifications);
            inbox.push(PluginEvent::HttpReady);
        }
        for i in 0..=CAPACITY {
            inbox.push(PluginEvent::Presentation(i.to_string().into(), None));
        }
        assert!(matches!(inbox.pop(), Some(PluginEvent::Notifications)));
        assert!(matches!(inbox.pop(), Some(PluginEvent::HttpReady)));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Presentation(..))));
    }

    #[test]
    fn full_preferences_queue_still_has_one_replaceable_slot() {
        let watchdog = crate::watchdog::Watchdog::start().unwrap();
        let state = GenerationState::register(
            "full",
            Default::default(),
            &watchdog,
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
        .unwrap();
        let session = crate::prefs::Selection::default()
            .open(Some(state.clone()))
            .unwrap()
            .unwrap();
        let inbox = &state.inbox;
        for _ in 0..CAPACITY - 5 {
            assert!(session.action(island_core::prefs::ActionId::Inline(1), None));
        }
        inbox.push(PluginEvent::Settings(Default::default()));
        inbox.push(PluginEvent::Notifications);
        inbox.push(PluginEvent::HttpReady);
        for id in ["first", "last"] {
            inbox.push(PluginEvent::Presentation(id.into(), None));
        }
        assert!(!session.action(island_core::prefs::ActionId::Inline(1), None));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Settings(_))));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Notifications)));
        assert!(matches!(inbox.pop(), Some(PluginEvent::HttpReady)));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Presentation(id, _)) if &*id == "last"));
        assert!(matches!(inbox.pop(), Some(PluginEvent::PrefsClose(_))));
        state.stop();
        watchdog.close();
    }

    #[test]
    fn transient_lifecycle_survives_overflow_but_not_replacement() {
        let inbox = Inbox::new().unwrap();
        let id = ActivityId::new("test", "first");
        let other = ActivityId::new("test", "next");
        inbox.track_transient(Some(&id));
        let expand = PluginEvent::TransientExpanded(id.clone());
        let end = PluginEvent::TransientEnded(id.clone());
        for _ in 0..2 {
            assert!(inbox.push(expand.clone()));
        }
        assert!(inbox.push(PluginEvent::Settings(Default::default())));
        assert!(inbox.push(end.clone()));
        assert!(inbox.push(end.clone()));
        for i in 0..=CAPACITY {
            assert!(inbox.push(PluginEvent::Presentation(i.to_string().into(), None)));
        }
        assert_eq!(inbox.batch_len(), CAPACITY);
        assert!(matches!(inbox.pop(), Some(PluginEvent::TransientEnded(current)) if current == id));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Settings(_))));
        assert_eq!(std::iter::from_fn(|| inbox.pop()).count(), CAPACITY - 1);
        inbox.track_transient(Some(&id));
        assert!(inbox.push(expand.clone()));
        assert!(inbox.push(end.clone()));
        inbox.track_transient(Some(&other));
        assert!(inbox.push(expand));
        assert!(inbox.push(end));
        assert!(inbox.pop().is_none());
    }

    #[test]
    fn merged_events_cannot_overtake_an_alert_outcome() {
        let inbox = Inbox::new().unwrap();
        let id = AlertId::new("test", "ended");
        inbox.track_alert(&id, Some(1));
        let post = || {
            assert!(inbox.push(PluginEvent::Settings(Default::default())));
            assert!(inbox.push(PluginEvent::Presentation("activity".into(), None)));
        };
        post();
        assert!(inbox.push(PluginEvent::AlertEnded(id, 1, AlertEndReason::User)));
        post();
        assert!(matches!(inbox.pop(), Some(PluginEvent::AlertEnded(..))));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Settings(_))));
        assert!(matches!(inbox.pop(), Some(PluginEvent::Presentation(..))));
        assert!(inbox.pop().is_none());
    }

    #[test]
    fn alert_slots_preserve_order_and_discard_superseded_or_duplicate_outcomes() {
        let inbox = Inbox::new().unwrap();
        let id = AlertId::new("test", "same");
        let end = |revision, reason| {
            assert!(inbox.push(PluginEvent::AlertEnded(id.clone(), revision, reason)));
        };
        assert!(inbox.push(PluginEvent::Settings(Default::default())));
        for revision in 1..=1000 {
            inbox.track_alert(&id, Some(revision));
            end(revision - 1, AlertEndReason::Timeout);
            end(revision, AlertEndReason::User);
            end(revision, AlertEndReason::Suppressed);
        }
        for i in 0..=CAPACITY {
            assert!(inbox.push(PluginEvent::Presentation(i.to_string().into(), None)));
        }
        // 在途版本只占一个终态槽，既不挤出普通事件，也不越过更早的 Settings。
        assert_eq!(inbox.batch_len(), CAPACITY);
        assert!(matches!(inbox.pop(), Some(PluginEvent::Settings(_))));
        assert!(matches!(
            inbox.pop(),
            Some(PluginEvent::AlertEnded(_, 1000, AlertEndReason::User))
        ));
        assert_eq!(std::iter::from_fn(|| inbox.pop()).count(), CAPACITY - 1);

        inbox.track_alert(&id, Some(1001));
        end(1001, AlertEndReason::User);
        inbox.track_alert(&id, None);
        end(1001, AlertEndReason::Timeout);
        assert!(inbox.pop().is_none());

        inbox.track_alert(&id, Some(1002));
        end(1002, AlertEndReason::Timeout);
        inbox.unload();
        assert!(matches!(inbox.pop(), Some(PluginEvent::Unload)));
        assert!(inbox.pop().is_none());
    }
}
