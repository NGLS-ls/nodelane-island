use super::{Command, Panel, panel::Page, sources::Sources, ui::*};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable,
    button::ButtonVariants,
    checkbox::Checkbox,
    input::{InputEvent, InputState},
    live_region::LiveRegion,
};
use island_core::prefs::{
    PluginHealth, PluginIcon,
    store::{Action, Item, Source, Status},
    window::{Plugin, PluginSource},
};
use std::sync::Arc;

const INSTALLED: usize = 0;
const DISCOVER: usize = 1;
const UPDATES: usize = 2;

// 来源名称允许重复，筛选与冲突选择都必须能区分实际下载地址。
pub(super) fn source_name(source: &Source, all: &[Source]) -> SharedString {
    if all
        .iter()
        .any(|s| s.name == source.name && s.url != source.url)
    {
        format!("{} · {}", source.name, source.url).into()
    } else {
        source.name.clone().into()
    }
}

enum Layer {
    Sources,
    LocalPlugins,
    Store,
}

pub(super) struct Market {
    pub tab: usize,
    // 仅首装时保留用户勾选的发行票据，不能用插件 ID 跨版本或跨源续选。
    pub welcome: Option<Vec<String>>,
    search: [Entity<InputState>; 3],
    pub query: String,
    queued: Option<String>,
    layer: Option<(Layer, DrawerState)>,
    pub sources: Sources,
    pub shot: usize,
    requested: Option<(String, usize)>,
}

impl Market {
    pub fn new(w: &mut Window, cx: &mut Context<Panel>) -> Self {
        let search = std::array::from_fn(|tab| {
            let hint = if tab == DISCOVER {
                "搜索插件，按 Enter 查找"
            } else {
                "搜索插件"
            };
            let state = cx.new(|cx| InputState::new(w, cx).placeholder(hint));
            cx.subscribe_in(&state, w, move |p, input, event, _, cx| {
                if p.market.tab != tab || input.read(cx).is_composing() {
                    return;
                }
                let query = input.read(cx).text().to_string();
                match event {
                    InputEvent::Change => {
                        p.scroll.set_offset(Default::default());
                        if tab == DISCOVER && query.is_empty() {
                            p.discover(query, cx);
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } if tab == DISCOVER => p.discover(query, cx),
                    _ => {}
                }
            })
            .detach();
            state
        });
        Self {
            tab: DISCOVER,
            welcome: None,
            search,
            query: String::new(),
            // 从设置或诊断直达后，等真正返回发现列表再发起首次查询。
            queued: Some(String::new()),
            layer: None,
            sources: Sources::default(),
            shot: 0,
            requested: None,
        }
    }

    pub fn open(&self) -> bool {
        self.layer.is_some()
    }

    // 切换来源后旧词和排队的查询都作废，回到「发现」时只加载默认列表。
    pub fn reset_search(&mut self, w: &mut Window, cx: &mut App) {
        self.search[DISCOVER].update(cx, |s, cx| s.set_value("", w, cx));
        self.query.clear();
        self.queued = Some(String::new());
    }

    fn checked(&self, item: &Item) -> bool {
        self.welcome
            .as_ref()
            .is_some_and(|s| s.contains(&item.ticket))
    }

    pub fn reset_gallery(&mut self) {
        self.shot = 0;
        self.requested = None;
    }
}

impl Panel {
    pub fn open_discover(&mut self, cx: &mut Context<Self>) {
        self.browse(DISCOVER, cx);
    }

    pub fn open_updates(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        // 启动提醒汇总全部来源，不能让旧搜索或单源筛选藏起待处理项。
        self.browse(UPDATES, cx);
        self.market.search[UPDATES].update(cx, |s, cx| s.set_value("", w, cx));
        if self.snapshot.store.filter.is_some() {
            self.send(Command::Store(Action::Filter(None)), cx);
        }
    }

    pub fn skip_welcome(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.store_request, Some((_, Action::InstallSelected(_))))
            && self.market.welcome.take().is_some()
        {
            if !self.market.open() && self.detail.is_none() {
                self.focus.focus(w, cx);
            }
            cx.notify();
        }
    }

