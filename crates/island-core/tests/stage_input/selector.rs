use super::*;
use island_core::{
    activity::{ON_DEMAND_LEAVE_DELAY, Presentation},
    stage::NavigationKey,
};

const FIRST: BlobId = BlobId::Anchor(Anchor::More(0));

fn policy() -> PluginPolicy {
    let mut p = PluginPolicy::default();
    p.channels.insert(
        "timer".into(),
        ChannelPolicy::Activity {
            resident: Residency::OnDemand,
        },
    );
    p
}

fn timer(n: u8) -> ActivitySnapshot {
    let mut a = snapshot(&format!("T{n}"), 100 - n);
    a.channel = "timer".into();
    a.views.compact_leading = Some(View::text(&format!("T{n}"), TextStyle::Label));
    a.views.compact_trailing = Some(View::text("25:00", TextStyle::Metric));
    a
}

fn timers(count: u8, reduced: bool) -> Host {
    let mut h = Host::new(reduced);
    h.input(Input::Configure("test".into(), policy()));
    for i in 1..=count {
        h.upsert(timer(i));
    }
    h.ticks(180);
    assert_eq!(h.stage.segments(&DOCK).count(), 0);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    h
}

fn entry(h: &Host) -> Rect {
    h.stage
        .segments(&DOCK)
        .find(|s| s.kind == SegmentKind::Selector)
        .unwrap()
        .rect
}

fn open(h: &mut Host) -> Rect {
    h.click(entry(h).midpoint());
    assert!(h.stage.more_open() && !h.stage.menu_open() && !h.stage.navigating());
    assert!(h.stage.can_navigate());
    h.ticks(180);
    h.blob(&FIRST).contour.rect()
}

#[test]
fn shortcut_switches_between_more_and_detached_without_reparking() {
    let mut h = timers(9, false);
    open(&mut h);
    h.input(Input::OpenActivity(id("T9"), true));
    h.ticks(180);
    assert!(!h.stage.more_open() && !h.stage.navigating());
    assert!(h.stage.focus_ring().is_none());
    assert_eq!(
        h.stage.presentation(&id("T9")),
        Some(Presentation::Expanded)
    );
    h.input(restore(id("parked"), Placement::clamped(0.25, 0.5)));
    h.upsert(snapshot("parked", 10));
    h.ticks(180);
    let anchor = h.anchor("parked");
    assert!(matches!(anchor, Anchor::Detached(_)));
    // 指针还没进入 Dock，在另一条胶囊上小幅滚动不算移出。
    let point = h.center(anchor);
    h.input(Input::Move(point));
    h.input(Input::Wheel { point, delta: 12 });
    assert_eq!(h.stage.collapse_deadline(), None);
    for _ in 0..2 {
        h.input(Input::OpenActivity(id("parked"), false));
        h.ticks(180);
        assert_eq!(
            h.stage.presentation(&id("parked")),
            Some(Presentation::Expanded)
        );
        assert_eq!(h.anchor("parked"), anchor);
        assert!(!h.stage.navigating() && h.stage.focus_ring().is_none());
    }
    h.input(Input::OpenActivity(id("parked"), true));
    assert!(h.stage.arbiter().decision().expanded.is_none() && !h.stage.navigating());
    h.input(Input::OpenActivity(id("T3"), true));
    h.input(Input::OutsideDown);
    assert!(h.stage.arbiter().decision().expanded.is_none() && !h.stage.navigating());
}

#[test]
fn shortcut_waits_for_pointer_entry_then_collapses_like_a_click() {
    let mut h = Host::new(false);
    h.input(Input::Configure("test".into(), policy()));
    h.upsert(timer(1));
    let outside = Point::new(25., 400.);
    for toggle in [true, false] {
        h.input(Input::Move(outside));
        h.input(Input::OpenActivity(id("T1"), toggle));
        assert_eq!(h.stage.collapse_deadline(), None);
        h.input(Input::Leave);
        h.stage.sample_pointer(Some(outside), h.now);
        h.ticks(180);
        assert_eq!(
            h.stage.presentation(&id("T1")),
            Some(Presentation::Expanded)
        );
        assert_eq!(h.stage.next_deadline(), None);
        assert_eq!(h.ticks(144), 0);
        if toggle {
            h.input(Input::OpenActivity(id("T1"), true));
        } else {
            h.input(Input::Move(h.blob(&CARD).contour.center));
            h.input(Input::Move(outside));
            assert_eq!(
                h.stage.collapse_deadline(),
                Some(h.now + Duration::from_millis(450))
            );
            h.ticks(80);
        }
        assert!(h.stage.arbiter().decision().expanded.is_none());
        h.ticks(500);
        assert!(h.stage.arbiter().decision().dock.is_empty());
    }
}

