use flint_core::alerts::{Alert, AlertEvent, AlertKey, AlertSubject, AlertSummary};
use flint_core::problems::{ProblemKind, ProblemSeverity};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use flint_core::handle::ReadPin;

use super::super::AlertOrigin;
use super::{Group, Level, Row, SHOWN_OPEN, Source, group, heading, raised_label};

fn raised(kind: ProblemKind) -> AlertEvent {
    AlertEvent::Raised(Alert {
        cluster: "c".into(),
        key: AlertKey {
            kind,
            subject: AlertSubject::Node { name: "n".into() },
        },
        affected: 1,
        summary: "s",
    })
}

fn row(tag: &str, level: Level) -> Row {
    Row {
        tag: tag.to_owned(),
        text: format!("alert {tag}"),
        level,
        acknowledged: false,
        snoozed: false,
        when: "Raised 10:00".to_owned(),
        unsent: None,
        investigate: Ok(()),
    }
}

fn on(context: &str) -> Source {
    Source::Cluster(context.into())
}

/// An identity of `context` it no longer has, told apart by `definition`.
fn changed(context: &str, definition: u64) -> Source {
    Source::Changed {
        context: context.into(),
        origin: AlertOrigin {
            pin: ReadPin {
                definition,
                server: Some("https://a.example".to_owned()),
            },
            generation: 1,
        },
    }
}

fn label(source: &Source) -> String {
    match source {
        Source::Fleet => "fleet".to_owned(),
        Source::Cluster(context) => context.to_string(),
        Source::Changed { context, .. } => format!("{context} (changed)"),
    }
}

fn tags(group: &Group) -> Vec<&str> {
    group.rows.iter().map(|r| r.tag.as_str()).collect()
}

#[test]
fn levels_follow_the_problem_severity_and_recoveries_need_nothing() {
    assert_eq!(Level::of(&raised(ProblemKind::CrashLoop)), Level::Critical);
    assert_eq!(Level::of(&raised(ProblemKind::JobFailed)), Level::Warning);
    let AlertEvent::Raised(alert) = raised(ProblemKind::CrashLoop) else {
        unreachable!()
    };
    assert_eq!(Level::of(&AlertEvent::Resolved(alert)), Level::Other);
    let unavailable = AlertEvent::ClusterUnavailable {
        cluster: "c".into(),
        open: 2,
    };
    assert_eq!(Level::of(&unavailable), Level::Warning);
    let available = AlertEvent::ClusterAvailable {
        cluster: "c".into(),
    };
    assert_eq!(Level::of(&available), Level::Other);
    let summary = |new, resolved, highest| {
        AlertEvent::Summary(AlertSummary {
            cluster: "c".into(),
            new,
            resolved,
            untracked: 0,
            highest,
        })
    };
    assert_eq!(
        Level::of(&summary(2, 0, Some(ProblemSeverity::Critical))),
        Level::Critical
    );
    assert_eq!(Level::of(&summary(2, 0, None)), Level::Warning);
    assert_eq!(Level::of(&summary(0, 3, None)), Level::Other);
    assert!(Level::Warning.needs_attention() && !Level::Other.needs_attention());
}

#[test]
fn alerts_group_by_cluster_most_urgent_first_then_newest() {
    // Newest first: c's warning, a's recovery, b's critical, a's warning.
    let groups = group(
        [
            (on("c"), row("c1", Level::Warning)),
            (on("a"), row("a1", Level::Other)),
            (on("b"), row("b1", Level::Critical)),
            (on("a"), row("a2", Level::Warning)),
        ],
        label,
    );
    let order: Vec<Vec<&str>> = groups.iter().map(tags).collect();
    assert_eq!(order, [vec!["b1"], vec!["c1"], vec!["a1", "a2"]]);
    assert_eq!(groups[0].label, "b");
}

