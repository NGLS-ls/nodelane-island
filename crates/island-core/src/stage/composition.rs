use super::*;

// Preserve the attachment's near edge while growing or shrinking its silhouette.
fn at_attachment_edge(mut slot: Rect, expansion: Rect, anchor: Point, side: bool) -> Rect {
    if side {
        slot.x = if expansion.midpoint().x < anchor.x {
            expansion.right() - slot.width
        } else {
            expansion.x
        };
        return slot;
    }
    slot.y = if expansion.midpoint().y < anchor.y {
        expansion.bottom() - slot.height
    } else {
        expansion.y
    };
    slot
}

impl<M: TextMeasurer> Stage<M> {
    pub(super) fn expanded_limits(&self) -> Size {
        // 宽度交给档位扣除屏幕留白；工作区四边各留 8，非临时岛还要给锚点及净距留 34 + 6。
        let anchor = match &self.arbiter.decision().expanded {
            Some(Owner::Activity(id)) => self.anchor_for(id).unwrap_or(Anchor::Dock),
            _ => Anchor::Dock,
        };
        let viewport = self.anchor_viewport(anchor);
        let work = viewport.work;
        if !self.is_transient() && self.vertical(anchor) {
            return Size::new(
                viewport.monitor.width.min(work.width - 24.),
                work.height - 16.,
            );
        }
        Size::new(
            viewport.monitor.width.min(work.width + 16.),
            work.height - if self.is_transient() { 16. } else { 56. },
        )
    }

    pub(super) fn layout(
        &mut self,
        owner: &Owner,
        form: Form,
        omit: Option<ExpandedSize>,
    ) -> Arc<Layout> {
        if matches!(form, Form::Overflow(_) | Form::Selector) {
            return self.more.clone();
        }
        // 同屏换向也会交换锚点占用的轴；迁移时省略哪些 Key 同样取决于展开体的可用宽高。
        let limits = if matches!(form, Form::Expanded(_)) || omit.is_some() {
            self.expanded_limits()
        } else {
            Size::default()
        };
        let key = LayoutKey {
            owner: owner.clone(),
            form,
            omit,
            expanded_limits: [limits.width.to_bits(), limits.height.to_bits()],
        };
        if let Some(layout) = self.cache.get(&key) {
            return layout.clone();
        }
        // 仅重排锚点时需要展开体中实际可见的 Key，直接复用对应档位的布局。
        let expanded = omit.map(|tier| self.layout(owner, Form::Expanded(tier), None));
        let v = match owner {
            Owner::Overflow(_) => unreachable!("宿主入口没有插件视图"),
            Owner::Activity(id) => {
                &self
                    .arbiter
                    .activity(id)
                    .expect("visible Activity has a snapshot")
                    .views
            }
            Owner::Alert(id) => {
                &self
                    .arbiter
                    .alert(id)
                    .expect("visible Alert has a snapshot")
                    .0
                    .views
            }
        };
        let prune = expanded.as_deref();
        let layout = Arc::new(match form {
            Form::Expanded(tier) => layout::expanded_with_scroll(
                v,
                tier,
                limits,
                &self.measurer,
                self.content
                    .scroll()
                    .filter(|s| &s.owner == owner)
                    .map(|s| &s.item),
            ),
            Form::Compact(kind, limit) => {
                layout::compact(v, f32::from_bits(limit), kind, prune, &self.measurer)
            }
            Form::Minimal => layout::minimal(v, prune, &self.measurer),
            Form::Vertical(limit) => layout::narrow(
                v.compact_vertical.as_ref(),
                layout::Slot::CompactVertical,
                f32::from_bits(limit),
                prune,
                &self.measurer,
            ),
            // Header 未声明图标或图片不可读时，沿用偏好卡片的通用插件符号。
            Form::Icon => layout::narrow(
                Some(
                    v.plugin_icon
                        .as_ref()
                        .unwrap_or(&crate::view::View::symbol("\u{eca5}")),
                ),
                layout::Slot::Minimal,
                26.,
                prune,
                &self.measurer,
            ),
            Form::Overflow(_) | Form::Selector => unreachable!("宿主更多入口共用固定布局"),
        });
        self.cache.insert(key, layout.clone());
        layout
    }

    pub(super) fn accent(&self, owner: &Owner) -> Color {
        match owner {
            Owner::Overflow(_) => None,
            Owner::Activity(id) => self.arbiter.activity(id).and_then(|a| a.accent),
            Owner::Alert(id) => self.arbiter.alert(id).and_then(|(a, _)| a.accent),
        }
        .unwrap_or(Color::ACCENT_DEFAULT)
    }

    /// 换屏或改变缩放时，首帧就要按新坐标系恢复 Placement，从旧坐标插值会穿过其他 Blob
    /// 甚至飞出工作区。仅调整同屏工作区大小时仍用 Input::Viewport 续接位置弹簧。
    pub fn move_to_monitor(&mut self, viewport: Viewport, now: Duration) {
        self.set_desktop(viewport, [], now);
    }