    fn install_selected(&mut self, cx: &mut Context<Self>) {
        // 连续输入或快照可能先于下一帧，不能提交绘制时捕获的旧选择。
        let items = &self.snapshot.store.items;
        if let Some(tickets) = &self.market.welcome
            && !tickets.is_empty()
            && !self.market.search[DISCOVER].read(cx).is_composing()
            && self.snapshot.config_error.is_none()
            && tickets
                .iter()
                .all(|t| items.iter().any(|i| i.ticket == *t && selectable(i)))
        {
            self.send(Command::Store(Action::InstallSelected(tickets.clone())), cx);
        }
    }

    pub fn welcome_bar(&self, pad: Pixels, cx: &Context<Self>) -> Option<Div> {
        let selected = self.market.welcome.as_ref()?;
        if self.page != Page::Plugins || self.detail.is_some() {
            return None;
        }
        let installing = matches!(self.store_request, Some((_, Action::InstallSelected(_))));
        let count = selected.len();
        let label = if installing {
            "正在安装…".into()
        } else {
            format!("安装所选（{count}）")
        };
        let failed = self
            .snapshot
            .store
            .items
            .iter()
            .any(|i| i.error.is_some() && self.market.checked(i));
        let hint = if failed && !installing {
            "已保留安装失败的选项，可重试"
        } else {
            "选择想用的插件，稍后也可以安装"
        };
        Some(
            row()
                .flex_shrink_0()
                .border_t(stroke::LINE)
                .border_color(self.colors.line)
                .px(pad)
                .py(space::LG)
                .child(LiveRegion::new("welcome-hint", hint).flex_1().min_w_0())
                .child(
                    button("skip", "跳过")
                        .disabled(installing)
                        .on_click(cx.listener(|p, _, w, cx| p.skip_welcome(w, cx))),
                )
                .child(
                    button("install-selected", label)
                        .primary()
                        .disabled(
                            count == 0
                                || self.store_busy()
                                || self.snapshot.config_error.is_some()
                                || self.market.search[DISCOVER].read(cx).is_composing(),
                        )
                        .on_click(cx.listener(|p, _, _, cx| p.install_selected(cx))),
                ),
        )
    }

    fn discover(&mut self, query: String, cx: &mut Context<Self>) {
        // 启动检查或上一轮查询未结束时，只保留最后一次明确提交的搜索。
        let pending =
            matches!(&self.store_request, Some((_, Action::Discover(q, _))) if q == &query);
        self.market.queued = (!pending).then_some(query);
        self.run_search(cx);
    }

    pub fn run_search(&mut self, cx: &mut Context<Self>) {
        if !self.store_busy()
            && self.page == Page::Plugins
            && self.detail.is_none()
            && self.market.tab == DISCOVER
            && let Some(query) = self.market.queued.take()
        {
            self.scroll.set_offset(Default::default());
            let filter = self.snapshot.store.filter.clone();
            self.send(Command::Store(Action::Discover(query, filter)), cx);
        }
    }

    fn browse(&mut self, tab: usize, cx: &mut Context<Self>) {
        if tab != DISCOVER {
            self.market.welcome = None;
        }
        self.market.tab = tab;
        self.scroll.set_offset(Default::default());
        self.run_search(cx);
        cx.notify();
    }

    fn show_store(&mut self, action: Action, w: &mut Window, cx: &mut Context<Self>) {
        if self.post(Command::Store(action), cx).is_some() {
            self.market.layer = Some((Layer::Store, DrawerState::open(w, cx)));
            self.market.reset_gallery();
        }
    }

    pub fn close_drawer(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some((layer, state)) = self.market.layer.take() {
            match layer {
                Layer::Store => self.send(Command::Store(Action::CloseDetail), cx),
                Layer::Sources => self.market.sources = Sources::default(),
                Layer::LocalPlugins => {}
            }
            state.restore(&self.focus, w, cx);
            cx.notify();
        }
    }

