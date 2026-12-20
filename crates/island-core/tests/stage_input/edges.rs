use super::*;
use island_core::{
    DockEdge, DockPosition, MinimalThreshold,
    activity::Presentation,
    geometry::Taskbar,
    stage::{HidePolicy, MenuAction, NavigationKey},
};

fn dock_drop(h: &mut Host) -> DockPosition {
    let mut events = h.stage.drain_events();
    let Some(StageEvent::Menu(MenuAction::DockPosition(position))) = events.next() else {
        panic!("Dock 松手应保存停靠位置");
    };
    assert!(events.next().is_none());
    position
}

fn vertical(name: &str, priority: u8) -> ActivitySnapshot {
    let mut s = snapshot(name, priority);
    s.views.compact_vertical = Some(View::vstack(
        4.,
        vec![
            View::symbol("Timer").key("timer"),
            View::text("25", TextStyle::Metric),
        ],
    ));
    s
}

fn short_side() -> Host {
    let mut h = Host::new(true);
    let work = Rect::new(0., 0., 800., 240.);
    h.input(Input::Viewport(Viewport {
        monitor: work,
        work,
    }));
    h.input(Input::DockPosition(DockPosition::RightCenter));
    h
}

#[test]
fn side_overflow_stays_reachable_when_focus_leaves_the_expanded_slot() {
    let mut h = short_side();
    for (name, priority) in [("first", 3), ("second", 2), ("last", 1)] {
        let mut s = snapshot(name, priority);
        s.views.compact_vertical = Some(View::symbol("Timer").frame(None, Some(128.)));
        s.views.minimal = None;
        h.upsert(s);
    }
    h.ticks(180);
    h.click(h.segment_center("first"));
    h.ticks(180);
    h.input(Input::Wheel {
        point: h.segment_center("first"),
        delta: 120,
    });
    h.ticks(180);
    let more = h.stage.segments(&DOCK).last().unwrap();
    assert_eq!(more.kind, SegmentKind::Overflow(1));
    let dock = h.blob(&DOCK).contour.rect();
    assert!(dock.y >= 48. && dock.bottom() <= 232., "{dock:?}");
    assert_eq!(
        h.stage
            .hit_test(more.rect.midpoint())
            .unwrap()
            .owner
            .as_ref(),
        Some(more.owner)
    );
}

#[test]
fn xl_reflows_after_tearing_off_a_side_dock_and_returning_without_an_upsert() {
    let mut h = short_side();
    let mut s = vertical("timer", 1);
    s.views.expanded.size = island_core::activity::ExpandedSize::Xl;
    h.upsert(s);
    let open = |h: &mut Host| {
        h.ticks(180);
        h.click(h.segment_center("timer"));
        h.ticks(180);
        h.blob(&BlobId::Expanded(h.anchor("timer"))).contour.rect()
    };
    near(open(&mut h).height, 224.);
    h.input(Input::OutsideDown);
    h.ticks(180);
    h.input(left_down(h.segment_center("timer")));
    h.input(Input::Up(Point::new(400., 120.)));
    let card = open(&mut h);
    near(card.height, 184.);
    near(
        h.detached().next().unwrap().contour.rect().y,
        card.bottom() + 6.,
    );
    h.input(Input::ReturnMembers(vec![id("timer")]));
    near(open(&mut h).height, 224.);
}

#[test]
fn a_vertical_snapshot_falling_back_to_minimal_waits_for_a_real_dwell() {
    let mut h = short_side();
    h.upsert(vertical("timer", 1));
    h.ticks(180);
    let p = h.segment_center("timer");
    h.input(Input::Move(p));
    h.ticks(15);
    h.upsert(snapshot("timer", 1));
    h.ticks(180);
    assert_eq!(
        h.stage.presentation(&id("timer")),
        Some(Presentation::Minimal)
    );
    assert!(h.stage.reading_owner().is_none());
    h.input(Input::Move(Point::new(p.x + 1., p.y)));
    h.now += Duration::from_millis(299);
    h.stage.expire(h.now);
    assert!(h.stage.reading_owner().is_none());
    h.now += Duration::from_millis(1);
    h.stage.expire(h.now);
    assert_eq!(h.stage.reading_owner(), Some(&Owner::Activity(id("timer"))));
}

