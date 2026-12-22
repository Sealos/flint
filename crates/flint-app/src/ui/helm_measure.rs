//! How wide a pane's lines are, as they are drawn: what sizes the sideways scroll and places a
//! Find match in it. And how far a page goes down them.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

/// The most lines shaped to find the widest one.
const SHAPED: usize = 200;

/// The width of `text` as a pane line draws it.
pub(super) fn text_width(text: &str, window: &mut Window, cx: &App) -> Pixels {
    let run = TextRun {
        len: text.len(),
        font: font(cx.theme().mono_font_family.clone()),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    // `text_xs`, as the lines are drawn.
    let size = rems(0.75).to_pixels(window.rem_size());
    window
        .text_system()
        .shape_line(text.to_owned().into(), size, &[run], None)
        .width
}

/// How far Page Up and Page Down go in a pane `height` high with lines of `line`: the whole lines
/// it shows less one, so the last of them is still there after it, and one that was cut shows
/// whole. At least one line.
pub(super) fn page(height: Pixels, line: Pixels) -> Pixels {
    // A line that fits but for a rounding error counts.
    let whole = (height / line + 0.01).floor();
    line * (whole - 1.).max(1.)
}

/// The most columns `line` can take: a character outside ASCII may be drawn by another font,
/// wider than the pane's own.
fn most_columns(line: &str) -> usize {
    line.chars()
        .map(|c| match c {
            ' '..='~' => 1,
            c if c.is_control() => 8,
            _ => 3,
        })
        .sum()
}

/// The index of the widest of `lines`, measuring only those that could be: `width` of one, and
/// `column`, that of an ASCII character.
pub(super) fn widest<'a>(
    lines: impl Iterator<Item = &'a str>,
    column: f32,
    mut width: impl FnMut(&str) -> f32,
) -> usize {
    let mut candidates: Vec<(usize, usize, &str)> = lines
        .enumerate()
        .map(|(ix, line)| (most_columns(line), ix, line))
        .collect();
    candidates.sort_by_key(|(columns, ix, _)| (std::cmp::Reverse(*columns), *ix));
    let mut best = (0, 0.);
    for (columns, ix, line) in candidates.into_iter().take(SHAPED) {
        // No line from here on can be wider.
        if columns as f32 * column <= best.1 + 0.5 {
            break;
        }
        let measured = width(line);
        if measured > best.1 {
            best = (ix, measured);
        }
    }
    best.0
}

#[cfg(test)]
mod tests {
    use gpui_kit::px;

    use super::{most_columns, page, widest};

    // covers #1466: whatever the pane's height, and wherever a scroll left it, every line below
    // is seen whole on the way down.
    #[test]
    fn a_page_skips_no_line() {
        const LINE: f32 = 18.;
        for height in (18..700).map(|h| h as f32) {
            for start in [0., 7.5, 17.] {
                let step = f32::from(page(px(height), px(LINE)));
                let mut top = start;
                let mut next = (top / LINE).ceil() as usize;
                for _ in 0..50 {
                    let last = ((top + height) / LINE + 0.001).floor() as usize;
                    let first = (top / LINE - 0.001).ceil() as usize;
                    // A pane of one line and a bit shows none whole between two.
                    assert!(
                        first <= next || height < 2. * LINE,
                        "{height} from {start}: {next} skipped"
                    );
                    next = next.max(last);
                    top += step;
                }
                assert!(next > 45, "{height} from {start}: only to {next}");
            }
        }
        assert_eq!(page(px(0.), px(LINE)), px(LINE));
    }

    #[test]
    fn the_widest_line_is_the_one_measured_widest() {
        // As a font with accented letters as wide as others draws them.
        let even = |line: &str| line.chars().count() as f32;
        let text = ["é".repeat(400), "x".repeat(600), "short".to_owned()];
        let lines = || text.iter().map(String::as_str);
        assert_eq!(widest(lines(), 1., even), 1);
        // And as one that draws them twice as wide.
        let wide = |line: &str| {
            line.chars()
                .map(|c| if c.is_ascii() { 1. } else { 2. })
                .sum()
        };
        assert_eq!(widest(lines(), 1., wide), 0);
    }

    #[test]
    fn only_lines_that_could_be_widest_are_measured() {
        let mut measured = 0;
        let text = ["a".repeat(30), "b".repeat(20), "c".repeat(10)];
        let found = widest(text.iter().map(String::as_str), 1., |line| {
            measured += 1;
            line.len() as f32
        });
        assert_eq!((found, measured), (0, 1));
        assert_eq!(most_columns("a\té"), 12);
    }
}