    pub fn set_shot(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(item) = &self.snapshot.store.detail else {
            return;
        };
        let Some(shot) = item.screenshots.get(index) else {
            return;
        };
        if self.market.shot != index {
            self.market.shot = index;
            cx.notify();
        }
        // 同一帧可能被反复排版；失败后保留替代文字，避免形成请求循环。
        if shot.image.is_none()
            && !shot.failed
            && !self.store_busy()
            && !self
                .market
                .requested
                .as_ref()
                .is_some_and(|(t, i)| t == &item.ticket && *i == index)
        {
            let ticket = item.ticket.clone();
            if self
                .post(Command::Store(Action::Screenshot(index)), cx)
                .is_some()
            {
                self.market.requested = Some((ticket, index));
            }
        }
    }

    // 鼠标按下图片按钮不会转移 GPUI 的键盘焦点，方向键由整层详情接收。
    pub fn gallery_key(&mut self, key: &Keystroke, cx: &mut Context<Self>) {
        if !matches!(self.market.layer, Some((Layer::Store, _)))
            || key.modifiers.modified()
            || key.is_ime_in_progress()
        {
            return;
        }
        let Some(item) = &self.snapshot.store.detail else {
            return;
        };
        let count = item.screenshots.len();
        if count < 2 {
            return;
        }
        let delta = match key.key.as_str() {
            "left" => count - 1,
            "right" => 1,
            _ => return,
        };
        cx.stop_propagation();
        self.set_shot((self.market.shot + delta) % count, cx);
    }

    pub fn install_error_bar(&self, cx: &Context<Self>) -> Option<Div> {
        let (ticket, reason) = self.install_error.as_ref()?;
        // 匹配的详情已有就地错误。在源管理等其他浮层中仍须让失败提示可见、可关闭。
        if matches!(self.market.layer, Some((Layer::Store, _)))
            && self
                .snapshot
                .store
                .detail
                .as_ref()
                .is_some_and(|item| item.ticket == *ticket && item.error.is_some())
        {
            return None;
        }
        Some(
            info_bar(self.colors, Severity::Error, reason.clone()).child(
                icon_button("dismiss-install", "\u{e711}", "关闭安装提示").on_click(cx.listener(
                    |p, _, _, cx| {
                        p.install_error = None;
                        cx.notify();
                    },
                )),
            ),
        )
    }

    pub fn drawer(
        &self,
        w: &Window,
        notification: &mut Option<Div>,
        cx: &mut Context<Self>,
    ) -> Option<gpui_base::Sheet> {
        let (layer, state) = self.market.layer.as_ref()?;
        let c = self.colors;
        let loading = matches!(
            self.store_request,
            Some((_, Action::Detail(_) | Action::Import(_)))
        );
        let mut drawer = match layer {
            Layer::Sources => self.source_drawer(cx),
            Layer::LocalPlugins => self.local_plugins_drawer(cx),
            Layer::Store => match &self.snapshot.store.detail {
                Some(item) if !loading => self.store_drawer(item, cx),
                _ => {
                    let error = self
                        .snapshot
                        .store
                        .error
                        .as_deref()
                        .or(self.error.as_deref());
                    let status = if loading {
                        caption(c, "正在读取插件信息…")
                    } else {
                        info_bar(
                            c,
                            Severity::Error,
                            error.unwrap_or("插件详情已不可用").to_owned(),
                        )
                    };
                    Drawer {
                        title: "插件详情",
                        body: column().child(status),
                        footer: None,
                    }
                }
            },
        };
        // 完成和撤销按钮必须位于当前焦点层内。
        let error = self.install_error_bar(cx);
        if error.is_some() || notification.is_some() {
            drawer.footer = Some(
                column()
                    .children(error)
                    .children(notification.take())
                    .children(drawer.footer),
            );
        }
        let weak = cx.weak_entity();
        let width = match layer {
            Layer::Sources | Layer::LocalPlugins => drawer::SOURCES,
            Layer::Store => (w.viewport_size().width * drawer::STORE_RATIO)
                .clamp(drawer::STORE_MIN, drawer::STORE_MAX),
        };
        Some(drawer.render(
            c,
            state,
            width,
            move |_, w, cx| {
                // Sheet 的 Cancel 默认继续冒泡，同一次 Esc 不能再跳过首装。
                cx.stop_propagation();
                let _ = weak.update(cx, |p, cx| p.close_drawer(w, cx));
            },
            cx,
        ))
    }