#[test]
fn shortcut_ignores_stationary_move_messages_when_content_resizes() {
    use island_core::activity::ExpandedSize;
    let mut h = Host::new(false);
    let mut activity = snapshot("live", 1);
    activity.views.expanded.size = ExpandedSize::Xl;
    h.upsert(activity.clone());
    h.ticks(180);
    let point = Point::new(h.center(Anchor::Dock).x, viewport().work.y + 220.);
    h.stage.sample_pointer(Some(point), h.now);
    h.input(Input::OpenActivity(id("live"), true));
    h.ticks(180);
    assert!(h.stage.keeps_user_expansion(point));
    // 输入区盖住静止指针，Windows 也可能补发同坐标移动。
    h.input(Input::Move(point));
    activity.views.expanded.size = ExpandedSize::S;
    h.upsert(activity);
    h.ticks(180);
    assert!(!h.stage.keeps_user_expansion(point));
    assert_eq!(
        h.stage.presentation(&id("live")),
        Some(Presentation::Expanded)
    );
}

pub(super) fn open_queued(activity: ActivitySnapshot) -> Host {
    let mut h = Host::new(false);
    for i in 1..=4 {
        let name = format!("item{i}");
        h.input(restore(id(&name), Placement::clamped(i as f32 / 6., 0.5)));
        h.upsert(snapshot(&name, 1));
    }
    let target = activity.id.clone();
    h.input(restore(target.clone(), Placement::clamped(5. / 6., 0.5)));
    h.upsert(activity);
    assert_eq!(h.detached().count(), 4);
    h.input(Input::Move(Point::new(25., 900.)));
    h.input(Input::OpenActivity(target, true));
    h
}

#[test]
fn shortcut_keeps_a_queued_detached_activity_open_after_restore() {
    let mut h = open_queued(snapshot("item5", 1));
    h.ticks(500);
    assert_eq!(h.detached().count(), 5);
    assert_eq!(
        h.stage.presentation(&id("item5")),
        Some(Presentation::Expanded)
    );
    assert_eq!(h.stage.next_deadline(), None);
}

#[test]
fn shortcut_respects_hidden_off_retirement_and_prominent_alerts() {
    let mut h = Host::new(true);
    let mut p = policy();
    p.channels.insert(
        "urgent".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Prominent,
            enabled: true,
        },
    );
    p.channels.insert(
        "off".into(),
        ChannelPolicy::Activity {
            resident: Residency::Off,
        },
    );
    h.input(Input::Configure("test".into(), p));
    let mut off = snapshot("off", 5);
    off.channel = "off".into();
    h.upsert(off);
    h.upsert(timer(1));
    h.input(Input::AutoHideDock(true));
    h.ticks(600);
    for name in ["off", "missing"] {
        h.input(Input::OpenActivity(id(name), true));
        assert!(h.stage.arbiter().decision().expanded.is_none());
    }
    h.input(Input::OpenActivity(id("T1"), true));
    assert_eq!(
        h.stage.presentation(&id("T1")),
        Some(Presentation::Expanded)
    );
    h.input(Input::Hidden(true));
    h.input(Input::OpenActivity(id("T1"), true));
    assert!(h.stage.arbiter().decision().expanded.is_none());
    h.input(Input::Hidden(false));
    h.input(alert("urgent", "urgent"));
    h.input(Input::OpenActivity(id("T1"), true));
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Alert(id("urgent")))
    );
    h.input(Input::Reload("test".into()));
    h.input(Input::OpenActivity(id("T1"), true));
    assert!(h.stage.arbiter().decision().expanded.is_none());
}

