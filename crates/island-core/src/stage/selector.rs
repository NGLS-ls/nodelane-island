use super::*;

// Dock 和正在交接的展开体各占一位。
const MAX_ROWS: usize = scene::MAX_CLUSTER_BLOBS - 2;
const ROW_STEP: f32 = 34. + 6.;
const MORE: Owner = Owner::Overflow(Anchor::Dock);

#[derive(Default)]
pub(super) struct Selector {
    choices: Vec<ActivityId>,
    pub(super) top: usize,
    visible: usize,
    up: bool,
}

impl Selector {
    pub(super) fn rows(&self) -> &[ActivityId] {
        &self.choices[self.top..self.top + self.visible]
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub fn more_open(&self) -> bool {
        self.selector.is_some()
    }

    pub(super) fn more_ready(&self, id: BlobId) -> bool {
        self.body(&id)
            .is_some_and(|body| body.geom.height.value >= 32. && !self.content.more_moving(body))
    }

    pub(super) fn toggle_more(&mut self, point: Option<Point>) {
        if self.more_open() {
            self.close();
        } else if self.arbiter.allows_anchor_click() {
            self.stationary_click = point.map(|p| (BlobId::Anchor(Anchor::Dock), p));
            self.arbiter.open_more(self.now);
            self.selector = Some(Selector::default());
            self.sync(None);
        }
    }

    pub(super) fn clear_more(&mut self) {
        if self.selector.take().is_some() {
            self.pressed = None;
            self.wheel_delta = 0;
            self.collapse_at = None;
            if self.cursor.is_none() {
                self.arbiter.dock_hover(false, self.now);
            }
        }
    }

    pub(super) fn more_rows(&mut self, dock: &Target) -> Option<Vec<Target>> {
        let entry = dock.segments.iter().find(|s| s.owner == MORE)?;
        // 已经归位的按需项也在 Dock 顺序里，只补上尚未唤出的候选。
        let choices: Vec<_> = self
            .arbiter
            .decision()
            .dock
            .iter()
            .filter_map(|owner| {
                let Owner::Activity(id) = owner else {
                    return None;
                };
                (!dock.segments.iter().any(|s| &s.owner == owner)).then_some(id)
            })
            .chain(
                self.arbiter
                    .demand_candidates()
                    .iter()
                    .filter(|id| !self.arbiter.on_demand().contains(id)),
            )
            .cloned()
            .collect();
        let edge = self.dock_position.edge();
        let side = edge.vertical();
        let work = self.viewport.work;
        let cy = dock.rect.midpoint().y + entry.rect.midpoint().y;
        // 侧边第一行与入口等高，其余横向 Compact 向余量较大的一侧依次连接。
        let bottom = if side {
            cy > work.midpoint().y
        } else {
            self.dock_position.bottom()
        };
        let room = if side {
            (cy - work.y).max(work.bottom() - cy) - crate::TOP_MARGIN + 23.
        } else {
            work.height - 2. * crate::TOP_MARGIN - dock.rect.height
        };
        let visible = choices.len().min(MAX_ROWS).min((room / ROW_STEP) as usize);
        if visible == 0 {
            return None;
        }
        let s = self.selector.as_mut()?;
        s.up = bottom;
        if choices != s.choices || visible != s.visible {
            if let Some(first) = s.rows().first()
                && let Some(index) = choices.iter().position(|id| id == first)
            {
                s.top = index;
            }
            s.top = s.top.min(choices.len() - visible);
            s.visible = visible;
            s.choices = choices;
            // 替换或调序后，松手不能落到同一行的新主人。
            self.pressed.take_if(|p| p.hit.blob.more());
            self.wheel_delta = 0;
        }
        // 第零行总是紧邻三点，液桥和朗读顺序不变，只镜像生长方向和翻行提示。
        let has_prev = s.top > 0;
        let has_next = s.top + visible < s.choices.len();
        let origin = if side {
            Rect::new(
                if edge == DockEdge::Left {
                    dock.rect.right() - 1.
                } else {
                    dock.rect.x
                },
                cy - 13.,
                1.,
                26.,
            )
        } else {
            Rect::new(
                dock.rect.midpoint().x + entry.rect.x,
                if bottom {
                    dock.rect.y
                } else {
                    dock.rect.bottom() - 1.
                },
                entry.rect.width,
                1.,
            )
        };
        let mut rows = Vec::with_capacity(visible);
        let step = if bottom { -ROW_STEP } else { ROW_STEP };
        for i in 0..visible {
            let anchor = Anchor::More(i as u8);
            let (mut segments, size) = self.capsule(anchor, self.owners(anchor), None);
            let prev = i == 0 && has_prev;
            let next = i + 1 == visible && has_next;
            let (up, down) = if bottom { (next, prev) } else { (prev, next) };
            if up || down {
                layout::more_hint(
                    Arc::make_mut(&mut segments[0].layout),
                    up,
                    down,
                    &self.measurer,
                );
            }
            // 各行独立对齐三点。靠边时若按最宽行整体内移，窄行会离开入口、断开液桥。
            let mut rect = if side {
                self.viewport
                    .side_rect(dock.rect, cy, size, edge == DockEdge::Left, false)
            } else {
                self.viewport
                    .attached_rect(dock.rect, origin.midpoint().x, size, false)
            };
            rect.y += step * i as f32;
            rows.push(Target {
                id: BlobId::Anchor(anchor),
                taskbar_slot: None,
                segments,
                rect,
                radius: size.height * 0.5,
                origin: Some(origin),
                absorbed: false,
                anchor: false,
                z: (3, i as u64 + 1),
                stroke: None,
            });
        }
        Some(rows)
    }

    pub(super) fn avoid_more(&self, rows: &[Target], targets: &mut [Target]) {
        if self.parks.is_empty() {
            return;
        }
        // 只调整本次绘制目标，收起即回到原 Placement。
        let zone = targets[0].rect.outset(DROP_MARGIN);
        let mut resting: Vec<_> = rows.iter().map(|row| row.rect).collect();
        for t in targets.iter_mut().filter(|t| t.id.detached()) {
            if t.taskbar_slot.is_some() || self.anchor_viewport(*t.id.anchor()) != self.viewport {
                continue;
            }
            let size = Size::new(t.rect.width, t.rect.height);
            if let Some(center) =
                clamp_outside(self.viewport, zone, t.rect.midpoint(), size, &resting)
            {
                t.rect = Rect::around(center, size);
            }
            resting.push(t.rect);
        }
    }

    pub(super) fn scroll_more(&mut self, down: bool) {
        let Some(s) = &mut self.selector else { return };
        let top = if down != s.up {
            (s.top + 1).min(s.choices.len() - s.visible)
        } else {
            s.top.saturating_sub(1)
        };
        if s.top != top {
            s.top = top;
            self.wheel_at = self.now.saturating_add(WHEEL_INTERVAL);
            self.sync(None);
        }
    }

    pub(super) fn navigate_more(&mut self, key: NavigationKey) -> Option<usize> {
        use NavigationKey::*;
        let s = self.selector.as_mut()?;
        let BlobId::Anchor(Anchor::More(row)) = self.navigation.as_ref()?.focus.blob else {
            return None;
        };
        let current = s.top + usize::from(row);
        let last = s.choices.len() - 1;
        let index = match (key, s.up) {
            (Down, false) | (Up, true) | (Right, _) => (current + 1).min(last),
            (Up, false) | (Down, true) | (Left, _) => current.saturating_sub(1),
            (PageDown, false) | (PageUp, true) => (current + s.visible).min(last),
            (PageUp, false) | (PageDown, true) => current.saturating_sub(s.visible),
            (Tab | BackTab, _) => navigation::cycle(Some(current), s.choices.len(), key == BackTab),
            _ => return None,
        };
        let top = s.top.clamp((index + 1).saturating_sub(s.visible), index);
        if s.top != top {
            s.top = top;
            self.sync(None);
        }
        Some(index - top)
    }

    pub(super) fn more_input(&mut self, input: &Input) -> bool {
        match *input {
            Input::CaptureLost
            | Input::CancelInteraction
            | Input::EndNavigation
            | Input::Key(NavigationKey::Escape) => {
                self.exit_interaction();
                self.close();
                true
            }
            Input::Down(p, gesture) => {
                let hit = self.hit_test(p);
                if let Some(h) = &hit
                    && h.blob.more()
                {
                    return h.owner.is_none();
                }
                if !hit.is_some_and(|h| gesture == Gesture::Left && h.owner == Some(MORE)) {
                    self.close();
                }
                false
            }
            Input::Wheel { .. } => {
                if self.pressed.take().is_some() {
                    self.feedback();
                }
                false
            }
            _ => false,
        }
    }
}
