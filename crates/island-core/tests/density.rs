use island_core::{
    MinimalThreshold, Stage,
    activity::{
        ActivityId, ActivitySnapshot, ActivityViews, ChannelPolicy, DetachedGroup, ExpandedViews,
        HostCommand, Placement, Presentation, Residency,
    },
    arbiter::{Owner, PluginPolicy},
    geometry::{Point, Viewport},
    layout::{Monospace, Paint, Slot},
    scene::{Anchor, BlobId, Segment, SegmentKind},
    stage::{Gesture, Input},
    view::{CanvasOp, Color, Rect, TextStyle, View, Width},
};
use std::time::Duration;

const DOCK: BlobId = BlobId::Anchor(Anchor::Dock);

fn viewport(width: f32) -> Viewport {
    Viewport {
        monitor: Rect::new(0., 0., 1920., 1080.),
        work: Rect::new(0., 0., width, 1040.),
    }
}

fn id(rank: u8) -> ActivityId {
    ActivityId::new(&format!("subscriber-{rank}"), "active")
}

fn close(a: f32, b: f32) {
    assert!((a - b).abs() < 0.002, "{a} differs from {b}");
}

fn swatch(width: f32) -> View {
    View::canvas(
        width,
        16.,
        vec![CanvasOp::Rect {
            rect: Rect::new(0., 0., width, 16.),
            corner: 0.,
            color: Color::TEXT_PRIMARY.into(),
        }],
    )
}

// Two Slots exercise the full Compact width range while staying below each Slot's 132 DIP cap.
fn full_width(width: f32) -> ActivityViews {
    let half = (width - 8. * 2. - 6.) / 2.;
    ActivityViews {
        compact_leading: Some(swatch(half).key("leading")),
        compact_trailing: Some(swatch(half).key("trailing")),
        minimal: Some(View::ring(0.5, None)),
        ..Default::default()
    }
}

struct Host {
    stage: Stage<Monospace>,
    now: Duration,
}

impl Host {
    fn new(width: f32) -> Self {
        Self {
            stage: Stage::new(viewport(width), false, Monospace),
            now: Duration::ZERO,
        }
    }
    fn input(&mut self, input: Input) {
        self.stage.handle(input, self.now);
    }
    fn tick(&mut self, ms: u64) {
        let dt = Duration::from_millis(ms);
        self.now += dt;
        self.stage.advance(dt.as_secs_f32(), self.now);
    }
    fn settle(&mut self) {
        for _ in 0..160 {
            self.tick(10);
        }
        assert!(self.stage.is_settled());
    }
    fn publish(&mut self, rank: u8, width: f32) {
        self.publish_views(
            rank,
            ActivityViews {
                compact_leading: Some(View::canvas(width, 16., vec![])),
                minimal: Some(View::ring(0.5, None)),
                ..Default::default()
            },
        );
    }
    fn publish_views(&mut self, rank: u8, views: ActivityViews) {
        self.input(Input::Command(HostCommand::Upsert(Box::new(
            ActivitySnapshot {
                id: id(rank),
                channel: "default".into(),
                priority: rank,
                active: false,
                accent: None,
                views,
            },
        ))));
    }
    fn wheel(&mut self, point: Point, delta: i32) {
        self.input(Input::Wheel { point, delta });
    }
    fn summon_only(&mut self, rank: u8) {
        let mut policy = PluginPolicy::default();
        policy.channels.insert(
            "default".into(),
            ChannelPolicy::Activity {
                resident: Residency::OnDemand,
            },
        );
        self.input(Input::Configure(id(rank).plugin, policy));
    }
    fn dock(&self) -> Rect {
        self.stage
            .frame()
            .blobs
            .iter()
            .find(|b| b.id == DOCK)
            .unwrap()
            .contour
            .rect()
    }
    fn member(&self, rank: u8) -> Segment<'_> {
        self.stage
            .segments(&DOCK)
            .find(|s| *s.owner == Owner::Activity(id(rank)))
            .unwrap()
    }
    fn kinds(&self) -> Vec<SegmentKind> {
        self.stage.segments(&DOCK).map(|s| s.kind).collect()
    }
    fn hover_surface(&self) -> (Rect, f32) {
        let mut surface = None;
        self.stage.segment_surfaces(&DOCK, |rect, alpha| {
            assert!(surface.replace((rect, alpha)).is_none());
        });
        surface.expect("the pointed Dock has one hover surface")
    }
}

#[test]
fn budgets_use_work_area_and_switch_to_density_only_when_full_width_exceeds_the_limit() {
    for (work, dock, detached) in [
        (1920., 1632., 1824.),
        (608., 320., 512.),
        (400., 320., 304.),
        (300., 236., 240.),
        (200., 168., 184.),
        (160., 168., 168.),
    ] {
        let v = viewport(work);
        assert_eq!((v.dock_limit(), v.detached_limit()), (dock, detached));
    }
    let mut h = Host::new(652.);
    for rank in 1..=3 {
        h.publish(rank, 100.);
    }
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact; 3]);
    assert_eq!(h.dock().width, 364.);
    h.input(Input::Viewport(viewport(651.)));
    h.settle();
    assert_eq!(
        h.kinds(),
        [
            SegmentKind::Compact,
            SegmentKind::Compact,
            SegmentKind::Minimal
        ]
    );
    assert_eq!(h.member(1).kind, SegmentKind::Minimal);
    assert_eq!(h.dock().width, 274.);
    // Effective plugin Priority also controls density when the membership stays constant.
    h.input(Input::Configure(
        id(1).plugin,
        PluginPolicy {
            priority: Some(100),
            ..Default::default()
        },
    ));
    h.settle();
    assert_eq!(h.member(2).kind, SegmentKind::Minimal);
    assert_eq!(h.member(1).kind, SegmentKind::Compact);
}

