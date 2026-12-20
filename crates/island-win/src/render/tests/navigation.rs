use super::*;
use island_core::{
    DockPosition, activity::ExpandedViews, arbiter::PluginPolicy, stage::NavigationKey,
};
use std::path::Path;

mod background;
mod pixel_grid;
mod scroll;
mod selector;
mod text_scroll;
mod timed;
mod toggle;

type TestResult = std::result::Result<(), crate::Error>;

fn export_dpi(key: &str, scale: f32, frames: Vec<(&'static str, Pixels)>) -> TestResult {
    if let Some(dir) = std::env::var_os(key) {
        crate::export_frames(
            Path::new(&dir).join(format!("{}dpi", (96. * scale) as u32)),
            frames,
        )?;
    }
    Ok(())
}

fn export(scale: f32, frames: Vec<(&'static str, Pixels)>) -> TestResult {
    if std::env::var_os("ISLAND_EXPORT_NAVIGATION_FRAMES").is_some() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/wave2a-render")
            .join(format!("{}dpi", (96. * scale) as u32));
        crate::export_frames(directory, frames)?;
    }
    Ok(())
}

fn near(actual: [u8; 4], expected: [u8; 4]) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(&a, b)| a.abs_diff(b) <= 1),
        "premultiplied BGRA {actual:?}, expected {expected:?}"
    );
}

fn over(dst: [u8; 4], ink: Color, coverage: f32) -> [u8; 4] {
    let alpha = f32::from(ink.a) / 255. * coverage;
    std::array::from_fn(|i| {
        let source = [ink.b, ink.g, ink.r, 255][i];
        (f32::from(source) * alpha + f32::from(dst[i]) * (1. - alpha)).round() as u8
    })
}

fn assert_idle(d: &mut Desktop) -> Result<()> {
    let counts = (d.gpu.presents, d.gpu.draw_commits);
    assert!(d.stage.is_settled());
    assert_eq!(d.stage.next_deadline(), None);
    assert!(!d.advance(Duration::from_secs(1)));
    d.gpu.draw(&d.stage, None)?;
    assert_eq!((d.gpu.presents, d.gpu.draw_commits), counts);
    Ok(())
}

