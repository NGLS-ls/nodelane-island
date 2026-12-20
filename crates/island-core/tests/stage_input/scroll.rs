use super::*;
use island_core::{activity::ExpandedSize, stage::NavigationKey, view::ViewKind};
use std::sync::Arc;

fn article(key: &str, content: &str) -> ActivitySnapshot {
    let mut a = snapshot("reader", 1);
    a.views.expanded.size = ExpandedSize::Xl;
    a.views.expanded.bottom = Some(
        View::new(ViewKind::ScrollText {
            content: content.into(),
            style: TextStyle::Label,
            color: None,
            generation: 1,
        })
        .key(key),
    );
    a
}

fn open(reduced: bool, text: &str) -> Host {
    let mut h = Host::new(reduced);
    h.upsert(article("one", text));
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    h
}

fn body(h: &Host) -> (Rect, f32, Arc<[usize]>) {
    let mut out = None;
    h.stage.draw_commands(|c| {
        if let Paint::ScrollText(run) = c.paint
            && c.interactive
        {
            near(c.layout_size.width + 8., c.rect.width);
            out = Some((c.rect, c.scroll_y, run.lines.clone()));
        }
    });
    out.expect("visible text viewport")
}

#[test]
fn editor_requires_activation_and_only_holds_its_own_document() {
    let note = |key: &str, text: &str| {
        let mut a = article(key, text);
        a.views.expanded.bottom.as_mut().unwrap().kind = ViewKind::TextEditor {
            content: text.into(),
            placeholder: "写点什么".into(),
            options: Default::default(),
            generation: 1,
        };
        a
    };
    let mut h = Host::new(false);
    let mut dim = note("one", "");
    dim.views.expanded.bottom.as_mut().unwrap().common.opacity = 0.3;
    h.upsert(dim);
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    assert!(!h.stage.navigating());
    let rect = body(&h).0;
    let point = rect.midpoint();
    // 编辑框有点击热区，但没有按钮悬停反馈。
    let away = Point::new(point.x, rect.y - 10.);
    h.input(Input::Move(away));
    h.ticks(180);
    for p in [point, away] {
        h.input(Input::Move(p));
        assert_eq!(h.ticks(180), 0);
    }
    h.click(point);
    let (cmd, at) = h.stage.editor_view().unwrap();
    assert_eq!(at, Some(point));
    assert!(
        matches!(cmd.paint, Paint::ScrollText(run) if run.editor.as_ref().unwrap().0.is_empty() && &*run.content == "写点什么")
    );
    h.input(Input::Leave);
    h.upsert(note("one", "外部刷新"));
    assert!(h.stage.editing(), "提高目标透明度不能中断同一篇草稿");
    h.ticks(180);
    assert!(h.stage.editing());
    assert!(h.stage.next_deadline().is_none());
    h.upsert(note("two", "另一篇"));
    assert!(!h.stage.editing());
    h.input(Input::BeginNavigation);
    h.ticks(180);
    let focus = h.stage.focus_ring().unwrap();
    assert!(focus.contour.rect().contains(point.x, point.y));
    assert_eq!(
        h.stage.focused_button().unwrap().accessible_name.as_deref(),
        Some("编辑正文")
    );
    h.input(Input::Key(NavigationKey::Enter));
    assert!(h.stage.focus_ring().is_none());
    assert!(h.stage.editor_view().unwrap().1.is_none());
    h.input(Input::Reload("test".into()));
    assert!(!h.stage.editing());
    h.click(point);
    assert!(!h.stage.editing());
    assert!(h.stage.drain_events().next().is_none());
    h.upsert(note("two", "新代接管"));
    h.ticks(30);
    h.click(point);
    assert!(h.stage.editing());
    h.input(Input::OutsideDown);
    assert!(!h.stage.navigating());
    assert!(h.stage.arbiter().decision().expanded.is_none());
}

#[test]
fn editor_single_line_never_scrolls_vertically_even_with_an_oversized_font() {
    use island_core::view::{EditorOptions, ScrollStyle};
    let mut a = article("line", "标题");
    a.views.expanded.size = ExpandedSize::M;
    a.views.expanded.bottom.as_mut().unwrap().kind = ViewKind::TextEditor {
        content: "标题".into(),
        placeholder: "输入".into(),
        options: Arc::new(EditorOptions {
            style: ScrollStyle {
                size: 48.,
                multiline: false,
                ..TextStyle::Subtitle.into()
            },
            ..Default::default()
        }),
        generation: 1,
    };
    let mut h = Host::new(true);
    h.upsert(a);
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    let rect = body(&h).0;
    assert!(rect.height < 48.);
    h.input(Input::Wheel {
        point: rect.midpoint(),
        delta: -120,
    });
    h.ticks(10);
    near(body(&h).1, 0.);
}

