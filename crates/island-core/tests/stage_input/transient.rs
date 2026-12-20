use super::*;
use island_core::{activity::ExpandedSize, stage::NavigationKey};

fn publish(h: &mut Host, name: &str) {
    let mut a = snapshot(name, 1);
    a.views.compact_leading = Some(View::text("译", TextStyle::Label).key("label"));
    a.views.expanded.center = Some(View::text("译", TextStyle::Title).key("label"));
    a.views.expanded.size = ExpandedSize::Xl;
    h.input(Input::Command(HostCommand::Transient(Box::new(a))));
}

pub(super) fn sync(h: &mut Host, child: &mut Host, point: Point) -> bool {
    h.now = h.now.max(child.now);
    child.now = h.now;
    h.stage.sync_transient(&mut child.stage, point, h.now)
}

#[test]
fn pins_the_capsule_and_expansion_on_the_same_side_without_moving_the_dock() {
    let work = viewport().work;
    for reduced in [false, true] {
        for point in [
            Point::new(work.x, work.y),
            Point::new(work.right(), work.bottom()),
            Point::new(850., 900.),
            Point::new(600., 400.),
        ] {
            let mut h = Host::new(reduced);
            h.upsert(snapshot("main", 0));
            h.ticks(180);
            let dock = h.center(Anchor::Dock);
            let mut child = Host::new(!reduced);
            publish(&mut h, "a");
            assert!(sync(&mut h, &mut child, point));
            assert!(child.stage.needs_escape() && !h.stage.needs_escape());
            assert_eq!(h.stage.presentation(&id("a")), None);
            child.ticks(180);
            let chip = child.blob(&BlobId::Anchor(Anchor::Dock)).contour.rect();
            assert!((34. ..100.).contains(&chip.width));
            assert!(!chip.contains(point.x, point.y));
            assert_eq!(child.ticks(10), 0);
            child.click(chip.midpoint());
            assert!(sync(&mut h, &mut child, point));
            child.input(Input::Leave);
            let mut layers = 2;
            for _ in 0..180 {
                child.tick();
                let count = child.stage.frame().blobs.len();
                assert!(count <= layers, "淡出的胶囊不能再次成为绘制层");
                layers = count;
            }
            assert!(sync(&mut h, &mut child, point));
            assert!(
                h.stage
                    .drain_events()
                    .eq([StageEvent::TransientExpanded(id("a"))])
            );
            let card = child.blob(&BlobId::Expanded(Anchor::Dock)).contour.rect();
            near(card.height, 260.);
            if point.y < chip.y {
                near(chip.y, card.y);
            } else {
                near(chip.bottom(), card.bottom());
            }
            for rect in [chip, card] {
                assert!(rect.x >= work.x + 8. && rect.right() <= work.right() - 8.);
                assert!(rect.y >= work.y + 8. && rect.bottom() <= work.bottom() - 8.);
            }
            assert_eq!(h.center(Anchor::Dock), dock);
            assert_eq!(child.stage.next_deadline(), None);
            assert_eq!(child.ticks(10), 0);
            child.input(Input::Key(NavigationKey::Escape));
            assert!(!sync(&mut h, &mut child, point));
            assert!(
                h.stage
                    .drain_events()
                    .eq([StageEvent::TransientEnded(id("a"))])
            );
            child.ticks(180);
            assert!(child.stage.frame().blobs.is_empty());
            assert_eq!(child.ticks(10), 0);
        }
    }
}