#[test]
fn custom_threshold_shrinks_only_as_many_low_priority_segments_as_needed() {
    use SegmentKind::{Compact, Minimal};
    let mut h = Host::new(1210.);
    h.input(Input::MinimalThreshold(
        MinimalThreshold::fixed(40).unwrap(),
    ));
    for rank in 1..=4 {
        h.publish(rank, 100.);
    }
    h.settle();
    // 4 × (116 + 4) + 4 刚好占工作区的 40%，没有越过阈值。
    assert_eq!(h.dock().width, 484.);
    assert_eq!(h.kinds(), [Compact; 4]);
    h.input(Input::Viewport(viewport(1209.)));
    h.settle();
    assert_eq!(h.kinds(), [Compact, Compact, Compact, Minimal]);
    assert_eq!(h.member(1).kind, Minimal);
    h.publish(5, 100.);
    h.settle();
    assert_eq!(h.kinds(), [Compact, Compact, Compact, Minimal, Minimal]);
    assert_eq!(h.dock().width, 424.);
    h.input(Input::Move(h.member(1).rect.midpoint()));
    h.settle();
    assert_eq!(h.member(1).kind, Compact);
    assert_eq!(h.member(3).kind, Minimal);
    h.input(Input::Leave);
    h.input(Input::MinimalThreshold(MinimalThreshold::fixed(5).unwrap()));
    h.settle();
    // 选定比例连焦点都放不下时，保留全部单元，不提前折叠或截断焦点。
    assert_eq!(h.kinds(), [Compact, Minimal, Minimal, Minimal, Minimal]);
    assert_eq!(h.member(5).rect.width, 116.);
    h.input(Input::MinimalThreshold(MinimalThreshold::default()));
    h.settle();
    assert_eq!(h.kinds(), [Compact; 5]);
}

#[test]
fn detached_threshold_uses_local_work_area_and_skips_missing_minimal() {
    use SegmentKind::{Compact, Minimal};
    let mut h = Host::new(1920.);
    let mut other = viewport(1060.);
    other.work.x = 1920.;
    other.monitor = other.work;
    h.stage
        .set_desktop(viewport(1920.), [(1, viewport(1920.)), (2, other)], h.now);
    h.input(Input::MinimalThreshold(
        MinimalThreshold::fixed(30).unwrap(),
    ));
    h.input(Input::Restore(DetachedGroup {
        members: vec![id(1), id(3), id(2)],
        placement: Placement {
            monitor: Some(2),
            ..Placement::clamped(0.5, 0.5)
        },
    }));
    let mut no_minimal = full_width(116.);
    no_minimal.minimal = None;
    h.publish_views(1, no_minimal);
    for rank in 2..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    assert_eq!(h.kinds(), [Compact; 3]);
    let blob = BlobId::Anchor(h.stage.anchor_for(&id(1)).unwrap());
    assert_eq!(
        h.stage.segments(&blob).map(|s| s.kind).collect::<Vec<_>>(),
        [Compact, Compact, Minimal]
    );
}

#[test]
fn an_empty_canvas_cannot_replace_compact_but_can_still_fold_at_the_hard_limit() {
    let mut h = Host::new(1920.);
    h.input(Input::MinimalThreshold(MinimalThreshold::fixed(5).unwrap()));
    let mut empty = full_width(116.);
    empty.minimal = Some(View::canvas(22., 22., []));
    h.publish_views(1, empty);
    h.publish(2, 100.);
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact; 2]);
    h.input(Input::Viewport(viewport(232.)));
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact, SegmentKind::Overflow(1)]);
    assert_eq!(h.member(2).kind, SegmentKind::Compact);
}

#[test]
fn fit_single_slots_keep_their_measured_contours_and_hits_when_grouped_and_detached() {
    let mut h = Host::new(232.);
    let fitted = |mut root: View| {
        root.common.frame.width = Width::Fit;
        ActivityViews {
            compact_leading: Some(root),
            ..Default::default()
        }
    };
    let rings = View::hstack(6., vec![View::ring(0.5, None), View::ring(0.8, None)]);
    h.publish_views(1, fitted(rings));
    h.settle();
    let dock = h.dock();
    assert_eq!(dock.width, 62.);
    assert_eq!(h.member(1).rect, dock);
    let outside = Point::new(dock.x - 1., dock.midpoint().y);
    assert!(h.stage.hit_test(outside).is_none());

    // 等宽测量下每行 5 × 13 DIP，弹性子项不能把单元撑到 Slot 上限。
    let row = |s| View::hstack(0., vec![View::text(s, TextStyle::Metric), View::spacer(0.)]);
    let rates = View::vstack(0., vec![row("12K/s"), row("34K/s")]);
    h.publish_views(2, fitted(rates));
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact; 2]);
    assert_eq!(h.dock().width, 153.);
    let hit = |h: &Host, r: Rect| h.stage.hit_test(r.midpoint()).unwrap().owner;
    for (rank, width) in [(1, 60.), (2, 81.)] {
        let rect = h.member(rank).rect;
        assert_eq!(rect.width, width);
        assert_eq!(hit(&h, rect), Some(Owner::Activity(id(rank))));
    }

    h.input(Input::Restore(DetachedGroup {
        members: vec![id(1)],
        placement: Placement::clamped(0.5, 0.6),
    }));
    h.settle();
    assert_eq!(h.dock().width, 89.);
    let blobs = &h.stage.frame().blobs;
    let rect = blobs.iter().find(|b| b.id != DOCK).unwrap().contour.rect();
    assert_eq!(rect.width, 62.);
    assert_eq!(hit(&h, rect), Some(Owner::Activity(id(1))));
}

