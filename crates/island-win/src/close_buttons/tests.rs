use super::tabs::{container, tab_close};
use super::*;
use windows::Win32::UI::Accessibility::{
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_TabControlTypeId,
};

#[test]
fn tab_burst_keeps_one_final_scan_unless_a_window_request_supersedes_it() {
    use std::time::Duration;

    let (tx, rx) = mpsc::sync_channel(1);
    // 用零时长模拟持续操作已到采样上限，最后一条通知不能因出队而丢失。
    tx.send(()).unwrap();
    assert!(tabs::settle_tabs(&rx, Duration::ZERO, || true));
    assert!(!tabs::settle_tabs(&rx, Duration::ZERO, || true));

    tx.send(()).unwrap();
    assert!(!tabs::settle_tabs(&rx, Duration::ZERO, || false));
    assert!(rx.try_recv().is_err());
}

#[test]
fn pending_wake_delivers_only_the_latest_matching_generation() {
    let source = Source {
        hwnd: 1,
        pid: 2,
        window: rect(0, 0, 800, 600),
    };
    let mut m = Mailbox::default();
    m.request(vec![source]);
    let old = m.generation;
    m.publish(old, source, vec![rect(10, 0, 30, 20)], || true);
    m.request(vec![source]);
    m.publish(old, source, vec![], || panic!("stale result"));
    assert!(m.ready.is_empty());
    let fresh = vec![rect(30, 0, 50, 20)];
    m.publish(m.generation, source, fresh.clone(), || {
        panic!("duplicate wake")
    });
    assert_eq!(m.take().pop().unwrap().1, fresh);
    m.publish(m.generation, source, vec![], || false);
    assert!(!m.posted);
    m.publish(m.generation, source, vec![], || true);
    m.request(vec![]);
    assert!(m.take().is_empty());
    m.publish(old, source, vec![], || panic!("retired source"));
    assert!(m.ready.is_empty());
}

