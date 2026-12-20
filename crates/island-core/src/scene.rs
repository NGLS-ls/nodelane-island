//! Animated Blob contours and their bounded SDF clusters.
use crate::{
    SpringPreset as Preset,
    arbiter::Owner,
    geometry::*,
    motion::BoxMotion,
    spring::{Limits, Spring},
    view::{Color, Rect, Size},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Anchor {
    Dock,
    /// Dock 更多中的临时行，不属于 Placement。
    More(u8),
    Detached(GroupId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlobId {
    Anchor(Anchor),
    Expanded(Anchor),
}
/// Runtime identity of a capsule, independent of the lifetime or order of its Activities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupId(pub(crate) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Compact,
    Minimal,
    Overflow(usize),
    Selector,
}

#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub owner: &'a Owner,
    pub kind: SegmentKind,
    pub rect: Rect,
    pub scale: f32,
    pub surface_alpha: f32,
}

/// The host menu in screen DIP. Scale both the surface and its rows about the
/// center of the unscaled bounds. Labels live for the duration of the menu.
#[derive(Clone, Copy, Debug)]
pub struct MenuSnapshot<'a> {
    pub bounds: Rect,
    pub radius: f32,
    pub padding: f32,
    pub row_height: f32,
    pub scale: f32,
    pub opacity: f32,
    pub labels: &'a [std::sync::Arc<str>],
    pub selected: Option<usize>,
    pub pressed: Option<usize>,
}

impl MenuSnapshot<'_> {
    pub fn row_rect(&self, index: usize) -> Rect {
        Rect::new(
            self.bounds.x + self.padding,
            self.bounds.y + self.padding + index as f32 * self.row_height,
            (self.bounds.width - 2. * self.padding).max(0.),
            self.row_height,
        )
    }

    /// The exact animated input contour, shared with the native input region.
    pub fn hit_contour(&self) -> Contour {
        Contour::new(
            crate::motion::scaled(self.bounds, self.bounds.midpoint(), self.scale),
            self.radius * self.scale,
            2.,
        )
    }

    pub(crate) fn row_at(&self, point: Point) -> Option<usize> {
        if self.hit_contour().sdf(point) > 0. {
            return None;
        }
        let center = self.bounds.midpoint();
        let x = center.x + (point.x - center.x) / self.scale;
        let y = center.y + (point.y - center.y) / self.scale;
        (0..self.labels.len()).find(|&i| {
            let row = self.row_rect(i);
            x >= row.x && x < row.right() && y >= row.y && y < row.bottom()
        })
    }
}

/// Centerline of the concentric keyboard focus stroke in screen DIP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FocusRing {
    pub contour: Contour,
    /// Whole-Blob contours share that Blob's physical pixel alignment.
    pub outline_of: Option<BlobId>,
    pub width: f32,
    pub opacity: f32,
}

pub(crate) struct SegmentMotion {
    pub owner: Owner,
    pub kind: SegmentKind,
    pub geom: BoxMotion,
    pub feedback: Spring,
    pub scale: Spring,
}