#[test]
fn side_fallback_readout_and_expansion_keep_the_other_slots_still() {
    for (pos, reduced) in [
        (DockPosition::LeftCenter, false),
        (DockPosition::RightCenter, true),
    ] {
        let mut h = Host::new(reduced);
        h.input(Input::DockPosition(pos));
        h.upsert(vertical("timer", 3));
        h.upsert(snapshot("minimal", 2));
        let mut icon = snapshot("icon", 1);
        icon.views.minimal = None;
        icon.views.plugin_icon = Some(View::symbol("Music").key("plugin"));
        h.upsert(icon);
        h.ticks(180);
        let dock = h.blob(&DOCK).contour.rect();
        near(dock.width, 34.);
        let top = h.segment_center("timer");
        let mid = h.segment_center("minimal");
        let bottom = h.segment_center("icon");
        assert!(top.y < mid.y && mid.y < bottom.y);
        assert_eq!(
            h.stage.presentation(&id("timer")),
            Some(Presentation::Compact)
        );
        assert_eq!(
            h.stage.presentation(&id("icon")),
            Some(Presentation::Minimal)
        );
        let mut slots = Vec::new();
        h.stage.draw_commands(|c| slots.push(c.path.slot));
        assert!(slots.contains(&Slot::CompactVertical));
        assert_eq!(slots.iter().filter(|&&s| s == Slot::Minimal).count(), 2);
        h.input(Input::Move(mid));
        h.ticks(180);
        let readout = h.blob(&CARD).contour.rect();
        assert_eq!(
            h.stage.presentation(&id("minimal")),
            Some(Presentation::Compact)
        );
        near(readout.height, 34.);
        near(readout.midpoint().y, mid.y);
        let inward = |r: Rect| {
            if pos == DockPosition::LeftCenter {
                near(r.x, dock.right() + 6.);
            } else {
                near(r.right(), dock.x - 6.);
            }
        };
        inward(readout);
        let sign = (readout.midpoint().x - mid.x).signum();
        for i in 1..=32 {
            h.stage
                .sample_pointer(Some(Point::new(mid.x + sign * i as f32, mid.y)), h.now);
            h.tick();
            assert_eq!(
                h.stage.reading_owner(),
                Some(&Owner::Activity(id("minimal")))
            );
        }
        h.input(Input::Move(readout.midpoint()));
        h.ticks(60);
        h.input(left_down(readout.midpoint()));
        h.upsert(vertical("timer", 3));
        h.input(Input::Up(readout.midpoint()));
        h.ticks(180);
        assert_eq!(
            h.stage.presentation(&id("minimal")),
            Some(Presentation::Expanded)
        );
        inward(h.blob(&CARD).contour.rect());
        near(h.segment_center("timer").y, top.y);
        near(h.segment_center("icon").y, bottom.y);
        assert_eq!(h.ticks(10), 0);
    }
}

#[test]
fn dock_whole_drag_saves_on_release_only_and_cancel_restores_idle() {
    let work = viewport().work;
    let mut h = Host::new(false);
    h.ticks(180);
    let start = h.center(Anchor::Dock);
    let right = Point::new(work.right() - 8., work.y + work.height * 0.35);
    h.input(Input::Down(start, Gesture::Right));
    h.input(Input::Move(right));
    h.ticks(180);
    assert!(h.stage.capturing() && h.stage.needs_escape());
    assert!(h.stage.drain_events().next().is_none());
    near(h.center(Anchor::Dock).x, work.right() - 8. - 12.);
    h.input(Input::CancelInteraction);
    h.ticks(180);
    assert!(!h.stage.capturing());
    near(h.center(Anchor::Dock).distance(start), 0.);
    for (gesture, p, edge, offset) in [
        (Gesture::Right, right, DockEdge::Right, 3500),
        (
            Gesture::AltLeft,
            Point::new(start.x, work.bottom() - 180.),
            DockEdge::Bottom,
            5000,
        ),
    ] {
        h.input(Input::Down(h.center(Anchor::Dock), gesture));
        h.input(Input::Up(p));
        h.ticks(180);
        assert!(!h.stage.menu_open());
        assert_eq!(dock_drop(&mut h), DockPosition::Custom { edge, offset });
        assert_eq!(h.detached().count(), 0);
    }
}

// 落点在任务栏内、胶囊吸附框外，用来区分同侧排队和主动合体。
const LEFT_DROP: Point = Point::new(-270., 1050.);
const RIGHT_DROP: Point = Point::new(1500., 1050.);

fn taskbar(left_width: f32) -> Vec<Taskbar> {
    vec![Taskbar {
        bounds: Rect::new(-320., 1032., 1920., 48.),
        left: -190.0..(-190. + left_width),
        right: 1146.0..1330.,
    }]
}

fn drop_activity(h: &mut Host, name: &str, to: Point) {
    h.upsert(snapshot(name, 1));
    h.ticks(180);
    h.input(left_down(h.segment_center(name)));
    h.input(Input::Up(to));
    h.ticks(180);
}

fn parked(h: &Host, name: &str) -> bool {
    h.blob(&BlobId::Anchor(h.anchor(name)))
        .taskbar_slot
        .is_some()
}

fn crowded_taskbar(reduced: bool) -> Host {
    let mut h = Host::new(reduced);
    h.stage.set_taskbars(taskbar(184.));
    for name in ["one", "two", "three", "four", "five", "six", "seven"] {
        h.upsert(snapshot(name, 1));
    }
    h
}

