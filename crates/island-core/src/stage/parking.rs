use super::*;

impl<M: TextMeasurer> Stage<M> {
    /// 占位只跟随已提交的位置，不能在拖动预览时重排系统按钮。
    pub fn committed_dock_position(&self) -> DockPosition {
        self.dock_drag
            .as_ref()
            .map_or(self.dock_position, |d| d.original)
    }

    fn taskbar(&self, v: Viewport) -> Option<&Taskbar> {
        self.taskbars.iter().find(|bar| {
            let r = bar.bounds;
            let center = r.midpoint();
            (r.bottom() - v.monitor.bottom()).abs() < 1.
                && (r.y - v.work.bottom()).abs() < 1.
                && v.monitor.contains(center.x, center.y)
        })
    }

    pub(super) fn taskbar_at(
        &self,
        v: Viewport,
        p: Point,
        previous: Option<DockPosition>,
    ) -> Option<DockPosition> {
        // 已测到的矮任务栏也记侧别。UIA 尚未返回时只认足高的保留带，避免误吸到自动隐藏边缘。
        let top = v.work.bottom();
        if p.y < top
            || !v.monitor.contains(p.x, p.y)
            || v.monitor.bottom() - top < Taskbar::MIN_HEIGHT && self.taskbar(v).is_none()
        {
            return None;
        }
        let dx = p.x - v.monitor.midpoint().x;
        Some(match previous {
            Some(side) if dx.abs() <= crate::geometry::SWITCH_MARGIN => side,
            _ if dx < 0. => DockPosition::TaskbarLeft,
            _ => DockPosition::TaskbarRight,
        })
    }

    pub fn taskbar_slot(&self) -> Option<Rect> {
        if !self.dock_position.taskbar() {
            return None;
        }
        self.taskbar(self.anchor_viewport(Anchor::Dock))?
            .slot(self.dock_position)
    }

    pub fn watches_taskbar(&self) -> bool {
        self.dragging_blob() || self.dock_position.taskbar() || self.has_taskbar_groups()
    }

    pub(super) fn taskbar_preview(&self) -> Option<(GroupId, Placement)> {
        let drag = self.drag.as_ref()?;
        Some((drag.id, drag.taskbar?))
    }

    fn has_taskbar_groups(&self) -> bool {
        self.taskbar_preview().is_some()
            || self.placements.iter().any(|(_, g)| {
                g.placement.taskbar && g.members.iter().any(|id| self.arbiter.enabled(id))
            })
    }

    pub(super) fn anchor_taskbar(&self, anchor: Anchor) -> Option<(DockPosition, Rect)> {
        match anchor {
            Anchor::Dock => Some((self.dock_position, self.taskbar_slot()?)),
            Anchor::More(_) => None,
            Anchor::Detached(id) => self.parks.get(&id)?.slot,
        }
    }

    pub fn set_taskbars(&mut self, bars: Vec<Taskbar>) {
        if self.taskbars == bars {
            return;
        }
        let old = self.taskbar_slot();
        self.taskbars = bars;
        let dock_changed = self.taskbar_slot() != old;
        if dock_changed || self.has_taskbar_groups() {
            self.sync_parking();
        }
        if dock_changed {
            // 托盘变宽、按钮增多时必须在本帧避开新控件，不能带着旧宽度弹过去。
            self.snap_to_viewport(Some(Anchor::Dock));
        }
    }

    pub(super) fn has_top_bar(&self, v: Viewport) -> bool {
        self.top_bars.iter().any(|bar| {
            let center = bar.midpoint();
            (bar.y - v.monitor.y).abs() < 1. && v.monitor.contains(center.x, center.y)
        })
    }

    pub(super) fn dock_top(&self, v: Viewport) -> f32 {
        if self.dock_position.edge() == DockEdge::Top && self.has_top_bar(v) {
            v.monitor.y
        } else {
            v.work.y
        }
    }

