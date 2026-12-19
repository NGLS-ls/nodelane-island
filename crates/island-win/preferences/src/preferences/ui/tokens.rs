//! 偏好窗口的静态设计令牌。Pixels 是 GPUI 的逻辑 DIP；随系统变化的颜色由 appearance 提供。
use gpui::{FontWeight, Pixels, Size, Styled, px, size};

pub mod typography {
    use super::*;

    pub use crate::native::FONTS;
    pub const HEADING: &str = "Microsoft YaHei UI";
    pub const EMPHASIS: FontWeight = FontWeight::SEMIBOLD;
    pub const STRONG: FontWeight = FontWeight::BOLD;
    pub const CODE: Pixels = px(13.);
    pub const BODY: Pixels = px(14.);
    pub const BODY_LINE: Pixels = px(20.);
    pub const DRAWER_TITLE: Pixels = px(19.);
    pub const ICON_SMALL: Pixels = px(13.);
    pub const NAV_ICON: Pixels = px(17.);
    pub const SUMMARY_LINES: usize = 2;
    pub const ERROR_LINES: usize = 3;

    // 只设置当前层负责的属性，保留父级的语义颜色和字重。
    pub fn caption<T: Styled>(el: T) -> T {
        el.text_size(px(12.)).line_height(px(18.))
    }

    pub fn body<T: Styled>(el: T) -> T {
        el.text_size(BODY).line_height(BODY_LINE)
    }

    pub fn heading<T: Styled>(el: T) -> T {
        el.font_family(HEADING)
            .font_weight(STRONG)
            .text_size(px(16.))
            .line_height(px(22.))
    }

    pub fn title<T: Styled>(el: T) -> T {
        el.text_size(px(26.)).line_height(px(34.))
    }

    pub fn detail_title<T: Styled>(el: T) -> T {
        el.text_size(px(21.)).line_height(px(28.))
    }

    pub fn icon<T: Styled>(el: T) -> T {
        el.font_family(FONTS.symbol)
            .font_weight(FontWeight::NORMAL)
            .text_size(px(16.))
            .line_height(BODY_LINE)
    }

    pub fn empty_icon<T: Styled>(el: T) -> T {
        el.text_size(px(30.)).line_height(px(40.))
    }

    pub fn card_empty_icon<T: Styled>(el: T) -> T {
        el.text_size(px(28.)).line_height(px(34.))
    }
}

pub mod space {
    use super::*;

    pub const XXS: Pixels = px(2.);
    pub const XS: Pixels = px(4.);
    pub const COMPACT: Pixels = px(6.);
    pub const SM: Pixels = px(8.);
    pub const INSET: Pixels = px(10.);
    pub const MD: Pixels = px(12.);
    pub const LG: Pixels = px(16.);
    pub const SECTION: Pixels = px(20.);
    pub const XL: Pixels = px(24.);
    pub const CARD_X: Pixels = LG;
    pub const CARD_Y: Pixels = MD;
    pub const EMPTY_Y: Pixels = px(44.);
    pub const CARD_EMPTY_Y: Pixels = px(28.);
}

pub mod stroke {
    use super::*;

    pub const LINE: Pixels = px(1.);
    pub const STRONG: Pixels = px(2.);
}

pub mod radius {
    use super::*;

    pub const CONTROL: Pixels = px(4.);
    pub const ITEM: Pixels = px(5.);
    pub const FEEDBACK: Pixels = px(6.);
    pub const CARD: Pixels = px(8.);
}

pub mod control {
    use super::*;

    pub const HEIGHT: Pixels = px(32.);
    pub const BUTTON_X: Pixels = px(14.);
    pub const SEARCH: Pixels = px(220.);
    pub const SHORTCUT: Pixels = px(224.);
    pub const MONITOR_COMBO: Pixels = px(248.);
    pub const COMBO: Pixels = px(180.);
    pub const COMBO_X: Pixels = px(11.);
    pub const DOCK_SCREEN: Pixels = px(136.);
    pub const DOCK_PILL: Size<Pixels> = size(px(26.), px(8.));
    pub const SWITCH: Size<Pixels> = size(px(40.), px(20.));
    pub const THUMB_REST: Pixels = px(3.);
    pub const THUMB_HOVER: Pixels = px(2.);
    pub const THUMB_PRESSED: Pixels = px(1.);
    pub const SEGMENT_MIN: Pixels = px(64.);
    pub const TRACK_INSET: Pixels = space::XXS;
    pub const BAR_MIN_HEIGHT: Pixels = px(48.);
    pub const NOTICE_LIFETIME: std::time::Duration = std::time::Duration::from_secs(4);
}

pub mod field {
    use super::*;

