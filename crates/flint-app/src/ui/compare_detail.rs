//! One field of a comparison read in full: its path and each cluster's value on wrapped lines,
//! with the first difference marked, and the tooltips of its cells.
//!
//! Everything here is drawn and copied from the [`Comparison`], which never holds a hidden value
//! ([`FieldValue::Hidden`]), so a Secret's stays masked and cannot be copied.

// module-tests: compare_tests.rs

use std::borrow::Cow;

use flint_core::compare::{CompareRow, Comparison, FieldValue, SideState};
use flint_core::display::single_line;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use serde_json::Value;

use super::super::registry;
use super::super::tooltip_text::cap_width;
use super::{
    CollapseCompareRow, CompareView, CopyComparePath, CopyCompareValue, DIFFERS, READING,
    SideHeader, UNLIKE, cell_text, side_name, value_shown,
};

/// The most characters of one value drawn. A longer one, or one of more than
/// [`EXPANDED_LINES`], starts shortly before the first difference; Copy Value takes all of it.
pub(in crate::ui) const EXPANDED_CHARS: usize = 20_000;
/// How much of a longer value is drawn before its first difference.
const BEFORE_DIFFERENCE: usize = 200;
/// The most lines of one value drawn: each is an element, on every draw and for every cluster.
pub(in crate::ui) const EXPANDED_LINES: usize = 1_000;
/// How many lines of a value with more are drawn before its first difference.
const LINES_BEFORE_DIFFERENCE: usize = 20;
/// The most characters and lines of a value a tooltip holds.
const TOOLTIP_CHARS: usize = 600;
const TOOLTIP_LINES: usize = 12;
/// Ends a line of a value that goes on to another, so a trailing or extra newline shows.
const NEWLINE: char = '⏎';

/// A field opened in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailModel {
    pub path: String,
    /// Where the values part, when they do.
    pub note: Option<String>,
    pub sides: Vec<DetailSide>,
}

/// One cluster's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailSide {
    pub name: String,
    pub status: String,
    pub lines: Vec<DetailLine>,
    /// Characters of the value not drawn, before and after the lines.
    pub before: usize,
    pub after: usize,
    /// The value can be copied: it is set, and not hidden.
    pub copy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailLine {
    pub text: String,
    /// The byte of `text` the first difference starts at, on the line that holds it.
    pub mark: Option<usize>,
}

impl DetailModel {
    /// The path and each cluster's lines, for automation and tests.
    #[cfg(any(test, feature = "automation"))]
    pub fn spoken(&self) -> Vec<String> {
        std::iter::once(self.path.clone())
            .chain(self.sides.iter().map(|side| {
                let lines: Vec<&str> = side.lines.iter().map(|l| l.text.as_str()).collect();
                format!("{}: {}", side.name, lines.join("\n"))
            }))
            .collect()
    }
}

/// A set value as text, whole.
pub(super) fn value_text(value: &FieldValue) -> Option<Cow<'_, str>> {
    match value {
        FieldValue::Value(Value::String(text)) => Some(Cow::Borrowed(text)),
        FieldValue::Value(other) => Some(Cow::Owned(other.to_string())),
        _ => None,
    }
}

/// [`value_shown`], with the place `at` of its first difference moved along with a quote.
pub(super) fn value_shown_at<'a>(
    value: &'a FieldValue,
    row: &[FieldValue],
    at: Option<usize>,
) -> Option<(Cow<'a, str>, Option<usize>)> {
    let quoted = value_shown(value, row)?.len() != value_text(value)?.len();
    Some((
        value_shown(value, row)?,
        at.map(|at| at + usize::from(quoted)),
    ))
}

/// The first character at which the set values are not all alike.
fn first_difference(values: &[FieldValue]) -> Option<usize> {
    let texts: Vec<Cow<'_, str>> = values.iter().filter_map(value_text).collect();
    let (first, rest) = texts.split_first()?;
    rest.iter()
        .filter(|text| *text != first)
        .map(|text| {
            first
                .chars()
                .zip(text.chars())
                .take_while(|(a, b)| a == b)
                .count()
        })
        .min()
}

/// Where each value parts from the first set one: its own place, so a long value is drawn
/// around the difference it has. The first value, and any like it, take the earliest.
pub(super) fn differences(values: &[FieldValue]) -> Vec<Option<usize>> {
    let earliest = first_difference(values);
    let reference = values.iter().find_map(value_text);
    values
        .iter()
        .map(|value| {
            let (text, reference) = (value_text(value)?, reference.as_ref()?);
            if text == *reference {
                return earliest;
            }
            Some(
                reference
                    .chars()
                    .zip(text.chars())
                    .take_while(|(a, b)| a == b)
                    .count(),
            )
        })
        .collect()
}

