use super::*;
use crate::native::{Apartment, Window, init_desktop};
use island_core::{
    activity::{
        ActivityId, ActivitySnapshot, ActivityViews, DetachedGroup, HostCommand, Placement,
    },
    geometry::{Point, Viewport},
    layout::Paint,
    scene::{Anchor, BlobId, SceneBlob},
    stage::{Gesture, Input},
    view::{CanvasOp, Color, Rect, TextStyle, View},
};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{DirectWrite::*, Dwm::DwmFlush, Dxgi::Common::*},
        UI::WindowsAndMessaging::{GetWindowRect, WS_EX_LAYERED, WS_EX_TRANSPARENT},
    },
    core::w,
};

mod navigation;
mod preview;
mod regressions;

const SCALES: [f32; 5] = [1., 1.25, 1.5, 2., 2.5];

fn bgra(color: Color) -> [u8; 4] {
    [color.b, color.g, color.r, color.a]
}

struct Desktop {
    gpu: Renderer,
    stage: Stage<TextLayouts>,
    window: Window,
    _apartment: Apartment,
    scale: f32,
    extent: (u32, u32),
    now: Duration,
}

impl Desktop {
    fn new(scale: f32, reduced: bool) -> Result<Self> {
        let apartment = init_desktop()?;
        let area = Rect::new(0., 0., 952., 512.);
        let extent = ((area.width * scale) as u32, (area.height * scale) as u32);
        let window = Window::new(
            w!("Island readback"),
            WS_EX_LAYERED | WS_EX_TRANSPARENT,
            RECT {
                right: extent.0 as i32,
                bottom: extent.1 as i32,
                ..Default::default()
            },
        )?;
        let layouts = TextLayouts::new()?;
        let gpu = Renderer::new(window.0, scale, layouts.clone(), true)?;
        let stage = Stage::new(
            Viewport {
                monitor: area,
                work: area,
            },
            reduced,
            layouts,
        );
        Ok(Self {
            gpu,
            stage,
            window,
            _apartment: apartment,
            scale,
            extent,
            now: Duration::ZERO,
        })
    }
    fn input(&mut self, input: Input) {
        self.stage.handle(input, self.now);
    }
    fn activity(&mut self, name: &str, priority: u8, views: ActivityViews) -> ActivityId {
        let id = ActivityId::new("test", name);
        self.input(Input::Command(HostCommand::Upsert(Box::new(
            ActivitySnapshot {
                id: id.clone(),
                channel: "default".into(),
                priority,
                active: false,
                accent: None,
                views,
            },
        ))));
        id
    }
    fn restore(&mut self, members: Vec<ActivityId>, fx: f32, fy: f32) {
        self.input(Input::Restore(DetachedGroup {
            members,
            placement: Placement::clamped(fx, fy),
        }));
    }
    fn advance(&mut self, dt: Duration) -> bool {
        self.now += dt;
        self.stage.expire(self.now);
        self.stage.advance(dt.as_secs_f32(), self.now)
    }
    fn settle(&mut self) {
        for _ in 0..400 {
            self.advance(Duration::from_millis(7));
            if self.stage.is_settled() && self.stage.next_deadline().is_none() {
                return;
            }
        }
        panic!("Stage did not settle");
    }
    fn blob(&self, id: BlobId) -> &SceneBlob {
        self.stage
            .frame()
            .blobs
            .iter()
            .find(|b| b.id == id)
            .unwrap()
    }
    fn open(&mut self) {
        let p = self.blob(BlobId::Anchor(Anchor::Dock)).contour.center;
        self.input(Input::Down(p, Gesture::Left));
        self.input(Input::Up(p));
    }
    fn capture(&mut self, stats: Option<&Stats>) -> Result<Pixels> {
        self.gpu.draw(&self.stage, stats)?;
        self.gpu.capture(self.extent)
    }
    fn pixel(&self, image: &Pixels, p: Point) -> [u8; 4] {
        pixel(
            image,
            (p.x * self.scale).floor() as i32,
            (p.y * self.scale).floor() as i32,
        )
    }
}

fn pixel(image: &Pixels, x: i32, y: i32) -> [u8; 4] {
    let x = u32::try_from(x - image.left).unwrap();
    let y = u32::try_from(y - image.top).unwrap();
    assert!(x < image.width && y < image.height);
    let i = ((y * image.width + x) * 4) as usize;
    image.bgra[i..i + 4].try_into().unwrap()
}