#[test]
fn twelve_full_segments_share_one_sdf_with_concentric_frames_and_twenty_dip_black_gaps() {
    let mut h = Host::new(1920.);
    for rank in 1..=12 {
        h.publish(rank, 100.);
    }
    h.settle();
    let frame = h.stage.frame();
    assert_eq!((frame.clusters.len(), frame.blobs.len()), (1, 1));
    let capsule = frame.blobs[0].contour;
    assert_eq!(
        (
            capsule.blob.height,
            capsule.blob.radius,
            capsule.blob.exponent
        ),
        (34., 17., 2.)
    );
    let slots: Vec<_> = h.stage.segments(&DOCK).collect();
    assert_eq!(slots.len(), 12);
    assert!(slots.iter().all(|s| s.kind == SegmentKind::Compact
        && s.surface_alpha == 0.
        && s.rect.height == 26.
        && s.rect.y == capsule.rect().y + 4.));
    assert_eq!(slots[0].rect.x - capsule.rect().x, 4.);
    assert_eq!(
        capsule.rect().right() - slots.last().unwrap().rect.right(),
        4.
    );
    assert!(
        slots
            .windows(2)
            .all(|pair| pair[1].rect.x - pair[0].rect.right() == 4.)
    );
    let mut ink = Vec::new();
    h.stage.draw_commands(|cmd| {
        if matches!(cmd.paint, Paint::Canvas(_)) {
            ink.push(cmd.rect)
        }
    });
    ink.sort_by(|a, b| a.x.total_cmp(&b.x));
    assert_eq!(ink.len(), 12);
    assert!(
        ink.windows(2)
            .all(|pair| pair[1].x - pair[0].right() == 20.)
    );
}

#[test]
fn detached_group_uses_its_own_budget_with_the_same_priority_rule_and_concentric_frames() {
    let mut h = Host::new(386.);
    let members: Vec<_> = (1..=3).map(id).collect();
    h.input(Input::Restore(DetachedGroup {
        members: members.clone(),
        placement: Placement::clamped(0.5, 0.6),
    }));
    for rank in 1..=3 {
        h.publish(rank, 84.);
    }
    h.settle();
    assert_eq!(h.dock().width, 96.);
    let anchor = h.stage.anchor_for(&members[0]).unwrap();
    assert!(matches!(anchor, Anchor::Detached(_)));
    let b = BlobId::Anchor(anchor);
    let slots: Vec<_> = h.stage.segments(&b).collect();
    assert_eq!(
        slots.iter().map(|s| s.owner.clone()).collect::<Vec<_>>(),
        members.into_iter().map(Owner::Activity).collect::<Vec<_>>()
    );
    assert_eq!(
        slots.iter().map(|s| s.kind).collect::<Vec<_>>(),
        [
            SegmentKind::Minimal,
            SegmentKind::Compact,
            SegmentKind::Compact
        ]
    );
    assert_eq!(slots[0].rect.width, 26.);
    assert_eq!(slots[0].rect.height, 26.);
    assert_eq!(h.stage.frame().blobs.len(), 2);
}

#[test]
fn hover_debounces_once_then_redirects_and_opens_a_minimal_segment_without_scaling_the_capsule() {
    let mut h = Host::new(400.);
    for rank in 1..=3 {
        h.publish(rank, 100.);
    }
    h.settle();
    let resting = h.dock();
    let first = h.member(3).rect.midpoint();
    h.input(Input::Move(first));
    h.tick(79);
    assert_eq!(h.member(3).surface_alpha, 0.);
    h.tick(1);
    h.settle();
    assert!((h.member(3).surface_alpha - 41. / 255.).abs() < 0.0001);
    assert_eq!(h.dock(), resting);
    let small = h.member(1).rect;
    assert_eq!(small.width, 26.);
    h.input(Input::Move(small.midpoint()));
    h.tick(5);
    assert!(h.member(1).surface_alpha > 0.);
    assert!(h.member(3).surface_alpha < 41. / 255.);
    h.tick(294);
    assert_eq!(h.member(1).rect, small);
    h.tick(5);
    assert!(h.member(1).rect.width > 26. && h.member(1).rect.width < 116.);
    h.settle();
    assert_eq!(h.member(1).kind, SegmentKind::Compact);
    assert_eq!(h.member(1).rect.width, 116.);
    assert_eq!(h.member(2).kind, SegmentKind::Minimal);
    assert_eq!(h.dock(), resting);
    let p = h.member(1).rect.midpoint();
    h.input(Input::Down(p, Gesture::Left));
    h.settle();
    assert!((h.member(1).scale - 0.96).abs() < 0.0001);
    assert!((h.member(1).surface_alpha - 56. / 255.).abs() < 0.0001);
    assert_eq!(h.member(2).scale, 1.);
    assert_eq!(h.dock(), resting);
}