    pub fn open_package(
        &mut self,
        path: std::path::PathBuf,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.market.tab = INSTALLED;
        self.show_store(Action::Import(path), w, cx);
    }

    pub fn plugins(&mut self, width: Pixels, cx: &Context<Self>) -> Div {
        let c = self.colors;
        let tab = self.market.tab;
        let snapshot = self.snapshot.clone();
        let catalog = &snapshot.store;
        let busy = self.store_busy();
        let locked = busy || snapshot.config_error.is_some();
        let input = self.market.search[tab].read(cx);
        let composing = self.market.welcome.is_some() && input.is_composing();
        let query = input.text().to_string();
        let (label, refresh) = if self.market.welcome.is_some() {
            let label = if catalog.error.is_some()
                || !catalog.search_errors.is_empty()
                || !catalog.check_errors.is_empty()
            {
                "重试"
            } else {
                "刷新"
            };
            let search = Action::Discover(query.clone(), catalog.filter.clone());
            (label, Command::Store(search))
        } else {
            let check = if tab == INSTALLED {
                Action::RefreshAll
            } else {
                Action::Refresh
            };
            ("检查更新", Command::Store(check))
        };
        let mut header = row()
            .child(title("插件").flex_1())
            .when(tab == UPDATES, |r| {
                r.child("启动时自动更新").child(toggle(
                    "auto-update-plugins",
                    "启动时自动更新插件",
                    catalog.auto_update,
                    locked,
                    cx.listener(|p, &on, _, cx| p.send(Command::Store(Action::AutoUpdate(on)), cx)),
                ))
            })
            .child(
                button("sources", "插件源").on_click(cx.listener(|p, _, w, cx| {
                    p.market.layer = Some((Layer::Sources, DrawerState::open(w, cx)));
                    cx.notify();
                })),
            )
            .when(tab == INSTALLED, |r| {
                r.child(
                    button("local-plugins", "本地插件").on_click(cx.listener(|p, _, w, cx| {
                        p.market.layer = Some((Layer::LocalPlugins, DrawerState::open(w, cx)));
                        cx.notify();
                    })),
                )
                .child(
                    button("import", "导入插件包")
                        .disabled(busy || self.picking)
                        .on_click(cx.listener(|p, _, w, cx| p.pick(Pick::Package, w, cx))),
                )
            })
            .child(
                self.action(
                    "refresh-store",
                    if busy { "处理中…" } else { label },
                    refresh,
                    cx,
                )
                .disabled(busy || composing),
            );
        let weak = cx.weak_entity();
        let tabs = selector(
            key("plugin-tabs"),
            vec![
                format!("已安装 {}", snapshot.plugins.len()).into(),
                "发现".into(),
                format!("可更新 {}", catalog.updates.len()).into(),
            ],
            tab,
            move |index, _, cx| {
                let _ = weak.update(cx, |p, cx| p.browse(index, cx));
            },
        );
        let mut filters = row()
            .justify_between()
            .child(div().w(layout::MARKET_TABS).flex_shrink_0().child(tabs));
        let search = search_box(&self.market.search[tab], "搜索插件");
        if tab != INSTALLED {
            let list: Vec<_> = catalog.sources.iter().filter(|s| s.enabled).collect();
            let index = list
                .iter()
                .position(|s| catalog.filter.as_ref() == Some(&s.url))
                .map_or(0, |i| i + 1);
            let urls: Vec<_> = list.iter().map(|s| s.url.clone()).collect();
            let weak = cx.weak_entity();
            let source = combo(
                key("filter-store"),
                "筛选插件源",
                std::iter::once("全部来源".into())
                    .chain(list.into_iter().map(|s| source_name(s, &catalog.sources)))
                    .collect(),
                index,
                busy,
                move |i, _, cx| {
                    let _ = weak.update(cx, |p, cx| {
                        p.scroll.set_offset(Default::default());
                        let url = i.checked_sub(1).map(|i| urls[i].clone());
                        p.send(Command::Store(Action::Filter(url)), cx);
                    });
                },
            );
            if width < layout::TOOLBAR_WRAP_AT {
                filters = filters
                    .flex_wrap()
                    .child(row().w_full().justify_between().child(source).child(search));
            } else {
                filters = filters.child(row().child(source).child(search));
            }
        } else {
            filters = filters.child(search);
        }
        let query = query.trim().to_lowercase();
        let matches = |id: &str, name: &str, author: Option<&str>, description: Option<&str>| {
            query.is_empty()
                || [
                    id,
                    name,
                    author.unwrap_or_default(),
                    description.unwrap_or_default(),
                ]
                .iter()
                .any(|text| text.to_lowercase().contains(&query))
        };
        let mut cards = grid(width, tile::PLUGIN_MIN);
        let mut ids = Vec::new();
        let mut tickets = Vec::new();
        if tab == INSTALLED {
            for p in snapshot.plugins.iter().filter(|p| {
                matches(
                    &p.id,
                    &p.name,
                    p.author.as_deref(),
                    p.description.as_deref(),
                )
            }) {
                cards = cards.child(self.installed_card(p, cx));
                ids.push(None);
            }
        } else {
            let items = if tab == UPDATES {
                &catalog.updates
            } else {
                &catalog.items
            };
            for item in items {
                if (tab == UPDATES || self.market.query != query)
                    && !matches(
                        &item.id,
                        &item.name,
                        item.author.as_deref(),
                        item.description.as_deref(),
                    )
                {
                    continue;
                }
                cards = cards.child(self.store_card(item, cx));
                ids.push(Some((item.id.clone(), item.ticket.clone())));
                // 批量动作只携带当前筛选可见的确定版本；冲突项仍需单独选源。
                if tab == UPDATES && item.status == Status::Update
                    || self.market.checked(item) && selectable(item)
                {
                    tickets.push(item.ticket.clone());
                }
            }
        }
        if tab == UPDATES {
            let label = if query.is_empty() && catalog.filter.is_none() {
                "全部更新"
            } else {
                "更新匹配项"
            };
            let disabled = locked || tickets.is_empty();
            header = header.child(
                self.action(
                    "update-all",
                    label,
                    Command::Store(Action::UpdateAll(tickets)),
                    cx,
                )
                .primary()
                .disabled(disabled),
            );
        } else if !busy
            && !composing
            && let Some(selected) = &mut self.market.welcome
        {
            // 预编辑拼音和处理中的 Busy 都是临时状态，等选词或最终回执再裁剪。
            *selected = tickets;
        }
        let mut body = column().gap(space::SECTION).child(header).child(filters);
        if !self.market.open()
            && let Some(e) = &catalog.error
        {
            body = body.child(info_bar(c, Severity::Error, e.clone()));
        }
        for source in catalog
            .sources
            .iter()
            .filter(|s| tab == INSTALLED || catalog.filter.as_ref().is_none_or(|u| u == &s.url))
        {
            if let Some(e) = catalog.source_errors.get(&source.url) {
                body = body.child(div().id(key(&source.url)).child(info_bar(
                    c,
                    Severity::Warning,
                    format!("{}：{e}", source.name),
                )));
            }
        }
        let search_errors = catalog.search_errors.iter().filter(|_| tab == DISCOVER);
        for (i, e) in catalog.check_errors.iter().chain(search_errors).enumerate() {
            body = body.child(div().id(("check-error", i)).child(info_bar(
                c,
                Severity::Warning,
                e.clone(),
            )));
        }
        if ids.is_empty() {
            let message = match tab {
                _ if busy => "正在检查插件…",
                _ if !query.is_empty() => "没有匹配的插件",
                INSTALLED => "还没有安装插件",
                _ if !catalog.sources.iter().any(|s| s.enabled) => "请先在插件源中添加或启用来源",
                UPDATES => "暂无可用更新",
                _ => "暂无可用插件",
            };
            let placeholder =
                empty(c, "\u{eca5}", message).when(tab == INSTALLED && query.is_empty(), |d| {
                    d.child(
                        button("discover", "发现插件")
                            .primary()
                            .on_click(cx.listener(|p, _, _, cx| p.browse(DISCOVER, cx))),
                    )
                });
            body = body.child(placeholder);
        } else if tab == INSTALLED {
            body = body.child(cards);
        } else {
            body = body.child(self.icon_grid(cards, ids, cx));
        }
        if tab == DISCOVER && catalog.more {
            body = body.child(
                row().justify_center().child(
                    self.action("more", "加载更多", Command::Store(Action::More), cx)
                        .disabled(busy),
                ),
            );
        }
        body
    }