#[test]
fn taskbar_preview_commit_cancellation_and_drag_out_are_distinct() {
    let mut h = Host::new(false);
    h.ticks(180);
    h.input(Input::Down(h.center(Anchor::Dock), Gesture::Right));
    h.input(Input::Move(LEFT_DROP));
    assert_eq!(h.stage.committed_dock_position(), DockPosition::TopCenter);
    assert!(h.stage.drain_events().next().is_none());
    // 松手早于首份测量，也必须记住侧别；只有实测通过才能进入任务栏。
    h.input(Input::Up(RIGHT_DROP));
    assert_eq!(dock_drop(&mut h), DockPosition::TaskbarRight);
    assert!(h.blob(&DOCK).contour.rect().bottom() < viewport().work.bottom());
    h.stage.set_taskbars(taskbar(510.));
    near(h.blob(&DOCK).contour.rect().right(), 1322.);
    h.input(Input::Down(h.center(Anchor::Dock), Gesture::AltLeft));
    h.input(Input::Move(LEFT_DROP));
    // 捕获中工作区改变，指针未再移动也要释放旧空隙、恢复预览。
    let mut resized = viewport();
    resized.work.height -= 16.;
    h.input(Input::Viewport(resized));
    assert!(h.blob(&DOCK).contour.rect().bottom() <= resized.work.bottom());
    h.input(Input::Viewport(viewport()));
    near(h.blob(&DOCK).contour.rect().x, -182.);
    h.input(Input::Key(NavigationKey::Escape));
    near(h.blob(&DOCK).contour.rect().right(), 1322.);
    assert!(h.stage.drain_events().next().is_none());
    h.input(Input::Down(h.center(Anchor::Dock), Gesture::Right));
    h.input(Input::Up(Point::new(640., 990.)));
    assert!(h.blob(&DOCK).contour.rect().bottom() < viewport().work.bottom());
    assert_eq!(
        dock_drop(&mut h),
        DockPosition::Custom {
            edge: DockEdge::Bottom,
            offset: 5000
        }
    );
    assert!(h.stage.taskbar_slot().is_none());
}

#[test]
fn detached_taskbar_preview_switches_sides_and_waits_for_measurement() {
    let mut h = Host::new(false);
    h.upsert(snapshot("timer", 1));
    h.ticks(180);
    h.begin_drag(Anchor::Dock, LEFT_DROP);
    assert!(h.stage.watches_taskbar());
    // 首次测量晚于指针移动；不再移动也要预览，不能提前写 Placement。
    h.stage.set_taskbars(taskbar(184.));
    let timer = h.anchor("timer");
    let left = h.center(timer);
    assert!(parked(&h, "timer"));
    let threshold = viewport().work.midpoint().x + 8.;
    h.input(Input::Move(Point::new(threshold, LEFT_DROP.y)));
    assert_eq!(h.center(timer), left);
    h.input(Input::Move(RIGHT_DROP));
    let right = h.center(timer);
    assert!(right.x > viewport().work.midpoint().x);
    // 左侧挤满时，指针进出空隙都应即刻显示落点，包括从桌面首次拖入。
    h.stage.set_taskbars(taskbar(183.));
    h.input(Input::Move(Point::new(400., 500.)));
    h.input(Input::Move(LEFT_DROP));
    assert!(!parked(&h, "timer"));
    h.stage.set_taskbars(taskbar(184.));
    assert_eq!(h.center(timer), left);
    h.input(Input::Move(RIGHT_DROP));
    // 缩放后任务栏低于紧凑高度，仍可松手记住右侧。
    let mut short = viewport();
    short.work.height += 16.;
    let mut bars = taskbar(184.);
    bars[0].bounds.y = short.work.bottom();
    bars[0].bounds.height = short.monitor.bottom() - short.work.bottom();
    h.input(Input::Viewport(short));
    h.stage.set_taskbars(bars);
    assert!(h.stage.drain_events().next().is_none());
    h.input(Input::Up(RIGHT_DROP));
    assert!(h.take_placement().placement.taskbar && h.stage.watches_taskbar());
    assert!(!parked(&h, "timer"));
    h.input(Input::Viewport(viewport()));
    h.stage.set_taskbars(taskbar(184.));
    assert_eq!(h.center(timer), right);
    h.click(h.center(timer));
    h.ticks(180);
    let card = h.blob(&BlobId::Expanded(timer)).contour.rect();
    assert!(card.bottom() <= viewport().work.bottom());
    h.input(Input::OutsideDown);
    h.ticks(180);
    h.begin_drag(timer, LEFT_DROP);
    h.input(Input::Key(NavigationKey::Escape));
    h.ticks(180);
    assert_eq!(h.center(timer), right);
    assert!(h.stage.drain_events().next().is_none());
    let away = Point::new(400., 500.);
    h.begin_drag(timer, Point::new(away.x, viewport().work.bottom() - 1.));
    assert!(h.blob(&BlobId::Anchor(timer)).contour.rect().bottom() <= viewport().work.bottom());
    h.input(Input::Up(away));
    h.ticks(180);
    assert!(!h.take_placement().placement.taskbar && !h.stage.watches_taskbar());
    near(h.center(timer).distance(away), 0.);
    assert_eq!(h.ticks(60), 0);
}

