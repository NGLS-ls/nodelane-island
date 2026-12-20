use island_core::{
    Stage,
    activity::{
        ActivityId, ActivitySnapshot, ActivityViews, AlertEndReason, AlertSnapshot, ChannelPolicy,
        DEFAULT_ALERT_TTL, DetachedGroup, ExpandedViews, HostCommand, InterruptionLevel, Placement,
        Residency,
    },
    arbiter::{ChannelOverride, Owner, PluginPolicy},
    geometry::{Point, Viewport, contour_gap},
    layout::{Identity, Monospace, NodeId, Paint, Slot, ViewPath},
    scene::{Anchor, BlobId, SceneBlob, Segment, SegmentKind},
    stage::{Foreground, Gesture, Input, StageEvent},
    view::{Align, Rect, TextStyle, View},
};
use std::time::{Duration, Instant};

#[path = "stage_input/avoidance.rs"]
mod avoidance;
#[path = "stage_input/button.rs"]
mod button;
#[path = "stage_input/edges.rs"]
mod edges;
#[path = "stage_input/menu_navigation.rs"]
mod menu_navigation;
#[path = "stage_input/pager.rs"]
mod pager;
#[path = "stage_input/progress.rs"]
mod progress;
#[path = "stage_input/reduced_motion.rs"]
mod reduced_motion;
#[path = "stage_input/regressions.rs"]
mod regressions;
#[path = "stage_input/scroll.rs"]
mod scroll;
#[path = "stage_input/segmented.rs"]
mod segmented;
#[path = "stage_input/selector.rs"]
mod selector;
#[path = "stage_input/slider.rs"]
mod slider;
#[path = "stage_input/timing.rs"]
mod timing;
#[path = "stage_input/toggle.rs"]
mod toggle;
#[path = "stage_input/transient.rs"]
mod transient;

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 144);
const DOCK: BlobId = BlobId::Anchor(Anchor::Dock);
const CARD: BlobId = BlobId::Expanded(Anchor::Dock);

#[test]
fn instant_charts_interrupt_fades_and_samples_once_then_sleep() {
    use island_core::view::{Canvas, CanvasOp, Color, Series, SeriesKind, ViewKind};

    let bar = |v| CanvasOp::Rect {
        rect: Rect::new(0., 0., 4., v * 16.),
        corner: 1.,
        color: Color::TEXT_PRIMARY.into(),
    };
    for kind in [SeriesKind::Sparkline, SeriesKind::Waveform] {
        let progress = |v| if kind == SeriesKind::Waveform { v } else { 1. };
        let update = |v, instant| {
            let mut a = snapshot("meter", 1);
            a.views.compact_leading = Some(View::new(ViewKind::Canvas(Canvas {
                width: 16.,
                height: 16.,
                ops: [bar(v)].into(),
                scroll: None,
                instant,
                hover: false,
                generation: 0,
            })));
            a.views.compact_trailing = Some(View::new(ViewKind::Series(Series {
                kind,
                samples: [v, 1. - v].into(),
                color: None,
                progress: progress(v),
                binding: None,
                instant,
            })));
            a
        };
        for reduced in [false, true] {
            let mut h = Host::new(reduced);
            h.upsert(update(0., false));
            h.ticks(180);
            h.upsert(update(0., false));
            assert_eq!(h.ticks(144), 0);
            h.upsert(update(1., false));
            assert_eq!(h.ticks(3), 3);
            // 打断默认过渡后，极小的柱高变化也只能重绘一次，不能整图闪动。
            for v in [0.5, 0.50001] {
                h.upsert(update(v, true));
                assert_eq!(h.ticks(144), 1);
                let mut layers = 0;
                h.stage.draw_commands(|c| {
                    assert_eq!((c.opacity, c.scale, c.blur), (1., 1., 0.));
                    match c.paint {
                        Paint::Canvas(s) => assert_eq!(&*s.ops, &[bar(v)]),
                        Paint::Series(s) => {
                            assert!(c.samples.is_empty());
                            assert_eq!(&*s.samples, &[v, 1. - v]);
                            assert_eq!(c.progress, Some(progress(v)));
                        }
                        _ => unreachable!(),
                    }
                    layers += 1;
                });
                assert_eq!(layers, 2);
                h.upsert(update(v, true));
                assert_eq!(h.ticks(144), 0);
                assert_eq!(h.stage.next_deadline(), None);
            }
            // A → B 淡换中直切 C 并修改透明度，旧画布立即消失，透明度继续平滑变化。
            h.upsert(update(1., false));
            h.ticks(3);
            let mut next = update(0.25, true);
            next.views.compact_leading.as_mut().unwrap().common.opacity = 0.5;
            h.upsert(next);
            for frames in [1, 180] {
                h.ticks(frames);
                let mut alpha = None;
                h.stage.draw_commands(|c| {
                    if let Paint::Canvas(s) = c.paint {
                        assert_eq!(&*s.ops, &[bar(0.25)]);
                        assert!(alpha.replace(c.opacity).is_none());
                    }
                });
                assert_eq!(alpha.unwrap() == 0.5, frames == 180);
            }
        }
    }
}

#[test]
fn series_interruptions_keep_sample_velocity_and_come_to_rest_at_any_refresh_rate() {
    use island_core::view::{Series, SeriesKind, ViewKind};
    let sample = |h: &Host| {
        let mut reading = None;
        h.stage.draw_commands(|c| {
            if c.interactive && matches!(c.paint, Paint::Series(_)) {
                reading = c.samples.first().copied();
            }
        });
        reading
    };
    for kind in [
        SeriesKind::Waveform,
        SeriesKind::Equalizer,
        SeriesKind::Sparkline,
    ] {
        let update = |v: f32| {
            let mut a = snapshot("meter", 1);
            a.views.compact_trailing = Some(
                View::new(ViewKind::Series(Series {
                    kind,
                    samples: [v, 1. - v].into(),
                    color: None,
                    progress: 1.,
                    binding: None,
                    instant: false,
                }))
                .key("meter"),
            );
            a
        };
        let mut reference = None;
        for hz in [60, 120, 144, 240] {
            let mut h = Host::new(false);
            h.upsert(update(0.));
            h.ticks(180);
            let dt = Duration::from_secs_f64(1. / f64::from(hz));
            let run = |h: &mut Host| {
                for _ in 0..hz / 12 {
                    h.now += dt;
                    h.stage.advance(dt.as_secs_f32(), h.now);
                }
                sample(h).unwrap()
            };
            h.upsert(update(1.));
            let first = run(&mut h);
            assert!(first.velocity() > 0. && first.value < 1.);
            h.upsert(update(0.));
            let retargeted = sample(&h).unwrap();
            assert_eq!(
                (first.value, first.velocity()),
                (retargeted.value, retargeted.velocity())
            );
            let reversed = run(&mut h);
            assert!(reversed.velocity() < 0.);
            assert!((reversed.value - *reference.get_or_insert(reversed.value)).abs() < 0.0001);
            h.ticks(180);
            assert_eq!(sample(&h).unwrap().value, 0.);
            assert_eq!(h.ticks(144), 0);
        }
    }
}

