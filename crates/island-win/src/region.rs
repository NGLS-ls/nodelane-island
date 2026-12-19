use crate::native::{Desktop, Display, Projection, Window};
use island_core::{
    geometry::{Contour, Point},
    scene::{Anchor, BlobId, Cluster, Frame, MAX_CLUSTER_BLOBS},
    view::Rect,
};
use std::mem::ManuallyDrop;
use windows::{
    Win32::{Foundation::RECT, Graphics::Gdi::*},
    core::{Error, Result},
};

struct Region(HRGN);
impl Region {
    fn new(rect: RECT) -> Result<Self> {
        // SAFETY: GDI copies the rectangle coordinates into a newly owned region.
        let r = unsafe { CreateRectRgnIndirect(&rect) };
        if r.is_invalid() {
            Err(Error::from_thread())
        } else {
            Ok(Self(r))
        }
    }
}
impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: This HRGN has not been transferred to USER32.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

#[derive(Default, PartialEq)]
struct Shape {
    members: [Option<Contour>; MAX_CLUSTER_BLOBS],
    links: [Option<(u8, u8, f32)>; MAX_CLUSTER_BLOBS - 1],
}

fn client_rect(d: Projection, r: Rect) -> RECT {
    let (x, y) = (d.x, d.y);
    RECT {
        left: x + (r.x * d.scale).floor() as i32,
        top: y + (r.y * d.scale).floor() as i32,
        right: x + (r.right() * d.scale).ceil() as i32,
        bottom: y + (r.bottom() * d.scale).ceil() as i32,
    }
}

impl Shape {
    fn from_cluster(f: &Frame, c: &Cluster) -> Self {
        let mut s = Self::default();
        // 内容动画不改变命中区。运动与静止都使用真实轮廓，退场成员也不再使缓存失效。
        for (slot, &i) in c.blobs().iter().enumerate() {
            let b = &f.blobs[i];
            if b.interactive {
                s.members[slot] = Some(b.contour);
            }
        }
        for (slot, e) in c.hit_folds(&f.blobs).enumerate() {
            s.links[slot] = Some((e.a, e.b, e.k));
        }
        s
    }

    fn build(&self, d: Projection, rows: &mut Vec<RECT>, frame: &Frame, cluster: &Cluster) {
        rows.clear();
        let mut bounds = [RECT::default(); MAX_CLUSTER_BLOBS];
        let (mut left, mut right) = (f32::NEG_INFINITY, f32::INFINITY);
        for (i, &member) in self.members.iter().enumerate() {
            let Some(c) = member else { continue };
            let r = c.rect();
            bounds[i] = client_rect(d, r);
            left = left.max(r.x + c.blob.radius);
            right = right.min(r.right() - c.blob.radius);
            contour_rows(d, c, rows);
        }
        // 锚点与展开体的平直段有公共横坐标时，每行的各距离场及 smooth-min
        // 都从该处向两侧单调递增，可以二分找边界，避免逐帧逐像素算整片液桥。
        let axis = (left <= right).then(|| left.midpoint(right));
        // A fold adds interior only where both previous fields are within k of
        // their contour. Bound that patch, then use the same component SDF as Stage.
        for &(a, b, k) in self.links.iter().flatten() {
            let (a, b) = (usize::from(a), usize::from(b));
            let (x, y) = (bounds[a], bounds[b]);
            let pad = (k * d.scale).ceil() as i32;
            let patch = RECT {
                left: x.left.max(y.left) - pad,
                right: x.right.min(y.right) + pad,
                top: x.top.max(y.top) - pad,
                bottom: x.bottom.min(y.bottom) + pad,
            };
            let growth = (k * d.scale * 0.25).ceil() as i32;
            bounds[b] = RECT {
                left: x.left.min(y.left) - growth,
                top: x.top.min(y.top) - growth,
                right: x.right.max(y.right) + growth,
                bottom: x.bottom.max(y.bottom) + growth,
            };
            if k == 0. || patch.left >= patch.right || patch.top >= patch.bottom {
                continue;
            }
            scan_patch(d, rows, patch, axis, |p| {
                cluster.hit(&frame.blobs, p).is_some()
            });
        }
    }
}