#[test]
fn taskbar_allows_one_capsule_per_side_and_merges_only_at_the_pointer() {
    let mut h = Host::new(true);
    h.stage.set_taskbars(taskbar(184.));
    drop_activity(&mut h, "first", LEFT_DROP);
    drop_activity(&mut h, "other", RIGHT_DROP);
    drop_activity(&mut h, "waiting", LEFT_DROP);
    assert!(parked(&h, "first") && parked(&h, "other"));
    assert!(!parked(&h, "waiting"));
    let waiting = h.center(h.anchor("waiting"));
    let contour = |name| h.blob(&BlobId::Anchor(h.anchor(name))).contour;
    near(contour_gap(contour("first"), contour("waiting")), 16.);
    h.begin_drag(h.anchor("first"), Point::new(300., 300.));
    h.input(Input::Key(NavigationKey::Escape));
    assert!(parked(&h, "first") && !parked(&h, "waiting"));
    assert_eq!(h.center(h.anchor("waiting")), waiting);
    h.input(Input::DockPosition(DockPosition::TaskbarLeft));
    assert!(!parked(&h, "first") && parked(&h, "other"));
    h.input(Input::DockPosition(DockPosition::TopCenter));
    assert!(parked(&h, "first") && !parked(&h, "waiting"));
    let target = h.center(h.anchor("first"));
    h.input(left_down(h.segment_center("other")));
    h.input(Input::Up(target));
    h.ticks(180);
    assert_eq!(h.anchor("first"), h.anchor("other"));
    assert!(parked(&h, "first") && !parked(&h, "waiting"));
    let merged = BlobId::Anchor(h.anchor("first"));
    assert!(h.blob(&merged).contour.rect().width <= 168.);
    h.input(Input::Down(h.center(h.anchor("first")), Gesture::Right));
    h.input(Input::Up(RIGHT_DROP));
    h.ticks(180);
    near(h.blob(&merged).contour.rect().right(), 1322.);
    assert_eq!(h.center(h.anchor("waiting")), target);
    assert_eq!(h.ticks(60), 0);
}

#[test]
fn releasing_a_taskbar_slot_restores_the_displaced_bottom_capsule() {
    let mut h = Host::new(false);
    h.stage.set_taskbars(taskbar(184.));
    drop_activity(
        &mut h,
        "bottom",
        Point::new(-98., viewport().work.bottom() - 1.),
    );
    h.upsert(snapshot("timer", 1));
    h.ticks(180);
    let bottom = h.anchor("bottom");
    let original = h.center(bottom);
    for cancel in [true, false] {
        h.begin_drag(Anchor::Dock, LEFT_DROP);
        h.ticks(180);
        assert_ne!(h.center(bottom), original);
        if cancel {
            h.input(Input::Key(NavigationKey::Escape));
        } else {
            h.input(Input::Up(LEFT_DROP));
            h.input(Input::ReturnMembers(vec![id("timer")]));
        }
        h.ticks(180);
        near(h.center(bottom).distance(original), 0.);
    }
}

#[test]
fn taskbar_queue_survives_a_side_change_and_reverse_publication() {
    let mut h = Host::new(false);
    h.stage.set_taskbars(taskbar(184.));
    drop_activity(&mut h, "a", RIGHT_DROP);
    drop_activity(&mut h, "b", LEFT_DROP);
    h.begin_drag(h.anchor("a"), LEFT_DROP);
    h.input(Input::Up(LEFT_DROP));
    let Some(StageEvent::Placements(saved)) = h.stage.drain_events().last() else {
        panic!("未保存停放顺序");
    };
    let mut h = Host::new(false);
    h.stage.set_taskbars(taskbar(184.));
    for group in saved {
        h.input(Input::Restore(group));
    }
    for name in ["a", "b"] {
        h.upsert(snapshot(name, 1));
        h.ticks(180);
    }
    assert!(parked(&h, "b") && !parked(&h, "a"));
    h.input(Input::Command(HostCommand::End(id("b"))));
    assert!(parked(&h, "a"));
    h.upsert(snapshot("b", 1));
    assert!(parked(&h, "b"));
}

#[test]
fn taskbar_merge_checks_the_pointer_even_above_the_taskbar() {
    // 快速松手和液桥接上后都只认指针；吸附框上缘在工作区内。
    for frames in [0, 180] {
        let mut h = Host::new(false);
        h.stage.set_taskbars(taskbar(184.));
        drop_activity(&mut h, "b", LEFT_DROP);
        h.upsert(snapshot("c", 1));
        h.ticks(180);
        let b = BlobId::Anchor(h.anchor("b"));
        let target = h.blob(&b).contour.rect().outset(16.);
        let at = |dy| Point::new(target.midpoint().x, target.y + dy);
        let dock = h.center(Anchor::Dock);
        h.input(left_down(Point::new(dock.x, dock.y - 15.)));
        h.input(Input::Move(at(-1.)));
        h.ticks(frames);
        h.input(Input::Up(at(-1.)));
        h.ticks(180);
        assert_ne!(h.anchor("c"), h.anchor("b"));
        h.begin_drag(h.anchor("c"), at(1.));
        h.input(Input::Up(at(1.)));
        assert_eq!(h.anchor("c"), h.anchor("b"));
    }
}

