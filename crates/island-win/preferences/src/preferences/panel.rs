use super::market::Market;
use super::{
    Command, Service, Snapshot, Target,
    form::Fields,
    navigation::{Detail, Leave},
    preview::Previews,
    service::Images,
    shortcuts::Shortcuts,
    ui::*,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable,
    button::{Button, ButtonVariants},
};
use island_core::{
    activity::ChannelId,
    prefs::{
        store::{Action, Status},
        window::{AppUpdate, Open},
    },
};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Page {
    Overview,
    Channels,
    Plugins,
    Environment,
    Shortcuts,
    About,
}

impl Page {
    const ALL: [(Self, &'static str, &'static str); 6] = [
        (Self::Overview, "总览与停靠", "\u{e80f}"),
        (Self::Channels, "打扰与渠道", "\u{ea8f}"),
        (Self::Plugins, "插件", "\u{eca5}"),
        (Self::Environment, "岛与环境", "\u{e713}"),
        (Self::Shortcuts, "快捷键", "\u{e765}"),
        (Self::About, "关于", "\u{e946}"),
    ];
}

pub(super) struct Panel {
    pub service: Service,
    // 直达可能等待插件回执，菜单焦点跟随这一次请求一起替换或取消。
    pub target: Option<(Target, Option<FocusHandle>)>,
    ready: bool,
    pub detail: Option<Detail>,
    pub plugin_focus: Option<(Arc<str>, FocusHandle)>,
    pub leaving: Option<Leave>,
    pub cancel_sent: Option<(u64, u64)>,
    pub received: u64,
    pub channel_target: Option<ChannelId>,
    pub channel_kind: usize,
    pub channel_plugin: Option<Arc<str>>,
    pub snapshot: Arc<Snapshot>,
    pub images: Images,
    pub fields: Fields,
    pub previews: Previews,
    pub page: Page,
    pub colors: Colors,
    pub system_reduced: bool,
    pub reduced: bool,
    pub focus: FocusHandle,
    pub scroll: ScrollHandle,
    pub plugin_scroll: ScrollHandle,
    visible_channels: Vec<ChannelId>,
    visible_icons: Vec<(String, String)>,
    pub submitted: HashSet<u64>,
    tracking_channels: bool,
    tracking_icons: bool,
    pub error: Option<Arc<str>>,
    pub install_error: Option<(String, String)>,
    pub store_request: Option<(u64, Action)>,
    update_serial: u64,
    install_serial: u64,
    pub market: Market,
    pub shortcuts: Shortcuts,
    pub picking: bool,
    message: Option<(String, Task<()>)>,
    #[cfg(test)]
    pub sample: Option<super::tests::Sample>,
}

impl Panel {
    pub fn new(
        service: Service,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // 慢源可能在返回前后移除原按钮。焦点路径消失后，仅接管仍指向它的焦点。
        cx.on_focus_lost(window, |p, w, cx| {
            if p.plugin_focus
                .as_ref()
                .is_some_and(|(_, f)| f.is_focused(w))
            {
                p.focus.focus(w, cx);
            }
        })
        .detach();
        cx.observe_keystrokes(|_, event, w, cx| {
            if event.keystroke.key == "tab" {
                w.dispatch_action(Box::<Reveal>::default(), cx);
            }
        })
        .detach();
        cx.observe_window_bounds(window, |_, w, _| {
            w.on_next_frame(|w, cx| w.dispatch_action(Box::<Reveal>::default(), cx));
        })
        .detach();
        cx.observe_window_visibility(window, |p, visibility, w, cx| {
            // 最小化后平台可能不再排版，不能靠下一帧把请求和预览纹理清空。
            if !visibility.is_visible() {
                p.watch_channels(Vec::new(), cx);
                p.watch_icons(Vec::new(), cx);
                p.previews.begin(w);
                if let Err(e) = p.previews.finish(&p.service, w) {
                    p.error = Some(e.to_string().into());
                }
            }
            cx.notify();
        })
        .detach();
        Self {
            service,
            snapshot: Arc::default(),
            target: Some((target, None)),
            ready: false,
            detail: None,
            plugin_focus: None,
            leaving: None,
            cancel_sent: None,
            received: 0,
            channel_target: None,
            channel_kind: 0,
            channel_plugin: None,
            colors: observe_system(window, cx),
            system_reduced: crate::native::reduced_motion().unwrap_or(false),
            reduced: false,
            images: Images::default(),
            previews: Previews::default(),
            fields: Fields::default(),
            page: Page::Overview,
            focus,
            scroll: ScrollHandle::new(),
            plugin_scroll: ScrollHandle::new(),
            visible_channels: Vec::new(),
            visible_icons: Vec::new(),
            submitted: HashSet::new(),
            tracking_channels: false,
            tracking_icons: false,
            error: None,
            install_error: None,
            store_request: None,
            update_serial: 0,
            install_serial: 0,
            market: Market::new(window, cx),
            shortcuts: Shortcuts::new(window, cx),
            picking: false,
            message: None,
            #[cfg(test)]
            sample: None,
        }
    }