fn contour_rows(d: Projection, c: Contour, rows: &mut Vec<RECT>) {
    // 和 Stage 一样在物理像素中心判定，避免反解圆角再取整时恰好多拦或漏掉一列。
    scan_patch(d, rows, client_rect(d, c.rect()), Some(c.center.x), |p| {
        c.sdf(p) <= 0.
    });
}
// Each scanline is a complete GDI band. A bridge can split into multiple runs.
fn scan_patch(
    d: Projection,
    rows: &mut Vec<RECT>,
    mut area: RECT,
    axis: Option<f32>,
    hit: impl Fn(Point) -> bool,
) {
    // 工作区并集的外接矩形可能包含任务栏和屏间空隙，不能在那里拦截鼠标。
    if let Some(clip) = d.clip {
        area.left = area.left.max(clip.left);
        area.right = area.right.min(clip.right);
        area.top = area.top.max(clip.top);
        area.bottom = area.bottom.min(clip.bottom);
        if area.left >= area.right || area.top >= area.bottom {
            return;
        }
    }
    let contains = |x, y| hit(d.point(x, y));
    if let Some(axis) = axis {
        let split = d.x + (axis * d.scale).round() as i32;
        let split = split.clamp(area.left, area.right);
        for y in area.top..area.bottom {
            let edge = |mut lo: i32, mut hi: i32, inside| {
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if contains(mid, y) == inside {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                lo
            };
            let left = edge(area.left, split, true);
            let right = edge(split, area.right, false);
            if left < right {
                rows.push(RECT {
                    left,
                    right,
                    top: y,
                    bottom: y + 1,
                });
            }
        }
        return;
    }
    // 横向错开的多个 Blob 可能在同一行形成多个独立区间。
    for y in area.top..area.bottom {
        let mut x = area.left;
        while x < area.right {
            if !contains(x, y) {
                x += 1;
                continue;
            }
            let left = x;
            x += 1;
            while x < area.right && contains(x, y) {
                x += 1;
            }
            rows.push(RECT {
                left,
                right: x,
                top: y,
                bottom: y + 1,
            });
        }
    }
}

fn merge_rows(rows: &mut Vec<RECT>) {
    // 在内存中合并同一行的重叠区间，让全部簇和菜单共用一次 ExtCreateRegion。
    rows.sort_unstable_by_key(|r| (r.top, r.left));
    rows.dedup_by(|next, prev| {
        if prev.top == next.top && prev.right >= next.left {
            prev.right = prev.right.max(next.right);
            return true;
        }
        false
    });
}

// 同一次合并产出客户区命中区域和相对工作区的窗口矩形。
fn scan_region(rows: &[RECT]) -> Result<(Region, RECT)> {
    thread_local! {
        static DATA: std::cell::RefCell<Vec<RECT>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    if rows.is_empty() {
        // 首帧前和退场时仍可能显示输入窗，保留 1×1 的空窗且不拦截点击。
        let empty = RECT::default();
        return Ok((
            Region::new(empty)?,
            RECT {
                right: 1,
                bottom: 1,
                ..empty
            },
        ));
    }
    DATA.with_borrow_mut(|data| {
        const HEADER: usize = size_of::<RGNDATAHEADER>() / size_of::<RECT>();
        const {
            assert!(
                HEADER * size_of::<RECT>() == size_of::<RGNDATAHEADER>()
                    && align_of::<RECT>() >= align_of::<RGNDATAHEADER>()
            )
        };
        data.clear();
        data.resize(HEADER, RECT::default());
        // 只有整行区间一致才能纵向合并，否则 RGNDATA 中同一带的矩形高度会不一致。
        let mut band = HEADER;
        for row in rows.chunk_by(|a, b| a.top == b.top) {
            let prev = &mut data[band..];
            if prev.len() == row.len()
                && prev[0].bottom == row[0].top
                && prev
                    .iter()
                    .zip(row)
                    .all(|(a, b)| a.left == b.left && a.right == b.right)
            {
                for r in prev {
                    r.bottom += 1;
                }
            } else {
                band = data.len();
                data.extend_from_slice(row);
            }
        }
        let rows = &mut data[HEADER..];
        // RGNDATA 要求各带自上而下，同一带内的区间从左到右且互不重叠。
        debug_assert!(rows.windows(2).all(|p| {
            p[0].bottom <= p[1].top
                || p[0].top == p[1].top && p[0].bottom == p[1].bottom && p[0].right <= p[1].left
        }));
        let mut bounds = rows[0];
        for r in &rows[1..] {
            bounds.left = bounds.left.min(r.left);
            bounds.right = bounds.right.max(r.right);
            bounds.bottom = bounds.bottom.max(r.bottom);
        }
        // 只平移压缩后的矩形，保留工作区坐标的扫描行供下一帧去重。
        for r in rows.iter_mut() {
            r.left -= bounds.left;
            r.right -= bounds.left;
            r.top -= bounds.top;
            r.bottom -= bounds.top;
        }
        // SAFETY: 头部与有序互斥的矩形连续且对齐，ExtCreateRegion 在本次借用内复制数据。
        unsafe {
            let header = RGNDATAHEADER {
                dwSize: size_of::<RGNDATAHEADER>() as u32,
                iType: RDH_RECTANGLES,
                nCount: rows.len() as u32,
                nRgnSize: size_of_val(rows) as u32,
                rcBound: RECT {
                    right: bounds.right - bounds.left,
                    bottom: bounds.bottom - bounds.top,
                    ..Default::default()
                },
            };
            data.as_mut_ptr().cast::<RGNDATAHEADER>().write(header);
            let r = ExtCreateRegion(
                None,
                size_of_val(data.as_slice()) as u32,
                data.as_ptr().cast(),
            );
            if r.is_invalid() {
                Err(Error::from_thread())
            } else {
                Ok((Region(r), bounds))
            }
        }
    })
}

#[derive(Default)]
pub(crate) struct InputRegion {
    parts: Vec<(Shape, Vec<RECT>)>,
    rows: Vec<RECT>,
    installed: Vec<RECT>,
    target: Option<RECT>,
    menu: Option<Contour>,
    slot: Option<Rect>,
    top_slot: Option<Rect>,
}

impl InputRegion {
    pub fn window_rect(&self) -> Option<RECT> {
        self.target
    }

    pub fn has_menu(&self) -> bool {
        self.menu.is_some()
    }

    pub fn update(&mut self, window: &Window, d: Display, frame: &Frame) -> Result<bool> {
        self.update_with_menu(window, d, None, frame, None, None, None)
    }

    #[expect(clippy::too_many_arguments)]
    pub fn update_with_menu(
        &mut self,
        window: &Window,
        d: Display,
        desktop: Option<&Desktop>,
        frame: &Frame,
        menu: Option<Contour>,
        slot: Option<Rect>,
        top_slot: Option<Rect>,
    ) -> Result<bool> {
        let project =
            |x| desktop.map_or_else(|| Projection::input(d), |desk| desk.project(x, true));
        let mut changed = self.target.is_none()
            || self.menu != menu
            || self.slot != slot
            || self.top_slot != top_slot
            || self.parts.len() != frame.clusters.len();
        self.parts
            .resize_with(frame.clusters.len(), Default::default);
        for ((old, rows), c) in self.parts.iter_mut().zip(&frame.clusters) {
            let s = Shape::from_cluster(frame, c);
            if *old != s {
                s.build(project(c.bounds.midpoint().x), rows, frame, c);
                *old = s;
                changed = true;
            }
        }
        if !changed {
            return Ok(false);
        }
        self.menu = menu;
        self.slot = slot;
        self.top_slot = top_slot;
        self.rows.clear();
        for (_, part) in &self.parts {
            self.rows.extend_from_slice(part);
        }
        if let Some(c) = menu {
            contour_rows(project(c.center.x), c, &mut self.rows);
        }
        // 只有停靠区本体能越过工作区，液桥、展开体和拖动中的其他胶囊不能拦截任务栏。
        if let Some(slot) = slot
            && let Some(b) = frame
                .blobs
                .iter()
                .find(|b| b.interactive && b.id == BlobId::Anchor(Anchor::Dock))
        {
            let mut d = project(slot.midpoint().x);
            d.clip = Some(client_rect(d, slot));
            contour_rows(d, b.contour, &mut self.rows);
        }
        if let Some(top) = top_slot {
            let mut d = project(top.midpoint().x);
            d.clip = Some(client_rect(d, top));
            for b in &frame.blobs {
                if b.interactive && *b.id.anchor() == Anchor::Dock {
                    contour_rows(d, b.contour, &mut self.rows);
                }
            }
        }
        merge_rows(&mut self.rows);
        // 亚像素变化、重叠或簇重排都可能不改变最终像素。
        if self.target.is_some() && self.installed == self.rows {
            return Ok(false);
        }
        // 截图工具按窗口矩形识别目标。安装失败时清空缓存标记，让下一帧重试。
        let previous = self.target.take();
        let (region, bounds) = scan_region(&self.rows)?;
        let base = desktop.map_or(d.work, |desk| desk.input);
        let target = RECT {
            left: base.left + bounds.left,
            top: base.top + bounds.top,
            right: base.left + bounds.right,
            bottom: base.top + bounds.bottom,
        };
        if previous != Some(target) {
            window.position(target)?;
        }
        // SAFETY: USER32 takes ownership of this unique HRGN only on success.
        if unsafe { SetWindowRgn(window.0, Some(region.0), false) } == 0 {
            return Err(Error::from_thread());
        }
        let _transferred = ManuallyDrop::new(region);
        std::mem::swap(&mut self.rows, &mut self.installed);
        self.target = Some(target);
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nonconvex_bridge_scanlines_are_disjoint_horizontal_bands() -> Result<()> {
        let area = RECT {
            left: 0,
            top: 0,
            right: 5,
            bottom: 4,
        };
        let contains = |x: i32, y: i32| match y {
            0 => x < 2,
            1 | 2 => x != 2,
            _ => x >= 3,
        };
        let mut rows = Vec::new();
        let d = Projection::local(1.);
        scan_patch(d, &mut rows, area, None, |p| {
            contains(p.x as i32, p.y as i32)
        });
        // 另一簇在前两行与原区间相接，后两行部分重叠；仅第三行仍保留空隙。
        scan_patch(d, &mut rows, area, None, |p| {
            if p.y < 2. { p.x >= 2. } else { p.x >= 4. }
        });
        merge_rows(&mut rows);
        assert_eq!(
            rows.iter()
                .map(|r| (r.left, r.right, r.top, r.bottom))
                .collect::<Vec<_>>(),
            [
                (0, 5, 0, 1),
                (0, 5, 1, 2),
                (0, 2, 2, 3),
                (3, 5, 2, 3),
                (3, 5, 3, 4)
            ]
        );
        let (region, bounds) = scan_region(&rows)?;
        assert_eq!(bounds, area);
        for y in 0..area.bottom {
            for x in 0..5 {
                // SAFETY: The test owns the live HRGN and queries its client pixel coordinates.
                assert_eq!(
                    unsafe { PtInRegion(region.0, x, y) }.as_bool(),
                    y < 2 || contains(x, y)
                );
            }
        }
        Ok(())
    }
}