#[test]
fn taskbar_folds_then_retreats_and_recovers_on_the_same_side() {
    let mut h = crowded_taskbar(true);
    h.input(Input::DockPosition(DockPosition::TaskbarLeft));
    h.ticks(180);
    let r = h.blob(&DOCK).contour.rect();
    near(r.x, -182.);
    assert!(r.width <= 168. && r.y >= 1032.);
    let more = h
        .stage
        .segments(&DOCK)
        .find(|s| matches!(s.owner, Owner::Overflow(_)))
        .unwrap();
    h.click(more.rect.midpoint());
    h.ticks(180);
    let row = h.blob(&BlobId::Anchor(Anchor::More(0))).contour.rect();
    assert!(row.bottom() <= 1032.);
    near(h.blob(&DOCK).contour.rect().y - row.bottom(), 6.);
    h.input(Input::Key(NavigationKey::Escape));
    // 回位后测空闲帧，避免原三点位置命中新单元引发悬停反馈。
    h.input(Input::Leave);
    h.ticks(180);
    h.stage.set_taskbars(taskbar(183.));
    let fallback = h.blob(&DOCK).contour.rect();
    near(fallback.x, -312.);
    assert!(fallback.bottom() < 1032.);
    h.stage.set_taskbars(taskbar(820.));
    h.ticks(180);
    let r = h.blob(&DOCK).contour.rect();
    near(r.x, -182.);
    assert!(r.width <= 480. && r.width > 168. && r.y >= 1032.);
    let mut resized = viewport();
    resized.work.height -= 16.;
    h.input(Input::Viewport(resized));
    assert!(h.blob(&DOCK).contour.rect().bottom() < resized.work.bottom());
    h.input(Input::Viewport(viewport()));
    assert_eq!(h.blob(&DOCK).contour.rect(), r);
    assert_eq!(h.stage.committed_dock_position(), DockPosition::TaskbarLeft);
    assert!(h.tick());
    assert_eq!(h.ticks(60), 0);
}

#[test]
fn maximized_windows_fold_the_dock_only_outside_the_taskbar() {
    let mut h = Host::new(false);
    h.stage.set_taskbars(taskbar(184.));
    h.input(Input::DockPosition(DockPosition::TaskbarLeft));
    h.upsert(snapshot("timer", 1));
    let policy = HidePolicy {
        maximized: true,
        ..Default::default()
    };
    h.input(Input::HidePolicy(policy.clone(), None));
    h.ticks(180);
    let compact = h.blob(&DOCK).contour.rect();
    h.input(Input::Foreground(Foreground::Maximized));
    assert_eq!(h.stage.next_deadline(), None);
    assert_eq!(h.ticks(600), 0);

    // 前台已最大化，退回工作区仍给用户完整的 3 秒操作时间。
    h.stage.set_taskbars(taskbar(183.));
    let delay = Duration::from_secs(3);
    let due = h.now + delay;
    assert_eq!(h.stage.next_deadline(), Some(due));
    h.stage.expire(due - Duration::from_millis(1));
    assert!(h.stage.presentation(&id("timer")).is_some());
    h.now = due;
    h.stage.expire(h.now);
    assert!(h.stage.presentation(&id("timer")).is_none());
    h.ticks(180);
    near(h.blob(&DOCK).contour.rect().height, 8.);
    h.stage.set_taskbars(taskbar(184.));
    assert_eq!(h.blob(&DOCK).contour.rect(), compact);
    h.ticks(180);
    assert_eq!(h.stage.next_deadline(), None);

    // 空隙在最大化防抖期内失效，也不能把任务栏内的观测当作工作区新事件。
    h.input(Input::Foreground(Foreground::Normal));
    h.ticks(180);
    h.input(Input::Foreground(Foreground::Maximized));
    h.now += Duration::from_millis(100);
    let mut resized = viewport();
    resized.work.height -= 16.;
    h.input(Input::Viewport(resized));
    assert_eq!(h.stage.next_deadline(), Some(h.now + delay));
    h.input(Input::Move(h.center(Anchor::Dock)));
    h.ticks(600);
    assert!(h.stage.presentation(&id("timer")).is_some());
    h.input(Input::Leave);
    assert_eq!(h.stage.next_deadline(), Some(h.now + delay));
    h.input(Input::Viewport(viewport()));
    assert_eq!(h.blob(&DOCK).contour.rect(), compact);
    assert_eq!(h.stage.next_deadline(), None);

    // 关闭全屏隐藏时，从全屏切到最大化也没有显隐过渡。
    let mut visible = policy.clone();
    visible.fullscreen = false;
    h.input(Input::HidePolicy(visible, Some(Foreground::Fullscreen)));
    h.input(Input::Foreground(Foreground::Maximized));
    h.now += Duration::from_millis(100);
    h.input(Input::DockPosition(DockPosition::BottomLeft));
    assert_eq!(h.stage.next_deadline(), Some(h.now + delay));
    h.input(Input::DockPosition(DockPosition::TaskbarRight));
    assert_eq!(h.stage.next_deadline(), None);
    h.input(Input::HidePolicy(policy, None));
    h.input(Input::AutoHideDock(true));
    h.ticks(600);
    near(h.blob(&DOCK).contour.rect().height, 8.);
    h.input(Input::AutoHideDock(false));
    h.ticks(180);
    near(h.blob(&DOCK).contour.rect().height, compact.height);
    h.input(Input::Foreground(Foreground::Fullscreen));
    h.ticks(180);
    assert!(h.stage.concealed());
}

