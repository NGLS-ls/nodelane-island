use super::{Command, panel::Panel, ui::*};
use gpui::{prelude::*, *};
use gpui_base::{Radio, RadioGroup};
use gpui_component::{
    Disableable, Icon, IconName, Sizable, button::ButtonVariants, progress::Progress,
    tooltip::Tooltip,
};
use island_core::{
    DockPosition, Hotkey, HotkeyConfig, IslandScale, MinimalThreshold, MonitorPolicy,
    ReducedMotionPolicy,
    prefs::{
        PluginHealth,
        window::{AppUpdate, Open, UpdateStage},
    },
    stage::WindowMode,
};
use std::sync::{Arc, LazyLock};

pub(super) const AUTO_HIDE_HINT: &str =
    "鼠标移出 3 秒后缩成小黑条，在黑条上停稳 0.2 秒即可恢复。显示提醒时不会隐藏。";

// 选中项和写回共用同一张表，不依赖策略枚举的声明顺序。
fn selected_index<T: Eq, L>(options: &[(T, L)], value: T) -> usize {
    options
        .iter()
        .position(|(item, _)| *item == value)
        .expect("选项须包含当前策略")
}

pub(super) fn monitor_options(
    env: &island_core::prefs::window::Environment,
) -> Vec<(MonitorPolicy, SharedString)> {
    let mut options = vec![
        (MonitorPolicy::Cursor, "跟随光标".into()),
        (MonitorPolicy::Foreground, "跟随前台窗口".into()),
        (MonitorPolicy::Primary, "主显示器".into()),
    ];
    for (i, info) in env.monitors.iter().enumerate() {
        let choice = MonitorPolicy::Monitor(info.id);
        if options.iter().all(|(existing, _)| *existing != choice) {
            options.push((choice, info.label(i + 1).into()));
        }
    }
    if let policy @ MonitorPolicy::Monitor(_) = env.monitor_policy
        && options.iter().all(|(existing, _)| *existing != policy)
    {
        options.push((policy, "已断开的显示器".into()));
    }
    options
}

fn policy<T: Copy + Eq + 'static, S: Into<SharedString>>(
    label: &'static str,
    value: T,
    options: impl IntoIterator<Item = (T, S)>,
    command: fn(T) -> Command,
    locked: bool,
    cx: &Context<Panel>,
) -> Div {
    let (values, names): (Vec<T>, Vec<SharedString>) = options
        .into_iter()
        .map(|(v, name)| (v, name.into()))
        .unzip();
    let selected = values
        .iter()
        .position(|item| *item == value)
        .expect("选项须包含当前策略");
    combo(
        key(label),
        label,
        names,
        selected,
        locked,
        cx.processor(move |p, i: usize, _, cx| p.send(command(values[i]), cx)),
    )
}

