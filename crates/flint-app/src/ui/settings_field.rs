//! The frame shared by the text fields of Settings: a ring, the Tab and Escape handling of the
//! view, and the error under the field. The Network and the Logs and Paths sections build their
//! fields with it.

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::input::{Escape, IndentInline, OutdentInline};
use gpui_kit::component::{Theme, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::settings_view::{NextSettingsControl, PreviousSettingsControl};

/// `input` in a box `width` wide, ringed while `on` (red while `error` is set), with `error`
/// under it as `error_id`. Inside the box, Tab and Shift-Tab go on round the view (`view`) and
/// Escape leaves the field for the view, as they do outside it.
pub(super) fn field_frame(
    view: &FocusHandle,
    width: Pixels,
    on: bool,
    error: Option<String>,
    error_id: &'static str,
    input: impl IntoElement,
    theme: &Theme,
) -> Div {
    let border = match border_for(error.is_some(), on) {
        Border::Danger => theme.danger,
        Border::Ring => theme.ring,
        Border::Plain => theme.background,
    };
    let view = view.clone();
    v_flex()
        .gap_1()
        .child(
            div()
                .w(width)
                .rounded_md()
                .border_2()
                .border_color(border)
                // The field's own Tab, Shift-Tab and Escape, caught before it handles them.
                .capture_action({
                    let view = view.clone();
                    move |_: &IndentInline, window, cx| {
                        view.focus(window, cx);
                        window.dispatch_action(NextSettingsControl.boxed_clone(), cx);
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let view = view.clone();
                    move |_: &OutdentInline, window, cx| {
                        view.focus(window, cx);
                        window.dispatch_action(PreviousSettingsControl.boxed_clone(), cx);
                        cx.stop_propagation();
                    }
                })
                .capture_action(move |_: &Escape, window, cx| {
                    view.focus(window, cx);
                    cx.stop_propagation();
                })
                .child(input),
        )
        .when_some(error, |el, error| {
            el.child(
                div()
                    .id(error_id)
                    .text_xs()
                    .text_color(theme.danger)
                    .aria_label(error.clone())
                    .child(error)
                    .test_support(),
            )
        })
}

#[derive(Debug, PartialEq, Eq)]
enum Border {
    Danger,
    Ring,
    Plain,
}

/// An error wins over the ring of the field under the cursor.
fn border_for(errored: bool, on: bool) -> Border {
    if errored {
        Border::Danger
    } else if on {
        Border::Ring
    } else {
        Border::Plain
    }
}

#[cfg(test)]
mod tests {
    use super::{Border, border_for};

    #[test]
    fn an_error_wins_over_the_ring() {
        assert_eq!(border_for(true, true), Border::Danger);
        assert_eq!(border_for(true, false), Border::Danger);
        assert_eq!(border_for(false, true), Border::Ring);
        assert_eq!(border_for(false, false), Border::Plain);
    }
}
