//! Focus housekeeping for views that close others.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    App, Bounds, Div, FocusHandle, InteractiveElement, IntoElement, ParentElement as _, Pixels,
    Point, ScrollHandle, SharedString, Stateful, Styled as _, Window, div, point, px,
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

/// A focus handle for each block of a long screen made of buttons, kept from one frame to the
/// next while the block is drawn, so the block focus moved into can be scrolled into view.
#[derive(Default)]
pub struct RevealBlocks {
    handles: RefCell<HashMap<SharedString, FocusHandle>>,
    drawn: RefCell<Vec<(FocusHandle, DrawnAt)>>,
}

impl RevealBlocks {
    /// How many blocks the last frame drew, for tests.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.handles.borrow().len()
    }

    /// Scrolls `scroll` so the block holding focus, if any, is inside its view.
    pub fn reveal_focused(&self, scroll: &ScrollHandle, window: &mut Window, cx: &App) {
        let drawn = self.drawn.borrow().clone();
        reveal_focused(&drawn, scroll, window, cx);
    }

    /// The focus handle `key` has while it is drawn.
    pub fn handle(&self, key: &str) -> Option<FocusHandle> {
        self.handles.borrow().get(key).cloned()
    }

    /// Scrolls `scroll` so the blocks `keys`, those of them drawn, are together inside its view.
    pub fn reveal(&self, keys: &[String], scroll: &ScrollHandle, window: &mut Window) {
        let wanted: Vec<_> = keys.iter().filter_map(|key| self.handle(key)).collect();
        let drawn = self
            .drawn
            .borrow()
            .iter()
            .filter(|(handle, _)| wanted.contains(handle))
            .filter_map(|(_, at)| at.get())
            .reduce(|(all, offset), (bounds, _)| (all.union(&bounds), offset));
        if let Some((bounds, offset)) = drawn {
            reveal(scroll, bounds, offset, window);
        }
    }
}

/// Where a block was last drawn, and the scroll offset it was drawn at.
type DrawnAt = Rc<Cell<Option<(Bounds<Pixels>, Point<Pixels>)>>>;

/// The blocks drawn in one frame of a screen that scrolls with `scroll`.
pub struct Reveals<'a> {
    blocks: &'a RevealBlocks,
    scroll: &'a ScrollHandle,
    /// The last frame's handles; those of blocks not drawn again are dropped with this.
    previous: HashMap<SharedString, FocusHandle>,
}

impl<'a> Reveals<'a> {
    pub fn new(blocks: &'a RevealBlocks, scroll: &'a ScrollHandle) -> Self {
        blocks.drawn.borrow_mut().clear();
        Self {
            blocks,
            scroll,
            previous: blocks.handles.take(),
        }
    }

    /// A focus handle kept from one frame to the next while `key` is drawn, without wrapping a
    /// block for scrolling: for grouping controls (a card in a grid, a section to jump to).
    pub fn handle(&mut self, key: impl Into<SharedString>, cx: &App) -> FocusHandle {
        let key: SharedString = key.into();
        let handle = self
            .previous
            .remove(&key)
            .unwrap_or_else(|| cx.focus_handle());
        self.blocks.handles.borrow_mut().insert(key, handle.clone());
        handle
    }

    /// The focus handle `key` was given in this frame, if it is drawn.
    pub fn drawn_handle(&self, key: &str) -> Option<FocusHandle> {
        self.blocks.handle(key)
    }

    /// `child` as the block `key`, which names it among the screen's blocks. A block holds one
    /// control or one line of them: what is revealed is the whole block, so a block taller than
    /// its control could leave the control out of view.
    pub fn block(
        &mut self,
        key: impl Into<SharedString>,
        child: impl IntoElement,
        cx: &App,
    ) -> Stateful<Div> {
        let key: SharedString = key.into();
        let handle = self.handle(key.clone(), cx);
        let drawn = DrawnAt::default();
        self.blocks
            .drawn
            .borrow_mut()
            .push((handle.clone(), drawn.clone()));
        let scroll = self.scroll.clone();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .on_children_prepainted(move |bounds, _, _| {
                drawn.set(bounds.first().map(|bounds| (*bounds, scroll.offset())));
            })
            .child(child)
            .id(SharedString::from(format!("block-{key}")))
            .track_focus(&handle)
    }

    /// What to run after Up or Down: `then`, and the block that took focus scrolls into view.
    pub fn after_move(self, then: AfterMove) -> AfterMove {
        let drawn = self.blocks.drawn.borrow().clone();
        let scroll = self.scroll.clone();
        Rc::new(move |window, cx| {
            then(window, cx);
            reveal_focused(&drawn, &scroll, window, cx);
        })
    }
}