fn dock_position(
    c: Colors,
    position: DockPosition,
    locked: bool,
    w: &mut Window,
    cx: &mut Context<Panel>,
) -> Div {
    use DockPosition::*;
    let options = [
        (TopLeft, "上左"),
        (TopCenter, "上中"),
        (TopRight, "上右"),
        (LeftCenter, "左侧居中"),
        (RightCenter, "右侧居中"),
        (BottomLeft, "下左"),
        (BottomCenter, "下中"),
        (BottomRight, "下右"),
    ];
    let focus = w
        .use_keyed_state("dock-focus", cx, |_, cx| options.map(|_| cx.focus_handle()))
        .read(cx)
        .clone();
    let (label, marker) = match position {
        TaskbarLeft => ("任务栏左侧".to_owned(), Some(0.)),
        TaskbarRight => ("任务栏右侧".to_owned(), Some(1.)),
        Custom { edge, offset } => {
            use island_core::DockEdge::*;
            let side = match edge {
                Top => "顶部",
                Bottom => "底部",
                Left => "左侧",
                Right => "右侧",
            };
            (
                format!("{side} · {}%", (offset + 50) / 100),
                Some(f32::from(offset) / 10000.),
            )
        }
        _ => (
            options[selected_index(&options, position)].1.to_owned(),
            None,
        ),
    };
    let pill = |side: bool, selected: bool| {
        let ink = if selected { c.accent } else { c.secondary };
        let size = control::DOCK_PILL;
        div()
            .w(if side { size.height } else { size.width })
            .h(if side { size.width } else { size.height })
            .rounded_full()
            .border(stroke::LINE)
            .border_color(ink)
            .when(selected, |d| d.bg(ink))
    };
    let mut pills: Vec<_> = options
        .into_iter()
        .enumerate()
        .map(|(i, (value, label))| {
            let selected = value == position;
            let side = value.edge().vertical();
            let choose = cx
                .listener(move |p, _: &ClickEvent, _, cx| p.send(Command::DockPosition(value), cx));
            Radio::new(i)
                .track_focus(&focus[i])
                .set_position(i + 1, options.len())
                .accessibility_label(label)
                .checked(selected)
                .disabled(locked)
                .flex()
                .items_center()
                .justify_center()
                .h(if side { control::HEIGHT } else { px(24.) })
                .rounded(radius::ITEM)
                .border(stroke::LINE)
                .border_color(transparent_black())
                .focus_visible(|s| s.border_color(c.accent))
                .when(!locked, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(tint(c.accent)))
                        .active(|s| s.bg(c.pressed))
                        .tooltip(move |w, cx| Tooltip::new(label).build(w, cx))
                })
                .child(pill(side, selected))
                .on_change(move |_, e, w, cx| choose(e, w, cx))
                .into_any_element()
        })
        .collect();
    // 中央留空，不占单选组序号。自定义位置单独标记，八个预设都能直接选回。
    pills.insert(4, div().into_any_element());
    let screen = RadioGroup::new("dock-position")
        .aria_label(format!("停靠区位置，{label}"))
        .relative()
        .grid()
        .grid_cols(3)
        .w(control::DOCK_SCREEN)
        .p(space::XXS)
        .rounded(radius::CARD)
        .bg(c.stage)
        .border(stroke::LINE)
        .border_color(c.secondary)
        .children(pills)
        .when_some(marker, |screen, t| {
            use island_core::DockEdge::*;
            let edge = position.edge();
            let along = |span: Pixels| {
                (span * t - control::DOCK_PILL.width / 2.)
                    .clamp(space::XXS, span - control::DOCK_PILL.width - space::XXS)
            };
            let marker = pill(edge.vertical(), true).absolute();
            let marker = if edge.vertical() {
                marker.top(along(px(80.) + space::XXS * 2.))
            } else {
                marker.left(along(control::DOCK_SCREEN))
            };
            screen.child(match edge {
                Top => marker.top(space::XS),
                Bottom => marker.bottom(space::XS),
                Left => marker.left(space::XS),
                Right => marker.right(space::XS),
            })
        });
    // 单选组默认按一维顺序切换；方向键在示意图中按行列移动，边缘不跨行。
    let screen = screen.capture_key_down(cx.listener(move |p, e: &KeyDownEvent, w, cx| {
        if locked || e.keystroke.modifiers.modified() {
            return;
        }
        let Some(i) = focus.iter().position(|f| f.is_focused(w)) else {
            return;
        };
        let next = match e.keystroke.key.as_str() {
            "up" => [0, 1, 2, 0, 2, 3, 1, 4][i],
            "down" => [3, 6, 4, 5, 7, 5, 6, 7][i],
            "left" => [0, 0, 1, 3, 3, 5, 5, 6][i],
            "right" => [1, 2, 2, 4, 4, 6, 7, 7][i],
            _ => return,
        };
        w.prevent_default();
        cx.stop_propagation();
        if next != i {
            w.focus(&focus[next], cx);
            p.send(Command::DockPosition(options[next].0), cx);
        }
    }));
    let stand = |width, height| div().w(width).h(height).rounded_full().bg(c.secondary);
    focus_target(row())
        .gap(space::LG)
        .when(locked, |r| r.opacity(0.5))
        .child(label)
        .child(
            column()
                .gap_0()
                .items_center()
                .child(screen)
                .child(stand(space::XS, space::XS))
                .child(stand(control::HEIGHT, stroke::STRONG)),
        )
}

