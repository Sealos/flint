//! The sentences above a comparison: its verdict with what was left out, and the age of the read.

// module-tests: compare_tests.rs

use flint_core::compare::{Comparison, Coverage, RowState, Verdict};

use super::super::home::age_text;
use super::READING;

/// The verdict. An incomplete comparison also says how many clusters it covers.
pub(super) fn verdict_text(comparison: &Comparison) -> String {
    let hidden = comparison
        .rows
        .iter()
        .filter(|row| row.state == RowState::Hidden)
        .count();
    let sentence = match comparison.verdict() {
        Verdict::Reading => return READING.to_owned(),
        Verdict::NotComparable => "Fewer than two clusters have a readable object.".to_owned(),
        Verdict::Differs { fields: 1 } => "1 field differs.".to_owned(),
        Verdict::Differs { fields } => format!("{fields} fields differ."),
        Verdict::MatchOnSome if hidden > 0 => hidden_text(hidden),
        Verdict::MatchOnSome => "The readable objects match.".to_owned(),
        Verdict::SameExceptHidden { fields } => hidden_text(fields),
        Verdict::Same => "No differences.".to_owned(),
    };
    match comparison.coverage() {
        Some(coverage) => format!(
            "{} · {}",
            sentence.trim_end_matches('.'),
            coverage_text(coverage)
        ),
        None => sentence,
    }
}

fn hidden_text(fields: usize) -> String {
    match fields {
        1 => "No differences found. 1 hidden value was not compared.".to_owned(),
        _ => format!("No differences found. {fields} hidden values were not compared."),
    }
}

fn coverage_text(coverage: Coverage) -> String {
    let mut parts = vec![format!(
        "{} of {} clusters compared",
        coverage.compared, coverage.total
    )];
    if coverage.missing > 0 {
        parts.push(format!("{} missing", coverage.missing));
    }
    if coverage.unavailable > 0 {
        parts.push(format!("{} unavailable", coverage.unavailable));
    }
    parts.join(" · ")
}

/// "Read 3 min ago", worded as Home words the age of a card. `old` columns were read before
/// their cluster was paused, disconnected or removed.
pub(super) fn read_text(seconds: u64, old: usize) -> String {
    let age = age_text(seconds);
    let age = age.strip_prefix("updated ").unwrap_or(&age);
    match old {
        0 => format!("Read {age}"),
        1 => format!("Read {age} · 1 cluster paused, disconnected or removed since"),
        _ => format!("Read {age} · {old} clusters paused, disconnected or removed since"),
    }
}

pub(super) fn left_out_text(clusters: usize) -> Option<String> {
    let start = match clusters {
        0 => return None,
        1 => "1 connected cluster is not in this comparison".to_owned(),
        _ => format!("{clusters} connected clusters are not in this comparison"),
    };
    let them = if clusters == 1 { "it" } else { "them" };
    Some(format!(
        "{start}. Choose Compare Across Clusters again to add {them}."
    ))
}