#[test]
fn series_reducing_motion_mid_update_fades_from_the_frozen_wave() {
    use island_core::view::{Series, SeriesKind, ViewKind};
    let mut h = Host::new(false);
    for value in [0., 1.] {
        let mut a = snapshot("meter", 1);
        a.views.compact_trailing = Some(
            View::new(ViewKind::Series(Series {
                kind: SeriesKind::Waveform,
                samples: [value, 1.].into(),
                color: None,
                progress: value,
                binding: None,
                instant: false,
            }))
            .key("wave"),
        );
        h.upsert(a);
        h.ticks(if value == 0. { 180 } else { 3 });
    }
    let waves = |h: &Host| {
        let mut layers = Vec::new();
        h.stage.draw_commands(|c| {
            if let Paint::Series(s) = c.paint {
                layers.push((
                    c.samples.first().map_or(s.samples[0], |p| p.value),
                    c.progress.unwrap(),
                    c.opacity,
                ));
            }
        });
        layers
    };
    let before = waves(&h);
    let (height, played, _) = before[0];
    assert!(height > 0. && height < 1. && played > 0. && played < 1.);
    h.input(Input::ReducedMotion(true));
    assert_eq!(waves(&h), before);
    h.ticks(4);
    let fading = waves(&h);
    assert_eq!(fading.len(), 2);
    assert!(
        fading
            .iter()
            .any(|&(v, p, alpha)| v == height && p == played && alpha < 1.)
    );
    h.ticks(180);
    assert_eq!(waves(&h), [(1., 1., 1.)]);
    assert_eq!(h.ticks(144), 0);
}

fn id(name: &str) -> ActivityId {
    ActivityId::new("test", name)
}

fn snapshot(name: &str, priority: u8) -> ActivitySnapshot {
    ActivitySnapshot {
        id: id(name),
        channel: "default".into(),
        priority,
        active: false,
        accent: None,
        views: ActivityViews {
            compact_leading: Some(View::text("compact", TextStyle::Label)),
            minimal: Some(View::symbol("Clock")),
            expanded: ExpandedViews {
                center: Some(View::text("expanded", TextStyle::Title)),
                ..Default::default()
            },
            ..Default::default()
        },
    }
}

fn alert(name: &str, channel: &str) -> Input {
    Input::Command(HostCommand::Alert(Box::new(AlertSnapshot {
        id: id(name),
        revision: 0,
        clickable: false,
        channel: channel.into(),
        duration: None,
        ttl: DEFAULT_ALERT_TTL,
        accent: None,
        views: snapshot(name, 0).views,
    })))
}

fn with_peek(mut policy: PluginPolicy) -> Input {
    policy.channels.insert(
        "brief".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Peek,
            enabled: true,
        },
    );
    Input::Configure("test".into(), policy)
}

fn restore(id: ActivityId, placement: Placement) -> Input {
    Input::Restore(DetachedGroup {
        members: vec![id],
        placement,
    })
}

fn left_down(p: Point) -> Input {
    Input::Down(p, Gesture::Left)
}

fn viewport() -> Viewport {
    Viewport {
        monitor: Rect::new(-320., 0., 1920., 1080.),
        work: Rect::new(-320., 32., 1920., 1000.),
    }
}

struct Host {
    stage: Stage<Monospace>,
    now: Duration,
}
impl Host {
    fn new(reduced: bool) -> Self {
        Self {
            stage: Stage::new(viewport(), reduced, Monospace),
            now: Duration::ZERO,
        }
    }
    fn input(&mut self, input: Input) {
        self.stage.handle(input, self.now);
    }
    fn upsert(&mut self, s: ActivitySnapshot) {
        self.input(Input::Command(HostCommand::Upsert(Box::new(s))));
    }
    fn tick(&mut self) -> bool {
        self.now += FRAME;
        self.stage.advance(FRAME.as_secs_f32(), self.now)
    }
    fn ticks(&mut self, count: usize) -> usize {
        (0..count).filter(|_| self.tick()).count()
    }
    fn blob(&self, id: &BlobId) -> &SceneBlob {
        self.stage
            .frame()
            .blobs
            .iter()
            .find(|b| &b.id == id)
            .expect("visible Blob")
    }
    fn center(&self, anchor: Anchor) -> Point {
        self.blob(&BlobId::Anchor(anchor)).contour.center
    }
    fn anchor(&self, name: &str) -> Anchor {
        self.stage.anchor_for(&id(name)).expect("visible Activity")
    }
    fn segment(&self, name: &str) -> Segment<'_> {
        self.stage
            .segments(&BlobId::Anchor(self.anchor(name)))
            .find(|s| s.owner == &Owner::Activity(id(name)))
            .expect("visible Segment")
    }
    fn segment_center(&self, name: &str) -> Point {
        self.segment(name).rect.midpoint()
    }
    fn click(&mut self, p: Point) {
        self.input(left_down(p));
        self.input(Input::Up(p));
    }
    fn detached(&self) -> impl Iterator<Item = &SceneBlob> {
        self.stage
            .frame()
            .blobs
            .iter()
            .filter(|b| matches!(b.id, BlobId::Anchor(Anchor::Detached(_))))
    }
    fn begin_drag(&mut self, anchor: Anchor, to: Point) {
        let from = self.center(anchor);
        self.input(left_down(from));
        self.input(Input::Move(to));
        assert!(self.stage.capturing());
    }

    fn take_placement(&mut self) -> DetachedGroup {
        let mut events = self.stage.drain_events();
        let Some(StageEvent::Placements(mut groups)) = events.next() else {
            panic!("松手应保存停放位置");
        };
        assert!(events.next().is_none());
        assert_eq!(groups.len(), 1);
        groups.pop().unwrap()
    }
}

fn near(a: f32, b: f32) {
    assert!((a - b).abs() < 0.01, "{a} != {b}");
}

#[test]
fn short_and_narrow_work_areas_keep_dock_and_both_header_actions_clickable() {
    for reduced in [false, true] {
        let mut h = Host::new(reduced);
        let mut a = snapshot("a", 1);
        a.views.expanded.size = island_core::activity::ExpandedSize::Xl;
        a.views.expanded.trailing = Some(View::hstack(
            8.,
            vec![
                View::button(View::text("原文", TextStyle::Label)).key("toggle"),
                View::button(View::symbol("Copy")).key("copy"),
            ],
        ));
        h.upsert(a);
        h.upsert(snapshot("b", 2));
        h.ticks(180);
        h.click(h.segment_center("a"));
        for (w, height) in [(546.4, 288.), (288., 492.8)] {
            let work = Rect::new(0., 0., w, height);
            h.input(Input::Viewport(Viewport {
                monitor: work,
                work,
            }));
            h.ticks(180);
            let dock = h.blob(&DOCK).contour.rect();
            let card = h.blob(&CARD).contour.rect();
            near(card.y, dock.bottom() + 6.);
            assert!(card.bottom() <= height - 8.);
            assert_eq!(
                h.stage.hit_test(h.segment_center("b")).unwrap().owner,
                Some(Owner::Activity(id("b")))
            );
            let mut actions = 0;
            h.stage.draw_commands(|c| {
                if matches!(c.paint, Paint::Button(_)) && c.interactive {
                    assert!(c.rect.width >= 36.);
                    let hit = h.stage.hit_test(c.rect.midpoint()).unwrap();
                    assert_eq!(&hit.button.unwrap().0, c.node);
                    actions += 1;
                }
            });
            assert_eq!(actions, 2);
        }
    }
}