fn project_links(c: Colors, notify: impl Fn(&str, &mut Window, &mut App) + 'static) -> Div {
    const QQ_GROUP: &str = "1137977195";
    static QQ: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../qq.png").to_vec(),
        ))
    });
    let card = |mark: AnyElement,
                background: Hsla,
                label: &'static str,
                address: &'static str,
                hint: String,
                action| {
        let badge = row()
            .size(tile::ICON_COMPACT)
            .rounded(radius::CARD)
            .bg(background)
            .justify_center()
            .child(mark);
        let top = row().w_full().justify_between().child(badge).child(
            Icon::new(action)
                .with_size(space::LG)
                .text_color(c.secondary),
        );
        let text = column()
            .gap(space::XS)
            .child(heading(label))
            .child(caption(c, address));
        tile_link(c, label, hint).child(top).child(text)
    };
    let link = |mark, ink, label, address, url: &'static str| {
        let mark = Icon::new(mark).with_size(space::XL).text_color(ink);
        group(c)
            .id(url)
            .tooltip(move |w, cx| Tooltip::new(url).build(w, cx))
            .child(
                card(
                    mark.into_any_element(),
                    tint(ink),
                    label,
                    address,
                    format!("{label}：{url}"),
                    IconName::ExternalLink,
                )
                .on_click(move |_, _, cx| cx.open_url(url)),
            )
    };
    let copy = card(
        img(QQ.clone()).size(space::XL).into_any_element(),
        white(),
        "QQ 交流群",
        QQ_GROUP,
        format!("复制 QQ 群号 {QQ_GROUP}"),
        IconName::Copy,
    )
    .on_click(move |_, w, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(QQ_GROUP.into()));
        notify("已复制 QQ 群号", w, cx);
    });
    div()
        .grid()
        .grid_cols(3)
        .gap(space::MD)
        .w_full()
        .child(link(
            IconName::Github,
            c.text,
            "GitHub 开源仓库",
            "Wy2926/nodelane-island",
            "https://github.com/Wy2926/nodelane-island",
        ))
        .child(link(
            IconName::Globe,
            c.accent,
            "官方网站",
            "island.nodelane.net",
            "https://island.nodelane.net/",
        ))
        .child(
            group(c)
                .id("qq")
                .tooltip(|w, cx| Tooltip::new("复制群号").build(w, cx))
                .child(copy),
        )
}