    /// 传入完整桌面（主屏在前）和 Dock 的目标工作区。先用原坐标系完成未松手的拖动。
    pub fn set_desktop(
        &mut self,
        viewport: Viewport,
        monitors: impl IntoIterator<Item = (u32, Viewport)>,
        now: Duration,
    ) {
        if self.menu_open() || self.navigating() || self.more_open() {
            self.handle(Input::EndNavigation, now);
        }
        if self.capturing() || self.pressed.is_some() {
            // A monitor can be disconnected between button-down and button-up.
            self.handle(Input::CaptureLost, now);
        }
        self.stationary_click = None;
        self.handle(Input::Leave, now);
        // 换屏或改变 DPI 后，即使工作区数值相同也不能沿用旧坐标。
        self.avoidance = Default::default();
        self.resize_desktop(viewport, monitors, now);
        self.snap_to_viewport(None);
    }

    /// 任务栏等只改变工作区时，保留当前捕获和位置弹簧。
    pub fn resize_desktop(
        &mut self,
        viewport: Viewport,
        monitors: impl IntoIterator<Item = (u32, Viewport)>,
        now: Duration,
    ) {
        self.monitors.clear();
        self.monitors.extend(monitors);
        self.handle(Input::Viewport(viewport), now);
    }

    pub(super) fn snap_to_viewport(&mut self, moving: Option<Anchor>) {
        self.snap_layout(moving);
        scene::bridges(&mut self.bodies, self.reduced, 0.);
        self.dirty = true;
        self.rebuild_frame(0.);
        self.canvas_synced = false;
        self.sync_canvas_hover();
    }

    pub(super) fn snap_layout(&mut self, moving: Option<Anchor>) {
        // Hidden has no visible layout, but its Blobs must also reveal on the new monitor.
        let hidden_targets = self.concealed().then(|| self.targets());
        let targets = hidden_targets.as_deref().unwrap_or(&self.last_targets);
        self.bodies.retain_mut(|body| {
            // 只换停靠位置时，独立停放的胶囊继续自己的动画。
            if moving.is_some_and(|a| !body.id.moves_with(a) && body.merge_into != Some(a)) {
                return true;
            }
            if let Some(target) = targets.iter().find(|t| t.id == body.id) {
                body.geom = BoxMotion::new(target.rect, target.radius);
                body.taskbar_slot = target.taskbar_slot;
                // 胶囊变窄时，同一帧就可能把单元折叠到三点入口。
                for segment in &mut body.segments {
                    if let Some(plan) = target.segments.iter().find(|p| p.owner == segment.owner) {
                        segment.geom = BoxMotion::new(plan.rect, plan.rect.capsule_radius());
                    }
                }
            } else if body.merge_into.is_some() {
                // Finish the in-flight handoff to its destination Segment on this monitor.
                body.geom.snap_to_target();
            } else {
                return false;
            }
            body.remove_motion_effects();
            body.invalidate_content();
            true
        });
        self.content.move_to_monitor(&self.bodies, moving);
    }