#[test]
fn taskbar_wheel_and_auto_hide_keep_every_frame_inside_the_hit_slot() {
    let mut h = crowded_taskbar(false);
    for position in [DockPosition::TaskbarLeft, DockPosition::TaskbarRight] {
        h.input(Input::DockPosition(position));
        let slot = h.stage.taskbar_slot().unwrap().outset(0.001);
        let check = |h: &mut Host, ticks| {
            for _ in 0..ticks {
                h.tick();
                let r = h.blob(&DOCK).contour.rect();
                assert!(
                    slot.contains(r.x, r.y) && slot.contains(r.right(), r.bottom()),
                    "{r:?} outside {slot:?}"
                );
            }
        };
        check(&mut h, 180);
        for delta in [-120, 120] {
            let first = h.stage.segments(&DOCK).next().unwrap().owner.clone();
            h.input(Input::Wheel {
                point: h.center(Anchor::Dock),
                delta,
            });
            check(&mut h, 180);
            assert_ne!(h.stage.segments(&DOCK).next().unwrap().owner, &first);
        }
        h.input(Input::Leave);
        h.input(Input::AutoHideDock(true));
        check(&mut h, 600);
        near(h.blob(&DOCK).contour.rect().width, 64.);
        h.input(Input::Move(h.center(Anchor::Dock)));
        check(&mut h, 210);
        near(h.blob(&DOCK).contour.rect().height, 34.);
        h.input(Input::AutoHideDock(false));
        assert_eq!(h.ticks(60), 0);
    }
}

#[test]
fn taskbar_accepts_return_by_pointer_and_attaches_expansion_inside_work_area() {
    let mut h = Host::new(false);
    h.stage.set_taskbars(taskbar(184.));
    h.input(Input::DockPosition(DockPosition::TaskbarRight));
    h.upsert(snapshot("timer", 1));
    h.ticks(180);
    let p = h.center(Anchor::Dock);
    h.input(Input::Move(p));
    h.ticks(180);
    assert!(h.blob(&DOCK).contour.rect().width <= 168.);
    h.click(p);
    h.ticks(180);
    let card = h.blob(&CARD).contour.rect();
    assert!(card.bottom() <= viewport().work.bottom());
    near(h.blob(&DOCK).contour.rect().y - card.bottom(), 6.);
    h.input(Input::OutsideDown);
    h.ticks(180);
    let away = Point::new(550., 640.);
    h.begin_drag(Anchor::Dock, away);
    assert!(h.detached().next().unwrap().contour.rect().bottom() <= viewport().work.bottom());
    h.input(Input::Up(away));
    h.ticks(180);
    assert_eq!(h.detached().count(), 1);
    let target = h.center(Anchor::Dock);
    h.begin_drag(h.anchor("timer"), target);
    h.ticks(180);
    h.input(Input::Up(target));
    h.ticks(180);
    assert_eq!(h.detached().count(), 0);
    assert_eq!(h.anchor("timer"), Anchor::Dock);
}

#[test]
fn releasing_near_a_corner_keeps_only_the_eight_dip_switch_margin() {
    let work = viewport().work;
    for (x, expected) in [(34., DockEdge::Left), (39., DockEdge::Top)] {
        let mut h = Host::new(true);
        h.input(Input::DockPosition(DockPosition::LeftCenter));
        h.ticks(180);
        h.input(Input::Down(h.center(Anchor::Dock), Gesture::Right));
        h.input(Input::Up(Point::new(work.x + x, work.y + 26.)));
        assert!(matches!(dock_drop(&mut h), DockPosition::Custom { edge, .. } if edge == expected));
    }
}

#[test]
fn a_full_edge_falls_back_to_free_parking_instead_of_merging() {
    let mut h = Host::new(true);
    let work = Rect::new(0., 0., 800., 192.);
    h.input(Input::Viewport(Viewport {
        monitor: work,
        work,
    }));
    // 两条 52 DIP 胶囊之间还剩 72 DIP：松手时两侧净距 10，不融合也放不下。
    for (name, fy) in [("upper", 0.), ("lower", 1.)] {
        h.input(restore(
            id(name),
            Placement {
                edge: Some(DockEdge::Left),
                ..Placement::clamped(0., fy)
            },
        ));
        h.upsert(snapshot(name, 1));
    }
    h.input(restore(id("moving"), Placement::clamped(0.5, 0.5)));
    h.upsert(snapshot("moving", 1));
    h.ticks(240);
    h.input(left_down(h.segment_center("moving")));
    h.input(Input::Up(Point::new(10., 96.)));
    h.ticks(180);
    assert_eq!(h.detached().count(), 3);
    let rect = h.blob(&BlobId::Anchor(h.anchor("moving"))).contour.rect();
    near(rect.height, 34.);
    assert!(matches!(
        h.stage.drain_events().next(),
        Some(StageEvent::Placements(groups)) if groups.iter()
            .any(|g| g.members == [id("moving")] && g.placement.edge.is_none())
    ));
}