    pub fn top_bar_slot(&self) -> Option<Rect> {
        if self.dock_position.edge() != DockEdge::Top {
            return None;
        }
        let v = self.anchor_viewport(Anchor::Dock);
        (self.has_top_bar(v) && v.work.y > v.monitor.y).then(|| {
            Rect::new(
                v.monitor.x,
                v.monitor.y,
                v.monitor.width,
                v.work.y - v.monitor.y,
            )
        })
    }

    pub fn set_top_bars(&mut self, bars: Vec<Rect>) {
        if self.top_bars == bars {
            return;
        }
        let was_active = self.dock_position.edge() == DockEdge::Top
            && self.has_top_bar(self.anchor_viewport(Anchor::Dock));
        self.top_bars = bars;
        // 即使预览在另一条边，原屏贴顶也要丢弃旧坐标，避免取消拖动时复用。
        if self.tracked_close_buttons().is_none() {
            self.avoidance = Default::default();
        }
        if self.dock_drag.is_some()
            && let Some(p) = self.cursor
        {
            self.move_dock(p);
        }
        let active = self.dock_position.edge() == DockEdge::Top
            && self.has_top_bar(self.anchor_viewport(Anchor::Dock));
        if active != was_active {
            self.sync_parking();
            self.snap_to_viewport(Some(Anchor::Dock));
        }
    }

    pub(super) fn dock_position_rect(
        &self,
        position: DockPosition,
        viewport: Viewport,
        size: Size,
    ) -> Rect {
        let mut rect = position.rect(viewport, size);
        if position.edge() == DockEdge::Top && self.has_top_bar(viewport) {
            rect.y = viewport.monitor.y;
        }
        rect
    }

    pub(super) fn dock_rect(&self, size: Size) -> Rect {
        let viewport = self.anchor_viewport(Anchor::Dock);
        let Some(slot) = self.taskbar_slot().filter(|r| size.width <= r.width) else {
            if !self.dock_bar
                && self.dock_drag.is_none()
                && let Some(p) = self.avoidance.destination
            {
                return viewport.fit_rect(p.x, p.y, size);
            }
            return self.dock_position_rect(self.dock_position, viewport, size);
        };
        self.dock_position.in_slot(slot, size)
    }

    // Idle 和隐藏时仍按同一侧对齐保底吸附区。
    fn idle_zone(&self) -> Rect {
        let size = if self.dock_position.edge().vertical() {
            Size::new(MIN_COMPACT.height, MIN_COMPACT.width)
        } else {
            MIN_COMPACT
        };
        self.dock_rect(size).outset(DROP_MARGIN)
    }

    // 方向属于每条胶囊；同一屏可以同时存在横排 Dock 和竖排脱离 Blob。
    pub(super) fn edge(&self, anchor: Anchor) -> Option<DockEdge> {
        match anchor {
            Anchor::Dock => Some(self.dock_position.edge()),
            Anchor::More(_) => None,
            Anchor::Detached(id) => match &self.drag {
                Some(d) if d.id == id => d.edge,
                _ => self.saved_group(id)?.placement.edge,
            },
        }
    }

    pub(super) fn vertical(&self, anchor: Anchor) -> bool {
        self.edge(anchor).is_some_and(DockEdge::vertical)
    }

    pub(super) fn monitor_at(&self, p: Point) -> (Option<u32>, Viewport) {
        self.monitors
            .iter()
            .find(|(_, v)| v.monitor.contains(p.x, p.y))
            .map_or((None, self.viewport), |&(id, v)| (Some(id), v))
    }

    pub(super) fn anchor_viewport(&self, anchor: Anchor) -> Viewport {
        let Anchor::Detached(id) = anchor else {
            return self
                .dock_drag
                .as_ref()
                .map_or(self.viewport, |d| d.viewport);
        };
        if let Some(park) = self.parks.get(&id)
            && park.flight == Flight::Drag
        {
            return self.monitor_at(self.cursor.unwrap_or(park.center)).1;
        }
        // 暂时拔屏只改变实际停放点，保留原屏标识，接回后自动恢复。
        let monitor = self.saved_group(id).and_then(|g| g.placement.monitor);
        self.monitors
            .iter()
            .find(|(id, _)| Some(*id) == monitor)
            .or_else(|| self.monitors.first())
            .map_or(self.viewport, |&(_, v)| v)
    }