    fn targets(&mut self) -> Vec<Target> {
        if let Some((_, origin)) = self.pin {
            return self.transient_targets(origin);
        }
        let expanded = self.arbiter.decision().expanded.clone().and_then(|owner| {
            let (anchor, tier, stroke) = match &owner {
                Owner::Overflow(_) => return None,
                Owner::Activity(id) => (
                    self.anchor_for(id)?,
                    self.arbiter.activity(id)?.views.expanded.size,
                    None,
                ),
                Owner::Alert(id) => {
                    let (a, level) = self.arbiter.alert(id)?;
                    if level == InterruptionLevel::Prominent {
                        (Anchor::Dock, ExpandedSize::Xl, Some(self.accent(&owner)))
                    } else {
                        (Anchor::Dock, a.views.expanded.size, None)
                    }
                }
            };
            Some((anchor, tier, stroke, owner))
        });
        let mut anchors = vec![Anchor::Dock];
        anchors.extend(
            self.parks
                .iter()
                .filter(|(_, p)| p.flight != Flight::Queued)
                .map(|(&id, _)| Anchor::Detached(id)),
        );
        let mut targets = Vec::with_capacity(anchors.len() + usize::from(expanded.is_some()));
        for a in anchors {
            let viewport = self.anchor_viewport(a);
            let side = self.vertical(a);
            let left = self.edge(a) == Some(DockEdge::Left);
            let attachment = expanded.as_ref().filter(|(anchor, ..)| *anchor == a);
            let migration = attachment
                .filter(|(.., o)| matches!(o, Owner::Activity(_)))
                .map(|(_, t, _, o)| (o, *t));
            let bar = a == Anchor::Dock && self.dock_bar;
            let (mut segments, size) = if bar {
                (
                    Vec::new(),
                    if side {
                        Size::new(DOCK_BAR_SIZE.height, DOCK_BAR_SIZE.width)
                    } else {
                        DOCK_BAR_SIZE
                    },
                )
            } else {
                self.capsule(a, self.owners(a), migration)
            };
            let park = match a {
                Anchor::Dock | Anchor::More(_) => None,
                Anchor::Detached(id) => Some(&self.parks[&id]),
            };
            let moving = a == Anchor::Dock && self.dock_drag.is_some();
            let raised = attachment.is_some() || a == Anchor::Dock && self.more_open();
            let taskbar = self.anchor_taskbar(a);
            let mut rect = match (park, taskbar) {
                (Some(_), Some((side, slot))) => side.in_slot(slot, size),
                (Some(p), None) => Rect::around(p.center, size),
                (None, _) if moving => self.dragged_dock(size),
                (None, _) => self.dock_rect(size),
            };
            if !moving && raised && taskbar.is_some() {
                // 高任务栏或 Idle 的上留白可能超过液桥连接上限，展开期间将锚点靠向工作区。
                rect.y = rect.y.min(viewport.work.bottom() + 6.);
            } else if !moving && bar {
                // 小黑条贴所在区域外缘，落入任务栏后仍留在原空隙内。
                match self.dock_position.edge() {
                    DockEdge::Top => rect.y = self.dock_top(viewport),
                    DockEdge::Bottom => {
                        rect.y =
                            self.taskbar_slot().unwrap_or(viewport.work).bottom() - size.height;
                    }
                    DockEdge::Left => rect.x = viewport.work.x,
                    DockEdge::Right => rect.x = viewport.work.right() - size.width,
                }
            }
            let center = rect.midpoint();
            let absorbed = attachment.is_some()
                && !self.arbiter.hidden()
                && match segments.as_slice() {
                    [] => !self.reduced,
                    [only] => !self.reduced && migration.is_some() && !only.layout.has_elements(),
                    _ => false,
                };
            let rank = if raised {
                3
            } else if moving {
                2
            } else {
                match park.map(|p| p.flight) {
                    Some(Flight::Drag) => 2,
                    Some(Flight::Restoring | Flight::Release) => 1,
                    _ => 0,
                }
            };
            let z = (rank, park.map_or(0, |p| p.order));
            let expansion = attachment
                .map(|(_, tier, stroke, owner)| {
                    let item = segments.iter().find(|p| p.owner == *owner);
                    let local = item.filter(|_| segments.len() > 1).map(|p| p.rect);
                    let origin =
                        local.map_or(rect, |r| crate::motion::translated(r, center.x, center.y));
                    let cx = origin.midpoint().x;
                    let layout = self.layout(owner, Form::Expanded(*tier), None);
                    let size = layout.size;
                    let radius = layout.radius;
                    let rect = if side {
                        viewport.side_rect(rect, origin.midpoint().y, size, left, absorbed)
                    } else {
                        viewport.attached_rect(rect, cx, size, absorbed)
                    };
                    Target {
                        id: BlobId::Expanded(a),
                        taskbar_slot: None,
                        radius,
                        rect,
                        origin: Some(origin),
                        segments: vec![SegmentPlan {
                            owner: owner.clone(),
                            form: Form::Expanded(*tier),
                            accent: self.accent(owner),
                            layout,
                            rect: Rect::around(Point::default(), size),
                        }],
                        absorbed: false,
                        anchor: false,
                        z: (4, 0),
                        stroke: *stroke,
                    }
                })
                .or_else(|| {
                    if !side
                        || expanded.is_some()
                        || bar
                        || self.capturing()
                        || self.arbiter.hidden()
                    {
                        return None;
                    }
                    self.side_readout(a, rect, &mut segments)
                });
            // 上下都放不下时，翻到上方的展开体会被工作区顶边推回。临时让锚点下移，
            // 保留同组其他单元的命中区；不改 Placement，收起后回到停放点。
            if !absorbed
                && !side
                && matches!(a, Anchor::Detached(_))
                && let Some(card) = &expansion
                && card.rect.y < rect.y
            {
                let limit = viewport.work.bottom() - 8. - rect.height;
                rect.y = rect.y.max((card.rect.bottom() + 6.).min(limit));
            }
            targets.push(Target {
                id: BlobId::Anchor(a),
                taskbar_slot: taskbar.map(|(_, slot)| slot),
                segments,
                rect,
                radius: rect.capsule_radius(),
                origin: None,
                absorbed,
                anchor: attachment.is_some(),
                z,
                stroke: None,
            });
            targets.extend(expansion);
        }
        if self.more_open() {
            let Some(rows) = self.more_rows(&targets[0]) else {
                self.arbiter.close(self.now);
                self.clear_more();
                return self.targets();
            };
            self.avoid_more(&rows, &mut targets);
            targets.extend(rows);
        }
        targets
    }

