use super::*;
use crate::{native::Display, region::InputRegion};
use windows::Win32::{Foundation::POINT, Graphics::Gdi::*};

fn display(d: &Desktop) -> Display {
    let area = RECT {
        right: d.extent.0 as i32,
        bottom: d.extent.1 as i32,
        ..Default::default()
    };
    Display {
        rect: area,
        work: area,
        scale: d.scale,
        hz: 60,
    }
}

fn pixel_or_clear(image: &Pixels, x: i32, y: i32) -> [u8; 4] {
    if (image.left..image.left + image.width as i32).contains(&x)
        && (image.top..image.top + image.height as i32).contains(&y)
    {
        pixel(image, x, y)
    } else {
        [0; 4]
    }
}

fn sharp_edges_match_input(d: &Desktop, image: &Pixels) -> Result<()> {
    let display = display(d);
    let contour = d.stage.menu().unwrap().hit_contour();
    let r = contour.rect();
    let cx = (r.center().0 * d.scale) as i32;
    let cy = (r.center().1 * d.scale) as i32;
    // Walk from outside each straight edge to the first pixel actually owned
    // by the HWND. The native region is an independent oracle for the raster.
    let outside = [
        ((r.x * d.scale).floor() as i32 - 1, cy, 1, 0),
        ((r.right() * d.scale).ceil() as i32, cy, -1, 0),
        (cx, (r.y * d.scale).floor() as i32 - 1, 0, 1),
        (cx, (r.bottom() * d.scale).ceil() as i32, 0, -1),
    ];
    let fill = [21, 19, 19, 242];
    let border = over(fill, Color::rgba(0xFFFF_FF1F), 1.);
    let input = Window::new(
        w!("Island menu pixel centers"),
        Default::default(),
        display.work,
    )?;
    InputRegion::default().update_with_menu(
        &input,
        display,
        None,
        d.stage.frame(),
        Some(contour),
        None,
        None,
    )?;
    // SAFETY: USER32 copies the window region into our temporary HRGN. All
    // membership queries are in client pixels and the copy is released here.
    let edges = unsafe {
        let mut window_rect = RECT::default();
        GetWindowRect(input.0, &mut window_rect)?;
        let copy = CreateRectRgn(0, 0, 0, 0);
        assert!(!copy.is_invalid());
        let result = GetWindowRgn(input.0, copy);
        let edges = outside.map(|(x, y, dx, dy)| {
            (0..=2)
                .find(|&n| {
                    PtInRegion(
                        copy,
                        x + n * dx - window_rect.left,
                        y + n * dy - window_rect.top,
                    )
                    .as_bool()
                })
                .map(|n| (x + n * dx, y + n * dy, dx, dy))
        });
        let _ = DeleteObject(copy.into());
        assert_ne!(result, RGN_ERROR);
        edges
    };
    for edge in edges {
        let (x, y, dx, dy) = edge.expect("input boundary within one pixel of the contour");
        assert_eq!(
            pixel_or_clear(image, x - dx, y - dy),
            [0; 4],
            "outside menu rim ({x},{y}) in direction ({dx},{dy}) at {} DPI",
            d.scale * 96.
        );
        near(pixel(image, x, y), border);
        near(pixel(image, x + dx, y + dy), fill);
    }
    Ok(())
}

#[test]
fn pointer_pixel_centers_and_keyboard_menu_have_four_single_pixel_edges() -> TestResult {
    for scale in SCALES {
        let mut d = Desktop::new(scale, false)?;
        d.settle();
        let center = d.blob(BlobId::Anchor(Anchor::Dock)).contour.center;
        let p = display(&d).point(POINT {
            x: (center.x * scale) as i32,
            y: (center.y * scale) as i32,
        });
        d.input(Input::Down(p, Gesture::Right));
        d.input(Input::Up(p));
        d.settle();
        let pointer = d.capture(None)?;
        assert!(((d.stage.menu().unwrap().bounds.x * scale).fract() - 0.5).abs() < 0.001);
        sharp_edges_match_input(&d, &pointer)?;
        d.input(Input::OutsideDown);
        d.input(Input::Leave);
        d.settle();
        d.input(Input::BeginNavigation);
        d.input(Input::Key(NavigationKey::ContextMenu));
        d.settle();
        let keyboard = d.capture(None)?;
        sharp_edges_match_input(&d, &keyboard)?;
        export(scale, vec![("pointer-pixel-center-menu", pointer)])?;
    }
    Ok(())
}