fn difference_note(values: &[FieldValue], at: Option<usize>) -> Option<String> {
    if let Some(at) = at {
        return Some(format!("First difference at character {}.", at + 1));
    }
    let mut set = values.iter().filter(|v| matches!(v, FieldValue::Value(_)));
    let first = set.next()?;
    set.any(|value| value != first).then(|| {
        "These values read alike but differ in type, such as text and a number.".to_owned()
    })
}

/// The lines of `text` to draw, with the first difference at character `at` marked, and how many
/// characters are left out before and after them.
fn lines(text: &str, at: Option<usize>) -> (Vec<DetailLine>, usize, usize) {
    let total = text.chars().count();
    let before = match at {
        Some(at) if total > EXPANDED_CHARS => at.saturating_sub(BEFORE_DIFFERENCE),
        _ => 0,
    };
    let window: String = text.chars().skip(before).take(EXPANDED_CHARS).collect();
    let mut after = total - before - window.chars().count();
    let mut before = before;
    let mut pieces: Vec<&str> = window.split_inclusive('\n').collect();
    if pieces.len() > EXPANDED_LINES {
        // The line holding the difference, or the last when the value ends before it.
        let mut end = before;
        let differs = at.map_or(0, |at| {
            pieces
                .iter()
                .position(|piece| {
                    end += piece.chars().count();
                    at < end
                })
                .unwrap_or(pieces.len() - 1)
        });
        let first = differs
            .saturating_sub(LINES_BEFORE_DIFFERENCE)
            .min(pieces.len() - EXPANDED_LINES);
        let length = |pieces: &[&str]| pieces.iter().map(|p| p.chars().count()).sum::<usize>();
        before += length(&pieces[..first]);
        after += length(&pieces[first + EXPANDED_LINES..]);
        pieces.truncate(first + EXPANDED_LINES);
        pieces.drain(..first);
    }
    let mut position = before;
    let mut lines = Vec::new();
    for piece in pieces {
        let body = piece.strip_suffix('\n');
        let ends = body.is_some();
        let body = body.unwrap_or(piece);
        let length = piece.chars().count();
        let mark = at
            .filter(|at| (position..position + length).contains(at))
            .map(|at| {
                let start: String = body.chars().take(at - position).collect();
                single_line(&start).len()
            });
        let mut shown = single_line(body);
        if ends {
            shown.push(NEWLINE);
        }
        lines.push(DetailLine { text: shown, mark });
        position += length;
    }
    (lines, before, after)
}

pub(super) fn detail(row: &CompareRow, headers: &[SideHeader], sides: &[SideState]) -> DetailModel {
    let at = first_difference(&row.values);
    DetailModel {
        path: single_line(&row.path),
        note: difference_note(&row.values, at),
        sides: row
            .values
            .iter()
            .zip(headers)
            .zip(sides)
            .zip(differences(&row.values))
            .map(|(((value, header), side), at)| {
                let text = value_text(value);
                let (lines, before, after) = match value_shown_at(value, &row.values, at) {
                    // Nothing in an empty value to mark.
                    Some((quoted, _)) if text.as_deref() == Some("") => lines_of(&quoted),
                    Some((text, at)) => lines(&text, at),
                    None => lines_of(&cell_text(value, side, &row.values)),
                };
                DetailSide {
                    name: header.name.clone(),
                    status: header.full.clone(),
                    lines,
                    before,
                    after,
                    copy: text.is_some(),
                }
            })
            .collect(),
    }
}

/// A field kept open while the clusters are read again, before its row is back.
fn reading(path: &str, headers: &[SideHeader]) -> DetailModel {
    let side = |header: &SideHeader| {
        let (lines, before, after) = lines_of(READING);
        DetailSide {
            name: header.name.clone(),
            status: header.full.clone(),
            lines,
            before,
            after,
            copy: false,
        }
    };
    DetailModel {
        path: path.to_owned(),
        note: None,
        sides: headers.iter().map(side).collect(),
    }
}

fn lines_of(word: &str) -> (Vec<DetailLine>, usize, usize) {
    let line = DetailLine {
        text: word.to_owned(),
        mark: None,
    };
    (vec![line], 0, 0)
}

