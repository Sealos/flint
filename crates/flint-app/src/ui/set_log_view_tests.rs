use std::sync::Arc;

use flint_core::logs::{LineSource, LogBuffer, LogLine};

use super::{MEMBER_LINES, kind_of, merge};

/// A buffer of `lines`, each `(time, text)`, from `pod/app`; a time of `None` sends a line with
/// no timestamp.
fn buffer(pod: &str, lines: &[(Option<&str>, &str)]) -> LogBuffer {
    let source = Arc::new(LineSource::new(pod, "app"));
    let mut buffer = LogBuffer::new(10_000);
    for (time, text) in lines {
        let raw = match time {
            Some(time) => format!("2026-12-18T10:00:{time}Z {text}"),
            None => (*text).to_owned(),
        };
        let mut line = LogLine::parse(&raw, false);
        line.source = Some(source.clone());
        buffer.push(line);
    }
    buffer
}

fn texts(lines: &[super::SetLine]) -> Vec<(usize, &str)> {
    lines.iter().map(|l| (l.member, &*l.text)).collect()
}

#[test]
fn lines_of_two_clusters_merge_by_time_with_their_member() {
    let west = buffer("web-1", &[(Some("01"), "w1"), (Some("04"), "w4")]);
    let east = buffer("web-9", &[(Some("02"), "e2"), (Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w1"), (1, "e2"), (1, "e3"), (0, "w4")]);
    assert_eq!(
        merged[1].source.as_ref().map(|s| s.label()),
        Some("web-9/app")
    );
}

#[test]
fn a_line_without_a_time_stays_after_the_line_before_it() {
    let west = buffer(
        "web-1",
        &[(Some("01"), "w1"), (None, "w1 more"), (Some("05"), "w5")],
    );
    let east = buffer("web-9", &[(Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(
        texts(&merged),
        [(0, "w1"), (0, "w1 more"), (1, "e3"), (0, "w5")]
    );
}

#[test]
fn equal_times_keep_the_members_order() {
    let west = buffer("web-1", &[(Some("01"), "w")]);
    let east = buffer("web-9", &[(Some("01"), "e")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w"), (1, "e")]);
}

// The per-member line budget: only each member's newest lines are kept.
#[test]
fn each_member_keeps_only_its_newest_lines() {
    let west = buffer(
        "web-1",
        &[(Some("01"), "w1"), (Some("02"), "w2"), (Some("03"), "w3")],
    );
    let east = buffer("web-9", &[(Some("04"), "e4")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], 2);
    assert_eq!(texts(&merged), [(0, "w2"), (0, "w3"), (1, "e4")]);
}

// Lines the shared log budget trimmed from a session are not drawn.
#[test]
fn lines_before_the_trim_cutoff_are_left_out() {
    let west = buffer("web-1", &[(Some("01"), "w1"), (Some("02"), "w2")]);
    let view = west.view();
    let cutoff = view.first_id() + 1;
    let merged = merge(&[(0, &view, cutoff)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w2")]);
}

#[test]
fn kind_names_name_logs_kinds() {
    for name in super::KIND_NAMES {
        assert!(kind_of(name).is_some(), "{name}");
    }
    assert!(kind_of("pods").is_none());
}

// A member's lines before its first timestamp sort with that timestamp, not ahead of everyone.
#[test]
fn leading_lines_without_a_time_take_the_first_time() {
    let west = buffer("web-1", &[(Some("01"), "w1")]);
    let east = buffer("web-9", &[(None, "e start"), (Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w1"), (1, "e start"), (1, "e3")]);
}