#[test]
fn xl_leaves_the_detached_group_accessible_in_a_short_work_area() {
    use island_core::activity::ExpandedSize;

    let mut h = Host::new(false);
    let screen = Rect::new(0., 0., 1024., 492.);
    h.input(Input::Viewport(Viewport {
        monitor: screen,
        work: screen,
    }));
    let mut a = snapshot("a", 1);
    a.views.expanded.size = ExpandedSize::Xl;
    a.views.expanded.trailing = Some(
        View::button(View::symbol("Play"))
            .key("fold")
            .frame(Some(54.), Some(44.)),
    );
    h.upsert(a.clone());
    h.upsert(snapshot("b", 2));
    h.input(Input::Restore(DetachedGroup {
        members: vec![id("a"), id("b")],
        placement: Placement::clamped(0.5, 0.5),
    }));
    h.ticks(180);
    let anchor = h.anchor("a");
    let parked = h.center(anchor);
    h.click(h.segment_center("a"));
    h.ticks(180);
    let card = h.blob(&BlobId::Expanded(anchor)).contour.rect();
    near(card.y, 8.);
    near(card.height, 260.);
    near(
        h.blob(&BlobId::Anchor(anchor)).contour.rect().y,
        card.bottom() + 6.,
    );
    assert_eq!(
        h.stage.hit_test(h.segment_center("b")).unwrap().owner,
        Some(Owner::Activity(id("b")))
    );
    // 点击按钮缩小档位时展开体会翻到锚点下方，未移动的鼠标不应触发移出收起。
    let mut button = None;
    h.stage.draw_commands(|cmd| {
        if cmd.interactive && matches!(cmd.paint, Paint::Button(_)) {
            button = Some(cmd.rect.midpoint());
        }
    });
    let p = button.unwrap();
    h.click(p);
    assert!(
        h.stage
            .drain_events()
            .any(|e| matches!(e, StageEvent::Click { .. }))
    );
    a.views.expanded.size = ExpandedSize::M;
    h.upsert(a);
    h.ticks(180);
    assert!(h.blob(&BlobId::Expanded(anchor)).contour.rect().y > parked.y);
    assert!(h.stage.keeps_user_expansion(p));
    h.input(Input::Move(Point::new(p.x + 2., p.y)));
    assert!(h.stage.collapse_deadline().is_some());
    h.click(h.segment_center("b"));
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Activity(id("b")))
    );
    h.input(Input::OutsideDown);
    h.ticks(180);
    assert_eq!(h.center(anchor), parked);
}

#[test]
fn threshold_capture_loss_and_merge_emit_one_placement_per_release() {
    let mut h = Host::new(false);
    h.upsert(snapshot("a", 1));
    h.ticks(180);
    let primary = h.center(Anchor::Dock);
    h.input(left_down(primary));
    h.input(Input::Move(Point::new(primary.x + 2.99, primary.y + 2.)));
    assert!(!h.stage.capturing());
    h.input(Input::Up(Point::new(primary.x + 2.99, primary.y + 2.)));
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Activity(id("a")))
    );
    h.input(Input::OutsideDown);
    h.ticks(180);
    let origin = h.center(Anchor::Dock);
    h.begin_drag(Anchor::Dock, Point::new(origin.x, origin.y + 4.));
    assert!(h.stage.arbiter().decision().dock.is_empty());
    let desired = Point::new(250., 500.);
    h.input(Input::Move(desired));
    h.ticks(180);
    let moving = h.blob(&BlobId::Anchor(h.anchor("a")));
    near(moving.contour.center.x, desired.x);
    near(moving.contour.center.y, desired.y);
    near(moving.contour.blob.height, 34. * 1.04);
    near(moving.shadows.key.offset_y, 8.);
    h.input(Input::CaptureLost);
    assert!(!h.stage.capturing());
    let saved = h.take_placement();
    assert_eq!(saved.members, [id("a")]);
    assert_eq!(saved.placement, viewport().placement(desired));
    h.input(Input::Up(desired));
    assert!(h.stage.drain_events().next().is_none());
    h.ticks(180);
    // 按下和松手之间没有绘制帧，短拖仍应保存实际落点。
    let end = Point::new(desired.x + 12., desired.y);
    h.input(Input::Down(desired, Gesture::Right));
    h.input(Input::Up(end));
    h.ticks(180);
    near(h.segment_center("a").x, end.x);
    assert_eq!(h.take_placement().placement, viewport().placement(end));
    h.begin_drag(h.anchor("a"), viewport().dock());
    h.ticks(180);
    h.input(Input::Up(viewport().dock()));
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [StageEvent::Placements(vec![])]
    );
    h.ticks(180);
    assert_eq!(h.detached().count(), 0);
    assert_eq!(
        h.stage.arbiter().decision().dock.first().cloned(),
        Some(Owner::Activity(id("a")))
    );
    assert!(h.stage.arbiter().decision().expanded.is_none());
}

#[test]
fn tearing_a_minimal_segment_preserves_its_view_until_the_bridge_breaks() {
    let mut h = Host::new(true);
    let work = Rect::new(0., 0., 380., 700.);
    h.input(Input::Viewport(Viewport {
        monitor: work,
        work,
    }));
    for (name, priority) in [("main", 3), ("second", 2), ("third", 1)] {
        let mut a = snapshot(name, priority);
        a.views.compact_leading = Some(View::progress(0.5, None));
        h.upsert(a);
    }
    h.ticks(180);
    let third = h.segment("third");
    assert_eq!(third.kind, SegmentKind::Minimal);
    assert_eq!((third.rect.width, third.rect.height), (26., 26.));
    let from = third.rect.midpoint();
    h.input(left_down(from));
    h.input(Input::Move(Point::new(from.x, from.y + 4.)));
    assert!(h.stage.capturing());
    h.ticks(60);
    assert_eq!(h.segment("third").kind, SegmentKind::Minimal);
    near(h.center(Anchor::Dock).x, work.midpoint().x);
    let target = Point::new(from.x, 250.);
    h.input(Input::Move(target));
    h.ticks(180);
    assert_eq!(h.segment("third").kind, SegmentKind::Compact);
    assert!(h.segment("third").rect.width >= 168.);
    assert_eq!(h.stage.segments(&DOCK).count(), 2);
    assert!(
        h.stage
            .frame()
            .clusters
            .iter()
            .all(|c| c.couplings().is_empty())
    );
    h.input(Input::Up(target));
    assert_eq!(h.take_placement().members, [id("third")]);
}

#[test]
fn saved_placement_restores_after_end_fullscreen_and_work_area_change() {
    let mut h = Host::new(true);
    let saved = Placement::clamped(0.93, 0.92);
    h.input(restore(id("parked"), saved));
    h.upsert(snapshot("parked", 5));
    h.upsert(snapshot("main", 4));
    h.ticks(240);
    near(h.center(h.anchor("parked")).x, viewport().restore(saved).x);
    h.input(Input::Foreground(Foreground::Fullscreen));
    assert_eq!(
        h.stage.next_deadline(),
        Some(h.now + Duration::from_millis(150))
    );
    h.ticks(10);
    h.input(Input::Foreground(Foreground::Normal));
    assert_eq!(h.stage.next_deadline(), None);
    assert!(!h.stage.arbiter().hidden());
    h.input(Input::Foreground(Foreground::Fullscreen));
    h.ticks(180);
    assert!(h.stage.arbiter().hidden());
    assert!(h.stage.frame().blobs.is_empty());
    assert!(h.stage.frame().hit(viewport().restore(saved)).is_none());
    assert!(h.stage.next_deadline().is_none());
    h.input(Input::Foreground(Foreground::Normal));
    h.ticks(180);
    let next = Viewport {
        monitor: Rect::new(120., 0., 900., 570.),
        work: Rect::new(120., 42., 900., 490.),
    };
    h.input(Input::Viewport(next));
    h.ticks(180);
    let restored = h.blob(&BlobId::Anchor(h.anchor("parked"))).contour.rect();
    assert!(restored.right() <= next.work.right() - 8.);
    assert!(restored.bottom() <= next.work.bottom() - 8.);
    h.click(restored.midpoint());
    h.ticks(180);
    let expanded = h.blob(&BlobId::Expanded(h.anchor("parked"))).contour.rect();
    near(expanded.bottom() + 6., restored.y);
    assert!(expanded.right() <= next.work.right() - 8.);
    h.input(Input::Command(HostCommand::End(id("parked"))));
    h.ticks(180);
    assert_eq!(h.detached().count(), 0);
    h.upsert(snapshot("parked", 5));
    h.ticks(240);
    assert_eq!(h.detached().count(), 1);
    assert!(h.stage.drain_events().next().is_none());
}

