use super::*;

struct CapsuleBudget {
    threshold: f32,
    limit: f32,
}

impl SegmentPlan {
    fn length(&self) -> f32 {
        if matches!(self.form, Form::Vertical(_)) {
            self.layout.size.height
        } else {
            self.layout.size.width
        }
    }
}

// 空画布和定宽空文本也会生成图元，不能把单元换成空白热区。
fn visible(layout: &Layout) -> bool {
    layout.primitives.iter().any(|p| {
        p.opacity > 0.
            && p.rect.width > 0.
            && p.rect.height > 0.
            && match &p.paint {
                Paint::Canvas(c) => !c.ops.is_empty(),
                Paint::Text(t) => !t.text.content.trim().is_empty(),
                _ => true,
            }
    })
}

impl<M: TextMeasurer> Stage<M> {
    /// 按主轴顺序返回实时命中框；外轮廓仍由整条 Blob 绘制。
    pub fn segments(&self, blob: &BlobId) -> impl Iterator<Item = Segment<'_>> {
        self.body(blob).into_iter().flat_map(move |b| {
            b.segments.iter().map(move |s| {
                let mut segment = b.segment(s, self.reduced);
                if matches!(s.owner, Owner::Overflow(_)) {
                    // 更多入口只有点组自身变亮，任何模式都不绘制按钮底。
                    segment.surface_alpha = 0.;
                }
                segment
            })
        })
    }

    /// Full motion moves one hover surface between Segments. Reduced motion
    /// changes brightness in place so the pressed surface stays under the pointer.
    pub fn segment_surfaces(&self, blob: &BlobId, mut draw: impl FnMut(Rect, f32)) {
        if self.reduced
            && let Some(b) = self.body(blob)
            && b.surface_alpha.value > 0.
        {
            draw(
                b.contour(self.reduced).rect().outset(-4.),
                b.surface_alpha.value * (b.hidden.value * b.opacity.value).clamp(0., 1.),
            );
        }
        let mut alpha = 0.;
        let mut rect = Rect::default();
        for s in self
            .segments(blob)
            .filter(|s| s.surface_alpha > 0. && s.rect.width.min(s.rect.height) > 0.)
        {
            let r = crate::motion::scaled(s.rect, s.rect.midpoint(), s.scale);
            if self.reduced {
                draw(r, s.surface_alpha);
                continue;
            }
            alpha += s.surface_alpha;
            let weight = s.surface_alpha / alpha;
            rect.x += (r.x - rect.x) * weight;
            rect.y += (r.y - rect.y) * weight;
            rect.width += (r.width - rect.width) * weight;
            rect.height += (r.height - rect.height) * weight;
        }
        if alpha > 0. {
            draw(rect, alpha.min(f32::from(Color::SURFACE_PRESSED.a) / 255.));
        }
    }

    pub fn anchor_for(&self, id: &ActivityId) -> Option<Anchor> {
        if let Some(s) = &self.selector
            && let Some(row) = s.rows().iter().position(|v| v == id)
        {
            return Some(Anchor::More(row as u8));
        }
        self.parks
            .iter()
            .find(|(_, p)| p.members.contains(id))
            .map(|(&key, _)| Anchor::Detached(key))
            .or_else(|| {
                self.arbiter
                    .decision()
                    .dock
                    .contains(&Owner::Activity(id.clone()))
                    .then_some(Anchor::Dock)
            })
    }

    pub(super) fn owners(&self, a: Anchor) -> Vec<Owner> {
        match a {
            Anchor::Dock => self.arbiter.decision().dock.clone(),
            Anchor::More(row) => {
                let s = self.selector.as_ref().expect("更多行只在展开时布局");
                vec![Owner::Activity(s.rows()[usize::from(row)].clone())]
            }
            Anchor::Detached(id) => self
                .parks
                .get(&id)
                .into_iter()
                .flat_map(|p| p.members.iter().cloned().map(Owner::Activity))
                .collect(),
        }
    }

    fn segment_plan(&mut self, owner: Owner, form: Form) -> SegmentPlan {
        let mut plan = SegmentPlan {
            layout: self.layout(&owner, form, None),
            accent: self.accent(&owner),
            owner,
            form,
            rect: Rect::default(),
        };
        let vertical = matches!(form, Form::Vertical(_));
        if vertical && !visible(&plan.layout) {
            self.change_form(&mut plan, Form::Minimal);
        }
        // 从侧边撕出后，断桥前也要保留图标；显式 Minimal 预览仍只看插件提供的内容。
        if plan.form == Form::Minimal && (vertical || self.drag.is_some()) && !visible(&plan.layout)
        {
            self.change_form(&mut plan, Form::Icon);
        }
        plan
    }

    fn change_form(&mut self, p: &mut SegmentPlan, form: Form) {
        p.layout = self.layout(&p.owner, form, None);
        p.form = form;
    }

    fn focus_index(&self, anchor: Anchor, owners: &[Owner], expanded: Option<&Owner>) -> usize {
        let minimal = expanded.is_some_and(|owner| {
            self.segments(&BlobId::Anchor(anchor))
                .any(|s| s.owner == owner && s.kind == SegmentKind::Minimal)
        });
        let hover = self
            .density_hover
            .as_ref()
            .filter(|_| !self.vertical(anchor))
            .filter(|(blob, _)| *blob == BlobId::Anchor(anchor))
            .map(|(_, owner)| owner)
            .filter(|owner| !minimal || Some(*owner) != expanded);
        let demand = (anchor == Anchor::Dock)
            .then(|| self.arbiter.on_demand().last())
            .flatten();
        let focus = demand
            .or_else(|| self.focus.get(&anchor))
            .cloned()
            .map(Owner::Activity);
        // 展开单元由 fold_tail 保留；轮换时仍须把完整单元的位置让给新焦点。
        hover
            .into_iter()
            .chain(focus.as_ref())
            .chain(expanded.filter(|_| !minimal))
            .find_map(|o| owners.iter().position(|v| v == o))
            .unwrap_or_else(|| {
                (0..owners.len())
                    .max_by_key(|&i| (self.arbiter.priority(&owners[i]), std::cmp::Reverse(i)))
                    .expect("nonempty capsule")
            })
    }

    /// Rects are local to the capsule center. Pure translation never relays out the ink.
    pub(super) fn capsule(
        &mut self,
        anchor: Anchor,
        mut owners: Vec<Owner>,
        expanded: Option<(&Owner, ExpandedSize)>,
    ) -> (Vec<SegmentPlan>, Size) {
        let viewport = self.anchor_viewport(anchor);
        let work = viewport.work;
        let edge = self.edge(anchor);
        let side = edge.is_some_and(DockEdge::vertical);
        let (span, limit) = if side {
            // 侧边 peek 单独附着，不挤走常驻单元；右上角给标题栏按钮留位。
            owners.retain(|o| !matches!(o, Owner::Alert(_)));
            let top = if edge == Some(DockEdge::Right) {
                crate::geometry::TITLE_HEIGHT
            } else {
                crate::TOP_MARGIN
            };
            (
                work.height,
                (work.height - top - crate::TOP_MARGIN).max(52.),
            )
        } else if let Some((_, slot)) = self.anchor_taskbar(anchor) {
            (work.width, slot.width)
        } else if matches!(anchor, Anchor::Detached(_)) && edge != Some(DockEdge::Top) {
            (work.width, viewport.detached_limit())
        } else {
            (work.width, viewport.dock_limit())
        };
        let threshold = self
            .minimal_threshold
            .percent()
            .map_or(limit, |p| limit.min(span * f32::from(p) / 100.));
        let budget = CapsuleBudget { threshold, limit };
        // 三点紧跟按需项；展开正文时移除入口，避免妨碍锚点吸收。
        let selector = if anchor == Anchor::Dock
            && self.arbiter.allows_anchor_click()
            && self.arbiter.demand_candidates().len() > self.arbiter.on_demand().len()
            && let Some(id) = self.arbiter.on_demand().last()
            && !matches!(expanded, Some((Owner::Activity(owner), _)) if owner == id)
        {
            owners
                .iter()
                .position(|o| matches!(o, Owner::Activity(a) if a == id))
        } else {
            None
        };
        // 撕出的单元在断桥前保留原 Minimal，换向也不提前撑开。
        let minimal = self.preview == Some(Presentation::Minimal)
            || self
                .drag
                .as_ref()
                .is_some_and(|d| anchor == Anchor::Detached(d.id) && d.minimal);
        if !side && owners.len() == 1 {
            self.single_compact(
                owners.pop().expect("单个单元"),
                expanded,
                budget.limit,
                selector.map(|_| anchor),
                minimal,
            )
        } else {
            let peek = self.peek_origin.filter(|_| {
                !side
                    && expanded.is_none()
                    && self
                        .density_hover
                        .as_ref()
                        .is_some_and(|(id, _)| *id == BlobId::Anchor(anchor))
            });
            let mut plans = Vec::with_capacity(owners.len() + usize::from(selector.is_some()));
            let mut pointed = None;
            if !owners.is_empty() {
                let opened = expanded.map(|(o, _)| o);
                let mut focus = self.focus_index(anchor, &owners, opened);
                pointed = peek.map(|origin| (origin, owners[focus].clone()));
                let count = owners.len();
                for (i, owner) in owners.into_iter().enumerate() {
                    let form = if minimal {
                        Form::Minimal
                    } else if side {
                        Form::vertical(budget.limit - 8.)
                    } else {
                        Form::segment(i == 0, i + 1 == count && selector != Some(i), budget.limit)
                    };
                    plans.push(self.segment_plan(owner, form));
                    if selector == Some(i) {
                        plans.push(self.segment_plan(Owner::Overflow(anchor), Form::Selector));
                        focus += usize::from(i < focus);
                    }
                }
                if plans.len() > 1 {
                    self.fit_segments(anchor, &mut plans, focus, &budget, peek.is_some(), opened);
                }
            }
            if side {
                return self.vertical_capsule(plans, expanded);
            }
            self.horizontal_capsule(plans, expanded, pointed, budget.limit)
        }
    }

    fn vertical_capsule(
        &mut self,
        mut plans: Vec<SegmentPlan>,
        expanded: Option<(&Owner, ExpandedSize)>,
    ) -> (Vec<SegmentPlan>, Size) {
        if plans.is_empty() {
            return (plans, Size::new(IDLE_SIZE.height, IDLE_SIZE.width));
        }
        let length = capsule_length(&plans);
        let mut y = 4. - length * 0.5;
        for p in &mut plans {
            let h = p.layout.size.height;
            p.rect = Rect::new(-13., y, 26., h);
            y += h + 4.;
            // 按完整单元保留热区，迁移同 Key 的墨迹不带动上下邻居。
            if let Some((owner, tier)) = expanded
                && &p.owner == owner
            {
                p.layout = self.layout(owner, p.form, Some(tier));
            }
        }
        // 单个 Minimal 也保留竖向胶囊的轮廓。
        (plans, Size::new(MIN_COMPACT.height, length.max(52.)))
    }

    fn single_compact(
        &mut self,
        owner: Owner,
        expanded: Option<(&Owner, ExpandedSize)>,
        budget: f32,
        selector: Option<Anchor>,
        minimal: bool,
    ) -> (Vec<SegmentPlan>, Size) {
        let entry = selector.map(|a| self.segment_plan(Owner::Overflow(a), Form::Selector));
        let form = if minimal {
            Form::Minimal
        } else {
            // 单项仍用原 Compact 留白；先给尾部入口留位，再截断正文。
            let extra = entry.as_ref().map_or(0., |e| e.layout.size.width + 4.);
            Form::compact(CompactKind::Single, budget.min(320.) - extra)
        };
        let mut p = self.segment_plan(owner, form);
        if let Some((_, tier)) = expanded {
            p.layout = self.layout(&p.owner, p.form, Some(tier));
        }
        let size = p.layout.size;
        if let Some(mut entry) = entry {
            let width = size.width + 4. + entry.layout.size.width;
            // 正文与入口的热区同高，两侧端盖各留 4 DIP，正文内容仍按单项居中。
            p.rect = Rect::new(4. - width * 0.5, -13., size.width - 8., 26.);
            entry.rect = Rect::new(p.rect.right() + 4., -13., entry.layout.size.width, 26.);
            return (vec![p, entry], Size::new(width, MIN_COMPACT.height));
        }
        p.rect = Rect::around(Point::default(), size);
        // 预览只展示一个同舱单元，仍保留胶囊两侧各 4 DIP 的外缘。
        let capsule = if self.preview == Some(Presentation::Minimal) {
            Size::new(size.width + 8., MIN_COMPACT.height)
        } else {
            size
        };
        (vec![p], capsule)
    }

    fn horizontal_capsule(
        &mut self,
        mut plans: Vec<SegmentPlan>,
        expanded: Option<(&Owner, ExpandedSize)>,
        peek: Option<(PeekOrigin, Owner)>,
        budget: f32,
    ) -> (Vec<SegmentPlan>, Size) {
        if plans.is_empty() {
            return (plans, IDLE_SIZE);
        }
        // Density comes from the intact capsule. Optical padding comes from the
        // visible ends after the opened Segment has given up its migrated ink.
        if let Some((owner, tier)) = expanded
            && let Some(p) = plans.iter_mut().find(|p| p.owner == *owner)
        {
            self.omit_migrated(p, tier);
        }
        let first = plans.iter().position(|p| p.layout.size.width > 0.);
        let last = plans.iter().rposition(|p| p.layout.size.width > 0.);
        for (i, p) in plans.iter_mut().enumerate() {
            if let Form::Compact(_, limit) = p.form
                && p.layout.size.width > 0.
            {
                let form = Form::segment(Some(i) == first, Some(i) == last, f32::from_bits(limit));
                if form != p.form {
                    self.change_form(p, form);
                    if let Some((owner, tier)) = expanded
                        && p.owner == *owner
                    {
                        self.omit_migrated(p, tier);
                    }
                }
            }
        }
        let natural = capsule_length(&plans);
        let width = peek
            .as_ref()
            .map_or(natural, |(origin, _)| natural.max(origin.width.min(budget)));
        let slack = width - natural;
        let mut x = 4. - width * 0.5;
        let mut visible = false;
        for (i, p) in plans.iter_mut().enumerate() {
            let w = p.layout.size.width;
            if w == 0. {
                let seam = x + if visible && last.is_some_and(|last| i < last) {
                    2.
                } else {
                    0.
                };
                p.rect = Rect::new(seam, -13., 0., 26.);
                continue;
            }
            if visible {
                x += 4.;
            }
            visible = true;
            if let Some((origin, pointed)) = &peek
                && &p.owner == pointed
            {
                // Keep the old Minimal interval inside the tight hover surface.
                // Any surplus left by its neighbours stays black, outside the slot.
                let left = if first == Some(i) {
                    0.
                } else if last == Some(i) {
                    slack
                } else {
                    (origin.center_x - w * 0.5 - x).clamp(0., slack)
                };
                p.rect = Rect::new(x + left, -13., w, 26.);
                x += slack + w;
            } else {
                p.rect = Rect::new(x, -13., w, 26.);
                x += w;
            }
        }
        (plans, Size::new(width, MIN_COMPACT.height))
    }

    fn omit_migrated(&mut self, p: &mut SegmentPlan, tier: ExpandedSize) {
        p.layout = self.layout(&p.owner, p.form, Some(tier));
        if p.form == Form::Minimal && !p.layout.has_elements() {
            Arc::make_mut(&mut p.layout).size.width = 0.;
        }
    }

    fn shrink_segment(&mut self, plan: &mut SegmentPlan) -> f32 {
        if plan.length() <= 26. {
            return 0.;
        }
        let minimal = self.layout(&plan.owner, Form::Minimal, None);
        if !visible(&minimal) {
            return 0.;
        }
        let saved = plan.length() - minimal.size.width;
        plan.layout = minimal;
        plan.form = Form::Minimal;
        saved
    }

    fn fit_segments(
        &mut self,
        anchor: Anchor,
        plans: &mut Vec<SegmentPlan>,
        focus: usize,
        budget: &CapsuleBudget,
        peeking: bool,
        expanded: Option<&Owner>,
    ) {
        let mut width = capsule_length(plans);
        if width <= budget.threshold {
            return;
        }
        let mut order: Vec<_> = (0..plans.len())
            .filter(|&i| i != focus && matches!(plans[i].owner, Owner::Activity(_)))
            .collect();
        order.sort_unstable_by_key(|&i| {
            (self.arbiter.priority(&plans[i].owner), std::cmp::Reverse(i))
        });
        if peeking {
            for &i in &order {
                let p = &mut plans[i];
                if self.body(&BlobId::Anchor(anchor)).is_some_and(|b| {
                    b.segments
                        .iter()
                        .any(|s| s.owner == p.owner && s.kind == SegmentKind::Minimal)
                }) {
                    width -= self.shrink_segment(p);
                }
            }
        }
        for i in order {
            if width <= budget.threshold {
                break;
            }
            width -= self.shrink_segment(&mut plans[i]);
        }
        // 用户只指定何时开始精简，真正超出可用长度才把队尾移入更多。
        if width > budget.limit {
            self.fold_tail(anchor, plans, focus, width, budget.limit, expanded);
        }
    }

    fn fold_tail(
        &mut self,
        anchor: Anchor,
        plans: &mut Vec<SegmentPlan>,
        focus: usize,
        mut width: f32,
        budget: f32,
        expanded: Option<&Owner>,
    ) {
        let protected = plans[focus].owner.clone();
        let temporary = self
            .arbiter
            .on_demand()
            .last()
            .cloned()
            .map(Owner::Activity);
        let removable = |p: &SegmentPlan| {
            // 悬停其他 Minimal 时按需项可以收窄，但始终保留它的独立命中区。
            p.owner != protected
                && Some(&p.owner) != expanded
                && Some(&p.owner) != temporary.as_ref()
                && matches!(p.owner, Owner::Activity(_))
        };
        if let Some(i) = plans.iter().position(|p| p.form == Form::Selector) {
            let extra = plans[i].layout.size.width + 4.;
            let body = &mut plans[i - 1];
            let room = body.length() - (width - budget);
            if width - extra <= budget && room >= 26. && matches!(body.form, Form::Compact(..)) {
                // 原来无需折叠时先截断正文，始终给更多入口留足宽度。
                self.change_form(body, Form::segment(i == 1, false, room));
                return;
            }
            let entry = plans.remove(i);
            width -= extra;
            if !plans.iter().any(removable) {
                // 仅剩不可折叠的单元（如 peek 和当前项），在入口以外平分空间。
                self.share_length(plans, budget - extra, false);
                plans.insert(i, entry);
                return;
            }
            // 已有折叠时只保留右端三点，移出的入口和待命项不计入折叠数。
        }
        let mut end = plans.len();
        let mut count = 0;
        while let Some(i) = plans[..end].iter().rposition(removable) {
            let removed = plans.remove(i);
            width -= removed.length() + 4.;
            end = i;
            count += 1;
            // 右端留给三点，最后一个正文不再占用端盖。
            let last = plans.len() - 1;
            for i in [Some(0), (last != 0).then_some(last)].into_iter().flatten() {
                let p = &mut plans[i];
                let form = Form::segment(i == 0, false, budget);
                if matches!(p.form, Form::Compact(..)) && p.form != form {
                    width -= p.layout.size.width;
                    self.change_form(p, form);
                    width += p.layout.size.width;
                }
            }
            if width + self.more.size.width + 4. <= budget {
                break;
            }
        }
        let entry =
            (count > 0).then(|| self.segment_plan(Owner::Overflow(anchor), Form::Overflow(count)));
        let extra = entry.as_ref().map_or(0., |p| p.layout.size.width + 4.);
        if width + extra > budget {
            self.share_length(plans, budget - extra, count == 0);
        }
        plans.extend(entry);
    }

    fn share_length(&mut self, plans: &mut [SegmentPlan], budget: f32, last_at_edge: bool) {
        let n = plans.len();
        let minimal = plans
            .iter()
            .filter(|p| matches!(p.form, Form::Minimal | Form::Icon))
            .count();
        if n > minimal {
            // 焦点和已展开单元都不能折叠；扣除固定热区和间距后，按主轴重排剩余内容。
            let share = (budget - 4. - 4. * n as f32 - 26. * minimal as f32) / (n - minimal) as f32;
            for (i, p) in plans.iter_mut().enumerate() {
                let form = match p.form {
                    Form::Compact(..) => Form::segment(i == 0, i + 1 == n && last_at_edge, share),
                    Form::Vertical(_) => Form::vertical(share),
                    _ => continue,
                };
                self.change_form(p, form);
            }
        }
    }

    /// 侧边读数和用户展开体都需要在离开输入窗后继续跟踪指针。peek 仍按自身期限结束。
    pub fn reading_owner(&self) -> Option<&Owner> {
        self.arbiter.decision().expanded.as_ref().or_else(|| {
            let (blob, owner) = self.density_hover.as_ref()?;
            self.last_targets
                .iter()
                .find(|t| t.id == BlobId::Expanded(*blob.anchor()) && &t.segments[0].owner == owner)
                .map(|_| owner)
        })
    }

    fn crossing_readout(&self) -> bool {
        let (Some(p), Some((blob, owner))) = (self.cursor, &self.density_hover) else {
            return false;
        };
        let Some(card) = self
            .body(&BlobId::Expanded(*blob.anchor()))
            .filter(|b| b.presence == Presence::Live && b.owner.as_ref() == Some(owner))
        else {
            return false;
        };
        // 只保护原单元至读数之间的通道，包含 4 DIP 内沿及降低动态时没有液桥的空隙。
        self.segments(blob).any(|s| {
            let x = s.rect.midpoint().x;
            let end = card.geom.center().x;
            s.owner == owner
                && (x.min(end)..=x.max(end)).contains(&p.x)
                && (s.rect.y..=s.rect.bottom()).contains(&p.y)
        })
    }

    pub(super) fn update_density(&mut self, allow_preview: bool) {
        if self.menu_open() || self.more_open() {
            return;
        }
        // 指针经过液桥进入横向读数时维持原单元，不来回收展。
        if self.arbiter.decision().expanded.is_none()
            && !self.capturing()
            && (self
                .hover
                .as_ref()
                .is_some_and(|h| matches!(h.blob, BlobId::Expanded(_)))
                || self.crossing_readout())
        {
            return;
        }
        let new = self
            .hover
            .as_ref()
            .filter(|h| {
                self.hover_at.is_none()
                    // 防抖到期或窗口区域变化产生的同坐标移动，不能把轮换焦点抢回去。
                    && !self.stationary_wheel
                    && !self.dragging_blob()
                    && self.arbiter.allows_anchor_click()
                    && self.stationary_click.is_none_or(|(id, _)| id != h.blob)
                    && !matches!(h.owner, Some(Owner::Overflow(_)))
                    && matches!(h.blob, BlobId::Anchor(_))
            })
            .and_then(|h| h.owner.as_ref().map(|o| (h.blob, o.clone())));
        if new != self.density_hover || allow_preview && self.peek_origin.is_none() {
            let peek = new.as_ref().and_then(|(id, owner)| {
                let b = self.body(id)?;
                let s = b
                    .segments
                    .iter()
                    .find(|s| s.owner == *owner && s.kind == SegmentKind::Minimal)?;
                Some(PeekOrigin {
                    width: b.geom.width.value,
                    center_x: s.geom.x.value,
                })
            });
            // 尚未停稳时只移动浅底，保留原单元的位置，避免舒展先把目标推离指针。
            if peek.is_some() && !allow_preview {
                return;
            }
            self.peek_origin = peek;
            self.density_hover = new;
            if !self.placements.is_empty() {
                self.update_parking();
            }
            self.sync(None);
        }
    }

    pub(super) fn rotate(&mut self, anchor: Anchor, reverse: bool) {
        let overflow = self
            .segments(&BlobId::Anchor(anchor))
            .any(|s| matches!(s.kind, SegmentKind::Overflow(_)));
        let mut residents = Vec::new();
        let mut current = None;
        if overflow {
            let owners = self.owners(anchor);
            let focus = self.focus_index(anchor, &owners, None);
            if let Owner::Activity(id) = &owners[focus] {
                current = Some(id.clone());
            }
            residents.extend(owners.into_iter().filter_map(|o| match o {
                Owner::Activity(id)
                    if anchor != Anchor::Dock || !self.arbiter.on_demand().contains(&id) =>
                {
                    Some(id)
                }
                _ => None,
            }));
        }
        let Some(seat) =
            self.arbiter
                .select_seat(anchor, residents, current.as_ref(), reverse, self.now)
        else {
            return;
        };
        self.wheel_at = self.now.saturating_add(WHEEL_INTERVAL);
        if !self.reduced
            && let Some(b) = self.body_mut(&BlobId::Anchor(anchor))
        {
            b.nudge.target = if reverse { -6. } else { 6. };
        }
        self.focus_seat(anchor, seat);
        self.sync(Some(anchor));
    }

    pub(super) fn focus_seat(&mut self, anchor: Anchor, seat: WheelSeat) {
        self.stationary_wheel = true;
        self.density_hover = None;
        self.peek_origin = None;
        match seat {
            // 临时单元的焦点随 Arbiter 归还，不能在切回常驻后复活。
            WheelSeat::Activity(id) if !self.arbiter.on_demand().contains(&id) => {
                self.focus.insert(anchor, id);
            }
            _ => {
                self.focus.remove(&anchor);
            }
        }
        if !self.placements.is_empty() {
            self.update_parking();
        }
    }
}

fn capsule_length(plans: &[SegmentPlan]) -> f32 {
    4. + plans
        .iter()
        .map(SegmentPlan::length)
        .filter(|w| *w > 0.)
        .map(|w| w + 4.)
        .sum::<f32>()
}

impl Form {
    pub(super) fn segment_kind(self) -> SegmentKind {
        match self {
            Self::Compact(..) | Self::Vertical(_) => SegmentKind::Compact,
            Self::Minimal | Self::Icon => SegmentKind::Minimal,
            Self::Overflow(n) => SegmentKind::Overflow(n),
            Self::Selector => SegmentKind::Selector,
            Self::Expanded(_) => unreachable!("only anchors have Segments"),
        }
    }
    fn segment(first: bool, last: bool, limit: f32) -> Self {
        Self::compact(CompactKind::Segment { first, last }, limit)
    }

    fn vertical(limit: f32) -> Self {
        Self::Vertical(limit.clamp(26., 132.).to_bits())
    }

    pub(super) fn compact(kind: CompactKind, limit: f32) -> Self {
        Self::Compact(kind, limit.to_bits())
    }
}