#[test]
fn dock_drag_uses_pointer_screen_for_snap_and_keeps_monitor_policy() {
    let mut h = Host::new(false);
    let (a, b) = (viewport(), small_monitor());
    h.stage.set_desktop(a, [(1, a), (2, b)], h.now);
    h.ticks(180);
    let point = Point::new(b.work.x + 3., b.work.y + b.work.height * 0.35);
    h.input(Input::Down(h.center(Anchor::Dock), Gesture::Right));
    h.input(Input::Move(point));
    assert!(
        b.work
            .contains(h.center(Anchor::Dock).x, h.center(Anchor::Dock).y)
    );
    h.input(Input::Up(point));
    near(h.center(Anchor::Dock).x, a.work.x + 20.);
    near(h.center(Anchor::Dock).y, a.work.y + a.work.height * 0.35);
    assert_eq!(
        dock_drop(&mut h),
        DockPosition::Custom {
            edge: DockEdge::Left,
            offset: 3500
        }
    );
}

#[test]
fn side_minimal_and_icon_survive_tearing_while_the_bridge_is_connected() {
    let mut icon = snapshot("item", 1);
    icon.views.minimal = None;
    icon.views.plugin_icon = Some(View::symbol("Clock"));
    for (s, x) in [(icon, 41.), (vertical("item", 1), 30.)] {
        let mut h = Host::new(true);
        h.input(Input::DockPosition(DockPosition::LeftCenter));
        h.input(Input::MinimalThreshold(MinimalThreshold::fixed(5).unwrap()));
        h.upsert(s);
        h.upsert(snapshot("resident", 2));
        h.ticks(180);
        assert_eq!(h.segment("item").kind, SegmentKind::Minimal);
        let p = h.segment_center("item");
        h.input(left_down(p));
        h.input(Input::Move(Point::new(viewport().work.x + x, p.y)));
        h.ticks(180);
        let mut found = false;
        h.stage.draw_commands(|cmd| {
            found |= cmd.owner == &Owner::Activity(id("item")) && cmd.path.slot == Slot::Minimal;
        });
        assert!(found, "{x}");
    }
}

#[test]
fn fast_tear_out_does_not_reuse_the_source_bridge_and_avoids_dock_along_the_edge() {
    let mut h = Host::new(true);
    h.upsert(snapshot("resident", 2));
    h.upsert(snapshot("fast", 1));
    h.ticks(180);
    let work = viewport().work;
    h.input(left_down(h.segment_center("fast")));
    h.input(Input::Up(Point::new(work.x + 4., work.midpoint().y)));
    h.ticks(180);
    let parked = h.anchor("fast");
    assert!(matches!(parked, Anchor::Detached(_)));
    near(h.center(parked).x, work.x + 25.);
    h.input(Input::DockPosition(DockPosition::LeftCenter));
    h.ticks(180);
    near(h.center(parked).x, work.x + 25.);
    assert!((h.center(parked).y - work.midpoint().y).abs() >= 68.);
    h.input(Input::DockPosition(DockPosition::TopCenter));
    h.ticks(180);
    near(h.center(parked).y, work.midpoint().y);
}

#[test]
fn detached_snap_hysteresis_restore_and_merge_along_target_y() {
    let mut h = Host::new(true);
    let work = viewport().work;
    let members = [("first", 3), ("last", 2), ("free", 1)];
    for (name, priority) in members {
        h.upsert(snapshot(name, priority));
    }
    h.ticks(180);
    let edge = |x| Point::new(work.x + x, work.midpoint().y);
    h.input(left_down(h.segment_center("free")));
    for (distance, side) in [
        (25., false),
        (24., true),
        (40., true),
        (41., false),
        (10., true),
    ] {
        h.input(Input::Move(edge(distance)));
        h.ticks(180);
        let r = h.detached().next().unwrap().contour.rect();
        if side {
            near(r.width, 34.);
            near(r.height, 52.);
            near(r.x, work.x + 8.);
        } else {
            near(r.height, 34.);
        }
    }
    h.input(Input::Up(edge(10.)));
    h.ticks(180);
    let saved = h.take_placement();
    assert_eq!(saved.placement.edge, Some(DockEdge::Left));
    near(saved.placement.fy, 0.5);
    let mut h = Host::new(false);
    h.input(Input::Restore(saved));
    h.input(Input::DockPosition(DockPosition::RightCenter));
    for (name, priority) in members {
        h.upsert(snapshot(name, priority));
    }
    h.ticks(180);
    near(h.segment_center("free").x, work.x + 25.);
    let to = h.segment_center("last");
    let p = Point::new(work.right() - 15., to.y - 6.);
    h.begin_drag(h.anchor("free"), work.midpoint());
    h.ticks(180);
    h.input(Input::Move(p));
    h.ticks(180);
    h.input(Input::Up(p));
    h.ticks(180);
    assert_eq!(h.anchor("free"), Anchor::Dock);
    assert!(h.segment_center("first").y < h.segment_center("free").y);
    assert!(h.segment_center("free").y < h.segment_center("last").y);
}

