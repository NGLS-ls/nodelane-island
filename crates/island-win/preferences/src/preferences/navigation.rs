use super::{
    Command, Panel, Target,
    panel::Page,
    ui::{Severity, button, confirm, info_bar, key, tile_link},
};
use gpui::{Context, Div, FocusHandle, ParentElement, ScrollHandle, Window, prelude::*};
use gpui_component::WindowExt;
use island_core::{
    activity::ChannelId,
    prefs::{PrefsActionEvent, Subview},
};
use std::sync::Arc;

pub(super) struct Detail {
    pub id: Arc<str>,
    pub diagnostics: bool,
    pub tab: Option<String>,
    from: Page,
    scroll: ScrollHandle,
    menu_focus: Option<FocusHandle>,
}

#[derive(Clone, Copy)]
pub(super) enum Leave {
    Back,
    Page(Page),
    Close,
    Disable,
    Uninstall,
}

impl Panel {
    pub fn pending_actions(&self) -> bool {
        self.detail.is_some()
            && (self.snapshot.actions_pending || self.service.action_after(self.received))
    }

    // 两个边界分别是偏好服务转交、插件实际处理。过早撤销选择会清掉尚未消费的输入。
    pub fn leave_when_ready(&mut self, leave: Leave, w: &mut Window, cx: &mut Context<Self>) {
        if self.pending_actions() {
            self.leaving = Some(leave);
            self.focus.focus(w, cx);
            cx.notify();
        } else {
            self.finish_leave(leave, w, cx);
        }
    }

    // 卡住的插件不能阻止用户退出。等待时撤下可编辑控件，不启动轮询或超时器。
    pub fn waiting(&self, cx: &Context<Self>) -> Div {
        info_bar(self.colors, Severity::Info, "正在等待插件处理更改…")
            .child(button("stay", "继续编辑").on_click(cx.listener(|p, _, w, cx| p.back(w, cx))))
            .child(
                button("abandon", "放弃并离开").on_click(cx.listener(|p, _, w, cx| {
                    if let Some(leave) = p.leaving {
                        p.confirm_abandon(leave, w, cx);
                    }
                })),
            )
    }

    fn confirm_abandon(&mut self, leave: Leave, w: &mut Window, cx: &mut Context<Self>) {
        self.leaving = None;
        self.target = None;
        cx.notify();
        let weak = cx.weak_entity();
        // 放弃等待只退出编辑，不再执行还没开始的停用或卸载。
        let leave = match leave {
            Leave::Disable | Leave::Uninstall => Leave::Back,
            other => other,
        };
        confirm(
            "放弃等待？".into(),
            "插件还未确认更改。现在离开可能丢失未处理的输入。".into(),
            "离开",
            move |w, cx| {
                let _ = weak.update(cx, |p, cx| p.finish_leave(leave, w, cx));
            },
            w,
            cx,
        );
    }

    pub fn finish_leave(&mut self, leave: Leave, w: &mut Window, cx: &mut Context<Self>) {
        match leave {
            Leave::Back => self.leave_detail(w, cx),
            Leave::Page(page) => {
                self.switch_page(page, w, cx);
                if page == Page::Plugins {
                    self.open_discover(cx);
                }
            }
            Leave::Close => w.remove_window(),
            Leave::Disable | Leave::Uninstall => self.change_installation(leave, w, cx),
        }
    }

    pub fn draft(&self) -> Option<(u64, &Subview)> {
        let session = self.snapshot.session.as_ref()?;
        if session.plugin != self.detail.as_ref()?.id {
            return None;
        }
        Some((session.id, session.page.as_ref()?.subview.as_ref()?))
    }

    fn confirm_discard(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
        leave: Option<Leave>,
    ) -> bool {
        let Some((serial, draft)) = self.draft() else {
            return false;
        };
        let weak = cx.weak_entity();
        let target = (serial, draft.draft_id);
        let message = format!("「{}」中尚未保存的更改将丢失。", draft.title);
        confirm(
            "放弃更改？".into(),
            message,
            "放弃",
            move |w, cx| {
                let _ = weak.update(cx, |p, cx| {
                    // 确认期间可刷新标题或更换草稿。仅放弃原草稿，且只投递当前页的关闭动作。
                    let Some((id, draft)) = p.draft() else {
                        return;
                    };
                    if (id, draft.draft_id) != target {
                        return;
                    }
                    let action = draft.on_close.clone();
                    // on_close 报错后，插件重建同一草稿会清掉错误。再次确认放弃时直接撤销会话。
                    if p.cancel_sent == Some(target)
                        || p.snapshot.config_error.is_some()
                        || p.snapshot
                            .session
                            .as_ref()
                            .is_some_and(|s| s.error.is_some())
                    {
                        p.discard_fields(w, cx);
                        p.finish_leave(leave.unwrap_or(Leave::Back), w, cx);
                        return;
                    }
                    let event = PrefsActionEvent {
                        id: action.clone(),
                        payload: None,
                    };
                    // 已经投递的取消可能仍在执行，不重复发送，也不能挡住离开入口。
                    if p.submitted.contains(&key((serial, &action)))
                        || p.post(
                            Command::Action {
                                session: serial,
                                event,
                            },
                            cx,
                        )
                        .is_some()
                    {
                        p.cancel_sent = Some(target);
                        p.discard_fields(w, cx);
                        if let Some(leave) = leave {
                            p.leave_when_ready(leave, w, cx);
                        }
                    }
                });
            },
            w,
            cx,
        );
        true
    }

