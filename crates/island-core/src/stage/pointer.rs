use super::*;

enum DwellAction<'a> {
    Reveal,
    Preview,
    Expand(&'a Hit),
}

// 两端像素中心各自舍入到 f32 DIP，差值最多偏一个坐标末位。
fn rounding_error(a: f32, b: f32) -> f32 {
    let magnitude = a.abs().max(b.abs());
    magnitude.next_up() - magnitude
}

impl Press {
    fn reached_drag_threshold(&self, p: Point) -> bool {
        let delta = |a: f32, b: f32| (a - b).abs() + rounding_error(a, b);
        delta(self.origin.x, p.x).hypot(delta(self.origin.y, p.y)) >= 4.
    }
}

impl<M: TextMeasurer> Stage<M> {
    // peek 占首单元，banner、prominent 和更多占展开位；脱离 Blob 的展开不占用 Dock。
    pub(super) fn dock_required(&self) -> bool {
        let decision = self.arbiter.decision();
        self.arbiter.hidden()
            || self.is_transient()
            || matches!(decision.dock.first(), Some(Owner::Alert(_)))
            || decision.expanded.as_ref().is_some_and(|owner| {
                !matches!(owner, Owner::Activity(_)) || decision.dock.contains(owner)
            })
            || self.dragging_blob()
    }

    pub(super) fn dock_can_switch(&self) -> bool {
        !self.menu_open() && !self.navigating() && !self.pointer_captured() && !self.dock_required()
    }

    pub(super) fn over_dock(&self) -> bool {
        self.hover
            .as_ref()
            .is_some_and(|h| h.blob.moves_with(Anchor::Dock))
    }

    pub(super) fn schedule_dock(&mut self) {
        let can_hide = !self.dock_bar && self.can_hide_dock();
        let over_dock = self.over_dock();
        // 恢复边距后，停在屏幕边缘的指针会落在轮廓外。保留该点跨过系统离开消息，
        // 防止黑条再次扫到同一像素时循环唤出；移动到黑条内其他位置即可恢复。
        if can_hide && self.cursor.is_some() {
            self.dock_exit_point = self.cursor.filter(|_| !over_dock);
        }
        self.review_avoidance(false);
        if !can_hide || over_dock || !self.dock_can_switch() {
            self.dock_hide_at = None;
            return;
        }
        // 只在移出 Dock 时设一次收起期限，岛外移动和插件刷新不延后。
        self.dock_hide_at
            .get_or_insert(self.now.saturating_add(DOCK_HIDE_DELAY));
    }

    pub(super) fn allows_input(&self, blob: BlobId) -> bool {
        matches!(blob, BlobId::Expanded(_))
            || self.arbiter.allows_anchor_click() && !(self.dock_bar && blob.dock())
    }

    /// 用同一帧的轮廓与可见控件命中，后绘制的控件优先。
    pub fn hit_test(&self, p: Point) -> Option<Hit> {
        self.hit_test_at(p, false).0
    }

    fn hit_test_at(&self, p: Point, with_canvas: bool) -> (Option<Hit>, Option<HoveredCanvas>) {
        let Some(b) = self.frame.hit(p) else {
            return (None, None);
        };
        // prominent 的锚点仍属于 Island，不能把它当成外部点击，也不能命中普通单元或按钮。
        if !self.allows_input(b.id)
            || b.id.more() && (!self.more_ready(b.id) || b.contour.sdf(p) > 0.)
        {
            return (
                Some(Hit {
                    blob: b.id,
                    owner: None,
                    button: None,
                    toggle: None,
                    slider: None,
                    blocked: false,
                }),
                None,
            );
        }
        let mut button = None;
        let mut toggle = None;
        let mut slider = None;
        let mut blocked = false;
        let mut canvas = None;
        let mut owner = b.owner.clone();
        let body = self.body(&b.id);
        let multi_segment =
            matches!(b.id, BlobId::Anchor(_)) && body.is_some_and(|body| body.segments.len() > 1);
        if multi_segment {
            let slot = self
                .segments(&b.id)
                .filter(|s| {
                    // The closed Segment retains its seam as the collapse hit target.
                    let r = if s.rect.width.min(s.rect.height) < 4. {
                        Rect::around(
                            s.rect.midpoint(),
                            Size::new(s.rect.width.max(4.), s.rect.height.max(4.)),
                        )
                    } else {
                        s.rect
                    };
                    r.contains(p.x, p.y)
                })
                .min_by_key(|s| {
                    (
                        !matches!(s.owner, Owner::Overflow(Anchor::Dock)),
                        s.rect.width.min(s.rect.height) >= 4.,
                    )
                });
            owner = slot.map(|s| s.owner.clone());
        }
        let slot_owner = owner.clone();
        // 重排时正文的按钮可能经过三点入口，入口内始终由宿主接管。
        if !matches!(owner, Some(Owner::Overflow(_)))
            && !(b.id.dock() && self.is_transient())
            && let Some(body) = body
        {
            self.content.visit(body, self.reduced, true, |cmd| {
                if (cmd.blocks_input || cmd.interactive && cmd.paint.interactive())
                    && cmd.paint.control_contains(cmd.rect, cmd.radius, p)
                {
                    owner = Some(cmd.owner.clone());
                    blocked = cmd.blocks_input;
                    toggle = cmd.paint.toggle_request().filter(|_| !blocked);
                    let action = (!blocked).then(|| (cmd.node.clone(), cmd.path.clone()));
                    (button, slider) = if matches!(cmd.paint, Paint::Slider(_)) {
                        (None, action)
                    } else {
                        (action, None)
                    };
                    canvas = None;
                }
                if with_canvas
                    && cmd.interactive
                    && (!multi_segment || slot_owner.as_ref() == Some(cmd.owner))
                    && let Paint::Canvas(c) = cmd.paint
                    && c.hover
                    && c.scale_to(cmd.rect).is_some()
                    && cmd.page_clip.is_none_or(|clip| clip.contains(p.x, p.y))
                    && cmd.rect.contains(p.x, p.y)
                    && match cmd.owner {
                        Owner::Activity(id) => self.arbiter.activity_live(id),
                        Owner::Alert(_) => true,
                        Owner::Overflow(_) => false,
                    }
                {
                    let x = ((p.x - cmd.rect.x) / cmd.rect.width).clamp(0., 1.) + 0.;
                    let y = ((p.y - cmd.rect.y) / cmd.rect.height).clamp(0., 1.) + 0.;
                    canvas = Some(HoveredCanvas {
                        blob: b.id,
                        owner: cmd.owner.clone(),
                        node: cmd.node.clone(),
                        path: cmd.path.clone(),
                        point: (x, y),
                    });
                }
            });
        }
        (
            Some(Hit {
                blob: b.id,
                owner,
                button,
                toggle,
                slider,
                blocked,
            }),
            canvas,
        )
    }

