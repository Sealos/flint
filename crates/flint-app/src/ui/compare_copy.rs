//! A comparison as Markdown, for an incident channel or a ticket.
//!
//! Written from the same [`Comparison`] and columns the tab draws, never from what the clusters
//! sent: a hidden value is not in there, so the text can't hold one or say whether two are
//! equal. Everything a cluster or a person named goes in code spans, so none of it can format
//! the text, link or mention anyone.

// module-tests: compare_tests.rs

use flint_core::compare::{CompareRow, Comparison, FieldValue, RowState, SideState};
use flint_core::display::single_line;
use jiff::Timestamp;

use super::detail::{differences, value_shown_at};
use super::{CompareModel, MAX_VALUE_CHARS, UNAVAILABLE, reason};

/// How much of a long value comes before its first difference.
const BEFORE_DIFFERENCE: usize = 40;

/// `read_at`: when each column answered. `left_out`: what the comparison does not cover.
pub(super) fn markdown(
    model: &CompareModel,
    comparison: &Comparison,
    read_at: &[Option<Timestamp>],
    left_out: Option<String>,
) -> String {
    let mut out = format!(
        "**Comparison of {}**\n\n{}\n",
        code(&model.title),
        model.verdict
    );
    if let Some(left_out) = left_out {
        out.push_str(&format!("{left_out}\n"));
    }
    out.push_str("\nClusters:\n");
    for (ix, (header, side)) in model.headers.iter().zip(&comparison.sides).enumerate() {
        let status = match side {
            SideState::Unavailable(why) => format!("{UNAVAILABLE}: {}", code(&reason(why))),
            _ => header.full.clone(),
        };
        out.push_str(&format!("- {}: {status}", code(&header.name)));
        if let Some(at) = read_at.get(ix).copied().flatten() {
            out.push_str(&format!(" · {}", at.strftime("%Y-%m-%d %H:%M:%S UTC")));
        }
        if let Some((_, full)) = &header.note.server {
            out.push_str(&format!(" · {}", code(full)));
        }
        out.push('\n');
    }
    let differing: Vec<&CompareRow> = (comparison.rows.iter())
        .filter(|row| row.state == RowState::Differs)
        .collect();
    if !differing.is_empty() {
        out.push_str("\nDiffering fields:\n");
    }
    for row in differing {
        out.push_str(&format!("- {}\n", code(&single_line(&row.path))));
        let outliers = row.outliers(&comparison.sides);
        let parts = differences(&row.values);
        for (side, header) in model.headers.iter().enumerate() {
            // One without the object, or not read, is named above and has no value here.
            if comparison.sides.get(side) != Some(&SideState::Present) {
                continue;
            }
            let Some(value) = row.values.get(side) else {
                continue;
            };
            let value = value_markdown(value, &row.values, parts[side]);
            let unlike = if outliers[side] {
                " (≠ the most common value)"
            } else {
                ""
            };
            out.push_str(&format!("  - {}: {value}{unlike}\n", code(&header.name)));
        }
    }
    out
}

fn value_markdown(value: &FieldValue, row: &[FieldValue], at: Option<usize>) -> String {
    match value {
        FieldValue::Hidden => "_hidden_".to_owned(),
        FieldValue::NotSet => "_not set_".to_owned(),
        FieldValue::NoObject | FieldValue::Unknown => "_not read_".to_owned(),
        FieldValue::Value(_) => {
            let (text, at) = value_shown_at(value, row, at).unwrap_or_default();
            let total = text.chars().count();
            if total <= MAX_VALUE_CHARS {
                return code(&single_line(&text));
            }
            // Around the difference, so two long values don't read alike.
            let start = at
                .unwrap_or(0)
                .saturating_sub(BEFORE_DIFFERENCE)
                .min(total - MAX_VALUE_CHARS);
            let part: String = text.chars().skip(start).take(MAX_VALUE_CHARS).collect();
            format!(
                "{} (characters {} to {} of {total})",
                code(&single_line(&part)),
                start + 1,
                start + MAX_VALUE_CHARS
            )
        }
    }
}

/// `text`, on one line, as a code span that nothing in it can close.
pub(super) fn code(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    // A backtick at an edge would join the fence, and Markdown takes one space off each side
    // when both have one.
    let edge = |c: Option<char>| matches!(c, Some('`' | ' '));
    let pad = if edge(text.chars().next()) || edge(text.chars().next_back()) {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}