#[test]
fn reproject_on_scale_change_and_clear_after_loss_once() {
    let monitor = rect(0, 0, 1600, 900);
    let mut d = Display {
        rect: monitor,
        work: monitor,
        scale: 1.,
        hz: 60,
    };
    let mut w = Watcher::default();
    w.owners.push(Owner {
        source: Source {
            hwnd: 1,
            pid: 2,
            window: monitor,
        },
        tabs: vec![rect(20, 4, 44, 28)],
        caption: Some(rect(100, 0, 240, 40)),
    });
    let first = w.snapshot(d, 0., &[]).unwrap();
    assert_eq!(first.len(), 2);
    assert!(w.snapshot(d, 0., &first).is_none());
    d.scale = 2.;
    let scaled = w.snapshot(d, 4800., &first).unwrap();
    assert_eq!(
        scaled,
        [
            Rect::new(4850., 0., 70., 20.),
            Rect::new(4810., 2., 12., 12.)
        ]
    );
    w.owners[0].tabs.clear();
    let last = w.snapshot(d, 4800., &scaled).unwrap();
    assert_eq!(last.len(), 1);
    // 只改变工作区时 Stage 仍有旧快照，最后一个按钮同时消失也要清空。
    d.work.bottom -= 40;
    w.owners[0].caption = None;
    assert_eq!(w.snapshot(d, 4800., &last), Some(vec![]));
    assert!(w.snapshot(d, 4800., &[]).is_none());
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn caption_is_window_relative_and_invalid_dwm_results_do_not_block() {
    let window = rect(-1500, -240, -300, 700);
    assert_eq!(
        caption(window, rect(1050, 8, 1192, 45)),
        Some(rect(-450, -232, -308, -195))
    );
    for bad in [
        RECT::default(),
        rect(10, 0, 9, 10),
        rect(1190, 0, 1210, 40),
        rect(0, 0, i32::MAX, 40),
    ] {
        assert_eq!(caption(window, bad), None);
    }
}

#[test]
fn project_only_the_visible_part_on_the_dock_monitor() {
    let monitor = rect(-1920, -200, 0, 880);
    let d = Display {
        rect: monitor,
        work: rect(-1860, -170, 0, 840),
        scale: 1.5,
        hz: 60,
    };
    assert_eq!(
        project(d, 4800., rect(-150, -215, 9, -155)),
        Some(Rect::new(5980., 0., 100., 30.))
    );
    assert_eq!(project(d, 4800., rect(0, 0, 40, 30)), None);
    assert_eq!(project(d, 4800., rect(-1900, -300, -1860, -200)), None);
}

#[test]
fn reject_non_close_buttons_and_unrelated_content() {
    let tab = rect(100, 8, 300, 44);
    let close = rect(270, 14, 294, 38);
    assert!(tab_close(tab, close, "Close tab"));
    assert!(tab_close(tab, close, "关闭标签页"));
    assert!(!tab_close(tab, close, "Mute tab"));
    assert!(!tab_close(tab, tab, "Close tab"));
    assert!(!tab_close(tab, rect(270, 314, 294, 338), "Close"));
    assert!(!container(UIA_DocumentControlTypeId));
    assert!(!container(UIA_EditControlTypeId));
    assert!(container(UIA_TabControlTypeId));
}

#[test]
fn custom_caption_with_zero_width_reserves_only_the_close_corner() {
    for (width, anchor) in [(1331, 1323), (1377, 1369)] {
        let w = rect(-1600, -10, -1600 + width, 900);
        let r = caption(w, rect(anchor, 0, anchor, 37)).expect("custom close corner");
        assert!(r.left <= w.right - 52 && r.left > w.right - 100);
        assert_eq!(r.right, w.right);
        assert_eq!(r.top, w.top);
        assert!(r.bottom >= w.top + 40);
    }
}

#[test]
fn empty_or_unanchored_caption_does_not_create_an_obstacle() {
    let w = rect(0, 0, 800, 600);
    for invalid in [
        RECT::default(),
        rect(400, 0, 400, 32),
        rect(790, 250, 790, 282),
        rect(801, 0, 801, 32),
        rect(790, 0, 790, 0),
        rect(790, 0, 790, i32::MAX),
    ] {
        assert_eq!(caption(w, invalid), None);
    }
}

#[test]
fn document_groups_use_one_visible_button_even_when_unsorted() {
    let band = rect(0, 0, 2560, 256);
    let mut row = tabs::DocumentRow::default();
    for x in [161, 465, 769, 1377, 1073] {
        row.group(band, rect(x, 0, x + 304, 50), None);
    }
    let mut hits = Vec::new();
    assert!(!row.collect(&mut hits));
    let mut row = tabs::DocumentRow::default();
    for x in [161, 465, 769, 1377, 1073] {
        row.group(
            band,
            rect(x, 0, x + 304, 50),
            (x == 1073).then_some(rect(1345, 15, 1365, 35)),
        );
    }
    assert!(row.collect(&mut hits));
    hits.sort_by_key(|r| r.left);
    assert_eq!(
        hits,
        [433, 737, 1041, 1345, 1649].map(|x| rect(x, 15, x + 20, 35))
    );
}

#[test]
fn document_groups_reject_ribbon_and_unrelated_icons() {
    let band = rect(-1600, -10, 0, 246);
    let mut hits = Vec::new();
    for (tab, icon) in [
        (rect(-1400, 70, -1100, 120), rect(-1130, 85, -1110, 105)),
        (rect(-1400, 0, -1100, 50), rect(-1390, 15, -1370, 35)),
        (rect(-1400, 0, -1100, 50), rect(-1150, 0, -1100, 50)),
    ] {
        let mut row = tabs::DocumentRow::default();
        row.group(band, tab, Some(icon));
        assert!(!row.collect(&mut hits));
    }
    assert!(hits.is_empty());
    let mut row = tabs::DocumentRow::default();
    row.group(
        band,
        rect(-1400, 0, -1100, 50),
        Some(rect(-1130, 15, -1110, 35)),
    );
    row.group(band, rect(-700, 0, -400, 50), None);
    assert!(row.collect(&mut hits));
    assert_eq!(hits, vec![rect(-1130, 15, -1110, 35)]);
}

#[test]
fn unrelated_focus_keeps_buttons_until_the_owner_goes_away() {
    let screen = rect(0, 0, 1600, 900);
    let a = Source {
        hwnd: 1,
        pid: 10,
        window: rect(0, 0, 1100, 700),
    };
    let b = Source {
        hwnd: 2,
        pid: 20,
        window: rect(50, 300, 500, 700),
    };
    let mut w = Watcher::default();
    let hit = rect(790, 0, 810, 30);
    w.reconcile(Some(a), screen, |_| Some(a), |_| None);
    w.accept(a, vec![hit]);
    for focus in [Some(b), None, Some(b)] {
        w.reconcile(
            focus,
            screen,
            |h| if h == 1 { Some(a) } else { Some(b) },
            |_| None,
        );
        assert!(w.buttons().any(|r| r == hit));
    }
    w.reconcile(Some(b), screen, |_| None, |_| None);
    w.accept(a, vec![hit]);
    assert!(!w.buttons().any(|r| r == hit));
}

#[test]
fn distinct_windows_merge_and_reused_handle_cannot_resurrect_tabs() {
    let screen = rect(0, 0, 1600, 900);
    let a = Source {
        hwnd: 1,
        pid: 10,
        window: rect(0, 0, 850, 600),
    };
    let b = Source {
        hwnd: 2,
        pid: 20,
        window: rect(860, 0, 1230, 700),
    };
    let mut w = Watcher::default();
    let tab = rect(790, 0, 810, 30);
    let cap = rect(1170, 0, 1230, 35);
    w.reconcile(Some(a), screen, |_| Some(a), |_| None);
    w.accept(a, vec![tab]);
    w.reconcile(Some(b), screen, |_| Some(a), |s| (s == b).then_some(cap));
    assert!(w.buttons().any(|r| r == tab));
    assert!(w.buttons().any(|r| r == cap));
    w.reconcile(
        Some(b),
        screen,
        |_| Some(Source { pid: 99, ..a }),
        |_| Some(cap),
    );
    w.accept(a, vec![tab]);
    assert_eq!(w.buttons().collect::<Vec<_>>(), vec![cap]);
}

#[test]
fn covered_tabs_reappear_when_cover_moves_and_stale_coordinates_are_rejected() {
    let screen = rect(0, 0, 1600, 900);
    let a = Source {
        hwnd: 1,
        pid: 10,
        window: rect(0, 0, 1000, 700),
    };
    let b = Source {
        hwnd: 2,
        pid: 20,
        window: rect(600, 0, 1200, 500),
    };
    let tab = rect(790, 0, 810, 30);
    let mut w = Watcher::default();
    w.reconcile(Some(a), screen, |_| None, |_| None);
    w.accept(a, vec![tab]);
    w.reconcile(Some(b), screen, |_| Some(a), |_| None);
    assert_eq!(w.buttons().count(), 0);
    let aside = Source {
        window: rect(900, 0, 1500, 500),
        ..b
    };
    w.reconcile(Some(aside), screen, |_| Some(a), |_| None);
    assert_eq!(w.buttons().collect::<Vec<_>>(), vec![tab]);
    let moved = Source {
        window: rect(40, 0, 1040, 700),
        ..a
    };
    w.reconcile(Some(aside), screen, |_| Some(moved), |_| None);
    w.accept(a, vec![]);
    assert_eq!(w.buttons().collect::<Vec<_>>(), vec![rect(830, 0, 850, 30)]);
    w.accept(moved, vec![]);
    assert_eq!(w.buttons().count(), 0);
}

#[test]
fn clear_retires_pending_sources_and_stays_quiet_until_reactivated() {
    let monitor = rect(0, 0, 1600, 900);
    let d = Display {
        rect: monitor,
        work: monitor,
        scale: 1.,
        hz: 60,
    };
    let source = Source {
        hwnd: 1,
        pid: 10,
        window: rect(0, 0, 1000, 700),
    };
    let mut w = Watcher::default();
    w.owners.push(Owner {
        source,
        caption: Some(rect(950, 0, 1000, 32)),
        tabs: vec![rect(400, 4, 424, 28)],
    });
    w.request(vec![source]);
    assert_eq!(w.snapshot(d, 0., &[]).unwrap().len(), 2);

    // 关闭时仍在队列里的通知，不能挡住下次启用后的首份结果。
    let g1 = w.mailbox.lock().unwrap().generation;
    w.mailbox
        .lock()
        .unwrap()
        .publish(g1, source, vec![rect(400, 4, 424, 28)], || true);
    assert!(w.mailbox.lock().unwrap().posted);
    assert!(w.clear());
    assert_eq!(w.handles().count(), 0);
    assert!(w.mailbox.lock().unwrap().sources.is_empty());
    assert!(!w.mailbox.lock().unwrap().posted);
    assert!(!w.clear());

    let mut posted_after_reactivate = false;
    w.request(vec![source]);
    let g2 = w.mailbox.lock().unwrap().generation;
    w.mailbox
        .lock()
        .unwrap()
        .publish(g2, source, vec![rect(420, 4, 444, 28)], || {
            posted_after_reactivate = true;
            true
        });
    assert!(posted_after_reactivate);
}