    fn can_hover_canvas(&self) -> bool {
        !self.concealed() && self.preview.is_none() && !self.menu_open() && !self.capturing()
    }

    fn canvas_hit(&self, p: Point) -> Option<HoveredCanvas> {
        self.can_hover_canvas()
            .then(|| self.hit_test_at(p, true).1)
            .flatten()
    }

    pub(super) fn sync_canvas_hover(&mut self) {
        self.canvas_hover = self.cursor.and_then(|p| self.canvas_hit(p));
    }

    pub(super) fn forget_canvas_owner(&mut self, owner: &Owner) {
        self.canvas_hover.take_if(|h| &h.owner == owner);
        self.emitted_canvas_hover.take_if(|h| &h.owner == owner);
    }

    pub(super) fn forget_canvas_plugin(&mut self, plugin: &str, unload: bool) {
        self.canvas_hover.take_if(|h| h.belongs_to(plugin));
        self.emitted_canvas_hover.take_if(|h| h.belongs_to(plugin));
        if unload {
            self.events.retain(|event| {
                !matches!(event, StageEvent::CanvasHover(h)
                    if matches!(&h.owner, Owner::Activity(id) | Owner::Alert(id)
                        if id.plugin.as_ref() == plugin))
            });
        }
    }

    pub(super) fn flush_canvas_hover(&mut self) {
        if !std::mem::take(&mut self.canvas_synced) {
            self.sync_canvas_hover();
        }
        if !self.has_pending_hover() {
            return;
        }
        match (self.emitted_canvas_hover.take(), self.canvas_hover.clone()) {
            (None, None) => {}
            (Some(old), None) => self.events.push(old.into_leave()),
            (None, Some(next)) => {
                self.events.push(next.event(Some(next.point)));
                self.emitted_canvas_hover = Some(next);
            }
            (Some(old), Some(next)) => {
                if old.same_target(&next) {
                    if old.point != next.point {
                        self.events.push(next.event(Some(next.point)));
                    }
                } else {
                    self.events.push(old.into_leave());
                    self.events.push(next.event(Some(next.point)));
                }
                self.emitted_canvas_hover = Some(next);
            }
        }
    }

    pub(super) fn feedback(&mut self) {
        // 离开、越过起拖阈值或被抢占即撤销计时，回到原位也不能续按。
        if self.holding_pointer() && self.pressed.as_ref().is_none_or(|p| !p.clickable) {
            self.button_press = None;
            self.pressed = None;
        }
        let hovered = self.hover.as_ref().filter(|h| {
            self.hover_at.is_none()
                && !(self.dock_bar && h.blob.dock())
                && !self.dragging_blob()
                && self.stationary_click.is_none_or(|(id, _)| id != h.blob)
        });
        let pressed = self
            .pressed
            .as_ref()
            .filter(|p| p.clickable && p.gesture != Gesture::Right)
            .map(|p| &p.hit)
            .filter(|h| h.slider.is_none() && self.hover.as_ref() == Some(*h))
            .or_else(|| {
                self.button_press
                    .as_ref()
                    .filter(|p| p.key.is_some())
                    .map(|p| &p.hit)
            })
            .or_else(|| self.slider.as_ref().filter(|s| s.dragging).map(|s| &s.hit));
        fn button(hit: &Hit) -> Option<(&BlobId, &Owner, &NodeId)> {
            Some((&hit.blob, hit.owner.as_ref()?, &hit.control()?.0))
        }
        self.content.feedback(
            hovered.and_then(button),
            pressed.and_then(button),
            self.reduced,
        );
        let anchor_click = self.arbiter.allows_anchor_click();
        for b in self
            .bodies
            .iter_mut()
            .filter(|b| b.presence != Presence::Retiring)
        {
            let hover = anchor_click && hovered.is_some_and(|h| h.blob == b.id);
            let down =
                anchor_click && pressed.is_some_and(|h| h.blob == b.id && h.control().is_none());
            let drag = self
                .drag
                .as_ref()
                .filter(|d| b.id == BlobId::Anchor(Anchor::Detached(d.id)));
            let dragging = drag.is_some() || self.dock_drag.is_some() && b.id.dock();
            b.micro = if down { Preset::PRESS } else { Preset::MICRO };
            let multi = b.segments.len() > 1;
            // 满槽时放大会越过可点击边界，任务栏悬停只保留描边与单元反馈。
            b.scale.target = if self.reduced
                || !down
                    && (b.taskbar_slot.is_some()
                        || b.id.dock() && self.dock_position.taskbar()
                        || drag.is_some_and(|d| d.taskbar.is_some()))
            {
                1.
            } else if dragging {
                1.04
            } else if b.in_expansion || multi {
                1.
            } else if down {
                0.96
            } else if hover {
                if b.owner.is_none() { 1.04 } else { 1.025 }
            } else {
                1.
            };
            let capsule =
                !multi && matches!(b.id, BlobId::Anchor(_)) && (!b.in_expansion || self.reduced);
            b.outline.target = f32::from(capsule && (hover || down && self.reduced));
            if self.reduced {
                b.surface_alpha.target = match (capsule && down, capsule && hover) {
                    (true, _) => f32::from(Color::SURFACE_PRESSED.a) / 255.,
                    (_, true) => f32::from(Color::SURFACE_HOVER.a) / 255.,
                    _ => 0.,
                };
            } else {
                b.surface_alpha.snap(0.);
            }
            for segment in &mut b.segments {
                let hit = |h: &Hit| {
                    // Detached Blob 的三点仅提示滚轮轮换，不响应单击。
                    anchor_click
                        && !matches!(segment.owner, Owner::Overflow(Anchor::Detached(_)))
                        && h.blob == b.id
                        && h.owner.as_ref() == Some(&segment.owner)
                };
                let down = multi && pressed.is_some_and(hit);
                segment.feedback.target = if down {
                    2.
                } else if multi && hovered.is_some_and(hit) {
                    1.
                } else {
                    0.
                };
                segment.scale.target = if down && !self.reduced { 0.96 } else { 1. };
            }
        }
    }