fn small_monitor() -> Viewport {
    // 与 viewport() 的逻辑区间分开，也能用于同一桌面的双屏测试。
    Viewport {
        monitor: Rect::new(3600., 0., 640., 400.),
        work: Rect::new(3648., 0., 592., 360.),
    }
}

#[test]
fn a_parked_group_keeps_its_screen_and_yields_only_while_the_dock_is_there() {
    let (a, b) = (viewport(), small_monitor());
    let screens = [(1, a), (2, b)];
    let mut h = Host::new(false);
    h.stage.set_desktop(a, screens, h.now);
    h.upsert(snapshot("a", 1));
    h.ticks(180);
    // 跨屏撤销的第一帧，文字就要回到源胶囊。
    h.begin_drag(Anchor::Dock, b.work.midpoint());
    h.ticks(180);
    h.input(Input::CancelInteraction);
    let mut ink = false;
    h.stage.draw_commands(|c| {
        if c.opacity > 0. {
            assert_eq!(*c.blob, DOCK);
            assert!(h.blob(&DOCK).contour.sdf(c.rect.midpoint()) <= 0.);
            ink = true;
        }
    });
    assert!(ink);
    // 移动消息合并到松手，落点正好是另一屏的 Dock 位置。
    h.input(left_down(h.center(Anchor::Dock)));
    h.input(Input::Up(b.dock()));
    let saved = h.take_placement();
    let mut h = Host::new(false);
    h.stage.set_desktop(a, screens, h.now);
    h.input(Input::Restore(saved));
    h.upsert(snapshot("a", 1));
    h.ticks(180);
    let parked = h.anchor("a");
    near(h.center(parked).distance(b.dock()), 0.);
    h.stage.set_desktop(b, screens, h.now);
    assert!(h.center(parked).distance(b.dock()) >= 34.);
    h.stage.set_desktop(a, screens, h.now);
    near(h.center(parked).distance(b.dock()), 0.);
    assert!(h.stage.drain_events().next().is_none());
    h.input(Input::AutoHideDock(true));
    h.ticks(900);
    near(h.blob(&DOCK).contour.blob.height, 8.);
    h.input(Input::ReturnMembers(vec![id("a")]));
    h.ticks(180);
    assert_eq!(h.anchor("a"), Anchor::Dock);
    assert!(h.stage.presentation(&id("a")).is_some());
    assert_eq!(h.ticks(10), 0);
}

#[test]
fn a_drop_without_room_on_the_other_screen_returns_without_crossing_the_desktop() {
    let (a, mut b) = (viewport(), small_monitor());
    b.work.height = 40.;
    let mut h = Host::new(false);
    h.stage.set_desktop(a, [(1, a), (2, b)], h.now);
    h.upsert(snapshot("a", 1));
    h.ticks(180);
    h.input(left_down(h.center(Anchor::Dock)));
    h.input(Input::Up(b.work.midpoint()));
    for _ in 0..180 {
        h.tick();
        assert!(h.detached().all(|p| p.contour.center.x >= b.monitor.x));
    }
    assert_eq!(h.anchor("a"), Anchor::Dock);
}

#[test]
fn dragging_across_displays_interrupts_an_attachments_exit_on_the_old_screen() {
    for reduced in [false, true] {
        let (a, b) = (viewport(), small_monitor());
        let mut h = Host::new(reduced);
        h.stage.set_desktop(b, [(1, a), (2, b)], h.now);
        h.input(restore(id("a"), Placement::clamped(0.05, 0.3)));
        h.upsert(snapshot("a", 1));
        h.ticks(180);
        let anchor = h.anchor("a");
        let at = h.center(anchor);
        h.input(Input::Down(at, Gesture::Right));
        h.input(Input::Up(at));
        assert!(h.stage.menu().unwrap().bounds.right() <= a.work.right());
        h.input(Input::OutsideDown);
        h.ticks(180);
        h.click(at);
        h.ticks(180);
        let card = BlobId::Expanded(anchor);
        assert!(h.blob(&card).contour.rect().right() <= a.work.right());
        h.input(Input::OutsideDown);
        h.ticks(4);
        h.blob(&card);
        let point = b.work.midpoint();
        h.begin_drag(anchor, point);
        h.tick();
        assert!(!h.stage.frame().blobs.iter().any(|p| p.id == card));
        assert!(h.stage.frame().hit(point).is_some());
    }
}

#[test]
fn switching_monitors_reflows_detached_groups_before_the_first_frame() {
    let next = small_monitor();
    for hidden in [false, true] {
        let mut h = Host::new(false);
        // Well-separated on the original monitor, these Placements collide on the smaller one.
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            h.input(restore(
                id(name),
                Placement::clamped(0.68 + i as f32 * 0.15, 0.98),
            ));
            h.upsert(snapshot(name, 1));
        }
        h.ticks(360);
        let original: Vec<_> = h.detached().map(|b| (b.id, b.contour.center)).collect();
        assert_eq!(original.len(), 3);
        if hidden {
            h.input(Input::Hidden(true));
            h.ticks(240);
        }
        h.stage.move_to_monitor(next, h.now);
        if hidden {
            h.input(Input::Hidden(false));
            h.tick();
        }
        for _ in 0..180 {
            let blobs: Vec<_> = h.detached().map(|b| b.contour).collect();
            assert_eq!(blobs.len(), 3);
            for (i, &blob) in blobs.iter().enumerate() {
                let r = blob.rect();
                assert!(
                    r.x >= next.work.x && r.right() <= next.work.right(),
                    "{r:?}"
                );
                assert!(
                    r.y >= next.work.y && r.bottom() <= next.work.bottom(),
                    "{r:?}"
                );
                assert!(
                    blobs[..i]
                        .iter()
                        .all(|&other| contour_gap(blob, other) >= 15.99)
                );
            }
            h.tick();
        }
        assert!(h.stage.is_settled());
        h.stage.move_to_monitor(viewport(), h.now);
        for (id, center) in original {
            assert_eq!(h.blob(&id).contour.center, center);
        }
        assert!(h.stage.drain_events().next().is_none());
    }
}

#[test]
fn switching_monitors_discards_a_retiring_detached_blob_and_its_animation() {
    let dock = BlobId::Anchor(Anchor::Dock);
    for reduced in [true, false] {
        let mut h = Host::new(reduced);
        h.input(restore(id("parked"), Placement::clamped(0.9, 0.9)));
        h.upsert(snapshot("parked", 1));
        h.ticks(240);
        let parked = BlobId::Anchor(h.anchor("parked"));
        h.input(Input::Command(HostCommand::End(id("parked"))));
        h.tick();
        assert!(h.blob(&parked).opacity > 0.);

        h.stage.move_to_monitor(small_monitor(), h.now);
        let frame = h.stage.frame();
        assert_eq!(frame.blobs.len(), 1);
        assert_eq!(frame.blobs[0].id, dock);
        assert_eq!(frame.clusters.len(), 1);
        assert!(
            h.stage.is_settled(),
            "the removed Detached Blob still requests frames"
        );
        assert_eq!(h.ticks(120), 1, "only the new viewport needs a frame");
    }
}

