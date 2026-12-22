//! A log tab's Exclude field (UP-48): the lines containing its text are hidden as they arrive,
//! together with "Matching" and the levels. The field is a strip of its own under the toolbar,
//! shown exactly while it hides lines or waits for a text, so no line is left out unsaid. It reads
//! its text as the search does: as a regular expression with Regex, and in a workload's
//! `pod/container` prefixes while they are shown.
// module-tests: log_exclude_tests.rs

use flint_core::SearchQuery;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, IconName, Selectable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

use super::{LogView, SEARCH_DELAY};
use crate::ui::notice::notice;
use crate::ui::registry::{self, ToggleExclude};

/// The text to exclude, and its field.
pub(super) struct Exclude {
    /// The field is open, and its text excludes lines. Closing it keeps the text for next time.
    pub(super) on: bool,
    text: String,
    input: Entity<InputState>,
    /// Why the text, read as a pattern, cannot be used: it hides nothing then.
    error: Option<String>,
    /// What the filter excludes: nothing while the field is closed or empty, or its pattern cannot
    /// be used.
    query: Option<SearchQuery>,
}

impl Exclude {
    pub(super) fn new(window: &mut Window, cx: &mut Context<LogView>) -> (Self, Subscription) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Hide lines containing…"));
        let changes = cx.subscribe_in(&input, window, |view, input, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                let text = input.read(cx).value().to_string();
                view.set_exclude(text, cx);
            }
        });
        let exclude = Exclude {
            on: false,
            text: String::new(),
            input,
            error: None,
            query: None,
        };
        (exclude, changes)
    }

    /// Whether the field is open, and its text: what a reconnected tab takes over.
    pub(super) fn field(&self) -> (bool, String) {
        (self.on, self.text.clone())
    }

    pub(super) fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.focus_handle(cx).is_focused(window)
    }
}

impl LogView {
    /// What the filter excludes now, if anything.
    pub(super) fn exclude_query(&self) -> Option<SearchQuery> {
        self.exclude.query.clone()
    }

    /// Opens or closes the field with `text` in it, as [`Exclude::field`] gave them.
    pub(super) fn set_exclude_field(
        &mut self,
        (on, text): (bool, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.exclude.on = on;
        self.exclude.text = text.clone();
        self.exclude
            .input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        self.apply_exclude(None, cx);
    }

    fn set_exclude(&mut self, text: String, cx: &mut Context<Self>) {
        if text == self.exclude.text {
            return;
        }
        self.exclude.text = text;
        self.apply_exclude(Some(SEARCH_DELAY), cx);
    }

    /// Reads the field again after it, or how it is read (Regex, the prefixes shown), changed, and
    /// filters again if that changes what is excluded: after `delay` while it is being typed.
    pub(super) fn apply_exclude(
        &mut self,
        delay: Option<std::time::Duration>,
        cx: &mut Context<Self>,
    ) {
        let query = (self.exclude.on && !self.exclude.text.is_empty()).then(|| SearchQuery {
            sources: self.format().source,
            regex: self.regex,
            ..SearchQuery::new(self.exclude.text.clone())
        });
        self.exclude.error = query
            .as_ref()
            .and_then(SearchQuery::pattern_error)
            .map(|error| error.to_string());
        let query = query.filter(|_| self.exclude.error.is_none());
        if query != self.exclude.query {
            self.exclude.query = query;
            self.refilter(delay, cx);
        }
        cx.notify();
    }

    /// Opens the field, focused, or closes it and shows the lines it hid.
    pub(super) fn toggle_exclude(
        &mut self,
        _: &ToggleExclude,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focused = self.exclude.is_focused(window, cx);
        self.exclude.on = !self.exclude.on;
        if self.exclude.on {
            let field = self.exclude.input.focus_handle(cx);
            window.focus(&field, cx);
        } else if focused {
            window.focus(&self.focus, cx);
        }
        self.apply_exclude(None, cx);
    }

    /// Esc in the field: the first clears it, the next closes it and moves focus back to the
    /// lines.
    pub(super) fn leave_exclude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.exclude.text.is_empty() {
            self.toggle_exclude(&ToggleExclude, window, cx);
            return;
        }
        self.exclude
            .input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.set_exclude(String::new(), cx);
    }

    /// The toolbar's toggle, beside Matching: an icon, since the row has no room for a word.
    pub(super) fn exclude_button(&self) -> impl IntoElement {
        Button::new("log-exclude")
            .xsmall()
            .ghost()
            .icon(IconName::EyeOff)
            .accessibility_label("Exclude lines")
            .selected(self.exclude.on)
            .tooltip("Hide the lines containing a text (X)")
            .on_click(registry::on_click(ToggleExclude))
    }

    /// The field, under the toolbar at any width, and why its pattern cannot be used.
    pub(super) fn render_exclude(&self, theme: &Theme) -> Option<impl IntoElement> {
        self.exclude.on.then(|| {
            v_flex()
                .flex_none()
                .child(
                    h_flex()
                        .id("log-exclude-strip")
                        .px_2()
                        .py_1()
                        .gap_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .text_xs()
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child("Exclude"),
                        )
                        .child(
                            div().flex_1().min_w_0().max_w(px(360.)).child(
                                Input::new(&self.exclude.input)
                                    .id("log-exclude-text")
                                    .xsmall()
                                    .cleanable(true)
                                    .prefix(Icon::new(IconName::EyeOff).xsmall()),
                            ),
                        )
                        .child(
                            Button::new("log-exclude-close")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .accessibility_label("Stop excluding lines")
                                .tooltip("Show the excluded lines again")
                                .on_click(registry::on_click(ToggleExclude)),
                        )
                        .test_support(),
                )
                .children(self.exclude.error.as_ref().map(|error| {
                    notice(
                        "log-exclude-error",
                        format!("{error}. No line is excluded."),
                        theme.danger,
                    )
                    .test_support()
                }))
        })
    }
}