    /// A user-opened Activity stays open in the leave margin or at its original click.
    pub fn keeps_user_expansion(&self, p: Point) -> bool {
        self.menu_open()
            || self.navigating()
            || self.slider.is_some()
            || self.turning_page()
            || self.within_expanded(p)
            || self.at_stationary_click(p)
    }

    fn within_expanded(&self, p: Point) -> bool {
        let inside = |body: &Body| {
            body.contour(self.reduced)
                .rect()
                .outset(LEAVE_MARGIN)
                .contains(p.x, p.y)
        };
        if self.more_open() {
            return self.bodies.iter().any(|b| {
                b.presence == Presence::Live && (b.id.more() || b.id.dock()) && inside(b)
            });
        }
        self.bodies
            .iter()
            .find(|b| matches!(b.id, BlobId::Expanded(_)) && b.presence == Presence::Live)
            .is_some_and(|b| {
                inside(b)
                    || matches!(&b.id, BlobId::Expanded(a)
                    if self.body(&BlobId::Anchor(*a)).is_some_and(inside))
            })
    }

    fn dwell_action(&self) -> Option<DwellAction<'_>> {
        let hit = self.hover.as_ref()?;
        if self.dock_bar && hit.blob.dock() {
            return (self.dock_can_switch() && self.cursor != self.dock_exit_point)
                .then_some(DwellAction::Reveal);
        }
        // 只响应活动正文，不代点控件，也不抢占提醒、更多或临时岛。
        let expanded = &self.arbiter.decision().expanded;
        if self.pointer_captured()
            || self.navigating()
            || self.menu_open()
            || self.transient().is_some()
            || !matches!(expanded, None | Some(Owner::Activity(_)))
            || !matches!(hit.blob, BlobId::Anchor(Anchor::Dock | Anchor::Detached(_)))
            || !matches!(hit.owner, Some(Owner::Activity(_)))
            || hit.owner == *expanded
            || hit.blocked
            || hit.control().is_some()
            || self.stationary_click.is_some_and(|(id, _)| id == hit.blob)
        {
            return None;
        }
        if self.expand_on_hover {
            return Some(DwellAction::Expand(hit));
        }
        // 侧边读数出现后锚点仍是 Minimal，继续移动无需再预约一次唤醒。
        if self.peek_origin.is_some()
            && self
                .density_hover
                .as_ref()
                .is_some_and(|(blob, owner)| *blob == hit.blob && Some(owner) == hit.owner.as_ref())
        {
            return None;
        }
        // 默认点按模式只为精简单元安排预览，普通单元高亮后即可休眠。
        self.segments(&hit.blob)
            .any(|s| s.kind == SegmentKind::Minimal && Some(s.owner) == hit.owner.as_ref())
            .then_some(DwellAction::Preview)
    }

    pub(super) fn schedule_dwell(&mut self, p: Point) {
        let delay = match self.dwell_action() {
            Some(DwellAction::Reveal) => {
                self.dock_exit_point = None;
                DOCK_REVEAL_DELAY
            }
            Some(DwellAction::Expand(_)) if self.arbiter.decision().expanded.is_some() => {
                SWITCH_DELAY
            }
            Some(_) => DWELL_DELAY,
            None => return,
        };
        self.dwell = Some((p, self.now.saturating_add(delay)));
    }

    pub(super) fn finish_dwell(&mut self) {
        // 换边等操作可在两帧之间直接改变几何，不能兑现旧位置的命中。
        if self.track_pointer() {
            self.schedule_dock();
            return;
        }
        match self.dwell_action() {
            Some(DwellAction::Reveal) => {
                self.dock_bar = false;
                self.avoidance.reveal_hold = true;
                self.sync(None);
            }
            Some(DwellAction::Preview) => self.update_density(true),
            Some(DwellAction::Expand(hit)) => self.activate_hit(hit.clone(), self.cursor, false),
            None => {}
        }
    }

    /// 用当前帧复核指针，返回命中目标是否改变。
    pub(super) fn track_pointer(&mut self) -> bool {
        if self.menu_open() || self.slider.is_some() || self.turning_page() {
            self.canvas_hover = None;
            self.canvas_synced = true;
            return false;
        }
        let Some(p) = self.cursor else {
            self.canvas_hover = None;
            self.canvas_synced = true;
            return false;
        };
        let (hit, canvas) = self.hit_test_at(p, self.can_hover_canvas());
        self.canvas_hover = canvas;
        self.canvas_synced = true;
        if let Some(press) = &mut self.pressed
            && Some(&press.hit) != hit.as_ref()
            && press.gesture != Gesture::Right
        {
            press.clickable = false;
        }
        let user_expanded = matches!(
            self.arbiter.decision().expanded,
            Some(Owner::Activity(_) | Owner::Overflow(_))
        );
        let reading = if user_expanded {
            self.awaiting_pointer.is_some() || self.keeps_user_expansion(p)
        } else {
            self.within_expanded(p)
        };
        let dock_expansion = self.bodies.iter().any(|b| {
            matches!(b.id, BlobId::Expanded(Anchor::Dock)) && b.presence == Presence::Live
        });
        self.arbiter.dock_hover(
            self.navigating()
                || self.more_open()
                || hit.as_ref().is_some_and(|h| h.blob.dock())
                || dock_expansion && reading,
            self.now,
        );
        self.arbiter.banner_hover(
            self.navigating()
                || hit.as_ref().is_some_and(|h| {
                    matches!(h.blob, BlobId::Expanded(_))
                        && h.owner == self.arbiter.decision().expanded
                }),
            self.now,
        );
        if user_expanded && !self.is_transient() {
            if reading {
                self.collapse_at = None;
            } else {
                self.collapse_at
                    .get_or_insert(self.now.saturating_add(COLLAPSE_DELAY));
            }
        }
        let changed = hit != self.hover;
        if changed {
            // 动画或重排也会改变命中，只撤销旧目标，不能替静止的指针触发展开。
            self.dwell = None;
            // Entry debounce belongs to the Blob, including when crossing Segments or Buttons.
            self.hover_at = hit.as_ref().and_then(|h| {
                if self.hover.as_ref().is_some_and(|old| old.blob == h.blob) {
                    self.hover_at
                } else {
                    // 滚轮不足一格的余量只属于本次进入的 Blob。
                    self.wheel_delta = 0;
                    self.stationary_wheel = false;
                    // 黑条只等待恢复，不触发普通胶囊的悬停反馈。
                    (!(self.dock_bar && h.blob.dock()))
                        .then(|| self.now.saturating_add(HOVER_DELAY))
                }
            });
            self.hover = hit;
            self.feedback();
        }
        changed
    }

    pub(super) fn leave(&mut self) {
        if self.hover.is_some() {
            self.dock_exit_point = None;
            self.avoidance.reveal_hold = false;
        }
        self.cursor = None;
        self.last_pointer_input = None;
        self.hover = None;
        self.hover_at = None;
        self.dwell = None;
        if let Some(press) = &mut self.pressed
            && press.gesture != Gesture::Right
        {
            press.clickable = false;
        }
        if self.is_transient() || self.menu_open() || self.navigating() {
            self.hold_reading();
            self.feedback();
            return;
        }
        // 脱离岛等待移入时，Dock 上借出的按需单元仍须按时归还。
        self.arbiter.dock_hover(
            self.more_open() || self.awaiting_pointer.is_some() && self.dock_required(),
            self.now,
        );
        self.arbiter.banner_hover(false, self.now);
        if self.awaiting_pointer.is_none()
            && matches!(
                self.arbiter.decision().expanded,
                Some(Owner::Activity(_) | Owner::Overflow(_))
            )
        {
            self.collapse_at
                .get_or_insert(self.now.saturating_add(COLLAPSE_DELAY));
        } else {
            self.stationary_click = None;
        }
        self.feedback();
    }

    fn at_stationary_click(&self, p: Point) -> bool {
        self.stationary_click
            .is_some_and(|(_, origin)| origin.distance(p) < 2.)
    }

    pub(super) fn pointer_move(&mut self, p: Point, gesture: bool) {
        let moved = self.cursor != Some(p);
        // 只认阅读区内的真实移动或手势，忽略同坐标补发的移动和其他胶囊上的滚轮。
        if (moved || gesture) && self.awaiting_pointer.is_some() && self.within_expanded(p) {
            self.awaiting_pointer = None;
        }
        if moved {
            self.stationary_wheel = false;
        }
        if !self.at_stationary_click(p) {
            self.stationary_click = None;
        }
        let previous = self.cursor.replace(p);
        let starting = !self.dragging_blob()
            && self
                .pressed
                .as_ref()
                .is_some_and(|press| press.reached_drag_threshold(p));
        if starting {
            self.lift(p);
        }
        if self.dock_drag.is_some() {
            self.move_dock(p);
        } else if let Some(d) = &self.drag {
            let id = d.id;
            let (grab, old_edge) = (d.grab, d.edge);
            let (monitor, viewport) = self.monitor_at(p);
            let crossed = self.monitors.len() > 1
                && previous.is_some_and(|old| self.monitor_at(old).0 != monitor);
            let previous_side = d
                .taskbar
                .filter(|_| !crossed)
                .and_then(Placement::taskbar_side);
            let taskbar = self
                .taskbar_at(viewport, p, previous_side)
                .map(|side| Placement::on_taskbar(monitor, side.fraction()));
            let switch = taskbar != d.taskbar;
            let edge = taskbar.map_or_else(
                || DockEdge::snap(viewport.work, p, old_edge.filter(|_| !crossed), false),
                |placement| placement.edge,
            );
            let anchor = Anchor::Detached(id);
            let relayout = starting || old_edge != edge || crossed || switch;
            if relayout {
                let drag = self.drag.as_mut().expect("拖动中");
                drag.edge = edge;
                drag.taskbar = taskbar;
                if switch {
                    drag.minimal = false;
                }
            }
            // 起拖首帧先确定吸附边，再同步落点，避免从任务栏拖出时短暂越过系统按钮。
            if starting || switch {
                self.update_parking();
            }
            if taskbar.is_none() {
                let size = if relayout {
                    self.capsule(anchor, self.owners(anchor), None).1
                } else {
                    self.parks[&id].size
                };
                let park = self.parks.get_mut(&id).expect("拖动中的胶囊");
                park.center = dragged_center(viewport, p, grab, size, edge);
                park.size = size;
            }
            let center = self.parks[&id].center;
            if let Some(b) = self.body_mut(&BlobId::Anchor(anchor)) {
                if crossed {
                    // 混合 DPI 屏幕之间的逻辑坐标可能不连续，不能让液桥和位置弹簧跨屏插值。
                    b.bridge = Default::default();
                    b.geom.x.snap(center.x);
                    b.geom.y.snap(center.y);
                    b.invalidate_content();
                } else if taskbar.is_none() {
                    b.geom.x.target = center.x;
                    b.geom.y.target = center.y;
                }
            }
            if crossed {
                // 锚点已可拖动时，展开体可能仍在收起。结束旧屏的附着和合体，
                // 否则同簇画布会横跨两个逻辑工作区，裁掉新屏上的锚点。
                self.bodies.retain_mut(|b| {
                    if b.bridge.target == Some(anchor) {
                        b.bridge = Default::default();
                        b.dirty = true;
                    }
                    b.id != BlobId::Expanded(anchor) && b.merge_into != Some(anchor)
                });
                self.content.move_to_monitor(&self.bodies, Some(anchor));
                self.dirty = true;
                // 即使布局未变，也要立即把被中断的合体墨迹交回目标单元。
                self.sync_content(None, Some(self.now), None);
            } else if relayout {
                self.sync(None);
            }
        }
        self.track_pointer();
        self.feedback();
        // 相对本轮起点测量，慢速横穿也会累积到半径之外。恰好 4 DIP 仍算停稳。
        if let Some((origin, _)) = self.dwell {
            let delta = |a: f32, b: f32| ((a - b).abs() - rounding_error(a, b)).max(0.);
            if delta(origin.x, p.x).hypot(delta(origin.y, p.y)) > 4. {
                self.dwell = None;
            }
        }
    }

    pub(super) fn dragged_dock(&self, size: Size) -> Rect {
        let d = self.dock_drag.as_ref().expect("Dock 拖动中");
        if self.dock_position.taskbar() {
            return self.dock_rect(size);
        }
        let p = self.cursor.unwrap_or(d.viewport.work.midpoint());
        let center = dragged_center(d.viewport, p, d.grab, size, d.edge);
        if let Some(edge) = d.edge {
            self.dock_position_rect(edge.position(d.viewport.work, center), d.viewport, size)
        } else {
            Rect::around(center, size)
        }
    }

    pub(super) fn move_dock(&mut self, p: Point) {
        let viewport = self.monitor_at(p).1;
        let old = self.dock_position;
        let previous = self.anchor_viewport(Anchor::Dock);
        let crossed = previous.monitor != viewport.monitor;
        let taskbar = self.taskbar_at(viewport, p, (!crossed && old.taskbar()).then_some(old));
        let d = self.dock_drag.as_mut().expect("Dock 拖动中");
        // 跨屏时按指针所在工作区预览，不能让旧屏的回差或坐标参与新屏吸附。
        d.viewport = viewport;
        let edge = DockEdge::snap(viewport.work, p, d.edge.filter(|_| !crossed), false);
        self.dock_position =
            taskbar.unwrap_or_else(|| edge.unwrap_or(old.edge()).position(viewport.work, p));
        // 工作区改变时保留同屏回差，但须和切换空隙一样立即避开系统按钮。
        let relocate = previous != viewport || old.switches_taskbar(self.dock_position);
        let changed = relocate || d.edge != edge;
        d.edge = edge;
        let id = BlobId::Anchor(Anchor::Dock);
        // 起拖和换边都按当前指针重排一次，避免先按原屏的停靠边做一遍布局。
        if changed || self.body(&id).is_some_and(|b| b.drop_target) {
            if relocate && !self.placements.is_empty() {
                self.update_parking();
            }
            self.sync(None);
            if relocate {
                self.snap_to_viewport(Some(Anchor::Dock));
                return;
            }
        }
        // 任务栏内的预览只取决于侧别。工作区内的纯平移只改弹簧目标。
        if !self.dock_position.taskbar()
            && let Some(b) = self.body(&id)
        {
            let size = Size::new(b.geom.width.target, b.geom.height.target);
            let center = self.dragged_dock(size).midpoint();
            let b = self.body_mut(&id).expect("Dock 存在");
            b.geom.x.target = center.x;
            b.geom.y.target = center.y;
        }
    }

    fn finish_dock_drag(&mut self, commit: bool) {
        let d = self.dock_drag.as_mut().expect("Dock 拖动中");
        let (viewport, original) = (d.viewport, d.original);
        let switched = !commit && original.switches_taskbar(self.dock_position);
        if !commit {
            self.dock_position = original;
        } else if !self.dock_position.taskbar()
            && let Some(p) = self.cursor
            && let Some(edge) = DockEdge::snap(viewport.work, p, d.edge, true)
        {
            // 在工作区内部松手时也按最终边重新测量，复用预览的抓取偏移和安全区。
            d.edge = Some(edge);
            self.dock_position = edge.position(viewport.work, p);
            let size = self
                .capsule(Anchor::Dock, self.owners(Anchor::Dock), None)
                .1;
            let actual = self.dragged_dock(size).midpoint();
            self.dock_position = if original.taskbar()
                || edge != original.edge()
                || actual.distance(self.dock_position_rect(original, viewport, size).midpoint())
                    > 0.5
            {
                edge.position(viewport.work, actual)
            } else {
                original
            };
        }
        if self.dock_position != original {
            self.avoidance.reset_position();
            self.events.push(StageEvent::Menu(MenuAction::DockPosition(
                self.dock_position,
            )));
        }
        self.dock_drag = None;
        self.last_targets.retain(|t| !t.id.dock());
        self.sync_parking();
        // 目标显示器仍由原策略决定，不让弹簧穿过屏间逻辑空隙或系统按钮。
        if viewport != self.viewport || switched {
            self.snap_to_viewport(Some(Anchor::Dock));
        }
    }

    fn lift(&mut self, p: Point) {
        let press = self.pressed.as_mut().expect("threshold requires a press");
        press.clickable = false;
        let (hit, origin, gesture) = (press.hit.clone(), press.origin, press.gesture);
        let BlobId::Anchor(source) = hit.blob else {
            if gesture == Gesture::Left && (p.y - origin.y).abs() > (p.x - origin.x).abs() {
                self.begin_page_drag(origin, p);
            }
            return;
        };
        if self.is_transient() {
            return;
        }
        let Some(body) = self.body(&hit.blob) else {
            return;
        };
        if body.in_expansion || body.presence != Presence::Live {
            return;
        }
        if source == Anchor::Dock && gesture != Gesture::Left {
            if matches!(hit.owner, Some(Owner::Alert(_))) {
                return;
            }
            let center = body.geom.center();
            self.dock_drag = Some(DockDrag {
                grab: Point::new(origin.x - center.x, origin.y - center.y),
                original: self.dock_position,
                viewport: self.viewport,
                edge: Some(self.dock_position.edge()),
            });
            self.pressed = None;
            self.density_hover = None;
            self.peek_origin = None;
            return;
        }
        let whole = match source {
            Anchor::Dock | Anchor::More(_) => {
                if gesture == Gesture::Right {
                    return;
                }
                false
            }
            Anchor::Detached(group) => {
                gesture != Gesture::Left || self.parks[&group].members.len() == 1
            }
        };
        let segment = self
            .segments(&hit.blob)
            .find(|s| Some(s.owner) == hit.owner.as_ref());
        let (members, rect, minimal) = if whole && let Anchor::Detached(group) = source {
            (
                self.saved_group(group)
                    .map_or_else(|| self.parks[&group].members.clone(), |p| p.members.clone()),
                body.geom.rect(),
                false,
            )
        } else if let Some(s) = segment
            && let Owner::Activity(id) = s.owner
        {
            (
                vec![id.clone()],
                if body.segments.len() == 1 {
                    body.geom.rect()
                } else {
                    s.rect
                },
                s.kind == SegmentKind::Minimal,
            )
        } else {
            return;
        };
        let center = rect.midpoint();
        let grab = Point::new(origin.x - center.x, origin.y - center.y);
        let group = if let Anchor::Detached(id) = source
            && whole
        {
            id
        } else {
            let source_slot = body.taskbar_slot;
            let id = self.new_group();
            let mut body = Body::new(
                BlobId::Anchor(Anchor::Detached(id)),
                BoxMotion::new(rect, rect.capsule_radius()),
                1.,
            );
            // 撕出的单元也从原空隙起步，离开时与整条胶囊一样立即对齐工作区。
            body.taskbar_slot = source_slot;
            body.bridge.target = Some(source);
            body.bridge.connected = true;
            self.bodies.push(body);
            id
        };
        self.order += 1;
        self.parks.insert(
            group,
            Park {
                flight: Flight::Drag,
                order: self.order,
                ..Default::default()
            },
        );
        self.drag = Some(Drag {
            id: group,
            on_demand: source == Anchor::Dock && self.arbiter.on_demand().contains(&members[0]),
            members,
            grab,
            minimal,
            sampled: false,
            edge: self.edge(source),
            taskbar: None,
        });
        self.pressed = None;
        if hit.blob.more() {
            self.arbiter.close(self.now);
        }
    }

    fn drop_target(
        &self,
        drag: &Drag,
        body: &Body,
        size: Size,
        zone: Rect,
    ) -> (Point, Option<Anchor>) {
        let contour = body.contour(self.reduced);
        // 首帧前松手或轮廓落后超过吸附边距时，旧液桥与实际落点可能分属吸附框两侧。
        let desired = self.parks[&drag.id].center;
        let lagging = !drag.sampled || desired.distance(contour.center) > DROP_MARGIN;
        let center = if drag.edge.is_some() || lagging {
            desired
        } else {
            contour.center
        };
        let landing_contour = if lagging {
            let rect = Rect::around(center, size);
            crate::geometry::Contour::new(rect, rect.capsule_radius(), 2.)
        } else {
            contour
        };
        let pointer = self.cursor.unwrap_or(center);
        let mut connected = None;
        let mut nearest = None;
        let mut distance = f32::INFINITY;
        for b in self.bodies.iter().filter(|b| b.accepts_drop()) {
            let anchor = *b.id.anchor();
            let other = b.contour(self.reduced);
            let bounds = if b.id.dock() {
                zone
            } else {
                other.rect().outset(DROP_MARGIN)
            };
            // 吸附框可伸入工作区。任务栏目标只认指针，不认跳到侧边的预览中心或液桥。
            if (b.taskbar_slot.is_some() || b.id.dock() && self.top_bar_slot().is_some())
                && bounds.contains(pointer.x, pointer.y)
            {
                return (center, Some(anchor));
            }
            if drag.taskbar.is_some() || b.taskbar_slot.is_some() {
                continue;
            }
            if !lagging && body.bridge.connected && body.bridge.target == Some(anchor) {
                connected = Some(anchor);
                continue;
            }
            let gap = contour_gap(landing_contour, other);
            if gap < distance
                && (bounds.contains(center.x, center.y) || lagging && gap <= BRIDGE_GAP)
            {
                nearest = Some(anchor);
                distance = gap;
            }
        }
        (center, connected.or(nearest))
    }

    fn drop_group(&mut self) {
        let drag = self.drag.as_mut().expect("脱离 Blob 拖动中");
        drag.minimal = false;
        let anchor = Anchor::Detached(drag.id);
        let (_, mut size) = self.capsule(anchor, self.owners(anchor), None);
        let drag = self.drag.take().expect("脱离 Blob 拖动中");
        let Some(body) = self.body(&BlobId::Anchor(anchor)) else {
            return;
        };
        let zone = self.dock_zone();
        let (center, target) = self.drop_target(&drag, body, size, zone);
        let pointer = self.cursor.unwrap_or(center);
        let (monitor, viewport) = self.monitor_at(pointer);
        // 原屏原侧松手不重新排队，其他落点移到停放顺序末尾。
        let staying = target.is_none()
            && drag.taskbar.is_some()
            && self
                .saved_group(drag.id)
                .is_some_and(|g| Some(g.placement) == drag.taskbar);
        if !staying {
            self.remove_saved_members(&drag.members);
        }
        let mut edge = drag.edge;
        let mut landing = None;
        if target.is_none() && drag.taskbar.is_some() {
            landing = Some(center);
        } else if target.is_none() {
            let others: Vec<_> = self
                .parks
                .iter()
                .filter(|(k, _)| **k != drag.id)
                .map(|(_, p)| Rect::around(p.center, p.size))
                .collect();
            landing = clamp_parked(viewport, zone, center, size, &others, edge);
            if landing.is_none() && edge.is_some() {
                // 整条边都放不下时按自由横排重新测量；仅工作区也无处可放才归位。
                edge = None;
                size = self.capsule(anchor, self.owners(anchor), None).1;
                landing = clamp_outside(viewport, zone, center, size, &others);
            }
        }
        if let Some(center) = landing {
            let park = self.parks.get_mut(&drag.id).expect("drag has a Park");
            park.center = center;
            park.size = size;
            park.flight = Flight::Release;
            if !staying {
                let placement = drag.taskbar.unwrap_or_else(|| Placement {
                    monitor,
                    edge,
                    ..viewport.placement(center)
                });
                self.placements.push((
                    drag.id,
                    DetachedGroup {
                        members: drag.members,
                        placement,
                    },
                ));
            }
        } else {
            let target = target.unwrap_or(Anchor::Dock);
            let edge = self.edge(target).unwrap_or(DockEdge::Top);
            let drop_at = edge.along(pointer);
            let before = self
                .segments(&BlobId::Anchor(target))
                .find_map(|s| match s.owner {
                    Owner::Activity(id) if edge.along(s.rect.midpoint()) > drop_at => {
                        Some(id.clone())
                    }
                    _ => None,
                });
            self.parks.remove(&drag.id);
            match target {
                Anchor::Dock => self.arbiter.insert_in_dock(&drag.members, before.as_ref()),
                Anchor::More(_) => unreachable!("更多行不能接收合体"),
                Anchor::Detached(key) => {
                    let (_, group) = self
                        .placements
                        .iter_mut()
                        .find(|(id, _)| *id == key)
                        .expect("stationary target has a Placement");
                    let at = before
                        .and_then(|id| group.members.iter().position(|i| *i == id))
                        .unwrap_or(group.members.len());
                    group.members.splice(at..at, drag.members);
                }
            }
            self.merge_group(drag.id, target);
        }
        self.update_parking();
        if let Some(Anchor::Detached(key)) = target
            && let Some(park) = self.parks.get(&key)
            && let Some((_, saved)) = self.placements.iter_mut().find(|(id, _)| *id == key)
            && !saved.placement.taskbar
        {
            saved.placement = Placement {
                monitor,
                edge: saved.placement.edge,
                ..viewport.placement(park.center)
            };
        }
        self.publish_placements();
        self.sync(None);
    }

    pub(super) fn release(&mut self, click: bool) {
        // 合并的鼠标消息可能直到 Up 才第一次越过起拖阈值。
        if self.turning_page() {
            self.finish_page_drag(self.cursor.filter(|_| click));
            return;
        }
        if self.dock_drag.is_some() {
            self.finish_dock_drag(click);
            return;
        }
        if self.drag.is_some() {
            self.drop_group();
            return;
        }
        if let Some(press) = self.pressed.take()
            && click
            && press.clickable
            && let Some(p) = self.cursor
            && let Some(hit) = self.hit_test(p)
        {
            if press.gesture == Gesture::Right {
                self.open_menu(hit, p, false);
                return;
            }
            if hit == press.hit {
                if hit.owner == Some(Owner::Overflow(Anchor::Dock))
                    && press.gesture != Gesture::Left
                {
                    self.feedback();
                    return;
                }
                self.activate_hit(hit, Some(p), true);
                return;
            }
        }
        self.feedback();
    }

    // 本体没有按钮墨迹，按下时须有本条提醒的内容达到与控件相同的可交互阈值。
    pub(super) fn alert_ready(&self, hit: &Hit) -> bool {
        if hit.alert_action(&self.arbiter).is_none() {
            return true;
        }
        let mut ready = false;
        if let Some(body) = self.body(&hit.blob) {
            self.content.visit(body, self.reduced, true, |cmd| {
                ready |= cmd.interactive && Some(cmd.owner) == hit.owner.as_ref();
            });
        }
        ready
    }

    pub(super) fn open_activity(&mut self, id: ActivityId, toggle: bool) {
        // 先核对目标再交接展开位，无效快捷键不能关闭当前临时岛。
        if self.pointer_captured() || !self.arbiter.can_open_activity(&id) {
            return;
        }
        self.dwell = None;
        self.dismiss_transient(self.now);
        let owner = Owner::Activity(id.clone());
        if self.arbiter.decision().expanded.as_ref() == Some(&owner) {
            if toggle {
                self.exit_interaction();
                self.close();
            }
            return;
        }
        self.exit_interaction();
        // 按需和「更多」先切入 Dock，已脱离的活动留在原锚点，再按单击处理。
        let anchor = match self.anchor_for(&id) {
            Some(a @ Anchor::Detached(_)) => a,
            _ => Anchor::Dock,
        };
        let seat = WheelSeat::Activity(id);
        if anchor == Anchor::Dock {
            self.dock_bar = false;
            self.arbiter.show_dock_seat(&seat, self.now);
        }
        self.focus_seat(anchor, seat);
        // 单击路径会立即复核原指针位置；快捷键展开时指针可能还在岛外。
        self.awaiting_pointer = Some(owner.clone());
        self.activate_hit(
            Hit {
                blob: BlobId::Anchor(anchor),
                owner: Some(owner),
                button: None,
                toggle: None,
                slider: None,
                blocked: false,
            },
            None,
            true,
        );
        if self.cursor.is_none() {
            // 未采样到指针时没有命中复核，按新锚点接管或归还按需单元。
            self.arbiter.dock_hover(anchor == Anchor::Dock, self.now);
        }
    }

    pub(super) fn activate_hit(&mut self, hit: Hit, click_point: Option<Point>, explicit: bool) {
        if hit.blocked || !self.allows_input(hit.blob) {
            return;
        }
        if let Some(Owner::Activity(id)) = &hit.owner
            && self.editor_target(&hit).is_some()
        {
            // 重载宽限期仍可阅读旧快照，但不能把草稿交给新代。
            if self.arbiter.activity_live(id) {
                self.begin_editing(hit, click_point);
            }
            self.feedback();
            return;
        }
        let mut open_at = None;
        let mut opened = false;
        if let Some(id) = hit.alert_action(&self.arbiter) {
            // 借用带版本的结束回执，避免同 ID 更新后旧点击打开新的目标。
            self.arbiter.finish(id, AlertEndReason::Activated, self.now);
        } else if let (Some(owner), Some((node, path))) = (&hit.owner, hit.button) {
            // 分段选择沿用按钮路由，但调整值不代表处理完 Alert。
            let choice = matches!(node, NodeId::Stable(layout::Identity::Choice(..)));
            if choice && !self.content.can_select(owner, &node) {
                self.feedback();
                return;
            }
            // 按钮回调可使展开体换档甚至翻到锚点另一侧。保护原点击点，只抑制移到
            // 指针下的锚点悬停，不打断仍在原位的按钮反馈。
            if let (Owner::Activity(_), BlobId::Expanded(anchor), Some(p)) =
                (owner, hit.blob, click_point)
            {
                self.stationary_click = Some((BlobId::Anchor(anchor), p));
            }
            self.events.push(StageEvent::Click {
                owner: owner.clone(),
                node,
                path,
                toggle: hit.toggle,
            });
            // 分段选择、开关和滑块都在原位调整，只有普通按钮确认并结束 Alert。
            if !choice
                && hit.toggle.is_none()
                && let Owner::Alert(id) = owner
            {
                self.arbiter.finish(id, AlertEndReason::User, self.now);
            }
        } else if matches!(hit.blob, BlobId::Anchor(_))
            || self.arbiter.decision().expanded.is_none()
        {
            match hit.owner {
                Some(Owner::Overflow(Anchor::Dock)) => {
                    self.toggle_more(click_point);
                    return;
                }
                Some(Owner::Activity(id)) => {
                    let before = self.arbiter.decision().expanded.clone();
                    if hit.blob.more() {
                        let seat = WheelSeat::Activity(id.clone());
                        self.arbiter.show_dock_seat(&seat, self.now);
                        self.focus_seat(Anchor::Dock, seat);
                    }
                    self.arbiter.click_activity(&id, self.now);
                    if self.arbiter.decision().expanded != before {
                        opened =
                            matches!(self.arbiter.decision().expanded, Some(Owner::Activity(_)));
                        if opened {
                            open_at = click_point.map(|p| (hit.blob, p));
                        }
                        let multi = self.body_mut(&hit.blob).filter(|b| b.segments.len() > 1);
                        let keep_click = opened || multi.is_some();
                        if let Some(body) = multi {
                            for s in &mut body.segments {
                                s.feedback.snap(0.);
                            }
                            body.content_revision = body.content_revision.wrapping_add(1);
                            body.dirty = true;
                        }
                        self.stationary_click =
                            click_point.filter(|_| keep_click).map(|p| (hit.blob, p));
                    }
                }
                Some(Owner::Alert(id)) => self.arbiter.finish(&id, AlertEndReason::User, self.now),
                None if hit.blob.dock()
                    && matches!(self.arbiter.decision().expanded, Some(Owner::Alert(_))) =>
                {
                    // 只有 banner 允许点击空白锚点关闭，prominent 的锚点不接收操作。
                    self.close();
                }
                None if hit.blob.dock() && self.arbiter.decision().dock.is_empty() => {
                    let idle = self.arbiter.decision().expanded.is_none() && !self.arbiter.hidden();
                    self.arbiter.click_idle(self.now);
                    if idle
                        && self.arbiter.decision().dock.is_empty()
                        && !self.reduced
                        && let Some(b) = self.body_mut(&hit.blob)
                    {
                        b.scale_x.target = 1.05;
                    }
                }
                _ => {}
            }
        }
        self.sync_content(None, None, open_at);
        // 只有明确点击或键盘展开才授权一次。等正文实际可交互后再挂载，悬停不借焦点。
        if explicit && opened {
            self.pending_editor = self.autofocus();
        }
    }
}

fn dragged_center(
    viewport: Viewport,
    p: Point,
    grab: Point,
    size: Size,
    edge: Option<DockEdge>,
) -> Point {
    // 变向后将原抓取偏移收进新轮廓，避免用长边的偏移把短边推离指针。
    let offset = |v: f32, span: f32| v.clamp(-span * 0.5, span * 0.5);
    let center = Point::new(
        p.x - offset(grab.x, size.width),
        p.y - offset(grab.y, size.height),
    );
    edge.map_or(center, |e| e.place(viewport, center, size).midpoint())
}
