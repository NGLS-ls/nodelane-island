//! Phase 1 snapshots. This producer uses the same commands and click identities as a plugin.
use crate::{placement::Store, plugins::demo_preferences, tray};
use island_core::{
    activity::*,
    arbiter::{ChannelOverride, Owner, PluginPolicy},
    layout::{Identity, NodeId},
    prefs::window::Target,
    stage::{Foreground, Input, MenuAction, StageEvent},
    view::*,
};
use island_win::{Error, InputSender, Options, preferences::Preferences};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, Weak,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

const PLUGIN: &str = "phase1";
const SESSION: u32 = 25 * 60;
const TRACKS: [(&str, &str); 3] = [
    ("Night Ferry", "Hana Mori"),
    ("Low Tide", "North Sound"),
    ("Afterglow", "Sora Vale"),
];

fn id(name: &str) -> ActivityId {
    ActivityId::new(PLUGIN, name)
}
fn symbol(name: &str, c: Color) -> View {
    View::symbol_with(name, Some(16.), Some(c)).key("icon")
}
fn action(key: &str, child: View) -> View {
    View::button(child).key(key)
}
fn column(key: &str, child: View, accent: Option<Color>) -> View {
    let mut button = match accent {
        Some(color) => View::accent_button(child, color),
        None => View::button(child),
    };
    button.common.frame.width = Width::Fill;
    button.key(key)
}
fn label_action(key: &str, label: &str) -> View {
    column(key, View::text(label, TextStyle::Label), None)
}

fn badge(name: &str, accent: Color) -> View {
    View::new(ViewKind::Symbol(Symbol {
        id: SymbolId::parse(name).expect("演示只使用已注册的符号"),
        color: Some(accent),
        size: None,
        badge: Some(accent.with_alpha(0.20)),
    }))
    .key("icon")
}
fn titles(title: &str, subtitle: &str) -> View {
    View::new(ViewKind::VStack(Stack {
        spacing: 2.,
        align: Align::Start,
        children: vec![
            View::text_with(title, TextStyle::Title, None, Some(ContentTransition::Fade))
                .key("title"),
            View::text(subtitle, TextStyle::Subtitle).key("subtitle"),
        ],
    }))
}
fn snapshot(name: &str, priority: u8, views: ActivityViews, accent: Color) -> Input {
    Input::Command(HostCommand::Upsert(Box::new(ActivitySnapshot {
        id: id(name),
        channel: name.into(),
        priority,
        active: false,
        accent: Some(accent),
        views,
    })))
}

