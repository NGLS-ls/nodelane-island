use super::*;
use crate::{
    geometry::Contour,
    scene::FocusRing,
    spring::{Limits, Spring},
    view::Button,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationKey {
    Tab,
    BackTab,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Space,
    Escape,
    Preferences,
    ContextMenu,
}

pub(super) struct Navigation {
    pub(super) focus: Hit,
    pub(super) anchor_button: Option<Button>,
    opacity: Spring,
}

impl Navigation {
    pub(super) fn advance(&mut self, dt: f32, reduced: bool) {
        self.opacity.advance(
            dt,
            if reduced {
                Preset::REDUCED_MICRO
            } else {
                Preset::FOCUS
            },
            Limits::NORMALIZED,
        );
    }

    pub(super) fn settled(&self) -> bool {
        self.opacity.is_settled()
    }
}

pub(super) fn cycle(current: Option<usize>, count: usize, reverse: bool) -> usize {
    if reverse {
        current.unwrap_or(0).checked_sub(1).unwrap_or(count - 1)
    } else {
        current.map_or(0, |i| (i + 1) % count)
    }
}

impl<M: TextMeasurer> Stage<M> {
    pub fn navigating(&self) -> bool {
        self.navigation.is_some() || self.editor.is_some()
    }

    pub fn focus_ring(&self) -> Option<FocusRing> {
        let nav = self.navigation.as_ref()?;
        let (target, outline_of) = self.focus_contour(&nav.focus, true)?;
        let width = 2.;
        let centerline = 2. + width * 0.5;
        Some(FocusRing {
            contour: Contour::new(
                target.rect().outset(centerline),
                target.blob.radius + centerline,
                target.blob.exponent,
            ),
            outline_of,
            width,
            opacity: nav.opacity.value,
        })
    }

    pub(super) fn focus_contour(
        &self,
        hit: &Hit,
        allow_pending: bool,
    ) -> Option<(Contour, Option<BlobId>)> {
        let body = self.body(&hit.blob)?;
        if let Some((node, path)) = hit.control() {
            let mut visible = None;
            self.content.draw(body, self.reduced, |cmd| {
                if cmd.node == node
                    && cmd.path == path
                    && Some(cmd.owner) == hit.owner.as_ref()
                    && cmd.paint.interactive()
                {
                    // 同一开关原地淡换时沿用旧轮廓，保持焦点环连续；旧墨迹不能接收键盘操作。
                    let fading = allow_pending
                        && self.reduced
                        && visible.is_none()
                        && matches!((hit.toggle, cmd.paint.toggle_request()), (Some(a), Some(b)) if a != b);
                    if !cmd.interactive && !fading {
                        return;
                    }
                    let (rect, radius) = cmd.paint.control_bounds(cmd.rect, cmd.radius);
                    visible = Some(Contour::new(rect, radius, 2.));
                }
            });
            if let Some(contour) = visible {
                // 激活、调值和长按到期均复核本帧的最上层命中，不能穿过刚换入的遮挡。
                if !allow_pending && self.hit_test(contour.center).as_ref() != Some(hit) {
                    return None;
                }
                return Some((contour, None));
            }
            // 目标布局只能预定位焦点环；开关可能正在换 Key，须等待当前墨迹可交互。
            if !allow_pending || hit.toggle.is_some() {
                return None;
            }
            let layout = &self
                .last_targets
                .iter()
                .find(|t| t.id == hit.blob)?
                .segments
                .first()?
                .layout;
            let button = layout
                .primitives
                .iter()
                .find(|p| &p.id == node && p.paint.interactive() && self.content.current_page(p))?;
            if button.page.is_some() {
                // 页内容还没到位时不能把焦点环画在上一页的操作上。
                return None;
            }
            let (center, sx, sy) = body.transform(self.reduced);
            let rect = Rect::new(
                center.x + (button.rect.x - layout.size.width * 0.5) * sx,
                center.y + (button.rect.y - layout.size.height * 0.5) * sy,
                button.rect.width * sx,
                button.rect.height * sy,
            );
            let (rect, radius) = button.paint.control_bounds(rect, button.radius * sy);
            return Some((Contour::new(rect, radius, 2.), None));
        }
        if let BlobId::Anchor(anchor) = hit.blob {
            let segment = self
                .segments(&hit.blob)
                .find(|s| Some(s.owner) == hit.owner.as_ref());
            if (body.presence == Presence::Absorbed
                || segment.is_some_and(|s| s.rect.width.min(s.rect.height) <= 0.))
                && let Some(expanded) = self.body(&BlobId::Expanded(anchor))
                && expanded.owner == hit.owner
            {
                return Some((expanded.contour(self.reduced), Some(expanded.id)));
            }
            if body.segments.len() > 1
                && let Some(segment) = segment
            {
                let rect =
                    crate::motion::scaled(segment.rect, segment.rect.midpoint(), segment.scale);
                return Some((Contour::new(rect, rect.capsule_radius(), 2.), None));
            }
        }
        Some((body.contour(self.reduced), Some(body.id)))
    }

    /// Built only on input or a new layout, in layout order (never paint/Z order).
    fn navigation_targets(&self) -> Vec<Hit> {
        let mut targets = Vec::new();
        let mut empty = None;
        if let Some(t) = self
            .last_targets
            .iter()
            .find(|t| matches!(t.id, BlobId::Expanded(_)))
        {
            let slot = &t.segments[0];
            let hit = Hit {
                blob: t.id,
                owner: Some(slot.owner.clone()),
                button: None,
                toggle: None,
                slider: None,
                blocked: false,
            };
            let items = &slot.layout.primitives;
            targets.extend(
                items
                    .iter()
                    .enumerate()
                    .filter(|(i, p)| {
                        p.paint.interactive()
                            && self.content.current_page(p)
                            && p.opacity > 0.
                            && p.rect.width > 0.
                            && p.rect.height > 0.
                            // 移焦和激活都取中心处最上层的控件，加载结束后焦点应落在恢复的按钮上。
                            && !items[i + 1..].iter().any(|front| {
                                (front.paint.interactive() || front.paint.blocks_input())
                                    && front.opacity > 0.
                                    && self.content.current_page(front)
                                    && front.paint.control_contains(front.rect, front.radius, p.rect.midpoint())
                            })
                    })
                    .map(|(_, p)| Hit {
                        button: (!matches!(p.paint, Paint::Slider(_)))
                            .then(|| (p.id.clone(), p.path.clone())),
                        toggle: p.paint.toggle_request(),
                        slider: matches!(p.paint, Paint::Slider(_))
                            .then(|| (p.id.clone(), p.path.clone())),
                        ..hit.clone()
                    }),
            );
            // 只读翻页区和有主操作的提醒本体也能承接焦点。
            if slot.layout.pager.is_some() && !targets.iter().any(|h| self.page_focus(h))
                || hit.alert_action(&self.arbiter).is_some()
            {
                targets.push(hit);
                return targets;
            }
            if !targets.is_empty() {
                return targets;
            }
            // A prominent Alert owns input until it ends. A buttonless banner
            // can still be focused when no Activity is available.
            if !self.arbiter.allows_anchor_click() {
                targets.push(hit);
                return targets;
            }
            if matches!(slot.owner, Owner::Alert(_)) {
                empty = Some(hit);
            }
        }
        for target in self
            .last_targets
            .iter()
            .filter(|t| matches!(t.id, BlobId::Anchor(_)) && (!self.more_open() || t.id.more()))
        {
            if self.body(&target.id).is_none_or(|b| b.hidden.target == 0.) {
                continue;
            }
            if target.segments.is_empty() && !target.absorbed && empty.is_none() {
                empty = Some(Hit {
                    blob: target.id,
                    owner: None,
                    button: None,
                    toggle: None,
                    slider: None,
                    blocked: false,
                });
            }
            targets.extend(
                target
                    .segments
                    .iter()
                    .filter(|s| !matches!(s.owner, Owner::Overflow(Anchor::Detached(_))))
                    .map(|s| Hit {
                        blob: target.id,
                        owner: Some(s.owner.clone()),
                        button: None,
                        toggle: None,
                        slider: None,
                        blocked: false,
                    }),
            );
        }
        targets.extend(empty);
        targets
    }

    fn initial_focus(&self, targets: &[Hit]) -> Option<Hit> {
        let expanded = self.arbiter.decision().expanded.as_ref();
        expanded
            .and_then(|owner| targets.iter().find(|h| h.owner.as_ref() == Some(owner)))
            .or_else(|| targets.first())
            .cloned()
    }

    fn navigation_blocked(&self) -> bool {
        self.navigating() || self.concealed() || self.capturing() || self.pressed.is_some()
    }

    /// Whether the window host can start a new navigation session in the current scene.
    pub fn can_navigate(&self) -> bool {
        !self.navigation_blocked() && !self.navigation_targets().is_empty()
    }

    pub(super) fn begin_navigation(&mut self) {
        if self.navigation_blocked() {
            return;
        }
        // 授权后先还原黑条背后的 Dock，再从实际单元解析焦点。
        if self.dock_bar {
            self.dock_bar = false;
            if self.arbiter.can_summon_on_demand() {
                self.arbiter.click_idle(self.now);
            }
            self.sync(None);
        }
        if let Some(focus) = self.initial_focus(&self.navigation_targets()) {
            self.focus_navigation(focus);
            self.hold_reading();
        }
    }

    // 只在选取或重新解析焦点时构建读屏名称，避免逐帧格式化和朗读活动正文。
    fn focus_navigation(&mut self, focus: Hit) {
        let name: Option<Arc<str>> = match (focus.blob, focus.owner.as_ref(), &self.selector) {
            // 键盘展开会在正文淡入前确定焦点。读屏名称取目标图元，激活仍须复核实时命中。
            (BlobId::Expanded(_), Some(Owner::Activity(_)), _)
                if let Some((node, path)) = &focus.button
                    && let Some(t) = self.content.scroll()
                    && t.item.id == *node
                    && t.item.path == *path
                    && let Some(options) = t.item.paint.editor() =>
            {
                Some(
                    if options.readonly {
                        "只读正文"
                    } else {
                        "编辑正文"
                    }
                    .into(),
                )
            }
            (_, Some(Owner::Alert(id)), _) if focus.alert_action(&self.arbiter).is_some() => {
                Some(format!("打开{}提醒", self.arbiter.plugin_name(&id.plugin)).into())
            }
            (BlobId::Anchor(Anchor::Dock), Some(Owner::Overflow(_)), _) => Some("更多活动".into()),
            (BlobId::Anchor(Anchor::More(row)), Some(owner), Some(more)) => {
                self.arbiter.channel(owner).map(|(id, _)| {
                    let index = more.top + usize::from(row) + 1;
                    let name = self.arbiter.plugin_name(&id.plugin);
                    let channel = self.arbiter.channel_label(&id);
                    if channel == name || channel.as_ref() == DEFAULT_ACTIVITY_CHANNEL {
                        format!("第 {index} 项，{name}").into()
                    } else {
                        format!("第 {index} 项，{name}，{channel}").into()
                    }
                })
            }
            _ => None,
        };
        let previous = self.navigation.take();
        self.dirty |= previous.as_ref().is_none_or(|nav| nav.focus != focus);
        self.navigation = Some(Navigation {
            focus,
            anchor_button: name.map(|accessible_name| Button {
                accessible_name: Some(accessible_name),
                ..Default::default()
            }),
            opacity: previous.map_or_else(|| Spring::with_velocity(0., 1., 0.), |nav| nav.opacity),
        });
    }

    fn page_focus(&self, hit: &Hit) -> bool {
        self.content.pager.as_ref().is_some_and(|pager| {
            hit.blob == pager.blob
                && hit.owner.as_ref() == Some(&pager.owner)
                && hit
                    .control()
                    .is_none_or(|(_, path)| path.slot == pager.layout.path.slot)
        })
    }

    pub(super) fn reconcile_interaction(&mut self) {
        self.reconcile_menu();
        // 等待挂载期间目标也可能换文档，即使尚无可见内容变化也要撤销旧授权。
        if self.pending_editor.is_some() && self.autofocus() != self.pending_editor {
            self.pending_editor = None;
        }
        // 编辑焦点不能像导航焦点一样回退到相邻目标。
        if self.editor.is_some() && self.editor_view().is_none() {
            self.exit_interaction();
        }
        // 同一对象上报读数不能压过正在拖动的手指；也在这里撤销失效的捕获。
        if self.slider.is_some()
            && let Some(p) = self.cursor
        {
            self.scrub_slider(p);
        }
        if let Some(nav) = &self.navigation {
            let targets = self.navigation_targets();
            // Re-resolve a stable Button's latest callback path, including after
            // its siblings reorder or its Detached Blob returns to the Dock.
            let next = targets
                .iter()
                .find(|h| h.same_target(&nav.focus))
                // 分页器换成普通内容时也优先留在原 Slot，不能跳到固定的快捷动作。
                .or_else(|| {
                    targets.iter().find(|h| {
                        self.page_focus(&nav.focus) && self.page_focus(h)
                            || h.owner == nav.focus.owner
                                && matches!((nav.focus.control(), h.control()),
                                    (Some((_, a)), Some((_, b))) if a.slot == b.slot)
                    })
                })
                .or_else(|| {
                    targets
                        .iter()
                        .find(|h| h.owner.is_some() && h.owner == nav.focus.owner)
                })
                .cloned()
                .or_else(|| self.initial_focus(&targets));
            if let Some(next) = next {
                self.focus_navigation(next);
            } else {
                self.exit_interaction();
            }
        }
        self.reconcile_button();
        if self.menu_open() || self.navigating() {
            self.hold_reading();
        }
    }

    pub(super) fn hold_reading(&mut self) {
        self.collapse_at = None;
        self.arbiter.dock_hover(true, self.now);
        self.arbiter.banner_hover(true, self.now);
    }

    pub(super) fn resume_pointer(&mut self) {
        if self.cursor.is_some() {
            self.track_pointer();
        } else {
            self.leave();
        }
        self.update_density(false);
    }

    pub(super) fn exit_interaction(&mut self) {
        self.pending_editor = None;
        let menu = self.menu.take();
        let navigation = self.navigation.take();
        let editor = self.editor.take();
        if let Some((hit, _)) = &editor {
            self.invalidate_scroll(hit.blob);
        }
        if editor.is_some() || menu.is_some() || navigation.is_some() {
            self.dirty = true;
            self.resume_pointer();
        }
    }

    pub(super) fn navigation_key(&mut self, key: NavigationKey, at: Duration) {
        if self.editor.is_some() && key == NavigationKey::Escape {
            self.exit_interaction();
            self.close_user_expansion();
            return;
        }
        // 按下到松手或失去捕获期间，菜单不能截走手势的结束事件；Esc 仍可退出导航。
        if key != NavigationKey::Escape && (self.pressed.is_some() || self.capturing()) {
            return;
        }
        if let Some(row) = self.navigate_more(key) {
            if self.navigating()
                && let Some(next) = self.navigation_targets().get(row)
            {
                self.focus_navigation(next.clone());
            }
            return;
        }
        let Some(nav) = &self.navigation else { return };
        if nav.focus.blob.more()
            && matches!(
                key,
                NavigationKey::Enter | NavigationKey::Space | NavigationKey::ContextMenu
            )
            && !self.more_ready(nav.focus.blob)
        {
            return;
        }
        // 接受连续翻页，但焦点随新页到位前，回车和调值不能触发未显示的动作。
        let ready =
            || nav.focus.control().is_none() || self.focus_contour(&nav.focus, false).is_some();
        let key = if matches!(nav.focus.blob, BlobId::Anchor(a) if self.vertical(a)) {
            match key {
                NavigationKey::Up => NavigationKey::Left,
                NavigationKey::Down => NavigationKey::Right,
                other => other,
            }
        } else {
            key
        };
        match key {
            NavigationKey::Escape => {
                self.exit_interaction();
                self.close();
            }
            NavigationKey::Preferences => {
                // Ctrl+, 和应用键定位当前渠道；菜单首项则直达插件设置。
                let target = nav
                    .focus
                    .owner
                    .as_ref()
                    .and_then(|o| self.arbiter.channel(o))
                    .map_or(PreferencesTarget::Home, |(id, _)| {
                        PreferencesTarget::Channel(id)
                    });
                self.host_action(MenuAction::Preferences(target));
            }
            NavigationKey::ContextMenu => {
                if let Some((contour, _)) = self.focus_contour(&nav.focus, false) {
                    self.open_menu(
                        nav.focus.clone(),
                        Point::new(contour.center.x, contour.rect().bottom()),
                        true,
                    );
                }
            }
            NavigationKey::Enter | NavigationKey::Space => {
                if !ready() || !self.alert_ready(&nav.focus) {
                    return;
                }
                let hit = nav.focus.clone();
                if self.begin_button_press(&hit, Some(key), at) {
                    self.feedback();
                } else {
                    self.activate_hit(hit, None, true);
                }
            }
            NavigationKey::Left
            | NavigationKey::Right
            | NavigationKey::Up
            | NavigationKey::Down
                if nav.focus.slider.is_some() =>
            {
                let step = if matches!(key, NavigationKey::Left | NavigationKey::Down) {
                    -0.01
                } else {
                    0.01
                };
                if ready() {
                    self.step_slider(nav.focus.clone(), step);
                }
            }
            NavigationKey::Tab
            | NavigationKey::BackTab
            | NavigationKey::Left
            | NavigationKey::Right => {
                let targets = self.navigation_targets();
                if !targets.is_empty() {
                    let index = targets.iter().position(|h| h == &nav.focus);
                    let reverse = matches!(key, NavigationKey::BackTab | NavigationKey::Left);
                    let next = &targets[cycle(index, targets.len(), reverse)];
                    self.focus_navigation(next.clone());
                }
            }
            NavigationKey::Up
            | NavigationKey::Down
            | NavigationKey::PageUp
            | NavigationKey::PageDown => {
                let down = matches!(key, NavigationKey::Down | NavigationKey::PageDown);
                if self.has_pages() {
                    self.turn_page(down);
                } else {
                    self.scroll_by(
                        if down { 1. } else { -1. },
                        matches!(key, NavigationKey::PageUp | NavigationKey::PageDown),
                    );
                }
            }
        }
    }
}
