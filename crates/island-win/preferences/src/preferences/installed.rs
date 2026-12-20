use super::{Command, Panel, navigation::Leave, ui::*};
use gpui::{ClipboardItem, Div, Pixels, Window, div, prelude::*};
use gpui_component::{Disableable, button::ButtonVariants, tooltip::Tooltip};
use island_core::prefs::{
    PluginHealth, Subpage,
    store::Action,
    window::{Open, Plugin, PluginSource},
};

// 诊断是宿主分段，不占插件的子页 ID。动态页迟到或重排时，不能跟着旧下标切页。
fn selected_tab(tabs: &[Subpage], saved: &mut Option<String>, diagnostics: bool) -> usize {
    if diagnostics {
        return tabs.len().max(1);
    }
    if let Some(i) = tabs.iter().position(|tab| Some(&tab.id) == saved.as_ref()) {
        return i;
    }
    if let Some(first) = tabs.first() {
        *saved = Some(first.id.clone());
    }
    0
}

impl Panel {
    pub(super) fn installed_detail(
        &mut self,
        width: Pixels,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let c = self.colors;
        let snapshot = self.snapshot.clone();
        let back = icon_button("back-plugin", "\u{e72b}", "返回")
            .on_click(cx.listener(|p, _, w, cx| p.back(w, cx)));
        let Some(detail) = self.detail.as_mut() else {
            return column();
        };
        // 列表摘要没有完整设置和日志；切换插件时先等本次选择的详情快照。
        let Some(plugin) = snapshot
            .plugins
            .iter()
            .find(|p| p.id == detail.id)
            .filter(|p| snapshot.detail.as_ref() == Some(&p.id))
        else {
            return row().child(back).child(caption(c, "正在读取插件详情…"));
        };
        let session = snapshot
            .session
            .as_ref()
            .filter(|s| s.plugin == plugin.id && plugin.health.running());
        let error = session.and_then(|s| s.error.as_deref());
        let feedback = error.map(|e| info_bar(c, Severity::Error, e.to_owned()));
        let page = session.and_then(|s| s.page.as_ref());
        let body = column().gap(space::LG);
        if let Some(session) = session
            && page.is_some_and(|page| page.subview.is_some())
        {
            return body
                .children(feedback)
                .child(self.business(plugin, session, 0, width, w, cx));
        }

        let tabs = page.map_or(&[][..], |page| page.tabs.as_slice());
        let selected = selected_tab(tabs, &mut detail.tab, detail.diagnostics);
        let mut labels: Vec<_> = tabs.iter().map(|tab| tab.title.clone().into()).collect();
        if labels.is_empty() {
            labels.push("设置".into());
        }
        let diagnostics = labels.len();
        labels.push("渠道与诊断".into());
        let panel = cx.weak_entity();
        let rendered = page.cloned();
        let switch = selector(
            key(("plugin-tabs", &plugin.id)),
            labels,
            selected,
            move |i, w, cx| {
                if i == selected {
                    return;
                }
                let _ = panel.update(cx, |p, cx| {
                    if !p.commit_fields(w, cx) || !p.set_diagnostics(i == diagnostics, cx) {
                        return;
                    }
                    if let Some(detail) = &mut p.detail {
                        detail.tab = rendered
                            .as_ref()
                            .and_then(|page| page.tabs.get(i))
                            .map(|t| t.id.clone());
                        p.scroll.set_offset(Default::default());
                        cx.notify();
                    }
                });
            },
        );
        let mut body = body
            .child(
                row()
                    .gap(space::MD)
                    .child(back)
                    .child(self.installed_identity(plugin, cx).flex_1()),
            )
            .children(self.health_bar(plugin, cx))
            .when_some(snapshot.store.error.clone(), |d, error| {
                d.child(info_bar(c, Severity::Error, error))
            })
            .child(
                div()
                    .w(layout::PLUGIN_TAB * (diagnostics + 1))
                    .max_w_full()
                    .child(switch),
            )
            .children(feedback);
        if selected == diagnostics {
            // 诊断不绘制业务控件，也要接收当前会话的页面、拒绝和空闲回执。
            self.fields.begin(
                key(("diagnostics", &plugin.id)),
                &snapshot,
                session,
                self.received,
            );
            return body.child(self.channel_diagnostics(plugin, width, cx));
        }
        if let Some(generation) = plugin.generation {
            for (source, &enabled) in &plugin.notification_sources {
                let (label, description) = if source == "*" {
                    (
                        "接收所有应用的系统通知".to_owned(),
                        "允许插件读取新通知的标题和内容。已由专属插件或指定订阅接收的通知会自动跳过。",
                    )
                } else {
                    (
                        format!("接收 {source} 的系统通知"),
                        "允许插件读取新通知的标题和内容。请在应用中开启 Windows 通知。",
                    )
                };
                let source = source.clone();
                let switch = toggle(
                    key(("notification", generation, &source)),
                    label.clone(),
                    enabled,
                    snapshot.config_error.is_some(),
                    cx.listener(move |p, &on, _, cx| {
                        p.send(
                            Command::NotificationSource(generation, source.clone(), on),
                            cx,
                        )
                    }),
                );
                body = body.child(group(c).child(setting(c, label, Some(description), switch)));
            }
        }
        let shortcuts = self.plugin_shortcuts(plugin, cx);
        if let Some(session) = session.filter(|_| !tabs.is_empty()) {
            return body
                .child(self.business(plugin, session, selected, width, w, cx))
                .children(shortcuts);
        }
        // 首次挂载失败仍可改 Header 声明的设置；停用和隔离时不等待动态页。
        if plugin.health.running()
            && plugin.dynamic_preferences
            && page.is_none()
            && error.is_none()
        {
            body.child(caption(c, "正在加载插件设置…"))
        } else if plugin.schema.is_empty() {
            body.when(
                plugin.notification_sources.is_empty() && shortcuts.is_none(),
                |d| d.child(empty(c, "\u{e713}", "此插件没有可调整的设置")),
            )
        } else {
            body.child(self.settings(plugin, w, cx))
        }
        .children(shortcuts)
    }

