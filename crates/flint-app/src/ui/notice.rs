//! A strip that states something about the content below it (stale rows, a
//! limited list, a deleted object), used by the list and the detail view alike.

// module-tests: list_tests.rs (the Reconnecting and Failed view tests render these banners)

use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::registry;
use super::tooltip_text::{SHOW_DELAY, cap_width};

/// The most lines a notice or a caption wraps to: enough for a server's sentence in a narrow
/// pane. A longer message ends in an ellipsis, and its tooltip still has all of it.
const MAX_NOTICE_LINES: usize = 6;

/// The most of its pane's height a notice takes, so that the content under it stays visible
/// however short the pane gets. A taller message scrolls inside the strip.
const MAX_PANE_SHARE: f32 = 0.25;
/// A strip with one line of text or an extra-small control: the least a notice shrinks to.
const ONE_LINE_HEIGHT: Rems = Rems(29. / crate::ui::text_size::BASE);
/// A [`notice_detail`] with its headline and one line of detail.
const TWO_LINE_HEIGHT: Rems = Rems(50. / crate::ui::text_size::BASE);

/// `text` wrapped to at most [`MAX_NOTICE_LINES`] lines, with an ellipsis if that cuts it.
pub(in crate::ui) fn clamped(text: Div) -> Div {
    text.line_clamp(MAX_NOTICE_LINES).text_ellipsis()
}

/// The tinted strip every notice is drawn in, at least `least` tall and within its share of
/// the pane.
fn strip(id: impl Into<ElementId>, color: Hsla, least: Rems) -> Stateful<Div> {
    tinted(id, color, least)
        .max_h(relative(MAX_PANE_SHARE))
        .overflow_y_scroll()
}

/// [`strip`] without its height cap and scroll: a line of a [`notice_stack`], which caps and
/// scrolls them all, so a line that wraps is never cut inside it.
fn tinted(id: impl Into<ElementId>, color: Hsla, least: Rems) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .flex_none()
        .min_h(least)
        .text_xs()
        .bg(color.opacity(0.08))
        .border_b_1()
        .border_color(color.opacity(0.3))
}

/// A strip's text beside its control. Inside the strip rather than the strip itself, so that
/// centring cannot push the top of a tall message out of the scroll range.
fn with_control(text: impl IntoElement, control: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(text)
        .child(div().flex_none().child(control))
}

/// A tinted strip with a headline and a second line, with a control at its end.
pub fn notice_detail(
    id: impl Into<ElementId>,
    headline: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    color: Hsla,
    muted: Hsla,
    control: impl IntoElement,
) -> Stateful<Div> {
    strip(id, color, TWO_LINE_HEIGHT).child(with_control(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(notice_text(headline, color))
            .child(notice_text(detail, muted)),
        control,
    ))
}

/// A tinted strip with a headline and controls, and the expanded detail beneath them.
/// The detail wraps in full and scrolls when it exceeds the strip's share of the pane.
pub fn notice_with_disclosure(
    id: impl Into<ElementId>,
    headline: impl Into<SharedString>,
    detail: Option<impl IntoElement>,
    color: Hsla,
    control: impl IntoElement,
) -> Stateful<Div> {
    let least = if detail.is_some() {
        TWO_LINE_HEIGHT
    } else {
        ONE_LINE_HEIGHT
    };
    strip(id, color, least)
        .child(with_control(
            div().flex_1().min_w_0().child(notice_text(headline, color)),
            control,
        ))
        .children(detail.map(|detail| div().mt_0p5().child(detail)))
}

fn notice_text(text: impl Into<SharedString>, color: Hsla) -> impl IntoElement {
    let text = text.into();
    div().text_color(color).child(text.clone()).test_text(text)
}

/// The expanded error text, with wrapping and the full message available to read.
pub fn error_detail(
    id: impl Into<ElementId>,
    detail: impl Into<SharedString>,
    muted: Hsla,
) -> impl IntoElement {
    div()
        .id(id)
        .min_w_0()
        .child(notice_text(detail, muted))
        .test_support()
}