#[test]
fn editor_autofocus_requires_a_fresh_explicit_expansion_of_the_same_document() {
    use island_core::view::EditorOptions;
    let note = |key: &str| {
        let mut a = article(key, "");
        a.views.expanded.bottom.as_mut().unwrap().kind = ViewKind::TextEditor {
            content: "草稿".into(),
            placeholder: "请输入".into(),
            options: Arc::new(EditorOptions {
                autofocus: true,
                ..Default::default()
            }),
            generation: 1,
        };
        a
    };
    let mut h = Host::new(false);
    h.upsert(note("one"));
    h.input(Input::ExpandOnHover(true));
    h.ticks(180);
    h.input(Input::Move(h.center(Anchor::Dock)));
    h.ticks(180);
    assert!(h.stage.reading_owner().is_some() && !h.stage.editing());
    h.upsert(note("one"));
    h.ticks(90);
    assert!(!h.stage.editing());
    h.input(Input::OutsideDown);
    h.ticks(180);
    h.click(h.center(Anchor::Dock));
    h.upsert(note("two"));
    h.ticks(180);
    assert!(!h.stage.editing(), "不能把一次点击借给换入的文档");
    h.input(Input::OutsideDown);
    h.ticks(180);
    h.input(Input::OpenActivity(id("reader"), true));
    h.ticks(180);
    assert!(h.stage.editing() && h.stage.focus_ring().is_none());
    h.input(Input::OpenActivity(id("reader"), true));
    h.ticks(180);
    assert!(!h.stage.editing() && h.stage.reading_owner().is_none());
    h.input(Input::BeginNavigation);
    h.input(Input::Key(NavigationKey::Enter));
    h.ticks(180);
    assert!(h.stage.editing() && h.stage.focus_ring().is_none());
    h.input(Input::CancelInteraction);
    h.upsert(note("two"));
    h.ticks(180);
    assert!(!h.stage.editing());

    // 排队恢复期间还没有正文轨道；换走再换回也不能沿用原授权。
    for replaced in [false, true] {
        let mut h = super::selector::open_queued(note("one"));
        if replaced {
            h.upsert(note("two"));
            h.upsert(note("one"));
        }
        h.ticks(500);
        assert_eq!(h.stage.editing(), !replaced);
    }
}

#[test]
fn precision_wheel_reaches_both_ends_and_only_scrolls_over_text() {
    let mut h = open(true, &"甲\r\n\n乙\u{2028}".repeat(8));
    let (rect, _, lines) = body(&h);
    assert_eq!(lines.len(), 25);
    assert_eq!(&lines[..4], &[0, 5, 6, 12]);
    let point = rect.midpoint();
    h.input(Input::Wheel {
        point: Point::new(point.x, rect.y - 20.),
        delta: -120,
    });
    near(body(&h).1, 0.);
    let wheel = |delta| Input::Wheel { point, delta };
    for _ in 0..10 {
        h.input(wheel(-12));
    }
    near(body(&h).1, 48.);
    h.input(wheel(-i32::MAX));
    h.tick();
    near(body(&h).1, 25. * 16. - rect.height);
    h.input(wheel(-i32::MAX));
    assert_eq!(h.ticks(12), 0);
    h.input(wheel(i32::MAX));
    near(body(&h).1, 0.);
    assert!(h.stage.drain_events().next().is_none());
    assert_eq!(h.stage.next_deadline(), None);
}

#[test]
fn two_documents_keep_their_own_reading_position_until_close() {
    let text = "很长的正文".repeat(200);
    let mut h = open(true, &text);
    let point = body(&h).0.midpoint();
    h.input(Input::Wheel { point, delta: -600 });
    h.ticks(180);
    let (_, y, lines) = body(&h);
    let original_byte = lines[(y / 16.) as usize];
    let mut refreshed = article("one", &text);
    refreshed.views.expanded.center = Some(View::text("新标题", TextStyle::Title));
    h.upsert(refreshed);
    h.ticks(180);
    assert!(Arc::ptr_eq(&lines, &body(&h).2));
    let previous = Arc::downgrade(&lines);
    drop(lines);
    h.upsert(article("two", ""));
    h.ticks(180);
    h.upsert(article("two", &text));
    h.ticks(180);
    assert!(previous.upgrade().is_none());
    near(body(&h).1, 0.);
    h.input(Input::Wheel { point, delta: -80 });
    h.ticks(180);
    h.upsert(article("one", &text));
    h.ticks(180);
    near(body(&h).1, y);
    h.upsert(article("one", &(text.clone() + "\n追加一段")));
    h.ticks(180);
    near(body(&h).1, y);
    let area = Rect::new(point.x - 180., 0., 360., 800.);
    h.input(Input::Viewport(Viewport {
        monitor: area,
        work: area,
    }));
    h.ticks(180);
    let (_, y, lines) = body(&h);
    let row = (y / 16.) as usize;
    assert!((lines[row]..lines[row + 1]).contains(&original_byte));
    h.upsert(article("two", &text));
    h.ticks(180);
    let weak = Arc::downgrade(&body(&h).2);
    h.input(Input::OutsideDown);
    h.ticks(180);
    assert!(weak.upgrade().is_none());
    h.click(h.center(Anchor::Dock));
    h.ticks(180);
    near(body(&h).1, 0.);
}