#[test]
fn overflow_uses_three_dots_and_wheel_cycles_the_only_full_seat_through_all_members() {
    let mut h = Host::new(232.);
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let mut presented = std::collections::BTreeSet::new();
    for _ in 0..6 {
        let segments: Vec<_> = h.stage.segments(&DOCK).collect();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].kind, SegmentKind::Compact);
        let Owner::Activity(id) = segments[0].owner else {
            panic!("full seat belongs to an Activity")
        };
        presented.insert(id.clone());
        assert_eq!(segments[1].kind, SegmentKind::Overflow(5));
        let wheel = segments[1].rect.midpoint();
        let mut dots = false;
        h.stage.draw_commands(|c| {
            if c.path.slot == Slot::Overflow {
                assert!(matches!(c.paint, Paint::Canvas(canvas) if canvas.ops.len() == 3));
                dots = true;
            }
        });
        assert!(dots);
        assert!(h.dock().width <= 168.);
        h.input(Input::Wheel {
            point: wheel,
            delta: 120,
        });
        h.settle();
    }
    assert_eq!(presented.len(), 6);
}

#[test]
fn restoring_a_wider_work_area_preserves_the_detached_groups_saved_member_order_after_overflow() {
    let mut h = Host::new(200.);
    let members: Vec<_> = (1..=6).map(id).collect();
    h.input(Input::Restore(DetachedGroup {
        members: members.clone(),
        placement: Placement::clamped(0.5, 0.6),
    }));
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let blob = BlobId::Anchor(h.stage.anchor_for(&members[0]).unwrap());
    let overflow = h
        .stage
        .segments(&blob)
        .find(|s| matches!(s.kind, SegmentKind::Overflow(_)))
        .unwrap()
        .rect
        .midpoint();
    h.input(Input::Wheel {
        point: overflow,
        delta: 120,
    });
    h.settle();
    h.input(Input::Viewport(viewport(1920.)));
    h.settle();
    let visible: Vec<_> = h
        .stage
        .segments(&blob)
        .map(|s| {
            assert_eq!(s.kind, SegmentKind::Compact);
            s.owner.clone()
        })
        .collect();
    assert_eq!(
        visible,
        members.into_iter().map(Owner::Activity).collect::<Vec<_>>()
    );
}

#[test]
fn a_circle_next_to_the_overflow_dots_keeps_the_interior_padding() {
    let mut h = Host::new(200.);
    let members: Vec<_> = (1..=6).map(id).collect();
    h.input(Input::Restore(DetachedGroup {
        members: members.clone(),
        placement: Placement::clamped(0.5, 0.6),
    }));
    for rank in 1..=6 {
        h.publish_views(
            rank,
            ActivityViews {
                compact_leading: Some(View::canvas(84., 16., vec![])),
                compact_trailing: Some(View::ring(0.75, None)),
                minimal: Some(View::symbol("Clock")),
                ..Default::default()
            },
        );
    }
    h.settle();
    let blob = BlobId::Anchor(h.stage.anchor_for(&members[0]).unwrap());
    let slots: Vec<_> = h.stage.segments(&blob).collect();
    assert_eq!(slots.len(), 2);
    assert_eq!(*slots[0].owner, Owner::Activity(id(6)));
    assert_eq!(slots[1].kind, SegmentKind::Overflow(5));
    let mut ring = None;
    h.stage.draw_commands(|c| {
        if c.blob == &blob && matches!(c.paint, Paint::Ring(_)) {
            ring = Some(c.rect)
        }
    });
    assert_eq!(slots[0].rect.right() - ring.unwrap().right(), 8.);
}

#[test]
fn an_on_demand_activity_summoned_into_an_overflowing_dock_gets_a_visible_seat() {
    let mut h = Host::new(232.);
    h.summon_only(1);
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let temporary = Owner::Activity(id(1));
    assert!(!h.stage.arbiter().decision().dock.contains(&temporary));
    for _ in 0..6 {
        let wheel = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
        h.wheel(wheel, 120);
        h.settle();
        if h.stage.arbiter().decision().dock.contains(&temporary) {
            break;
        }
    }
    assert!(h.stage.arbiter().decision().dock.contains(&temporary));
    assert!(
        h.stage
            .segments(&DOCK)
            .any(|s| *s.owner == temporary && !matches!(s.kind, SegmentKind::Overflow(_)))
    );
}