#[test]
fn switching_monitors_during_collapse_keeps_the_keyed_destination_only() {
    let dock = BlobId::Anchor(Anchor::Dock);
    let expanded = BlobId::Expanded(Anchor::Dock);
    for reduced in [true, false] {
        let mut h = Host::new(reduced);
        let mut activity = snapshot("music", 1);
        activity.views.compact_leading = Some(View::text("title", TextStyle::Label).key("title"));
        activity.views.expanded.center = Some(View::text("title", TextStyle::Title).key("title"));
        activity.views.expanded.trailing = Some(View::text("details", TextStyle::Label));
        h.upsert(activity);
        h.ticks(240);
        h.click(h.segment_center("music"));
        h.ticks(240);
        let mut source = Vec::new();
        h.stage.draw_commands(|c| {
            if let Paint::Text(run) = c.paint {
                assert_eq!(c.blob, &expanded);
                assert_eq!(c.opacity, 1.);
                source.push(run.text.content.as_ref());
            }
        });
        assert!(source.contains(&"title") && source.contains(&"details"));
        h.input(Input::OutsideDown);
        h.tick();
        assert!(h.blob(&expanded).opacity > 0.);

        h.stage.move_to_monitor(small_monitor(), h.now);
        let mut title_opacity = None;
        for _ in 0..180 {
            let frame = h.stage.frame();
            assert_eq!(frame.blobs.len(), 1);
            assert_eq!(frame.blobs[0].id, dock);
            assert_eq!(frame.clusters.len(), 1);
            title_opacity = None;
            h.stage.draw_commands(|c| {
                if let Paint::Text(run) = c.paint {
                    assert_eq!(run.text.content.as_ref(), "title");
                    assert_eq!(c.path.slot, Slot::CompactLeading);
                    assert!(h.blob(&dock).contour.sdf(c.rect.midpoint()) <= 0.);
                    assert!(title_opacity.replace(c.opacity).is_none());
                }
            });
            h.tick();
        }
        assert_eq!(title_opacity, Some(1.));
        assert_eq!(h.ticks(120), 0);
    }
}

#[test]
fn switching_monitors_updates_segment_hit_rects_before_the_first_frame() {
    let mut h = Host::new(false);
    let dock = BlobId::Anchor(Anchor::Dock);
    for (rank, name) in ["a", "b", "c", "d", "e", "f"].into_iter().enumerate() {
        let mut activity = snapshot(name, rank as u8);
        activity.views.compact_leading = Some(
            View::button(View::text(name, TextStyle::Label))
                .key("open")
                .frame(Some(100.), None),
        );
        h.upsert(activity);
    }
    h.ticks(240);
    let slots = |h: &Host| {
        h.stage
            .segments(&dock)
            .map(|s| (s.owner.clone(), s.kind, s.rect))
            .collect::<Vec<_>>()
    };
    let wide = slots(&h);
    assert_eq!(wide.len(), 6);
    let screen = Rect::new(0., 0., 232., 480.);
    h.stage.move_to_monitor(
        Viewport {
            monitor: screen,
            work: screen,
        },
        h.now,
    );
    let narrow = slots(&h);
    assert_eq!(narrow.len(), 2);
    assert_eq!(narrow[1].1, SegmentKind::Overflow(5));
    let capsule = h.blob(&dock).contour.rect();
    assert!(
        narrow
            .iter()
            .all(|(_, _, r)| r.x >= capsule.x && r.right() <= capsule.right())
    );
    let (owner, _, slot) = &narrow[0];
    let mut button = None;
    h.stage.draw_commands(|cmd| {
        if cmd.owner == owner && matches!(cmd.paint, Paint::Button(_)) {
            button = Some(cmd.rect.midpoint());
        }
    });
    let center = button.expect("button in surviving Compact Segment");
    assert!(slot.contains(center.x, center.y));
    h.ticks(240);
    assert_eq!(slots(&h), narrow);
    h.stage.move_to_monitor(viewport(), h.now);
    assert_eq!(slots(&h), wide);
}

#[test]
fn a_monitor_disconnect_ends_capture_in_the_original_coordinate_system() {
    let mut h = Host::new(true);
    let (primary, other) = (small_monitor(), viewport());
    let screens = [(1, primary), (2, other)];
    h.stage.set_desktop(other, screens, h.now);
    h.upsert(snapshot("a", 1));
    h.ticks(180);
    let destination = Point::new(1250., 750.);
    h.begin_drag(Anchor::Dock, destination);
    h.ticks(240);

    let saved = Placement {
        monitor: Some(2),
        ..other.placement(destination)
    };
    h.stage.set_desktop(primary, [screens[0]], h.now);
    assert!(!h.stage.capturing());
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [StageEvent::Placements(vec![DetachedGroup {
            members: vec![id("a")],
            placement: saved
        }])]
    );
    near(h.center(h.anchor("a")).distance(primary.restore(saved)), 0.);
    h.input(Input::Up(primary.dock()));
    h.stage.set_desktop(primary, screens, h.now);
    assert_eq!(h.center(h.anchor("a")), destination);
    assert!(h.stage.drain_events().next().is_none());
}

#[test]
fn alert_and_expanded_anchor_cannot_be_dragged_and_clicking_a_banner_button_ends_it() {
    let mut h = Host::new(false);
    h.input(with_peek(PluginPolicy::default()));
    h.input(alert("peek", "brief"));
    h.ticks(85);
    let primary = h.center(Anchor::Dock);
    let far = Point::new(primary.x, primary.y + 60.);
    h.input(left_down(primary));
    h.input(Input::Move(far));
    assert!(!h.stage.capturing());
    h.input(Input::Up(far));
    h.input(Input::Command(HostCommand::Dismiss(id("peek"))));
    let mut a = snapshot("main", 1);
    a.views.expanded.center = Some(View::button(View::symbol("Next")).key("next"));
    h.upsert(a.clone());
    h.ticks(180);
    let primary = h.center(Anchor::Dock);
    h.click(primary);
    h.ticks(180);
    h.input(left_down(primary));
    h.input(Input::Move(far));
    assert!(!h.stage.capturing());
    h.input(Input::Up(far));
    h.input(Input::OutsideDown);
    let banner = AlertSnapshot {
        id: id("banner"),
        revision: 9,
        clickable: false,
        channel: "alert".into(),
        duration: Some(Duration::from_secs(8)),
        ttl: DEFAULT_ALERT_TTL,
        accent: None,
        views: a.views,
    };
    h.input(Input::Command(HostCommand::Alert(Box::new(banner))));
    h.ticks(180);
    let mut button = None;
    h.stage.draw_commands(|cmd| {
        if cmd.interactive && matches!(cmd.paint, Paint::Button(_)) {
            button = Some(cmd.rect.midpoint());
        }
    });
    let button = button.expect("Expanded Button has a hit region");
    h.input(Input::Move(button));
    h.ticks(100);
    assert!(h.stage.next_deadline().is_none());
    h.input(left_down(button));
    h.ticks(90);
    let mut pressed = false;
    h.stage.draw_commands(|cmd| {
        if matches!(cmd.paint, Paint::Button(_)) && cmd.interactive {
            near(cmd.button_feedback, 2.);
            near(cmd.scale, 0.94);
            pressed = true;
        }
    });
    assert!(pressed);
    h.input(Input::Up(button));
    let events: Vec<_> = h.stage.drain_events().collect();
    assert_eq!(
        events,
        [
            StageEvent::Click {
                owner: Owner::Alert(id("banner")),
                toggle: None,
                node: NodeId::Stable(Identity::Key("next".into())),
                path: ViewPath {
                    generation: 0,
                    slot: Slot::Center,
                    children: [].into()
                },
            },
            StageEvent::AlertEnded(id("banner"), 9, AlertEndReason::User),
        ]
    );
}