#[test]
fn directwrite_numeric_cells_match_the_cached_shaped_run_and_baseline() -> Result<()> {
    let _apartment = Apartment::init()?;
    let layouts = TextLayouts::new()?;
    for style in [TextStyle::Caption, TextStyle::Metric, TextStyle::Kpi] {
        let run = "08:19";
        let metrics = style.metrics();
        let (layout, measured) = layouts.layout(run, text::Face::text(style), f32::MAX, 1)?;
        assert_eq!(layouts.measure(run, style, f32::MAX, 1), measured);
        assert_eq!(
            layouts.layout(run, text::Face::text(style), f32::MAX, 1)?.0,
            layout
        );
        let cells = layouts.measure_cells(run, style, f32::MAX).unwrap();
        assert_eq!(cells.len(), 5);
        let mut glyphs = [DWRITE_CLUSTER_METRICS::default(); 5];
        let mut lines = [DWRITE_LINE_METRICS::default()];
        let mut count = 0;
        let (mut leading, mut trailing, mut minimum) = (0., 0., 0.);
        // SAFETY: All outputs have room for this five-cluster single-line run.
        unsafe {
            layout.GetClusterMetrics(Some(&mut glyphs), &mut count)?;
            assert_eq!(count, 5);
            layout.GetLineMetrics(Some(&mut lines), &mut count)?;
            layout.GetCharacterSpacing(0, &mut leading, &mut trailing, &mut minimum, None)?;
        }
        assert_eq!(count, 1);
        assert!((leading + trailing - metrics.tracking * metrics.size).abs() < 0.001);
        assert!((lines[0].height - metrics.line_height).abs() < 0.01);
        assert!(
            lines[0].baseline > metrics.line_height * 0.5
                && lines[0].baseline < metrics.line_height
        );
        let mut offset = 0.;
        for ((x, width), glyph) in cells.iter().zip(glyphs) {
            assert!((x - offset).abs() < 0.01);
            assert!((width - glyph.width).abs() < 0.01);
            offset += glyph.width;
        }
        assert!((offset - measured.width).abs() < 0.01);
        for i in [1, 3, 4] {
            assert!((cells[0].1 - cells[i].1).abs() < 0.01);
        }
        assert!(
            layouts
                .measure_cells(run, style, measured.width - 1.)
                .is_none()
        );
    }
    assert!(
        layouts
            .measure_cells("0\n8", TextStyle::Kpi, 200.)
            .is_none()
    );
    layouts.check()
}

#[test]
fn dpi_changes_reuse_the_compact_chain_and_keep_the_stroke_one_physical_pixel() -> Result<()> {
    let mut d = Desktop::new(1., false)?;
    d.activity("first", 1, ActivityViews::default());
    let mut identity = None;
    let mut old_target = None;
    let mut first_frame = None;
    for scale in [1., 1.5, 1., 2., 1.] {
        if d.scale != scale {
            d.gpu.set_scale(scale);
            d.scale = scale;
            let area = Rect::new(0., 0., d.extent.0 as f32 / scale, d.extent.1 as f32 / scale);
            d.input(Input::Viewport(Viewport {
                monitor: area,
                work: area,
            }));
        }
        d.settle();
        let image = d.capture(None)?;
        let c = &d.stage.frame().clusters[0];
        let s = &d.gpu.pool[d.gpu.order[0]];
        let target = s.buffers.as_ref().unwrap().content_layers().target(0);
        let pair = (s.chain.clone(), s.visual.clone());
        assert_eq!(&pair, identity.get_or_insert_with(|| pair.clone()));
        if let Some(previous) = old_target.replace(target.clone()) {
            assert_ne!(&previous, target);
        }
        let mut dpi = (0., 0.);
        // SAFETY: The fixture owns this composition swap chain and its device.
        let desc = unsafe {
            target.GetDpi(&mut dpi.0, &mut dpi.1);
            s.chain.GetDesc1()?
        };
        assert_eq!(dpi, (scale * 96., scale * 96.));
        assert_eq!((desc.Width, desc.Height), s.size);
        assert_eq!(desc.BufferCount, 3);
        assert!(matches!(
            desc.SwapEffect,
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL | DXGI_SWAP_EFFECT_FLIP_DISCARD
        ));
        assert_eq!(desc.AlphaMode, DXGI_ALPHA_MODE_PREMULTIPLIED);
        assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(s.size, c.bucket(scale));
        assert!(s.size.0.is_multiple_of(64) && s.size.1.is_multiple_of(64));
        let x = (d.extent.0 / 2) as i32;
        let top = (8. * scale) as i32;
        let bottom = (42. * scale) as i32;
        assert!((44..=47).contains(&pixel(&image, x, top)[0]));
        assert_eq!(pixel(&image, x, top + 1), [0, 0, 0, 255]);
        assert!((20..=22).contains(&pixel(&image, x, bottom - 1)[0]));
        assert!(pixel(&image, x, bottom + 1)[3] > pixel(&image, x, bottom + 6)[3]);
        if scale == 1. {
            assert_eq!(
                &image.bgra,
                first_frame.get_or_insert_with(|| image.bgra.clone())
            );
        }
    }
    Ok(())
}

#[test]
fn expanded_shadow_matches_both_gaussian_layers_after_rebuilding_the_pipeline() -> Result<()> {
    let mut old = None;
    for _ in 0..2 {
        let mut d = Desktop::new(1.5, false)?;
        d.activity("first", 1, ActivityViews::default());
        d.settle();
        d.open();
        d.settle();
        let r = d.blob(BlobId::Expanded(Anchor::Dock)).contour.rect();
        assert_eq!(r.height, 144.);
        let image = d.capture(None)?;
        let bottom = (r.bottom() * d.scale).round() as i32;
        let x = (r.midpoint().x * d.scale).round() as i32;
        for (dy, expected) in [
            (0, 111),
            (3, 96),
            (12, 61),
            (15, 55),
            (19, 48),
            (42, 14),
            (55, 4),
            (66, 0),
        ] {
            let alpha = pixel(&image, x, bottom + dy)[3];
            assert!(
                alpha.abs_diff(expected) <= 2,
                "offset {dy}, alpha {alpha}, expected {expected}"
            );
        }
        if let Some(bytes) = &old {
            assert_eq!(&image.bgra, bytes);
        }
        old = Some(image.bgra);
    }
    Ok(())
}

