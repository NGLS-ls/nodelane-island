use super::*;

pub(super) fn place(viewport: Viewport, origin: Point, size: Size) -> Rect {
    // 先为 XL 预留空间，异步内容从 S 换到 XL 也不能跨过指针翻面。
    let below = viewport.work.bottom() - origin.y;
    let above = below
        < ExpandedSize::Xl.dimensions(viewport.monitor.width).1 + 12. + crate::TOP_MARGIN
        && below < origin.y - viewport.work.y;
    let y = if above {
        origin.y - 12. - size.height
    } else {
        origin.y + 12.
    };
    viewport.fit_rect(origin.x - size.width * 0.5, y, size)
}

impl<M: TextMeasurer> Stage<M> {
    /// 主窗口提供本次发布的身份，窗口层只在身份改变时采样指针。
    pub fn transient(&self) -> Option<&ActivityId> {
        self.arbiter.transient.as_ref().map(|t| &t.id)
    }

    pub fn is_transient(&self) -> bool {
        self.pin.is_some()
    }

    pub fn dismiss_transient(&mut self, now: Duration) {
        if self.transient().is_some() {
            self.now = self.now.max(now);
            self.arbiter.end_transient();
            self.arbiter.reconcile(self.now);
            self.sync(None);
        }
    }

    /// 独立窗口只承载这一次发布。原始指针点按岛在该屏上的当前缩放比例换算。
    /// 交互和更新在同一 UI 线程合并，返回 false 后仅需推进退场动画。
    pub fn sync_transient(&mut self, child: &mut Self, origin: Point, now: Duration) -> bool {
        self.expire_scene(now);
        if let Some((id, _)) = &child.pin {
            if self.transient() != Some(id) {
                child.retire_transient(now);
                return false;
            }
            if child.arbiter.decision().dock.is_empty() {
                self.dismiss_transient(now);
                return false;
            }
        }
        let Some(active) = &mut self.arbiter.transient else {
            return false;
        };
        child.set_reduced_motion(self.reduced, now);
        let moved = if let Some((_, point)) = &mut child.pin {
            std::mem::replace(point, origin) != origin
        } else {
            // 初次发布从指针旁长出，不能从新 Stage 的顶部 Idle 飞来。
            child.bodies.clear();
            child.last_targets.clear();
            child.pin = Some((active.id.clone(), origin));
            false
        };
        if let Some(snapshot) = active.pending.take() {
            child.handle(Input::Command(HostCommand::Upsert(snapshot)), now);
        } else if moved {
            child.sync(None);
        }
        // 同一次发布的物理点固定，DIP 改变只表示坐标系变化，不能从旧位置飞过来。
        if moved {
            child.snap_to_viewport(None);
        }
        child.sync_canvas_hover();
        if !active.expanded && child.arbiter.decision().expanded.is_some() {
            active.expanded = true;
            self.events
                .push(StageEvent::TransientExpanded(active.id.clone()));
            self.arbiter.reconcile(self.now);
            self.sync(None);
        }
        // 渠道和代次只由主窗口判定。子窗口不发布常驻呈现、停放记录或诊断。
        self.events.extend(child.drain_events().filter(|e| {
            matches!(
                e,
                StageEvent::Click { .. }
                    | StageEvent::ButtonHold { .. }
                    | StageEvent::SliderCommit { .. }
                    | StageEvent::PageChanged(_)
                    | StageEvent::CanvasHover(_)
            )
        }));
        true
    }

    fn retire_transient(&mut self, now: Duration) {
        if let Some(Owner::Activity(id)) = self.arbiter.decision().dock.first().cloned() {
            self.handle(Input::CaptureLost, now);
            self.handle(Input::Command(HostCommand::End(id)), now);
        }
    }

    pub(super) fn transient_input(&mut self, input: &Input) -> bool {
        let dismiss = matches!(
            input,
            Input::OutsideDown | Input::CancelInteraction | Input::Key(NavigationKey::Escape)
        );
        if self.is_transient() {
            if dismiss || matches!(input, Input::Down(p, _) if self.frame.hit(*p).is_none()) {
                self.retire_transient(self.now);
                return true;
            }
            return matches!(input, Input::Down(_, Gesture::Right | Gesture::AltLeft))
                || matches!(input, Input::Wheel { .. })
                    && self.arbiter.decision().expanded.is_none();
        }
        if let Input::Command(HostCommand::Transient(snapshot)) = input
            && (self.menu_open() || self.navigating() || self.pointer_captured())
        {
            self.events
                .push(StageEvent::TransientEnded(snapshot.id.clone()));
            return true;
        }
        if let Some(active) = &self.arbiter.transient
            && (dismiss || matches!(input, Input::BeginNavigation | Input::Down(..)))
        {
            // 关闭临时展开后恢复的 banner 不能被同一次外点顺带关闭。
            let consume = active.expanded && dismiss;
            self.dismiss_transient(self.now);
            return consume;
        }
        false
    }

    pub(super) fn transient_targets(&mut self, origin: Point) -> Vec<Target> {
        let Some(Owner::Activity(id)) = self.arbiter.decision().dock.first() else {
            return Vec::new();
        };
        let owner = Owner::Activity(id.clone());
        let form = Form::compact(
            CompactKind::Segment {
                first: true,
                last: true,
            },
            (self.viewport.work.width - 24.).max(0.),
        );
        let compact = self.layout(&owner, form, None);
        let capsule = Size::new(compact.size.width + 8., 34.);
        let start = place(self.viewport, origin, capsule);
        let (id, form, layout, rect, radius) =
            if let Some(Owner::Activity(id)) = &self.arbiter.decision().expanded {
                let tier = self
                    .arbiter
                    .activity(id)
                    .expect("临时岛有对应的快照")
                    .views
                    .expanded
                    .size;
                let form = Form::Expanded(tier);
                let card = self.layout(&owner, form, None);
                let (rect, radius) = (place(self.viewport, origin, card.size), card.radius);
                (BlobId::Expanded(Anchor::Dock), form, card, rect, radius)
            } else {
                (
                    BlobId::Anchor(Anchor::Dock),
                    form,
                    compact,
                    start,
                    start.height * 0.5,
                )
            };
        vec![Target {
            taskbar_slot: None,
            id,
            radius,
            rect,
            origin: Some(start),
            segments: vec![SegmentPlan {
                form,
                accent: self.accent(&owner),
                owner,
                rect: Rect::around(Point::default(), layout.size),
                layout,
            }],
            absorbed: false,
            anchor: false,
            z: (u8::from(!id.dock()), 0),
            stroke: None,
        }]
    }
}
