use super::*;
use crate::TOP_MARGIN;

const GAP: f32 = 6.;
const RETURN_DELAY: Duration = Duration::from_secs(1);

/// 临时落点只记录左上角，不改写 DockPosition。
#[derive(Default)]
pub(super) struct Avoidance {
    buttons: Vec<Rect>,
    pub(super) destination: Option<Point>,
    pub(super) reveal_hold: bool,
    pub(super) return_at: Option<Duration>,
}

impl Avoidance {
    pub(super) fn observe(&mut self, mut buttons: Vec<Rect>) {
        buttons.retain(|b| {
            b.width > 0.
                && b.height > 0.
                && b.x.is_finite()
                && b.y.is_finite()
                && b.right().is_finite()
                && b.bottom().is_finite()
        });
        self.buttons = buttons;
    }

    pub(super) fn reset_position(&mut self) {
        self.destination = None;
        self.reveal_hold = false;
        self.return_at = None;
    }

    fn blocker(&self, r: Rect) -> Option<&Rect> {
        self.buttons.iter().find(|b| {
            r.x < b.right() + GAP
                && r.right() > b.x - GAP
                && r.y < b.bottom() + GAP
                && r.bottom() > b.y - GAP
        })
    }

    fn escape(&self, home: Rect, work: Rect) -> Option<Point> {
        let right = work.right() - home.width - TOP_MARGIN;
        let bottom = work.bottom() - home.height - TOP_MARGIN;
        let mut r = home;
        while r.y <= bottom {
            r.x = home.x;
            let mut next_y = f32::INFINITY;
            while r.x <= right {
                let Some(b) = self.blocker(r) else {
                    return Some(Point::new(r.x, r.y));
                };
                // 本行被挡满时，最先越过的按钮下沿才可能打开空位。
                next_y = next_y.min(b.bottom() + GAP);
                r.x = b.right() + GAP;
            }
            r.y = next_y;
        }
        None
    }
}

impl<M: TextMeasurer> Stage<M> {
    /// None 表示暂停采集；启用时直接用布局持有的快照去重，拖动预览不切换订阅。
    pub fn tracked_close_buttons(&self) -> Option<&[Rect]> {
        (self.avoid_close_buttons
            && self.committed_dock_position().edge() == DockEdge::Top
            && !self.has_top_bar(self.viewport))
        .then_some(&self.avoidance.buttons)
    }

    /// 在布局或交互状态改变后检查目标尺寸，不跟踪插值中的轮廓或指针位置。
    pub(super) fn review_avoidance(&mut self, due: bool) {
        let state = &self.avoidance;
        if state.destination.is_none() && state.buttons.is_empty() && !state.reveal_hold {
            return;
        }
        if self.tracked_close_buttons().is_none() {
            self.avoidance.buttons.clear();
            self.avoidance.reveal_hold = false;
            self.set_destination(None);
            return;
        }
        if self.dock_bar {
            self.avoidance.reset_position();
            return;
        }
        if !self.can_hide_dock() {
            self.avoidance.reveal_hold = false;
        }
        if self.preview.is_some() || !self.dock_can_switch() || self.editing() || self.over_dock() {
            self.avoidance.return_at = None;
            return;
        }
        let Some(target) = self.last_targets.first().filter(|t| t.id.dock()) else {
            self.avoidance.return_at = None;
            return;
        };
        let size = Size::new(target.rect.width, target.rect.height);
        let home = self.dock_position.rect(self.viewport, size);
        if self
            .cursor
            .is_some_and(|p| !home.outset(TOP_MARGIN).contains(p.x, p.y))
        {
            self.avoidance.reveal_hold = false;
        }
        if self.avoidance.reveal_hold {
            self.avoidance.return_at = None;
            return;
        }
        let state = &self.avoidance;
        let next = if target.segments.is_empty() {
            None
        } else if state.blocker(home).is_some() {
            state.escape(home, self.viewport.work)
        } else if !due && state.destination.is_some() && state.blocker(target.rect).is_none() {
            self.avoidance
                .return_at
                .get_or_insert(self.now.saturating_add(RETURN_DELAY));
            return;
        } else {
            None
        };
        self.set_destination(next);
    }

    fn set_destination(&mut self, next: Option<Point>) {
        self.avoidance.return_at = None;
        if self.avoidance.destination != next {
            self.avoidance.destination = next;
            self.sync_parking();
        }
    }
}
