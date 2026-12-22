//! The sentences of a comparison: its verdict with what was left out, the age of the read, and
//! why no field is listed.

// module-tests: compare_tests.rs

use flint_core::compare::{
    CompareOptions, Comparison, Coverage, RowState, SideHealth, SideState, Verdict,
};

use super::super::home::age_text;
use super::{EmptyBody, READING, SideHeader};

/// The verdict: what was compared, then everything it does not speak for. An incomplete
/// comparison also says how many clusters it covers.
pub(super) fn verdict_text(comparison: &Comparison) -> String {
    let hidden = count_rows(comparison, RowState::Hidden);
    let verdict = comparison.verdict();
    let scope = scope(comparison);
    let found = if hidden > 0 { " found" } else { "" };
    let mut sentences = vec![match verdict {
        Verdict::Reading => return READING.to_owned(),
        Verdict::NotComparable => "Fewer than two clusters have a readable object.".to_owned(),
        Verdict::Differs { fields } => {
            let all = comparison.options == CompareOptions::default();
            let kind = if all { "configuration " } else { "" };
            match fields {
                1 => format!("1 {kind}field differs."),
                _ => format!("{fields} {kind}fields differ."),
            }
        }
        Verdict::MatchOnSome => format!("No {scope}differences{found} between those read."),
        Verdict::SameExceptHidden { .. } | Verdict::Same => {
            format!("No {scope}differences{found}.")
        }
    }];
    if verdict != Verdict::NotComparable {
        match hidden {
            0 => {}
            1 => sentences.push("1 hidden value was not compared.".to_owned()),
            _ => sentences.push(format!("{hidden} hidden values were not compared.")),
        }
        if comparison.secret {
            sentences.push("A Secret's status is never compared.".to_owned());
        } else if comparison.status_skipped {
            sentences.push("Status was not compared.".to_owned());
        }
    }
    let on = |matching: fn(&SideHealth) -> bool| {
        let count = comparison.health.iter().filter(|h| matching(h)).count();
        (count > 0).then(|| clusters(count))
    };
    if let Some(on) = on(|health| health.deleting) {
        sentences.push(format!("Being deleted on {on}."));
    }
    if let Some(on) = on(|health| health.trouble.is_some()) {
        sentences.push(format!("Not ready or failing on {on}."));
    }
    let text = sentences.join(" ");
    match comparison.coverage() {
        Some(coverage) => format!(
            "{} · {}",
            text.trim_end_matches('.'),
            coverage_text(coverage)
        ),
        None => text,
    }
}

/// What a verdict of no differences speaks for.
fn scope(comparison: &Comparison) -> &'static str {
    let options = comparison.options;
    match (
        options.include_status && !comparison.secret,
        options.include_volatile,
    ) {
        (false, false) => "configuration ",
        (true, false) => "configuration or status ",
        (false, true) => "configuration or cluster-assigned ",
        (true, true) => "",
    }
}

fn count_rows(comparison: &Comparison, state: RowState) -> usize {
    (comparison.rows.iter())
        .filter(|row| row.state == state)
        .count()
}

fn clusters(count: usize) -> String {
    match count {
        1 => "1 cluster".to_owned(),
        _ => format!("{count} clusters"),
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

/// What a column says of its object beside when it was read.
pub(super) fn health_text(health: &SideHealth) -> Option<String> {
    let deleting = health.deleting.then(|| "being deleted".to_owned());
    let parts: Vec<String> = deleting.into_iter().chain(health.trouble.clone()).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// What stands in place of the rows when none is listed: why, and how many are held back.
pub(super) fn empty_body(comparison: &Comparison, headers: &[SideHeader]) -> EmptyBody {
    let count = |matching: fn(&SideState) -> bool| {
        (comparison.sides.iter())
            .filter(|side| matching(side))
            .count()
    };
    let reading = count(|side| *side == SideState::Reading);
    if reading > 0 {
        return EmptyBody {
            text: format!("Reading {}…", clusters(reading)),
            show: None,
        };
    }
    let mut readable = (comparison.sides.iter().zip(headers))
        .filter(|(side, _)| **side == SideState::Present)
        .map(|(_, header)| header.name.as_str());
    let (mut text, show) = match (readable.next(), readable.next()) {
        (None, _) => (
            "Nothing to compare: no cluster has a readable object.".to_owned(),
            None,
        ),
        (Some(only), None) => (
            format!("Nothing to compare: only {only} has a readable object."),
            (!comparison.rows.is_empty()).then_some("Show Its Fields"),
        ),
        (Some(_), Some(_)) => {
            let matching = count_rows(comparison, RowState::Same);
            let text = match matching {
                1 => "1 matching field is hidden.".to_owned(),
                _ => format!("{matching} matching fields are hidden."),
            };
            (text, (matching > 0).then_some("Show Matching"))
        }
    };
    let missing = count(|side| *side == SideState::Missing);
    if missing > 0 {
        let verb = if missing == 1 { "does" } else { "do" };
        text.push_str(&format!(" {} {verb} not have it.", clusters(missing)));
    }
    let unavailable = count(|side| matches!(side, SideState::Unavailable(_)));
    if unavailable > 0 {
        text.push_str(&format!(" {} could not be read.", clusters(unavailable)));
    }
    EmptyBody { text, show }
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

/// Says that `clusters` connected ones are not among the columns.
pub(super) fn not_included_text(clusters: usize) -> Option<String> {
    match clusters {
        0 => None,
        1 => Some("1 connected cluster is not in this comparison.".to_owned()),
        _ => Some(format!(
            "{clusters} connected clusters are not in this comparison."
        )),
    }
}

/// [`not_included_text`] with what to do about it.
pub(super) fn left_out_text(clusters: usize) -> Option<String> {
    let start = not_included_text(clusters)?;
    let them = if clusters == 1 { "it" } else { "them" };
    Some(format!(
        "{start} Choose Compare Across Clusters again to add {them}."
    ))
}