    fn watch_channels(&mut self, ids: Vec<ChannelId>, cx: &mut Context<Self>) {
        if ids != self.visible_channels
            && self
                .post(Command::VisibleChannels(ids.clone()), cx)
                .is_some()
        {
            self.visible_channels = ids;
        }
    }

    fn watch_icons(&mut self, items: Vec<(String, String)>, cx: &mut Context<Self>) {
        // 切源或换版后 ID 可能不变，后台按票据缓存图标。
        if items != self.visible_icons
            && self
                .post(
                    Command::Store(Action::Visible(
                        items.iter().map(|(id, _)| id.clone()).collect(),
                    )),
                    cx,
                )
                .is_some()
        {
            self.visible_icons = items;
        }
    }

    pub fn channel_grid(
        &mut self,
        grid: Div,
        ids: Vec<Option<ChannelId>>,
        cx: &Context<Self>,
    ) -> Div {
        self.tracking_channels = true;
        let weak = cx.weak_entity();
        visible_items(grid, ids, move |visible, cx| {
            let _ = weak.update(cx, |p, cx| p.watch_channels(visible, cx));
        })
    }

    pub fn icon_grid(
        &mut self,
        grid: Div,
        ids: Vec<Option<(String, String)>>,
        cx: &Context<Self>,
    ) -> Div {
        self.tracking_icons = true;
        let weak = cx.weak_entity();
        visible_items(grid, ids, move |visible, cx| {
            let _ = weak.update(cx, |p, cx| p.watch_icons(visible, cx));
        })
    }

    pub fn send(&mut self, command: Command, cx: &mut Context<Self>) {
        self.post(command, cx);
    }

    pub fn post(&mut self, command: Command, cx: &mut Context<Self>) -> Option<u64> {
        let install = matches!(command, Command::InstallUpdate(_));
        let update = install
            || matches!(
                command,
                Command::CheckUpdate
                    | Command::DownloadUpdate(_)
                    | Command::CancelDownload(_)
                    | Command::UpdateOnExit(..)
            );
        if update
            && (self.update_pending()
                || self.snapshot.environment.update.busy()
                    && !matches!(command, Command::CancelDownload(_)))
        {
            return None;
        }
        // 按钮按会话和动作去重；连续编辑经表单单独投递，不丢后一次输入。
        let discrete = if let Command::Action { session, event } = &command {
            let id = key((session, &event.id));
            if self.submitted.contains(&id) {
                return None;
            }
            Some(id)
        } else {
            None
        };
        let request = match &command {
            Command::Store(action) if !action.quiet() => {
                // 已运行的宿主可能还在检查更新；接受外部导入，先显示读取状态。
                if self.store_request.is_some()
                    || self.snapshot.store.busy && !matches!(action, Action::Import(_))
                {
                    return None;
                }
                Some(action.clone())
            }
            _ => None,
        };
        let serial = self
            .service
            .send(command)
            .map_err(|error| {
                self.error = Some(error.to_string().into());
                cx.notify();
            })
            .ok()?;
        if update {
            self.update_serial = serial;
            if install {
                self.install_serial = serial;
            }
            cx.notify();
        }
        if let Some(id) = discrete {
            self.submitted.insert(id);
            cx.notify();
        }
        if let Some(action) = request {
            if matches!(
                action,
                Action::Install(_) | Action::InstallSelected(_) | Action::UpdateAll(_)
            ) {
                // 全局提示只跟随本次安装；其他票据的错误仍由各自的卡片展示。
                self.install_error = None;
            }
            self.message = None;
            self.store_request = Some((serial, action));
            cx.notify();
        }
        Some(serial)
    }