#[test]
fn clamped_menu_paints_the_work_areas_last_pixel_and_leaves_the_next_untouched() -> Result<()> {
    let mut d = Desktop::new(1.25, true)?;
    let mut display = display(&d);
    display.work.right -= 23;
    display.work.bottom -= 31;
    d.input(Input::Viewport(display.viewport()));
    let id = d.activity("corner", 1, ActivityViews::default());
    d.restore(vec![id.clone()], 1., 1.);
    d.settle();
    let before = d.capture(None)?;
    let p = d
        .blob(BlobId::Anchor(d.stage.anchor_for(&id).unwrap()))
        .contour
        .center;
    let point = display.point(display.screen(p));
    d.input(Input::Down(point, Gesture::Right));
    d.input(Input::Up(point));
    d.settle();
    let image = d.capture(None)?;
    let r = d.stage.menu().unwrap().bounds;
    let (right, bottom) = (display.work.right, display.work.bottom);
    assert!((r.right() * d.scale - right as f32).abs() < 0.001);
    assert!((r.bottom() * d.scale - bottom as f32).abs() < 0.001);
    let (cx, cy) = (
        (r.center().0 * d.scale) as i32,
        (r.center().1 * d.scale) as i32,
    );
    // Detached Blob 的阴影可越过工作区，菜单外的像素应与打开前一致。
    for (x, y, dx, dy) in [(right - 1, cy, 1, 0), (cx, bottom - 1, 0, 1)] {
        let fill = over(pixel_or_clear(&before, x, y), Color::rgba(0x1414_16F2), 1.);
        near(
            pixel(&image, x, y),
            over(fill, Color::rgba(0xFFFF_FF1F), 1.),
        );
        assert_eq!(
            pixel_or_clear(&image, x + dx, y + dy),
            pixel_or_clear(&before, x + dx, y + dy)
        );
    }
    Ok(())
}

#[test]
fn reduced_focus_matches_both_axes_of_fractional_detached_blob() -> TestResult {
    let mut d = Desktop::new(2., true)?;
    let id = d.activity("parked", 1, ActivityViews::default());
    d.restore(vec![id.clone()], 240.22 / 952., 301.22 / 512.);
    d.settle();
    let blob = BlobId::Anchor(d.stage.anchor_for(&id).unwrap());
    let target = d.blob(blob).contour.rect();
    let before = d.capture(None)?;
    let raw_x = target.center().0 * d.scale;
    let raw_top = target.y * d.scale;
    for v in [raw_x, raw_top] {
        assert!((v - v.round()).abs() > 0.4, "fractional placement {v}");
    }
    let cx = raw_x.round() as i32;
    let top = raw_top.round() as i32;
    let cy = top + (target.height * d.scale * 0.5) as i32;
    let half_width = (target.width * d.scale * 0.5) as i32;
    let bottom = top + (target.height * d.scale) as i32;
    d.input(Input::BeginNavigation);
    d.advance(Duration::from_millis(16));
    let entering = d.capture(None)?;
    let ring = d.stage.focus_ring().unwrap();
    assert_eq!(ring.outline_of, Some(blob));
    assert!(ring.opacity > 0. && ring.opacity < 1.);
    d.settle();
    let focused = d.capture(None)?;
    // From the first pixel outside the settled body: four physical pixels of
    // gap, four of focus stroke, then the original shadow again (192 DPI).
    for (x, y, dx, dy) in [
        (cx, top - 1, 0, -1),
        (cx, bottom, 0, 1),
        (cx - half_width - 1, cy, -1, 0),
        (cx + half_width, cy, 1, 0),
    ] {
        for i in 0..10 {
            let (x, y) = (x + dx * i, y + dy * i);
            let base = pixel(&before, x, y);
            let coverage = f32::from(u8::from((4..8).contains(&i)));
            near(
                pixel(&entering, x, y),
                over(base, Color::TEXT_PRIMARY, coverage * ring.opacity),
            );
            near(
                pixel(&focused, x, y),
                over(base, Color::TEXT_PRIMARY, coverage),
            );
        }
    }
    assert_idle(&mut d)?;
    export(
        d.scale,
        vec![
            ("detached-before", before),
            ("focus-reduced-enter", entering),
            ("focus-reduced", focused),
        ],
    )
}