/// Shows or hides the error details in the tab that owns this control.
pub fn details_button(id: impl Into<ElementId>, shown: bool) -> Button {
    Button::new(id)
        .label(if shown {
            "Hide details"
        } else {
            "Show details"
        })
        .xsmall()
        .ghost()
        .on_click(registry::on_click(registry::ToggleTabErrorDetails))
}

/// A tinted strip in `color` with `text` wrapped to at most [`MAX_NOTICE_LINES`] lines; the
/// full text is in a tooltip, so a long server message is readable without widening the pane.
pub fn notice(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    color: Hsla,
) -> Stateful<Div> {
    let text: SharedString = text.into();
    let full = text.clone();
    strip(id, color, ONE_LINE_HEIGHT)
        .text_color(color)
        .child(clamped(div()).child(text))
        .tooltip(move |window, cx| cap_width(Tooltip::new(full.clone())).build(window, cx))
        .tooltip_show_delay(SHOW_DELAY)
}

/// Notices stacked under one another within one notice's share of the pane: past it, the stack
/// scrolls, so many lines never push the content under them out of the window. Its lines are
/// [`stacked_notice_with`]s, which neither cap nor scroll on their own.
pub(in crate::ui) fn notice_stack(
    id: impl Into<ElementId>,
    notices: impl IntoIterator<Item = AnyElement>,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .flex_col()
        .max_h(relative(MAX_PANE_SHARE))
        .overflow_y_scroll()
        .children(notices)
}

/// A [`notice`] with a control at its end (a Reconnect or Restart button).
pub fn notice_with(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    color: Hsla,
    control: impl IntoElement,
) -> Stateful<Div> {
    text_with_control(strip(id, color, ONE_LINE_HEIGHT), text, color, control)
}

/// A line of a [`notice_stack`]: a [`notice_with`] as tall as its text, which only the stack
/// scrolls.
pub(in crate::ui) fn stacked_notice_with(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    color: Hsla,
    control: impl IntoElement,
) -> Stateful<Div> {
    text_with_control(tinted(id, color, ONE_LINE_HEIGHT), text, color, control)
}

fn text_with_control(
    strip: Stateful<Div>,
    text: impl Into<SharedString>,
    color: Hsla,
    control: impl IntoElement,
) -> Stateful<Div> {
    let text: SharedString = text.into();
    let full = text.clone();
    strip.text_color(color).child(with_control(
        clamped(div().flex_1().min_w_0())
            .child(text)
            .id("notice-text")
            .tooltip(move |window, cx| cap_width(Tooltip::new(full.clone())).build(window, cx))
            .tooltip_show_delay(SHOW_DELAY),
        control,
    ))
}

/// The active context's move to another API server, as exact URLs: sanitize them to show them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ServerMove {
    pub old: Option<String>,
    pub new: Option<String>,
}

/// The server the active context was last confirmed at.
#[derive(Debug)]
struct ConfirmedServer {
    context: String,
    endpoint: u64,
    server: Option<String>,
}

/// Notices when the active context moves to another server. Only servers the core confirmed
/// count: one shown while a kubeconfig file can't be read may be a fallback. Choosing another
/// context starts over.
#[derive(Debug, Default)]
pub(in crate::ui) struct ServerMoves {
    seen: Option<ConfirmedServer>,
    moved: Option<ServerMove>,
    /// The context now shows a server no load confirmed, so a move's new server may not be it.
    unconfirmed: bool,
}

impl ServerMoves {
    /// The last move of the active context, until another context is chosen. Kept but not
    /// given while the context shows an unconfirmed server.
    pub fn moved(&self) -> Option<&ServerMove> {
        self.moved.as_ref().filter(|_| !self.unconfirmed)
    }

    /// No context is active.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Takes in the active context as it is now.
    pub fn observe(&mut self, context: &str, endpoint: u64, confirmed: bool, server: Option<&str>) {
        if self.seen.as_ref().is_some_and(|s| s.context != context) {
            self.clear();
        }
        self.unconfirmed = !confirmed;
        if !confirmed {
            return;
        }
        if let Some(seen) = &self.seen
            && seen.endpoint != endpoint
            && seen.server.as_deref() != server
        {
            self.moved = Some(ServerMove {
                old: seen.server.clone(),
                new: server.map(str::to_owned),
            });
        }
        self.seen = Some(ConfirmedServer {
            context: context.to_owned(),
            endpoint,
            server: server.map(str::to_owned),
        });
    }
}