impl BlobId {
    pub fn anchor(&self) -> &Anchor {
        match self {
            Self::Anchor(a) | Self::Expanded(a) => a,
        }
    }
    pub(crate) fn fullscreen_visible(&self) -> bool {
        matches!(
            self,
            Self::Anchor(Anchor::Dock) | Self::Expanded(Anchor::Dock)
        )
    }
    pub(crate) fn dock(&self) -> bool {
        matches!(self, Self::Anchor(Anchor::Dock))
    }
    pub(crate) fn more(&self) -> bool {
        matches!(self, Self::Anchor(Anchor::More(_)))
    }
    pub(crate) fn moves_with(&self, anchor: Anchor) -> bool {
        *self.anchor() == anchor || anchor == Anchor::Dock && self.more()
    }
    pub(crate) fn detached(&self) -> bool {
        matches!(self, Self::Anchor(Anchor::Detached(_)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    pub offset_y: f32,
    pub sigma: f32,
    pub opacity: f32,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadows {
    pub key: Shadow,
    pub contact: Shadow,
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
fn shadows(t: f32) -> Shadows {
    let (a, b, t) = if t <= 1. {
        (
            [2., 4., 0.22, 1., 1., 0.16],
            [4., 7., 0.28, 1., 1.5, 0.20],
            t.max(0.),
        )
    } else {
        (
            [4., 7., 0.28, 1., 1.5, 0.20],
            [12., 16., 0.40, 2., 3., 0.25],
            (t - 1.).min(1.),
        )
    };
    let channel = |i| Shadow {
        offset_y: mix(a[i], b[i], t),
        sigma: mix(a[i + 1], b[i + 1], t),
        opacity: mix(a[i + 2], b[i + 2], t),
    };
    Shadows {
        key: channel(0),
        contact: channel(3),
    }
}

#[derive(Clone, Debug)]
pub struct SceneBlob {
    pub id: BlobId,
    pub owner: Option<Owner>,
    pub contour: Contour,
    /// 仅锚点本体可在这段实测空隙内接收工作区外的输入。
    pub taskbar_slot: Option<Rect>,
    /// 水平光栅参照（屏幕 DIP）：Dock 按停靠端对齐，其余 Blob 按中心对齐。
    pub raster_x: f32,
    pub opacity: f32,
    pub shadows: Shadows,
    pub stroke: Color,
    /// Top/bottom opacity of the inset stroke.
    pub stroke_alpha: (f32, f32),
    pub interactive: bool,
    /// Changes when local View content needs repainting, independent of Blob translation.
    pub content_revision: u64,
    pub z: (u8, u64),
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Bridge {
    pub target: Option<Anchor>,
    pub connected: bool,
    k: Spring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    Live,
    Absorbed,
    Retiring,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeMotion {
    Resting,
    Stretching,
    Flying,
}

pub(crate) struct Body {
    pub id: BlobId,
    pub owner: Option<Owner>,
    pub geom: BoxMotion,
    pub shape: Preset,
    pub position: Preset,
    pub exponent: Spring,
    pub scale: Spring,
    pub scale_x: Spring,
    pub outline: Spring,
    pub surface_alpha: Spring,
    pub shadow: Spring,
    pub opacity: Spring,
    pub hidden: Spring,
    /// Dock 簇沿停靠边法向移入，Detached Blob 原地淡入。
    pub reveal_offset: f32,
    pub reveal_side: bool,
    pub taskbar_slot: Option<Rect>,
    pub nudge: Spring,
    pub micro: Preset,
    pub presence: Presence,
    pub wait_shape: Option<std::time::Duration>,
    pub stroke: Option<Color>,
    pub z: (u8, u64),
    pub bridge_motion: BridgeMotion,
    pub drop_target: bool,
    pub in_expansion: bool,
    pub dirty: bool,
    pub content_revision: u64,
    pub bridge: Bridge,
    pub merge_into: Option<Anchor>,
    pub segments: Vec<SegmentMotion>,
}

impl Body {
    pub fn invalidate_content(&mut self) {
        self.dirty = true;
        self.content_revision = self.content_revision.wrapping_add(1);
    }

    pub fn remove_motion_effects(&mut self) {
        self.scale.snap(1.);
        self.scale_x.snap(1.);
        self.nudge.snap(0.);
        self.bridge.k.snap(0.);
        for segment in &mut self.segments {
            segment.scale.snap(1.);
        }
    }

    pub fn new(id: BlobId, geom: BoxMotion, shadow: f32) -> Self {
        Self {
            id,
            owner: None,
            geom,
            shape: Preset::MORPH_RETARGET,
            position: Preset::MORPH_RETARGET,
            exponent: Spring::new(2.),
            scale: Spring::new(1.),
            scale_x: Spring::new(1.),
            outline: Spring::new(0.),
            surface_alpha: Spring::new(0.),
            shadow: Spring::new(shadow),
            opacity: Spring::new(1.),
            hidden: Spring::new(1.),
            reveal_offset: 0.,
            reveal_side: false,
            taskbar_slot: None,
            nudge: Spring::new(0.),
            micro: Preset::MICRO,
            presence: Presence::Live,
            wait_shape: None,
            stroke: None,
            z: (0, 0),
            bridge_motion: BridgeMotion::Resting,
            drop_target: false,
            in_expansion: false,
            dirty: true,
            content_revision: 0,
            bridge: Bridge::default(),
            merge_into: None,
            segments: Vec::new(),
        }
    }

    pub fn transform(&self, reduced: bool) -> (Point, f32, f32) {
        let mut center = self.geom.center();
        let visibility = self.hidden.value.clamp(0., 1.);
        let normal = if self.reveal_side {
            &mut center.x
        } else {
            &mut center.y
        };
        *normal -= (1. - visibility) * self.reveal_offset;
        let (mut sx, mut sy) = if reduced {
            (1., 1.)
        } else {
            center.x += self.nudge.value;
            let s = self.scale.value * mix(0.88, 1., visibility);
            (s * self.scale_x.value, s)
        };
        // 在滚轮位移、显隐和弹簧回弹之后约束实际轮廓，墨迹、单元与命中共用同一变换。
        if let Some(r) = self.taskbar_slot.filter(|r| self.geom.y.target >= r.y) {
            let w = self.geom.width.value.max(1.);
            let h = self.geom.height.value.max(1.);
            sx = sx.min(r.width / w);
            sy = sy.min(r.height / h);
            let dx = w * sx * 0.5;
            let dy = h * sy * 0.5;
            center.x = center.x.max(r.x + dx).min(r.right() - dx);
            center.y = center.y.max(r.y + dy).min(r.bottom() - dy);
        }
        (center, sx, sy)
    }

    pub fn contour(&self, reduced: bool) -> Contour {
        let (center, sx, sy) = self.transform(reduced);
        let size = Size::new(
            self.geom.width.value.max(0.) * sx,
            self.geom.height.value.max(0.) * sy,
        );
        Contour::new(
            Rect::around(center, size),
            (self.geom.radius.value * sy).max(0.),
            self.exponent.value.max(2.),
        )
    }

    pub fn transform_velocity(&self, reduced: bool) -> (Point, f32, f32) {
        let mut v = Point::new(self.geom.x.velocity(), self.geom.y.velocity());
        let rate = if (0. ..=1.).contains(&self.hidden.value) {
            self.hidden.velocity()
        } else {
            0.
        };
        let normal = if self.reveal_side { &mut v.x } else { &mut v.y };
        *normal += self.reveal_offset * rate;
        if reduced {
            return (v, 0., 0.);
        }
        v.x += self.nudge.velocity();
        let reveal = mix(0.88, 1., self.hidden.value.clamp(0., 1.));
        let sy = self.scale.velocity() * reveal + self.scale.value * 0.12 * rate;
        (
            v,
            sy * self.scale_x.value + self.scale.value * reveal * self.scale_x.velocity(),
            sy,
        )
    }

    pub fn axes(&self, reduced: bool) -> [crate::motion::AxisTransform; 2] {
        let (p, sx, sy) = self.transform(reduced);
        let (v, vx, vy) = self.transform_velocity(reduced);
        [(p.x, v.x, sx, vx), (p.y, v.y, sy, vy)].map(|(origin, speed, scale, scale_speed)| {
            crate::motion::AxisTransform {
                origin,
                speed,
                scale,
                scale_speed,
            }
        })
    }

    pub fn snapshot(&self, reduced: bool) -> Option<SceneBlob> {
        let opacity = (self.opacity.value * self.hidden.value).clamp(0., 1.);
        // A reappearing anchor or a retiring reduced-motion migration source
        // can still clip visible ink after its own fill reaches zero.
        let clips_ink = self.opacity.target > 0. || reduced && self.presence == Presence::Retiring;
        if opacity == 0. && (self.hidden.value <= 0. || !clips_ink) {
            return None;
        }
        let hover = self.outline.value.clamp(0., 1.);
        let (stroke, stroke_alpha) = if let Some(accent) = self.stroke {
            let alpha = f32::from(accent.a) / 255.;
            (accent, (0.60 * alpha, 0.30 * alpha))
        } else {
            (
                Color::TEXT_PRIMARY,
                (mix(0.18, 0.24, hover), mix(0.08, 0.12, hover)),
            )
        };
        let contour = self.contour(reduced);
        Some(SceneBlob {
            id: self.id,
            owner: self.owner.clone(),
            contour,
            taskbar_slot: self.taskbar_slot,
            raster_x: contour.center.x,
            opacity,
            shadows: shadows(self.shadow.value),
            stroke,
            stroke_alpha,
            z: self.z,
            content_revision: self.content_revision,
            interactive: self.presence == Presence::Live && self.hidden.target != 0.,
        })
    }

    pub fn advance(
        &mut self,
        dt: f32,
        reduced: bool,
        now: std::time::Duration,
        fading_ink: Option<Rect>,
    ) {
        let shape = if reduced {
            Preset::REDUCED_MORPH
        } else {
            self.shape
        };
        let position = if reduced && self.position != Preset::DRAG {
            shape
        } else {
            self.position
        };
        let mut clipped = false;
        if self.wait_shape.is_none_or(|at| at <= now) {
            let shape_dt = self
                .wait_shape
                .take()
                .map_or(dt, |at| dt.min(now.saturating_sub(at).as_secs_f32()));
            let source = fading_ink.map(|ink| {
                (
                    ink,
                    self.geom,
                    self.exponent,
                    self.contour(true).ink_distance(ink),
                )
            });
            self.geom.advance(shape_dt, shape, position);
            self.exponent.advance(shape_dt, shape, Limits::NORMALIZED);
            if let Some((ink, geom, exponent, previous)) = source
                && self.contour(true).ink_distance(ink) > previous.max(0.)
            {
                // Keep the last covering contour until the stationary source fades.
                self.geom = geom;
                self.exponent = exponent;
                clipped = true;
            }
        }
        let micro = if reduced {
            Preset::REDUCED_MICRO
        } else {
            self.micro
        };
        for s in &mut self.segments {
            let preset = if reduced {
                Preset::REDUCED_MICRO
            } else if s.feedback.target == 2. {
                Preset::PRESS
            } else {
                Preset::MICRO
            };
            if !s.geom.settled() || !s.feedback.is_settled() || !s.scale.is_settled() {
                self.content_revision = self.content_revision.wrapping_add(1);
                // 单元坐标相对胶囊中心，须与外框同拍，才能抵消单侧收放时的中心位移。
                s.geom.advance(dt, shape, shape);
                s.feedback.advance(dt, preset, Limits::NORMALIZED);
                s.scale.advance(dt, preset, Limits::NORMALIZED);
            }
        }
        if !self.surface_alpha.is_settled() {
            self.content_revision = self.content_revision.wrapping_add(1);
            self.surface_alpha
                .advance(dt, Preset::REDUCED_MICRO, Limits::NORMALIZED);
        }
        self.outline.advance(dt, micro, Limits::NORMALIZED);
        if !reduced {
            self.scale.advance(
                dt,
                if self.presence == Presence::Retiring {
                    Preset::CONTENT
                } else {
                    micro
                },
                Limits::NORMALIZED,
            );
            self.scale_x
                .advance(dt, Preset::IDLE_PULSE, Limits::NORMALIZED);
            self.nudge.advance(dt, Preset::WHEEL, Limits::DIP);
            if self.scale_x.target > 1. && self.scale_x.value >= self.scale_x.target {
                self.scale_x.target = 1.;
            }
            if self.nudge.target != 0.
                && self.nudge.value * self.nudge.target.signum() >= self.nudge.target.abs()
            {
                self.nudge.target = 0.;
            }
        }
        self.shadow.advance(
            dt,
            if self.bridge_motion == BridgeMotion::Stretching {
                micro
            } else {
                shape
            },
            Limits::NORMALIZED,
        );
        self.opacity.advance(
            if clipped && self.presence == Presence::Retiring {
                0.
            } else {
                dt
            },
            if reduced {
                Preset::REDUCED_MORPH
            } else if self.presence == Presence::Retiring && self.id.detached() {
                Preset::CONTENT
            } else {
                shape
            },
            Limits::NORMALIZED,
        );
        // 退场或被吸收的锚点首次过零即结束，避免回弹后重新成为整簇的光栅参照。
        if self.opacity.target == 0. && self.opacity.value < 0. {
            self.opacity.snap(0.);
        }
        self.hidden.advance(
            dt,
            if reduced {
                Preset::REDUCED_MORPH
            } else if self.hidden.target == 0. {
                Preset::CONTENT
            } else {
                Preset::HIDDEN_REVEAL
            },
            Limits::NORMALIZED,
        );
    }

    pub fn segment<'a>(&self, s: &'a SegmentMotion, reduced: bool) -> Segment<'a> {
        let (center, sx, sy) = self.transform(reduced);
        let r = s.geom.rect();
        let t = s.feedback.value.clamp(0., 2.);
        let hover = f32::from(Color::SURFACE_HOVER.a);
        let pressed = f32::from(Color::SURFACE_PRESSED.a);
        let alpha = if t <= 1. {
            t * hover
        } else {
            mix(hover, pressed, t - 1.)
        };
        Segment {
            owner: &s.owner,
            kind: s.kind,
            rect: Rect::new(
                center.x + r.x * sx,
                center.y + r.y * sy,
                r.width * sx,
                r.height * sy,
            ),
            scale: s.scale.value,
            surface_alpha: alpha / 255.
                * self.hidden.value.clamp(0., 1.)
                * self.opacity.value.clamp(0., 1.),
        }
    }

    pub fn settled(&self) -> bool {
        (self.wait_shape.is_some() || self.geom.settled() && self.exponent.is_settled())
            && [
                &self.scale,
                &self.scale_x,
                &self.shadow,
                &self.opacity,
                &self.outline,
                &self.surface_alpha,
                &self.hidden,
                &self.nudge,
            ]
            .into_iter()
            .all(Spring::is_settled)
            && self.bridge.k.is_settled()
            && self
                .segments
                .iter()
                .all(|s| s.geom.settled() && s.scale.is_settled() && s.feedback.is_settled())
    }
}

pub(crate) fn bridges(bodies: &mut [Body], reduced: bool, dt: f32) {
    for i in 0..bodies.len() {
        let body = &bodies[i];
        let old = body.bridge;
        if body.bridge_motion == BridgeMotion::Resting && old.target.is_none() {
            continue;
        }
        let moving = body.contour(reduced);
        let closest = (body.bridge_motion != BridgeMotion::Resting)
            .then(|| {
                bodies
                    .iter()
                    .filter(|other| {
                        other.id != body.id
                            && match body.merge_into {
                                Some(a) => {
                                    other.id == BlobId::Anchor(a)
                                        && other.presence != Presence::Retiring
                                }
                                None => other.accepts_drop(),
                            }
                    })
                    .map(|other| {
                        (
                            *other.id.anchor(),
                            contour_gap(moving, other.contour(reduced)),
                        )
                    })
                    .min_by(|(a, ga), (b, gb)| {
                        ga.total_cmp(gb)
                            .then_with(|| (Some(*b) == old.target).cmp(&(Some(*a) == old.target)))
                    })
            })
            .flatten();
        let mut connected = false;
        let mut width = 0.;
        let mut target = old.target;
        if let Some((anchor, gap)) = closest {
            connected = old.target == Some(anchor) && old.connected;
            width = match body.bridge_motion {
                BridgeMotion::Stretching => stretch(gap, &mut connected),
                BridgeMotion::Flying => {
                    connected = if connected {
                        gap < BRIDGE_GAP
                    } else {
                        gap <= BRIDGE_GAP
                    };
                    k_meta(gap) * smoothstep(-24., -8., gap)
                }
                BridgeMotion::Resting => unreachable!(),
            };
            if connected || width > 0. {
                target = Some(anchor);
            }
        }
        let bridge = &mut bodies[i].bridge;
        if target != old.target {
            bridge.k.snap(0.);
        }
        bridge.target = target;
        bridge.connected = connected;
        if reduced {
            bridge.k.snap(0.);
        } else {
            bridge.k.target = width;
            bridge.k.advance(dt, Preset::MICRO, Limits::DIP);
        }
        if !connected && bridge.k.is_settled() && bridge.k.target == 0. {
            bridge.target = None;
        }
    }
}

impl Body {
    pub fn accepts_drop(&self) -> bool {
        self.drop_target && self.presence == Presence::Live
    }
}

pub const MAX_CLUSTER_BLOBS: usize = 8;
#[derive(Clone, Copy, Debug, Default)]
pub struct Coupling {
    /// Local slots in Cluster::blobs(), in paint order.
    pub a: u8,
    pub b: u8,
    pub k: f32,
}

#[derive(Debug, Clone)]
pub struct Cluster {
    anchor: Anchor,
    pub bounds: Rect,
    /// 形变期间覆盖当前与目标轮廓的画布范围，含出血，不参与命中。
    pub morph_bounds: Option<Rect>,
    /// Geometry and offscreen content have no active springs in this cluster.
    pub settled: bool,
    /// 簇内各 Blob 的光栅参照已落位，可吸附物理像素。
    pub raster_stable: bool,
    /// Submit this cluster on this frame, including the final settled sample.
    pub dirty: bool,
    indices: [usize; MAX_CLUSTER_BLOBS],
    count: usize,
    links: [Coupling; MAX_CLUSTER_BLOBS * (MAX_CLUSTER_BLOBS - 1) / 2],
    nlinks: usize,
}
impl Cluster {
    /// Fold connected pairs in order. A zero-width edge uses the exact union. Each operation combines the fields
    /// at slots a and b and stores the result at b, the component's higher Z slot.
    pub fn folds(&self) -> impl Iterator<Item = Coupling> + '_ {
        self.fold_where(|_| true)
    }

    /// 退场的 Blob 仍参与绘制，但不能再用液桥扩张邻居的命中区。
    /// 必须在合并分量前剔除原始边，合并后的槽位可能已代表别的 Blob。
    pub fn hit_folds<'a>(&'a self, blobs: &'a [SceneBlob]) -> impl Iterator<Item = Coupling> + 'a {
        let live = |slot: u8| blobs[self.indices[usize::from(slot)]].interactive;
        self.fold_where(move |edge| live(edge.a) && live(edge.b))
    }

    fn fold_where<'a>(
        &'a self,
        include: impl Fn(&Coupling) -> bool + 'a,
    ) -> impl Iterator<Item = Coupling> + 'a {
        let mut roots = std::array::from_fn::<_, MAX_CLUSTER_BLOBS, _>(|i| i as u8);
        self.couplings().iter().filter_map(move |edge| {
            if !include(edge) {
                return None;
            }
            let left = roots[usize::from(edge.a)];
            let right = roots[usize::from(edge.b)];
            if left == right {
                return None;
            }
            let (a, b) = (left.min(right), left.max(right));
            for root in &mut roots {
                if *root == a {
                    *root = b;
                }
            }
            Some(Coupling { a, b, k: edge.k })
        })
    }

    /// Resolve the highest interactive Blob at p, including liquid bridges.
    pub fn hit<'a>(&self, blobs: &'a [SceneBlob], p: Point) -> Option<&'a SceneBlob> {
        if self.nlinks == 0 {
            return self
                .blobs()
                .iter()
                .rev()
                .map(|&i| &blobs[i])
                .find(|b| b.interactive && b.contour.sdf(p) <= 0.);
        }
        let mut fields = [0.; MAX_CLUSTER_BLOBS];
        let mut nearest = [0; MAX_CLUSTER_BLOBS];
        let mut inside = [None; MAX_CLUSTER_BLOBS];
        let mut roots = 0u8;
        for (slot, &i) in self.blobs().iter().enumerate() {
            let b = &blobs[i];
            if !b.interactive {
                continue;
            }
            fields[slot] = b.contour.sdf(p);
            nearest[slot] = slot;
            inside[slot] = (fields[slot] <= 0.).then_some(slot);
            roots |= 1 << slot;
        }
        let raw = fields;
        for fold in self.hit_folds(blobs) {
            let (a, b) = (usize::from(fold.a), usize::from(fold.b));
            fields[b] = smooth_min(fields[a], fields[b], fold.k);
            roots &= !(1 << a);
            inside[b] = inside[b].max(inside[a]);
            if raw[nearest[a]] < raw[nearest[b]] {
                nearest[b] = nearest[a];
            }
        }
        for slot in (0..self.count).rev() {
            if roots & (1 << slot) != 0 && fields[slot] <= 0. {
                return Some(&blobs[self.indices[inside[slot].unwrap_or(nearest[slot])]]);
            }
        }
        None
    }
    pub fn blobs(&self) -> &[usize] {
        &self.indices[..self.count]
    }
    pub fn couplings(&self) -> &[Coupling] {
        &self.links[..self.nlinks]
    }
    pub fn bucket(&self, scale: f32) -> (u32, u32) {
        (
            bucket_pixels(self.bounds.width, scale),
            bucket_pixels(self.bounds.height, scale),
        )
    }
    fn new(anchor: Anchor) -> Self {
        Self {
            anchor,
            bounds: Rect::default(),
            morph_bounds: None,
            settled: true,
            raster_stable: true,
            dirty: false,
            indices: [0; MAX_CLUSTER_BLOBS],
            count: 0,
            links: [Coupling::default(); 28],
            nlinks: 0,
        }
    }
    fn push(&mut self, i: usize) {
        debug_assert!(self.count < MAX_CLUSTER_BLOBS);
        let slot = self.blobs().partition_point(|&j| j < i);
        self.indices.copy_within(slot..self.count, slot + 1);
        self.indices[slot] = i;
        for link in &mut self.links[..self.nlinks] {
            link.a += u8::from(usize::from(link.a) >= slot);
            link.b += u8::from(usize::from(link.b) >= slot);
        }
        self.count += 1;
    }
    fn couple(&mut self, a: usize, b: usize, k: f32) {
        if self.nlinks < self.links.len()
            && let (Ok(a), Ok(b)) = (
                self.blobs().binary_search(&a),
                self.blobs().binary_search(&b),
            )
        {
            self.links[self.nlinks] = Coupling {
                a: a.min(b) as u8,
                b: a.max(b) as u8,
                // A spring may overshoot zero. Its sampled width is a length.
                k: k.max(0.),
            };
            self.nlinks += 1;
        }
    }
}