#[test]
fn a_changed_identity_and_several_clusters_get_entries_of_their_own() {
    // Newest first. a went A, then B, then A again: its first A alerts are not its current ones.
    let groups = group(
        [
            (on("a"), row("now", Level::Warning)),
            (Source::Fleet, row("fleet", Level::Critical)),
            (changed("a", 2), row("on-b", Level::Critical)),
            (changed("a", 1), row("first-a", Level::Critical)),
            (changed("b", 1), row("b-old", Level::Other)),
        ],
        label,
    );
    let entries: Vec<(&str, Vec<&str>)> =
        groups.iter().map(|g| (g.label.as_str(), tags(g))).collect();
    assert_eq!(
        entries,
        [
            ("fleet", vec!["fleet"]),
            ("a (changed) #1", vec!["on-b"]),
            ("a (changed) #2", vec!["first-a"]),
            ("a", vec!["now"]),
            ("b (changed)", vec!["b-old"]),
        ],
        "the critical alerts count against none of a's current entry"
    );
}

#[test]
fn a_long_cluster_name_is_cut_in_its_middle_and_keeps_its_counts() {
    let group = Group {
        label: format!("{} (changed) #2", "x".repeat(80)),
        rows: vec![row("c", Level::Critical)],
    };
    let title = group.title(50);
    assert!(title.chars().count() <= 50, "{title}");
    assert!(title.ends_with("#2: 1 critical (1 alert)"), "{title}");
    assert!(title.contains('…'), "{title}");
}

#[test]
fn a_cluster_entry_counts_what_is_new_and_all_it_holds() {
    let mut snoozed = row("s", Level::Critical);
    snoozed.snoozed = true;
    let mut acknowledged = row("k", Level::Warning);
    acknowledged.acknowledged = true;
    let group = Group {
        label: "prod".to_owned(),
        rows: vec![
            row("c1", Level::Critical),
            row("c2", Level::Critical),
            row("w", Level::Warning),
            row("r", Level::Other),
            snoozed,
            acknowledged,
        ],
    };
    assert_eq!(
        group.title(usize::MAX),
        "prod: 2 critical, 1 warning (6 alerts)"
    );

    let quiet = Group {
        label: "dev".to_owned(),
        rows: vec![row("r", Level::Other)],
    };
    assert_eq!(quiet.title(usize::MAX), "dev: nothing new (1 alert)");
    assert_eq!(heading(3, 40), "Alerts: 3 new of 40");
}

#[test]
fn a_cluster_shows_its_newest_open_alerts_and_all_of_them_behind_one_entry() {
    let mut rows: Vec<Row> = (0..SHOWN_OPEN + 2)
        .map(|i| row(&format!("r{i}"), Level::Warning))
        .collect();
    rows[0].acknowledged = true;
    let group = Group {
        label: "prod".to_owned(),
        rows,
    };
    let shown: Vec<&str> = group.shown().iter().map(|r| r.tag.as_str()).collect();
    assert_eq!(shown.len(), SHOWN_OPEN);
    assert_eq!(shown[0], "r1", "acknowledged ones wait under All");
    assert!(group.has_more());

    let few = Group {
        label: "dev".to_owned(),
        rows: vec![row("a", Level::Warning), row("b", Level::Critical)],
    };
    assert!(!few.has_more(), "nothing left out, so no All entry");
}

#[test]
fn an_alert_submenu_is_named_by_its_state_and_text() {
    let mut r = row("x", Level::Warning);
    assert_eq!(r.label(), "alert x");
    r.snoozed = true;
    assert_eq!(r.label(), "Snoozed: alert x");
    r.acknowledged = true;
    assert_eq!(r.label(), "Acknowledged: alert x");
}

#[test]
fn raised_says_the_day_only_when_it_is_not_today() {
    let zone = TimeZone::UTC;
    let now: Timestamp = "2026-12-07T15:00:00Z".parse().unwrap();
    let today: Timestamp = "2026-12-07T09:05:00Z".parse().unwrap();
    let before: Timestamp = "2026-12-06T23:30:00Z".parse().unwrap();
    let last_year: Timestamp = "2025-12-31T08:00:00Z".parse().unwrap();
    assert_eq!(raised_label(today, now, &zone), "Raised 09:05");
    assert_eq!(raised_label(before, now, &zone), "Raised Dec 6, 23:30");
    assert_eq!(
        raised_label(last_year, now, &zone),
        "Raised Dec 31 2025, 08:00"
    );
}
