//! UI-thread entry point. Commands, pointer input and deadlines use one monotonic
//! clock. After handling input, call advance; present only when it returns true.
mod avoidance;
mod button;
mod composition;
mod menu;
mod navigation;
mod pager;
mod parking;
mod pointer;
mod presentations;
pub mod preview;
mod scroll;
mod segments;
mod selector;
mod slider;
mod transient;
mod visibility;

use button::ButtonPress;
pub use button::ButtonRepeat;
use menu::Menu;
pub use menu::MenuAction;
use navigation::Navigation;
pub use navigation::NavigationKey;
pub use pager::PageChange;
use presentations::Presentations;
use selector::Selector;
pub use visibility::{Foreground, HidePolicy, WindowMode};

use crate::{
    COLLAPSE_DELAY, HOVER_DELAY, LEAVE_MARGIN, SpringPreset as Preset,
    activity::*,
    arbiter::{Arbiter, Notice, Owner, PluginPolicy, Visibility, WheelSeat},
    content::{Content, ContentPlan, DrawCommand},
    geometry::{
        BLEED, BRIDGE_GAP, DROP_MARGIN, DockEdge, DockPosition, MIN_COMPACT, Point, Taskbar,
        Viewport, contour_gap, smoothstep,
    },
    layout::{self, CompactKind, Layout, NodeId, Paint, TextMeasurer, ViewPath},
    motion::BoxMotion,
    placement::{clamp_outside, clamp_parked},
    prefs::window::Target as PreferencesTarget,
    scene::{
        self, Anchor, BlobId, Body, BridgeMotion, Cluster, Frame, GroupId, Presence, Segment,
        SegmentKind, SegmentMotion,
    },
    view::{ButtonHold, Color, EditorEvent, Rect, Size, TextSelection},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

const WHEEL_INTERVAL: Duration = Duration::from_millis(140);
const IDLE_SIZE: Size = Size::new(96., 24.);
const DOCK_BAR_SIZE: Size = Size::new(64., 8.);
const DOCK_HIDE_DELAY: Duration = Duration::from_secs(3);
const DOCK_REVEAL_DELAY: Duration = Duration::from_millis(200);
const DWELL_DELAY: Duration = Duration::from_millis(300);
const SWITCH_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Left,
    AltLeft,
    Right,
}

/// 只选择 Dock 的目标显示器，脱离 Blob 按各自的 Placement 停放。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MonitorPolicy {
    Primary,
    #[default]
    Cursor,
    Foreground,
    /// 宿主按显示器接口路径或设备名计算的固定摘要。
    Monitor(u32),
}

/// 缺省跟随所在显示器；手动百分比以 96 DPI 为基准，不与系统缩放相乘。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IslandScale(Option<u8>);

impl IslandScale {
    // 首项表示跟随系统，配置和进程间协议均不接受显式的 0%。
    pub fn options() -> [Self; 9] {
        [0, 75, 100, 125, 150, 175, 200, 225, 250].map(|p| Self((p != 0).then_some(p)))
    }

    pub fn fixed(percent: u8) -> Option<Self> {
        let scale = Self(Some(percent));
        Self::options().contains(&scale).then_some(scale)
    }

    pub fn percent(self) -> Option<u8> {
        self.0
    }
}

/// 多单元胶囊开始精简的工作区主轴长度占比。缺省只在超出可用长度时精简。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MinimalThreshold(Option<u8>);

impl MinimalThreshold {
    pub fn options() -> [Self; 20] {
        std::array::from_fn(|i| Self((i != 0).then_some(i as u8 * 5)))
    }

    pub fn fixed(percent: u8) -> Option<Self> {
        let threshold = Self(Some(percent));
        Self::options().contains(&threshold).then_some(threshold)
    }