    // 竖排 Minimal 的横向读数和 peek 共用附着几何，不占用 Arbiter 的展开位。
    fn side_readout(
        &mut self,
        a: Anchor,
        anchor: Rect,
        segments: &mut [SegmentPlan],
    ) -> Option<Target> {
        let peek = self
            .arbiter
            .decision()
            .dock
            .first()
            .filter(|o| matches!(o, Owner::Alert(_)));
        let (owner, cy) = if let Some(alert) = peek {
            if a != Anchor::Dock {
                return None;
            }
            (alert.clone(), anchor.y + 17.)
        } else {
            // 普通悬停也会记录单元；快照退回 Minimal 时须等停稳后才有预览起点。
            if self.expand_on_hover || self.navigating() || self.peek_origin.is_none() {
                return None;
            }
            let (blob, owner) = self.density_hover.as_ref()?;
            if *blob != BlobId::Anchor(a) {
                return None;
            }
            let segment = segments
                .iter()
                .find(|s| &s.owner == owner && matches!(s.form, Form::Minimal | Form::Icon))?;
            (
                owner.clone(),
                anchor.midpoint().y + segment.rect.midpoint().y,
            )
        };
        let viewport = self.anchor_viewport(a);
        let form = Form::compact(CompactKind::Single, (viewport.work.width - 56.).min(320.));
        let layout = self.layout(&owner, form, None);
        if !layout.has_elements() {
            return None;
        }
        // 同 Key 只绘制一次，保留原单元的大小和命中区。
        if let Owner::Activity(id) = &owner
            && let Some(s) = segments
                .iter_mut()
                .find(|p| p.owner == owner && p.form == Form::Minimal)
        {
            let views = &self.arbiter.activity(id)?.views;
            s.layout = Arc::new(layout::minimal(views, Some(&layout), &self.measurer));
        }
        let size = layout.size;
        let rect = viewport.side_rect(
            anchor,
            cy,
            size,
            self.edge(a) == Some(DockEdge::Left),
            false,
        );
        Some(Target {
            id: BlobId::Expanded(a),
            taskbar_slot: None,
            rect,
            origin: Some(anchor),
            radius: 17.,
            segments: vec![SegmentPlan {
                accent: self.accent(&owner),
                owner,
                form,
                layout,
                rect: Rect::around(Point::default(), size),
            }],
            anchor: false,
            absorbed: false,
            z: (4, 0),
            stroke: None,
        })
    }

    fn create_body(&mut self, target: &Target) {
        let source = match target.id {
            BlobId::Expanded(a) => self.body(&BlobId::Anchor(a)),
            _ => self.body(&BlobId::Anchor(Anchor::Dock)),
        };
        let mut rect = match target.id {
            BlobId::Expanded(_) => source
                .and_then(|b| {
                    let owner = &target.segments.first()?.owner;
                    (b.segments.len() > 1)
                        .then(|| {
                            b.segments
                                .iter()
                                .find(|s| &s.owner == owner)
                                .map(|s| b.segment(s, self.reduced).rect)
                        })
                        .flatten()
                })
                .or_else(|| source.map(|b| b.geom.rect()))
                .or(target.origin)
                .unwrap_or(target.rect),
            BlobId::Anchor(Anchor::More(_)) if !self.reduced => {
                target.origin.expect("更多行从三点长出")
            }
            BlobId::Anchor(a @ Anchor::Detached(_)) => self.dock_position_rect(
                self.dock_position,
                self.anchor_viewport(a),
                Size::new(target.rect.width, target.rect.height),
            ),
            _ => target.rect,
        };
        if self.reduced && matches!(target.id, BlobId::Expanded(_)) {
            // Grow on the expansion side of the gap; keep the source ink on
            // its own silhouette throughout the fade out.
            rect = at_attachment_edge(
                rect,
                target.rect,
                rect.midpoint(),
                self.vertical(*target.id.anchor()),
            );
        }
        let mut body = Body::new(
            target.id,
            BoxMotion::new(rect, rect.capsule_radius()),
            source.map_or(0., |b| b.shadow.value),
        );
        if self.is_transient() && target.id.dock() {
            body.opacity.snap(0.);
            if !self.reduced {
                body.scale.snap(0.88);
            }
        } else if target.id.more() {
            body.opacity.snap(0.);
        }
        if target.id.detached() && self.anchor_viewport(*target.id.anchor()) == self.viewport {
            body.bridge.target = Some(Anchor::Dock);
            body.bridge.connected = true;
        }
        if let Some(source) = source
            && matches!(target.id, BlobId::Expanded(_))
        {
            body.hidden = source.hidden;
            if source.segments.len() <= 1 {
                body.scale = source.scale;
                body.scale_x = source.scale_x;
                body.nudge = source.nudge;
            }
        }
        self.bodies.push(body);
    }