fn reveal_focused(
    drawn: &[(FocusHandle, DrawnAt)],
    scroll: &ScrollHandle,
    window: &mut Window,
    cx: &App,
) {
    for (handle, at) in drawn {
        if handle.contains_focused(window, cx)
            && let Some((bounds, offset)) = at.get()
        {
            reveal(scroll, bounds, offset, window);
        }
    }
}

/// Scrolls `scroll` as little as puts `bounds`, drawn at the offset `at`, inside its view. What
/// is taller than the view keeps its top edge in it.
fn reveal(scroll: &ScrollHandle, bounds: Bounds<Pixels>, at: Point<Pixels>, window: &mut Window) {
    let view = scroll.bounds();
    let above = view.top() - bounds.top();
    let below = bounds.bottom() - view.bottom();
    let shift = if above > px(0.) {
        above
    } else if below > px(0.) {
        -below.min(-above)
    } else {
        px(0.)
    };
    let target = point(at.x, at.y + shift);
    if target != scroll.offset() {
        scroll.set_offset(target);
        window.refresh();
    }
}

/// The tab stops inside `scope` (excluding `scope` itself), in the window's tab order.
///
/// Reads the last drawn frame, so a `scope` opened in this frame has no stops yet.
/// Leaves focus where it was.
pub fn tab_stops_within(
    scope: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Vec<FocusHandle> {
    let start = window.focused(cx);
    window.blur(cx);
    let mut stops = Vec::new();
    let mut first = None;
    loop {
        window.focus_next(cx);
        let Some(now) = window.focused(cx) else {
            break;
        };
        if first.as_ref() == Some(&now) {
            break;
        }
        if first.is_none() {
            first = Some(now.clone());
        }
        if now != *scope && scope.contains_focused(window, cx) {
            stops.push(now);
        }
    }
    match start {
        Some(start) => window.focus(&start, cx),
        None => window.blur(cx),
    }
    stops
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
        AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
        IntoElement, ParentElement as _, Render, ScrollHandle, TestAppContext, Window,
        WindowOptions, div,
    };

    use super::{RevealBlocks, Reveals, release_unfocused_input, tab_stops_within};

    // A block keeps its focus handle while it is drawn frame after frame; one no longer drawn
    // leaves nothing behind.
    #[gpui_kit::test]
    fn only_the_blocks_drawn_keep_a_handle(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let (blocks, scroll) = (RevealBlocks::default(), ScrollHandle::new());
            let frame = |keys: &[&'static str]| {
                let mut reveals = Reveals::new(&blocks, &scroll);
                for key in keys {
                    drop(reveals.block(*key, div(), cx));
                }
                blocks
                    .drawn
                    .borrow()
                    .iter()
                    .map(|(handle, _)| handle.clone())
                    .collect::<Vec<_>>()
            };
            let first = frame(&["a", "b"]);
            let second = frame(&["b", "c"]);
            assert_eq!(second[0], first[1], "b keeps its handle");
            assert_eq!(blocks.len(), 2, "a is dropped");
            assert_ne!(frame(&["a"])[0], first[0]);
            assert_eq!(blocks.len(), 1);
        });
    }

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

    struct ScopedStops {
        scope: FocusHandle,
        first: FocusHandle,
        second: FocusHandle,
        outside: FocusHandle,
    }

    impl Render for ScopedStops {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .child(
                    div()
                        .track_focus(&self.scope)
                        .child(div().track_focus(&self.first))
                        .child(div().track_focus(&self.second)),
                )
                .child(div().track_focus(&self.outside))
        }
    }

    #[gpui_kit::test]
    fn tab_stops_within_lists_stops_in_order_and_keeps_focus(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| ScopedStops {
                    scope: cx.focus_handle(),
                    first: cx.focus_handle().tab_stop(true),
                    second: cx.focus_handle().tab_stop(true),
                    outside: cx.focus_handle().tab_stop(true),
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        let (scope, first, second, outside) = view.read_with(cx, |v, _| {
            (
                v.scope.clone(),
                v.first.clone(),
                v.second.clone(),
                v.outside.clone(),
            )
        });
        cx.update_window(window, |_, window, cx| {
            window.focus(&second, cx);
            let stops = tab_stops_within(&scope, window, cx);
            assert_eq!(stops, vec![first.clone(), second.clone()]);
            assert!(second.is_focused(window), "leaves focus where it was");
            assert!(!stops.contains(&outside));
            assert!(!stops.contains(&scope));
        })
        .unwrap();
    }
}