    pub fn percent(self) -> Option<u8> {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReducedMotionPolicy {
    #[default]
    System,
    Reduced,
    Full,
}

impl ReducedMotionPolicy {
    pub fn effective(self, system_reduced: bool) -> bool {
        match self {
            Self::System => system_reduced,
            Self::Reduced => true,
            Self::Full => false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Input {
    Command(HostCommand),
    Configure(Arc<str>, PluginPolicy),
    Reload(Arc<str>),
    Unload(Arc<str>),
    /// A previously persisted Placement, including before the first Upsert.
    Restore(DetachedGroup),
    /// Return an entire Detached Blob, including saved members that are currently absent.
    ReturnToDock(GroupId),
    /// 偏好窗口按成员指定一个或多个完整 Placement，避免依赖本次运行的 GroupId。
    ReturnMembers(Vec<ActivityId>),
    /// 只清理宿主已核实插件卸载的成员，混合组保留其余成员与原停放位置。
    PruneMembers(Vec<ActivityId>),
    /// Consumed by the window host, which sends the resulting Viewport to the Stage.
    MonitorPolicy(MonitorPolicy),
    DockPosition(DockPosition),
    Scale(IslandScale),
    MinimalThreshold(MinimalThreshold),
    /// Registration is owned by the window host.
    Hotkeys(crate::hotkey::Bindings),
    /// 初始化后发布本代操作和正在发布的 Activity；空表撤销全部路由。
    Commands(Arc<str>, u64, Arc<crate::hotkey::CommandTargets>),
    /// 操作回调申请展开；窗口线程核对触发序号及代次。
    ExpandCommand(ActivityId, u64, u64),
    /// 自动入口切换展开状态，插件操作只展开；两者都不启动键盘导航。
    OpenActivity(ActivityId, bool),
    Viewport(Viewport),
    /// 当前 Dock 屏幕的关闭按钮完整快照，与 Viewport.work 同坐标系的 DIP；空列表清除。
    CloseButtons(Vec<Rect>),
    /// The current Windows animation setting, retained under either override.
    ReducedMotion(bool),
    ReducedMotionPolicy(ReducedMotionPolicy),
    /// 手动暂停优先于前台窗口策略。
    Hidden(bool),
    Foreground(Foreground),
    /// 平台在转发配置时补入按新名单重新判定的前台状态。
    HidePolicy(HidePolicy, Option<Foreground>),
    AutoHideDock(bool),
    AvoidCloseButtons(bool),
    ExpandOnHover(bool),
    BeginNavigation,
    EndNavigation,
    /// 撤销胶囊拖动、菜单或导航，不代替用户关闭展开体。
    CancelInteraction,
    Key(NavigationKey),
    /// Release of a menu or button activation key (Enter or Space).
    KeyUp(NavigationKey),
    Move(Point),
    /// The pointer left the input window (WM_MOUSELEAVE).
    Leave,
    Down(Point, Gesture),
    Up(Point),
    CaptureLost,
    OutsideDown,
    Wheel {
        point: Point,
        delta: i32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum StageEvent {
    Command {
        plugin: Arc<str>,
        generation: u64,
        id: Arc<str>,
        serial: u64,
    },
    TogglePause,
    HostAlertShown(Arc<str>),
    AlertEnded(AlertId, u64, AlertEndReason),
    TransientExpanded(ActivityId),
    TransientEnded(ActivityId),
    UndeclaredChannel(ChannelId),
    Click {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        /// 普通按钮无参数，开关请求切换到指定状态。
        toggle: Option<bool>,
    },
    ButtonHold {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        hold: ButtonHold,
        repeat: Option<ButtonRepeat>,
    },
    SliderCommit {
        owner: Owner,
        node: NodeId,
        path: ViewPath,
        value: f32,
    },
    CanvasHover(CanvasHover),
    TextEditor(TextEdit),
    PageChanged(PageChange),
    Placements(Vec<DetachedGroup>),
    Menu(MenuAction),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasHover {
    pub owner: Owner,
    pub node: NodeId,
    pub path: ViewPath,
    /// 归一化画布坐标 `0..=1`，移出或失活时为 `None`。
    pub point: Option<(f32, f32)>,
}

#[derive(Clone, Debug)]
struct HoveredCanvas {
    blob: BlobId,
    owner: Owner,
    node: NodeId,
    path: ViewPath,
    point: (f32, f32),
}

impl HoveredCanvas {
    fn same_target(&self, other: &Self) -> bool {
        self.blob == other.blob
            && self.owner == other.owner
            && self.node == other.node
            && self.path.same_scope(&other.path)
    }

    fn belongs_to(&self, plugin: &str) -> bool {
        matches!(&self.owner, Owner::Activity(id) | Owner::Alert(id) if id.plugin.as_ref() == plugin)
    }

    fn event(&self, point: Option<(f32, f32)>) -> StageEvent {
        StageEvent::CanvasHover(CanvasHover {
            owner: self.owner.clone(),
            node: self.node.clone(),
            path: self.path.clone(),
            point,
        })
    }

    fn into_leave(self) -> StageEvent {
        StageEvent::CanvasHover(CanvasHover {
            owner: self.owner,
            node: self.node,
            path: self.path,
            point: None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub id: ActivityId,
    pub node: NodeId,
    pub path: ViewPath,
    pub text: Arc<str>,
    pub selection: TextSelection,
    pub kind: EditorEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Form {
    Compact(CompactKind, u32),
    Vertical(u32),
    Icon,
    Minimal,
    Overflow(usize),
    Selector,
    Expanded(ExpandedSize),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LayoutKey {
    owner: Owner,
    form: Form,
    omit: Option<ExpandedSize>,
    expanded_limits: [u32; 2],
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Flight {
    #[default]
    Queued,
    Restoring,
    Parked,
    Release,
    Drag,
}
#[derive(Default)]
struct Park {
    members: Vec<ActivityId>,
    slot: Option<(DockPosition, Rect)>,
    flight: Flight,
    order: u64,
    center: Point,
    size: Size,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub blob: BlobId,
    pub owner: Option<Owner>,
    /// 编辑框和开关复用按钮的命中路径；开关额外记录请求值。
    pub button: Option<(NodeId, ViewPath)>,
    pub toggle: Option<bool>,
    pub slider: Option<(NodeId, ViewPath)>,
    /// 不可用控件和换入中的提醒控件挡住下层单击，仍允许宿主的拖动和右键手势。
    pub blocked: bool,
}
impl Hit {
    fn control(&self) -> Option<&(NodeId, ViewPath)> {
        self.button.as_ref().or(self.slider.as_ref())
    }

    fn alert_action(&self, arbiter: &Arbiter) -> Option<&AlertId> {
        let Owner::Alert(id) = self.owner.as_ref()? else {
            return None;
        };
        (self.control().is_none() && arbiter.alert(id)?.0.clickable).then_some(id)
    }

    fn same_target(&self, other: &Self) -> bool {
        self.blob == other.blob
            && self.owner == other.owner
            && self.blocked == other.blocked
            && self.slider.is_some() == other.slider.is_some()
            && self.toggle.is_some() == other.toggle.is_some()
            && match (self.control(), other.control()) {
                (Some((a, pa)), Some((b, pb))) => a == b && pa.same_scope(pb),
                (None, None) => true,
                _ => false,
            }
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        // 外部状态改变时保留键盘焦点，但旧按压不能反向切换新状态。
        self.toggle == other.toggle && self.same_target(other)
    }
}
#[derive(Clone, Copy)]
struct PeekOrigin {
    width: f32,
    center_x: f32,
}

struct Press {
    hit: Hit,
    clickable: bool,
    origin: Point,
    gesture: Gesture,
}
struct SliderCapture {
    hit: Hit,
    dragging: bool,
}
struct Drag {
    id: GroupId,
    members: Vec<ActivityId>,
    on_demand: bool,
    grab: Point,
    minimal: bool,
    sampled: bool,
    edge: Option<DockEdge>,
    taskbar: Option<Placement>,
}

struct DockDrag {
    grab: Point,
    original: DockPosition,
    viewport: Viewport,
    edge: Option<DockEdge>,
}

#[derive(PartialEq)]
struct SegmentPlan {
    owner: Owner,
    layout: Arc<Layout>,
    form: Form,
    rect: Rect,
    accent: Color,
}

#[derive(PartialEq)]
struct Target {
    id: BlobId,
    taskbar_slot: Option<Rect>,
    segments: Vec<SegmentPlan>,
    rect: Rect,
    radius: f32,
    /// Screen-space destination inside the anchor, also used for generation.
    origin: Option<Rect>,
    absorbed: bool,
    anchor: bool,
    z: (u8, u64),
    stroke: Option<Color>,
}

pub struct Stage<M> {
    measurer: M,
    viewport: Viewport,
    dock_position: DockPosition,
    taskbars: Vec<Taskbar>,
    top_bars: Vec<Rect>,
    avoid_close_buttons: bool,
    avoidance: avoidance::Avoidance,
    minimal_threshold: MinimalThreshold,
    /// 主屏在首位。只有 Dock 使用 viewport；各工作区共享互不重叠的桌面 DIP 坐标。
    monitors: Vec<(u32, Viewport)>,
    arbiter: Arbiter,
    motion_policy: ReducedMotionPolicy,
    system_reduced: bool,
    reduced: bool,
    auto_hide_dock: bool,
    dock_bar: bool,
    dock_hide_at: Option<Duration>,
    dock_exit_point: Option<Point>,
    /// 偏好窗口指定静态预览；桌面单元仍按可用长度决定呈现。
    preview: Option<Presentation>,
    /// 临时窗口以首发指针为锚点，保持独立的工作区和 DPI。
    pin: Option<(ActivityId, Point)>,
    cache: HashMap<LayoutKey, Arc<Layout>>,
    more: Arc<Layout>,
    // 文件顺序就是停放顺序，与插件上线顺序及临时的绘制层级无关。
    placements: Vec<(GroupId, DetachedGroup)>,
    parks: BTreeMap<GroupId, Park>,
    order: u64,
    bodies: Vec<Body>,
    content: Content,
    frame: Frame,
    events: Vec<StageEvent>,
    presentations: Presentations,
    canvas_hover: Option<HoveredCanvas>,
    emitted_canvas_hover: Option<HoveredCanvas>,
    canvas_synced: bool,
    cursor: Option<Point>,
    /// 阅读保护采样可能先于同坐标的窗口消息到达，单独记住最后一次直接输入。
    last_pointer_input: Option<Point>,
    hover: Option<Hit>,
    hover_at: Option<Duration>,
    expand_on_hover: bool,
    /// 同一命中目标的停稳起点和截止时间，独立于浅底反馈。
    dwell: Option<(Point, Duration)>,
    pressed: Option<Press>,
    button_press: Option<ButtonPress>,
    slider: Option<SliderCapture>,
    scroll_drag: Option<(f32, f32)>,
    bookmark: Option<scroll::Bookmark>,
    pending_scroll: Option<scroll::Pending>,
    drag: Option<Drag>,
    dock_drag: Option<DockDrag>,
    menu: Option<Menu>,
    selector: Option<Selector>,
    navigation: Option<Navigation>,
    editor: Option<(Hit, Option<Point>)>,
    pending_editor: Option<Hit>,
    awaiting_pointer: Option<Owner>,
    collapse_at: Option<Duration>,
    manual_hidden: bool,
    hide_policy: HidePolicy,
    foreground: Foreground,
    foreground_edge: Option<(Foreground, Duration)>,
    wheel_delta: i64,
    wheel_at: Duration,
    stationary_wheel: bool,
    dirty: bool,
    last_targets: Vec<Target>,
    focus: HashMap<Anchor, ActivityId>,
    /// 单元收缩或按钮触发展开体换档时，保留锚点和静止指针的原点击位置。
    stationary_click: Option<(BlobId, Point)>,
    departing: Option<Anchor>,
    density_hover: Option<(BlobId, Owner)>,
    peek_origin: Option<PeekOrigin>,
    input_through: Duration,
    now: Duration,
}

impl<M: TextMeasurer> Stage<M> {
    pub fn new(viewport: Viewport, reduced_motion: bool, measurer: M) -> Self {
        let mut s = Self {
            more: Arc::new(layout::more(&measurer)),
            measurer,
            viewport,
            dock_position: DockPosition::default(),
            taskbars: Vec::new(),
            top_bars: Vec::new(),
            avoid_close_buttons: false,
            avoidance: avoidance::Avoidance::default(),
            minimal_threshold: MinimalThreshold::default(),
            monitors: Vec::new(),
            arbiter: Arbiter::default(),
            motion_policy: ReducedMotionPolicy::System,
            system_reduced: reduced_motion,
            reduced: reduced_motion,
            auto_hide_dock: false,
            dock_bar: false,
            dock_hide_at: None,
            dock_exit_point: None,
            preview: None,
            pin: None,
            cache: HashMap::new(),
            placements: Vec::new(),
            parks: BTreeMap::new(),
            order: 0,
            bodies: Vec::new(),
            content: Content::default(),
            frame: Frame::default(),
            // 首次命中与跨画布切换复用预留容量，动画帧不为悬停事件分配内存。
            events: Vec::with_capacity(2),
            presentations: Presentations::default(),
            canvas_hover: None,
            emitted_canvas_hover: None,
            canvas_synced: false,
            cursor: None,
            last_pointer_input: None,
            hover: None,
            hover_at: None,
            expand_on_hover: false,
            dwell: None,
            pressed: None,
            button_press: None,
            slider: None,
            scroll_drag: None,
            bookmark: None,
            pending_scroll: None,
            drag: None,
            dock_drag: None,
            menu: None,
            selector: None,
            navigation: None,
            editor: None,
            pending_editor: None,
            awaiting_pointer: None,
            collapse_at: None,
            manual_hidden: false,
            hide_policy: HidePolicy::default(),
            foreground: Foreground::Normal,
            foreground_edge: None,
            wheel_delta: 0,
            wheel_at: Duration::ZERO,
            stationary_wheel: false,
            dirty: true,
            last_targets: Vec::new(),
            focus: HashMap::new(),
            stationary_click: None,
            departing: None,
            density_hover: None,
            peek_origin: None,
            input_through: Duration::MAX,
            now: Duration::ZERO,
        };
        s.sync(None);
        s
    }
    pub fn arbiter(&self) -> &Arbiter {
        &self.arbiter
    }
    pub fn frame(&self) -> &Frame {
        &self.frame
    }
    /// 宿主在归还键盘焦点前确认交接意图；实际开窗请求仍由 drain_events 分发。
    pub fn preferences_pending(&self) -> bool {
        self.events
            .iter()
            .any(|e| matches!(e, StageEvent::Menu(MenuAction::Preferences(_))))
    }
    pub fn drain_events(&mut self) -> impl Iterator<Item = StageEvent> + '_ {
        self.events.drain(..)
    }

    /// 窗口线程收到的快捷命令和同批按钮点击按输入顺序分发。
    pub fn queue_command(&mut self, event: StageEvent) {
        self.events.push(event);
    }
    /// The Activity's Presentation in the current layout target, before motion settles.
    pub fn presentation(&self, id: &ActivityId) -> Option<Presentation> {
        self.presentations.get(id)
    }
    /// Net changes since the previous drain. Losing visibility yields `None`.
    /// Unloading a plugin discards its pending changes. Dropping the iterator drains the batch.
    pub fn drain_presentations(
        &mut self,
    ) -> impl Iterator<Item = (ActivityId, Option<Presentation>)> + '_ {
        self.presentations.drain()
    }
    fn dragging_blob(&self) -> bool {
        self.drag.is_some() || self.dock_drag.is_some()
    }
    pub fn capturing(&self) -> bool {
        self.dragging_blob() || self.slider.is_some() || self.turning_page()
    }
    /// 鼠标操作不激活输入窗，只向前台借用 Esc 取消当前交互。
    pub fn needs_escape(&self) -> bool {
        self.is_transient() && !self.arbiter.decision().dock.is_empty()
            || self.more_open() && !self.navigating() && !self.menu_open()
            || self.capturing()
            || self.holding_pointer()
    }
    /// Win32 按下即捕获；抢占可能在达到起拖阈值前就取消手势。
    pub fn pointer_captured(&self) -> bool {
        self.pressed.is_some()
            || self.capturing()
            || self.menu.as_ref().is_some_and(Menu::pointer_pressed)
    }
    /// 退场中的背景仍需独立裁剪，直至最后一层淡出。
    pub fn has_background(&self, id: &BlobId) -> bool {
        self.content.has_background(id)
    }
    pub fn draw_commands<'a>(&'a self, mut draw: impl FnMut(DrawCommand<'a>)) {
        for b in &self.frame.blobs {
            if let Some(body) = self.body(&b.id) {
                self.content.draw(body, self.reduced, &mut draw);
            }
        }
    }
    /// Draw just this frame's cluster, from its lowest to highest Z slot.
    pub fn draw_cluster<'a>(&'a self, cluster: &Cluster, mut draw: impl FnMut(DrawCommand<'a>)) {
        for &i in cluster.blobs() {
            if let Some(body) = self.frame.blobs.get(i).and_then(|b| self.body(&b.id)) {
                self.content.draw(body, self.reduced, &mut draw);
            }
        }
    }
    fn body(&self, id: &BlobId) -> Option<&Body> {
        self.bodies.iter().find(|b| &b.id == id)
    }
    fn body_mut(&mut self, id: &BlobId) -> Option<&mut Body> {
        self.bodies.iter_mut().find(|b| &b.id == id)
    }

    pub fn handle(&mut self, input: Input, at: Duration) {
        // 新操作优先于尚未兑现的悬停和自动聚焦，包含菜单、翻页等提前消费的输入。
        if matches!(
            input,
            Input::Down(..) | Input::Key(_) | Input::BeginNavigation | Input::Wheel { .. }
        ) {
            self.dwell = None;
            self.pending_editor = None;
        }
        // 滑出长按按钮可能在处理本次移动时就释放捕获，须先判断是否按住。
        let free_move = match input {
            Input::Move(p) => {
                self.last_pointer_input.replace(p) != Some(p) && !self.pointer_captured()
            }
            Input::Down(p, _) | Input::Up(p) | Input::Wheel { point: p, .. } => {
                self.last_pointer_input = Some(p);
                false
            }
            _ => false,
        };
        let is_move = matches!(input, Input::Move(_));
        self.canvas_synced = false;
        self.handle_input(input, at, free_move);
        // 菜单、捕获和键盘导航可能提前消费输入，退出时也要重新计时。
        self.schedule_dock();
        let synced = std::mem::take(&mut self.canvas_synced);
        if !is_move || !synced {
            self.sync_canvas_hover();
        }
    }

    fn handle_input(&mut self, input: Input, at: Duration, free_move: bool) {
        // 配置重采样取代旧观测，即使旧防抖恰好到期，也不能先按过期名单隐藏。
        if matches!(input, Input::HidePolicy(_, Some(_))) {
            self.foreground_edge = None;
        }
        // 同一批次中先应用松手、抢占和换代，再由宿主的 expire 处理仍有效的长按。
        self.expire_scene(at);
        let now = self.now;
        if self.transient_input(&input) {
            return;
        }
        if self.button_input(&input, at) || self.slider_input(&input) || self.page_input(&input) {
            self.collect_notices();
            return;
        }
        if self.menu_open() && self.menu_input(&input)
            || self.more_open() && self.more_input(&input)
        {
            self.collect_notices();
            return;
        }
        let pointer_changed = matches!(
            input,
            Input::Move(_)
                | Input::Down(..)
                | Input::Leave
                | Input::OutsideDown
                | Input::CaptureLost
                | Input::Up(_)
                | Input::Hidden(_)
        );
        match input {
            Input::Command(command @ HostCommand::UpdateTransient(_)) => {
                self.arbiter.command(command, now);
            }
            Input::Command(command) => {
                let owner = match &command {
                    HostCommand::Upsert(a)
                    | HostCommand::Transient(a)
                    | HostCommand::UpdateTransient(a) => Owner::Activity(a.id.clone()),
                    HostCommand::End(id) => Owner::Activity(id.clone()),
                    HostCommand::Alert(a) => Owner::Alert(a.id.clone()),
                    HostCommand::Dismiss(id) => Owner::Alert(id.clone()),
                };
                self.cache.retain(|k, _| k.owner != owner);
                // 按下和松手之间替换的整条提醒可能已指向另一个会话。
                if matches!(owner, Owner::Alert(_)) {
                    self.pressed.take_if(|p| {
                        p.hit.owner.as_ref() == Some(&owner) && p.hit.control().is_none()
                    });
                }
                // 拒绝提交时插件可以原值回传；即使布局完全相同也要恢复权威值。
                self.content.restore_sliders(&owner);
                if self.concealed() {
                    self.content.forget_owner(&owner);
                }
                if matches!(command, HostCommand::End(_) | HostCommand::Dismiss(_)) {
                    self.forget_canvas_owner(&owner);
                }
                if let HostCommand::Upsert(snapshot) = command {
                    self.arbiter.upsert(snapshot);
                } else {
                    self.arbiter.command(command, now);
                }
                self.sync_parking();
            }
            Input::Configure(plugin, p) => {
                self.wheel_delta = 0;
                self.arbiter.apply_policy(plugin, p);
                self.sync_parking();
            }
            Input::Unload(plugin) => {
                self.forget_canvas_plugin(&plugin, true);
                self.presentations.forget(&plugin);
                self.arbiter.unload(&plugin, now);
                self.sync_parking();
            }
            Input::Reload(plugin) => {
                self.forget_canvas_plugin(&plugin, false);
                self.arbiter.reload(&plugin, now);
                self.sync(None);
            }
            Input::Restore(group) => {
                self.restore_group(group);
                self.sync_parking();
            }
            Input::ReturnToDock(id) => self.return_to_dock(id),
            Input::ReturnMembers(members) => self.return_members(members),
            Input::PruneMembers(members) => self.prune_members(members),
            Input::DockPosition(position) if position != self.dock_position => {
                let pending = self.dirty;
                let taskbar = self.dock_position.switches_taskbar(position);
                self.dock_drag = None;
                self.density_hover = None;
                self.peek_origin = None;
                self.avoidance.reset_position();
                self.dock_position = position;
                self.sync_parking();
                // 只保留待呈现的改动和需要避让的簇。
                let visible = self
                    .frame
                    .blobs
                    .iter()
                    .any(|b| b.id.moves_with(Anchor::Dock));
                if taskbar || self.reduced || self.concealed() || !visible {
                    self.snap_to_viewport(Some(Anchor::Dock));
                    self.dirty = pending || visible || self.frame.clusters.iter().any(|c| c.dirty);
                }
            }
            Input::MinimalThreshold(threshold) => {
                if threshold != self.minimal_threshold {
                    self.minimal_threshold = threshold;
                    self.sync_parking();
                }
            }
            Input::DockPosition(_)
            | Input::MonitorPolicy(_)
            | Input::Scale(_)
            | Input::Hotkeys(_)
            | Input::Commands(..)
            | Input::ExpandCommand(..) => {}
            Input::AvoidCloseButtons(enabled) => self.avoid_close_buttons = enabled,
            Input::CloseButtons(buttons) => self.avoidance.observe(buttons),
            Input::Viewport(viewport) => {
                if self.viewport.monitor != viewport.monitor {
                    self.avoidance = Default::default();
                }
                let slot = self.taskbar_slot();
                let top_bar = self.has_top_bar(self.viewport);
                if self.viewport.monitor.y != viewport.monitor.y {
                    // The top bleed can change even when every target stays in place.
                    for body in &mut self.bodies {
                        body.dirty = true;
                    }
                    self.dirty = true;
                }
                self.viewport = viewport;
                if let Some(mut menu) = self.menu.take() {
                    menu.place(self.monitor_at(menu.origin).1.work, self.cursor);
                    self.menu = Some(menu);
                    self.dirty = true;
                }
                self.cache.clear();
                // 捕获中指针可能一直静止；按新工作区重新判断吸附并丢弃过期空隙。
                if let Some(d) = &self.dock_drag
                    && let Some(p) = self.cursor
                    && d.viewport != self.monitor_at(p).1
                {
                    self.move_dock(p);
                    return;
                }
                self.sync_parking();
                // 工作区变化可能先于 UIA 通知到达，此时旧空隙已失效。
                if self.taskbar_slot() != slot || self.has_top_bar(self.viewport) != top_bar {
                    self.snap_to_viewport(Some(Anchor::Dock));
                }
            }
            Input::ReducedMotion(reduced) => {
                self.system_reduced = reduced;
                self.set_reduced_motion(self.motion_policy.effective(reduced), now);
            }
            Input::ReducedMotionPolicy(policy) => {
                self.motion_policy = policy;
                self.set_reduced_motion(policy.effective(self.system_reduced), now);
            }
            Input::Hidden(hidden) => {
                if self.manual_hidden != hidden {
                    self.manual_hidden = hidden;
                    self.update_visibility();
                }
            }
            Input::Foreground(next) => self.observe_foreground(next),
            Input::HidePolicy(policy, refreshed) => {
                let previous = self.foreground_effect(self.foreground);
                self.hide_policy = policy;
                // 配置和匹配结果一起切换，避免按旧名单短暂隐藏、清空正在显示的提醒。
                if let Some(next) = refreshed {
                    self.foreground = next;
                }
                if self.foreground_effect(self.foreground) != previous {
                    self.update_visibility();
                }
            }
            Input::AutoHideDock(enabled) => {
                self.auto_hide_dock = enabled;
                self.dock_exit_point = None;
                if self.dock_bar || self.menu_open() {
                    self.sync(None);
                }
            }
            Input::ExpandOnHover(enabled) => {
                self.expand_on_hover = enabled;
                self.dwell = None;
                self.sync(None);
            }
            Input::BeginNavigation => self.begin_navigation(),
            Input::OpenActivity(id, toggle) => self.open_activity(id, toggle),
            Input::EndNavigation => {
                if self.navigating() || self.menu_open() {
                    self.exit_interaction();
                    self.close_user_expansion();
                }
            }
            Input::CancelInteraction | Input::Key(NavigationKey::Escape)
                if self.dragging_blob() =>
            {
                if let Some(d) = self.drag.take() {
                    // 松手前 Placement 仍是原分组，取消后原胶囊立即可以接收合体。
                    self.parks.get_mut(&d.id).expect("拖动中的胶囊").flight = Flight::Parked;
                    if d.on_demand {
                        self.arbiter.reveal_returned(&d.members);
                    }
                    self.sync_parking();
                    // 撕出的临时胶囊已归还单元；跨屏撤销要同时对齐接回墨迹的原胶囊。
                    let dragged = Anchor::Detached(d.id);
                    if let Some(source) = d.members.iter().find_map(|id| self.anchor_for(id))
                        && source != dragged
                    {
                        self.snap_layout(Some(source));
                    }
                    self.snap_to_viewport(Some(dragged));
                } else {
                    self.release(false);
                }
            }
            Input::CancelInteraction => self.exit_interaction(),
            Input::Key(key) => self.navigation_key(key, at),
            Input::KeyUp(_) => {}
            Input::Move(p) => {
                self.pointer_move(p, false);
                if free_move && self.dwell.is_none() {
                    self.schedule_dwell(p);
                }
            }
            Input::Leave => self.leave(),
            Input::Down(p, gesture) => {
                // 编辑框内的按下由系统控件消费。到达这里的是它以外的新操作。
                if self.editing() {
                    self.exit_interaction();
                }
                self.wheel_delta = 0;
                self.pointer_move(p, true);
                if self.hover.is_none() {
                    self.close_user_expansion();
                } else if let Some(hit) = self.hover.as_ref().filter(|h| self.allows_input(h.blob))
                {
                    if gesture == Gesture::Left && hit.slider.is_some() {
                        self.slider = Some(SliderCapture {
                            hit: hit.clone(),
                            dragging: false,
                        });
                        self.hold_reading();
                        self.scrub_slider(p);
                        self.feedback();
                        return;
                    }
                    let hit = hit.clone();
                    if gesture == Gesture::Left {
                        self.begin_button_press(&hit, None, at);
                    }
                    self.pressed = Some(Press {
                        clickable: gesture == Gesture::Right
                            || !hit.blocked && self.alert_ready(&hit),
                        hit,
                        origin: p,
                        gesture,
                    });
                    self.feedback();
                }
            }
            Input::Up(p) => {
                self.pointer_move(p, true);
                if self.holding_pointer() {
                    self.release_button(at);
                } else {
                    self.release(true);
                }
            }
            Input::CaptureLost => self.release(false),
            Input::OutsideDown => {
                self.avoidance.reveal_hold = false;
                self.exit_interaction();
                self.leave();
                self.close_user_expansion();
            }
            Input::Wheel { point, delta } => {
                self.pointer_move(point, true);
                let free = !self.capturing() && self.pressed.is_none();
                // 精密滚轮按真实增量阅读，不能用切岛的节流和半格余量。
                if free && self.scroll_at(point).is_some() {
                    self.scroll_by(-(delta as f32) / 120. * 3., false);
                } else if free
                    && now >= self.wheel_at
                    && self.arbiter.allows_anchor_click()
                    && let Some(blob) = self.hover.as_ref().map(|h| h.blob)
                    && !(self.dock_bar && blob.dock())
                    && (matches!(blob, BlobId::Anchor(_)) || self.has_pages())
                {
                    // 展开体只吞掉落在自身的滚轮。先节流再累积，避免被忽略的半格抵消下一格。
                    self.wheel_delta += i64::from(delta);
                    if self.wheel_delta.abs() >= 120 {
                        let reverse = self.wheel_delta < 0;
                        self.wheel_delta %= 120;
                        match blob {
                            BlobId::Anchor(Anchor::More(_)) => self.scroll_more(reverse),
                            BlobId::Anchor(anchor) => self.rotate(anchor, reverse),
                            BlobId::Expanded(_) => {
                                self.wheel_at = now.saturating_add(WHEEL_INTERVAL);
                                self.turn_page(reverse);
                            }
                        }
                    }
                }
            }
        }
        if pointer_changed {
            self.update_density(false);
        }
        self.collect_notices();
    }

    fn collect_notices(&mut self) {
        let mut forget = |owner: &Owner| {
            self.canvas_hover.take_if(|h| &h.owner == owner);
            self.emitted_canvas_hover.take_if(|h| &h.owner == owner);
        };
        for notice in self.arbiter.drain_notices() {
            match notice {
                Notice::AlertEnded(id, revision, reason) => {
                    forget(&Owner::Alert(id.clone()));
                    self.events
                        .push(StageEvent::AlertEnded(id, revision, reason));
                }
                Notice::TransientEnded(id) => {
                    forget(&Owner::Activity(id.clone()));
                    self.events.push(StageEvent::TransientEnded(id));
                }
                Notice::UndeclaredChannel(c) => {
                    self.events.push(StageEvent::UndeclaredChannel(c));
                }
            }
        }
    }
    fn set_reduced_motion(&mut self, reduced: bool, now: Duration) {
        if self.reduced == reduced {
            return;
        }
        // Capture the last drawn migration before removing its parent transforms.
        self.content.reduce(reduced, &self.bodies);
        self.reduced = reduced;
        if reduced && let Some(menu) = &mut self.menu {
            menu.reduce(self.cursor);
        }
        for body in &mut self.bodies {
            if reduced {
                body.remove_motion_effects();
            }
            body.invalidate_content();
        }
        self.dirty |= !self.frame.blobs.is_empty();
        self.sync_content(None, Some(now), None);
    }

    fn close_user_expansion(&mut self) {
        // 岛外按下、输入窗命中落空或导航失焦只取消交互，不算用户处理了 Alert。
        if !matches!(self.arbiter.decision().expanded, Some(Owner::Alert(_))) {
            self.close();
        } else if self.pressed.take().is_some() {
            self.feedback();
        }
    }

    fn close(&mut self) {
        self.button_press = None;
        self.pressed = None;
        self.stationary_click = None;
        self.collapse_at = None;
        self.arbiter.close(self.now);
        self.sync(None);
    }
    fn animation_start(&self) -> Option<Duration> {
        if self.concealed() {
            return None;
        }
        self.content
            .deadline(self.arbiter.hidden())
            .into_iter()
            .chain(
                self.bodies
                    .iter()
                    .filter(|b| !self.arbiter.hidden() || b.id.fullscreen_visible())
                    .filter_map(|b| b.wait_shape),
            )
            .min()
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        [
            self.pending_scroll.as_ref().map(|_| self.now),
            self.arbiter.next_deadline(),
            self.button_press.as_ref().and_then(|p| p.next),
            self.animation_start().filter(|at| *at > self.now),
            // An empty Expanded surface has no hover paint. Remember its entry time for
            // the next Button without waking the UI solely to clear the debounce.
            self.hover_at.filter(|_| {
                self.hover.as_ref().is_some_and(|h| {
                    h.control().is_some() || !matches!(h.blob, BlobId::Expanded(_))
                })
            }),
            self.dwell.map(|(_, at)| at),
            self.collapse_at,
            self.dock_hide_at,
            self.avoidance.return_at,
            // 禁用的策略仍记住观测时刻，重新启用时无需等下一次窗口事件。
            self.foreground_edge
                .filter(|(next, _)| {
                    self.foreground_effect(*next) != self.foreground_effect(self.foreground)
                })
                .map(|(_, at)| at),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// One-shot leave deadline for the user's expanded Activity.
    pub fn collapse_deadline(&self) -> Option<Duration> {
        self.collapse_at
    }

    /// Reconcile window ownership and the current pointer before expiring a leave
    /// deadline. The pointer may have returned while the host was asleep.
    pub fn sample_pointer(&mut self, point: Option<Point>, now: Duration) {
        if self
            .menu
            .as_ref()
            .is_some_and(|menu| menu.keyboard_selection)
        {
            // The input region can move under a stationary pointer during entry.
            // Only a subsequent physical move transfers row selection to the pointer.
            self.cursor = point;
            return;
        }
        if self.cursor != point {
            if self.collapse_at.is_some() && point.is_some_and(|p| self.keeps_user_expansion(p)) {
                self.collapse_at = None;
            }
            // 重采样和全局钩子没有按键状态，只校正命中、取消旧计时，不能代替自由移动。
            let is_move = point.is_some();
            self.canvas_synced = false;
            self.handle_input(point.map_or(Input::Leave, Input::Move), now, false);
            self.schedule_dock();
            let synced = std::mem::take(&mut self.canvas_synced);
            if !is_move || !synced {
                self.sync_canvas_hover();
            }
        }
    }

    /// 中键、侧键和水平滚轮等不映射为岛内手势的操作也会打断停稳。
    pub fn cancel_dwell(&mut self) {
        self.dwell = None;
    }

    /// 消息泵已处理到此时刻，绘制时钟不能抢在移出、按下或松手前触发动作。
    pub fn set_input_through(&mut self, at: Duration) {
        self.input_through = at;
    }

    pub fn expire(&mut self, now: Duration) {
        self.canvas_synced = false;
        self.expire_input(now);
        // 远跳只在消息泵有工作时补一段，不能让帧采样触发排版。
        if let Some(pending) = self.pending_scroll.take() {
            self.position_scroll(pending.target, false);
        }
        if !std::mem::take(&mut self.canvas_synced) {
            self.sync_canvas_hover();
        }
    }

    fn expire_input(&mut self, now: Duration) {
        self.expire_scene(now);
        self.expire_button(None);
        // 先处理同批次的移动、按下和设置变更，再复核停稳目标。
        let through = self.now.min(self.input_through);
        if self.dwell.take_if(|(_, at)| *at <= through).is_some() {
            self.finish_dwell();
        }
        if self.avoidance.return_at.is_some_and(|at| at <= through) {
            self.review_avoidance(true);
        }
        if self.dock_hide_at.take_if(|at| *at <= through).is_some() {
            self.dock_bar = true;
            self.sync(None);
        }
    }

    fn expire_scene(&mut self, now: Duration) {
        self.now = self.now.max(now);
        let now = self.now;
        if self.arbiter.next_deadline().is_some_and(|at| at <= now) {
            self.arbiter.expire(now);
            self.sync_parking();
        }
        if let Some((next, at)) = self.foreground_edge
            && at <= now
        {
            self.foreground_edge = None;
            self.foreground = next;
            self.update_visibility();
        }
        if self.collapse_at.is_some_and(|at| at <= now) {
            self.collapse_at = None;
            if !self.cursor.is_some_and(|p| self.keeps_user_expansion(p)) {
                self.close();
            }
        }
        if self.hover_at.is_some_and(|at| at <= now) {
            self.hover_at = None;
            self.track_pointer();
            self.feedback();
            self.update_density(false);
        }
    }

    /// The Island is Hidden with no fullscreen exception to display.
    pub fn concealed(&self) -> bool {
        self.arbiter.hidden() && self.arbiter.decision().expanded.is_none()
    }

    /// 合成器不可见时撤销绘制唤醒，业务期限仍由消息泵处理。
    pub fn suspend_sampling(&mut self) {
        self.canvas_synced = false;
        self.dirty |= self.content.suspend_sampling(self.now);
        self.flush_canvas_hover();
    }

    /// 指针在画布上的未派发悬停变化按帧节拍合并，静止后归零。
    pub fn has_pending_hover(&self) -> bool {
        match (&self.emitted_canvas_hover, &self.canvas_hover) {
            (None, None) => false,
            (Some(a), Some(b)) => !a.same_target(b) || a.point != b.point,
            _ => true,
        }
    }

    /// Finish a Hidden transition when the compositor cannot present its remaining
    /// frames. The next reveal starts from Hidden, including a permitted Alert.
    pub fn settle_occluded_hidden(&mut self) {
        if self.concealed() {
            for body in &mut self.bodies {
                body.hidden.snap(0.);
            }
            self.discard_expansion();
            self.rebuild_frame(0.);
            self.dirty = false;
        }
    }

    fn rebuild_frame(&mut self, dt: f32) {
        // A split or a disappearing Blob changes the old surface too. Carry its
        // pending paint to the surviving members before rebuilding the cluster list.
        for cluster in &self.frame.clusters {
            if cluster.blobs().len() > 1
                && cluster
                    .blobs()
                    .iter()
                    .any(|&i| self.body(&self.frame.blobs[i].id).is_none_or(|b| b.dirty))
            {
                for &i in cluster.blobs() {
                    if let Some(b) = self
                        .bodies
                        .iter_mut()
                        .find(|b| b.id == self.frame.blobs[i].id)
                    {
                        b.dirty = true;
                    }
                }
            }
        }
        let fullscreen_alert = self.arbiter.hidden() && self.arbiter.decision().expanded.is_some();
        self.frame
            .rebuild(&self.bodies, self.reduced, fullscreen_alert);
        let concealed = self.concealed();
        let can_cycle = !concealed && self.preview.is_none();
        let dock_viewport = self.anchor_viewport(Anchor::Dock);
        let dock_top = self.dock_top(dock_viewport);
        let dragging = self.dragging_blob();
        self.content.begin_frame(self.now, self.reduced);
        for c in &mut self.frame.clusters {
            let mut settled = true;
            let mut morph = false;
            let mut bounds = c.bounds;
            let mut raster_stable = true;
            let mut dirty = false;
            // 同簇共用液桥遮罩，只检查合成在整簇上方的不透明 Blob。
            let top = *c.blobs().last().expect("簇内至少有一个 Blob");
            for &i in c.blobs() {
                let blob = &mut self.frame.blobs[i];
                let id = blob.id;
                let b = self
                    .bodies
                    .iter_mut()
                    .find(|b| b.id == id)
                    .expect("frame Blob has a Body");
                bounds = bounds.union(b.geom.target_rect().outset(BLEED));
                morph |= matches!(id, BlobId::Expanded(_)) || id.more();
                if id.dock() {
                    // 随收窄和贴边进度压平两个角。由实际边距决定方向，换边途中自然恢复圆角。
                    let r = b.geom.rect();
                    let work = dock_viewport.work;
                    let bar = smoothstep(
                        IDLE_SIZE.height,
                        DOCK_BAR_SIZE.height,
                        r.width.min(r.height),
                    );
                    let flat = |gap| smoothstep(crate::TOP_MARGIN, 0., gap);
                    blob.raster_x =
                        self.dock_position
                            .raster_x(dock_viewport, blob.contour, b.taskbar_slot);
                    blob.contour.flat_edge = bar
                        * if r.width < r.height {
                            flat(work.right() - r.right()) - flat(r.x - work.x)
                        } else {
                            flat(work.bottom() - r.bottom()) - flat(r.y - dock_top)
                        };
                }
                // 只看决定光栅原点的轴，正文滚动或按钮悬停不能让整个簇切回亚像素。
                raster_stable &= b.geom.x.is_settled()
                    && (blob.raster_x == blob.contour.center.x
                        || b.geom.width.is_settled() && b.scale_x.is_settled())
                    && b.geom.y.is_settled()
                    && b.geom.height.is_settled()
                    && b.scale.is_settled()
                    && b.hidden.is_settled()
                    && b.nudge.is_settled();
                settled &= if concealed {
                    b.hidden.is_settled()
                } else {
                    b.settled() && self.content.blob_settled(&id, self.now)
                };
                // 仅刷新有可见循环的簇。外形弹簧仍能落位，保持静止吸附与交换链复用。
                if can_cycle
                    && self.content.cycle_visible(
                        b,
                        &self.frame.blobs[top + 1..],
                        self.monitors
                            .iter()
                            .find(|(_, v)| {
                                let p = self.frame.blobs[i].contour.center;
                                v.monitor.contains(p.x, p.y)
                            })
                            .map_or(self.viewport.monitor, |(_, v)| v.monitor),
                        dt,
                    )
                {
                    b.invalidate_content();
                    // 快照同步也会预采样本帧。即便最后一个绑定刚好结束，仍须提交这次失效。
                    self.dirty = true;
                }
                self.frame.blobs[i].content_revision = b.content_revision;
                dirty |= b.dirty;
            }
            c.settled = settled;
            c.morph_bounds = (morph && !dragging).then_some(bounds);
            c.raster_stable = raster_stable;
            c.dirty = dirty || !settled;
        }
    }

    /// Settled motion can coexist with a one-shot deadline (e.g. a paused layout before entry).
    pub fn is_settled(&self) -> bool {
        if self.concealed() {
            return self.bodies.iter().all(|b| b.hidden.is_settled());
        }
        self.menu.as_ref().is_none_or(Menu::settled)
            && self.navigation.as_ref().is_none_or(Navigation::settled)
            && self.animation_start().is_none_or(|at| at > self.now)
            && self.content.settled(self.arbiter.hidden())
            && self
                .bodies
                .iter()
                .filter(|b| !self.arbiter.hidden() || b.id.fullscreen_visible())
                .all(Body::settled)
    }

    /// Returns true exactly when the host has a frame to present. No allocation or
    /// text measurement is needed to sample a frame of an established animation.
    pub fn advance(&mut self, dt: f32, now: Duration) -> bool {
        self.canvas_synced = false;
        self.expire_input(now);
        if !self.dirty && self.is_settled() {
            self.flush_canvas_hover();
            return false;
        }
        if let Some(menu) = &mut self.menu {
            menu.advance(dt, self.reduced, self.cursor);
        }
        if let Some(nav) = &mut self.navigation {
            nav.advance(dt, self.reduced);
        }
        if let Some(anchor) = self.departing {
            let waiting = self
                .body(&BlobId::Anchor(anchor))
                .zip(self.body(&BlobId::Expanded(anchor)))
                .is_some_and(|(source, dest)| {
                    self.content.crosses_anchor(source, dest, self.reduced)
                });
            if !waiting {
                self.departing = None;
            }
        }
        let departure = self.departing.and_then(|a| {
            self.body(&BlobId::Expanded(a))
                .map(|b| (a, b.axes(self.reduced)[0]))
        });
        for b in &mut self.bodies {
            let content_moving = !self.content.blob_settled(&b.id, self.now);
            if content_moving {
                b.content_revision = b.content_revision.wrapping_add(1);
            }
            b.dirty |= !b.settled() || content_moving;
            let fading_ink = if self.reduced && content_moving {
                self.content.fading_ink(b)
            } else {
                None
            };
            let waiting = self.departing.is_some_and(|a| b.id == BlobId::Anchor(a));
            b.geom.hold_horizontal(waiting);
            for slot in &mut b.segments {
                slot.geom.hold_horizontal(waiting);
            }
            b.advance(dt, self.reduced, self.now, fading_ink);
            // 降动效的宽高弹簧可能先触及限速，按实时尺寸贴边，避免旧胶囊从展开体后露出。
            if self.reduced
                && let Some((_, origin)) = self.pin
                && matches!(b.id, BlobId::Expanded(_))
                && !b.geom.settled()
            {
                let size = Size::new(b.geom.width.value, b.geom.height.value);
                let center = transient::place(self.viewport, origin, size).midpoint();
                b.geom.x.value = center.x;
                b.geom.y.value = center.y;
            }
        }
        self.content
            .advance(dt, self.now, self.reduced, &self.bodies, departure);
        scene::bridges(&mut self.bodies, self.reduced, dt);
        self.finish_flights();
        self.bodies.retain(|b| {
            b.presence != Presence::Retiring
                || !b.settled()
                || b.opacity.value != 0.
                || self.reduced && !self.content.blob_settled(&b.id, self.now)
        });
        if self.concealed() && self.bodies.iter().all(|b| b.hidden.is_settled()) {
            self.discard_expansion();
        }
        // 先兑现自动聚焦，再把正文的内容版本写入本帧。
        if let Some(hit) = self.pending_editor.take() {
            if self.editor_target(&hit).is_some() {
                self.begin_editing(hit, None);
            } else {
                self.pending_editor = Some(hit);
            }
        }
        self.rebuild_frame(dt);
        self.record_host_alert();
        for b in &mut self.bodies {
            b.dirty = false;
        }
        self.dirty = false;
        // 重排中的轨道仍会经过静止指针；用本帧几何续接预览，松手时不会跳位。
        self.canvas_synced = false;
        if self.slider.is_some()
            && let Some(p) = self.cursor
        {
            self.scrub_slider(p);
        } else if self.track_pointer() {
            self.schedule_dock();
        }
        self.flush_canvas_hover();
        true
    }

    fn record_host_alert(&mut self) {
        if self.preview.is_some()
            || !matches!(
                &self.arbiter.decision().expanded,
                Some(Owner::Alert(id)) if id.plugin.as_ref() == HOST_ALERT_CHANNEL
            )
        {
            return;
        }
        const CARD: BlobId = BlobId::Expanded(Anchor::Dock);
        let Some(slot) = self
            .last_targets
            .iter()
            .find(|t| t.id == CARD)
            .and_then(|t| t.segments.first())
        else {
            return;
        };
        let Some(body) = self.bodies.iter().find(|b| b.id == CARD) else {
            return;
        };
        if let Some(id) = self.arbiter.record_host_alert(|| {
            let mut visible = false;
            self.content.draw(body, self.reduced, |c| {
                visible |= *c.owner == slot.owner
                    && (c.interactive || c.blocks_input)
                    && body.contour(self.reduced).sdf(c.rect.midpoint()) <= 0.;
            });
            visible
        }) {
            self.events.push(StageEvent::HostAlertShown(id));
        }
    }
}