    fn apply_target(&mut self, target: &Target, special: Option<Preset>) {
        let hidden = self.arbiter.hidden();
        let shown =
            !hidden || self.arbiter.decision().expanded.is_some() && target.id.fullscreen_visible();
        let flight = match target.id {
            BlobId::Anchor(Anchor::Detached(id)) => self.parks.get(&id).map(|p| p.flight),
            _ => None,
        };
        let old = self.last_targets.iter().find(|t| t.id == target.id);
        let old_count = old.map_or(0, |t| t.segments.len());
        let old_attachment = old.is_some_and(|t| t.anchor);
        let changed = old != Some(target);
        let ink_changed = old.is_none_or(|t| t.segments != target.segments);
        let existed = self.body(&target.id).is_some();
        if !existed {
            self.create_body(target);
        }
        let now = self.now;
        let reduced = self.reduced;
        let expanded = matches!(target.id, BlobId::Expanded(_));
        let edge = self.dock_position.edge();
        let moving_dock = self.dock_drag.is_some() && target.id.dock();
        let readout = expanded && matches!(target.segments[0].form, Form::Compact(..));
        let b = self.body_mut(&target.id).expect("target has a Body");
        if target.id.moves_with(Anchor::Dock) {
            b.reveal_side = edge.vertical();
            b.reveal_offset = if matches!(edge, DockEdge::Bottom | DockEdge::Right) {
                -24.
            } else {
                24.
            };
        }
        let count = target.segments.len();
        let shape = if flight == Some(Flight::Restoring) {
            Preset::MORPH_ELASTIC
        } else if expanded || target.id.more() {
            if !existed || b.presence == Presence::Retiring {
                Preset::MORPH_EXPAND
            } else {
                Preset::MORPH_RETARGET
            }
        } else if target.anchor && !target.absorbed && target.rect.width < b.geom.width.value {
            // 单侧收窄也会移动中心。即使上一轮重排未结束，锚点也要用临界阻尼收窄。
            Preset::MORPH_ANCHOR
        } else if target.id.dock()
            && b.position == Preset::MORPH_RETARGET
            && (!b.geom.x.is_settled() || !b.geom.y.is_settled())
        {
            // 途中增减单元仍续接定位弹簧，入场弹簧的大幅回弹会把 Dock 推出工作区。
            Preset::MORPH_RETARGET
        } else if target.anchor && !old_attachment {
            Preset::MORPH_EXPAND
        } else if old_attachment && !target.anchor {
            Preset::MORPH_COLLAPSE
        } else if let Some(preset) = special {
            preset
        } else if count < old_count {
            Preset::MORPH_MERGE
        } else if count > old_count || flight == Some(Flight::Drag) {
            Preset::MORPH_ELASTIC
        } else {
            Preset::MORPH_RETARGET
        };
        if changed || !existed {
            b.shape = shape;
            b.geom.target(target.rect, target.radius);
        }
        b.position = match flight {
            _ if moving_dock => Preset::DRAG,
            Some(Flight::Drag) => Preset::DRAG,
            Some(Flight::Release) => Preset::MORPH_RETARGET,
            _ => b.shape,
        };
        if reduced {
            b.wait_shape = None;
        } else if target.id.dock() && old_count > 0 && count == 0 && !target.anchor {
            b.wait_shape = Some(now.saturating_add(Duration::from_millis(20)));
        } else if count > 0 || target.anchor {
            b.wait_shape = None;
        }
        if ink_changed || !existed {
            b.content_revision = b.content_revision.wrapping_add(1);
            let mut old = std::mem::take(&mut b.segments);
            if !expanded {
                for p in &target.segments {
                    let mut s = old
                        .iter()
                        .position(|s| s.owner == p.owner)
                        .map(|i| old.swap_remove(i))
                        .unwrap_or_else(|| SegmentMotion {
                            owner: p.owner.clone(),
                            kind: p.form.segment_kind(),
                            geom: BoxMotion::new(p.rect, p.rect.capsule_radius()),
                            feedback: crate::spring::Spring::new(0.),
                            scale: crate::spring::Spring::new(1.),
                        });
                    s.kind = p.form.segment_kind();
                    s.geom.target(p.rect, p.rect.capsule_radius());
                    b.segments.push(s);
                }
            }
        }
        b.owner = target.segments.first().map(|p| p.owner.clone());
        b.presence = if target.absorbed {
            Presence::Absorbed
        } else {
            Presence::Live
        };
        b.opacity.target = if target.absorbed { 0. } else { 1. };
        b.in_expansion = target.anchor || expanded;
        b.hidden.target = if shown { 1. } else { 0. };
        if !shown && !existed {
            b.hidden.snap(0.);
        }
        b.exponent.target = if expanded && !readout { 3.6 } else { 2. };
        b.z = target.z;
        b.stroke = target.stroke;
        b.drop_target = !expanded
            && !target.id.more()
            && !target.anchor
            && !moving_dock
            && matches!(flight, None | Some(Flight::Parked));
        b.bridge_motion = match flight {
            Some(Flight::Restoring | Flight::Drag) => BridgeMotion::Stretching,
            _ => BridgeMotion::Resting,
        };
        b.shadow.target = if expanded {
            2.
        } else if moving_dock || flight == Some(Flight::Drag) {
            1.5
        } else if count == 0 {
            0.
        } else {
            1.
        };
        b.dirty |= changed || !existed;
    }