#[test]
fn clicking_minimal_before_hover_migrates_its_visible_view_and_preserves_its_neighbors() {
    let mut h = Host::new(651.);
    for rank in 1..=3 {
        let metric = View::ring(0.5, None).key("meter");
        h.publish_views(
            rank,
            ActivityViews {
                compact_leading: Some(View::canvas(100., 16., vec![])),
                minimal: Some(metric.clone()),
                expanded: island_core::activity::ExpandedViews {
                    center: Some(metric),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    h.settle();
    let before = h.kinds();
    assert_eq!(h.member(1).kind, SegmentKind::Minimal);
    let at = h.member(1).rect.midpoint();
    h.input(Input::Down(at, Gesture::Left));
    h.input(Input::Up(at));
    h.settle();
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Activity(id(1)))
    );
    assert_eq!(h.kinds(), before);
    assert_eq!(h.member(1).rect.width, 0.);
    let mut rings = Vec::new();
    h.stage.draw_commands(|c| {
        if *c.owner == Owner::Activity(id(1)) && matches!(c.paint, Paint::Ring(_)) {
            rings.push(*c.blob);
        }
    });
    assert_eq!(rings, [BlobId::Expanded(Anchor::Dock)]);
}

fn asymmetric_dock() -> Host {
    let mut h = Host::new(400.);
    for (rank, width) in [(30, 250.), (20, 40.), (10, 120.)] {
        h.publish_views(rank, full_width(width));
    }
    h.settle();
    assert_eq!(h.dock().width, 318.);
    assert_eq!(
        h.kinds(),
        [
            SegmentKind::Compact,
            SegmentKind::Minimal,
            SegmentKind::Minimal
        ]
    );
    h
}

#[test]
fn asymmetric_minimal_opens_under_the_pointer_with_only_its_natural_hit_frame() {
    let mut h = asymmetric_dock();
    let old = h.member(20).rect;
    let at = old.midpoint();
    h.input(Input::Move(at));
    h.tick(299);
    assert_eq!(h.member(20).rect, old);
    h.tick(1);
    for _ in 0..160 {
        h.tick(10);
        assert_eq!(
            h.stage.hit_test(at).and_then(|hit| hit.owner),
            Some(Owner::Activity(id(20)))
        );
    }
    for dx in [0., -1., 1.] {
        let at = Point::new(at.x + dx, at.y);
        h.input(Input::Move(at));
        h.settle();
        let focus = h.member(20);
        assert_eq!(focus.kind, SegmentKind::Compact);
        close(focus.rect.width, 40.);
        assert!(
            focus.rect.x <= old.x + 0.002 && focus.rect.right() >= old.right() - 0.002,
            "Compact {:?} lost the original Minimal interval {old:?}",
            focus.rect
        );
        assert!(focus.rect.contains(at.x, at.y));
        close(focus.surface_alpha, 41. / 255.);
        let (surface, alpha) = h.hover_surface();
        close(surface.x, focus.rect.x);
        close(surface.width, 40.);
        close(surface.height, 26.);
        close(alpha, 41. / 255.);
        let slots: Vec<_> = h.stage.segments(&DOCK).collect();
        close(slots[0].rect.x - h.dock().x, 4.);
        close(h.dock().right() - slots.last().unwrap().rect.right(), 4.);
        assert!(
            slots
                .windows(2)
                .all(|p| p[1].rect.x - p[0].rect.right() >= 4. - 0.002)
        );
        assert!(h.dock().width <= 320.);
        let mut ink = Vec::new();
        h.stage.draw_commands(|c| {
            if c.owner == focus.owner && matches!(c.paint, Paint::Canvas(_)) {
                ink.push(c.rect);
            }
        });
        ink.sort_by(|a, b| a.x.total_cmp(&b.x));
        assert_eq!(ink.len(), 2);
        close(ink[0].x - focus.rect.x, 8.);
        close(ink[1].x - ink[0].right(), 6.);
        close(focus.rect.right() - ink[1].right(), 8.);
    }
}

#[test]
fn overflow_keeps_its_right_hand_dots_without_a_surface_during_every_wheel_frame() {
    let mut h = Host::new(232.);
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let dots = h.stage.segments(&DOCK).last().unwrap().rect;
    let wheel = dots.midpoint();
    h.input(Input::Move(wheel));
    h.settle();
    let start = h.dock();
    h.wheel(wheel, 120);
    for _ in 0..120 {
        let s = h.stage.segments(&DOCK).last().unwrap();
        let dock = h.dock();
        assert_eq!(s.kind, SegmentKind::Overflow(5));
        assert_eq!(s.owner, &Owner::Overflow(Anchor::Dock));
        close(s.rect.right() - dock.right(), dots.right() - start.right());
        close(s.rect.width, dots.width);
        close(s.surface_alpha, 0.);
        h.stage
            .segment_surfaces(&DOCK, |_, _| panic!("三点没有按钮底"));
        let mut visible = 0;
        h.stage.draw_commands(|c| {
            if c.path.slot == Slot::Overflow && c.opacity > 0. {
                assert_eq!(c.owner, s.owner);
                assert!(matches!(c.paint, Paint::Canvas(canvas) if canvas.ops.len() == 3));
                close(c.button_feedback, 1.);
                visible += 1;
                close(c.opacity, 1.);
                close(c.blur, 0.);
                close(c.rect.midpoint().x, s.rect.midpoint().x);
                close(c.rect.midpoint().y, s.rect.midpoint().y);
            }
        });
        assert_eq!(visible, 1);
        h.tick(8);
    }
}

#[test]
fn a_single_wheel_ring_visits_each_folded_resident_and_temporary_member_once_in_both_directions() {
    let mut h = Host::new(232.);
    for rank in [2, 5] {
        h.summon_only(rank);
    }
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let focus = |h: &Host| {
        let mut seats = h
            .stage
            .segments(&DOCK)
            .filter(|s| s.kind == SegmentKind::Compact);
        let owner = seats.next().unwrap().owner.clone();
        assert!(seats.next().is_none());
        owner
    };
    // Residents retain their Dock order. The two on-demand members follow in effective Priority order.
    assert_eq!(focus(&h), Owner::Activity(id(6)));
    for (delta, expected) in [(120, [4, 3, 1, 5, 2, 6]), (-120, [2, 5, 1, 3, 4, 6])] {
        for rank in expected {
            let wheel = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
            h.wheel(wheel, delta);
            h.settle();
            assert_eq!(focus(&h), Owner::Activity(id(rank)));
            for temporary in [2, 5] {
                assert_eq!(
                    h.stage
                        .arbiter()
                        .decision()
                        .dock
                        .contains(&Owner::Activity(id(temporary))),
                    temporary == rank
                );
            }
        }
    }
}

#[test]
fn dock_selector_combines_only_folded_and_on_demand_members_and_wheel_continues_from_the_pick() {
    let mut h = Host::new(232.);
    for rank in [2, 5] {
        h.summon_only(rank);
    }
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    let click = |h: &mut Host, point| {
        h.input(Input::Down(point, Gesture::Left));
        h.input(Input::Up(point));
    };
    let open = |h: &mut Host, folded| {
        h.settle();
        assert_eq!(
            h.kinds(),
            [SegmentKind::Compact, SegmentKind::Overflow(folded)]
        );
        let entry = h.stage.segments(&DOCK).last().unwrap().rect;
        click(h, entry.midpoint());
        h.settle();
        assert!(h.stage.more_open() && !h.stage.menu_open());
        let rows: Vec<_> = h
            .stage
            .frame()
            .blobs
            .iter()
            .filter_map(|b| {
                if !matches!(b.id, BlobId::Anchor(Anchor::More(_))) {
                    return None;
                }
                let bounds = b.contour.rect();
                assert!(bounds.x >= 8. && bounds.right() <= 224.);
                Some((b.owner.clone().unwrap(), bounds.midpoint()))
            })
            .collect();
        rows
    };
    let rows = open(&mut h, 3);
    assert_eq!(
        rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>(),
        [4, 3, 1, 5, 2].map(|i| Owner::Activity(id(i)))
    );
    click(&mut h, rows[1].1);
    assert_eq!(h.stage.presentation(&id(3)), Some(Presentation::Expanded));
    h.input(Input::OutsideDown);
    h.settle();
    h.wheel(h.member(3).rect.midpoint(), 120);
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    let rows = open(&mut h, 3);
    click(&mut h, rows[3].1);
    assert_eq!(h.stage.presentation(&id(5)), Some(Presentation::Expanded));
    h.input(Input::OutsideDown);
    let rows = open(&mut h, 4);
    assert_eq!(rows.len(), 5);
    let entry = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
    click(&mut h, entry);
    assert!(!h.stage.more_open());
    h.wheel(entry, 120);
    assert_eq!(h.stage.presentation(&id(2)), Some(Presentation::Compact));
    assert!(h.stage.drain_events().next().is_none());
}

#[test]
fn selector_deduplicates_redocked_on_demand_members_and_ignores_detached_dots() {
    let mut h = Host::new(232.);
    for rank in 1..=6 {
        h.summon_only(rank);
    }
    let members: Vec<_> = (1..=6).map(id).collect();
    h.input(Input::Restore(DetachedGroup {
        members: members.clone(),
        placement: Placement::clamped(0.5, 0.5),
    }));
    for rank in 1..=6 {
        h.publish(rank, 100.);
    }
    h.settle();
    let detached = BlobId::Anchor(h.stage.anchor_for(&id(1)).unwrap());
    let click = |h: &mut Host, blob| {
        let point = h
            .stage
            .segments(&blob)
            .find(|s| matches!(s.kind, SegmentKind::Overflow(_)))
            .unwrap()
            .rect
            .midpoint();
        h.input(Input::Down(point, Gesture::Left));
        h.input(Input::Up(point));
    };
    click(&mut h, detached);
    assert!(!h.stage.more_open());
    h.input(Input::ReturnMembers(members));
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact, SegmentKind::Overflow(5)]);
    click(&mut h, DOCK);
    h.settle();
    let mut seen = std::collections::HashSet::new();
    for b in &h.stage.frame().blobs {
        assert!(seen.insert(b.owner.clone().unwrap()));
    }
    assert_eq!(seen, (1..=6).map(|i| Owner::Activity(id(i))).collect());
}