struct Cover {
    small: Arc<DecodedImage>,
    large: Arc<DecodedImage>,
}
fn cover(track: usize) -> Cover {
    let palette = [
        [(13., 38., 61.), (243., 149., 104.)],
        [(16., 47., 52.), (102., 216., 182.)],
        [(39., 25., 64.), (213., 155., 239.)],
    ][track];
    let sample = |x: f32, y: f32| {
        let horizon = 0.54 + (x * 5. + track as f32).sin() * 0.08;
        let sun = (x - 0.66).hypot(y - 0.36) < 0.16;
        let t = if sun {
            1.
        } else if y < horizon {
            0.15 + y * 0.9
        } else {
            (1. - y) * 0.27 + 0.09 * (y * 56. + x * 3.).sin()
        };
        let [(r, g, b), (r1, g1, b1)] = palette;
        [
            (b + (b1 - b) * t) as u8,
            (g + (g1 - g) * t) as u8,
            (r + (r1 - r) * t) as u8,
            255,
        ]
    };
    let pixels = |side: u32| {
        (0..side * side)
            .flat_map(|i| {
                sample(
                    ((i % side) as f32 + 0.5) / side as f32,
                    ((i / side) as f32 + 0.5) / side as f32,
                )
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    };
    let large = pixels(112);
    let mut hash = DefaultHasher::new();
    large.hash(&mut hash);
    let make = |width, bgra| {
        Arc::new(DecodedImage {
            natural: (112, 112),
            width,
            height: width,
            source_hash: hash.finish(),
            opaque: true,
            bgra,
        })
    };
    Cover {
        small: make(40, pixels(40)),
        large: make(112, large),
    }
}
fn spectrum(playing: bool, track: usize) -> View {
    let heights = [6., 14., 10., 20., 12., 16., 8.];
    let bars = (0..heights.len())
        .map(|i| {
            let h = if playing {
                heights[(i + track) % heights.len()]
            } else {
                4.
            };
            CanvasOp::Rect {
                rect: Rect::new(i as f32 * 4., (22. - h) * 0.5, 2., h),
                corner: 1.,
                color: Color::SEMANTIC_POSITIVE.into(),
            }
        })
        .collect::<Vec<_>>();
    View::canvas(26., 22., bars).key("spectrum")
}

struct Demo {
    policy: PluginPolicy,
    note: Option<Arc<str>>,
    covers: [Cover; 3],
    track: usize,
    playing: bool,
    details: bool,
    position: f32,
    left: u32,
    tick: Option<Instant>,
    solo: bool,
    hidden_alert: Option<Instant>,
    reveal: Option<Instant>,
    hidden: bool,
}
impl Demo {
    fn new() -> Self {
        Self {
            policy: Self::policy(),
            note: None,
            covers: std::array::from_fn(cover),
            track: 0,
            playing: true,
            details: false,
            position: 0.38,
            left: SESSION,
            tick: None,
            solo: false,
            hidden_alert: None,
            reveal: None,
            hidden: false,
        }
    }

    fn publish_note(&self, out: &InputSender) -> Result<(), Error> {
        let Some(text) = &self.note else {
            return Ok(());
        };
        let accent = Color::rgb(0xffd469);
        out.send(snapshot(
            "note",
            40,
            ActivityViews {
                compact_leading: Some(symbol("Edit", accent)),
                compact_trailing: Some(View::text("便签", TextStyle::Label)),
                minimal: Some(symbol("Edit", accent)),
                expanded: ExpandedViews {
                    size: ExpandedSize::L,
                    leading: Some(badge("Edit", accent)),
                    center: Some(titles("便签", "仅在本次演示中保留")),
                    trailing: Some(
                        View::accent_button(View::text("完成", TextStyle::Label), accent)
                            .key("done")
                            .frame(Some(64.), Some(36.)),
                    ),
                    bottom: Some(
                        View::new(ViewKind::TextEditor {
                            content: text.clone(),
                            placeholder: "点击这里，写点什么…".into(),
                            options: Default::default(),
                            generation: 0,
                        })
                        .key("body"),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            },
            accent,
        ))
    }

    fn music(&self) -> Input {
        let c = &self.covers[self.track];
        let (title, artist) = TRACKS[self.track];
        let controls = View::hstack(
            10.,
            vec![
                column("previous", View::symbol("Previous"), None),
                column(
                    if self.playing { "pause" } else { "play" },
                    View::symbol(if self.playing { "Pause" } else { "Play" }),
                    Some(Color::SEMANTIC_POSITIVE),
                ),
                column("next", View::symbol("Next"), None),
            ],
        );
        let bottom = if self.details {
            let playback = View::vstack(
                12.,
                vec![View::slider(self.position, None).key(title), controls],
            )
            .key("playback");
            let [before, line, after] = [
                ["港口亮起最后一盏灯", "夜航的船，穿过星河", "把风声留在身后"],
                ["潮水褪去以后", "沙滩留下海的纹路", "你听见了远方"],
                ["日落漫过了屋顶", "云边还留着一线光", "等第一颗星醒来"],
            ][self.track];
            let mut lyrics = View::vstack(
                8.,
                vec![
                    View::text(before, TextStyle::Subtitle),
                    View::text(line, TextStyle::Title),
                    View::text(after, TextStyle::Subtitle),
                ],
            )
            .key("lyrics");
            lyrics.common.frame.width = Width::Fill;
            let queued = |offset: usize, key: &str| {
                let i = (self.track + offset) % TRACKS.len();
                let (name, artist) = TRACKS[i];
                column(
                    key,
                    View::hstack(
                        8.,
                        vec![
                            View::image(
                                self.covers[i].small.clone(),
                                Some(Size::new(22., 22.)),
                                Some(6.),
                            ),
                            View::text(name, TextStyle::Label),
                            View::spacer(0.),
                            View::text(artist, TextStyle::Subtitle),
                            View::symbol("Play"),
                        ],
                    )
                    .padding(Insets::xy(16., 0.)),
                    None,
                )
            };
            let queue = View::vstack(8., vec![queued(1, "queue-next"), queued(2, "queue-later")])
                .key("queue");
            View::pager(vec![playback, lyrics, queue]).key("music-pages")
        } else {
            controls
        };
        snapshot(
            "music",
            90,
            ActivityViews {
                compact_leading: Some(View::hstack(
                    6.,
                    vec![
                        View::image(c.small.clone(), None, None).key("cover"),
                        View::text_with(
                            title,
                            TextStyle::Label,
                            None,
                            Some(ContentTransition::Fade),
                        )
                        .key("title"),
                    ],
                )),
                compact_trailing: Some(spectrum(self.playing, self.track)),
                compact_vertical: Some(View::vstack(
                    4.,
                    vec![
                        View::image(c.small.clone(), None, None).key("cover"),
                        spectrum(self.playing, self.track).frame(Some(22.), Some(18.)),
                    ],
                )),
                minimal: Some(View::image(c.small.clone(), None, None).key("cover")),
                expanded: ExpandedViews {
                    size: if self.details {
                        ExpandedSize::L
                    } else {
                        ExpandedSize::M
                    },
                    leading: Some(View::image(c.large.clone(), None, None).key("cover")),
                    center: Some(titles(title, artist)),
                    trailing: Some(action(
                        if self.details { "fold" } else { "expand" },
                        spectrum(self.playing, self.track),
                    )),
                    bottom: Some(bottom),
                    background: None,
                },
                ..Default::default()
            },
            Color::SEMANTIC_POSITIVE,
        )
    }
    fn timer(&self) -> Input {
        let label = format!("{:02}:{:02}", self.left / 60, self.left % 60);
        let time = |style| {
            View::text_with(&label, style, None, Some(ContentTransition::Numeric)).key("left")
        };
        let ring = || {
            View::ring(
                1. - self.left as f32 / SESSION as f32,
                Some(Color::SEMANTIC_WARNING),
            )
            .key("ring")
        };
        let timer = |size| {
            View::symbol_with("Timer", Some(size), Some(Color::SEMANTIC_WARNING)).key("icon")
        };
        let dial = |side, glyph| {
            View::zstack(
                Align::Center,
                vec![ring().frame(Some(side), Some(side)), timer(glyph)],
            )
        };
        snapshot(
            "timer",
            70,
            ActivityViews {
                compact_leading: Some(timer(16.)),
                compact_trailing: Some(time(TextStyle::Metric)),
                compact_vertical: Some(View::vstack(
                    2.,
                    vec![
                        dial(22., 14.),
                        View::text(&label[..2], TextStyle::Metric),
                        View::text(&label[3..], TextStyle::Metric),
                    ],
                )),
                minimal: Some(dial(22., 14.)),
                expanded: ExpandedViews {
                    leading: Some(dial(48., 20.)),
                    center: Some(time(TextStyle::Kpi)),
                    trailing: Some(View::text("专注", TextStyle::Subtitle)),
                    bottom: Some(View::hstack(
                        10.,
                        vec![
                            column(
                                if self.tick.is_none() {
                                    "start"
                                } else {
                                    "pause"
                                },
                                View::text(
                                    if self.tick.is_none() {
                                        "开始"
                                    } else {
                                        "暂停"
                                    },
                                    TextStyle::Label,
                                ),
                                Some(Color::SEMANTIC_WARNING),
                            ),
                            label_action("reset", "重置"),
                            label_action(
                                if self.solo { "all" } else { "solo" },
                                if self.solo {
                                    "全部活动"
                                } else {
                                    "单个活动"
                                },
                            ),
                        ],
                    )),
                    ..Default::default()
                },
                ..Default::default()
            },
            Color::SEMANTIC_WARNING,
        )
    }
    fn download(&self) -> Input {
        snapshot(
            "download",
            50,
            ActivityViews {
                compact_leading: Some(View::ring(0.64, None)),
                compact_trailing: Some(View::text("64%", TextStyle::Metric).key("percent")),
                minimal: Some(View::symbol("Download").key("icon")),
                expanded: ExpandedViews {
                    leading: Some(badge("Download", Color::ACCENT_DEFAULT)),
                    center: Some(titles("离线地图", "正在下载 · 12.8 MB/s")),
                    trailing: Some(View::text("64%", TextStyle::Metric).key("percent")),
                    bottom: Some(View::progress(0.64, None)),
                    ..Default::default()
                },
                ..Default::default()
            },
            Color::ACCENT_DEFAULT,
        )
    }
    fn battery(&self) -> Input {
        snapshot(
            "level",
            20,
            ActivityViews {
                compact_leading: Some(symbol("Battery", Color::SEMANTIC_POSITIVE)),
                compact_trailing: Some(View::text("72%", TextStyle::Metric)),
                compact_vertical: Some(View::vstack(
                    2.,
                    vec![
                        View::symbol("BatteryCharging"),
                        View::text("72", TextStyle::Metric),
                    ],
                )),
                minimal: Some(View::symbol("Battery").key("icon")),
                expanded: ExpandedViews {
                    size: ExpandedSize::L,
                    leading: Some(badge("Battery", Color::SEMANTIC_POSITIVE)),
                    center: Some(titles("电池", "72% · 演示控制")),
                    trailing: None,
                    background: None,
                    bottom: Some(View::vstack(
                        10.,
                        vec![
                            View::hstack(
                                10.,
                                vec![
                                    label_action("charging", "充电"),
                                    label_action("low", "低电量"),
                                    label_action("critical", "电量告急"),
                                ],
                            ),
                            View::hstack(
                                10.,
                                vec![
                                    label_action("fullscreen", "模拟全屏"),
                                    label_action("idle", "空闲"),
                                    label_action("all", "全部活动"),
                                ],
                            ),
                        ],
                    )),
                },
                ..Default::default()
            },
            Color::SEMANTIC_POSITIVE,
        )
    }
    fn alert(&self, channel: &str) -> Input {
        let (name, title, detail, accent) = match channel {
            "charging" => (
                "BatteryCharging",
                "已连接电源",
                "正在充电",
                Color::SEMANTIC_POSITIVE,
            ),
            "low" => (
                "BatteryLow",
                "电量偏低",
                "剩余 12%",
                Color::SEMANTIC_WARNING,
            ),
            _ => (
                "Warning",
                "电量告急",
                "请立即连接电源",
                Color::SEMANTIC_DESTRUCTIVE,
            ),
        };
        let expanded = if channel == "critical" {
            ExpandedViews {
                size: ExpandedSize::L,
                leading: Some(badge(name, accent)),
                center: Some(titles(title, detail)),
                trailing: Some(View::text_with("3%", TextStyle::Kpi, Some(accent), None)),
                background: None,
                bottom: Some(View::new(ViewKind::VStack(Stack {
                    spacing: 10.,
                    align: Align::Start,
                    children: vec![
                        View::progress(0.03, Some(accent)),
                        View::text("预计剩余使用时间约 5 分钟", TextStyle::Caption),
                        View::spacer(0.),
                        label_action("dismiss", "知道了"),
                    ],
                }))),
            }
        } else {
            ExpandedViews {
                size: ExpandedSize::S,
                leading: Some(badge(name, accent)),
                center: Some(titles(title, detail)),
                trailing: Some(action("dismiss", View::symbol("Dismiss"))),
                bottom: None,
                background: None,
            }
        };
        let mut a = AlertSnapshot::new(
            id(channel),
            ActivityViews {
                compact_leading: Some(symbol(name, accent)),
                compact_trailing: Some(View::text(title, TextStyle::Label)),
                expanded,
                ..Default::default()
            },
        );
        a.channel = channel.into();
        a.accent = Some(accent);
        Input::Command(HostCommand::Alert(Box::new(a)))
    }

    fn policy() -> PluginPolicy {
        let mut p = PluginPolicy {
            name: Some("NodeLane Island 演示".into()),
            ..Default::default()
        };
        for name in ["music", "timer", "download", "level", "note"] {
            p.channels.insert(
                name.into(),
                ChannelPolicy::Activity {
                    resident: if name == "level" {
                        Residency::OnDemand
                    } else {
                        Residency::Always
                    },
                },
            );
        }
        for (name, level) in [
            ("charging", InterruptionLevel::Peek),
            ("low", InterruptionLevel::Banner),
            ("critical", InterruptionLevel::Prominent),
        ] {
            p.channels.insert(
                name.into(),
                ChannelPolicy::Alert {
                    level,
                    enabled: true,
                },
            );
        }
        p.overrides.insert(
            "critical".into(),
            ChannelOverride {
                break_fullscreen: Some(true),
                ..Default::default()
            },
        );
        p
    }

    fn publish(&self, out: &InputSender) -> Result<(), Error> {
        for input in [
            Input::Configure(PLUGIN.into(), self.policy.clone()),
            self.music(),
            self.timer(),
            self.download(),
            self.battery(),
        ] {
            out.send(input)?;
        }
        self.publish_note(out)
    }

    fn menu(
        &mut self,
        action: MenuAction,
        controls: &tray::Tray,
        window: &Preferences,
        out: &InputSender,
    ) -> anyhow::Result<()> {
        match action {
            MenuAction::SetResidency(target, resident) if target.plugin.as_ref() == PLUGIN => {
                self.policy
                    .overrides
                    .entry(target.channel)
                    .or_default()
                    .resident = Some(resident);
            }
            MenuAction::DisableAlerts(target) if target.plugin.as_ref() == PLUGIN => {
                self.policy
                    .overrides
                    .entry(target.channel)
                    .or_default()
                    .enabled = Some(false);
            }
            MenuAction::ReloadPlugin(id) if id.as_ref() != PLUGIN => {
                anyhow::bail!("未找到演示插件 {id}")
            }
            MenuAction::ReloadPlugin(_) | MenuAction::ReloadAll => {
                self.solo = false;
                out.send(Input::Reload(PLUGIN.into()))?;
                return Ok(self.publish(out)?);
            }
            MenuAction::Preferences(_) => return Ok(window.open(Target::Home)?),
            MenuAction::AutoHideDock(enabled) => return Ok(out.send(Input::AutoHideDock(enabled))?),
            MenuAction::DockPosition(position) => {
                return Ok(out.send(Input::DockPosition(position))?);
            }
            MenuAction::HideIsland => {
                controls.set_paused(true)?;
                window.refresh();
                return Ok(());
            }
            MenuAction::SetResidency(..) | MenuAction::DisableAlerts(_) => {
                anyhow::bail!("未找到演示插件的渠道")
            }
        }
        Ok(out.send(Input::Configure(PLUGIN.into(), self.policy.clone()))?)
    }
    fn event(&mut self, out: &InputSender, event: StageEvent) -> Result<(), Error> {
        if let StageEvent::TextEditor(edit) = &event
            && edit.kind == island_core::view::EditorEvent::Commit
            && edit.id == id("note")
        {
            self.note = Some(edit.text.clone());
            return self.publish_note(out);
        }
        if let StageEvent::SliderCommit {
            owner: Owner::Activity(owner),
            node: NodeId::Stable(Identity::Key(key)),
            value,
            ..
        } = &event
            && *owner == id("music")
            && key.0.as_ref() == TRACKS[self.track].0
        {
            self.position = *value;
            return out.send(self.music());
        }
        if self.hidden
            && matches!(&event,StageEvent::AlertEnded(id,..) if id.id.as_ref()=="critical")
        {
            self.reveal = Some(Instant::now() + PEEK_DURATION);
        }
        let StageEvent::Click {
            owner: Owner::Activity(owner),
            node: NodeId::Stable(Identity::Key(key)),
            ..
        } = event
        else {
            return Ok(());
        };
        if owner.plugin.as_ref() != PLUGIN {
            return Ok(());
        }
        match (owner.id.as_ref(), key.0.as_ref()) {
            ("note", "done") => out.send(Input::OutsideDown)?,
            ("music", key) => {
                match key {
                    "previous" | "next" | "queue-next" | "queue-later" => {
                        self.track = (self.track
                            + if matches!(key, "next" | "queue-next") {
                                1
                            } else {
                                2
                            })
                            % TRACKS.len();
                        self.playing |= key.starts_with("queue-");
                        self.position = 0.;
                    }
                    "play" | "pause" => self.playing = key == "play",
                    "expand" | "fold" => self.details = key == "expand",
                    _ => return Ok(()),
                }
                out.send(self.music())?;
            }
            ("timer", key @ ("solo" | "all")) => {
                self.solo = key == "solo";
                out.send(Input::OutsideDown)?;
                if self.solo {
                    for name in ["music", "download", "note"] {
                        out.send(Input::Command(HostCommand::End(id(name))))?;
                    }
                } else {
                    out.send(self.music())?;
                    out.send(self.download())?;
                    self.publish_note(out)?;
                }
                out.send(self.timer())?;
            }
            ("timer", "reset") => {
                self.left = SESSION;
                self.tick = None;
                out.send(self.timer())?;
            }
            ("timer", key @ ("start" | "pause")) => {
                if key == "start" {
                    if self.left == 0 {
                        self.left = SESSION;
                    }
                    self.tick = Some(Instant::now() + Duration::from_secs(1));
                } else {
                    self.tick = None;
                }
                out.send(self.timer())?;
            }
            ("level", key @ ("charging" | "low" | "critical")) => {
                out.send(Input::OutsideDown)?;
                out.send(self.alert(key))?;
            }
            ("level", "fullscreen") => {
                self.hidden = true;
                out.send(Input::Foreground(Foreground::Fullscreen))?;
                self.hidden_alert = Some(Instant::now() + PEEK_DURATION);
            }
            ("level", "idle") => {
                out.send(Input::OutsideDown)?;
                self.tick = None;
                for name in ["music", "timer", "download", "note"] {
                    out.send(Input::Command(HostCommand::End(id(name))))?;
                }
            }
            ("level", "all") => {
                self.solo = false;
                out.send(Input::OutsideDown)?;
                self.publish(out)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn expire(&mut self, out: &InputSender, now: Instant) -> Result<(), Error> {
        if let Some(at) = self.tick
            && at <= now
        {
            let seconds = (now.duration_since(at).as_secs() + 1).min(u64::from(self.left));
            self.left -= seconds as u32;
            self.tick = (self.left > 0).then(|| at + Duration::from_secs(seconds));
            out.send(self.timer())?;
        }
        if self.hidden_alert.is_some_and(|at| at <= now) {
            self.hidden_alert = None;
            out.send(self.alert("critical"))?;
        }
        if self.reveal.is_some_and(|at| at <= now) {
            self.reveal = None;
            self.hidden = false;
            out.send(Input::Foreground(Foreground::Normal))?;
        }
        Ok(())
    }
}

pub(crate) fn run(options: Options<'_>, fixture: bool) -> anyhow::Result<()> {
    let mut producer = None;
    let ui =
        island_win::run(options, |out| {
            let (store, loaded) = if fixture {
                (None, None)
            } else {
                let (s, r) = Store::start(out.clone(), |_| {})?;
                (Some(s), Some(r))
            };
            let (send, rx) = mpsc::sync_channel(64);
            let send = Arc::new(send);
            let live = Arc::downgrade(&send);
            producer = Some(thread::Builder::new().name("Island demo".into()).spawn(
                move || {
                    let result = run_demo(&out, fixture, loaded, rx, live.clone());
                    if result.is_err() && live.strong_count() > 0 {
                        let _ = out.quit();
                        return result;
                    }
                    Ok(())
                },
            )?);
            Ok(move |event| match event {
                StageEvent::Placements(groups) => {
                    if let Some(store) = &store {
                        store.update(groups);
                    }
                }
                other => {
                    if let Err(error) = send.try_send(other) {
                        tracing::warn!(%error, "demo event queue unavailable");
                    }
                }
            })
        });
    // The UI receiver has disconnected, so neither the producer nor a tray callback can
    // be stuck sending a final snapshot while we join the notification icon's OS thread.
    let result = producer.map(|worker| worker.join());
    ui?;
    if let Some(result) = result {
        result.map_err(|_| anyhow::anyhow!("demo producer panicked"))??;
    }
    Ok(())
}

fn run_demo(
    out: &InputSender,
    fixture: bool,
    loaded: Option<mpsc::Receiver<()>>,
    rx: mpsc::Receiver<StageEvent>,
    events: Weak<mpsc::SyncSender<StageEvent>>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    if !fixture {
        out.send(Input::AvoidCloseButtons(true))?;
    }
    let controls = Arc::new(tray::Tray::new(out.clone()));
    let window = demo_preferences(controls.clone());
    // Only the UI owns the sender. Its drop also releases an idle producer and the icon.
    let _icon = if fixture {
        None
    } else {
        Some(tray::start(
            controls.clone(),
            tray::Mode::Demo,
            window.clone(),
            move || {
                events
                    .upgrade()
                    .context("演示已关闭")?
                    .try_send(StageEvent::Menu(MenuAction::ReloadAll))
                    .context("无法重载演示插件")
            },
        )?)
    };
    if let Some(loaded) = loaded {
        let _ = loaded.recv();
    }
    let mut demo = Demo::new();
    // 自检使用固定三单元场景，原生编辑需要可激活的交互桌面。
    if !fixture {
        demo.note = Some("".into());
    }
    demo.publish(out)?;
    loop {
        demo.expire(out, Instant::now())?;
        let next = [demo.tick, demo.hidden_alert, demo.reveal]
            .into_iter()
            .flatten()
            .min();
        let event = match next {
            Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Ok(e) => e,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(e) => e,
                Err(_) => break,
            },
        };
        match event {
            StageEvent::Menu(action) => {
                if let Err(error) = demo.menu(action, &controls, &window, out) {
                    controls.report(error);
                }
            }
            other => demo.event(out, other)?,
        }
    }
    Ok(window.shutdown()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use island_core::layout::{Layout, Monospace, Paint, Slot, expanded};

    #[test]
    fn demo_menu_keeps_session_channel_choices_when_republishing_its_activities()
    -> Result<(), Error> {
        island_win::run(
            Options {
                skip_global_hotkey: true,
                ..Default::default()
            },
            |out| {
                let mut demo = Demo::new();
                let controls = Arc::new(tray::Tray::new(out.clone()));
                let window = demo_preferences(controls.clone());
                demo.solo = true;
                for action in [
                    MenuAction::SetResidency(ChannelId::new(PLUGIN, "music"), Residency::OnDemand),
                    MenuAction::DisableAlerts(ChannelId::new(PLUGIN, "charging")),
                    MenuAction::ReloadPlugin(PLUGIN.into()),
                    MenuAction::ReloadAll,
                ] {
                    demo.menu(action, &controls, &window, &out).unwrap();
                }
                assert!(!demo.solo);
                assert_eq!(
                    demo.policy.overrides["music"].resident,
                    Some(Residency::OnDemand)
                );
                assert_eq!(demo.policy.overrides["charging"].enabled, Some(false));
                assert_eq!(
                    demo.policy.overrides["critical"].break_fullscreen,
                    Some(true)
                );
                out.quit()?;
                Ok(|_| {})
            },
        )
    }

    fn panel(input: Input, tier: ExpandedSize) -> Layout {
        let views = match input {
            Input::Command(HostCommand::Upsert(s)) => s.views,
            Input::Command(HostCommand::Alert(s)) => s.views,
            _ => panic!("expected a published View snapshot"),
        };
        expanded(&views, tier, 1920., &Monospace)
    }

    #[test]
    fn timer_and_console_buttons_fill_aligned_rows_and_the_timer_has_a_primary_action() {
        const COLUMN: f32 = (340. - 2. * 10.) / 3.;
        let demo = Demo::new();
        for (input, tier, rows) in [
            (demo.timer(), ExpandedSize::M, 1),
            (demo.battery(), ExpandedSize::L, 2),
        ] {
            let layout = panel(input, tier);
            let buttons: Vec<_> = layout
                .primitives
                .iter()
                .filter_map(|p| match p.paint {
                    Paint::Button(ref b) if p.path.slot == Slot::Bottom => Some((p, b.accent)),
                    _ => None,
                })
                .collect();
            assert_eq!(buttons.len(), 3 * rows);
            for (i, (p, accent)) in buttons.iter().enumerate() {
                assert!((p.rect.width - COLUMN).abs() < 0.001);
                assert!((p.rect.x - (20. + (i % 3) as f32 * (COLUMN + 10.))).abs() < 0.001);
                assert!((p.rect.y - buttons[0].0.rect.y - (i / 3) as f32 * 48.).abs() < 0.001);
                assert_eq!((p.rect.height, p.radius), (38., 19.));
                assert_eq!(
                    *accent,
                    (tier == ExpandedSize::M && i == 0).then_some(Color::SEMANTIC_WARNING)
                );
            }
            if tier == ExpandedSize::M {
                let dial = layout
                    .primitives
                    .iter()
                    .find(|p| p.path.slot == Slot::Leading && matches!(p.paint, Paint::Ring(_)))
                    .unwrap();
                assert_eq!(dial.rect, Rect::new(24., 22., 48., 48.));
            }
        }
    }

    #[test]
    fn prominent_alert_fills_its_leading_and_bottom_slots() {
        let layout = panel(Demo::new().alert("critical"), ExpandedSize::Xl);
        let find = |slot, test: fn(&Paint) -> bool| {
            layout
                .primitives
                .iter()
                .find(|p| p.path.slot == slot && test(&p.paint))
                .unwrap()
        };
        let badge = find(
            Slot::Leading,
            |p| matches!(p, Paint::Symbol(s) if s.badge.is_some()),
        );
        assert_eq!(badge.rect, Rect::new(24., 20., 64., 64.));
        let metric = find(
            Slot::Trailing,
            |p| matches!(p, Paint::Text(run) if run.text.style == TextStyle::Kpi && run.text.content.as_ref() == "3%" && run.text.color == Some(Color::SEMANTIC_DESTRUCTIVE)),
        );
        assert!(metric.rect.x > badge.rect.right());
        let progress = find(Slot::Bottom, |p| matches!(p, Paint::Progress(_)));
        let caption = find(
            Slot::Bottom,
            |p| matches!(p, Paint::Text(run) if run.text.style == TextStyle::Caption),
        );
        let action = find(
            Slot::Bottom,
            |p| matches!(p, Paint::Button(b) if b.accent.is_none()),
        );
        assert_eq!(progress.rect, Rect::new(24., 100., 432., 6.));
        assert!(caption.rect.y >= progress.rect.bottom() && caption.rect.bottom() <= action.rect.y);
        assert_eq!(action.rect, Rect::new(24., 202., 432., 38.));
        assert!(
            matches!(&action.id, NodeId::Stable(Identity::Key(k)) if k.0.as_ref() == "dismiss")
        );
    }
}