#[cfg(test)]
mod server_move_tests {
    use super::{ServerMove, ServerMoves};

    const OLD: &str = "https://10.0.0.1:6443";
    const NEW: &str = "https://10.0.0.2:6443";

    fn moved() -> Option<ServerMove> {
        Some(ServerMove {
            old: Some(OLD.to_owned()),
            new: Some(NEW.to_owned()),
        })
    }

    #[test]
    fn a_confirmed_move_is_kept_until_another_context_is_chosen() {
        let mut moves = ServerMoves::default();
        moves.observe("dev", 1, true, Some(OLD));
        assert_eq!(moves.moved(), None);
        moves.observe("dev", 2, true, Some(NEW));
        assert_eq!(moves.moved().cloned(), moved());
        moves.observe("dev", 2, true, Some(NEW));
        assert_eq!(moves.moved().cloned(), moved());
        moves.observe("prod", 7, true, Some(OLD));
        assert_eq!(moves.moved(), None);
    }

    #[test]
    fn a_fallback_server_is_not_a_move() {
        let mut moves = ServerMoves::default();
        moves.observe("dev", 1, true, Some(OLD));
        moves.observe("dev", 2, false, Some(NEW));
        assert_eq!(moves.moved(), None);
        // Confirmed back where it was: nothing moved.
        moves.observe("dev", 3, true, Some(OLD));
        assert_eq!(moves.moved(), None);
        // A later confirmed move is compared with the last confirmed server.
        moves.observe("dev", 4, false, Some(NEW));
        moves.observe("dev", 4, true, Some(NEW));
        assert_eq!(moves.moved().cloned(), moved());
    }

    #[test]
    fn a_move_is_not_given_while_a_fallback_shows() {
        let mut moves = ServerMoves::default();
        moves.observe("dev", 1, true, Some(OLD));
        moves.observe("dev", 2, true, Some(NEW));
        // The core keeps the confirmed endpoint while another server shows.
        moves.observe("dev", 2, false, Some("https://10.0.0.3:6443"));
        assert_eq!(moves.moved(), None);
        moves.observe("dev", 2, true, Some(NEW));
        assert_eq!(moves.moved().cloned(), moved());
    }

    #[test]
    fn the_same_endpoint_is_not_a_move() {
        let mut moves = ServerMoves::default();
        moves.observe("dev", 1, true, Some(OLD));
        // A trailing slash keeps the endpoint.
        moves.observe("dev", 1, true, Some("https://10.0.0.1:6443/"));
        assert_eq!(moves.moved(), None);
    }
}