#[test]
fn selector_reserves_three_dots_and_a_clickable_body_in_the_minimum_dock() {
    let mut h = Host::new(232.);
    for rank in 1..=20 {
        h.summon_only(rank);
        h.publish_views(rank, full_width(280.));
    }
    h.settle();
    h.wheel(h.dock().midpoint(), -120);
    h.settle();
    assert_eq!(h.kinds(), [SegmentKind::Compact, SegmentKind::Selector]);
    let body = h.member(1).rect;
    let dots = h.stage.segments(&DOCK).last().unwrap().rect;
    close(h.dock().width, 168.);
    close(dots.width, 26.);
    close(body.right() + 4., dots.x);
    assert!(body.width >= 26.);
    for (rect, owner) in [
        (dots, Owner::Overflow(Anchor::Dock)),
        (body, Owner::Activity(id(1))),
    ] {
        assert_eq!(
            h.stage.hit_test(rect.midpoint()).unwrap().owner,
            Some(owner)
        );
    }
}

#[test]
fn hovering_a_wide_neighbor_keeps_the_temporary_hit_and_one_shared_entry() {
    let mut h = Host::new(300.);
    for rank in [1, 2] {
        h.summon_only(rank);
    }
    for rank in 1..=12 {
        if rank == 12 {
            h.publish_views(rank, full_width(280.));
        } else {
            h.publish(rank, 100.);
        }
    }
    h.settle();
    h.wheel(h.dock().midpoint(), -120);
    h.settle();
    assert_eq!(h.member(12).kind, SegmentKind::Minimal);
    h.input(Input::Move(h.member(12).rect.midpoint()));
    h.settle();
    let temp = h.member(1);
    assert!(temp.rect.width >= 26.);
    assert_eq!(
        h.stage
            .hit_test(temp.rect.midpoint())
            .unwrap()
            .owner
            .as_ref(),
        Some(temp.owner)
    );
    let dots = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
    h.input(Input::Move(dots));
    h.settle();
    let dots = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
    h.input(Input::Down(dots, Gesture::Left));
    h.input(Input::Up(dots));
    assert!(h.stage.more_open());
    assert_eq!(
        h.stage
            .segments(&DOCK)
            .filter(|s| matches!(s.owner, Owner::Overflow(_)))
            .count(),
        1
    );
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
}