    fn retire_bodies(&mut self, targets: &[Target]) {
        for b in &mut self.bodies {
            if targets.iter().any(|t| t.id == b.id) {
                continue;
            }
            let new_exit = b.presence != Presence::Retiring;
            b.presence = Presence::Retiring;
            b.in_expansion = false;
            b.dirty |= new_exit;
            if new_exit {
                b.surface_alpha.target = 0.;
                for s in &mut b.segments {
                    s.feedback.target = 0.;
                    s.scale.target = 1.;
                }
            }
            // During collapse the Expanded Blob still paints above its resting anchor.
            if !b.id.more() {
                b.z.0 = u8::from(matches!(b.id, BlobId::Expanded(_)));
            }
            b.opacity.target = 0.;
            b.bridge_motion = BridgeMotion::Resting;
            match b.id {
                BlobId::Anchor(Anchor::More(_)) => {
                    if !self.reduced
                        && self.selector.is_none()
                        && let Some(origin) = self
                            .last_targets
                            .iter()
                            .find(|t| t.id == b.id)
                            .and_then(|t| t.origin)
                    {
                        b.geom.target(origin, origin.capsule_radius());
                    }
                    b.shape = Preset::MORPH_COLLAPSE;
                }
                BlobId::Expanded(a) => {
                    if let Some(anchor) = targets.iter().find(|t| t.id == BlobId::Anchor(a)) {
                        let origin = anchor
                            .segments
                            .iter()
                            .find(|p| Some(&p.owner) == b.owner.as_ref())
                            .filter(|_| anchor.segments.len() > 1)
                            .map_or(anchor.rect, |p| {
                                crate::motion::translated(
                                    p.rect,
                                    anchor.rect.midpoint().x,
                                    anchor.rect.midpoint().y,
                                )
                            });
                        let origin = if self.reduced {
                            at_attachment_edge(
                                origin,
                                b.geom.rect(),
                                anchor.rect.midpoint(),
                                anchor.rect.height > anchor.rect.width,
                            )
                        } else {
                            origin
                        };
                        b.geom.target(origin, origin.capsule_radius());
                        b.exponent.target = 2.;
                    } else if self.pin.is_some() && self.reduced && new_exit {
                        b.geom = BoxMotion::new(b.geom.rect(), b.geom.radius.value);
                        b.exponent.snap(b.exponent.value);
                    } else if self.pin.is_some()
                        && !self.reduced
                        && let Some(origin) = self.last_targets.first().and_then(|t| t.origin)
                    {
                        b.geom.target(origin, origin.height * 0.5);
                        b.exponent.target = 2.;
                    }
                    b.shape = Preset::MORPH_COLLAPSE;
                }
                BlobId::Anchor(Anchor::Detached(_)) => {
                    if let Some(target) = b
                        .merge_into
                        .and_then(|a| targets.iter().find(|t| t.id == BlobId::Anchor(a)))
                    {
                        let slots = target
                            .segments
                            .iter()
                            .filter(|p| b.segments.iter().any(|s| s.owner == p.owner))
                            .map(|p| p.rect)
                            .reduce(Rect::union)
                            .or_else(|| {
                                target
                                    .segments
                                    .iter()
                                    .find(|p| matches!(p.owner, Owner::Overflow(_)))
                                    .map(|p| p.rect)
                            });
                        let dest = slots.map_or(target.rect, |r| {
                            crate::motion::translated(
                                r,
                                target.rect.midpoint().x,
                                target.rect.midpoint().y,
                            )
                        });
                        b.geom.target(dest, dest.capsule_radius());
                        b.shape = Preset::MORPH_MERGE;
                        b.bridge_motion = BridgeMotion::Flying;
                        b.z.0 = 1;
                        b.opacity.target = 1.;
                        b.scale.target = 1.;
                    } else {
                        b.scale.target = if self.reduced { 1. } else { 0.60 };
                        b.shape = Preset::CONTENT;
                    }
                }
                _ => {}
            }
            b.position = b.shape;
        }
    }

    pub(super) fn discard_expansion(&mut self) {
        self.scroll_drag = None;
        self.bookmark = None;
        self.pending_scroll = None;
        self.bodies
            .retain(|b| !matches!(b.id, BlobId::Expanded(_)) && !b.id.more());
        self.content.discard_expansion();
    }

    pub(super) fn sync(&mut self, wheel: Option<Anchor>) {
        self.sync_content(wheel, None, None);
    }

    pub(super) fn sync_content(
        &mut self,
        wheel: Option<Anchor>,
        handoff_at: Option<Duration>,
        open_at: Option<(BlobId, Point)>,
    ) {
        // 强提醒必须附着在原停靠点。取消会先清除拖动，再按原屏幕重新排版。
        if self.dock_drag.is_some() && !self.arbiter.allows_anchor_click() {
            self.release(false);
            return;
        }
        // 在同一次布局里还原提醒锚点，避免提醒先附着到黑条再跳到完整 Dock。
        if self.dock_bar && (!self.can_hide_dock() || self.dock_required()) {
            self.dock_bar = false;
        }
        self.compose(wheel, handoff_at, open_at);
        self.reconcile_interaction();
        self.schedule_dock();
    }