#[test]
fn reduced_expansion_keeps_new_labels_and_actions_inside_the_moving_contour() {
    const CARD: BlobId = BlobId::Expanded(Anchor::Dock);
    let work = viewport().work;
    let bottom = Point::new(work.right(), work.bottom());
    for (point, close_at) in [
        (work.midpoint(), 1),
        (Point::new(work.right(), work.y), 2),
        (bottom, 3),
        (Point::new(work.x, work.y), 6),
        (bottom, 32),
    ] {
        let (mut h, mut child) = (Host::new(true), Host::new(false));
        let mut a = snapshot("a", 1);
        a.views.compact_leading = Some(View::text("译", TextStyle::Label).key("mark"));
        a.views.expanded.size = ExpandedSize::S;
        a.views.expanded.leading = Some(View::text("译", TextStyle::Title).key("mark"));
        a.views.expanded.trailing = Some(View::button(View::symbol("Copy")));
        h.input(Input::Command(HostCommand::Transient(Box::new(a.clone()))));
        assert!(sync(&mut h, &mut child, point));
        child.ticks(140);
        let chip = child.blob(&BlobId::Anchor(Anchor::Dock)).contour.rect();
        child.click(chip.midpoint());
        assert!(sync(&mut h, &mut child, point));
        let mut shown = std::collections::HashMap::new();
        for frame in 1..=close_at {
            if frame == 3 && point == bottom {
                a.views.expanded.size = ExpandedSize::Xl;
                let update = HostCommand::UpdateTransient(Box::new(a.clone()));
                h.input(Input::Command(update));
                assert!(sync(&mut h, &mut child, point));
            }
            child.now += Duration::from_millis(16);
            child.stage.advance(0.016, child.now);
            let contour = child.blob(&CARD).contour;
            let card = contour.rect().outset(0.01);
            assert!(card.contains(chip.x, chip.y) && card.contains(chip.right(), chip.bottom()));
            child.stage.draw_commands(|c| {
                if *c.blob == CARD
                    && (matches!(c.paint, Paint::Text(_) | Paint::Symbol(_))
                        || c.interactive && matches!(c.paint, Paint::Button(_)))
                {
                    for x in [c.rect.x, c.rect.right()] {
                        for y in [c.rect.y, c.rect.bottom()] {
                            assert!(contour.sdf(Point::new(x, y)) <= 0.);
                        }
                    }
                    if frame == close_at {
                        assert!(frame != 32 || c.opacity > 0.99);
                        shown.insert(c.node.clone(), c.rect);
                    }
                }
            });
        }
        if close_at == 32 {
            assert_eq!(shown.len(), 4);
            assert_eq!(child.ticks(10), 0);
        }
        let rest = child.blob(&CARD).contour;
        child.input(if close_at == 1 {
            Input::Key(NavigationKey::Escape)
        } else {
            Input::OutsideDown
        });
        for _ in 0..120 {
            child.tick();
            for card in child.stage.frame().blobs.iter().filter(|b| b.id == CARD) {
                assert_eq!(card.contour, rest);
            }
            child.stage.draw_commands(|c| {
                if *c.blob == CARD && matches!(c.paint, Paint::Text(_) | Paint::Symbol(_)) {
                    assert_eq!(shown.get(c.node), Some(&c.rect));
                }
            });
        }
        assert!(child.stage.frame().blobs.is_empty());
        assert_eq!(child.ticks(10), 0);
    }
}

#[test]
fn a_short_first_view_grows_upwards_in_place_when_the_result_arrives() {
    let (mut h, mut child) = (Host::new(false), Host::new(false));
    let point = Point::new(720., viewport().work.bottom() - 170.);
    let mut a = snapshot("a", 1);
    a.views.expanded.size = ExpandedSize::S;
    h.input(Input::Command(HostCommand::Transient(Box::new(a.clone()))));
    assert!(sync(&mut h, &mut child, point));
    child.ticks(180);
    let chip = child.blob(&BlobId::Anchor(Anchor::Dock)).contour.rect();
    near(chip.bottom(), point.y - 12.);
    child.click(chip.midpoint());
    for tier in [ExpandedSize::S, ExpandedSize::Xl] {
        a.views.expanded.size = tier;
        h.input(Input::Command(HostCommand::UpdateTransient(Box::new(
            a.clone(),
        ))));
        assert!(sync(&mut h, &mut child, point));
        child.ticks(180);
        let card = child.blob(&BlobId::Expanded(Anchor::Dock)).contour.rect();
        near(card.bottom(), chip.bottom());
        near(card.height, tier.dimensions(viewport().monitor.width).1);
    }
}

#[test]
fn only_an_explicit_click_expands_and_latest_actions_are_routed_until_close() {
    let (mut h, mut child) = (Host::new(false), Host::new(false));
    let point = Point::new(300., 300.);
    publish(&mut h, "a");
    assert!(sync(&mut h, &mut child, point));
    child.ticks(180);
    let center = child.center(Anchor::Dock);
    child.input(left_down(center));
    child.input(Input::Move(point));
    child.input(Input::Up(center));
    assert!(!child.stage.capturing());
    assert!(sync(&mut h, &mut child, point));
    assert!(h.stage.drain_events().next().is_none());
    child.click(center);
    child.click(center);
    assert!(sync(&mut h, &mut child, point));
    assert!(
        h.stage
            .drain_events()
            .eq([StageEvent::TransientExpanded(id("a"))])
    );
    let mut a = snapshot("a", 1);
    a.views.expanded.trailing = Some(View::button(View::symbol("Play")).key("action"));
    a.views.expanded.bottom = Some(
        View::new(island_core::view::ViewKind::Canvas(
            island_core::view::Canvas {
                width: 80.,
                height: 24.,
                ops: [island_core::view::CanvasOp::Rect {
                    rect: Rect::new(0., 0., 80., 24.),
                    corner: 0.,
                    color: island_core::view::Color::TEXT_PRIMARY.into(),
                }]
                .into(),
                scroll: None,
                instant: true,
                hover: true,
                generation: 1,
            },
        ))
        .key("chart"),
    );
    let update = Input::Command(HostCommand::UpdateTransient(Box::new(a)));
    h.input(update.clone());
    assert!(sync(&mut h, &mut child, point));
    child.ticks(180);
    let (mut button, mut chart) = (None, None);
    child.stage.draw_commands(|cmd| {
        if cmd.interactive && matches!(cmd.paint, Paint::Button(_)) {
            button = Some(cmd.rect.midpoint());
        }
        if matches!(cmd.paint, Paint::Canvas(_)) {
            chart = Some(cmd.rect);
        }
    });
    let chart = chart.unwrap();
    child.input(Input::Move(chart.midpoint()));
    child.tick();
    assert!(sync(&mut h, &mut child, point));
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(h)]
            if h.owner == Owner::Activity(id("a")) && h.point.is_some()
    ));
    child.input(Input::Leave);
    child.tick();
    assert!(sync(&mut h, &mut child, point));
    assert!(matches!(
        h.stage.drain_events().collect::<Vec<_>>().as_slice(),
        [StageEvent::CanvasHover(h)]
            if h.owner == Owner::Activity(id("a")) && h.point.is_none()
    ));
    child.click(button.unwrap());
    assert!(sync(&mut h, &mut child, point));
    assert!(
        matches!(h.stage.drain_events().next(), Some(StageEvent::Click {owner: Owner::Activity(key), ..}) if key == id("a"))
    );
    h.input(Input::OutsideDown);
    h.input(update);
    assert!(!sync(&mut h, &mut child, point));
    assert!(h.stage.transient().is_none());
    assert!(
        h.stage
            .drain_events()
            .eq([StageEvent::TransientEnded(id("a"))])
    );
}