/// A cell's tooltip: the field's full path, and the cluster's value or its beginning.
pub(super) fn tooltip_text(
    comparison: &Comparison,
    row: usize,
    side: usize,
    cluster: &str,
) -> String {
    let Some((row, state)) = comparison.rows.get(row).zip(comparison.sides.get(side)) else {
        return String::new();
    };
    let Some(value) = row.values.get(side) else {
        return String::new();
    };
    let value = match value_shown(value, &row.values) {
        Some(text) => {
            let start: String = text.chars().take(TOOLTIP_CHARS).collect();
            let mut shown: Vec<String> = start.split('\n').map(single_line).collect();
            let cut = text.chars().count() > TOOLTIP_CHARS || shown.len() > TOOLTIP_LINES;
            shown.truncate(TOOLTIP_LINES);
            if cut {
                shown.push("… Open the field to read all of it.".to_owned());
            }
            shown.join("\n")
        }
        None => cell_text(value, state, &row.values),
    };
    let unlike = match row.outliers(&comparison.sides).get(side) {
        Some(true) => format!("\n{DIFFERS} {UNLIKE}"),
        _ => String::new(),
    };
    format!("{}\n{cluster}\n{value}{unlike}", single_line(&row.path))
}

pub(super) fn tooltip(text: String, window: &mut Window, cx: &mut App) -> AnyView {
    cap_width(Tooltip::new(text)).build(window, cx)
}

/// A cell's tooltip, read from the view each time it is drawn: an open one never keeps a value
/// the view has dropped.
pub(super) fn cell_tooltip(
    view: WeakEntity<CompareView>,
    path: String,
    side: usize,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    cap_width(Tooltip::element(move |_, cx| {
        let text = view
            .upgrade()
            .map(|view| view.read(cx).cell_text_in_full(&path, side))
            .unwrap_or_default();
        div().child(text)
    }))
    .build(window, cx)
}

impl CompareView {
    /// What the tooltip of the cell at `path` on cluster `side` says now.
    pub(super) fn cell_text_in_full(&self, path: &str, side: usize) -> String {
        let row = self
            .model
            .rows
            .iter()
            .find(|row| row.path == path)
            .map(|row| row.source);
        let cluster = self.model.headers.get(side).map(|h| h.name.as_str());
        match (row, cluster) {
            (Some(row), Some(cluster)) => tooltip_text(&self.comparison, row, side, cluster),
            _ => String::new(),
        }
    }

    /// Whether `path` is one of the rows shown.
    pub(in crate::ui) fn shows_row(&self, path: &str) -> bool {
        self.model.rows.iter().any(|row| row.path == path)
    }

    /// Whether the cursor is on a row shown.
    pub(in crate::ui) fn has_cursor_row(&self) -> bool {
        self.cursor_row().is_some()
    }

    /// Scrolls the opened field by `pages` of what shows of it.
    pub(super) fn scroll_detail(&mut self, pages: f32, cx: &mut Context<Self>) {
        let handle = &self.detail_scroll;
        let page = handle.bounds().size.height * 0.9;
        let mut offset = handle.offset();
        offset.y = (offset.y - page * pages)
            .min(px(0.))
            .max(-handle.max_offset().y);
        handle.set_offset(offset);
        cx.notify();
    }

    /// Opens the row at `path`, or closes it when it is the one open.
    pub(super) fn select_row(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.shows_row(path) {
            return;
        }
        let again = self.cursor.as_deref() == Some(path);
        self.expanded = !(again && self.expanded);
        self.cursor = Some(path.to_owned());
        self.rebuild_detail(cx);
    }

    /// The cursor's place among the rows shown.
    fn cursor_at(&self) -> Option<usize> {
        let cursor = self.cursor.as_ref()?;
        self.model.rows.iter().position(|row| row.path == *cursor)
    }