impl Panel {
    fn app_update(&self, compact: bool, cx: &Context<Self>) -> Div {
        static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Ico,
                include_bytes!(concat!(env!("OUT_DIR"), "/island.ico")).to_vec(),
            ))
        });
        let c = self.colors;
        let env = &self.snapshot.environment;
        let action = |id, label, command: Command| {
            button(id, label)
                .disabled(self.update_pending())
                .on_click(cx.listener(move |panel, e: &ClickEvent, _, cx| {
                    // 快照可能在两次点击之间换掉原位按钮，连击不得取消下载或误重启。
                    if e.click_count() <= 1 {
                        panel.send(command.clone(), cx);
                    }
                }))
        };
        let mut actions = row().flex_wrap();
        if matches!(
            env.update,
            AppUpdate::Idle | AppUpdate::Unpublished | AppUpdate::Current | AppUpdate::Failed(_)
        ) {
            actions =
                actions.child(action("check-update", "检查更新", Command::CheckUpdate).primary());
        }
        let mut progress = None;
        let mut hint = None;
        let status = match &env.update {
            AppUpdate::Disabled => String::new(),
            AppUpdate::Idle => "尚未检查更新".into(),
            AppUpdate::Checking => "正在检查更新…".into(),
            AppUpdate::Unpublished => "尚未发布稳定版".into(),
            AppUpdate::Current => "已是最新版本".into(),
            AppUpdate::Failed(_) => "更新失败，请重新检查".into(),
            AppUpdate::Installing => "正在更新，请按 Windows 提示操作…".into(),
            AppUpdate::Available(installer, _, stage) => {
                let version = &installer.version;
                let total = byte_size(installer.size);
                match *stage {
                    UpdateStage::Offered => {
                        actions = actions.child(
                            action(
                                "download-update",
                                "下载更新",
                                Command::DownloadUpdate(installer.clone()),
                            )
                            .primary(),
                        );
                        hint = Some("下载期间可继续使用，完成后再选择安装时间。");
                        format!("可更新至 v{version} · {total}")
                    }
                    UpdateStage::Downloading {
                        id,
                        received,
                        bytes_per_second,
                    } => {
                        actions = actions.child(action(
                            "cancel-download",
                            "取消下载",
                            Command::CancelDownload(id),
                        ));
                        let percent = received * 100 / installer.size;
                        let size = format!("{percent}% · {} / {total}", byte_size(received));
                        let speed = format!("{}/s", byte_size(bytes_per_second));
                        let bar = Progress::new("download-progress")
                            .with_size(field::METER_HEIGHT)
                            .color(c.accent)
                            .accessibility_label(format!("更新下载进度 {size}，{speed}"))
                            .value(percent as f32);
                        progress = Some(
                            column().child(bar).child(
                                row()
                                    .justify_between()
                                    .child(caption(c, size))
                                    .child(caption(c, speed)),
                            ),
                        );
                        format!("正在下载 v{version}")
                    }
                    UpdateStage::Verifying => format!("正在验证 v{version} 安装包…"),
                    UpdateStage::Ready | UpdateStage::OnExit => {
                        let scheduled = *stage == UpdateStage::OnExit;
                        let label = if scheduled {
                            "取消安排"
                        } else {
                            "退出时更新"
                        };
                        actions = actions
                            .child(action(
                                "update-on-exit",
                                label,
                                Command::UpdateOnExit(installer.clone(), !scheduled),
                            ))
                            .child(
                                action(
                                    "install-update",
                                    "立即重启更新",
                                    Command::InstallUpdate(installer.clone()),
                                )
                                .primary(),
                            );
                        hint = Some(if scheduled {
                            "从托盘退出应用后将自动安装。关闭偏好窗口不会触发更新。"
                        } else {
                            "选择「退出时更新」后，从托盘退出即可安装，应用不会自动重启。"
                        });
                        if scheduled {
                            format!("已安排退出时更新至 v{version}")
                        } else {
                            format!("v{version} 已下载并验证")
                        }
                    }
                }
            }
        };
        let name = row().flex_wrap().child(title("NodeLane Island")).child(
            div()
                .font_weight(typography::EMPHASIS)
                .child(format!("v{}", env.version))
                .bg(c.pressed)
                .rounded_full()
                .px(space::INSET)
                .py(space::XXS),
        );
        let state = row()
            .text_color(c.secondary)
            .when(
                matches!(
                    env.update,
                    AppUpdate::Current
                        | AppUpdate::Available(_, _, UpdateStage::Ready | UpdateStage::OnExit)
                ),
                |r| {
                    r.child(
                        Icon::new(IconName::CircleCheck)
                            .with_size(space::LG)
                            .text_color(c.positive),
                    )
                },
            )
            .child(status);
        let brand = row()
            .gap(space::LG)
            .child(img(LOGO.clone()).flex_shrink_0().size(if compact {
                tile::ICON_DETAIL
            } else {
                layout::ABOUT_LOGO
            }))
            .child(
                column()
                    .gap(space::XS)
                    .child(name)
                    .when(!matches!(env.update, AppUpdate::Disabled), |d| {
                        d.child(state)
                    }),
            );
        let mut header = group(c)
            .bg(linear_gradient(
                110.,
                linear_color_stop(c.elevated, 0.2),
                linear_color_stop(c.elevated.blend(tint(c.accent)), 1.),
            ))
            .p(if compact { space::LG } else { space::XL })
            .gap(space::LG)
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .gap(space::LG)
                    .py(if compact { space::XS } else { space::MD })
                    .child(brand)
                    .child(actions),
            )
            .children(progress);
        if let AppUpdate::Available(_, notes, _) = &env.update {
            header = header
                .when(!notes.trim().is_empty(), |el| {
                    el.child(divider(c)).child(notes.trim().to_owned())
                })
                .when_some(hint, |el, text| el.child(caption(c, text)));
        }
        if let AppUpdate::Failed(error) = &env.update {
            header = header.child(info_bar(c, Severity::Warning, error.clone()));
        }
        header
    }

    fn window_hide(&self, mode: WindowMode, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let policy = &self.snapshot.environment.hide_policy;
        let locked = self.snapshot.config_error.is_some();
        let (label, hint, enabled, apps) = match mode {
            WindowMode::Fullscreen => (
                "全屏时隐藏 NodeLane Island",
                "白名单应用全屏时，岛照常显示。",
                policy.fullscreen,
                &policy.fullscreen_allowlist,
            ),
            WindowMode::Maximized => (
                "最大化时隐藏 NodeLane Island",
                "非白名单应用最大化时，工作区内的停靠区缩成小黑条，悬停即可恢复。任务栏内照常显示。",
                policy.maximized,
                &policy.maximized_allowlist,
            ),
        };
        let add = button(key(("allow", mode)), "添加应用…")
            .accessibility_label(format!("{label}，添加白名单应用"))
            .tooltip("选择 .exe 文件，同名应用均生效")
            .disabled(locked || self.picking)
            .on_click(cx.listener(move |p, _, w, cx| p.pick(Pick::Application(mode), w, cx)));
        let switch = toggle(
            label,
            label,
            enabled,
            locked,
            cx.listener(move |p, &value, _, cx| p.send(Command::WindowHide(mode, value), cx)),
        );
        let controls = row().gap(space::LG).child(add).child(switch);
        column()
            .gap_0()
            .child(setting(c, label, Some(hint), controls))
            .when(!apps.is_empty(), |d| {
                let tags = apps.iter().map(|name| {
                    let name = name.clone();
                    let remove = icon_button(
                        key((mode, &name)),
                        "\u{e711}",
                        format!("从「{label}」白名单移除 {name}"),
                    )
                    .disabled(locked);
                    row()
                        .max_w_full()
                        .rounded(radius::CONTROL)
                        .bg(c.pressed)
                        .pl(space::INSET)
                        .child(div().min_w_0().truncate().child(name.clone()))
                        .child(remove.on_click(cx.listener(move |p, _, _, cx| {
                            p.send(Command::AllowApp(mode, name.clone(), false), cx)
                        })))
                });
                d.child(
                    row()
                        .flex_wrap()
                        .px(space::CARD_X)
                        .pb(space::CARD_Y)
                        .children(tags),
                )
            })
    }

    pub(super) fn environment(&self, w: &mut Window, cx: &mut Context<Self>) -> Div {
        let c = self.colors;
        let env = &self.snapshot.environment;
        let locked = self.snapshot.config_error.is_some();
        let position = dock_position(c, env.dock_position, locked, w, cx);
        let switch = |label: &'static str, description, checked, command: fn(bool) -> Command| {
            setting(
                c,
                label,
                description,
                toggle(
                    label,
                    label,
                    checked,
                    locked,
                    cx.listener(move |p, &value, _, cx| p.send(command(value), cx)),
                ),
            )
        };
        let monitor = policy(
            "目标显示器",
            env.monitor_policy,
            monitor_options(env),
            Command::Monitor,
            locked,
            cx,
        )
        .w(control::MONITOR_COMBO);
        let scale = policy(
            "岛的缩放",
            env.scale,
            IslandScale::options().map(|s| match s.percent() {
                Some(p) => (s, format!("{p}%")),
                None => (s, "跟随系统".into()),
            }),
            Command::Scale,
            locked,
            cx,
        );
        let threshold = policy(
            "精简触发长度",
            env.minimal_threshold,
            MinimalThreshold::options().map(|t| match t.percent() {
                Some(p) => (t, format!("工作区的 {p}%")),
                None => (t, "可用长度上限".into()),
            }),
            Command::MinimalThreshold,
            locked,
            cx,
        );
        let motion = policy(
            "降低动态效果",
            env.reduced_motion,
            [
                (ReducedMotionPolicy::System, "跟随系统"),
                (ReducedMotionPolicy::Reduced, "始终降低动态"),
                (ReducedMotionPolicy::Full, "始终完整动效"),
            ],
            Command::Motion,
            locked,
            cx,
        );
        let system = if self.system_reduced { "关" } else { "开" };
        let effective = if self.reduced {
            "降低动态"
        } else {
            "完整动效"
        };
        let dock = group(c)
            .child(setting(
                c,
                "目标显示器",
                Some("只影响停靠区，拖出的插件留在放置位置。"),
                monitor,
            ))
            .child(divider(c))
            .child(setting(
                c,
                "停靠区位置",
                Some("点击示意图选择位置，或右键拖动停靠区到屏幕边缘或底部任务栏的左、右侧。"),
                position,
            ))
            .child(divider(c))
            .child(setting(
                c,
                "岛的缩放",
                Some("选定百分比后，岛的大小不再随系统缩放变化。"),
                scale,
            ))
            .child(divider(c))
            .child(setting(
                c,
                "精简触发长度",
                Some("横排按工作区宽度、竖排按高度计算。超出时逐个精简低优先级活动。"),
                threshold,
            ));

        let behavior = group(c)
            .child(switch(
                "避让关闭按钮",
                Some("停靠在顶部时，自动让开窗口和标签页的关闭按钮。贴在桌面顶栏时保持原位。"),
                env.avoid_close_buttons,
                Command::AvoidCloseButtons,
            ))
            .child(divider(c))
            .child(switch(
                "鼠标停留时展开",
                Some("鼠标在活动上停稳 0.3 秒后展开，经过时不会展开。单击可立即展开。"),
                env.expand_on_hover,
                Command::ExpandOnHover,
            ))
            .child(divider(c))
            .child(setting(
                c,
                "降低动态效果",
                Some(&format!("系统动画：{system} · 当前：{effective}")),
                row()
                    .flex_wrap()
                    .child(self.action("accessibility", "系统设置", Command::Accessibility, cx))
                    .child(motion),
            ));

        let hiding = group(c)
            .child(switch(
                "自动隐藏停靠区",
                Some(AUTO_HIDE_HINT),
                env.auto_hide_dock,
                Command::AutoHideDock,
            ))
            .child(divider(c))
            .child(self.window_hide(WindowMode::Fullscreen, cx))
            .child(divider(c))
            .child(self.window_hide(WindowMode::Maximized, cx))
            .child(divider(c))
            .child(switch(
                "截图中隐藏 NodeLane Island",
                Some("开启后，截图和录屏中不显示岛。"),
                env.hide_policy.screenshot,
                Command::ScreenshotHide,
            ));

        // 改绑冲突时 Windows 可能仍保留旧键，实际生效值只取注册结果。
        let hotkey = env.hotkey;
        let active = match env.active_hotkey {
            Some(key) => format!("当前生效：{key}"),
            None if hotkey.enabled => "当前未注册".into(),
            None => "已停用".into(),
        };
        let focus_label = "使用快捷键聚焦 NodeLane Island";
        let enabled = toggle(
            "hotkey-enabled",
            focus_label,
            hotkey.enabled,
            locked,
            cx.listener(move |p, &enabled, _, cx| {
                p.send(Command::Hotkey(HotkeyConfig { enabled, ..hotkey }), cx)
            }),
        );
        let bind = move |binding| Command::Hotkey(HotkeyConfig { binding, ..hotkey });
        let keys = row()
            .flex_wrap()
            .child(shortcut(
                hotkey.binding,
                locked,
                cx.processor(move |p, binding, _, cx| p.send(bind(binding), cx)),
            ))
            .child(
                self.action("reset-hotkey", "复原", bind(Hotkey::default()), cx)
                    .accessibility_label("复原快捷键")
                    .disabled(locked || hotkey.binding == Hotkey::default()),
            );
        let startup = group(c)
            .child(switch(
                "登录时启动",
                None,
                env.autostart,
                Command::Autostart,
            ))
            .child(divider(c))
            .child(setting(c, focus_label, Some(&active), enabled))
            .child(divider(c))
            .child(setting(c, "组合键", None, keys));
        let shortcuts = section("启动与快捷键", startup)
            .when_some(env.hotkey_error.as_ref(), |s, error| {
                s.child(info_bar(c, Severity::Warning, error.clone()))
            });

        column()
            .gap(space::SECTION)
            .child(title("岛与环境"))
            .child(section("停靠与外观", dock))
            .child(section("行为与动效", behavior))
            .child(section("隐藏与捕获", hiding))
            .child(shortcuts)
    }

    pub(super) fn about(&self, width: Pixels, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let env = &self.snapshot.environment;
        let compact = width < layout::DOCK_COMPACT_AT;
        let files = row()
            .flex_wrap()
            .child(self.action("config", "打开配置文件", Command::Open(Open::Config), cx))
            .child(self.action("logs", "打开日志目录", Command::Open(Open::Logs), cx))
            .child(self.action("state", "打开状态目录", Command::Open(Open::State), cx));
        let tools = setting(
            c,
            "运行环境",
            Some(&format!(
                "LuaJIT {}",
                env.luajit.trim_start_matches("LuaJIT ")
            )),
            files,
        );
        let mut diagnostics = section("诊断与文件", group(c).child(tools));
        if let Some(error) = &env.notification_error {
            diagnostics = diagnostics.child(info_bar(c, Severity::Warning, error.clone()));
        }
        if let Some(error) = &env.local_plugins_error {
            diagnostics = diagnostics.child(info_bar(c, Severity::Warning, error.clone()));
        }
        if env.log_failed {
            diagnostics = diagnostics.child(info_bar(
                c,
                Severity::Warning,
                "无法写入日志文件，仍可在插件详情中查看诊断。",
            ));
        }
        for (i, plugin) in self.snapshot.rejected.iter().enumerate() {
            if let PluginHealth::Unloaded { path, reason } = plugin {
                diagnostics = diagnostics.child(div().id(("rejected", i)).child(info_bar(
                    c,
                    Severity::Warning,
                    format!("无法加载插件：{}\n{reason}", path.display()),
                )));
            }
        }

        column()
            .gap(if compact { space::MD } else { space::XL })
            .child(title("关于"))
            .child(self.app_update(compact, cx))
            .child(section(
                "项目与交流",
                project_links(
                    c,
                    cx.listener(|p, message: &str, _, cx| p.completed(message.into(), cx)),
                ),
            ))
            .child(diagnostics)
    }
}