#[test]
fn replacement_revokes_the_pressed_capsule_and_immediate_dismiss_never_reveals_idle() {
    let mut h = Host::new(false);
    let p = Point::new(840., 500.);
    h.upsert(snapshot("main", 0));
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    let mut old = Host::new(false);
    publish(&mut h, "a");
    assert!(sync(&mut h, &mut old, p));
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Activity(id("main")))
    );
    old.ticks(90);
    let press = old.center(Anchor::Dock);
    old.input(left_down(press));
    publish(&mut h, "b");
    old.input(Input::Up(press));
    assert!(!sync(&mut h, &mut old, p));
    assert_eq!(h.stage.transient(), Some(&id("b")));
    let mut current = Host::new(false);
    assert!(sync(&mut h, &mut current, p));
    h.input(Input::Command(HostCommand::End(id("b"))));
    assert!(!sync(&mut h, &mut current, p));
    assert!(!current.stage.needs_escape());
    current.ticks(180);
    assert!(current.stage.frame().blobs.is_empty());
    assert_eq!(current.ticks(10), 0);
    assert!(
        h.stage
            .drain_events()
            .eq([StageEvent::TransientEnded(id("a"))])
    );
}

#[test]
fn the_single_expansion_queues_banners_and_respects_channel_and_generation_changes() {
    let (mut h, mut child) = (Host::new(false), Host::new(false));
    let point = Point::new(800., 500.);
    publish(&mut h, "a");
    assert!(sync(&mut h, &mut child, point));
    child.ticks(90);
    child.click(child.center(Anchor::Dock));
    assert!(sync(&mut h, &mut child, point));
    h.input(alert("banner", "alert"));
    h.input(Input::OpenActivity(id("missing"), true));
    assert_eq!(h.stage.transient(), Some(&id("a")));
    assert!(h.stage.arbiter().decision().expanded.is_none());
    h.input(Input::OutsideDown);
    assert_eq!(
        h.stage.arbiter().decision().expanded,
        Some(Owner::Alert(id("banner")))
    );
    publish(&mut h, "b");
    let mut policy = PluginPolicy::default();
    policy.channels.insert(
        "urgent".into(),
        ChannelPolicy::Alert {
            level: InterruptionLevel::Prominent,
            enabled: true,
        },
    );
    h.input(Input::Configure("test".into(), policy.clone()));
    h.input(alert("urgent", "urgent"));
    assert!(h.stage.transient().is_none());
    publish(&mut h, "blocked");
    h.input(Input::Command(HostCommand::Dismiss(id("urgent"))));
    publish(&mut h, "c");
    h.input(Input::Reload("test".into()));
    assert!(h.stage.transient().is_none());
    publish(&mut h, "d");
    h.input(Input::Unload("test".into()));
    assert!(h.stage.transient().is_none());
    publish(&mut h, "e");
    policy.overrides.insert(
        "default".into(),
        ChannelOverride {
            resident: Some(Residency::Off),
            ..Default::default()
        },
    );
    h.input(Input::Configure("test".into(), policy));
    publish(&mut h, "off");
    assert!(h.stage.transient().is_none());
    assert!(
        h.stage
            .drain_events()
            .filter_map(|e| match e {
                StageEvent::TransientEnded(key) => Some(key),
                _ => None,
            })
            .eq(["a", "b", "blocked", "e", "off"].map(id))
    );
}