#[test]
fn pager_readback_preserves_the_header_and_moves_only_the_active_mark() -> TestResult {
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        let views = |bottom| ActivityViews {
            compact_leading: Some(View::symbol("Music")),
            expanded: ExpandedViews {
                center: Some(View::text("正在播放", TextStyle::Title)),
                bottom: Some(bottom),
                ..Default::default()
            },
            ..Default::default()
        };
        let seek = View::slider(0.4, Some(Color::SEMANTIC_POSITIVE)).key("seek");
        d.activity("music", 1, views(seek.clone()));
        d.settle();
        d.open();
        d.settle();
        let before = d.capture(None)?;
        d.activity("music", 1, views(View::pager(vec![seek.clone()])));
        d.settle();
        assert!(before.bgra == d.capture(None)?.bgra);
        let mut pager = View::pager(vec![
            seek,
            View::text("夜航的船，穿过星河", TextStyle::Title),
            View::button(View::text("下一首", TextStyle::Label)).frame(Some(108.), None),
        ]);
        d.activity("music", 1, views(pager.clone()));
        d.settle();
        let first = d.capture(None)?;
        let r = d.blob(BlobId::Expanded(Anchor::Dock)).contour.rect();
        let center = r.midpoint();
        let dot = |y| Point::new(r.right() - 9., center.y + y);
        let white = bgra(Color::TEXT_PRIMARY);
        let dim = [64, 64, 64, 255];
        near(d.pixel(&first, dot(-9.)), white);
        near(d.pixel(&first, dot(4.)), dim);
        near(d.pixel(&first, dot(13.)), dim);
        // 加入分页器后，右侧留白之外的滑块与顶行应逐像素一致。
        let left = (r.x * scale).ceil() as i32;
        let right = ((r.right() - 14.) * scale).floor() as i32;
        let top = (r.y * scale).ceil() as i32;
        for y in top..(r.bottom() * scale).floor() as i32 {
            for x in left..right {
                assert_eq!(pixel(&first, x, y), pixel(&before, x, y));
            }
        }
        let wheel = Input::Wheel {
            point: center,
            delta: -120,
        };
        d.input(wheel.clone());
        d.advance(Duration::from_millis(66));
        let moving = d.capture(None)?;
        // 运动中的文字和滑块必须裁在底部视口内。
        for y in top..((r.y + 76.) * scale).floor() as i32 {
            for x in left..right {
                assert_eq!(pixel(&moving, x, y), pixel(&before, x, y));
            }
        }
        d.settle();
        let second = d.capture(None)?;
        near(d.pixel(&second, dot(-13.)), dim);
        near(d.pixel(&second, dot(0.)), white);
        near(d.pixel(&second, dot(13.)), dim);
        d.input(wheel);
        d.settle();
        let last = d.capture(None)?;
        near(d.pixel(&last, dot(9.)), white);
        assert_idle(&mut d)?;
        // 只改首显页不提交新帧，重开后页面和指示点应与手动翻到第二页逐像素相同。
        let island_core::view::ViewKind::Pager { initial_page, .. } = &mut pager.kind else {
            unreachable!()
        };
        *initial_page = 1;
        d.activity("music", 1, views(pager));
        assert_idle(&mut d)?;
        d.input(Input::OutsideDown);
        d.settle();
        d.open();
        d.settle();
        let reopened = d.capture(None)?;
        assert!(reopened.bgra == second.bgra);
        export(
            scale,
            vec![
                ("pager-before", before),
                ("pager-first", first),
                ("pager-turn", moving),
                ("pager-second", second),
                ("pager-last", last),
                ("pager-reopened", reopened),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn segmented_preview_moves_one_tint_and_keeps_the_disabled_label_dim() -> TestResult {
    use island_core::{
        activity::Presentation,
        prefs::PreviewResponse,
        view::{SegmentedOption, ViewKind},
    };

    let _apartment = Apartment::init()?;
    let mut renderer = PreviewRenderer::new()?;
    let accent = Color::rgb(0x64d2ff);
    let labels = ["降噪", "通透", "自适应", "关闭"];
    let track = over(bgra(Color::ISLAND_BG), Color::SURFACE_SUBTLE, 1.);
    let selected = over(track, accent.accent_button_tints().0, 1.);
    for scale in [1., 1.25, 1.5, 2.] {
        let mut frames = Vec::new();
        for (name, index) in [("segmented-before", 0), ("segmented-after", 3)] {
            let row = View::new(ViewKind::Segmented {
                value: labels[index].into(),
                options: labels
                    .map(|label| SegmentedOption {
                        key: label.into(),
                        label: label.into(),
                        disabled: label == "自适应",
                    })
                    .into(),
                color: None,
                generation: 0,
            })
            .key("mode");
            let response = PreviewResponse {
                views: ActivityViews {
                    expanded: ExpandedViews {
                        leading: Some(View::symbol_with("Headphones", Some(24.), Some(accent))),
                        center: Some(View::text("耳机模式", TextStyle::Title)),
                        trailing: Some(View::text_with(
                            labels[index],
                            TextStyle::Label,
                            Some(accent),
                            None,
                        )),
                        bottom: Some(row),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                accent: Some(accent),
            };
            let image =
                renderer.pixels(&response, Presentation::Expanded, None, scale, f32::MAX)?;
            // 从展开体下边缘回推 M 档底行中心，排除不同 DPI 的阴影留白和取整差异。
            let center = image.width as i32 / 2;
            let bottom = (0..image.height as i32)
                .rfind(|&y| pixel(&image, center, y)[3] == 255)
                .unwrap();
            let mid = bottom - (38. * scale) as i32;
            for i in 0..4 {
                let x = center + ((i as f32 - 1.5) * 83.5 * scale) as i32;
                let bg = pixel(&image, x, mid - (12. * scale) as i32);
                near(bg, if i == index { selected } else { track });
                let ink = (x - 24..x + 24)
                    .flat_map(|x| (mid - 8..mid + 8).map(move |y| (x, y)))
                    .map(|(x, y)| pixel(&image, x, y)[2])
                    .max()
                    .unwrap();
                assert!(if i == 2 {
                    (40..110).contains(&ink)
                } else {
                    ink > 120
                });
            }
            frames.push((name, image));
        }
        export(scale, frames)?;
    }
    Ok(())
}

#[test]
fn series_readback_distinguishes_centered_waves_from_bands_and_tracks_the_latest_point()
-> TestResult {
    use island_core::view::{Series, SeriesKind, ViewKind};
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        let views = |kind| ActivityViews {
            compact_leading: Some(View::symbol("Music")),
            expanded: ExpandedViews {
                center: Some(View::text("录音", TextStyle::Title)),
                bottom: Some(
                    View::new(ViewKind::Series(Series {
                        kind,
                        samples: [0.5, 0., 0.5, 1.].into(),
                        color: Some(Color::SEMANTIC_POSITIVE),
                        progress: 0.5,
                        binding: None,
                        instant: false,
                    }))
                    .frame(Some(80.), Some(32.)),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        d.activity("record", 1, views(SeriesKind::Waveform));
        d.settle();
        d.open();
        d.settle();
        let mut pos = None;
        d.stage.draw_commands(|c| {
            if matches!(c.paint, Paint::Series(_)) {
                pos = Some(c.rect);
            }
        });
        let r = pos.unwrap();
        let at = |x, y| Point::new(r.x + x, r.y + y);
        let wave = d.capture(None)?;
        assert!(d.pixel(&wave, at(10., 12.))[1] > 175);
        assert!((45..70).contains(&d.pixel(&wave, at(50., 12.))[1]));
        assert_eq!(d.pixel(&wave, at(10., 28.))[1], 0);
        d.activity("record", 1, views(SeriesKind::Equalizer));
        d.settle();
        let eq = d.capture(None)?;
        assert_eq!(d.pixel(&eq, at(10., 12.))[1], 0);
        assert!(d.pixel(&eq, at(10., 28.))[1] > 175);
        d.activity("record", 1, views(SeriesKind::Sparkline));
        d.settle();
        let line = d.capture(None)?;
        assert!(d.pixel(&line, at(78., 2.))[1] > 175);
        assert_idle(&mut d)?;
        export(
            scale,
            vec![("waveform", wave), ("equalizer", eq), ("sparkline", line)],
        )?;
    }
    Ok(())
}

#[test]
fn slider_readback_shows_the_thumb_only_during_drag() -> TestResult {
    let color = Color::SEMANTIC_POSITIVE;
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        let views = |bar| ActivityViews {
            compact_leading: Some(View::symbol("Music")),
            expanded: ExpandedViews {
                center: Some(View::text("正在播放", TextStyle::Title)),
                bottom: Some(bar),
                ..Default::default()
            },
            ..Default::default()
        };
        d.activity("music", 1, views(View::progress(0.5, Some(color))));
        d.settle();
        d.open();
        d.settle();
        let before = d.capture(None)?;
        d.activity("music", 1, views(View::slider(0.5, Some(color))));
        d.settle();
        let mut rect = None;
        d.stage.draw_commands(|c| {
            if matches!(c.paint, Paint::Slider(_)) {
                rect = Some(c.rect);
            }
        });
        let r = rect.unwrap();
        let mid = r.midpoint();
        let start = Point::new(r.x, mid.y);
        let end = Point::new(r.right(), mid.y);
        let track = Point::new(end.x - 16., mid.y);
        let thumb = Point::new(mid.x, mid.y - 5.);
        let rest = d.capture(None)?;
        assert!(before.bgra == rest.bgra, "静止时应与只读进度逐像素一致");
        d.input(Input::Move(mid));
        d.settle();
        let hover = d.capture(None)?;
        assert_eq!(d.pixel(&hover, thumb)[1], 0);
        d.input(Input::Down(mid, Gesture::Left));
        d.input(Input::Move(mid));
        d.settle();
        let held = d.capture(None)?;
        assert!(held.bgra == hover.bgra, "按住未拖动时不应显示定位点");
        d.input(Input::Move(start));
        d.settle();
        let press = d.capture(None)?;
        assert!(d.pixel(&rest, track)[1] < d.pixel(&hover, track)[1]);
        assert!(d.pixel(&hover, track)[1] < d.pixel(&press, track)[1]);
        assert_eq!(
            d.pixel(&press, Point::new(start.x - 4., mid.y)),
            bgra(color)
        );
        d.input(Input::Move(end));
        d.advance(Duration::from_millis(24));
        let moving = d.capture(None)?;
        assert_eq!(
            d.pixel(&moving, Point::new(start.x + 16., mid.y)),
            bgra(color)
        );
        assert_ne!(d.pixel(&moving, track), bgra(color));
        d.settle();
        let last = d.capture(None)?;
        assert_eq!(d.pixel(&last, Point::new(end.x + 4., mid.y)), bgra(color));
        d.input(Input::Up(end));
        // 指针仍在轨道上，按下反馈弹簧还未收回时定位点就应消失。
        d.advance(Duration::from_millis(8));
        let released = d.capture(None)?;
        assert_eq!(d.pixel(&released, Point::new(end.x + 4., mid.y))[1], 0);
        d.settle();
        d.capture(None)?;
        assert_idle(&mut d)?;
    }
    Ok(())
}

// Find real glyph ink in each expected DirectWrite cell. This checks the
// run's position, CJK advances, font size and both foreground/background roles.
fn assert_label(d: &Desktop, image: &Pixels, row: Rect, label: &str, bg: [u8; 4]) {
    let cells = d
        .gpu
        .layouts
        .measure_cells(label, TextStyle::Subtitle, row.width - 8.)
        .unwrap();
    let foreground = bgra(Color::TEXT_PRIMARY);
    let channel = (0..3)
        .max_by_key(|&i| foreground[i].abs_diff(bg[i]))
        .unwrap();
    let half_line = TextStyle::Subtitle.metrics().line_height * 0.5;
    let top = ((row.center().1 - half_line) * d.scale).ceil() as i32;
    let bottom = ((row.center().1 + half_line) * d.scale).floor() as i32;
    let mut first = bottom;
    let mut last = top;
    for ((start, advance), ch) in cells.into_iter().zip(label.chars()) {
        let x = (row.x + 4. + start) * d.scale;
        let mut visible = false;
        for y in top..bottom {
            for x in x.ceil() as i32..(x + advance * d.scale).floor() as i32 {
                let px = pixel(image, x, y);
                let coverage = (f32::from(px[channel]) - f32::from(bg[channel]))
                    / (f32::from(foreground[channel]) - f32::from(bg[channel]));
                if coverage > 0.4 {
                    near(px, over(bg, Color::TEXT_PRIMARY, coverage));
                    first = first.min(y);
                    last = last.max(y);
                    visible = true;
                }
            }
        }
        assert!(visible, "no glyph ink for {ch} in {label}");
    }
    let height = (last - first + 1) as f32 / d.scale;
    assert!(
        (10.0..=14.5).contains(&height),
        "13 DIP Chinese glyphs: {height} DIP"
    );
    assert!(((first + last + 1) as f32 / (2. * d.scale) - row.center().1).abs() <= 2.);
}

#[test]
#[ignore = "需要无遮挡的交互桌面检查 DirectComposition 实际叠放顺序"]
fn desktop_menu_covers_expanded_blob() -> TestResult {
    use windows::Win32::Foundation::POINT;

    let mut d = Desktop::new(1., true)?;
    d.activity("sample", 1, ActivityViews::default());
    d.settle();
    d.open();
    d.settle();
    let center = d.blob(BlobId::Expanded(Anchor::Dock)).contour.center;
    let origin = Point::new(center.x - 80., center.y);
    d.input(Input::Down(origin, Gesture::Right));
    d.input(Input::Up(origin));
    d.settle();
    let image = d.capture(None)?;
    let row = d.stage.menu().unwrap().row_rect(0);
    let p = Point::new(row.right() - 16., row.midpoint().y);
    // 回读按逻辑顺序合成，只有桌面像素能检出合成树顺序颠倒。
    let expected = d.pixel(&image, p);
    assert_eq!(expected, [21, 19, 19, 255]);
    d.window.show()?;
    // SAFETY: 等待本线程提交的合成树在可见测试窗口上生效。
    unsafe {
        d.gpu.composition.WaitForCommitCompletion()?;
        DwmFlush()?;
    }
    let actual = crate::spike::desktop_gray(POINT {
        x: p.x as i32,
        y: p.y as i32,
    })?;
    assert!(actual.abs_diff(expected[2]) <= 1, "菜单红通道：{actual}");
    Ok(())
}

fn assert_segment_ink(d: &Desktop, image: &Pixels, center: Point) {
    // 直接检查单元内的像素，防止回退后只剩黑色热区。
    assert!((-10..=10).any(|x| (-12..=12).any(|y| {
        let p = Point::new(center.x + x as f32, center.y + y as f32);
        d.pixel(image, p)[..3].iter().any(|&v| v > 100)
    })));
}

#[test]
fn minimal_threshold_keeps_visible_icons_and_returns_to_full_width() -> TestResult {
    use island_core::{MinimalThreshold, scene::SegmentKind};
    let dock = BlobId::Anchor(Anchor::Dock);
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        for (priority, icon, label, color) in [
            (90, "Music", "正在播放", Color::TEXT_PRIMARY),
            (70, "Clock", "专注计时", Color::SEMANTIC_WARNING),
            (50, "Cloud", "多云 18°", Color::ACCENT_DEFAULT),
            (30, "Headphones", "耳机 86%", Color::SEMANTIC_POSITIVE),
        ] {
            let icon = View::symbol_with(icon, None, Some(color)).key("icon");
            d.activity(
                label,
                priority,
                ActivityViews {
                    compact_leading: Some(icon.clone()),
                    compact_trailing: Some(
                        View::text(label, TextStyle::Label).frame(Some(64.), None),
                    ),
                    minimal: Some(icon),
                    ..Default::default()
                },
            );
        }
        d.settle();
        let mut frames = vec![("full", d.capture(None)?)];
        for (percent, count, name) in [(40, 1, "one"), (30, 2, "two")] {
            d.input(Input::MinimalThreshold(
                MinimalThreshold::fixed(percent).unwrap(),
            ));
            d.settle();
            let image = d.capture(None)?;
            let icons: Vec<_> = d
                .stage
                .segments(&dock)
                .filter(|s| s.kind == SegmentKind::Minimal)
                .map(|s| s.rect.midpoint())
                .collect();
            assert_eq!(icons.len(), count);
            for center in icons {
                assert_segment_ink(&d, &image, center);
            }
            frames.push((name, image));
            assert_idle(&mut d)?;
        }
        d.input(Input::MinimalThreshold(MinimalThreshold::default()));
        d.settle();
        assert!(d.capture(None)?.bgra == frames[0].1.bgra);
        export_dpi("ISLAND_DOCK_SHOTS", scale, frames)?;
    }
    Ok(())
}

#[test]
fn side_dock_readback_keeps_upright_content() -> TestResult {
    let dock = BlobId::Anchor(Anchor::Dock);
    for scale in SCALES.into_iter().chain([117. / 96.]) {
        let mut d = Desktop::new(scale, false)?;
        let cloud = View::symbol_with("Cloud", Some(20.), Some(Color::ACCENT_DEFAULT)).key("sky");
        d.activity(
            "weather",
            90,
            ActivityViews {
                compact_leading: Some(cloud.clone()),
                compact_trailing: Some(View::text("18°", TextStyle::Metric)),
                compact_vertical: Some(View::vstack(
                    4.,
                    vec![cloud, View::text("18°", TextStyle::Caption)],
                )),
                ..Default::default()
            },
        );
        d.activity(
            "music",
            70,
            ActivityViews {
                compact_leading: Some(View::text("正在播放", TextStyle::Label)),
                minimal: Some(View::symbol("Music")),
                expanded: ExpandedViews {
                    center: Some(View::text("正在播放", TextStyle::Title)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        d.settle();
        let mut frames = vec![("horizontal", d.capture(None)?)];
        d.input(Input::DockPosition(DockPosition::RightCenter));
        d.settle();
        let side = d.capture(None)?;
        for s in d.stage.segments(&dock) {
            assert_segment_ink(&d, &side, s.rect.midpoint());
        }
        frames.push(("vertical", side));
        let p = d.stage.segments(&dock).last().unwrap().rect.midpoint();
        d.input(Input::Move(p));
        d.settle();
        frames.push(("readout", d.capture(None)?));
        d.input(Input::Down(p, Gesture::Left));
        d.input(Input::Up(p));
        d.settle();
        frames.push(("side-expanded", d.capture(None)?));
        assert_idle(&mut d)?;
        export_dpi("ISLAND_DOCK_SHOTS", scale, frames)?;
    }
    Ok(())
}

#[test]
fn auto_hide_draws_only_a_black_bar_until_hover() -> TestResult {
    use DockPosition::*;
    use island_core::stage::{Foreground, HidePolicy};
    // 117 DPI 下黑条高 9.75 px，能检出底边按顶边取整留下的半透明缝。
    for scale in SCALES.into_iter().chain([117. / 96.]) {
        let mut d = Desktop::new(scale, false)?;
        d.activity(
            "music",
            1,
            ActivityViews {
                compact_leading: Some(View::symbol("Music")),
                compact_trailing: Some(View::text("正在播放", TextStyle::Caption)),
                ..Default::default()
            },
        );
        d.settle();
        let dock = BlobId::Anchor(Anchor::Dock);
        let restored_center = d.blob(dock).contour.center;
        let mut frames = vec![("before", d.capture(None)?)];
        d.input(Input::AutoHideDock(true));
        d.advance(Duration::from_secs(3));
        d.settle();
        let right = d.extent.0 as i32 - 1;
        let bottom = d.extent.1 as i32 - 1;
        let span = (8. * scale).round() as i32 - 1;
        for (position, name, edge, inner) in [
            (RightCenter, "bar-right", right, right - span),
            (LeftCenter, "bar-left", 0, span),
            (BottomCenter, "bar-bottom", bottom, bottom - span),
            (TopCenter, "bar", 0, span),
        ] {
            d.input(Input::DockPosition(position));
            d.settle();
            let bar = d.capture(None)?;
            let center = d.blob(dock).contour.center;
            let side = position.edge().vertical();
            for delta in [-27., 0., 27.] {
                let p = if side {
                    Point::new(center.x, center.y + delta)
                } else {
                    Point::new(center.x + delta, center.y)
                };
                assert_eq!(d.pixel(&bar, p), [0, 0, 0, 255]);
            }
            // 紧贴工作区的整行或整列必须纯黑，反侧两角仍为圆角。
            let sample = |along, across| {
                if side {
                    pixel(&bar, across, along)
                } else {
                    pixel(&bar, along, across)
                }
            };
            let mid = if side { center.y } else { center.x };
            let start = ((mid - 32.) * scale) as i32;
            let end = ((mid + 32.) * scale) as i32;
            for i in start..end {
                assert_eq!(
                    sample(i, edge),
                    [0, 0, 0, 255],
                    "{scale}: {position:?} @ {i}"
                );
            }
            for i in [start, end - 1] {
                assert!(sample(i, inner)[3] < 128, "{scale}: {position:?} @ {i}");
            }
            assert_idle(&mut d)?;
            frames.push((name, bar));
        }
        d.input(Input::Move(d.blob(dock).contour.center));
        d.advance(Duration::from_millis(200));
        d.input(Input::Move(restored_center));
        d.settle();
        assert!(d.blob(dock).contour.blob.height >= 34.);
        frames.push(("restored", d.capture(None)?));
        d.input(Input::Leave);
        d.input(Input::AutoHideDock(false));
        d.input(Input::HidePolicy(
            HidePolicy {
                maximized: true,
                ..Default::default()
            },
            Some(Foreground::Maximized),
        ));
        d.settle();
        let maximized = d.capture(None)?;
        let top = &frames.iter().find(|(name, _)| *name == "bar").unwrap().1;
        assert!(
            maximized.bgra == top.bgra,
            "非白名单窗口最大化时应复用贴边黑条"
        );
        frames.push(("maximized", maximized));
        d.input(Input::Foreground(Foreground::Normal));
        d.settle();
        let allowed = d.capture(None)?;
        assert!(allowed.bgra == frames[0].1.bgra, "白名单窗口应照常显示");
        frames.push(("maximized-allowed", allowed));
        export_dpi("ISLAND_DOCK_SHOTS", scale, frames)?;
    }
    Ok(())
}

#[test]
fn menu_readback_dimensions_ink_and_states() -> TestResult {
    let fill = [21, 19, 19, 242]; // #141416F2, premultiplied BGRA
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        d.settle();
        let before = d.capture(None)?;
        let origin = Point::new(476., 18.);
        d.input(Input::Down(origin, Gesture::Right));
        d.input(Input::Up(origin));
        d.advance(Duration::from_millis(40));
        let entering = d.capture(None)?;
        let menu = d.stage.menu().unwrap();
        assert!(menu.scale > 0.94 && menu.scale < 1.);
        assert!(menu.opacity > 0. && menu.opacity < 1.);
        let probe = Point::new(menu.bounds.right() - 16., menu.row_rect(1).midpoint().y);
        near(
            d.pixel(&entering, probe),
            fill.map(|v| (f32::from(v) * menu.opacity).round() as u8),
        );
        let edge = (menu.hit_contour().rect().right() * scale).ceil() as i32;
        let middle = (menu.bounds.center().1 * scale) as i32;
        assert_eq!(pixel(&entering, edge, middle), [0; 4], "scaled right edge");
        assert!(pixel(&entering, edge - 2, middle)[3] > 0);

        d.settle();
        let idle = d.capture(None)?;
        let menu = d.stage.menu().unwrap();
        let r = menu.bounds;
        assert_eq!(r, Rect::new(origin.x, origin.y + 6., 168., 128.));
        let row = menu.row_rect(1);
        assert_eq!(row, Rect::new(r.x + 4., r.y + 34., 160., 30.));
        assert_eq!(&*menu.labels[1], "重载全部插件");
        assert_eq!(d.pixel(&idle, probe), fill);
        let overlap = Point::new(r.x + 20., r.y + 2.);
        near(
            d.pixel(&idle, overlap),
            over(d.pixel(&before, overlap), Color::rgba(0x1414_16F2), 1.),
        );
        let x = (r.center().0 * scale) as i32;
        let bottom = (r.bottom() * scale) as i32;
        let border = over(fill, Color::rgba(0xFFFF_FF1F), 1.);
        near(pixel(&idle, x, bottom - 1), border);
        assert_eq!(
            pixel(&idle, x, bottom - 2),
            fill,
            "one physical pixel inner stroke"
        );
        let right = (r.right() * scale) as i32;
        let y = (row.midpoint().y * scale) as i32;
        near(pixel(&idle, right - 1, y), border);
        assert_eq!(pixel(&idle, right - 2, y), fill);
        // Lower right arc at radius 12 DIP. Check both sides, beyond its AA band.
        assert_eq!(
            d.pixel(&idle, Point::new(r.right() - 2., r.bottom() - 2.)),
            [0; 4]
        );
        assert_eq!(
            d.pixel(&idle, Point::new(r.right() - 6., r.bottom() - 6.)),
            fill
        );
        assert_label(&d, &idle, row, "重载全部插件", fill);
        assert_idle(&mut d)?;

        let hit = row.midpoint();
        d.input(Input::Move(hit));
        d.settle();
        let hover = d.capture(None)?;
        near(d.pixel(&hover, probe), over(fill, Color::SURFACE_HOVER, 1.));
        d.input(Input::Down(hit, Gesture::Left));
        d.settle();
        let pressed = d.capture(None)?;
        let pressed_fill = over(fill, Color::SURFACE_PRESSED, 1.);
        near(d.pixel(&pressed, probe), pressed_fill);
        assert_eq!(d.pixel(&pressed, Point::new(probe.x, probe.y + 30.)), fill);
        assert_label(&d, &pressed, row, "重载全部插件", pressed_fill);
        assert_label(
            &d,
            &pressed,
            d.stage.menu().unwrap().row_rect(2),
            "自动隐藏停靠区",
            fill,
        );
        assert_idle(&mut d)?;

        d.input(Input::OutsideDown);
        d.input(Input::Leave);
        d.settle();
        let closed = d.capture(None)?;
        assert!(d.stage.menu().is_none());
        assert_eq!(
            (before.left, before.top, before.width, before.height),
            (closed.left, closed.top, closed.width, closed.height)
        );
        assert!(
            before.bgra == closed.bgra,
            "closing must remove every menu pixel"
        );
        assert_idle(&mut d)?;
        export(
            scale,
            vec![
                ("menu-before", before),
                ("menu-enter", entering),
                ("menu", idle),
                ("menu-hover", hover),
                ("menu-pressed", pressed),
                ("menu-closed", closed),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn five_row_menu_trims_long_plugin_name_and_repaints_after_monitor_change() -> TestResult {
    let mut d = Desktop::new(1., true)?;
    d.input(Input::Configure(
        "test".into(),
        PluginPolicy {
            name: Some("音频工作站与多个正在播放的应用程序及其输出设备".into()),
            ..Default::default()
        },
    ));
    d.activity(
        "audio",
        1,
        ActivityViews {
            compact_leading: Some(View::text("Audio", TextStyle::Label)),
            ..Default::default()
        },
    );
    d.settle();
    let before = d.capture(None)?;
    let point = d.blob(BlobId::Anchor(Anchor::Dock)).contour.center;
    d.input(Input::Down(point, Gesture::Right));
    d.input(Input::Up(point));
    d.advance(Duration::from_millis(32));
    let menu = d.stage.menu().unwrap();
    assert_eq!(
        menu.scale, 1.,
        "reduced motion retains native size while fading"
    );
    assert!(menu.opacity > 0. && menu.opacity < 1.);
    let entering = d.capture(None)?;
    d.settle();
    let normal = d.capture(None)?;
    export(
        1.,
        vec![
            ("activity-before", before),
            ("activity-reduced-enter", entering),
            ("activity-menu", normal),
        ],
    )?;

    d.gpu.detach_visuals()?;
    d.gpu.set_scale(2.);
    d.scale = 2.;
    let area = Rect::new(
        0.,
        0.,
        d.extent.0 as f32 / d.scale,
        d.extent.1 as f32 / d.scale,
    );
    d.input(Input::Viewport(Viewport {
        monitor: area,
        work: area,
    }));
    d.settle();
    let image = d.capture(None)?;
    let menu = d.stage.menu().unwrap();
    assert_eq!(
        (menu.labels.len(), menu.bounds.width, menu.bounds.height),
        (5, 220., 158.)
    );
    assert_eq!(
        menu.bounds.right(),
        area.right(),
        "clamp on the narrower monitor"
    );
    let row = menu.row_rect(0);
    let label = &menu.labels[0];
    let (layout, _) = d.gpu.layouts.layout(
        label,
        text::Face::text(TextStyle::Subtitle),
        row.width - 8.,
        1,
    )?;
    let (mut x, mut y, mut hit) = Default::default();
    // SAFETY: The last UTF-16 code unit belongs to this cached DirectWrite layout.
    unsafe {
        layout.HitTestTextPosition(
            label.encode_utf16().count() as u32 - 1,
            false,
            &mut x,
            &mut y,
            &mut hit,
        )?;
    }
    assert!(hit.isTrimmed.as_bool());
    let start = ((row.x + 4. + hit.left) * d.scale).floor() as i32;
    let end = ((row.x + 4. + hit.left + hit.width) * d.scale).ceil() as i32;
    let top = (row.y * d.scale).ceil() as i32;
    let bottom = (row.bottom() * d.scale).floor() as i32;
    let lit = |x| (top..bottom).any(|y| pixel(&image, x, y)[2] > 140);
    let dots = (start..end).filter(|&x| lit(x) && !lit(x - 1)).count();
    assert_eq!(dots, 3, "visible DirectWrite ellipsis at native DPI");
    assert!((end..((row.right() - 1.) * d.scale) as i32).all(|x| !lit(x)));
    assert_idle(&mut d)?;
    if std::env::var_os("ISLAND_EXPORT_NAVIGATION_FRAMES").is_some() {
        println!("D3D11 readback adapter: {}", d.gpu.adapter()?);
    }
    export(d.scale, vec![("activity-menu-after-dpi", image)])
}

fn assert_ring(d: &Desktop, image: &Pixels, before: &Pixels) {
    let ring = d.stage.focus_ring().expect("active navigation");
    let r = ring.contour.rect();
    let x = (r.center().0 * d.scale) as i32;
    let top = r.y * d.scale;
    // Both sides of the stroke, including the transparent gap up to the Blob.
    for y in (top - 3. * d.scale).floor() as i32..(top + 3. * d.scale).ceil() as i32 {
        let distance = (y as f32 + 0.5 - top).abs() - d.scale;
        let t = (0.5 - distance).clamp(0., 1.);
        let alpha = t * t * (3. - 2. * t) * ring.opacity;
        near(
            pixel(image, x, y),
            over(pixel(before, x, y), Color::TEXT_PRIMARY, alpha),
        );
    }
}

#[test]
fn focus_readback_outside_blob_and_after_keyboard_menu() -> TestResult {
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        d.settle();
        let before = d.capture(None)?;
        let target = d.blob(BlobId::Anchor(Anchor::Dock)).contour.rect();
        d.input(Input::BeginNavigation);
        d.advance(Duration::from_millis(32));
        let entering = d.capture(None)?;
        let ring = d.stage.focus_ring().unwrap();
        assert_eq!(ring.contour.rect(), target.outset(3.));
        assert!(ring.opacity > 0. && ring.opacity < 1.);
        assert_ring(&d, &entering, &before);
        d.settle();
        let focused = d.capture(None)?;
        assert_ring(&d, &focused, &before);
        assert_idle(&mut d)?;

        d.input(Input::Key(NavigationKey::ContextMenu));
        d.settle();
        let menu = d.capture(None)?;
        assert!(d.stage.menu_open());
        d.input(Input::Key(NavigationKey::Escape));
        d.settle();
        assert!(d.capture(None)?.bgra == before.bgra);
        d.input(Input::BeginNavigation);
        d.settle();
        assert!(d.capture(None)?.bgra == focused.bgra);
        assert_idle(&mut d)?;
        d.input(Input::EndNavigation);
        d.settle();
        let closed = d.capture(None)?;
        assert!(closed.bgra == before.bgra);
        export(
            scale,
            vec![
                ("focus-before", before),
                ("focus-enter", entering),
                ("focus", focused),
                ("keyboard-menu", menu),
                ("focus-closed", closed),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn focus_follows_the_absorbed_expanded_superellipse() -> TestResult {
    let mut d = Desktop::new(2., false)?;
    let label = |style| Some(View::text("Audio", style).key("label"));
    let id = d.activity(
        "audio",
        1,
        ActivityViews {
            compact_leading: label(TextStyle::Label),
            expanded: ExpandedViews {
                center: label(TextStyle::Title),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    d.settle();
    d.input(Input::OpenActivity(id, true));
    d.settle();
    let shortcut = d.capture(None)?;
    d.input(Input::OutsideDown);
    d.settle();
    d.open();
    d.settle();
    let before = d.capture(None)?;
    let same = shortcut.bgra == before.bgra;
    export_dpi("ISLAND_DOCK_SHOTS", d.scale, vec![("shortcut", shortcut)])?;
    assert!(same, "快捷键展开应与点击展开逐像素一致");
    d.input(Input::BeginNavigation);
    d.settle();
    let focused = d.capture(None)?;
    let ring = d.stage.focus_ring().unwrap();
    let target = d.blob(BlobId::Expanded(Anchor::Dock)).contour;
    assert_eq!(ring.contour.rect(), target.rect().outset(3.));
    assert_eq!(ring.contour.blob.exponent, 3.6);
    assert_ring(&d, &focused, &before);
    let r = ring.contour.rect();
    let radius = ring.contour.blob.radius;
    let inset = radius * (1. - 0.5_f32.powf(1. / ring.contour.blob.exponent));
    let corner = Point::new(r.right() - inset, r.bottom() - inset);
    assert!(
        d.pixel(&focused, corner)[2] > 220,
        "ring follows the superelliptic corner"
    );
    export(
        d.scale,
        vec![("expanded-before", before), ("expanded-focus", focused)],
    )
}

#[test]
fn tab_moves_the_visible_ring_between_segments_and_into_an_expanded_button() -> TestResult {
    let mut d = Desktop::new(1.5, false)?;
    for (name, priority) in [("One", 2), ("Two", 1)] {
        d.activity(
            name,
            priority,
            ActivityViews {
                compact_leading: Some(View::text(name, TextStyle::Label)),
                expanded: ExpandedViews {
                    bottom: Some(
                        View::button(View::text("Action", TextStyle::Title)).key("action"),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    d.settle();
    let before = d.capture(None)?;
    d.input(Input::BeginNavigation);
    d.settle();
    let first = d.capture(None)?;
    let first_rect = d.stage.focus_ring().unwrap().contour.rect();
    let first_top = Point::new(first_rect.center().0, first_rect.y);
    assert_eq!(d.pixel(&first, first_top), [255; 4]);
    d.input(Input::Key(NavigationKey::Tab));
    d.settle();
    let next = d.capture(None)?;
    let next_rect = d.stage.focus_ring().unwrap().contour.rect();
    assert!(first_rect.center().0 < next_rect.center().0);
    assert_eq!(d.pixel(&next, first_top), d.pixel(&before, first_top));
    assert_eq!(
        d.pixel(&next, Point::new(next_rect.center().0, next_rect.y)),
        [255; 4]
    );
    d.input(Input::Key(NavigationKey::Enter));
    d.settle();
    let expanded = d.capture(None)?;
    let mut button = None;
    d.stage.draw_commands(|cmd| {
        if cmd.interactive && matches!(cmd.paint, Paint::Button(_)) {
            button = Some(cmd.rect);
        }
    });
    let button = button.expect("expanded action");
    let ring = d.stage.focus_ring().unwrap().contour.rect();
    assert_eq!(ring, button.outset(3.));
    assert_eq!(
        d.pixel(&expanded, Point::new(ring.center().0, ring.y)),
        [255; 4]
    );
    assert_idle(&mut d)?;
    export(
        d.scale,
        vec![
            ("segments-before", before),
            ("segment-focus", first),
            ("next-segment-focus", next),
            ("button-focus", expanded),
        ],
    )
}