    pub(super) fn return_to_dock(&mut self, group: GroupId) {
        self.return_groups(|id, _| id == group);
    }

    pub(super) fn return_members(&mut self, members: Vec<ActivityId>) {
        let selected: std::collections::HashSet<_> = members.into_iter().collect();
        // 偏好快照可能落后于拖动合体；新增了未选成员的组留待刷新后再操作。
        self.return_groups(|_, group| group.members.iter().all(|id| selected.contains(id)));
    }

    fn return_groups(&mut self, selected: impl Fn(GroupId, &DetachedGroup) -> bool) {
        let mut members = Vec::new();
        let mut groups = Vec::new();
        for (id, saved) in self.placements.extract_if(.., |(id, g)| selected(*id, g)) {
            groups.push(id);
            members.extend(saved.members);
        }
        if groups.is_empty() {
            return;
        }
        // 仅已记忆的组不参与本次 Dock 排序，也无需重算桌面布局。
        members.retain(|id| self.arbiter.enabled(id));
        if members.is_empty() {
            self.publish_placements();
            return;
        }
        if matches!(&self.arbiter.decision().expanded, Some(Owner::Activity(id)) if members.contains(id))
        {
            self.arbiter.close(self.now);
            self.stationary_click = None;
        }
        // 尚未松手的撕出单元仍在原 Placement 中，归位时连同其临时 Blob 一起接回。
        if let Some(drag) = self
            .drag
            .take_if(|d| d.members.iter().any(|id| members.contains(id)))
            && !groups.contains(&drag.id)
        {
            groups.push(drag.id);
        }
        self.arbiter.insert_in_dock(&members, None);
        for id in groups {
            self.merge_group(id, Anchor::Dock);
        }
        self.update_parking();
        self.publish_placements();
        self.sync(None);
    }

    pub(super) fn merge_group(&mut self, id: GroupId, target: Anchor) {
        // 归位即唤出并重新计时。异屏归位没有合体飞行，按需单元也要在归还前可见。
        if target == Anchor::Dock {
            self.dock_bar = false;
            self.dock_hide_at = None;
        }
        let into_taskbar = self.anchor_taskbar(target).is_some();
        let Some(body) = self.bodies.iter_mut().find(|b| {
            b.id == BlobId::Anchor(Anchor::Detached(id)) && b.presence != Presence::Retiring
        }) else {
            return;
        };
        // 任务栏内直接交接，避免合体轮廓扫过系统按钮；异屏归位在原屏退场。
        let direct = into_taskbar || body.taskbar_slot.is_some();
        if direct
            || target == Anchor::Dock
                && self.monitors.len() > 1
                && !self
                    .viewport
                    .monitor
                    .contains(body.geom.x.value, body.geom.y.value)
        {
            for segment in &body.segments {
                self.content.forget_owner(&segment.owner);
            }
            if direct {
                self.bodies
                    .retain(|b| b.id != BlobId::Anchor(Anchor::Detached(id)));
            }
        } else {
            body.merge_into = Some(target);
        }
    }

    pub(super) fn prune_members(&mut self, mut members: Vec<ActivityId>) {
        // 卸载由宿主核实；处理旧请求时再排除已重新发布的成员（包括关闭的 Channel）。
        members.retain(|id| self.arbiter.activity(id).is_none());
        if self.remove_saved_members(&members) {
            // 整条平移也携带未活跃成员，避免松手时重新写回已清理的记录。
            if let Some(drag) = &mut self.drag {
                drag.members.retain(|id| !members.contains(id));
            }
            self.publish_placements();
        }
    }

    pub(super) fn publish_placements(&mut self) {
        self.events.push(StageEvent::Placements(
            self.placements.iter().map(|(_, g)| g.clone()).collect(),
        ));
    }

    pub(super) fn saved_group(&self, id: GroupId) -> Option<&DetachedGroup> {
        self.placements
            .iter()
            .find_map(|(key, g)| (*key == id).then_some(g))
    }