    pub fn store_busy(&self) -> bool {
        self.store_request.is_some() || self.snapshot.store.busy
    }

    pub fn update_pending(&self) -> bool {
        // 只拦截回执前的连击；收到下载快照后即可取消。
        self.update_serial > self.received
    }

    pub fn installing(&self) -> bool {
        self.install_serial > self.received
            || matches!(self.snapshot.environment.update, AppUpdate::Installing)
    }

    pub fn completed(&mut self, message: String, cx: &mut Context<Self>) {
        // 仅完成回执短暂显示。替换时取消旧任务，不能提前关掉后一条通知。
        let expire = cx.background_executor().timer(control::NOTICE_LIFETIME);
        self.message = Some((
            message,
            cx.spawn(async move |weak, cx| {
                expire.await;
                let _ = weak.update(cx, |p, cx| {
                    p.message = None;
                    cx.notify();
                });
            }),
        ));
        cx.notify();
    }

    pub fn pick(&mut self, kind: Pick, w: &Window, cx: &mut Context<Self>) {
        if self.picking || matches!(kind, Pick::Package) && self.store_busy() {
            return;
        }
        self.picking = true;
        cx.notify();
        cx.spawn_in(w, async move |weak, cx| {
            let result = pick_file(kind).await;
            let _ = weak.update_in(cx, |p, w, cx| {
                p.picking = false;
                match (kind, result) {
                    (Pick::Package, Ok(Some(path)))
                        if p.page == Page::Plugins && p.detail.is_none() =>
                    {
                        p.open_package(path, w, cx)
                    }
                    (Pick::LocalFile | Pick::LocalDir, Ok(Some(path)))
                        if p.page == Page::Plugins
                            && p.detail.is_none()
                            && p.snapshot.config_error.is_none() =>
                    {
                        p.send(Command::AddLocalPlugin(path), cx);
                    }
                    (Pick::Application(mode), Ok(Some(path)))
                        if p.page == Page::Environment && p.snapshot.config_error.is_none() =>
                    {
                        // 白名单跨安装目录生效，偏好进程只向宿主传文件名。
                        match path.file_name().and_then(|s| s.to_str()) {
                            Some(name) => p.send(Command::AllowApp(mode, name.into(), true), cx),
                            None => p.error = Some("无法读取应用文件名".into()),
                        }
                    }
                    (_, Err(error)) => p.error = Some(error.into()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn action(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        command: Command,
        cx: &Context<Self>,
    ) -> Button {
        button(id, label)
            .on_click(cx.listener(move |panel, _, _, cx| panel.send(command.clone(), cx)))
    }

    pub fn confirm(
        &mut self,
        title: String,
        message: String,
        accept: &'static str,
        command: Command,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.weak_entity();
        confirm(
            title,
            message,
            accept,
            move |_, cx| {
                let _ = panel.update(cx, |p, cx| p.send(command.clone(), cx));
            },
            w,
            cx,
        );
    }

    pub fn refresh(&mut self, request: Option<Target>, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = request {
            w.activate_window();
            // 窗口仍在等插件回执时，新唤起取代待执行的关窗；直达仍经 route_target 等待提交。
            if matches!(self.leaving, Some(Leave::Close))
                || target != Target::Home && matches!(self.leaving, Some(Leave::Page(_)))
            {
                self.leaving = None;
                cx.notify();
            }
            if target != Target::Home {
                self.target = Some((target, None));
            }
        }
        if let Some((serial, next, images)) = self.service.take() {
            self.received = serial;
            self.fields.acknowledge(serial);
            // 离线插件没有会话 ID。换源、换代、锁写也必须在下一次排版前处理密钥。
            fn origin(s: &Snapshot) -> Option<(&str, &std::path::Path)> {
                let id = s.detail.as_ref()?;
                let p = s.plugins.iter().find(|p| p.id == *id)?;
                Some((&p.origin, &p.source))
            }
            if self.snapshot.detail != next.detail
                || self.snapshot.session.as_ref().map(|s| s.id)
                    != next.session.as_ref().map(|s| s.id)
                || origin(&self.snapshot) != origin(&next)
            {
                self.discard_fields(w, cx);
            } else {
                self.fields.revoke_secrets(&next, w, cx);
            }
            let failure = next.error.as_ref().filter(|error| {
                self.snapshot
                    .error
                    .as_ref()
                    .is_none_or(|e| !Arc::ptr_eq(e, error))
            });
            if let Some(error) = failure {
                self.error = Some(error.clone());
            } else if next.error.is_none()
                && let Some(old) = &self.snapshot.error
            {
                // 重试成功时只撤下宿主已清除的那条回执，保留后来出现的本地错误。
                self.error.take_if(|shown| Arc::ptr_eq(shown, old));
            }
            // 序号只确认转交。商店另有消息泵，必须同时等到它发布空闲快照。
            let delivered = self
                .store_request
                .take_if(|(id, _)| serial >= *id && !next.store.busy);
            let accepted = next.store.error.is_none();
            if delivered.is_some()
                && self.page != Page::Plugins
                && let Some(e) = &next.store.error
            {
                self.error = Some(e.as_str().into());
            }
            let replaced = self
                .snapshot
                .session
                .as_ref()
                .is_some_and(|old| next.session.as_ref().is_none_or(|new| old.id != new.id));
            // 同一轮唤醒也可能同时带来输入拒绝和新的外部直达，先处理失败。
            if (self.leaving.is_some() || (self.detail.is_some() && self.target.is_some()))
                && (failure.is_some()
                    || replaced
                    || next
                        .session
                        .as_ref()
                        .and_then(|s| s.error.as_ref())
                        .is_some_and(|e| {
                            self.snapshot
                                .session
                                .as_ref()
                                .and_then(|s| s.error.as_ref())
                                .is_none_or(|old| !Arc::ptr_eq(old, e))
                        }))
            {
                if replaced
                    && failure.is_none()
                    && next.session.as_ref().is_none_or(|s| s.error.is_none())
                {
                    self.error = Some("插件会话已更改，请确认设置后重试。".into());
                }
                self.leaving = None;
                self.target = None;
            }
            self.images.replace(images, w);
            self.ready = true;
            let previous = self.snapshot.store.clone();
            if previous.filter != next.store.filter || previous.sources != next.store.sources {
                self.market.reset_search(w, cx);
            }
            self.snapshot = Arc::new(next);
            self.receive_hotkey(w, cx);
            // 安装期间重开窗口也停在「关于」，避免宿主退出时丢失新草稿。
            if self.installing() {
                self.page = Page::About;
            }
            if self.draft().is_none() {
                self.cancel_sent = None;
            }
            if !self.pending_actions() {
                self.submitted.clear();
            }
            if let Some(leave) = self.leaving
                && !self.pending_actions()
            {
                self.leaving = None;
                // 直达借用返回态等回执。留到末尾按最新目标和草稿重新路由，不能先撤销会话。
                if self.target.is_none() || !matches!(leave, Leave::Back) {
                    self.finish_leave(leave, w, cx);
                }
            }
            if let Some((_, action)) = delivered
                && accepted
            {
                let catalog = &self.snapshot.store;
                let success = match action {
                    Action::Install(ticket) => {
                        let item = catalog
                            .detail
                            .iter()
                            .chain(&catalog.items)
                            .chain(&catalog.updates)
                            // 更新完成后，列表可能只剩先前失败的另一个插件。用原票据标明完成对象。
                            .chain(&previous.updates)
                            .chain(&previous.detail)
                            .find(|i| i.ticket == ticket);
                        match &catalog.last_install {
                            Some((key, Ok(()))) if key == &ticket => Some(item.map_or_else(
                                || "插件已更新".into(),
                                |i| format!("已安装 {} {}", i.name, i.version),
                            )),
                            Some((key, Err(e))) if key == &ticket => {
                                let message =
                                    item.map_or_else(|| e.clone(), |i| format!("{}：{e}", i.name));
                                self.install_error = Some((ticket, message));
                                None
                            }
                            _ => None,
                        }
                    }
                    Action::Uninstall(id) if !catalog.managed.contains(&id) => {
                        Some("已卸载插件".into())
                    }
                    Action::SaveSource { .. } => {
                        self.source_saved();
                        Some("已保存插件源".into())
                    }
                    Action::Discover(query, _) => {
                        self.market.query = query.trim().to_lowercase();
                        None
                    }
                    Action::Choose { .. } => {
                        self.market.reset_gallery();
                        None
                    }
                    Action::RemoveSource(_) => Some("已移除插件源".into()),
                    // 部分失败时保留底栏和卡片错误，不能用完成通知盖过重试提示。
                    Action::InstallSelected(tickets)
                        if tickets.iter().all(|t| {
                            catalog.items.iter().any(|i| {
                                i.ticket == *t && i.status == Status::Installed && i.error.is_none()
                            })
                        }) =>
                    {
                        self.skip_welcome(w, cx);
                        Some(format!("已安装 {} 个插件", tickets.len()))
                    }
                    Action::UpdateAll(tickets)
                        if tickets
                            .iter()
                            .all(|t| !catalog.updates.iter().any(|i| i.ticket == *t)) =>
                    {
                        Some(format!("已更新 {} 个插件", tickets.len()))
                    }
                    Action::Refresh | Action::RefreshAll
                        if catalog.source_errors.is_empty() && catalog.check_errors.is_empty() =>
                    {
                        Some("已检查更新".into())
                    }
                    _ => None,
                };
                if let Some(message) = success {
                    self.completed(message, cx);
                }
            }
            self.run_search(cx);
            if let Some(detail) = &self.detail
                && !self.snapshot.scanning
                && !self.snapshot.plugins.iter().any(|p| p.id == detail.id)
            {
                self.leave_detail(w, cx);
            }
            cx.notify();
        }
        if self.ready && self.leaving.is_none() && self.target.is_some() {
            self.route_target(w, cx);
        }
    }

    fn navigation(
        &self,
        compact: bool,
        width: Pixels,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let c = self.colors;
        let item = |button: Button, selected: bool, height: Pixels| {
            let button = focus_target(button)
                .ghost()
                .disabled(self.leaving.is_some() || self.installing())
                .toggled(selected)
                .w_full()
                .h(height)
                .px(if compact { Pixels::ZERO } else { space::MD });
            div()
                .relative()
                .flex_shrink_0()
                .rounded(radius::ITEM)
                .child(button)
                .when(selected, |d| {
                    d.bg(c.pressed).child(
                        div()
                            .absolute()
                            .left_0()
                            .top((height - layout::NAV_MARK.height) * 0.5)
                            .h(layout::NAV_MARK.height)
                            .w(layout::NAV_MARK.width)
                            .rounded_full()
                            .bg(c.accent),
                    )
                })
        };
        let mut nav = column()
            .gap(space::XS)
            .w(width)
            .h_full()
            .flex_shrink_0()
            .py(space::LG)
            .px(space::SM)
            .bg(c.nav)
            .border_r(stroke::LINE)
            .border_color(c.line);
        let count = self.snapshot.store.update_count;
        for (page, label, glyph) in Page::ALL {
            let selected = page == self.page && self.detail.is_none();
            let updates = page == Page::Plugins && count > 0;
            let name: SharedString = if updates {
                format!("插件，{count} 个可更新").into()
            } else {
                label.into()
            };
            let content = row()
                .w_full()
                .gap(space::MD)
                .when(compact, |d| d.justify_center())
                .when(compact && updates, |d| d.pr(space::XS).pt(space::XS))
                .child(icon(glyph).text_size(typography::NAV_ICON))
                .when(!compact, |d| {
                    d.child(div().text_size(typography::BODY).flex_1().child(label))
                });
            let button = Button::new(label)
                .accessibility_label(name.clone())
                .when(compact || updates, |b| b.tooltip(name))
                .child(content)
                .on_click(cx.listener(move |p, _, w, cx| p.navigate(page, w, cx)));
            nav = nav.child(item(button, selected, layout::NAV_ITEM).when(updates, |d| {
                // 角标放在按钮裁剪区外；窄窗超过两位数时由提示和读屏给出准确数量。
                let text = if compact && count > 99 {
                    "99+".into()
                } else {
                    count.to_string()
                };
                d.child(
                    caption(c, text)
                        .absolute()
                        .font_weight(typography::EMPHASIS)
                        .text_center()
                        .rounded_full()
                        .bg(c.accent)
                        .text_color(c.on_accent)
                        .when(compact, |b| {
                            b.top(-space::XS)
                                .right(-space::XS)
                                .min_w(typography::NAV_ICON)
                                .px(space::XXS)
                        })
                        .when(!compact, |b| {
                            b.top((layout::NAV_ITEM - typography::BODY_LINE) * 0.5)
                                .right(space::MD)
                                .min_w(typography::BODY_LINE)
                                .line_height(typography::BODY_LINE)
                                .px(space::XS)
                        }),
                )
            }));

            let plugins = &self.snapshot.plugins;
            if page != Page::Plugins || plugins.is_empty() {
                continue;
            }
            let mut list = column().gap(space::XS);
            for plugin in plugins.iter() {
                let id = plugin.id.clone();
                let selected = self.detail.as_ref().is_some_and(|d| d.id == id);
                let content = row()
                    .w_full()
                    .when(compact, |d| d.justify_center())
                    .child(tile_icon(
                        c,
                        &id,
                        plugin.icon.as_ref(),
                        plugin.image.as_deref().and_then(|i| self.images.get(i)),
                        space::XL,
                    ))
                    .when(!compact, |d| {
                        d.child(div().min_w_0().truncate().child(plugin.name.clone()))
                    });
                let key = key(("nav-plugin", &id));
                let focus = w
                    .use_keyed_state(key, cx, |_, cx| cx.focus_handle())
                    .read(cx)
                    .clone();
                let button = Button::new(key)
                    .track_focus(&focus)
                    .accessibility_label(format!("打开 {} 的设置", plugin.name))
                    .tooltip(plugin.name.clone())
                    .child(content)
                    .on_click(cx.listener(move |p, _, w, cx| {
                        p.go_settings(id.clone(), Some(focus.clone()), w, cx);
                    }));
                list = list.child(item(button, selected, control::HEIGHT));
            }
            // 只有二级菜单收缩、滚动，插件再多也能直接访问后面的一级入口。
            let height = (control::HEIGHT + space::XS) * plugins.len() - space::XS;
            nav = nav.child(
                viewport("plugin-nav", &self.plugin_scroll, list)
                    .flex_initial()
                    .h(height)
                    .when(!compact, |d| d.ml(space::XL))
                    .id("plugin-submenu")
                    .role(Role::Group)
                    .aria_label("已安装插件设置"),
            );
        }
        nav
    }

    fn page_content(&mut self, width: Pixels, w: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.leaving.is_some() {
            return self.waiting(cx);
        }
        #[cfg(test)]
        if let Some(sample) = &self.sample {
            if sample.form {
                let snapshot = self.snapshot.clone();
                return column()
                    .gap(space::SECTION)
                    .child(title("表单"))
                    .child(self.settings(&snapshot.plugins[0], w, cx));
            }
            return sample.render(self, cx);
        }
        match self.page {
            Page::Overview => self.overview(width, cx),
            Page::Channels => self.channels(width, cx),
            Page::Plugins if self.detail.is_some() => self.installed_detail(width, w, cx),
            Page::Plugins => self.plugins(width, cx),
            Page::Environment => self.environment(w, cx),
            Page::Shortcuts => self.shortcuts_page(cx),
            Page::About => self.about(width, cx),
        }
    }

    fn alerts(&self, cx: &Context<Self>) -> Vec<Div> {
        let c = self.colors;
        let mut bars = Vec::new();
        if self.snapshot.hidden {
            bars.push(
                info_bar(c, Severity::Info, "NodeLane Island 已暂停显示").child(self.action(
                    "resume",
                    "恢复显示",
                    Command::Resume,
                    cx,
                )),
            );
        }
        if let Some(reason) = &self.snapshot.config_error {
            bars.push(
                info_bar(c, Severity::Warning, reason.clone()).child(self.action(
                    "edit-config",
                    "修复配置",
                    Command::Open(Open::Config),
                    cx,
                )),
            );
        }
        if let Some(reason) = &self.error {
            bars.push(info_bar(c, Severity::Error, reason.clone()).child(
                icon_button("dismiss", "\u{e711}", "关闭提示").on_click(cx.listener(
                    |p, _, _, cx| {
                        p.error = None;
                        cx.notify();
                    },
                )),
            ));
        }
        if !self.market.open() {
            bars.extend(self.install_error_bar(cx));
        }
        bars
    }
}

impl Render for Panel {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reduced = self
            .snapshot
            .environment
            .reduced_motion
            .effective(self.system_reduced);
        if cx.reduce_motion() != self.reduced {
            cx.set_reduce_motion(self.reduced);
        }
        let c = self.colors;
        let compact = w.viewport_size().width < layout::COMPACT_AT;
        let (nav_width, pad) = if compact {
            (layout::NAV_RAIL, layout::COMPACT_INSET)
        } else {
            (layout::NAV, layout::PAGE_INSET)
        };
        let width = w.viewport_size().width - nav_width - pad * 2.;
        self.fields.visible.clear();
        self.previews.begin(w);
        self.tracking_channels = false;
        self.tracking_icons = false;
        let body = column()
            .w_full()
            .p(pad)
            .gap(space::SECTION)
            .children(self.alerts(cx));
        let body = body.child(self.page_content(width, w, cx));
        if !self.tracking_channels {
            self.watch_channels(Vec::new(), cx);
        }
        if !self.tracking_icons {
            self.watch_icons(Vec::new(), cx);
        }
        self.fields.finish(w, cx);
        if let Err(e) = self.previews.finish(&self.service, w) {
            self.error = Some(e.to_string().into());
        }
        let mut notification = if let Some((id, label)) = &self.snapshot.undo {
            Some(
                notice(c, format!("已删除「{label}」")).child(
                    self.action(key(("undo", id)), "撤销", Command::Undo(*id), cx)
                        .disabled(self.snapshot.config_error.is_some()),
                ),
            )
        } else {
            self.message.as_ref().map(|(text, _)| {
                notice(c, text.clone()).child(
                    icon_button("close-notice", "\u{e711}", "关闭通知").on_click(cx.listener(
                        |p, _, _, cx| {
                            p.message = None;
                            cx.notify();
                        },
                    )),
                )
            })
        };
        let drawer = self.drawer(w, &mut notification, cx);
        let content = column()
            .flex_1()
            .h_full()
            .gap_0()
            .child(viewport("page", &self.scroll, div().child(body)))
            .when_some(notification, |d, bar| {
                d.child(row().justify_center().pb(space::LG).child(bar))
            })
            .children(self.welcome_bar(pad, cx));
        row()
            .size_full()
            .gap_0()
            .bg(c.bg)
            .text_color(c.text)
            .font_family(typography::FONTS.ui)
            .map(typography::body)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|p, e: &KeyDownEvent, w, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    p.back(w, cx);
                } else if p.market.open() {
                    p.gallery_key(&e.keystroke, cx);
                }
            }))
            .child(self.navigation(compact, nav_width, w, cx))
            .child(content)
            .children(drawer)
    }
}
