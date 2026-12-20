//! 偏好窗口的组件只接收显示值和事件，不读取插件、配置或桌面状态。
mod appearance;
mod choice;
mod feedback;
mod identity;
mod picker;
mod tokens;
mod viewport;

pub use appearance::*;
pub use choice::*;
pub use feedback::*;
pub use identity::*;
pub use picker::*;
pub use tokens::*;
pub use viewport::*;

use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
};
use std::hash::{DefaultHasher, Hash, Hasher};

pub fn key(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

pub fn row() -> Div {
    div().flex().min_w_0().items_center().gap(space::SM)
}

pub fn column() -> Div {
    div().flex().flex_col().min_w_0().gap(space::SM)
}

pub fn title(label: impl Into<SharedString>) -> Div {
    heading(label).map(typography::title)
}

pub fn heading(label: impl Into<SharedString>) -> Div {
    div().min_w_0().map(typography::heading).child(label.into())
}

pub fn caption(c: Colors, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .text_color(c.secondary)
        .map(typography::caption)
        .child(text.into())
}

pub fn icon(glyph: impl Into<SharedString>) -> Div {
    div()
        .flex_shrink_0()
        .map(typography::icon)
        .child(glyph.into())
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    focus_target(
        Button::new(id)
            .label(label)
            .with_size(control::HEIGHT)
            .px(control::BUTTON_X)
            .h(control::HEIGHT),
    )
}

pub fn icon_button(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: impl Into<SharedString>,
) -> Button {
    let label = label.into();
    focus_target(
        Button::new(id)
            .ghost()
            .size(control::HEIGHT)
            .p_0()
            .child(icon(glyph))
            .accessibility_label(label.clone())
            .tooltip(label),
    )
}

pub fn text_box(state: &Entity<InputState>, label: impl Into<SharedString>) -> Input {
    Input::new(state)
        .aria_label(label)
        // Input 的自定义 Size 设置的是字高；外框高度单独约束。
        .text_size(typography::BODY)
        .min_h(control::HEIGHT)
        .max_h(control::HEIGHT)
        .min_w_0()
}

pub fn search_box(state: &Entity<InputState>, label: &'static str) -> Div {
    focus_target(div()).w(control::SEARCH).max_w_full().child(
        text_box(state, label)
            .prefix(icon("\u{e721}").text_size(typography::BODY))
            .cleanable(true),
    )
}

pub fn group(c: Colors) -> Div {
    column()
        .w_full()
        .flex_shrink_0()
        .gap_0()
        .rounded(radius::CARD)
        .bg(c.section)
        .border(stroke::LINE)
        .border_color(c.line)
}

pub fn card(c: Colors) -> Div {
    group(c)
        .px(space::CARD_X)
        .py(space::CARD_Y)
        .gap(space::INSET)
}

pub fn divider(c: Colors) -> Div {
    div().w_full().flex_shrink_0().h(stroke::LINE).bg(c.line)
}

pub fn setting(
    c: Colors,
    label: impl Into<SharedString>,
    description: Option<&str>,
    control: impl IntoElement,
) -> Div {
    row()
        .w_full()
        .min_h(field::ROW_MIN_HEIGHT)
        .flex_wrap()
        .flex_shrink_0()
        .px(space::CARD_X)
        .py(space::CARD_Y)
        .gap_x(space::SECTION)
        .child(
            column()
                .gap(space::XXS)
                .flex_1()
                .min_w(field::LABEL_MIN)
                .child(label.into())
                .when_some(description.filter(|d| !d.is_empty()), |el, d| {
                    el.child(caption(c, d.to_owned()))
                }),
        )
        .child(control)
}

pub fn section(label: impl Into<SharedString>, content: impl IntoElement) -> Div {
    column()
        .flex_shrink_0()
        .child(heading(label))
        .child(content)
}

pub fn empty(c: Colors, glyph: &'static str, message: impl Into<SharedString>) -> Div {
    column()
        .w_full()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .py(space::EMPTY_Y)
        .text_color(c.secondary)
        .child(icon(glyph).map(typography::empty_icon))
        .child(message.into())
}

pub fn grid(width: Pixels, minimum: Pixels) -> Div {
    let gap = space::LG;
    let count = ((width + gap) / (minimum + gap)) as u16;
    div()
        .grid()
        .grid_cols(count.max(1))
        .w_full()
        .gap(gap)
        .flex_shrink_0()
}