    fn installed_identity(&self, plugin: &Plugin, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let image = plugin.image.as_deref().and_then(|i| self.images.get(i));
        let pending = self.pending_actions();
        let meta = [
            plugin.author.as_deref().unwrap_or_default(),
            &plugin.version,
            &plugin.id,
        ]
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let tip = format!("{}\n{meta}", plugin.name);
        let mut header = row()
            .gap(space::MD)
            .child(tile_icon(
                c,
                &plugin.id,
                plugin.icon.as_ref(),
                image,
                tile::ICON,
            ))
            .child(
                column()
                    .flex_1()
                    .gap_0()
                    .child(title(plugin.name.clone()).truncate())
                    .child(caption(c, meta).truncate())
                    .id("installed-identity")
                    .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx)),
            );
        if !matches!(plugin.health, PluginHealth::SafeMode { .. }) {
            let id = plugin.id.clone();
            header = header.child(row().flex_none().child("启用").child(toggle(
                key(("enable", &id)),
                format!("启用「{}」", plugin.name),
                plugin.policy.enabled,
                self.snapshot.config_error.is_some() || pending,
                cx.listener(move |p, &enabled, w, cx| {
                    if p.commit_fields(w, cx) {
                        if enabled {
                            p.send(Command::Enable(id.clone(), true), cx);
                        } else {
                            p.leave_when_ready(Leave::Disable, w, cx);
                        }
                    }
                }),
            )));
        }
        if self.snapshot.store.managed.contains(plugin.id.as_ref()) {
            let uninstall = cx.listener(move |p, _, w, cx| {
                if p.commit_fields(w, cx) {
                    p.leave_when_ready(Leave::Uninstall, w, cx);
                }
            });
            header = header.child(
                button("uninstall-plugin", "卸载")
                    .danger()
                    .outline()
                    .disabled(self.store_busy() || pending)
                    .on_click(uninstall),
            );
        } else if matches!(plugin.source_kind, PluginSource::Local(_)) {
            let remove = cx.listener(move |p, _, w, cx| {
                if p.commit_fields(w, cx) {
                    p.leave_when_ready(Leave::Uninstall, w, cx);
                }
            });
            header = header.child(
                button("remove-local-plugin", "移除")
                    .danger()
                    .outline()
                    .disabled(self.snapshot.config_error.is_some() || pending)
                    .on_click(remove),
            );
        }
        header
    }

    pub fn change_installation(&mut self, change: Leave, w: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        let id = &detail.id;
        let Some(plugin) = self.snapshot.plugins.iter().find(|p| p.id == *id) else {
            return;
        };
        if matches!(change, Leave::Disable) {
            self.send(Command::Enable(id.clone(), false), cx);
        } else if self.snapshot.store.managed.contains(id.as_ref()) {
            self.confirm(
                format!("卸载「{}」？", plugin.name),
                format!("将停止并移除插件 {id}。设置、渠道策略、停放位置和本机凭据会保留。重装同一签名的插件后会沿用已选的系统通知来源。"),
                "卸载",
                Command::Store(Action::Uninstall(id.to_string())),
                w,
                cx,
            );
        } else if let PluginSource::Local(entry) = &plugin.source_kind {
            self.confirm(
                format!("移除本地插件「{}」？", plugin.name),
                "将停止运行并从配置中移除此本地插件路径，不会删除磁盘上的源码文件。设置、渠道策略、停放位置和本机凭据会保留。".into(),
                "移除",
                Command::RemoveLocalPlugin(entry.clone()),
                w,
                cx,
            );
        }
    }

    fn health_bar(&self, plugin: &Plugin, cx: &Context<Self>) -> Option<Div> {
        use PluginHealth::*;
        let c = self.colors;
        Some(match &plugin.health {
            Running => return None,
            Disabled => info_bar(
                c,
                Severity::Info,
                if plugin.policy.enabled {
                    "插件尚未运行，设置和渠道策略将在运行后生效。"
                } else {
                    "插件已在配置中停用，设置和渠道策略将在启用后生效。"
                },
            ),
            Warning {
                recent_errors,
                watchdog_hits,
                abandoned_generations,
            } => info_bar(
                c,
                Severity::Warning,
                format!(
                    "运行警告：近期错误 {recent_errors} 次，响应超时 {watchdog_hits} 次，已放弃 {abandoned_generations} 个代次。"
                ),
            ),
            Fatal { error } => info_bar(c, Severity::Error, format!("插件因错误停止运行：{error}"))
                .line_clamp(typography::ERROR_LINES),
            Unloaded { reason, .. } => {
                info_bar(c, Severity::Error, format!("插件未加载：{reason}"))
                    .line_clamp(typography::ERROR_LINES)
            }
            SafeMode { reason, .. } => {
                let id = plugin.id.clone();
                let name = plugin.name.clone();
                let retry = self.action(
                    "retry-plugin",
                    "解除隔离并重试",
                    Command::Retry(id.clone()),
                    cx,
                );
                let disable = button("disable-plugin", "永久停用")
                    .disabled(self.snapshot.config_error.is_some())
                    .on_click(cx.listener(move |p, _, w, cx| {
                        p.confirm(
                            format!("永久停用「{name}」？"),
                            "重启后仍将停用此插件。你可以随时手动启用。".into(),
                            "永久停用",
                            Command::Enable(id.clone(), false),
                            w,
                            cx,
                        );
                    }));
                info_bar(
                    c,
                    Severity::Warning,
                    format!("安全模式已隔离此插件：{reason}"),
                )
                .child(retry.primary())
                .child(disable)
            }
        })
    }

    fn channel_diagnostics(
        &mut self,
        plugin: &Plugin,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let target = self
            .channel_target
            .as_ref()
            .filter(|id| id.plugin == plugin.id);
        let entries: Vec<_> = plugin
            .channels(target)
            .filter(|ch| target.is_none_or(|id| &*id.channel == ch.name))
            .map(|ch| (plugin, ch))
            .collect();
        let filtered = target.is_some();
        let heading = row().child(heading("渠道").flex_1()).when(filtered, |d| {
            d.child(
                button("show-all-channels", "显示全部渠道").on_click(cx.listener(|p, _, w, cx| {
                    p.channel_target = None;
                    p.scroll.set_offset(Default::default());
                    p.focus.focus(w, cx);
                    cx.notify();
                })),
            )
        });
        let channels = column().child(heading).child(if entries.is_empty() {
            caption(self.colors, "没有符合条件的渠道")
        } else {
            self.channel_cards(width, entries, cx)
        });
        let diagnostics = self.plugin_diagnostics(plugin, cx);
        let body = column().gap(space::LG);
        // 离线渠道直达时优先目标卡；诊断直达时不能让长渠道列表挡住日志和重载。
        if filtered {
            body.child(channels).child(diagnostics)
        } else {
            body.child(diagnostics).child(channels)
        }
    }

    fn plugin_diagnostics(&self, plugin: &Plugin, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let id = plugin.id.clone();
        let copy = button("copy-plugin-log", "复制日志")
            .tooltip("复制完整日志")
            .disabled(plugin.log.is_empty())
            .on_click(cx.listener(move |p, _, _, cx| {
                if p.snapshot.detail.as_ref() == Some(&id)
                    && let Some(source) = p.snapshot.plugins.iter().find(|s| s.id == id)
                    && !source.log.is_empty()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(source.log.clone()));
                    p.completed("已复制日志".into(), cx);
                }
            }));
        let mut actions = row()
            .flex_wrap()
            .child(heading("诊断").flex_1())
            .child(copy);
        let source = &plugin.source;
        let can_open_source = match plugin.source_kind {
            PluginSource::Local(_) => true,
            PluginSource::Development => self
                .snapshot
                .dev_root
                .as_ref()
                .is_some_and(|root| source.starts_with(root)),
            PluginSource::Managed => false,
        };
        if can_open_source
            && source
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
        {
            actions = actions
                .child(self.action(
                    "open-source",
                    "打开源码",
                    Command::Open(Open::Source(source.clone())),
                    cx,
                ))
                .child(self.action("open-logs", "日志目录", Command::Open(Open::Logs), cx));
        }
        if !matches!(plugin.health, PluginHealth::SafeMode { .. }) {
            actions = actions.child(
                self.action(
                    "reload-plugin",
                    "重载插件",
                    Command::Reload(plugin.id.clone()),
                    cx,
                )
                .disabled(
                    !plugin.policy.enabled
                        || matches!(plugin.health, PluginHealth::Disabled)
                        || self.pending_actions(),
                ),
            );
        }
        // 快照日志按时间倒序；只排版最近几行，复制时再取全文。
        let logs = if plugin.log.is_empty() {
            caption(c, "暂无日志")
        } else {
            column()
                .gap_0()
                .children(plugin.log.lines().take(4).map(|line| {
                    caption(c, line.to_owned())
                        .font_family(typography::FONTS.mono)
                        .truncate()
                }))
        };
        card(c).child(actions).child(logs)
    }
}

#[test]
fn detail_selection_survives_loading_and_reordering() {
    let tab = |id: &str| Subpage {
        id: id.into(),
        title: "同名".into(),
        actions: vec![],
        children: vec![],
    };
    let mut saved = None;
    assert_eq!(selected_tab(&[], &mut saved, true), 1);
    let mut tabs = [tab("a"), tab("b")];
    assert_eq!(selected_tab(&tabs, &mut saved, true), 2);
    assert_eq!(selected_tab(&tabs, &mut saved, false), 0);
    tabs.swap(0, 1);
    assert_eq!(selected_tab(&tabs, &mut saved, false), 1);
    assert_eq!(selected_tab(&tabs[..1], &mut saved, false), 0);
    assert_eq!(saved.as_deref(), Some("b"));
}