#[test]
fn side_rows_stay_horizontal_and_open_toward_the_work_area() {
    use island_core::DockPosition;
    for pos in [DockPosition::LeftCenter, DockPosition::RightCenter] {
        let mut h = timers(9, false);
        h.input(Input::DockPosition(pos));
        h.ticks(180);
        let dock = h.blob(&DOCK).contour.rect();
        let first = open(&mut h);
        near(first.height, 34.);
        if pos == DockPosition::LeftCenter {
            near(first.x, dock.right() + 6.);
        } else {
            near(first.right(), dock.x - 6.);
        }
        let next = h.blob(&BlobId::Anchor(Anchor::More(1))).contour.rect();
        near(next.bottom(), first.y - 6.);
        h.click(first.midpoint());
        h.ticks(180);
        assert!(!h.stage.more_open());
        assert_eq!(
            h.stage.presentation(&id("T2")),
            Some(Presentation::Expanded)
        );
    }
}

#[test]
fn more_keeps_the_dock_and_connects_only_real_compact_neighbors() {
    for (n, reduced) in [(2, false), (5, true), (7, false), (20, false), (20, true)] {
        let mut h = timers(n, reduced);
        let dots = entry(&h);
        let dock = h.blob(&DOCK).contour.rect();
        near(dock.right() - dots.right(), 4.);
        near(dots.x, h.segment("T1").rect.right() + 4.);
        near(dots.width, 26.);
        let first = open(&mut h);
        assert_eq!(dock, h.blob(&DOCK).contour.rect());
        assert_eq!(dots, entry(&h));
        let count = (n - 1).min(6);
        assert_eq!(h.stage.frame().blobs.len(), usize::from(count) + 1);
        assert_eq!(h.stage.frame().clusters.len(), 1);
        let edges = h.stage.frame().clusters[0].couplings();
        assert_eq!(edges.len(), if reduced { 0 } else { usize::from(count) });
        for i in 0..count {
            let owner = format!("T{}", i + 2);
            let row = h.blob(&BlobId::Anchor(Anchor::More(i)));
            let r = row.contour.rect();
            assert_eq!(h.anchor(&owner), Anchor::More(i));
            near(r.width, 168.);
            near(r.height, 34.);
            near(r.midpoint().x, dots.midpoint().x);
            near(r.y, dock.bottom() + 6. + 40. * f32::from(i));
            assert_eq!(
                h.stage.presentation(&id(&owner)),
                Some(Presentation::Compact)
            );
            let mut ink = vec![];
            h.stage.draw_commands(|cmd| {
                if *cmd.blob == row.id
                    && let Paint::Text(run) = cmd.paint
                {
                    assert_eq!(cmd.owner, &Owner::Activity(id(&owner)));
                    ink.push(run.text.content.to_string());
                }
            });
            assert_eq!(ink, [owner.as_str(), "25:00"]);
            let bridge = Point::new(r.midpoint().x, r.y - 3.);
            assert_eq!(h.stage.frame().hit(bridge).is_none(), reduced);
            if !reduced {
                let edge = edges[usize::from(i)];
                assert_eq!((edge.a, edge.b), (i, i + 1));
                near(edge.k, 20.);
            }
        }
        assert!(h.stage.is_settled() && h.stage.next_deadline().is_none());
        assert_eq!(h.ticks(144 * 4), 0);
        h.click(first.midpoint());
        assert!(!h.stage.more_open());
        assert_eq!(
            h.stage.presentation(&id("T2")),
            Some(Presentation::Expanded)
        );
        assert_eq!(
            h.stage.arbiter().decision().dock,
            [Owner::Activity(id("T2"))]
        );
        assert!(h.stage.drain_events().next().is_none());
    }
}