    fn installed_card(&self, p: &Plugin, cx: &Context<Self>) -> Stateful<Div> {
        let c = self.colors;
        let id = p.id.clone();
        let enabled = p.policy.enabled;
        let link =
            self.plugin_link(&id, format!("打开 {} 的设置", p.name), cx)
                .child(identity(
                    c,
                    tile_icon(
                        c,
                        &id,
                        p.icon.as_ref(),
                        p.image.as_deref().and_then(|i| self.images.get(i)),
                        tile::ICON,
                    ),
                    &p.name,
                    p.author.as_deref(),
                    match p.source_kind {
                        PluginSource::Managed => version(c, None, &p.version),
                        PluginSource::Local(_) => version(c, None, &p.version)
                            .child(div().flex_shrink_0().child("· 本地")),
                        PluginSource::Development => version(c, None, &p.version)
                            .child(div().flex_shrink_0().child("· 开发")),
                    },
                ))
                .when_some(p.description.clone(), |d, text| {
                    d.child(description(c, text))
                });
        let (status, ink) = match p.health {
            PluginHealth::Disabled => ("已停用", c.secondary),
            PluginHealth::Running => ("运行中", c.positive),
            PluginHealth::Warning { .. } => ("运行有警告", c.warning),
            PluginHealth::SafeMode { .. } => ("已隔离", c.warning),
            _ => ("加载失败", c.danger),
        };
        let id = p.id.clone();
        let toggle = toggle(
            "enable",
            format!("启用 {}", p.name),
            enabled,
            self.snapshot.config_error.is_some(),
            cx.listener(move |p, checked, _, cx| p.send(Command::Enable(id.clone(), *checked), cx)),
        );
        group(c)
            .min_h(tile::INSTALLED_HEIGHT)
            .child(link)
            .child(
                footer()
                    .child(caption(c, status).text_color(ink))
                    .child(toggle),
            )
            .id(key(("installed", &p.id)))
    }