fn read_first_layer(d: &Desktop) -> Result<Pixels> {
    let surface = &d.gpu.pool[d.gpu.order[0]];
    let origin = surface.offset.unwrap();
    let view = &surface.buffers.as_ref().unwrap().content_layers().view;
    // SAFETY: 着色器视图持有此设备上的内容纹理。
    let source = unsafe { view.GetResource()?.cast()? };
    Ok(Pixels {
        left: origin.0.round() as i32,
        top: origin.1.round() as i32,
        ..d.gpu.pipeline.readback(&source)?
    })
}

#[test]
fn sdf_discards_stats_ink_painted_outside_the_idle_blob() -> Result<()> {
    let mut d = Desktop::new(1., false)?;
    d.settle();
    let stats = Stats {
        frame: 123456789,
        interval_ms: 6.94,
        fps: 144.,
        dropped: 1,
        ..Default::default()
    };
    let frame = d.capture(Some(&stats))?;
    let contour = d.blob(BlobId::Anchor(Anchor::Dock)).contour;
    let layer = read_first_layer(&d)?;
    let mut bound = [None];
    // SAFETY: One output slot receives the shader view currently bound to t0.
    unsafe {
        d.gpu
            .pipeline
            .context
            .PSGetShaderResources(0, Some(&mut bound));
    }
    assert!(bound[0].is_none());
    let mut unmasked = 0;
    let mut masked = 0;
    for y in frame.top..frame.top + frame.height as i32 {
        for x in frame.left..frame.left + frame.width as i32 {
            let bgra = pixel(&layer, x, y);
            if bgra[0] <= 80 {
                continue;
            }
            let sdf = contour.sdf(Point::new(x as f32 + 0.5, y as f32 + 0.5));
            let out = pixel(&frame, x, y);
            if sdf > 1. {
                assert_eq!(&out[..3], &[0; 3]);
                masked += 1;
            } else if sdf < -2. {
                assert!(out[0].abs_diff(bgra[0]) <= 1);
                unmasked += 1;
            }
        }
    }
    assert!(
        masked > 10 && unmasked > 10,
        "raw glyph pixels inside={unmasked} outside={masked}"
    );
    Ok(())
}

#[test]
fn attached_expansion_couples_its_anchor_and_reduced_motion_paints_in_z_order() -> Result<()> {
    let red = View::canvas(
        24.,
        16.,
        vec![CanvasOp::Rect {
            rect: Rect::new(0., 0., 24., 16.),
            corner: 0.,
            color: Color::rgb(0xff0000).into(),
        }],
    );
    for reduced in [false, true] {
        let mut d = Desktop::new(1., false)?;
        d.activity(
            "first",
            1,
            ActivityViews {
                compact_leading: Some(red.clone()),
                ..Default::default()
            },
        );
        d.settle();
        let original = d.capture(None)?;
        let mut ink = None;
        d.stage.draw_commands(|c| {
            if matches!(c.paint, Paint::Canvas(_)) {
                ink = Some(c.rect.midpoint());
            }
        });
        let ink = ink.unwrap();
        assert_eq!(d.pixel(&original, ink), [0, 0, 255, 255]);
        d.open();
        d.advance(Duration::from_millis(1));
        if reduced {
            d.input(Input::ReducedMotion(true));
            let upper = d.blob(BlobId::Expanded(Anchor::Dock)).contour;
            assert!(upper.sdf(ink) < -2.);
            let image = d.capture(None)?;
            assert_eq!(
                d.pixel(&image, ink),
                [0, 0, 0, 255],
                "upper opaque body covers lower Canvas"
            );
        }
        d.settle();
        let image = d.capture(None)?;
        let a = d.blob(BlobId::Anchor(Anchor::Dock)).contour;
        let b = d.blob(BlobId::Expanded(Anchor::Dock)).contour;
        let gap = Point::new(a.center.x, (a.rect().bottom() + b.rect().y) * 0.5);
        assert!(a.sdf(gap) > 0. && b.sdf(gap) > 0.);
        let cluster = &d.stage.frame().clusters[0];
        assert_eq!(cluster.blobs().len(), 2);
        let alpha = d.pixel(&image, gap)[3];
        if reduced {
            assert!(cluster.couplings().is_empty() && alpha < 230);
        } else {
            assert!(cluster.couplings().iter().any(|e| e.k > 0.) && alpha > 245);
        }
    }
    Ok(())
}

#[test]
fn dock_translation_across_the_top_bleed_only_moves_the_visual() -> Result<()> {
    let mut d = Desktop::new(1.5, false)?;
    d.settle();
    let original = d.capture(None)?;
    let presents = d.gpu.presents;
    let monitor = Rect::new(0., 0., 952., 512.);
    // 3 DIP 时顶边在 16.5 px，画布原点在 -55.5 px，两者须往同一侧对齐。
    for top in [80., 3., 0.] {
        d.input(Input::Viewport(Viewport {
            monitor,
            work: Rect::new(0., top, monitor.width, monitor.height - top),
        }));
        for _ in 0..180 {
            if d.advance(Duration::from_millis(7)) {
                d.gpu.draw(&d.stage, None)?;
            }
            if d.stage.is_settled() {
                break;
            }
        }
        assert!(d.stage.is_settled());
        let s = &d.gpu.pool[d.gpu.order[0]];
        assert_eq!(
            s.offset.unwrap().1,
            ((top + 8.) * d.scale).round() - 48. * d.scale
        );
        assert_eq!(d.gpu.presents, presents);
    }
    assert_eq!(d.capture(None)?.bgra, original.bgra);
    Ok(())
}