#[derive(Debug, Default)]
pub struct Frame {
    /// Low to high Z. Unconnected overlapping Blobs retain their own silhouettes.
    pub blobs: Vec<SceneBlob>,
    pub clusters: Vec<Cluster>,
}

impl Frame {
    pub(crate) fn rebuild(&mut self, bodies: &[Body], reduced: bool, fullscreen_alert: bool) {
        self.blobs.clear();
        self.blobs.extend(
            bodies
                .iter()
                .filter(|b| !fullscreen_alert || b.id.fullscreen_visible())
                .filter_map(|b| b.snapshot(reduced)),
        );
        self.blobs.sort_unstable_by_key(|b| b.z);
        self.clusters.clear();
        // Reserve each attachment with its anchor before admitting transient bridges.
        // An anchor can itself be in flight when an expansion starts.
        for (i, b) in self.blobs.iter().enumerate() {
            if let BlobId::Anchor(a) = b.id
                && !b.id.more()
            {
                let mut cluster = Cluster::new(a);
                cluster.push(i);
                self.clusters.push(cluster);
            }
        }
        for (i, b) in self.blobs.iter().enumerate() {
            let (a, above) = match b.id {
                BlobId::Expanded(a) => (a, a),
                BlobId::Anchor(Anchor::More(row)) => (
                    Anchor::Dock,
                    row.checked_sub(1).map_or(Anchor::Dock, Anchor::More),
                ),
                _ => continue,
            };
            if let Some(c) = self.clusters.iter_mut().find(|c| c.anchor == a) {
                c.push(i);
                if !reduced
                    && let Some(&j) = c
                        .blobs()
                        .iter()
                        .find(|&&j| self.blobs[j].id == BlobId::Anchor(above))
                {
                    c.couple(
                        j,
                        i,
                        k_attach(contour_gap(b.contour, self.blobs[j].contour)),
                    );
                }
            } else {
                let mut cluster = Cluster::new(a);
                cluster.push(i);
                self.clusters.push(cluster);
            }
        }
        if !reduced {
            for (i, b) in self.blobs.iter().enumerate().rev() {
                let Some(body) = bodies
                    .iter()
                    .find(|body| body.id == b.id && body.id.detached())
                else {
                    continue;
                };
                let bridge = body.bridge;
                let Some(a) = bridge
                    .target
                    .filter(|_| bridge.connected || bridge.k.value > 0.)
                else {
                    continue;
                };
                let Some(j) = self.blobs.iter().position(|b| b.id == BlobId::Anchor(a)) else {
                    continue;
                };
                let group = |i: usize| {
                    self.clusters
                        .iter()
                        .position(|c| c.blobs().contains(&i))
                        .expect("every Blob has a cluster")
                };
                let from = group(i);
                let mut to = group(j);
                if from != to {
                    if self.clusters[from].count + self.clusters[to].count > MAX_CLUSTER_BLOBS {
                        continue;
                    }
                    let moving = self.clusters.swap_remove(from);
                    if to == self.clusters.len() {
                        to = from;
                    }
                    let target = &mut self.clusters[to];
                    for &idx in moving.blobs() {
                        target.push(idx);
                    }
                    for e in moving.couplings() {
                        target.couple(
                            moving.indices[e.a as usize],
                            moving.indices[e.b as usize],
                            e.k,
                        );
                    }
                }
                self.clusters[to].couple(i, j, bridge.k.value);
            }
        }
        for c in &mut self.clusters {
            let bounds = c
                .blobs()
                .iter()
                .map(|&i| self.blobs[i].contour.rect())
                .reduce(Rect::union)
                .expect("empty clusters were removed");
            // 由显示器边界裁掉屏外出血；提前截短画布会让贴顶平移触发换桶和重绘。
            c.bounds = bounds.outset(BLEED);
        }
        self.clusters
            .sort_unstable_by_key(|c| c.indices[c.count - 1]);
    }

