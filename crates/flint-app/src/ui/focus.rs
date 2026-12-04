//! Focus housekeeping for views that close others.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    App, Div, FocusHandle, InteractiveElement, IntoElement, ParentElement as _, ScrollAnchor,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Window, div,
};

use super::dashboard::{FocusNextLink, FocusPreviousLink};

/// What runs after Up or Down moved focus.
pub type AfterMove = Rc<dyn Fn(&mut Window, &mut App)>;

/// Makes `element` a "Dashboard" scope: Up and Down move focus between the links inside `scope`,
/// as on the cluster overview. For the set dashboard and Home, whose cards are made of buttons.
#[cfg(test)]
pub fn link_focus<E: InteractiveElement>(element: E, scope: &FocusHandle) -> E {
    link_focus_then(element, scope, Rc::new(|_, _| {}))
}

/// `link_focus`, and `then` runs after each move: to scroll what took focus into view.
pub fn link_focus_then<E: InteractiveElement>(
    element: E,
    scope: &FocusHandle,
    then: AfterMove,
) -> E {
    let (next, previous) = (scope.clone(), scope.clone());
    let after = then.clone();
    element
        .key_context("Dashboard")
        .on_action(move |_: &FocusNextLink, window, cx| {
            cycle_focus_within(&next, true, window, cx);
            then(window, cx);
        })
        .on_action(move |_: &FocusPreviousLink, window, cx| {
            cycle_focus_within(&previous, false, window, cx);
            after(window, cx);
        })
}

/// A focus handle for each block (a card, a row) of a long screen made of buttons, kept across
/// frames, so the block Up or Down moved into can be scrolled into view.
#[derive(Default)]
pub struct RevealBlocks(RefCell<HashMap<SharedString, FocusHandle>>);

/// The blocks drawn in one frame of a screen that scrolls with `scroll`.
pub struct Reveals<'a> {
    blocks: &'a RevealBlocks,
    scroll: &'a ScrollHandle,
    drawn: Vec<(FocusHandle, ScrollAnchor)>,
}

impl<'a> Reveals<'a> {
    pub fn new(blocks: &'a RevealBlocks, scroll: &'a ScrollHandle) -> Self {
        Self {
            blocks,
            scroll,
            drawn: Vec::new(),
        }
    }

    /// `child` as the block `key`, which names it among the screen's blocks.
    pub fn block(
        &mut self,
        key: impl Into<SharedString>,
        child: impl IntoElement,
        cx: &App,
    ) -> Stateful<Div> {
        let key: SharedString = key.into();
        let handle = self
            .blocks
            .0
            .borrow_mut()
            .entry(key.clone())
            .or_insert_with(|| cx.focus_handle())
            .clone();
        let anchor = ScrollAnchor::for_handle(self.scroll.clone());
        self.drawn.push((handle.clone(), anchor.clone()));
        div()
            .id(SharedString::from(format!("block-{key}")))
            .track_focus(&handle)
            .anchor_scroll(Some(anchor))
            .child(child)
    }

    /// What to run after Up or Down: `then`, and the block that took focus scrolls into view.
    pub fn after_move(self, then: AfterMove) -> AfterMove {
        let drawn = self.drawn;
        Rc::new(move |window, cx| {
            then(window, cx);
            for (handle, anchor) in &drawn {
                if handle.contains_focused(window, cx) {
                    anchor.scroll_to(window, cx);
                }
            }
        })
    }
}

/// Moves focus to the next (or previous) tab stop inside `scope`, wrapping around: the window's
/// tab order is walked until it comes back inside. With no tab stop inside, focus stays.
///
/// Reads the last drawn frame, so a `scope` opened in this frame has no stops yet.
pub fn cycle_focus_within(scope: &FocusHandle, forward: bool, window: &mut Window, cx: &mut App) {
    let start = window.focused(cx);
    let mut first = None;
    loop {
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        let now = window.focused(cx);
        if now.as_ref().is_some_and(|f| f != scope) && scope.contains_focused(window, cx) {
            return;
        }
        // Round the whole order, or nothing to move to.
        if now.is_none() || now == start || now == first {
            break;
        }
        first = first.or(now);
    }
    match start {
        Some(start) => window.focus(&start, cx),
        None => window.blur(cx),
    }
}

/// Lets the window drop the text field it last saw focused, once focus has moved off it.
///
/// gpui-component's window state keeps a strong handle to the focused text field (a list's
/// filter, a log tab's search, a detail pane's YAML). It forgets the field when the field draws
/// again without focus, or lazily when asked which field has focus
/// (`WindowExt::focused_input`, which drops an entry whose field no longer has focus). This
/// relies on that lazy drop; the leak tests closing views with a focused field are what would
/// catch upstream changing it.
///
/// A field whose view was dropped never draws again, and nor does one in a dock tab that is not
/// active (`Dock::render` draws only the active tab) until that tab is shown. Without this, a
/// dropped view's field stays alive with its text until another field takes focus. Call after
/// a view that owns a text field is dropped and focus has moved off it; a field that still has
/// focus is kept.
///
/// `window` must be one gpui-kit opened (`gpui_kit::open_window`), which installs the root that
/// holds that state; in a bare test window this panics.
pub fn release_unfocused_input(window: &mut Window, cx: &mut App) {
    let _ = window.has_focused_input(cx);
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::input::{Input, InputState};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Context, Entity, FocusHandle, Focusable as _, IntoElement,
        ParentElement as _, Render, TestAppContext, Window, WindowOptions, div,
    };

    use super::release_unfocused_input;

    /// A window that draws one text field until it is taken away.
    struct Holder {
        input: Option<Entity<InputState>>,
        focus: FocusHandle,
    }

    impl Render for Holder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().children(self.input.as_ref().map(Input::new))
        }
    }

    // A field taken out of the window while focused is freed once focus moves on and the
    // window is asked; while it has focus it is kept.
    #[gpui_kit::test]
    fn a_closed_field_goes_once_focus_moved_on(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, holder) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                let input = cx.new(|cx| InputState::new(window, cx));
                cx.new(|cx| Holder {
                    input: Some(input),
                    focus: cx.focus_handle(),
                })
            })
            .unwrap()
        });
        let draw = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        };
        draw(cx);
        let field = holder.read_with(cx, |h, _| h.input.clone().unwrap());
        cx.update_window(window, |_, window, cx| {
            let focus = field.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        })
        .unwrap();
        draw(cx);
        let weak = field.downgrade();
        drop(field);
        holder.update(cx, |h, cx| {
            h.input = None;
            cx.notify();
        });
        draw(cx);

        cx.update_window(window, |_, window, cx| release_unfocused_input(window, cx))
            .unwrap();
        assert!(weak.upgrade().is_some(), "kept while it has focus");

        let other = holder.read_with(cx, |h, _| h.focus.clone());
        cx.update_window(window, |_, window, cx| {
            window.focus(&other, cx);
            release_unfocused_input(window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        weak.assert_released();
    }
}