    pub(super) fn new_group(&mut self) -> GroupId {
        self.order += 1;
        GroupId(self.order)
    }

    pub(super) fn restore_group(&mut self, mut group: DetachedGroup) {
        let mut seen = std::collections::HashSet::new();
        group.members.retain(|id| seen.insert(id.clone()));
        if group.members.is_empty() {
            return;
        }
        let key = self
            .placements
            .iter()
            .find(|(_, p)| p.members == group.members)
            .map(|(k, _)| *k)
            .unwrap_or_else(|| self.new_group());
        self.remove_saved_members(&group.members);
        self.placements.push((key, group));
    }

    pub(super) fn remove_saved_members(&mut self, members: &[ActivityId]) -> bool {
        let mut changed = false;
        self.placements.retain_mut(|(_, group)| {
            let before = group.members.len();
            group.members.retain(|id| !members.contains(id));
            changed |= before != group.members.len();
            !group.members.is_empty()
        });
        changed
    }

    pub(super) fn dock_zone(&self) -> Rect {
        self.body(&BlobId::Anchor(Anchor::Dock))
            .filter(|b| b.owner.is_some() && b.hidden.target > 0.)
            .map_or_else(
                || self.idle_zone(),
                |b| b.contour(self.reduced).rect().outset(DROP_MARGIN),
            )
    }

    pub(super) fn sync_parking(&mut self) {
        self.update_parking();
        self.sync(None);
    }

    pub(super) fn update_parking(&mut self) {
        for park in self.parks.values_mut() {
            park.members.clear();
            park.slot = None;
        }
        if let Some(d) = &self.drag {
            let p = self.parks.get_mut(&d.id).expect("拖动中的胶囊");
            p.members.extend(
                d.members
                    .iter()
                    .filter(|id| self.arbiter.enabled(id))
                    .cloned(),
            );
            if p.members.is_empty() {
                self.drag = None;
            }
        }
        // 原屏原侧预览保留顺位，换侧或新拖入的胶囊排到已停放的分组之后。
        let mut preview = self.taskbar_preview();
        let mut groups = Vec::new();
        for &(key, ref group) in &self.placements {
            if preview == Some((key, group.placement)) {
                groups.extend(preview.take());
                continue;
            }
            let mut active = group
                .members
                .iter()
                .filter(|id| {
                    self.arbiter.enabled(id)
                        && self.drag.as_ref().is_none_or(|d| !d.members.contains(id))
                })
                .peekable();
            if active.peek().is_none() {
                continue;
            }
            let park = self.parks.entry(key).or_insert_with(|| {
                self.order += 1;
                Park {
                    order: self.order,
                    ..Default::default()
                }
            });
            park.members.extend(active.cloned());
            groups.push((key, group.placement));
        }
        groups.extend(preview);
        self.parks.retain(|_, p| !p.members.is_empty());
        self.arbiter
            .set_parked(self.parks.values().flat_map(|p| &p.members));
        self.arbiter.reconcile(self.now);
        self.layout_parks(groups);
        // 单元离席即失去轮换焦点，切回常驻或重新加入原组时按当前顺序显示。
        self.focus.retain(|anchor, member| match anchor {
            Anchor::More(_) => false,
            Anchor::Dock => self
                .arbiter
                .decision()
                .dock
                .contains(&Owner::Activity(member.clone())),
            Anchor::Detached(id) => self
                .parks
                .get(id)
                .is_some_and(|p| p.members.contains(member)),
        });
        self.start_restores();
        self.arbiter.reconcile(self.now);
    }