    /// Liquid bridges participate in input with the same polynomial as the renderer.
    pub fn hit(&self, p: Point) -> Option<&SceneBlob> {
        self.clusters
            .iter()
            .rev()
            .find_map(|c| c.hit(&self.blobs, p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_top_blob_does_not_steal_or_disconnect_another_bridge() {
        let mut cluster = Cluster::new(Anchor::Dock);
        let blobs = [0., 40., -40.].map(|y| {
            let mut b = Body::new(
                BlobId::Anchor(Anchor::Detached(GroupId(cluster.count as u64))),
                BoxMotion::new(Rect::new(0., y, 168., 34.), 17.),
                1.,
            );
            cluster.push(cluster.count);
            if y < 0. {
                b.presence = Presence::Retiring;
            }
            b.snapshot(false).unwrap()
        });
        // 绘制时首条边将 0 并入 2；命中时 0 仍须和 1 相连。
        cluster.couple(0, 2, k_attach(6.));
        cluster.couple(0, 1, k_attach(6.));
        assert_eq!(cluster.folds().count(), 2);
        assert!(cluster.hit(&blobs, Point::new(84., -3.)).is_none());
        assert!(cluster.hit(&blobs, Point::new(84., 37.)).is_some());
    }

    #[test]
    fn switching_modes_discards_bridge_width_and_velocity_but_keeps_the_drag_latch() {
        let capsule = |anchor, y| {
            Body::new(
                BlobId::Anchor(anchor),
                BoxMotion::new(Rect::new(0., y, 168., 34.), 17.),
                1.,
            )
        };
        let mut bodies = [
            capsule(Anchor::Dock, 0.),
            capsule(Anchor::Detached(GroupId(1)), 40.),
        ];
        bodies[0].drop_target = true;
        bodies[1].bridge_motion = BridgeMotion::Stretching;
        bridges(&mut bodies, false, 0.01);
        assert!(bodies[1].bridge.k.velocity() > 0.);
        bodies[1].remove_motion_effects();

        for (gap, attached) in [(10., true), (12., false), (7., false), (6.5, true)] {
            bodies[1].geom.y.snap(bodies[0].geom.y.value + 34. + gap);
            bridges(&mut bodies, true, 0.01);
            let bridge = bodies[1].bridge;
            assert_eq!(bridge.connected, attached);
            assert_eq!(bridge.target, attached.then_some(Anchor::Dock));
            assert_eq!(bridge.k, Spring::new(0.));
        }
        bridges(&mut bodies, false, 0.01);
        assert!(bodies[1].bridge.k.value > 0.);
    }
}