#[test]
fn fullscreen_exception_only_reveals_the_permitted_prominent_and_its_anchor() {
    let mut h = Host::new(true);
    h.upsert(snapshot("main", 2));
    h.upsert(snapshot("minimal", 1));
    h.input(restore(id("parked"), Placement::clamped(0.3, 0.4)));
    h.upsert(snapshot("parked", 3));
    h.ticks(240);
    let mut p = PluginPolicy::default();
    p.channels.insert(
        "prominent".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Prominent,
            enabled: true,
        },
    );
    p.overrides.insert(
        "prominent".into(),
        ChannelOverride {
            break_fullscreen: Some(true),
            ..ChannelOverride::default()
        },
    );
    h.input(Input::Configure("test".into(), p));
    h.input(Input::Foreground(Foreground::Fullscreen));
    h.ticks(180);
    h.input(alert("suppressed", "alert"));
    h.input(alert("permitted", "prominent"));
    h.ticks(180);
    let ids: Vec<_> = h.stage.frame().blobs.iter().map(|b| b.id).collect();
    assert_eq!(
        ids,
        [BlobId::Anchor(Anchor::Dock), BlobId::Expanded(Anchor::Dock)]
    );
    let expanded = h.blob(&BlobId::Expanded(Anchor::Dock));
    near(expanded.contour.blob.width, 480.);
    near(expanded.contour.blob.height, 260.);
    assert_eq!(expanded.stroke_alpha, (0.60, 0.30));
    h.input(Input::OutsideDown);
    assert!(!h.stage.concealed());
    h.input(Input::BeginNavigation);
    h.input(Input::Key(island_core::stage::NavigationKey::Escape));
    h.ticks(180);
    assert!(h.stage.frame().blobs.is_empty());
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [
            StageEvent::AlertEnded(id("suppressed"), 0, AlertEndReason::Suppressed),
            StageEvent::AlertEnded(id("permitted"), 0, AlertEndReason::User),
        ]
    );
}

#[test]
fn on_demand_is_draggable_and_a_detached_blob_ignores_the_wheel() {
    let mut h = Host::new(true);
    let mut p = PluginPolicy::default();
    p.channels.insert(
        "manual".into(),
        ChannelPolicy::Activity {
            resident: Residency::OnDemand,
        },
    );
    h.input(Input::Configure("test".into(), p));
    let mut a = snapshot("manual", 1);
    a.channel = "manual".into();
    h.upsert(a);
    h.ticks(180);
    assert!(h.stage.arbiter().decision().dock.is_empty());
    let dock = h.center(Anchor::Dock);
    h.click(dock);
    h.ticks(180);
    assert_eq!(
        h.stage.arbiter().decision().dock.first().cloned(),
        Some(Owner::Activity(id("manual")))
    );
    let target = Point::new(dock.x, 400.);
    h.begin_drag(Anchor::Dock, target);
    h.input(Input::CancelInteraction);
    assert_eq!(h.anchor("manual"), Anchor::Dock);
    h.begin_drag(Anchor::Dock, target);
    h.ticks(180);
    h.input(Input::Up(target));
    h.ticks(180);
    let mut b = snapshot("spare", 3);
    b.channel = "manual".into();
    h.upsert(b);
    h.ticks(180);
    h.input(Input::Wheel {
        point: target,
        delta: 120,
    });
    assert!(h.stage.arbiter().decision().dock.is_empty());
    h.input(Input::Wheel {
        point: dock,
        delta: 60,
    });
    h.input(Input::Wheel {
        point: dock,
        delta: 60,
    });
    assert_eq!(
        h.stage.arbiter().decision().dock.first().cloned(),
        Some(Owner::Activity(id("spare")))
    );
}

#[test]
fn updates_while_holding_a_keyed_button_route_click_to_the_latest_view_path() {
    let mut h = Host::new(true);
    let mut a = snapshot("owner", 5);
    let button = View::button(View::symbol("Next")).key("action");
    let label = View::text("x", TextStyle::Label);
    a.views.expanded.center = Some(View::zstack(
        Align::Center,
        vec![button.clone(), label.clone()],
    ));
    h.upsert(a.clone());
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    let mut point = None;
    h.stage.draw_commands(|cmd| {
        if matches!(cmd.paint, Paint::Button(_)) {
            point = Some(cmd.rect.midpoint());
        }
    });
    let point = point.unwrap();
    h.input(left_down(point));
    a.views.expanded.center = Some(View::zstack(Align::Center, vec![label, button]));
    h.upsert(a);
    h.input(Input::Up(point));
    let events: Vec<_> = h.stage.drain_events().collect();
    assert_eq!(
        events,
        [StageEvent::Click {
            owner: Owner::Activity(id("owner")),
            toggle: None,
            node: NodeId::Stable(Identity::Key("action".into())),
            path: ViewPath {
                generation: 0,
                slot: Slot::Center,
                children: [1].into()
            },
        }]
    );
}

fn measure_frame(h: &mut Host, times: &mut Vec<Duration>, handle_input: impl FnOnce(&mut Host)) {
    let start = Instant::now();
    handle_input(h);
    if h.tick() {
        h.stage.draw_commands(|cmd| {
            std::hint::black_box(cmd);
        });
        times.push(start.elapsed());
    }
}
fn report(label: &str, times: &mut [Duration]) {
    times.sort_unstable();
    let p99 = times[(times.len() * 99).div_ceil(100) - 1];
    let over = times.iter().filter(|&&d| d > FRAME).count();
    println!(
        "{label}: {} core frames at simulated 144 Hz, p99 {:.3} ms, {over} over {:.3} ms",
        times.len(),
        p99.as_secs_f64() * 1000.,
        FRAME.as_secs_f64() * 1000.
    );
}