#[test]
fn mixed_width_rows_bridge_and_scroll_up_from_both_bottom_corners() {
    use island_core::{DockPosition::*, view::Width};
    for position in [BottomLeft, BottomRight] {
        let mut h = timers(20, false);
        h.input(Input::DockPosition(position));
        for n in [1, 2] {
            let mut a = timer(n);
            let mut icon = View::symbol_with("Clock", Some(10.), None);
            icon.common.frame.width = Width::Fit;
            a.views.compact_leading = Some(icon);
            a.views.compact_trailing = None;
            h.upsert(a);
        }
        h.ticks(180);
        let dots = entry(&h).midpoint();
        let first = open(&mut h);
        near(first.width, 34.);
        let mut previous = h.blob(&DOCK).contour;
        for i in 0..6 {
            let current = h.blob(&BlobId::Anchor(Anchor::More(i))).contour;
            near(current.rect().bottom(), previous.rect().y - 6.);
            near(contour_gap(previous, current), 6.);
            let bridge = Point::new(dots.x, previous.rect().y - 3.);
            assert!(h.stage.frame().hit(bridge).is_some());
            previous = current;
        }
        if position == BottomRight {
            near(first.right(), viewport().work.right() - 8.);
        }
        h.input(Input::Wheel {
            point: first.midpoint(),
            delta: 120,
        });
        h.ticks(180);
        assert_eq!(h.anchor("T3"), Anchor::More(0));
        h.input(Input::BeginNavigation);
        h.input(Input::Key(NavigationKey::Up));
        h.input(Input::Key(NavigationKey::PageUp));
        assert_eq!(h.anchor("T10"), Anchor::More(5));
    }
}

#[test]
fn scroll_is_bounded_and_partial_detents_are_throttled_without_rotating_the_dock() {
    let mut h = timers(20, false);
    let point = open(&mut h).midpoint();
    let wheel = |delta| Input::Wheel { point, delta };
    h.input(wheel(120));
    h.input(wheel(-60));
    h.ticks(24);
    assert_eq!(h.anchor("T2"), Anchor::More(0));
    h.input(wheel(-60));
    h.ticks(10);
    h.input(wheel(-120));
    h.ticks(180);
    assert_eq!(h.anchor("T3"), Anchor::More(0));
    for _ in 0..16 {
        h.input(wheel(-120));
        h.ticks(24);
    }
    h.ticks(180);
    assert_eq!(h.anchor("T20"), Anchor::More(5));
    assert_eq!(h.stage.presentation(&id("T2")), None);
    assert_eq!(
        h.stage.arbiter().decision().dock,
        [Owner::Activity(id("T1"))]
    );
    h.input(wheel(120));
    assert_eq!(h.anchor("T14"), Anchor::More(0));
    h.click(entry(&h).midpoint());
    assert!(!h.stage.more_open());
}

#[test]
fn keyboard_can_reach_the_last_hidden_member_in_a_short_work_area() {
    let mut h = timers(20, false);
    let work = Rect::new(20., 0., 232., 138.);
    h.input(Input::Viewport(Viewport {
        monitor: work,
        work,
    }));
    h.ticks(180);
    for key in [NavigationKey::Tab, NavigationKey::Enter] {
        if !h.stage.navigating() {
            h.input(Input::BeginNavigation);
        }
        h.input(Input::Key(key));
    }
    h.ticks(180);
    assert!(h.stage.more_open() && !h.stage.needs_escape());
    assert_eq!(h.stage.frame().blobs.len(), 3);
    let last = h.blob(&BlobId::Anchor(Anchor::More(1))).contour.rect();
    assert!(last.x >= work.x + 8. && last.right() <= work.right() - 8.);
    assert!(last.bottom() <= work.bottom() - 8.);
    h.input(Input::Key(NavigationKey::Down));
    h.input(Input::Key(NavigationKey::PageDown));
    assert_eq!(h.anchor("T5"), Anchor::More(1));
    h.input(Input::Key(NavigationKey::PageUp));
    h.input(Input::Key(NavigationKey::Up));
    h.input(Input::Key(NavigationKey::BackTab));
    assert_eq!(h.anchor("T20"), Anchor::More(1));
    h.ticks(180);
    h.input(Input::Key(NavigationKey::Space));
    assert!(!h.stage.more_open());
    assert_eq!(
        h.stage.presentation(&id("T20")),
        Some(Presentation::Expanded)
    );
    h.input(Input::Key(NavigationKey::Escape));
    assert!(!h.stage.navigating());
}