#[test]
fn on_demand_wheel_over_a_resident_survives_hover_debounce_and_same_pixel_moves() {
    let mut h = Host::new(300.);
    for rank in [1, 2] {
        h.summon_only(rank);
    }
    for rank in 1..=8 {
        h.publish(rank, 100.);
    }
    h.settle();
    let first = h.member(8).rect;
    let at = Point::new(first.x + 13., first.midpoint().y);
    h.wheel(at, -120);
    let selected = Owner::Activity(id(1));
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    h.settle();
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    h.input(Input::Move(at));
    h.settle();
    assert!(h.stage.arbiter().decision().dock.contains(&selected));
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    let point = h.member(1).rect.midpoint();
    assert_eq!(
        h.stage.hit_test(point).unwrap().owner,
        Some(selected.clone())
    );
    h.input(Input::Down(point, Gesture::Left));
    h.input(Input::Up(point));
    assert_eq!(h.stage.arbiter().decision().expanded, Some(selected));
}

#[test]
fn on_demand_overflow_focus_ends_when_the_temporary_member_leaves() {
    let mut h = Host::new(232.);
    h.summon_only(1);
    for rank in 1..=5 {
        h.publish(rank, 100.);
    }
    h.settle();
    h.wheel(h.dock().midpoint(), -120);
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    h.input(Input::Leave);
    h.tick(3000);
    assert_eq!(h.stage.presentation(&id(5)), Some(Presentation::Compact));
    h.input(Input::Configure(id(1).plugin, PluginPolicy::default()));
    assert_eq!(h.stage.presentation(&id(5)), Some(Presentation::Compact));
    h.settle();
    h.wheel(h.dock().midpoint(), -120);
    assert_eq!(h.stage.presentation(&id(1)), Some(Presentation::Compact));
    h.summon_only(1);
    assert_eq!(h.stage.presentation(&id(1)), None);
    h.input(Input::Configure(id(1).plugin, PluginPolicy::default()));
    assert_eq!(h.stage.presentation(&id(5)), Some(Presentation::Compact));
}

#[test]
fn on_demand_overflow_wheel_keeps_the_expanded_slot_but_rotates_the_full_seat() {
    let mut h = Host::new(232.);
    h.summon_only(1);
    for rank in 1..=5 {
        h.publish(rank, 100.);
    }
    h.settle();
    let at = h.member(5).rect.midpoint();
    h.input(Input::Down(at, Gesture::Left));
    h.input(Input::Up(at));
    h.settle();
    for rank in [1, 2, 3] {
        let dots = h.stage.segments(&DOCK).last().unwrap().rect.midpoint();
        h.wheel(dots, -120);
        h.settle();
        assert_eq!(h.stage.presentation(&id(rank)), Some(Presentation::Compact));
        assert_eq!(h.stage.presentation(&id(5)), Some(Presentation::Expanded));
        assert_eq!(h.member(5).kind, SegmentKind::Minimal);
        assert!(h.dock().width <= viewport(232.).dock_limit());
    }
}