    pub(super) fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(last) = self.model.rows.len().checked_sub(1) else {
            return;
        };
        let next = match self.cursor_at() {
            // The first move only shows where the cursor is.
            None if by.unsigned_abs() <= 1 => 0,
            at => at.unwrap_or(0).saturating_add_signed(by).min(last),
        };
        self.cursor = Some(self.model.rows[next].path.clone());
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        self.rebuild_detail(cx);
    }

    pub(super) fn toggle_row(&mut self, cx: &mut Context<Self>) {
        if self.detail.is_some() || self.cursor_at().is_some() {
            self.expanded = !self.expanded;
            self.rebuild_detail(cx);
        } else if !self.model.rows.is_empty() {
            self.expanded = true;
            self.step(0, cx);
        }
    }

    /// The comparison's row under the cursor, while it is one of the rows shown.
    fn cursor_row(&self) -> Option<&CompareRow> {
        let row = self.model.rows.get(self.cursor_at()?)?;
        self.comparison.rows.get(row.source)
    }

    pub(super) fn rebuild_detail(&mut self, cx: &mut Context<Self>) {
        let pending = self.comparison.sides.contains(&SideState::Reading);
        let detail = match (self.expanded, self.cursor_row(), &self.cursor) {
            (false, ..) => None,
            (true, Some(row), _) => Some(detail(row, &self.model.headers, &self.comparison.sides)),
            // Its row is on the way back: keep the field open rather than flash the table.
            (true, None, Some(path)) if pending => Some(reading(path, &self.model.headers)),
            // The row is gone, or hidden: it stays closed when it comes back.
            (true, None, _) => {
                self.expanded = false;
                None
            }
        };
        if self.detail.as_ref().map(|d| &d.path) != detail.as_ref().map(|d| &d.path) {
            self.detail_scroll.set_offset(Point::default());
        }
        self.detail = detail;
        cx.notify();
    }

    pub(super) fn copy_path(&self, cx: &mut Context<Self>) {
        if let Some(row) = self.cursor_row() {
            cx.write_to_clipboard(ClipboardItem::new_string(row.path.clone()));
        }
    }

    /// The cursor row's whole value on `cluster`, when it is a column with one to copy. A
    /// hidden value is not there.
    fn value_of(&self, cluster: &str) -> Option<Cow<'_, str>> {
        let side = self.clusters.iter().position(|c| c == cluster)?;
        value_text(self.cursor_row()?.values.get(side)?)
    }

    /// Whether a field is open in full.
    pub(in crate::ui) fn has_open_field(&self) -> bool {
        self.detail.is_some() && self.has_cursor_row()
    }

    /// Whether [`Self::copy_value`] has something to copy from `cluster`.
    pub(in crate::ui) fn can_copy_value(&self, cluster: &str) -> bool {
        self.value_of(cluster).is_some()
    }

    /// Puts the cursor row's whole value on `cluster` on the clipboard.
    pub(super) fn copy_value(&self, cluster: &str, cx: &mut Context<Self>) {
        let value = self.value_of(cluster);
        if let Some(value) = value {
            cx.write_to_clipboard(ClipboardItem::new_string(value.into_owned()));
        }
    }

    pub(super) fn render_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.detail.as_ref()?;
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let marked = HighlightStyle {
            background_color: Some(theme.warning.opacity(0.3)),
            ..Default::default()
        };
        let left_out = |count: usize, side: &str| {
            (count > 0).then(|| {
                div()
                    .text_color(muted)
                    .child(format!("{count} characters {side} are not shown."))
            })
        };
        let sides = detail.sides.iter().enumerate().map(|(ix, side)| {
            let lines = side.lines.iter().map(|line| {
                let highlights: Vec<_> = line
                    .mark
                    .filter(|mark| *mark < line.text.len())
                    .map(|mark| (mark..line.text.len(), marked))
                    .into_iter()
                    .collect();
                div()
                    .w_full()
                    .whitespace_normal()
                    // A line with nothing on it keeps its height.
                    .min_h(super::at_base(super::ROW_HEIGHT * 0.75))
                    .child(StyledText::new(line.text.clone()).with_highlights(highlights))
            });
            v_flex()
                .id(("compare-detail-side", ix))
                .aria_label(format!("{}: {}", side.name, side.status))
                .w_full()
                .child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(side_name(&side.name)))
                        .children(side.copy.then(|| {
                            Button::new(("compare-copy-value", ix))
                                .xsmall()
                                .ghost()
                                .label("Copy Value")
                                .on_click(registry::on_click(CopyCompareValue {
                                    cluster: self.clusters[ix].clone(),
                                }))
                        })),
                )
                .child(
                    div()
                        .w_full()
                        .whitespace_normal()
                        .text_color(muted)
                        .child(side.status.clone()),
                )
                .children(self.render_note("compare-detail-reopen", ix, cx))
                .children(left_out(side.before, "before this"))
                .children(lines)
                .children(left_out(side.after, "after this"))
                .test_support()
        });
        Some(
            v_flex()
                .id("compare-detail")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .track_scroll(&self.detail_scroll)
                .px_3()
                .py_2()
                .gap_2()
                .text_xs()
                .border_t_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .id("compare-detail-path")
                                .aria_label(detail.path.clone())
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .child(detail.path.clone())
                                .test_support(),
                        )
                        .child(
                            Button::new("compare-copy-path")
                                .xsmall()
                                .ghost()
                                .label("Copy Path")
                                .disabled(self.cursor_row().is_none())
                                .on_click(registry::on_click(CopyComparePath)),
                        )
                        .child(
                            Button::new("compare-collapse")
                                .xsmall()
                                .ghost()
                                .label("Close")
                                .on_click(registry::on_click(CollapseCompareRow)),
                        ),
                )
                .children(
                    detail
                        .note
                        .clone()
                        .map(|note| div().text_color(muted).child(note)),
                )
                .children(sides)
                .test_support()
                .into_any_element(),
        )
    }
}