#[cfg(test)]
mod tests {
    // Named, not a glob: `gpui_kit::*` would make the `#[test]` the macro expands to its own.
    use super::{
        MAX_NOTICE_LINES, clamped, notice, notice_stack, notice_with, stacked_notice_with,
    };
    use gpui_kit::base::TestSupportExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
        Render, Styled as _, StyledText, TestAppContext, Window, div, px,
    };

    const BANNER: &str = "Reconnecting. These rows may be out of date: connection refused by \
                          https://203.0.113.10:6443; is the API server running, and is the port \
                          right?";
    const TOOLBAR: f32 = 36.;

    struct Narrow;

    impl Render for Narrow {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let color = Hsla::default();
            div()
                .w(px(220.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("whole-text")
                        .test_support()
                        .text_xs()
                        .child(BANNER),
                )
                .child(notice("plain-notice", BANNER, color).test_support())
                .child(
                    notice_with("control-notice", BANNER, color, div().w(px(48.)).h(px(16.)))
                        .test_support(),
                )
        }
    }

    // #424: a reconnect banner in a narrowed list keeps its last words.
    #[gpui_kit::test]
    fn a_long_notice_grows_instead_of_ending_mid_word(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Narrow);
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        let height = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window.into(), |_, window, _| {
                window.find(id).bounds().size.height
            })
            .unwrap()
        };
        let whole = height(cx, "whole-text");
        assert!(whole > px(32.), "the text needs over two lines: {whole:?}");
        assert!(height(cx, "plain-notice") >= whole, "the strip fits it");
        // Beside a control the text has less room, so it needs at least as many lines.
        assert!(
            height(cx, "control-notice") >= whole,
            "and beside a control"
        );
    }

    /// A pane as short as the dock may leave it, with a toolbar, `banners` long notices and a
    /// body that takes what is left.
    struct Pane {
        height: f32,
        banners: usize,
    }

    impl Render for Pane {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let long = BANNER.repeat(6);
            div()
                .w(px(220.))
                .h(px(self.height))
                .flex()
                .flex_col()
                .child(div().flex_none().h(px(TOOLBAR)))
                .children((0..self.banners).map(|ix| {
                    notice(("budget-notice", ix), long.clone(), Hsla::default()).test_support()
                }))
                .child(div().id("pane-body").test_support().flex_1().min_h_0())
        }
    }

    // #424: at the shortest pane the dock leaves (160 or 280), long notices leave the body a
    // header and a row.
    #[gpui_kit::test]
    fn long_notices_leave_the_body_room(cx: &mut TestAppContext) {
        for (height, banners) in [(160., 1), (280., 1), (280., 2)] {
            let window = cx.add_window(|_, _| Pane { height, banners });
            cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
                .unwrap();
            let body = cx
                .update_window(window.into(), |_, window, _| {
                    window.find("pane-body").bounds().size.height
                })
                .unwrap();
            assert!(
                body >= px(48.),
                "{banners} notices in {height}: body {body:?}"
            );
        }
    }

    /// A narrow pane with a stack of two long lines over its body.
    struct Stacked;

    impl Render for Stacked {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let color = Hsla::default();
            let line = |ix: usize| {
                stacked_notice_with(
                    ("stacked-line", ix),
                    BANNER,
                    color,
                    div().w(px(48.)).h(px(16.)),
                )
                .test_support()
                .into_any_element()
            };
            div()
                .w(px(220.))
                .h(px(600.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("whole-text")
                        .test_support()
                        .text_xs()
                        .child(BANNER),
                )
                .child(notice_stack("stack", [line(0), line(1)]).test_support())
                .child(div().flex_1().min_h_0())
        }
    }

    // #1330: a stacked line that wraps keeps all its lines: the stack scrolls, never the line.
    #[gpui_kit::test]
    fn a_wrapped_stacked_line_is_not_cut(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Stacked);
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        let height = |cx: &mut TestAppContext, id: &'static str| {
            cx.update_window(window.into(), |_, window, _| {
                window.find(id).bounds().size.height
            })
            .unwrap()
        };
        let whole = height(cx, "whole-text");
        assert!(whole > px(32.), "the text needs over two lines: {whole:?}");
        let stack = height(cx, "stack");
        assert!(
            stack <= px(150.),
            "the stack keeps its share of the pane: {stack:?}"
        );
        let line = cx
            .update_window(window.into(), |_, window, _| {
                window.find(("stacked-line", 0usize)).bounds().size.height
            })
            .unwrap();
        assert!(
            line >= whole,
            "the line fits its text: {line:?} < {whole:?}"
        );
    }

    struct Clamped(Option<StyledText>);

    impl Render for Clamped {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(120.))
                .child(clamped(div()).children(self.0.take()))
        }
    }

    // #424: text past the last line ends in a marker, so it does not read as complete.
    #[gpui_kit::test]
    fn clamped_text_marks_what_it_cuts(cx: &mut TestAppContext) {
        let text = StyledText::new(BANNER.repeat(4));
        let layout = text.layout().clone();
        let window = cx.add_window(|_, _| Clamped(Some(text)));
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        let lines: usize = layout
            .line_layouts()
            .iter()
            .map(|line| line.wrap_boundaries().len() + 1)
            .sum();
        assert!(lines <= MAX_NOTICE_LINES, "{lines} lines");
        assert!(layout.text().ends_with('…'), "{}", layout.text());
    }
}