#[cfg(test)]
mod tests {
    use super::{Colors, MonitorPolicy, monitor_options, project_links};
    use island_core::prefs::window::{Environment, MonitorInfo};

    #[test]
    fn monitor_options_format_connected_labels_and_retain_disconnected_selection() {
        let mut env = Environment {
            monitors: vec![
                MonitorInfo {
                    id: 0x1111_1111,
                    name: "DELL U2723QE".into(),
                    primary: true,
                },
                MonitorInfo {
                    id: 0x2222_2222,
                    name: String::new(),
                    primary: false,
                },
            ]
            .into(),
            ..Default::default()
        };
        let connected: Vec<_> = monitor_options(&env)
            .into_iter()
            .map(|(p, l)| (p, l.to_string()))
            .collect();
        assert_eq!(
            connected,
            vec![
                (MonitorPolicy::Cursor, "跟随光标".into()),
                (MonitorPolicy::Foreground, "跟随前台窗口".into()),
                (MonitorPolicy::Primary, "主显示器".into()),
                (
                    MonitorPolicy::Monitor(0x1111_1111),
                    "1 · DELL U2723QE（主显示器）".into()
                ),
                (MonitorPolicy::Monitor(0x2222_2222), "显示器 2".into()),
            ]
        );

        env.monitor_policy = MonitorPolicy::Monitor(0xdead_beef);
        let offline = monitor_options(&env);
        assert_eq!(
            offline.last().map(|(p, l)| (*p, l.as_ref())),
            Some((MonitorPolicy::Monitor(0xdead_beef), "已断开的显示器"))
        );
    }
    use gpui::{KeyUpEvent, Keystroke, TestAppContext, VisualTestContext, Window, prelude::*};

