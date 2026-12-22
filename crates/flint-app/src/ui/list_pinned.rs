//! Keeps a list's first columns in view while the rest scroll sideways under them.
//!
//! The header and the rows lie in one sideways scroller. Of each, the part to keep is drawn moved
//! back by the scroll, and the part that scrolls is cut off where the kept part ends, so nothing
//! shows or takes the pointer behind it and the row's own background and hover stay whole.

use gpui_kit::component::{ActiveTheme as _, h_flex};
use gpui_kit::*;

/// `child`, kept where it is while `scroll` moves what is around it. `edge` draws a line on its
/// right side while there is something scrolled behind it.
pub(super) fn keep(child: impl IntoElement, scroll: &ScrollHandle, edge: bool) -> Sideways {
    Sideways {
        child: child.into_any_element(),
        scroll: scroll.clone(),
        part: Part::Kept { edge },
    }
}

/// `child`, scrolled with `scroll` and cut off where the part before it, which [`keep`] keeps,
/// ends.
pub(super) fn under(child: impl IntoElement, scroll: &ScrollHandle) -> Sideways {
    Sideways {
        child: child.into_any_element(),
        scroll: scroll.clone(),
        part: Part::Under,
    }
}

/// A row's `cells`, the first `kept` of them kept in view while `scroll` moves the others.
pub(super) fn cells(
    mut cells: Vec<AnyElement>,
    kept: usize,
    scroll: &ScrollHandle,
) -> [Sideways; 2] {
    let rest = cells.split_off(kept.min(cells.len()));
    let part = |cells: Vec<AnyElement>| h_flex().h_full().flex_none().children(cells);
    [
        keep(part(cells), scroll, kept > 0),
        under(part(rest), scroll),
    ]
}

#[derive(Clone, Copy)]
enum Part {
    Kept { edge: bool },
    Under,
}

pub(super) struct Sideways {
    child: AnyElement,
    scroll: ScrollHandle,
    part: Part,
}

impl IntoElement for Sideways {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Sideways {
    type RequestLayoutState = ();
    /// How far the table is scrolled, never negative.
    type PrepaintState = Pixels;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Pixels {
        // Read here, not when the row is built: by now the scroller has cut the offset to what
        // its content allows.
        let scrolled = -self.scroll.offset().x;
        match self.part {
            Part::Kept { .. } => window.with_element_offset(point(scrolled, px(0.)), |window| {
                self.child.prepaint(window, cx)
            }),
            Part::Under => window.with_content_mask(cut(bounds, scrolled), |window| {
                self.child.prepaint(window, cx)
            }),
        };
        scrolled
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        scrolled: &mut Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self.part {
            Part::Kept { edge } => {
                self.child.paint(window, cx);
                if edge && *scrolled > px(0.) {
                    let line = Bounds {
                        origin: point(bounds.right() + *scrolled - px(1.), bounds.top()),
                        size: size(px(1.), bounds.size.height),
                    };
                    window.paint_quad(fill(line, cx.theme().border));
                }
            }
            Part::Under => window.with_content_mask(cut(bounds, *scrolled), |window| {
                self.child.paint(window, cx)
            }),
        }
    }
}

/// What still shows of a scrolled part at `bounds`: it starts where the kept part, drawn
/// `scrolled` further right than laid out, ends.
fn cut(bounds: Bounds<Pixels>, scrolled: Pixels) -> Option<ContentMask<Pixels>> {
    (scrolled > px(0.)).then(|| {
        let left = (bounds.left() + scrolled).min(bounds.right());
        ContentMask {
            bounds: Bounds::from_corners(point(left, bounds.top()), bounds.bottom_right()),
        }
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, point, px, size};

    use super::cut;

    #[test]
    fn the_scrolled_part_is_cut_where_the_kept_part_ends() {
        let bounds = Bounds {
            origin: point(px(-60.), px(10.)),
            size: size(px(300.), px(24.)),
        };
        assert!(cut(bounds, px(0.)).is_none(), "nothing is cut at rest");
        // Scrolled by 160: the kept part ends where this one was laid out unscrolled.
        let shown = cut(bounds, px(160.)).unwrap().bounds;
        assert_eq!(shown.left(), px(100.));
        assert_eq!(shown.bottom_right(), bounds.bottom_right());
        let gone = cut(bounds, px(400.)).unwrap().bounds;
        assert_eq!(gone.size.width, px(0.));
    }
}