#[test]
fn sixteen_detached_blobs_and_fifty_open_close_cycles_return_to_zero_idle_frames() {
    let mut h = Host::new(false);
    for i in 0..16 {
        let name = format!("activity-{i}");
        let placement =
            Placement::clamped(0.125 + (i % 4) as f32 * 0.25, 0.2 + (i / 4) as f32 * 0.23);
        h.input(restore(id(&name), placement));
        h.upsert(snapshot(&name, 1));
    }
    assert_eq!(h.detached().count(), 4);
    for _ in 0..1440 {
        h.tick();
        assert!(h.detached().filter(|b| b.z.0 == 1).count() <= 4);
        for c in &h.stage.frame().clusters {
            assert!(c.blobs().len() <= 8);
        }
        if h.detached().count() == 16 && h.stage.is_settled() {
            break;
        }
    }
    assert_eq!(h.detached().count(), 16);
    let before: Vec<_> = h.detached().map(|b| (b.id, b.contour.center)).collect();
    let smaller = Viewport {
        monitor: Rect::new(-150., 10., 1520., 1000.),
        work: Rect::new(-150., 50., 1520., 940.),
    };
    let mut resize_times = Vec::new();
    measure_frame(&mut h, &mut resize_times, |h| {
        h.input(Input::Viewport(smaller))
    });
    for _ in 1..8 {
        measure_frame(&mut h, &mut resize_times, |_| {});
    }
    for (id, old) in &before {
        assert!(h.blob(id).contour.center.distance(*old) > 1.);
    }
    for _ in 0..240 {
        measure_frame(&mut h, &mut resize_times, |_| {});
    }
    report("16 moving Detached Blobs", &mut resize_times);
    let parked: Vec<_> = h.detached().map(|b| b.contour).collect();
    for (i, a) in parked.iter().enumerate() {
        for b in &parked[..i] {
            assert!(contour_gap(*a, *b) >= 16. - 0.01);
        }
    }
    let anchor = h.anchor("activity-5");
    let point = h.center(anchor);
    let mut click_times = Vec::new();
    for _ in 0..50 {
        measure_frame(&mut h, &mut click_times, |h| h.click(point));
        assert_eq!(
            h.stage.arbiter().decision().expanded,
            Some(Owner::Activity(id("activity-5")))
        );
        for _ in 1..180 {
            measure_frame(&mut h, &mut click_times, |_| {});
        }
        measure_frame(&mut h, &mut click_times, |h| h.input(Input::OutsideDown));
        assert!(h.stage.arbiter().decision().expanded.is_none());
        for _ in 1..180 {
            measure_frame(&mut h, &mut click_times, |_| {});
        }
    }
    report("50 open/close cycles", &mut click_times);
    h.input(Input::Move(Point::new(-1000., -1000.)));
    h.ticks(180);
    assert!(h.stage.is_settled());
    assert_eq!(h.stage.next_deadline(), None);
    let idle = h.ticks(144 * 600);
    assert_eq!(idle, 0);
    println!("600 simulated idle seconds: {idle} additional core frames");
}

#[test]
fn disabling_the_activity_channel_during_drag_releases_capture_and_does_not_park_it() {
    let mut h = Host::new(false);
    h.upsert(snapshot("held", 1));
    h.ticks(180);
    h.begin_drag(Anchor::Dock, Point::new(200., 500.));
    h.ticks(180);
    let mut p = PluginPolicy::default();
    p.overrides.insert(
        "default".into(),
        ChannelOverride {
            resident: Some(Residency::Off),
            ..ChannelOverride::default()
        },
    );
    h.input(Input::Configure("test".into(), p));
    assert!(!h.stage.capturing());
    h.input(Input::CaptureLost);
    h.ticks(180);
    assert!(h.stage.arbiter().decision().dock.is_empty());
    assert_eq!(h.detached().count(), 0);
    assert!(h.stage.drain_events().next().is_none());
}

#[test]
fn outside_click_resumes_the_hovered_banner_without_skipping_to_the_next() {
    let mut h = Host::new(true);
    h.upsert(snapshot("resident", 1));
    h.ticks(180);
    h.input(alert("first", "alert"));
    h.input(alert("queued", "alert"));
    h.ticks(140);
    let remaining = h.stage.arbiter().next_deadline().unwrap() - h.now;
    let inside = h.blob(&BlobId::Expanded(Anchor::Dock)).contour.center;
    h.input(Input::Move(inside));
    h.ticks(600);
    h.input(Input::OutsideDown);
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Alert(id("first")))
    );
    assert_eq!(h.stage.arbiter().next_deadline(), Some(h.now + remaining));
    assert!(h.stage.drain_events().next().is_none());
    h.now += remaining;
    h.stage.expire(h.now);
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Alert(id("queued")))
    );
    assert_eq!(
        h.stage.arbiter().next_deadline(),
        Some(h.now + Duration::from_secs(3))
    );
    h.ticks(500);
    assert!(h.stage.arbiter().decision().expanded.is_none());
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [
            StageEvent::AlertEnded(id("first"), 0, AlertEndReason::Timeout),
            StageEvent::AlertEnded(id("queued"), 0, AlertEndReason::Timeout),
        ]
    );
}

#[test]
fn an_unrelated_upsert_preserves_the_resting_positions_of_colliding_saved_placements() {
    let mut h = Host::new(false);
    let saved = Placement::clamped(0.5, 0.65);
    for name in ["z", "a", "b"] {
        h.input(restore(id(name), saved));
        h.upsert(snapshot(name, 1));
    }
    h.ticks(360);
    let before: Vec<_> = h.detached().map(|b| (b.id, b.contour.center)).collect();
    assert_eq!(before.len(), 3);
    h.upsert(snapshot("dock", 2));
    h.ticks(240);
    for (id, p) in before {
        assert_eq!(
            h.blob(&id).contour.center,
            p,
            "A parked Blob moved after an unrelated Activity arrived"
        );
    }
}

#[test]
fn updating_an_already_hidden_detached_blob_keeps_the_host_asleep_until_reveal() {
    let mut h = Host::new(false);
    h.input(restore(id("parked"), Placement::clamped(0.25, 0.7)));
    let mut parked = snapshot("parked", 4);
    h.upsert(parked.clone());
    h.ticks(240);
    h.input(Input::Hidden(true));
    h.ticks(240);
    assert!(h.stage.frame().blobs.is_empty() && h.stage.is_settled());
    parked.views.compact_leading = Some(View::text("new content", TextStyle::Label));
    h.upsert(parked);
    assert!(h.stage.is_settled());
    assert_eq!(h.stage.next_deadline(), None);
    assert_eq!(
        h.ticks(180),
        0,
        "The fully Hidden Island requested empty frames"
    );
    assert!(h.stage.next_deadline().is_none());
    h.input(Input::Hidden(false));
    h.ticks(240);
    let mut latest = false;
    h.stage.draw_commands(|cmd| {
        if let Paint::Text(run) = cmd.paint
            && run.text.content.as_ref() == "new content"
        {
            latest = true;
        }
    });
    assert!(latest);
}