    pub const ROW_MIN_HEIGHT: Pixels = px(58.);
    pub const LABEL_MIN: Pixels = px(148.);
    pub const HEADING_MIN: Pixels = px(128.);
    pub const NUMBER: Pixels = px(136.);
    pub const SEGMENT: Pixels = px(84.);
    pub const SELECT_MIN: Pixels = px(128.);
    pub const SELECT_MAX: Pixels = px(320.);
    pub const CHOICE_ROWS: usize = 6;
    pub const TAG: Pixels = px(144.);
    pub const TEXT_MAX: Pixels = px(224.);
    pub const TEXTAREA_ROWS: (usize, usize) = (3, 6);
    pub const TIME_PART: Pixels = px(80.);
    pub const SECRET_MAX: Pixels = px(208.);
    pub const COLOR: Pixels = px(132.);
    pub const SWATCH: Pixels = px(22.);
    pub const PRESET: Pixels = px(30.);
    pub const BADGE_Y: Pixels = px(3.);
    pub const METRIC_MIN: Pixels = px(112.);
    pub const METRIC_GAP: Pixels = px(3.);
    pub const METER: Pixels = px(204.);
    pub const METER_HEIGHT: Pixels = px(4.);
    pub const MARKER_OVERHANG: Pixels = px(2.);
}

pub mod chart {
    use super::*;

    pub const SPARKLINE_HEIGHT: Pixels = px(40.);
    pub const HEIGHT: Pixels = px(132.);
    pub const TICK_MIN: Pixels = px(64.);
    pub const BAR_MAX: Pixels = px(32.);
}

pub mod media {
    use super::*;

    pub const IMAGE_MAX_HEIGHT: Pixels = px(240.);
    pub const AVATAR: Pixels = px(48.);
    pub const QR_CODE: Pixels = px(288.);
    pub const QR_HEIGHT_RATIO: f32 = 0.4;
}

pub mod layout {
    use super::*;

    pub const DEFAULT: Size<Pixels> = size(px(1100.), px(740.));
    pub const MIN: Size<Pixels> = size(px(680.), px(480.));
    pub const TOP_CLEARANCE: Pixels = px(56.);
    pub const COMPACT_AT: Pixels = px(860.);
    pub const PAGE_INSET: Pixels = px(30.);
    pub const COMPACT_INSET: Pixels = space::SECTION;
    pub const NAV: Pixels = px(196.);
    pub const NAV_RAIL: Pixels = px(56.);
    pub const NAV_ITEM: Pixels = px(40.);
    pub const NAV_MARK: Size<Pixels> = size(px(4.), px(22.));
    pub const ABOUT_LOGO: Pixels = px(80.);

    // 下列断点使用去掉导航和页边距后的内容宽度。
    pub const DOCK_COMPACT_AT: Pixels = px(640.);
    pub const TOOLBAR_WRAP_AT: Pixels = px(780.);
    pub const FORM_COLUMN_MIN: Pixels = px(320.);
    pub const DRAG_LABEL_MAX: Pixels = px(240.);
    pub const CHANNEL_FILTER: Pixels = px(312.);
    pub const MARKET_TABS: Pixels = px(346.);
    pub const PLUGIN_TAB: Pixels = px(120.);
}

pub mod tile {
    use super::*;

    pub const PLUGIN_MIN: Pixels = px(258.);
    pub const CHANNEL_MIN: Pixels = px(390.);
    pub const INSTALLED_HEIGHT: Pixels = px(190.);
    pub const STORE_HEIGHT: Pixels = px(192.);
    pub const ICON_COMPACT: Pixels = px(36.);
    pub const ICON: Pixels = px(48.);
    pub const ICON_DETAIL: Pixels = px(56.);
    pub const ICON_RADIUS: f32 = 0.21;
    pub const GLYPH_SIZE: f32 = 0.56;
    pub const GLYPH_LINE: f32 = 0.69;
    pub const VERSION_GAP: Pixels = px(5.);
    pub const PREVIEW_HEIGHT: Pixels = px(200.);
    pub const PREVIEW_CONTROLS: Pixels = px(36.);
    pub const PREVIEW_LABEL: Pixels = px(76.);

    // 可点击区预留焦点描边，正文与底栏仍对齐到卡片内边距。
    pub fn link_inset() -> Pixels {
        space::CARD_X - stroke::STRONG
    }
}

pub mod drawer {
    use super::*;

    pub const SOURCES: Pixels = px(560.);
    pub const STORE_RATIO: f32 = 0.52;
    pub const STORE_MIN: Pixels = px(520.);
    pub const STORE_MAX: Pixels = px(620.);
    pub const HEADER: Pixels = px(58.);
    pub const INSET: Pixels = px(22.);
    pub const GAP: Pixels = px(18.);
    pub const IDENTITY_GAP: Pixels = px(14.);
    pub const TAG_X: Pixels = px(9.);
    pub const META_LABEL: Pixels = px(78.);
    pub const SCREENSHOT_RATIO: f32 = 16. / 9.;
}