#[test]
fn height_budget_and_vertical_navigation_are_independent_of_horizontal_width() {
    let mut h = Host::new(true);
    h.input(Input::DockPosition(DockPosition::LeftCenter));
    h.input(Input::MinimalThreshold(
        MinimalThreshold::fixed(30).unwrap(),
    ));
    for (i, name) in ["a", "b", "c", "d", "e", "f", "g"].into_iter().enumerate() {
        h.upsert(vertical(name, 90 - i as u8));
    }
    h.ticks(180);
    assert_eq!(h.segment("a").kind, SegmentKind::Compact);
    assert_eq!(h.segment("g").kind, SegmentKind::Minimal);
    assert!(h.blob(&DOCK).contour.blob.height <= 300.);
    h.input(Input::BeginNavigation);
    h.input(Input::Key(NavigationKey::Down));
    h.input(Input::Key(NavigationKey::Enter));
    h.ticks(180);
    assert_eq!(h.stage.presentation(&id("b")), Some(Presentation::Expanded));
}

#[test]
fn top_bar_pins_dock_flush_to_monitor_top_and_preserves_work_area_parking() {
    let mut h = Host::new(false);
    let monitor = Rect::new(0., 0., 1707., 960.);
    let work = Rect::new(0., 24., 1707., 888.);
    h.input(Input::Viewport(Viewport { monitor, work }));
    h.stage.set_top_bars(vec![monitor]);
    h.ticks(180);
    assert_eq!(h.stage.top_bar_slot(), Some(Rect::new(0., 0., 1707., 24.)));

    // Idle (96 x 24) aligns flush with y = 0 and matches the 24 DIP top bar height.
    let idle = h.blob(&DOCK).contour.rect();
    near(idle.y, 0.);
    near(idle.height, 24.);

    // Auto-hide small black bar flattens against y = 0 instead of work.y = 24.
    h.input(Input::AutoHideDock(true));
    h.now += Duration::from_secs(3);
    h.stage.expire(h.now);
    h.ticks(180);
    let bar = h.blob(&DOCK).contour;
    near(bar.rect().y, 0.);
    near(bar.rect().height, 8.);
    near(bar.flat_edge, -1.);
    h.input(Input::AutoHideDock(false));
    h.ticks(180);

    // Single-segment Compact sits at y = 0..34, and absorbed expansion stays anchored at y = 0.
    let mut first = snapshot("first", 2);
    first.views.compact_leading = Some(View::text("timer", TextStyle::Label).key("title"));
    first.views.expanded.center = Some(View::text("timer", TextStyle::Title).key("title"));
    h.upsert(first);
    h.ticks(180);
    near(h.blob(&DOCK).contour.rect().y, 0.);
    near(h.blob(&DOCK).contour.rect().height, 34.);
    h.click(h.segment_center("first"));
    h.ticks(180);
    near(h.blob(&BlobId::Expanded(Anchor::Dock)).contour.rect().y, 0.);
    h.input(Input::OutsideDown);
    h.ticks(180);

    // Multi-segment expansion keeps the anchor at y = 0..34 and attaches 6 DIP below at y = 40.
    h.upsert(snapshot("second", 1));
    h.ticks(180);
    h.click(h.segment_center("first"));
    h.ticks(180);
    near(h.blob(&DOCK).contour.rect().y, 0.);
    near(
        h.blob(&BlobId::Expanded(Anchor::Dock)).contour.rect().y,
        40.,
    );
    h.input(Input::OutsideDown);
    h.ticks(180);

    // Tearing off an Activity still clamps its parked Placement inside work (y >= 24 + 8 = 32),
    // and removing the top bar returns the Dock to work.y + 8 = 32.
    h.input(left_down(h.segment_center("second")));
    h.input(Input::Move(Point::new(300., 120.)));
    h.input(Input::Up(Point::new(300., 30.)));
    h.ticks(180);
    assert!(h.detached().next().unwrap().contour.rect().y >= work.y + 8. - 0.05);

    // Even on a 36 DIP top bar (100% DPI) where the clamped Detached Blob center cannot
    // enter the Dock zone, dropping with the pointer over the flush-top Dock merges back.
    let work_100 = Rect::new(0., 36., 1707., 876.);
    h.input(Input::Viewport(Viewport {
        monitor,
        work: work_100,
    }));
    h.ticks(180);
    let detached = h.detached().next().unwrap().contour.center;
    let dock_center = h.blob(&DOCK).contour.center;
    h.input(left_down(detached));
    h.input(Input::Move(dock_center));
    h.input(Input::Up(dock_center));
    h.ticks(180);
    assert_eq!(h.detached().count(), 0);

    h.stage.set_top_bars(vec![]);
    h.ticks(180);
    assert_eq!(h.stage.top_bar_slot(), None);
    near(h.blob(&DOCK).contour.rect().y, work_100.y + 8.);
}