fn open_with_play(h: &mut Host) -> Rect {
    let mut a = timer(3);
    a.views.compact_trailing = Some(View::button(View::symbol("Play")).key("play"));
    h.upsert(a);
    open(h)
}

fn play_button(h: &Host) -> Option<Point> {
    let mut point = None;
    h.stage.draw_commands(|c| {
        if c.owner == &Owner::Activity(id("T3")) && matches!(c.paint, Paint::Button(_)) {
            point = Some(c.rect.midpoint());
        }
    });
    point
}

#[test]
fn a_moving_button_cannot_activate_the_new_owner_of_its_old_row() {
    for reduced in [false, true] {
        let mut h = timers(10, reduced);
        let first = open_with_play(&mut h);
        let old = play_button(&h).unwrap();
        h.input(Input::Wheel {
            point: first.midpoint(),
            delta: -120,
        });
        h.click(old);
        for _ in 0..6 {
            h.tick();
            if let Some(point) = play_button(&h) {
                h.click(point);
            }
        }
        assert!(h.stage.more_open() && h.stage.drain_events().next().is_none());
        h.ticks(180);
        let now = play_button(&h).unwrap();
        assert!(now.y < old.y);
        h.click(now);
        assert!(
            matches!(h.stage.drain_events().next(), Some(StageEvent::Click {
            owner: Owner::Activity(target), ..
        }) if target == id("T3"))
        );
    }
}

#[test]
fn row_buttons_menu_and_drag_target_the_real_activity_and_never_persist_the_list() {
    let mut h = timers(4, false);
    open_with_play(&mut h);
    h.click(play_button(&h).unwrap());
    assert!(
        matches!(h.stage.drain_events().next(), Some(StageEvent::Click {
        owner: Owner::Activity(target), ..
    }) if target == id("T3"))
    );
    let p = h.segment_center("T2");
    h.input(Input::Down(p, Gesture::Right));
    h.input(Input::Up(p));
    assert!(
        h.stage.menu_open()
            && h.stage
                .menu()
                .unwrap()
                .labels
                .iter()
                .any(|s| s.as_ref() == "设为常驻")
    );
    h.input(Input::Key(NavigationKey::Escape));
    assert!(h.stage.more_open() && h.stage.drain_events().next().is_none());
    let to = Point::new(420., 360.);
    h.begin_drag(Anchor::More(0), to);
    assert!(!h.stage.more_open());
    h.ticks(180);
    h.input(Input::Up(to));
    assert!(matches!(h.anchor("T2"), Anchor::Detached(_)));
    assert!(
        matches!(h.stage.drain_events().next(), Some(StageEvent::Placements(v))
        if v.len() == 1 && v[0].members == [id("T2")])
    );
    h.ticks(180);
    open(&mut h);
    assert_eq!(h.anchor("T3"), Anchor::More(0));
    assert!(matches!(h.anchor("T2"), Anchor::Detached(_)));
}

#[test]
fn opening_from_a_row_respects_the_compact_page_mapping() {
    let mut h = timers(2, false);
    let mut a = timer(2);
    a.views.compact_leading = Some(View::symbol("Clock").key("dial"));
    let mut pager = View::pager(vec![
        View::text("first", TextStyle::Label).key("first"),
        View::text("second", TextStyle::Label).key("second"),
    ]);
    let island_core::view::ViewKind::Pager { open_from, .. } = &mut pager.kind else {
        unreachable!()
    };
    std::sync::Arc::make_mut(open_from).insert("dial".into(), "second".into());
    a.views.expanded.bottom = Some(pager.key("pages"));
    h.upsert(a);
    let row = open(&mut h);
    h.click(Point::new(row.x + 18., row.midpoint().y));
    h.ticks(180);
    let mut page = None;
    h.stage.draw_commands(|c| {
        if matches!(c.paint, Paint::PageIndicator { .. }) {
            page = c.progress;
        }
    });
    assert_eq!(page, Some(1.));
}