#[test]
fn switching_documents_replaces_one_visible_viewport_even_mid_scroll() {
    for reduced in [false, true] {
        let text = "第一篇\n".repeat(24);
        let mut h = open(reduced, &text);
        let point = body(&h).0.midpoint();
        h.input(Input::Wheel { point, delta: -120 });
        h.ticks(5);
        for (key, content, offset) in [("two", "第二篇", 0.), ("one", text.as_str(), 48.)] {
            h.upsert(article(key, content));
            let mut count = 0;
            h.stage.draw_commands(|c| {
                if let Paint::ScrollText(run) = c.paint {
                    count += 1;
                    assert_eq!(&*run.content, content);
                    assert!(c.interactive);
                    near(c.opacity, 1.);
                    near(c.scale, 1.);
                    near(c.scroll_y, offset);
                }
            });
            assert_eq!(count, 1);
            h.tick();
        }
        assert_eq!(h.ticks(12), 0);
    }
}

#[test]
fn navigation_scroll_and_drag_are_interruptible_and_reduced_motion_snaps() {
    let mut h = open(false, &"正文\n".repeat(24));
    let point = body(&h).0.midpoint();
    // 滚轮目标恰好等于随后拖到的位置，起拖也必须立刻接管正在运动的正文。
    h.input(Input::Wheel { point, delta: -120 });
    h.input(left_down(point));
    h.input(Input::Move(Point::new(point.x, point.y - 48.)));
    assert!(h.stage.capturing());
    near(body(&h).1, 48.);
    h.input(Input::CaptureLost);
    assert!(!h.stage.capturing());
    near(body(&h).1, 0.);
    h.input(left_down(point));
    h.input(Input::Up(Point::new(point.x, point.y - 36.)));
    near(body(&h).1, 36.);
    h.input(Input::BeginNavigation);
    h.input(Input::Key(NavigationKey::PageDown));
    h.ticks(6);
    assert!(body(&h).1 > 36. && body(&h).1 < 160.);
    h.input(Input::ReducedMotion(true));
    h.ticks(180);
    near(body(&h).1, 160.);
    h.input(Input::Key(NavigationKey::Up));
    h.tick();
    near(body(&h).1, 144.);
    h.input(Input::Key(NavigationKey::PageUp));
    h.tick();
    near(body(&h).1, 20.);
    assert_eq!(h.ticks(180), 0);
}

#[test]
fn transient_scroll_is_local_and_escape_releases_layout_and_capture() {
    let mut h = Host::new(false);
    let mut child = Host::new(true);
    let origin = Point::new(240., 400.);
    let mut a = Box::new(article("one", &"正文\n".repeat(24)));
    a.views.expanded.background = Some(super::progress::scrolling(false, 900).key("one"));
    h.input(Input::Command(HostCommand::Transient(a.clone())));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    child.click(child.center(Anchor::Dock));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    let point = body(&child).0.midpoint();
    child.input(Input::Wheel { point, delta: -60 });
    child.ticks(180);
    near(body(&child).1, 24.);
    assert!(child.stage.has_background(&BlobId::Expanded(Anchor::Dock)));
    assert_eq!(child.ticks(12), 12);
    h.input(Input::ReducedMotion(true));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(12);
    assert_eq!(child.ticks(12), 0);
    h.input(Input::Command(HostCommand::UpdateTransient(a)));
    assert!(transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    near(body(&child).1, 24.);
    let weak = Arc::downgrade(&body(&child).2);
    child.input(left_down(point));
    child.input(Input::Move(Point::new(point.x, point.y - 30.)));
    child.input(Input::Key(NavigationKey::Escape));
    assert!(!transient::sync(&mut h, &mut child, origin));
    child.ticks(180);
    assert!(!child.stage.pointer_captured());
    assert!(weak.upgrade().is_none());
    assert!(child.stage.frame().blobs.is_empty());
}