#[test]
fn a_static_cluster_skips_present_while_another_cluster_animates() -> Result<()> {
    let mut d = Desktop::new(1., false)?;
    let id = ActivityId::new("test", "parked");
    d.restore(vec![id.clone()], 0.22, 0.75);
    d.activity("parked", 1, ActivityViews::default());
    d.activity("dock", 2, ActivityViews::default());
    d.settle();
    d.capture(None)?;
    let parked = BlobId::Anchor(d.stage.anchor_for(&id).unwrap());
    let index = d
        .gpu
        .pool
        .iter()
        .position(|s| s.members.contains(&parked))
        .unwrap();
    assert_eq!(d.gpu.order.len(), 2);
    let baseline = d.gpu.pool[index].presents;
    let total = d.gpu.presents;
    let primary = *d.gpu.order.iter().find(|i| **i != index).unwrap();
    let initial = d.gpu.pool[primary].size;
    d.open();
    for _ in 0..180 {
        if d.advance(Duration::from_millis(7)) {
            d.gpu.draw(&d.stage, None)?;
        }
    }
    let expanded = d.gpu.pool[primary].size;
    assert!(expanded.0 > initial.0 && expanded.1 > initial.1);
    assert_eq!(d.gpu.pool[index].presents, baseline);
    assert!(d.gpu.presents > total);
    d.input(Input::OutsideDown);
    let mut deferred = false;
    for _ in 0..180 {
        if !d.advance(Duration::from_millis(7)) {
            continue;
        }
        d.gpu.draw(&d.stage, None)?;
        let ci = d.gpu.order.iter().position(|&i| i == primary).unwrap();
        let c = &d.stage.frame().clusters[ci];
        if !c.settled && c.bucket(1.).1 < expanded.1 {
            assert!(d.gpu.pool[primary].size.1 >= expanded.1);
            deferred = true;
        }
    }
    assert!(deferred && d.stage.is_settled());
    assert_eq!(d.gpu.pool[primary].size, initial);
    assert_eq!(d.gpu.pool[index].presents, baseline);
    let before = d.gpu.presents;
    for _ in 0..5 {
        assert!(!d.advance(Duration::from_millis(100)));
        d.gpu.draw(&d.stage, None)?;
    }
    assert_eq!(d.gpu.presents, before);
    Ok(())
}

#[test]
#[ignore = "requires an unoccluded desktop exposing DXGI display statistics"]
fn visible_chain_reports_advancing_present_and_refresh_counts() -> Result<()> {
    let mut d = Desktop::new(1., false)?;
    d.activity("first", 1, ActivityViews::default());
    d.settle();
    d.window.visible(true);
    d.open();
    let mut first = None;
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        d.advance(Duration::from_millis(7));
        d.gpu.draw(&d.stage, Some(&Stats::default()))?;
        // SAFETY: Wait for one visible DWM composition before comparing its counters.
        unsafe { DwmFlush()? };
        match d.gpu.statistics() {
            Ok(Some((_, s))) => {
                let base = first.get_or_insert(s);
                if s.PresentCount > base.PresentCount
                    && s.PresentRefreshCount > base.PresentRefreshCount
                    && s.SyncQPCTime > base.SyncQPCTime
                {
                    return Ok(());
                }
            }
            Err(e) if e.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT => first = None,
            Err(e) => return Err(e),
            Ok(None) => {}
        }
    }
    panic!("driver did not report displayed and refreshed frames");
}

#[test]
fn fade_keeps_one_crisp_title_without_a_scratch_bitmap() -> Result<()> {
    use island_core::view::ContentTransition;
    let mut d = Desktop::new(1.5, false)?;
    let title = |name| ActivityViews {
        compact_leading: Some(
            View::text_with(
                name,
                TextStyle::Subtitle,
                Some(Color::TEXT_PRIMARY),
                Some(ContentTransition::Fade),
            )
            .key("title"),
        ),
        ..Default::default()
    };
    d.activity("first", 1, title("08:08"));
    d.settle();
    d.capture(None)?;
    d.activity("first", 1, title("00:00"));
    for ms in [16, 24, 40] {
        d.advance(Duration::from_millis(ms));
        let image = d.capture(None)?;
        let buffers = d.gpu.pool[d.gpu.order[0]].buffers.as_ref().unwrap();
        assert!(buffers.content_layers().scratch.get().is_none());
        // 该胶囊只有标题，黑底和内描边达不到这个对比度。
        assert!(image.bgra.as_chunks::<4>().0.iter().any(|p| p[0] > 140));
    }
    Ok(())
}

#[test]
fn rigid_detached_translation_changes_only_the_integer_visual_offset() -> Result<()> {
    let mut d = Desktop::new(1.25, false)?;
    let id = ActivityId::new("test", "parked");
    d.restore(vec![id.clone()], 0.25, 0.65);
    d.activity(
        "parked",
        1,
        ActivityViews {
            compact_leading: Some(View::text("17", TextStyle::Metric)),
            ..Default::default()
        },
    );
    d.settle();
    d.capture(None)?;
    let blob = BlobId::Anchor(d.stage.anchor_for(&id).unwrap());
    let idx = d
        .gpu
        .pool
        .iter()
        .position(|s| s.members.contains(&blob))
        .unwrap();
    let start = d.blob(blob).contour.center;
    let baseline = d.gpu.pool[idx].presents;
    let old = d.gpu.pool[idx].offset.unwrap();
    d.restore(vec![id], 0.47, 0.75);
    for _ in 0..180 {
        d.advance(Duration::from_millis(7));
        d.gpu.draw(&d.stage, None)?;
        let (x, y) = d.gpu.pool[idx].offset.unwrap();
        assert_eq!((x.fract(), y.fract()), (0., 0.));
        if d.stage.is_settled() {
            break;
        }
    }
    assert!(d.stage.is_settled());
    let s = &d.gpu.pool[idx];
    assert!(d.blob(blob).contour.center.x > start.x + 20.);
    let new = s.offset.unwrap();
    assert!(new.0 > old.0 + 20.);
    assert_eq!(
        s.presents, baseline,
        "rigid translation must only commit DComp offsets"
    );
    Ok(())
}