    fn store_card(&self, item: &Item, cx: &Context<Self>) -> Stateful<Div> {
        let c = self.colors;
        let symbol = item.icon.as_deref().and_then(PluginIcon::parse);
        let id = item.id.clone();
        let size = byte_size(item.size);
        let updated = plugin_updated(item.published.as_deref());
        let mut label = format!("查看 {} 的详情，插件大小 {size}", item.name);
        if let Some(text) = &updated {
            label.push('，');
            label.push_str(text);
        }
        let link = tile_link(c, "details", label)
            .disabled(self.store_busy())
            .child(identity(
                c,
                tile_icon(
                    c,
                    &id,
                    symbol.as_ref(),
                    item.image.as_deref().and_then(|i| self.images.get(i)),
                    tile::ICON,
                ),
                &item.name,
                item.author.as_deref(),
                version(c, item.installed.as_deref(), &item.version)
                    .flex_wrap()
                    .child(div().flex_shrink_0().child(format!("· {size}"))),
            ))
            .when_some(item.description.clone(), |d, text| {
                d.child(description(c, text))
            })
            .on_click(
                cx.listener(move |p, _, w, cx| p.show_store(Action::Detail(id.clone()), w, cx)),
            );
        let count = row()
            .gap(space::XS)
            .text_color(c.secondary)
            .when_some(item.downloads, |r, n| {
                r.child(icon("\u{e896}").text_size(typography::ICON_SMALL))
                    .child(caption(c, n.to_string()))
            })
            .child(caption(c, item.source.clone()).truncate());
        group(c)
            .min_h(tile::STORE_HEIGHT)
            .when(self.market.checked(item), |d| d.border_color(c.accent))
            .child(link)
            .when_some(
                item.error.clone().filter(|_| {
                    !self
                        .install_error
                        .as_ref()
                        .is_some_and(|(ticket, _)| *ticket == item.ticket)
                }),
                |d, e| d.child(caption(c, e).px(space::CARD_X).text_color(c.danger)),
            )
            .child(
                footer()
                    .child(
                        column()
                            .flex_1()
                            .gap_0()
                            .child(count)
                            .when_some(updated, |d, text| d.child(caption(c, text))),
                    )
                    .child(self.store_action(item, cx)),
            )
            .id(key(("store", &item.id)))
    }