    #[derive(Default)]
    struct Links(String);

    impl Render for Links {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            project_links(
                Colors::new(false, None),
                cx.listener(|view, message: &str, _, _| view.0 = message.into()),
            )
        }
    }

    #[gpui::test]
    fn keyboard_opens_project_links_and_copies_only_the_group_number(cx: &mut TestAppContext) {
        // 仅用 GPUI 测试平台记录外链和剪贴板；私有桌面仍与用户共享系统剪贴板。
        cx.update(gpui_component::init);
        let links = cx.new(|_| Links::default());
        let (_, cx) = cx.add_window_view(|w, cx| gpui_component::Root::new(links.clone(), w, cx));
        cx.update(|w, cx| {
            w.draw(cx).clear(cx);
            w.focus_next(cx);
        });
        let press = |cx: &mut VisualTestContext, key: &'static str| {
            cx.simulate_keystrokes(key);
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse(key).unwrap(),
            });
        };
        press(cx, "enter");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://github.com/Wy2926/nodelane-island")
        );
        press(cx, "tab");
        press(cx, "space");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://island.nodelane.net/")
        );
        assert!(cx.read_from_clipboard().is_none());
        press(cx, "tab");
        press(cx, "enter");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("1137977195")
        );
        cx.update(|_, cx| assert_eq!(links.read(cx).0, "已复制 QQ 群号"));
    }
}