#[test]
fn detached_wheel_starts_at_the_visible_full_member_and_follows_its_groups_order() {
    let mut h = Host::new(200.);
    let order = [1, 5, 3, 4];
    let members = order.map(id);
    h.input(Input::Restore(DetachedGroup {
        members: members.to_vec(),
        placement: Placement::clamped(0.5, 0.6),
    }));
    for rank in order {
        h.publish(rank, 100.);
    }
    h.settle();
    let blob = BlobId::Anchor(h.stage.anchor_for(&members[0]).unwrap());
    let focus = |h: &Host| {
        h.stage
            .segments(&blob)
            .find(|s| s.kind == SegmentKind::Compact)
            .unwrap()
            .owner
            .clone()
    };
    assert_eq!(focus(&h), Owner::Activity(id(5)));
    for (delta, sequence) in [(120, [3, 4, 1, 5]), (-120, [1, 4, 3, 5])] {
        for rank in sequence {
            let wheel = h.stage.segments(&blob).last().unwrap().rect.midpoint();
            h.wheel(wheel, delta);
            h.settle();
            assert_eq!(focus(&h), Owner::Activity(id(rank)));
        }
    }
}

#[test]
fn ineffective_wheel_keeps_hover_density_and_leaves_the_next_effective_notch_available() {
    let mut h = asymmetric_dock();
    let at = h.member(20).rect.midpoint();
    h.input(Input::Move(at));
    h.settle();
    let before = h.member(20).rect;
    assert_eq!(h.member(20).kind, SegmentKind::Compact);
    h.wheel(at, 120);
    assert!(h.stage.is_settled());
    assert!(!h.stage.advance(0., h.now));
    assert_eq!(h.member(20).rect, before);

    let mut h = Host::new(1600.);
    h.publish(3, 80.);
    h.settle();
    let at = h.dock().midpoint();
    h.input(Input::Move(at));
    h.settle();
    h.wheel(at, 120);
    h.summon_only(1);
    h.publish(1, 80.);
    h.tick(10);
    h.wheel(at, 120);
    assert!(
        h.stage
            .arbiter()
            .decision()
            .dock
            .contains(&Owner::Activity(id(1)))
    );
}

#[test]
fn narrow_overflow_shares_width_only_between_full_segments_and_reserves_a_minimal_anchor() {
    let mut h = Host::new(400.);
    for (rank, width) in [(3, 222.), (2, 120.), (1, 120.)] {
        let mut views = full_width(width);
        views.expanded.center = Some(View::text("Expanded", TextStyle::Title));
        h.publish_views(rank, views);
    }
    h.settle();
    assert_eq!(h.member(2).kind, SegmentKind::Minimal);
    let at = h.member(2).rect.midpoint();
    h.input(Input::Down(at, Gesture::Left));
    h.input(Input::Up(at));
    h.settle();
    assert_eq!(h.member(2).kind, SegmentKind::Minimal);
    let mut v = viewport(232.);
    v.work.x = 84.; // keep the Dock centered while the work-area budget contracts
    h.input(Input::Move(Point::new(200., 80.)));
    h.input(Input::Viewport(v));
    h.settle();
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Activity(id(2)))
    );
    assert_eq!(
        h.kinds(),
        [
            SegmentKind::Compact,
            SegmentKind::Minimal,
            SegmentKind::Overflow(1)
        ]
    );
    close(h.member(2).rect.width, 26.);
    let dots = h.stage.segments(&DOCK).last().unwrap().rect;
    close(h.member(3).rect.width, 168. - 16. - 26. - dots.width);
    close(h.dock().width, 168.);
}

#[test]
fn closed_segments_keep_their_clickable_seam_without_adding_spacing_to_visible_end_caps() {
    for expanded in [3, 2, 1] {
        let mut h = Host::new(1280.);
        for rank in 1..=3 {
            let views = if rank == expanded {
                let ink = swatch(32.).key("shared");
                ActivityViews {
                    compact_leading: Some(ink.clone()),
                    expanded: ExpandedViews {
                        center: Some(ink),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            } else {
                ActivityViews {
                    compact_leading: Some(View::ring(0.3, None).key("left")),
                    compact_trailing: Some(View::ring(0.7, None).key("right")),
                    ..Default::default()
                }
            };
            h.publish_views(rank, views);
        }
        h.settle();
        let at = h.member(expanded).rect.midpoint();
        h.input(Input::Down(at, Gesture::Left));
        h.input(Input::Up(at));
        h.settle();
        assert_eq!(
            h.stage.arbiter().decision().expanded,
            Some(Owner::Activity(id(expanded)))
        );
        let visible: Vec<_> = h
            .stage
            .segments(&DOCK)
            .filter(|s| s.rect.width > 0.)
            .collect();
        assert_eq!(visible.len(), 2);
        let dock = h.dock();
        close(visible[0].rect.x - dock.x, 4.);
        close(visible[1].rect.x - visible[0].rect.right(), 4.);
        close(dock.right() - visible[1].rect.right(), 4.);
        let mut circles = Vec::new();
        h.stage.draw_commands(|c| {
            if c.blob == &DOCK && matches!(c.paint, Paint::Ring(_)) {
                circles.push(c.rect)
            }
        });
        circles.sort_by(|a, b| a.x.total_cmp(&b.x));
        assert_eq!(circles.len(), 4);
        close(circles[0].x - dock.x, 6.);
        close(dock.right() - circles[3].right(), 6.);
        close(circles[2].x - circles[1].right(), 20.);
        let seam = h.member(expanded).rect.midpoint();
        h.input(Input::Down(seam, Gesture::Left));
        h.input(Input::Up(seam));
        assert!(h.stage.arbiter().decision().expanded.is_none());
    }
}
