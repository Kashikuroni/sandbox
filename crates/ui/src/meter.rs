//! Read-only meters: a numeric value aligned by tabular digits and a thin fill bar.
use crate::theme::Palette;
use gpui::{Div, div, prelude::*, px, rgb};

/// A right-aligned value whose digits do not shift as the number changes.
pub fn progress_value(width: f32, text: String) -> Div {
    let mut value = div()
        .w(px(width))
        .flex_shrink_0()
        .text_right()
        .overflow_hidden()
        .text_ellipsis()
        .child(text);
    value
        .text_style()
        .get_or_insert_with(Default::default)
        .font_features = Some(gpui::FontFeatures(std::sync::Arc::new(vec![(
        "tnum".into(),
        1,
    )])));
    value
}
/// A thin bar filled to `fraction` of its width.
pub fn progress_bar(fraction: f32, palette: Palette) -> Div {
    div()
        .h(px(2.))
        .w_full()
        .bg(rgb(palette.element_selected))
        .child(
            div()
                .h_full()
                .w(gpui::relative(fraction.clamp(0., 1.)))
                .bg(rgb(palette.icon_accent)),
        )
}