fn paint_first_layer(
    d: &mut Desktop,
    mut select: impl FnMut(&mut island_core::DrawCommand<'_>) -> bool,
) -> Result<Pixels> {
    let surface = &d.gpu.pool[d.gpu.order[0]];
    let origin = surface.offset.unwrap();
    let layers = surface.buffers.as_ref().unwrap().content_layers();
    let mut result = Ok(());
    // SAFETY: The test paints selected DrawCommands from Stage into its own
    // offscreen target and unbinds it before mapping the D3D11 staging copy.
    unsafe {
        let painter = &mut d.gpu.pipeline.painter;
        painter.dc.SetTarget(layers.target(0));
        painter.dc.BeginDraw();
        painter.dc.Clear(None);
        d.stage.draw_commands(|mut c| {
            if result.is_ok() && select(&mut c) {
                result = painter.command(c, (origin.0 / d.scale, origin.1 / d.scale), layers, 0);
            }
        });
        painter.dc.EndDraw(None, None)?;
        painter.dc.SetTarget(None);
    }
    result?;
    read_first_layer(d)
}

fn digit_layer(d: &mut Desktop, which: usize, mask: bool) -> Result<(Pixels, Rect)> {
    let mut index = 0;
    let mut window = None;
    let image = paint_first_layer(d, |c| {
        let Some(w) = c.digit_window else {
            return false;
        };
        let selected = index == which;
        index += 1;
        if selected {
            assert_eq!(c.blur, 0.);
            window = Some(w);
            if !mask {
                c.digit_window = None;
            }
        }
        selected
    })?;
    Ok((image, window.expect("rolling glyph")))
}

#[test]
fn moving_text_snaps_only_its_baseline_even_at_a_fractional_scale() -> Result<()> {
    let mut d = Desktop::new(1.25, false)?;
    d.activity(
        "title",
        1,
        ActivityViews {
            compact_leading: Some(View::text("H8", TextStyle::Title)),
            ..Default::default()
        },
    );
    d.settle();
    d.capture(None)?;
    // 在一个物理像素内平移。缩放中的基线也只有两个落点，横向字距仍保留亚像素精度。
    for (vertical, scale) in [(true, 1.), (true, 1.025), (true, 0.82), (false, 1.)] {
        let mut samples = std::collections::HashSet::new();
        for step in 0..=8 {
            let image = paint_first_layer(&mut d, |c| {
                c.scale = scale;
                let delta = step as f32 / (8. * 1.25);
                if vertical {
                    c.rect.y += delta;
                } else {
                    c.rect.x += delta;
                }
                true
            })?;
            samples.insert(image.bgra);
        }
        if vertical {
            assert_eq!(samples.len(), 2, "scale={scale}");
        } else {
            assert!(samples.len() > 2);
        }
    }
    Ok(())
}

#[test]
fn gaussian_blur_preserves_the_centroid_of_fixed_white_geometry() -> Result<()> {
    fn centroid(p: &Pixels) -> (f64, f64) {
        let (mut weight, mut x, mut y) = (0., 0., 0.);
        for (i, px) in p.bgra.as_chunks::<4>().0.iter().enumerate() {
            let mass = f64::from(px[3]);
            weight += mass;
            x += ((i % p.width as usize) as f64 + 0.5) * mass;
            y += ((i / p.width as usize) as f64 + 0.5) * mass;
        }
        assert!(weight > 10000., "white rectangle has no ink");
        (x / weight, y / weight)
    }
    for scale in [1., 1.5, 2.] {
        let mut d = Desktop::new(scale, false)?;
        let shape = View::canvas(
            32.,
            24.,
            vec![CanvasOp::Rect {
                rect: Rect::new(7., 5., 18., 14.),
                corner: 0.,
                color: Color::TEXT_PRIMARY.into(),
            }],
        );
        d.activity(
            "first",
            1,
            ActivityViews {
                compact_leading: Some(shape),
                ..Default::default()
            },
        );
        d.settle();
        d.capture(None)?;
        let plain = paint_first_layer(&mut d, |c| matches!(c.paint, Paint::Canvas(_)))?;
        let (x, y) = centroid(&plain);
        for sigma in [1., 2., 4.] {
            let blurred = paint_first_layer(&mut d, |c| {
                c.blur = sigma;
                matches!(c.paint, Paint::Canvas(_))
            })?;
            let (bx, by) = centroid(&blurred);
            assert!(
                (x - bx).abs() <= 1. && (y - by).abs() <= 1.,
                "scale={scale}, sigma={sigma}, centroid=({x:.2},{y:.2})->({bx:.2},{by:.2})"
            );
            assert!(
                blurred
                    .bgra
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(plain.bgra.as_chunks::<4>().0)
                    .any(|(soft, hard)| soft[3] > 10 && hard[3] == 0),
                "Gaussian blur should spread beyond the source"
            );
        }
    }
    Ok(())
}

#[test]
fn numeric_glyphs_fade_through_four_dip_at_both_window_edges() -> Result<()> {
    use island_core::view::ContentTransition;
    let mut d = Desktop::new(1.5, false)?;
    let digits = |s| ActivityViews {
        compact_leading: Some(
            View::text_with(
                s,
                TextStyle::Kpi,
                Some(Color::TEXT_PRIMARY),
                Some(ContentTransition::Numeric),
            )
            .key("left"),
        ),
        ..Default::default()
    };
    d.activity("first", 1, digits("0"));
    d.settle();
    d.capture(None)?;
    d.activity("first", 1, digits("8"));
    let mut covered = [0; 3];
    for ms in [25, 20, 20, 25, 25] {
        d.advance(Duration::from_millis(ms));
        d.capture(None)?;
        let mut count = 0;
        d.stage
            .draw_commands(|c| count += usize::from(c.digit_window.is_some()));
        for i in 0..count {
            let (reference, w) = digit_layer(&mut d, i, false)?;
            let (masked, _) = digit_layer(&mut d, i, true)?;
            for y in (w.y * d.scale).ceil() as i32 - 3..(w.bottom() * d.scale).floor() as i32 + 3 {
                for x in (w.x * d.scale).floor() as i32 - 3..(w.right() * d.scale).ceil() as i32 + 3
                {
                    let alpha = pixel(&reference, x, y)[3];
                    if alpha < 5 {
                        continue;
                    }
                    let py = (y as f32 + 0.5) / d.scale;
                    let gradient = |y: f32| ((y - w.y).min(w.bottom() - y) / 4.).clamp(0., 1.);
                    let gain = gradient(py);
                    // The opacity brush is filtered at the target's physical DPI.
                    let aa = 0.5 / d.scale;
                    let ends = [gradient(py - aa), gradient(py + aa)];
                    let lo = (f32::from(alpha) * ends[0].min(ends[1])).floor() as u8;
                    let hi = (f32::from(alpha) * ends[0].max(ends[1])).ceil() as u8;
                    let actual = pixel(&masked, x, y)[3];
                    assert!(
                        (lo.saturating_sub(2)..=hi.saturating_add(2)).contains(&actual),
                        "x={x}, y={py}, window={w:?}, base={alpha}, gain={gain}, actual={actual}, expected={lo}..{hi}"
                    );
                    if (0.15..0.85).contains(&gain) {
                        covered[usize::from(py > w.midpoint().y)] += 1;
                    }
                    if gain == 1. {
                        covered[2] += 1;
                    }
                }
            }
        }
    }
    assert!(
        covered.into_iter().all(|n| n > 5),
        "upper/lower/middle={covered:?}"
    );
    Ok(())
}

#[test]
fn detached_liquid_bridge_matches_hit_region_and_shader_then_fuses_at_the_drop_slot() -> Result<()>
{
    use crate::{native::Display, region::InputRegion};
    use island_core::geometry::smooth_min;
    use windows::Win32::Graphics::Gdi::{
        CreateRectRgn, DeleteObject, GetWindowRgn, PtInRegion, RGN_ERROR,
    };

    let mut d = Desktop::new(2., false)?;
    let left = d.activity("moving", 2, ActivityViews::default());
    let right = d.activity("parked", 1, ActivityViews::default());
    d.restore(vec![left.clone()], 0.25, 0.75);
    d.restore(vec![right.clone()], 0.73, 0.62);
    d.settle();
    let moving = BlobId::Anchor(d.stage.anchor_for(&left).unwrap());
    let target = BlobId::Anchor(d.stage.anchor_for(&right).unwrap());
    assert_ne!(moving, target);
    let from = d.blob(moving).contour.center;
    let parked = d.blob(target).contour.center;
    let to = Point::new(parked.x - 8., parked.y + 39.);
    d.input(Input::Down(from, Gesture::Left));
    d.input(Input::Move(to));
    d.settle();
    let image = d.capture(None)?;
    let frame = d.stage.frame();
    let c = frame
        .clusters
        .iter()
        .find(|c| c.blobs().iter().any(|&i| frame.blobs[i].id == target))
        .unwrap();
    assert_eq!(c.blobs().len(), 2);
    let [edge] = c.couplings() else {
        panic!("only the nearest Detached Blob should share a liquid bridge");
    };
    let linked = [edge.a, edge.b].map(|i| frame.blobs[c.blobs()[usize::from(i)]].id);
    assert!(linked.contains(&target) && linked.contains(&moving));
    let a = d.blob(target).contour;
    let b = d.blob(moving).contour;
    let px = (parked.x * d.scale) as i32;
    let py = ((a.rect().bottom() + b.rect().y) * 0.5 * d.scale) as i32;
    let p = Point::new((px as f32 + 0.5) / d.scale, (py as f32 + 0.5) / d.scale);
    let (da, db) = (a.sdf(p), b.sdf(p));
    let combined = smooth_min(da, db, edge.k);
    assert!(
        da > 0. && db > 0. && combined < -1.,
        "gap=({da},{db}), field={combined}"
    );
    let rect = RECT {
        right: d.extent.0 as i32,
        bottom: d.extent.1 as i32,
        ..Default::default()
    };
    let display = Display {
        rect,
        work: rect,
        scale: d.scale,
        hz: 144,
    };
    let input = Window::new(w!("Island liquid bridge HRGN"), Default::default(), rect)?;
    InputRegion::default().update(&input, display, frame)?;
    // SAFETY: GetWindowRgn returns an independent copy into the owned HRGN.
    // Read our pixel's membership before deleting that copy.
    let in_region = unsafe {
        let mut window_rect = RECT::default();
        GetWindowRect(input.0, &mut window_rect)?;
        let copy = CreateRectRgn(0, 0, 0, 0);
        assert!(!copy.is_invalid());
        let result = GetWindowRgn(input.0, copy);
        let hit = PtInRegion(copy, px - window_rect.left, py - window_rect.top).as_bool();
        let _ = DeleteObject(copy.into());
        assert_ne!(result, RGN_ERROR);
        hit
    };
    let alpha = pixel(&image, px, py)[3];
    let hit = d.stage.hit_test(p).is_some();
    assert!(
        hit && in_region && alpha >= 250,
        "sample {p:?}, field={combined:.3}, hit={hit}, HRGN={in_region}, alpha={alpha}"
    );
    d.input(Input::Up(to));
    d.settle();
    let fused = d.capture(None)?;
    assert_eq!(
        d.stage.frame().blobs.len(),
        2,
        "Idle Dock and one fused Detached Blob"
    );
    assert_eq!(d.stage.frame().clusters.len(), 2);
    let dock = BlobId::Anchor(Anchor::Dock);
    assert!(d.blob(dock).contour.rect().bottom() < a.rect().y);
    assert_eq!(d.stage.anchor_for(&left), d.stage.anchor_for(&right));
    let ids: Vec<_> = d.stage.segments(&target).map(|s| s.owner.clone()).collect();
    assert_eq!(
        ids,
        [
            island_core::arbiter::Owner::Activity(left),
            island_core::arbiter::Owner::Activity(right)
        ]
    );
    assert_eq!(
        d.pixel(&fused, d.blob(target).contour.center),
        [0, 0, 0, 255]
    );
    Ok(())
}

#[test]
#[ignore = "run this test alone to isolate process-wide GPU and handle counters"]
fn fifty_detach_fuse_cycles_reuse_gpu_pool_and_windows_handles() -> Result<()> {
    use crate::{native::Display, region::InputRegion};
    use island_core::stage::StageEvent;
    use std::time::SystemTime;
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, GetLastError, SetLastError},
        System::Threading::{
            GR_GDIOBJECTS, GR_GDIOBJECTS_PEAK, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
            GetProcessHandleCount,
        },
        UI::Input::Ime::ImmDisableIME,
    };

    fn settle_on_desktop(
        d: &mut Desktop,
        input: &Window,
        display: Display,
        region: &mut InputRegion,
    ) -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, WM_QUIT,
        };
        for _ in 0..240 {
            let mut msg = MSG::default();
            // SAFETY: Service messages on the owning STA just as in the production
            // frame loop, including COM and compositor callbacks during a long run.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    assert_ne!(msg.message, WM_QUIT);
                    DispatchMessageW(&msg);
                }
            }
            if d.advance(Duration::from_nanos(1_000_000_000 / 60)) {
                d.gpu.draw(&d.stage, None)?;
                if !d.stage.capturing() {
                    region.update(input, display, d.stage.frame())?;
                }
            }
            if d.stage.is_settled() && d.stage.next_deadline().is_none() {
                return Ok(());
            }
        }
        panic!("Stage did not settle during drag cycle");
    }

    #[derive(Debug)]
    struct Usage {
        process: u32,
        gdi: u32,
        user: u32,
        local: Option<u64>,
        nonlocal: Option<u64>,
    }

    fn usage(gpu: &Renderer, fence: &ID3D11Query) -> Result<Usage> {
        // SAFETY: Finish this test's D3D queue and DComp commit before querying
        // the current process and node zero of the same DXGI adapter.
        unsafe {
            gpu.pipeline.context.End(fence);
            gpu.pipeline.context.Flush();
            let start = Instant::now();
            let mut done = 0_u32;
            while done == 0 {
                gpu.pipeline.context.GetData(
                    fence,
                    Some((&raw mut done).cast()),
                    size_of_val(&done) as u32,
                    0,
                )?;
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "diagnostic GPU fence timed out"
                );
                if done == 0 {
                    std::thread::yield_now();
                }
            }
            gpu.composition.WaitForCommitCompletion()?;
            DwmFlush()?;
            windows::Win32::Graphics::Gdi::GdiFlush().ok()?;
            let process = GetCurrentProcess();
            let adapter = gpu
                .pipeline
                .device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .cast::<IDXGIAdapter3>()?;
            let used = |segment| {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                adapter
                    .QueryVideoMemoryInfo(0, segment, &mut info)
                    .ok()
                    .map(|()| info.CurrentUsage)
            };
            let local = used(DXGI_MEMORY_SEGMENT_GROUP_LOCAL);
            let nonlocal = used(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL);
            drop(adapter);
            // SetWindowRgn 把 HRGN 交给 USER32 后进程可不持有任何 GDI 对象。
            // 零值也可能表示查询失败，须核对错误码和本轮进程确实出现过的峰值。
            SetLastError(ERROR_SUCCESS);
            let gdi = GetGuiResources(process, GR_GDIOBJECTS);
            if gdi == 0 {
                GetLastError().ok()?;
                assert_ne!(GetGuiResources(process, GR_GDIOBJECTS_PEAK), 0);
            }
            let user = GetGuiResources(process, GR_USEROBJECTS);
            let mut handles = 0;
            GetProcessHandleCount(process, &mut handles)?;
            Ok(Usage {
                process: handles,
                gdi,
                user,
                local,
                nonlocal,
            })
        }
    }

    // Win32k recorded a worker's default input context raising USER from 18 to 19
    // after 164 s, then releasing it on exit. Drag/fuse only uses pointer input.
    // SAFETY: This test owns its process and has not created an apartment or HWND.
    unsafe { ImmDisableIME(u32::MAX) }.ok()?;
    let mut d = Desktop::new(1., false)?;
    d.gpu.capture = false;
    let rect = RECT {
        right: d.extent.0 as i32,
        bottom: d.extent.1 as i32,
        ..Default::default()
    };
    let display = Display {
        rect,
        work: rect,
        scale: d.scale,
        hz: 60,
    };
    let input = Window::new(
        w!("Island HRGN resource stability"),
        Default::default(),
        rect,
    )?;
    let mut region = InputRegion::default();
    let id = d.activity(
        "first",
        1,
        ActivityViews {
            compact_leading: Some(View::text("17", TextStyle::Metric)),
            ..Default::default()
        },
    );
    // SAFETY: This event query uses the fixture's device and immediate context.
    let fence = unsafe {
        created(|out| {
            d.gpu.pipeline.device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    ..Default::default()
                },
                Some(out),
            )
        })?
    };
    let landing = Point::new(260., 260.);
    let dock = display.viewport().dock();
    settle_on_desktop(&mut d, &input, display, &mut region)?;
    let cycle = |d: &mut Desktop, region: &mut InputRegion| -> Result<()> {
        for (start, end, park) in [
            (
                d.blob(BlobId::Anchor(Anchor::Dock)).contour.center,
                landing,
                true,
            ),
            (landing, dock, false),
        ] {
            d.input(Input::Down(start, Gesture::Left));
            d.input(Input::Move(end));
            assert!(d.stage.capturing());
            settle_on_desktop(d, &input, display, region)?;
            d.input(Input::Up(end));
            settle_on_desktop(d, &input, display, region)?;
            assert!(!d.stage.capturing());
            assert_eq!(
                matches!(d.stage.anchor_for(&id), Some(Anchor::Detached(_))),
                park
            );
            assert_eq!(d.gpu.order.len(), if park { 2 } else { 1 });
            assert!(d.stage.drain_events().any(
                |e| matches!(e,StageEvent::Placements(groups) if groups.iter().any(|g| g.members.contains(&id))==park)
            ));
        }
        Ok(())
    };
    let pool = |gpu: &Renderer| -> Result<Vec<_>> {
        gpu.pool
            .iter()
            .map(|s| {
                let buffers = s
                    .buffers
                    .as_ref()
                    .expect("warmed surface has render resources");
                assert!(buffers.readback.is_none());
                // SAFETY: The surface owns the swap chain and its current description.
                let desc = unsafe { s.chain.GetDesc1()? };
                assert_eq!((desc.Width, desc.Height), s.size);
                Ok((
                    s.chain.as_raw() as usize,
                    s.visual.as_raw() as usize,
                    s.size,
                    desc.BufferCount,
                    buffers.content_layers().count,
                ))
            })
            .collect()
    };

    const CYCLES: usize = 50;
    let start = Instant::now();
    let sample = |gpu: &Renderer| -> Result<_> {
        let counts = usage(gpu, &fence)?;
        let unix_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        Ok(((start.elapsed(), unix_ms), counts))
    };
    // Compare identical, settled scene and pool states at the three checkpoints.
    for _ in 0..5 + CYCLES {
        cycle(&mut d, &mut region)?;
    }
    let (t55, at55) = sample(&d.gpu)?;
    let pool55 = pool(&d.gpu)?;
    for _ in 0..CYCLES {
        cycle(&mut d, &mut region)?;
    }
    let (t105, at105) = sample(&d.gpu)?;
    let pool105 = pool(&d.gpu)?;
    let first = d.gpu.presents;
    for _ in 0..CYCLES {
        cycle(&mut d, &mut region)?;
    }
    let (t155, at155) = sample(&d.gpu)?;
    let pool155 = pool(&d.gpu)?;
    for (round, (elapsed, unix_ms), counts) in
        [(55, t55, &at55), (105, t105, &at105), (155, t155, &at155)]
    {
        println!(
            "cycle={round} elapsed={elapsed:?} unix_ms={unix_ms} pid={} usage={counts:?}",
            std::process::id()
        );
    }
    let buckets: Vec<_> = pool155
        .iter()
        .map(|&(_, _, size, buffers, targets)| (size, buffers, targets))
        .collect();
    println!(
        "50 detach/fuse cycles, presents={}, (bucket, swap buffers, D2D layers)={buckets:?}",
        d.gpu.presents - first
    );
    assert_eq!(pool55.len(), 2);
    assert_eq!(
        pool55, pool105,
        "swap-chain identities and capacities at cycle 105"
    );
    assert_eq!(
        pool55, pool155,
        "swap-chain identities and capacities at cycle 155"
    );
    assert!(
        [&at55, &at105, &at155]
            .iter()
            .all(|s| s.user > 0 && s.process > 0)
    );
    assert!(
        at155.process <= at105.process && at155.user <= at105.user,
        "105: {at105:?}, 155: {at155:?}"
    );
    for (round, baseline) in [(55, &at55), (105, &at105)] {
        assert!(
            at155.gdi <= baseline.gdi,
            "{round}: {baseline:?}, 155: {at155:?}"
        );
        for (first, last) in [
            (baseline.local, at155.local),
            (baseline.nonlocal, at155.nonlocal),
        ] {
            assert_eq!(first.is_some(), last.is_some(), "DXGI segment availability");
            if let (Some(first), Some(last)) = (first, last) {
                assert!(
                    last <= first,
                    "DXGI segment bytes, cycle {round}: {first}, cycle 155: {last}"
                );
            }
        }
    }
    Ok(())
}