    fn layout_parks(&mut self, mut groups: Vec<(GroupId, Placement)>) {
        if groups.is_empty() {
            return;
        }
        let dock = self.owners(Anchor::Dock);
        let zone = if dock.is_empty() {
            self.idle_zone()
        } else {
            let (_, size) = self.capsule(Anchor::Dock, dock, None);
            self.dock_rect(size).outset(DROP_MARGIN)
        };
        // 先认领任务栏，再让工作区避让；同侧依次排队，Dock 永远优先。
        groups.sort_by_key(|(_, p)| !p.taskbar);
        let dock_slot = self.taskbar_slot();
        let mut resting = Vec::new();
        let mut changed = Vec::new();
        for (key, placement) in groups {
            let anchor = Anchor::Detached(key);
            let viewport = self.anchor_viewport(anchor);
            let slot = placement.taskbar_side().and_then(|side| {
                let r = self.taskbar(viewport)?.slot(side)?;
                (Some(r) != dock_slot && !self.parks.values().any(|p| p.slot == Some((side, r))))
                    .then_some((side, r))
            });
            self.parks.get_mut(&key).expect("活跃的停放分组").slot = slot;
            let (_, size) = self.capsule(anchor, self.owners(anchor), None);
            let park = self.parks.get_mut(&key).expect("已登记停放分组");
            if let Some((side, r)) = slot {
                park.center = side.in_slot(r, size).midpoint();
            } else {
                let wanted = viewport.parked(placement, size);
                // 仅原位且仍可停放的胶囊继续占位。被挤开的分组每次重排都从原落点重试。
                if park.size != size
                    || park.center.distance(wanted) > crate::SpringLimits::DIP.displacement
                    || clamp_parked(viewport, zone, park.center, size, &resting, placement.edge)
                        != Some(park.center)
                {
                    changed.push((key, viewport, placement, wanted, size));
                    continue;
                }
            }
            park.size = size;
            resting.push(Rect::around(park.center, size));
        }
        for (key, viewport, p, wanted, size) in changed {
            let mut center = clamp_parked(viewport, zone, wanted, size, &resting, p.edge);
            if center.is_none() && p.taskbar {
                // 底边已满则退到工作区；整屏无解也要保留捕获，松手后再归位。
                center = clamp_outside(viewport, zone, wanted, size, &resting);
                if self.drag.as_ref().is_some_and(|d| d.id == key) {
                    center.get_or_insert(wanted);
                }
            }
            if let Some(center) = center {
                let park = self.parks.get_mut(&key).expect("待重排的停放分组");
                park.center = center;
                park.size = size;
                resting.push(Rect::around(center, size));
            } else if let Some(park) = self.parks.remove(&key) {
                for id in park.members {
                    self.arbiter.park(&id, false);
                }
            }
        }
    }

    fn start_restores(&mut self) {
        let mut restoring = self
            .parks
            .values()
            .filter(|p| p.flight == Flight::Restoring)
            .count();
        for (id, _) in &self.placements {
            if restoring >= 4 {
                break;
            }
            if let Some(p) = self
                .parks
                .get_mut(id)
                .filter(|p| p.flight == Flight::Queued)
            {
                p.flight = Flight::Restoring;
                restoring += 1;
            }
        }
    }

    pub(super) fn finish_flights(&mut self) {
        let mut changed = false;
        if let Some(d) = &mut self.drag {
            d.sampled = true;
            if d.minimal
                && self
                    .bodies
                    .iter()
                    .any(|b| b.id == BlobId::Anchor(Anchor::Detached(d.id)) && !b.bridge.connected)
            {
                d.minimal = false;
                changed = true;
            }
        }
        for (&id, p) in &mut self.parks {
            if matches!(p.flight, Flight::Restoring | Flight::Release)
                && self
                    .bodies
                    .iter()
                    .any(|b| b.id == BlobId::Anchor(Anchor::Detached(id)) && b.geom.settled())
            {
                p.flight = Flight::Parked;
                self.order += 1;
                p.order = self.order;
                changed = true;
            }
        }
        let mut handoff = false;
        for i in 0..self.bodies.len() {
            let b = &self.bodies[i];
            if let Some(a) = b.merge_into
                && b.geom.settled()
                && self
                    .body(&BlobId::Anchor(a))
                    .is_none_or(|b| b.geom.settled())
            {
                let b = &mut self.bodies[i];
                b.merge_into = None;
                b.opacity.snap(0.);
                b.bridge_motion = BridgeMotion::Resting;
                handoff = true;
            }
        }
        if changed || handoff {
            self.start_restores();
            self.sync_content(None, handoff.then_some(self.now), None);
        }
    }
}