    fn compose(
        &mut self,
        wheel: Option<Anchor>,
        handoff_at: Option<Duration>,
        open_at: Option<(BlobId, Point)>,
    ) {
        // 按仲裁的展开对象交接，不按布局目标：排队恢复的脱离岛可能数帧后才有实体。
        if self.awaiting_pointer.is_some()
            && self.awaiting_pointer != self.arbiter.decision().expanded
        {
            self.awaiting_pointer = None;
            self.arbiter.dock_hover(self.over_dock(), self.now);
        }
        if !matches!(self.arbiter.decision().expanded, Some(Owner::Overflow(_))) {
            self.clear_more();
        }
        let anchor_click = self.arbiter.allows_anchor_click();
        if !anchor_click {
            self.pressed
                .take_if(|p| matches!(p.hit.blob, BlobId::Anchor(_)));
            self.wheel_delta = 0;
            self.density_hover = None;
            self.peek_origin = None;
        }
        self.cache.retain(|k, layout| match &k.owner {
            Owner::Overflow(_) => false,
            Owner::Activity(id) => {
                self.arbiter.activity(id).is_some()
                    && (!matches!(k.form, Form::Expanded(_))
                        || self.arbiter.decision().expanded.as_ref() == Some(&k.owner)
                        || !layout
                            .primitives
                            .iter()
                            .any(|p| matches!(p.paint, Paint::ScrollText(_))))
            }
            Owner::Alert(id) => self.arbiter.alert(id).is_some(),
        });
        if self.arbiter.hidden() || self.dock_bar {
            self.content.pause_scroll(&self.arbiter, self.now);
        }
        if self.concealed() {
            self.pending_scroll = None;
            self.presentations.update(&[]);
            self.departing = None;
            self.last_targets.clear();
            self.collapse_at = None;
            self.hover_at = None;
            self.content.retain_hidden_owners(&self.arbiter);
            for b in &mut self.bodies {
                b.hidden.target = 0.;
                b.wait_shape = None;
                if matches!(b.id, BlobId::Expanded(_)) || b.id.more() {
                    b.presence = Presence::Retiring;
                }
            }
            // A reveal cancelled at dt = 0 has no remaining tick to retire its Expanded.
            if self.bodies.iter().all(|b| b.hidden.is_settled()) {
                self.discard_expansion();
            }
            self.rebuild_frame(0.);
            self.collect_notices();
            return;
        }
        // A fullscreen exception starts from its own anchor, including when two
        // prominent Alerts meet at the same deadline without a visible Hidden frame.
        if self.bodies.iter().any(|b| {
            (matches!(b.id, BlobId::Expanded(_)) || b.id.more())
                && (b.hidden.target == 0.
                    || self.arbiter.hidden() && b.owner != self.arbiter.decision().expanded)
        }) {
            self.discard_expansion();
        }
        let fullscreen = self.arbiter.hidden();
        if fullscreen {
            self.content.fullscreen_alert(self.arbiter.decision());
        }
        let targets = self.targets();
        // 读数和 peek 也使用附着体，按实际目标判定换主，避免无关刷新吞掉正在按下的点击。
        self.pressed.take_if(|p| {
            matches!(p.hit.blob, BlobId::Expanded(_))
                && !targets.iter().any(|t| {
                    t.id == p.hit.blob && Some(&t.segments[0].owner) == p.hit.owner.as_ref()
                })
        });
        if targets == self.last_targets && wheel.is_none() && handoff_at.is_none() {
            self.feedback();
            self.collect_notices();
            return;
        }
        // 只更新隐藏墨迹时沿用原绘制版本；下方仍要同步轨道，翻页或恢复可见时直接显示最新值。
        if wheel.is_none() && handoff_at.is_none() && self.is_settled() {
            for (old, new) in self.last_targets.iter_mut().zip(&targets) {
                if old.id != new.id {
                    continue;
                }
                for (a, b) in old.segments.iter_mut().zip(&new.segments) {
                    if a.owner == b.owner
                        && !Arc::ptr_eq(&a.layout, &b.layout)
                        && self.content.same_visible_ink(&a.layout, &b.layout)
                    {
                        a.layout = b.layout.clone();
                    }
                }
            }
        }
        // Even a prominent Alert breaking fullscreen reveals no Activities.
        self.presentations
            .update(if fullscreen { &[] } else { &targets });
        // Background snapshots stay current through a fullscreen exception,
        // without submitting the two visible Blobs again.
        let visible = |t: &&Target| !fullscreen || t.id.fullscreen_visible();
        let visible_changed = !fullscreen && (wheel.is_some() || handoff_at.is_some())
            || !targets
                .iter()
                .filter(visible)
                .eq(self.last_targets.iter().filter(visible));
        let expansion = |targets: &[Target]| {
            targets
                .iter()
                .find(|t| matches!(t.id, BlobId::Expanded(_)))
                .map(|t| (t.id, t.segments[0].owner.clone()))
        };
        let next_expansion = expansion(&targets);
        if next_expansion != expansion(&self.last_targets) {
            self.departing = next_expansion.and_then(|(id, owner)| {
                let anchor = *id.anchor();
                (matches!(owner, Owner::Activity(_))
                    && targets.iter().any(|t| {
                        t.id == BlobId::Anchor(anchor) && (self.reduced || t.segments.len() > 1)
                    }))
                .then_some(anchor)
            });
            self.collapse_at = None;
        }
        let peek = |targets: &[Target]| {
            targets
                .iter()
                .find(|t| t.id.dock())
                .and_then(|t| t.segments.first())
                .and_then(|p| match &p.owner {
                    Owner::Alert(id) => Some(id.clone()),
                    _ => None,
                })
        };
        let peek = peek(&targets) != peek(&self.last_targets);
        // 应用目标会收窄甚至吸收锚点，须先在触发展开的这一帧命中 Compact。
        let open_page = self.opening_page(&targets, open_at);
        let mut plans = Vec::new();
        for target in &targets {
            let special = if self
                .bodies
                .iter()
                .any(|b| b.merge_into.is_some_and(|a| target.id == BlobId::Anchor(a)))
            {
                Some(Preset::MORPH_MERGE)
            } else if wheel.is_some_and(|a| target.id == BlobId::Anchor(a))
                || peek && target.id.dock()
            {
                Some(Preset::MORPH_RETARGET)
            } else {
                None
            };
            self.apply_target(target, special);
        }
        self.retire_bodies(&targets);
        for target in &targets {
            for p in &target.segments {
                let mut center = p.rect.midpoint();
                let mut blob = target.id;
                if let Some(flying) = self.bodies.iter().find(|b| {
                    b.merge_into.is_some_and(|a| target.id == BlobId::Anchor(a))
                        && b.segments.iter().any(|s| s.owner == p.owner)
                }) {
                    // Ink stays on the returning surface until it is coincident with the slot.
                    blob = flying.id;
                    center.x += target.rect.midpoint().x - flying.geom.x.target;
                    center.y += target.rect.midpoint().y - flying.geom.y.target;
                }
                plans.push(ContentPlan {
                    blob,
                    owner: &p.owner,
                    layout: &p.layout,
                    center,
                    accent: p.accent,
                });
            }
        }
        let reading = self.content.scroll().map(|s| s.bookmark());
        if self.content.sync(
            &plans,
            &self.bodies,
            handoff_at.unwrap_or(self.now),
            self.reduced,
            wheel.or(peek.then_some(Anchor::Dock)).map(BlobId::Anchor),
            open_page,
        ) {
            self.reset_page_input();
        }
        if !fullscreen {
            self.content.resume_scroll(self.dock_bar);
        }
        self.sync_scroll(reading);
        self.last_targets = targets;
        // 先对齐实测空隙变化的簇，再统一建帧。预览即使两侧都无槽也要直接换角。
        let preview = self.taskbar_preview().map(|(id, _)| id);
        for i in 0..self.last_targets.len() {
            let t = &self.last_targets[i];
            if let BlobId::Anchor(anchor @ Anchor::Detached(id)) = t.id
                && (preview == Some(id)
                    || self
                        .body(&t.id)
                        .is_some_and(|b| b.taskbar_slot != t.taskbar_slot))
            {
                self.snap_layout(Some(anchor));
            }
        }
        scene::bridges(&mut self.bodies, self.reduced, 0.);
        self.rebuild_frame(0.);
        self.dirty |= visible_changed;
        self.track_pointer();
        self.feedback();
        self.collect_notices();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concealing_a_zero_delta_reveal_discards_the_expanded_body_before_idle() {
        let bounds = Rect::new(0., 0., 1920., 1080.);
        let viewport = Viewport {
            monitor: bounds,
            work: bounds,
        };
        let mut stage = Stage::new(viewport, false, layout::Monospace);
        let now = Duration::ZERO;
        stage.handle(Input::Hidden(true), now);
        stage.settle_occluded_hidden();
        stage.handle(Input::Hidden(false), now);
        let alert = AlertSnapshot::new(ActivityId::new("test", "banner"), ActivityViews::default());
        stage.handle(Input::Command(HostCommand::Alert(Box::new(alert))), now);
        stage.advance(0., now);
        let id = BlobId::Expanded(Anchor::Dock);
        assert!(stage.body(&id).is_some() && stage.frame().blobs.is_empty());

        stage.handle(Input::Hidden(true), now);
        assert!(stage.is_settled() && stage.next_deadline().is_none());
        assert!(stage.body(&id).is_none());
        assert!(!stage.advance(0., now));
    }
}