#[test]
fn canvas_hover_coalesces_per_frame_normalizes_bounds_and_clears_on_occlusion_or_exit() {
    use island_core::{
        stage::{CanvasHover, NavigationKey},
        view::{Canvas, CanvasOp, CanvasScroll, Color, ViewKind},
    };

    let chart_with = |key: &str, hover: bool, marker: f32, scroll: bool, instant: bool| {
        View::new(ViewKind::Canvas(Canvas {
            width: 80.,
            height: 40.,
            ops: [CanvasOp::Rect {
                rect: Rect::new(marker * 40., 0., 4., 40.),
                corner: 0.,
                color: Color::TEXT_PRIMARY.into(),
            }]
            .into(),
            scroll: scroll.then(|| CanvasScroll {
                vertical: false,
                period_ms: 1000_u16.try_into().unwrap(),
            }),
            instant,
            hover,
            generation: 1,
        }))
        .key(key)
    };
    let build_with = |hover: bool,
                      marker: f32,
                      overlay_button: bool,
                      scroll: bool,
                      instant: bool,
                      dock_canvas: bool| {
        let mut layers = vec![
            chart_with("left", hover, marker, scroll, instant),
            View::text("72%", TextStyle::Caption),
        ];
        if overlay_button {
            layers.push(
                View::button(View::symbol("Dismiss"))
                    .key("close")
                    .frame(Some(24.), Some(24.)),
            );
        }
        let left = View::zstack(Align::Center, layers);
        let right = View::button(chart_with("right", hover, marker, false, instant)).key("select");
        let mut a = snapshot("chart", 1);
        if dock_canvas {
            a.views.compact_leading =
                Some(chart_with("dock_canvas", hover, marker, false, instant));
        }
        a.views.expanded.bottom = Some(View::hstack(12., vec![left, right]));
        a
    };
    let build = |hover: bool, marker: f32, overlay_button: bool, scroll: bool| {
        build_with(hover, marker, overlay_button, scroll, true, false)
    };

    let mut h = Host::new(false);
    h.upsert(build(true, 0., false, true));
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    let _ = h.stage.drain_events().count();

    let rect_of = |h: &Host, key: &str| {
        let mut found = None;
        h.stage.draw_commands(|c| {
            if c.node == &NodeId::Stable(Identity::Key(key.into())) {
                found = Some(c.rect);
            }
        });
        found.unwrap()
    };
    let left = rect_of(&h, "left");
    let right = rect_of(&h, "right");

    // 同一帧内连续移动只产出最后一次归一化坐标，不受循环滚动相位影响。
    h.ticks(15);
    let _ = h.stage.drain_events().count();
    for x in [0., 0.1, 0.35, 0.75] {
        h.input(Input::Move(Point::new(
            left.x + left.width * x,
            left.y + left.height * 0.25,
        )));
    }
    assert!(h.stage.has_pending_hover());
    assert!(h.stage.drain_events().next().is_none());
    h.tick();
    assert!(!h.stage.has_pending_hover());
    let events: Vec<_> = h.stage.drain_events().collect();
    let [
        StageEvent::CanvasHover(CanvasHover {
            node,
            point: Some((x, y)),
            ..
        }),
    ] = events.as_slice()
    else {
        panic!("expected one coalesced hover event, got {events:?}");
    };
    assert_eq!(node, &NodeId::Stable(Identity::Key("left".into())));
    near(*x, 0.75);
    near(*y, 0.25);

    // 插件按悬停坐标直切重绘静态画布且指针未动时，只重绘一帧，不能再次触发同坐标回调。
    h.upsert(build(true, 0.75, false, false));
    assert_eq!(h.ticks(144), 1);
    assert!(h.stage.drain_events().next().is_none());

    // 跨越两个画布在同一帧内先向旧画布发 nil，再向新画布发坐标；包在启用按钮内同时支持点击。
    h.input(Input::Move(Point::new(left.x, left.y)));
    h.input(Input::Move(Point::new(right.right(), right.bottom())));
    assert!(h.stage.has_pending_hover());
    h.tick();
    let events: Vec<_> = h.stage.drain_events().collect();
    assert!(matches!(
        events.as_slice(),
        [
            StageEvent::CanvasHover(CanvasHover { node: first, point: None, .. }),
            StageEvent::CanvasHover(CanvasHover { node: second, point: Some((rx, ry)), .. }),
        ] if first == &NodeId::Stable(Identity::Key("left".into()))
            && second == &NodeId::Stable(Identity::Key("right".into()))
            && (*rx - 1.).abs() < 0.001
            && (*ry - 1.).abs() < 0.001
    ));
    // 等按钮悬停微动效落稳后，静态画布上指针静止零帧零事件；外层按钮边缘按压缩放不挤出静止指针，也不抖动坐标。
    let right_edge = Point::new(right.x + right.width * 0.98, right.midpoint().y);
    h.input(Input::Move(right_edge));
    h.ticks(120);
    assert_eq!(h.ticks(60), 0);
    let _ = h.stage.drain_events().count();
    h.input(left_down(right_edge));
    h.ticks(4);
    h.input(Input::Up(right_edge));
    h.ticks(120);
    let events: Vec<_> = h.stage.drain_events().collect();
    assert!(
        matches!(events.as_slice(), [StageEvent::Click { .. }]),
        "stationary button-canvas press must not drift or drop hover: {events:?}"
    );

    let origin = Point::new(left.x, left.y);
    h.input(Input::Move(origin));
    h.tick();
    let events: Vec<_> = h.stage.drain_events().collect();
    assert!(matches!(
        events.as_slice(),
        [
            StageEvent::CanvasHover(CanvasHover { point: None, .. }),
            StageEvent::CanvasHover(CanvasHover { point: Some((zx, zy)), .. }),
        ] if zx.to_bits() == 0.0_f32.to_bits() && zy.to_bits() == 0.0_f32.to_bits()
    ));
    h.ticks(120);
    let left_edge = Point::new(left.x + left.width * 0.96, left.y + left.height * 0.5);
    h.input(Input::Move(left_edge));
    assert!(!h.tick());
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(CanvasHover { point: Some((x, y)), .. })]
            if (*x - 0.96).abs() < 0.001 && (*y - 0.5).abs() < 0.001
    ));

    // 未声明 transition = "none" 的画布原地淡换期间，静止指针不闪断 nil、不漂移坐标，落稳后停帧。
    h.upsert(build_with(true, 0.25, false, false, false, false));
    assert!(h.ticks(180) > 1);
    assert_eq!(h.ticks(60), 0);
    assert!(
        h.stage.drain_events().next().is_none(),
        "non-instant canvas crossfade must not drop hover under stationary pointer"
    );

    // 上层叠放交互按钮会遮挡底层画布并触发移出 nil；仅移除回调不产生多余绘制帧。
    h.upsert(build(false, 0.25, false, false));
    assert_eq!(h.ticks(12), 0);
    let _ = h.stage.drain_events().count();
    h.upsert(build(true, 0.25, true, false));
    h.ticks(180);
    h.input(Input::Move(Point::new(left.x + 2., left.y + 2.)));
    h.tick();
    assert!(matches!(
        h.stage.drain_events().next(),
        Some(StageEvent::CanvasHover(CanvasHover { point: Some(_), .. }))
    ));
    let close = rect_of(&h, "close").midpoint();
    h.input(Input::Move(close));
    h.tick();
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(CanvasHover { point: None, .. })]
    ));

    // 展开收起（如键盘 Esc）自动向仍悬停的画布发送 nil。
    h.input(Input::Move(Point::new(left.x + 2., left.y + 2.)));
    h.tick();
    assert!(matches!(
        h.stage.drain_events().next(),
        Some(StageEvent::CanvasHover(CanvasHover { point: Some(_), .. }))
    ));
    h.input(Input::BeginNavigation);
    h.input(Input::Key(NavigationKey::Escape));
    h.tick();
    assert!(
        h.stage
            .drain_events()
            .any(|e| matches!(e, StageEvent::CanvasHover(CanvasHover { point: None, .. })))
    );

    // 多单元胶囊中悬停只命中指针所在单元的画布，跨单元移出立即发送 nil。
    h.upsert(build_with(true, 0.25, false, false, true, true));
    h.upsert(snapshot("neighbor", 0));
    h.ticks(180);
    let _ = h.stage.drain_events().count();
    let dock_canvas = rect_of(&h, "dock_canvas").midpoint();
    h.input(Input::Move(dock_canvas));
    h.tick();
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(CanvasHover {
            node,
            point: Some(_),
            ..
        })] if node == &NodeId::Stable(Identity::Key("dock_canvas".into()))
    ));
    h.input(Input::Move(h.segment_center("neighbor")));
    h.tick();
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(CanvasHover {
            node,
            point: None,
            ..
        })] if node == &NodeId::Stable(Identity::Key("dock_canvas".into()))
    ));
}