    pub fn cancel_draft(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(w, cx, None);
    }

    pub fn should_close(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        if w.has_active_dialog(cx) {
            w.close_dialog(cx);
            return false;
        }
        if self.leaving.is_some() {
            self.confirm_abandon(Leave::Close, w, cx);
            return false;
        }
        if self.confirm_discard(w, cx, Some(Leave::Close)) {
            return false;
        }
        if !self.commit_fields(w, cx) {
            return false;
        }
        if self.pending_actions() {
            self.leave_when_ready(Leave::Close, w, cx);
            return false;
        }
        true
    }

    pub fn back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.market.open()
            || w.has_active_dialog(cx)
            || w.focused_input(cx)
                .and_then(|s| s.as_input().cloned())
                .is_some_and(|input| input.read(cx).is_composing())
        {
            return;
        }
        if self.leaving.take().is_some() {
            self.target = None;
            self.focus.focus(w, cx);
            cx.notify();
        } else if self.draft().is_some() {
            self.cancel_draft(w, cx);
        } else if self.detail.is_some() && self.commit_fields(w, cx) {
            self.leave_when_ready(Leave::Back, w, cx);
        } else if self.channel_target.take().is_some() {
            cx.notify();
        } else if self.detail.is_none() && self.market.welcome.is_some() {
            self.skip_welcome(w, cx);
        }
    }

    pub fn leave_detail(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(detail) = self.detail.take() {
            self.send(Command::Select(None), cx);
            self.channel_target = None;
            self.page = detail.from;
            self.scroll = detail.scroll;
            // 二级菜单与卡片独立滚动，返回时只恢复原入口；插件已卸载则回到窗口。
            let index = self.snapshot.plugins.iter().position(|p| {
                p.id == detail.id && (self.page == Page::Plugins || p.health.running())
            });
            let trigger = match (index, &detail.menu_focus) {
                (Some(i), Some(focus)) => {
                    self.plugin_scroll.scroll_to_item(i);
                    focus
                }
                (Some(_), None) => self.plugin_focus.as_ref().map_or(&self.focus, |(_, f)| f),
                (None, _) => &self.focus,
            };
            trigger.focus(w, cx);
            cx.notify();
        }
    }

    pub fn plugin_link(
        &self,
        id: &Arc<str>,
        label: String,
        cx: &Context<Self>,
    ) -> gpui_base::Button {
        // 详情替换了整个列表，GPUI 不会保留原卡片的内部焦点。仅为返回项重绑定。
        let trigger = self.plugin_focus.as_ref().filter(|(item, _)| item == id);
        let id = id.clone();
        tile_link(self.colors, key(("plugin", &id)), label)
            .when_some(trigger, |link, (_, f)| link.track_focus(f))
            .on_click(cx.listener(move |p, _, w, cx| p.open_plugin(id.clone(), false, None, w, cx)))
    }

    fn open_plugin(
        &mut self,
        id: Arc<str>,
        diagnostics: bool,
        menu_focus: Option<FocusHandle>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.select_plugin(id.clone(), diagnostics, cx) {
            return;
        }
        // 从卡片或托盘直达时也露出选中项，之后允许用户独立滚动二级菜单。
        if let Some(index) = self.snapshot.plugins.iter().position(|p| p.id == id) {
            self.plugin_scroll.scroll_to_item(index);
        }
        self.plugin_focus =
            (!diagnostics && menu_focus.is_none()).then(|| (id.clone(), cx.focus_handle()));
        self.detail = Some(Detail {
            id,
            diagnostics,
            tab: None,
            menu_focus,
            from: self.page,
            scroll: std::mem::take(&mut self.scroll),
        });
        self.page = Page::Plugins;
        self.focus.focus(w, cx);
        cx.notify();
    }

    fn select_plugin(&mut self, id: Arc<str>, diagnostics: bool, cx: &mut Context<Self>) -> bool {
        let command = if diagnostics {
            Command::Inspect(id)
        } else {
            Command::Select(Some(id))
        };
        self.post(command, cx).is_some()
    }

    pub(super) fn set_diagnostics(&mut self, diagnostics: bool, cx: &mut Context<Self>) -> bool {
        let Some(detail) = &self.detail else {
            return false;
        };
        if detail.diagnostics != diagnostics {
            if !self.select_plugin(detail.id.clone(), diagnostics, cx) {
                return false;
            }
            self.detail.as_mut().unwrap().diagnostics = diagnostics;
        }
        true
    }

    pub fn go_channel(&mut self, id: ChannelId, w: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Page::Channels, w, cx);
        self.channel_kind = 0;
        self.channel_plugin = None;
        self.channel_target = Some(id);
    }

    pub fn go_settings(
        &mut self,
        id: Arc<str>,
        menu_focus: Option<FocusHandle>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.target = Some((Target::Settings(id), menu_focus));
        self.route_target(w, cx);
    }

    pub fn navigate(&mut self, page: Page, w: &mut Window, cx: &mut Context<Self>) {
        if !self.installing()
            && self.leaving.is_none()
            && !self.confirm_discard(w, cx, Some(Leave::Page(page)))
            && self.commit_fields(w, cx)
        {
            self.leave_when_ready(Leave::Page(page), w, cx);
        }
    }

    fn switch_page(&mut self, page: Page, w: &mut Window, cx: &mut Context<Self>) {
        self.close_drawer(w, cx);
        self.leave_detail(w, cx);
        self.market.welcome = None;
        self.target = None;
        self.channel_target = None;
        self.page = page;
        self.scroll.set_offset(Default::default());
        self.focus.focus(w, cx);
        cx.notify();
    }

    pub fn route_target(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        // 等待重启时保留最新直达请求；若取消或安装失败，下一份快照会继续处理。
        if self.installing() {
            return;
        }
        let Some((target, menu_focus)) = self.target.take() else {
            return;
        };
        if matches!(target, Target::Home) {
            return;
        }
        // 直达不能越过用户正在处理的确认或草稿。
        if self.draft().is_some() || self.market.sources.editing() || w.has_active_dialog(cx) {
            self.completed("请先完成当前编辑，再打开目标页面。".into(), cx);
            return;
        }
        // 同一插件只切分段，重新挂载会丢失搜索词等会话状态。
        if let Target::Settings(id) | Target::Diagnostic(id) = &target
            && let Some(detail) = &mut self.detail
            && detail.id == *id
        {
            if menu_focus.is_some() {
                detail.menu_focus = menu_focus;
                self.plugin_focus = None;
            }
            let diagnostics = matches!(target, Target::Diagnostic(_));
            if detail.diagnostics != diagnostics
                && self.commit_fields(w, cx)
                && self.set_diagnostics(diagnostics, cx)
            {
                self.scroll.set_offset(Default::default());
                cx.notify();
            }
            return;
        }
        if self.detail.is_some() {
            if !self.commit_fields(w, cx) {
                return;
            }
            if self.pending_actions() {
                self.target = Some((target, menu_focus));
                self.leave_when_ready(Leave::Back, w, cx);
                return;
            }
        }
        let id = match &target {
            Target::Home => return,
            Target::Welcome => {
                if self.market.welcome.is_none() {
                    self.switch_page(Page::Plugins, w, cx);
                    self.market.welcome = Some(Vec::new());
                    self.market.reset_search(w, cx);
                    self.open_discover(cx);
                }
                return;
            }
            Target::About => return self.switch_page(Page::About, w, cx),
            Target::PluginUpdates => {
                if self.store_busy() {
                    self.target = Some((target, menu_focus));
                } else {
                    self.switch_page(Page::Plugins, w, cx);
                    self.open_updates(w, cx);
                }
                return;
            }
            Target::Import(path) => {
                // 已在确认的操作先收到回执；多次唤起只保留最近一次。
                if self.store_request.is_some() {
                    self.target = Some((target, menu_focus));
                } else {
                    self.switch_page(Page::Plugins, w, cx);
                    self.open_package(path.clone(), w, cx);
                }
                return;
            }
            Target::Diagnostic(id) | Target::Settings(id) => id,
            Target::Channel(channel) => &channel.plugin,
        };
        let Some(plugin) = self.snapshot.plugins.iter().find(|p| p.id == *id) else {
            if self.snapshot.scanning {
                self.target = Some((target, menu_focus));
            } else {
                self.error = Some(format!("找不到插件「{id}」").into());
                self.navigate(Page::Plugins, w, cx);
            }
            return;
        };
        if let Target::Channel(channel) = &target
            && plugin.health.running()
        {
            self.go_channel(channel.clone(), w, cx);
        } else {
            // 从发现直达设置只收起商店浮层，原列表的滚动位置交给详情保存。
            let settings = matches!(target, Target::Settings(_));
            if self.page == Page::Plugins && self.detail.is_none() && settings {
                self.close_drawer(w, cx);
            } else {
                // 直达设置或诊断不在后台请求发现列表，返回时才加载。
                self.switch_page(Page::Plugins, w, cx);
            }
            self.open_plugin(id.clone(), !settings, menu_focus, w, cx);
            if let Target::Channel(channel) = target {
                self.channel_target = Some(channel);
            }
        }
    }
}