#[test]
fn cancel_and_external_capture_loss_end_the_whole_gesture() {
    for cancel in [
        Input::OutsideDown,
        Input::CaptureLost,
        Input::CancelInteraction,
        Input::Key(NavigationKey::Escape),
        Input::Hidden(true),
    ] {
        let mut h = timers(6, true);
        let p = open(&mut h).midpoint();
        h.input(left_down(p));
        assert!(h.stage.pointer_captured());
        h.input(cancel);
        assert!(!h.stage.more_open() && !h.stage.pointer_captured());
        h.input(Input::Up(p));
        if h.stage.concealed() {
            h.input(Input::Hidden(false));
            assert!(h.stage.arbiter().decision().dock.is_empty());
        } else {
            assert_eq!(h.stage.presentation(&id("T1")), Some(Presentation::Compact));
        }
        assert!(h.stage.drain_events().next().is_none());
    }
}

#[test]
fn threshold_cancels_only_the_click_and_the_body_can_still_expand_or_tear_out() {
    let mut h = timers(2, false);
    let p = entry(&h).midpoint();
    h.input(left_down(p));
    h.input(Input::Up(Point::new(p.x + 4., p.y)));
    assert!(!h.stage.more_open() && !h.stage.pointer_captured());
    h.input(left_down(p));
    h.input(Input::Up(Point::new(p.x + 3.99, p.y)));
    h.ticks(180);
    assert!(h.stage.more_open());
    h.click(h.segment_center("T1"));
    assert_eq!(
        h.stage.presentation(&id("T1")),
        Some(Presentation::Expanded)
    );
    assert_eq!(h.stage.segments(&DOCK).count(), 1);
    h.input(Input::OutsideDown);
    h.ticks(180);
    open(&mut h);
    h.input(left_down(h.segment_center("T1")));
    let to = Point::new(420., 360.);
    h.input(Input::Move(to));
    assert!(!h.stage.more_open() && h.stage.capturing());
    h.ticks(180);
    h.input(Input::Up(to));
    assert!(matches!(h.anchor("T1"), Anchor::Detached(_)));
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    assert_eq!(h.stage.presentation(&id("T2")), Some(Presentation::Compact));
    assert_eq!(h.stage.segments(&DOCK).count(), 1);
}

#[test]
fn leaving_the_last_row_starts_one_collapse_then_a_new_return_delay() {
    let mut h = timers(20, true);
    open(&mut h);
    let start = entry(&h).midpoint();
    let last = h.blob(&BlobId::Anchor(Anchor::More(5))).contour.rect();
    for i in 1..=60 {
        let t = i as f32 / 60.;
        let p = Point::new(
            start.x + t * 65.,
            start.y + t * (last.midpoint().y - start.y),
        );
        h.stage.sample_pointer(Some(p), h.now);
        h.ticks(3);
        assert!(h.stage.more_open() && h.stage.collapse_deadline().is_none());
    }
    let inside = Point::new(last.midpoint().x, last.bottom() + 11.99);
    let outside = Point::new(inside.x, last.bottom() + 12.01);
    assert!(h.stage.keeps_user_expansion(inside));
    assert!(!h.stage.keeps_user_expansion(outside));
    h.stage.sample_pointer(Some(outside), h.now);
    let deadline = h.now + Duration::from_millis(450);
    assert_eq!(h.stage.collapse_deadline(), Some(deadline));
    assert!(h.stage.arbiter().next_deadline().is_none());
    h.now = deadline;
    h.stage.sample_pointer(Some(inside), h.now);
    assert!(h.stage.more_open() && h.stage.collapse_deadline().is_none());
    h.stage.sample_pointer(None, h.now);
    h.now += Duration::from_millis(450);
    h.stage.expire(h.now);
    assert!(!h.stage.more_open());
    assert_eq!(
        h.stage.arbiter().next_deadline(),
        Some(h.now + ON_DEMAND_LEAVE_DELAY)
    );
    h.input(Input::Move(entry(&h).midpoint()));
    h.ticks(144 * 4);
    assert_eq!(h.stage.presentation(&id("T1")), Some(Presentation::Compact));
    h.input(Input::Leave);
    h.now += ON_DEMAND_LEAVE_DELAY;
    h.stage.expire(h.now);
    assert!(h.stage.arbiter().decision().dock.is_empty());
}