    pub fn store_action(&self, item: &Item, cx: &Context<Self>) -> AnyElement {
        let busy = self.store_busy();
        if let Some(selected) = &self.market.welcome
            && item.status == Status::Install
            && item.selected_url.is_none()
        {
            let ticket = item.ticket.clone();
            return focus_target(Checkbox::new("select-install"))
                .label("选择")
                .accessibility_label(format!("选择 {}", item.name))
                .checked(selected.contains(&ticket))
                .disabled(busy || !selectable(item) || self.snapshot.config_error.is_some())
                .on_change(cx.listener(move |p, &checked, _, cx| {
                    if !p.store_busy()
                        && let Some(selected) = &mut p.market.welcome
                    {
                        selected.retain(|t| *t != ticket);
                        if checked {
                            selected.push(ticket.clone());
                        }
                        cx.notify();
                    }
                }))
                .into_any_element();
        }
        let install = |label| {
            self.action(
                "install",
                label,
                Command::Store(Action::Install(item.ticket.clone())),
                cx,
            )
            .primary()
            .disabled(busy || item.ticket.is_empty() || self.snapshot.config_error.is_some())
        };
        match item.status {
            Status::Install => install("安装"),
            Status::Update => install("更新"),
            Status::Conflict => {
                let id = item.id.clone();
                button("choose-source", "选择来源")
                    .disabled(busy || self.market.open())
                    .on_click(cx.listener(move |p, _, w, cx| {
                        p.show_store(Action::Detail(id.clone()), w, cx)
                    }))
            }
            Status::Busy => button("installing", "处理中…").disabled(true),
            Status::Incompatible => button("incompatible", "不兼容").disabled(true),
            Status::Installed if self.market.tab == DISCOVER => {
                let id: Arc<str> = item.id.as_str().into();
                let trigger = self
                    .plugin_focus
                    .as_ref()
                    .filter(|(plugin, _)| !self.market.open() && **plugin == item.id);
                button("open-settings", "打开")
                    .accessibility_label(format!("打开 {} 的设置", item.name))
                    // 商店可能先报告已安装，运行时清单到达后即可打开，停用也可编辑。
                    .disabled(!self.snapshot.plugins.iter().any(|p| *p.id == item.id))
                    .when_some(trigger, |b, (_, f)| b.track_focus(f))
                    .on_click(cx.listener(move |p, _, w, cx| {
                        cx.stop_propagation();
                        p.go_settings(id.clone(), None, w, cx);
                    }))
            }
            Status::Installed => button("installed", "已安装").disabled(true),
        }
        .into_any_element()
    }
}

fn selectable(item: &Item) -> bool {
    item.status == Status::Install
        && item.installed.is_none()
        && item.selected_url.is_none()
        && !item.ticket.is_empty()
}

fn identity(c: Colors, icon: Div, name: &str, author: Option<&str>, version: Div) -> Div {
    row().w_full().gap(space::MD).child(icon).child(
        column()
            .flex_1()
            .gap_0()
            .child(heading(name.to_owned()).truncate())
            .children(author.map(|s| caption(c, s.to_owned()).truncate()))
            .child(version.map(typography::caption).overflow_hidden()),
    )
}

fn description(c: Colors, text: String) -> Div {
    div()
        .w_full()
        .whitespace_normal()
        .line_clamp(typography::SUMMARY_LINES)
        .text_color(c.secondary)
        .child(text)
}

fn footer() -> Div {
    // 与卡片可点击区的内边距一致，底部留出一行完整操作高度。
    let bottom = tile::link_inset();
    row()
        .w_full()
        .px(space::CARD_X)
        .pb(bottom)
        .min_h(control::HEIGHT + bottom)
        .justify_between()
}