#[test]
fn reordering_ending_or_scrolling_cancels_an_old_row_press() {
    let mut h = timers(8, false);
    let p = open(&mut h).midpoint();
    h.input(left_down(p));
    let mut newest = timer(6);
    newest.priority = timer(2).priority;
    h.upsert(newest);
    assert!(h.stage.more_open() && !h.stage.pointer_captured());
    h.input(Input::Up(p));
    h.input(left_down(p));
    h.input(Input::Wheel {
        point: p,
        delta: -120,
    });
    h.input(Input::Up(p));
    h.ticks(180);
    assert!(h.stage.more_open() && !h.stage.pointer_captured());
    h.input(left_down(p));
    h.input(Input::Command(HostCommand::End(id("T2"))));
    assert!(!h.stage.pointer_captured());
    h.input(Input::Up(h.segment_center("T1")));
    assert_eq!(h.stage.presentation(&id("T1")), Some(Presentation::Compact));
    assert!(h.stage.drain_events().next().is_none());
    h.input(Input::Command(HostCommand::End(id("T1"))));
    assert!(!h.stage.more_open());
    assert!(h.stage.arbiter().decision().dock.is_empty());
}

#[test]
fn replacing_a_user_expansion_or_being_preempted_does_not_restore_the_previous_owner() {
    let mut h = timers(6, false);
    let mut policy = policy();
    policy.channels.insert(
        "urgent".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Prominent,
            enabled: true,
        },
    );
    h.input(Input::Configure("test".into(), policy));
    h.upsert(snapshot("resident", 0));
    h.ticks(180);
    h.click(h.segment_center("resident"));
    h.ticks(180);
    assert_eq!(
        h.stage.presentation(&id("resident")),
        Some(Presentation::Expanded)
    );
    let card = open(&mut h);
    assert_eq!(
        h.stage.presentation(&id("resident")),
        Some(Presentation::Compact)
    );
    h.input(Input::Key(NavigationKey::Escape));
    assert!(h.stage.arbiter().decision().expanded.is_none());
    for start in [card.midpoint(), Point::new(card.midpoint().x, card.y + 74.)] {
        h.ticks(180);
        open(&mut h);
        h.input(left_down(start));
        assert!(h.stage.pointer_captured());
        h.input(alert("incoming", "urgent"));
        assert!(!h.stage.pointer_captured() && !h.stage.more_open());
        h.input(Input::Up(card.midpoint()));
        assert_eq!(
            h.stage.arbiter().decision().expanded,
            Some(Owner::Alert(id("incoming")))
        );
        h.input(Input::Command(HostCommand::Dismiss(id("incoming"))));
        assert!(h.stage.arbiter().decision().expanded.is_none());
        assert_eq!(h.stage.presentation(&id("T1")), Some(Presentation::Compact));
        h.input(Input::Move(entry(&h).midpoint()));
    }
}

#[test]
fn banners_keep_their_original_stay_and_ttl_while_the_user_is_browsing() {
    let mut h = timers(5, true);
    h.input(alert("first", "alert"));
    h.ticks(144);
    let remaining = h.stage.arbiter().next_deadline().unwrap() - h.now;
    open(&mut h);
    let Input::Command(HostCommand::Alert(mut later)) = alert("later", "alert") else {
        unreachable!()
    };
    later.ttl = Duration::from_secs(1);
    h.input(Input::Command(HostCommand::Alert(later)));
    h.ticks(180);
    assert!(h.stage.more_open());
    assert_eq!(
        h.stage.drain_events().collect::<Vec<_>>(),
        [StageEvent::AlertEnded(
            id("later"),
            0,
            AlertEndReason::Expired
        )]
    );
    h.input(Input::OutsideDown);
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Alert(id("first")))
    );
    assert_eq!(h.stage.arbiter().next_deadline(), Some(h.now + remaining));
}
