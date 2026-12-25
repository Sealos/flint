use flint_core::alerts::{Alert, AlertEvent, AlertKey, AlertSubject, AlertSummary};
use flint_core::handle::ReadPin;
use flint_core::problems::{ProblemKind, ProblemSeverity};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::super::AlertOrigin;
use super::{Group, Level, Row, Source, group, heading, raised_label};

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
        sets: vec![],
        namespace: None,
        workload: None,
        recording: None,
        problem: None,
        age_seconds: 60,
        age: "1m".into(),
        text: format!("alert {tag}"),
        level,
        acknowledged: false,
        suppressed: false,
        snoozed: false,
        recovered: None,
        over: false,
        when: "Raised 10:00".to_owned(),
        unsent: None,
        replay: None,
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
        reason: None,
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
        cluster: None,
        context: None,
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
        cluster: None,
        context: None,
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
        cluster: None,
        context: None,
        rows: vec![row("r", Level::Other)],
    };
    assert_eq!(quiet.title(usize::MAX), "dev: nothing new (1 alert)");
    assert_eq!(heading(3, 40), "Alerts: 3 new of 40");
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

#[test]
fn filters_intersect_on_the_same_alert() {
    let mut alert = row("one", Level::Critical);
    alert.namespace = Some("demo".into());
    alert.workload = Some("web".into());
    alert.problem = Some("Crash loop");
    alert.sets.push("production".into());
    let mut filters = super::Filters::default();
    for (field, value) in [
        (super::FilterField::Cluster, "alpha"),
        (super::FilterField::Set, "production"),
        (super::FilterField::Namespace, "demo"),
        (super::FilterField::Workload, "web"),
        (super::FilterField::Problem, "Crash loop"),
        (super::FilterField::Time, "Last hour"),
        (super::FilterField::Severity, "Critical"),
    ] {
        filters.choices.insert(field, "different".into());
        assert!(!filters.matches("alpha", &alert));
        filters.choices.insert(field, value.into());
        assert!(filters.matches("alpha", &alert));
    }
    assert!(!filters.matches("beta", &alert));
    alert.age_seconds = 3601;
    assert!(!filters.matches("alpha", &alert));
}

#[test]
fn a_recovered_alert_is_not_new_and_active_only_hides_it() {
    let mut recovered = row("r", Level::Critical);
    recovered.recovered = Some("Recovered at 10:05".into());
    recovered.over = true;
    let mut acknowledged = row("k", Level::Critical);
    acknowledged.acknowledged = true;
    assert_eq!(recovered.label(), "Recovered at 10:05: alert r");
    let mut filters = super::Filters::default();
    assert!(!filters.active());
    filters
        .choices
        .insert(super::FilterField::State, super::ACTIVE_ONLY.into());
    assert!(filters.active());
    assert!(!filters.matches("c", &recovered));
    assert!(!filters.matches("c", &row("o", Level::Other)));
    assert!(filters.matches("c", &row("w", Level::Warning)));
    assert!(filters.matches("c", &acknowledged), "still going on");

    let group = Group {
        label: "prod".to_owned(),
        cluster: None,
        context: None,
        rows: vec![recovered, row("w", Level::Warning)],
    };
    assert_eq!(group.title(usize::MAX), "prod: 1 warning (2 alerts)");
}

#[test]
fn one_contexts_alerts_include_those_of_its_earlier_servers() {
    let groups = group(
        [
            (on("a"), row("now", Level::Warning)),
            (changed("a", 2), row("old", Level::Critical)),
            (on("b"), row("b", Level::Warning)),
            (Source::Fleet, row("fleet", Level::Warning)),
        ],
        label,
    );
    let shown = |filters: &super::Filters| -> Vec<String> {
        let rows = groups
            .iter()
            .flat_map(|g| g.rows.iter().map(move |r| (g, r)));
        rows.filter(|(group, row)| filters.shows(group, row))
            .map(|(_, row)| row.tag.clone())
            .collect()
    };
    let mut filters = super::Filters::default();
    assert_eq!(shown(&filters).len(), 4);
    filters.only_context("a", "a".into());
    assert!(filters.active());
    assert_eq!(shown(&filters), ["old", "now"]);
    filters.only_context(super::FLEET_KEY, "Several clusters".into());
    assert_eq!(shown(&filters), ["fleet"]);
    filters.clear();
    assert!(!filters.active());
}

#[test]
fn only_a_cluster_as_it_is_now_can_be_chosen_from_its_heading() {
    let groups = group(
        [
            (on("a"), row("now", Level::Warning)),
            (Source::Fleet, row("fleet", Level::Warning)),
            (changed("a", 2), row("old", Level::Warning)),
        ],
        label,
    );
    let named: Vec<Option<&str>> = groups.iter().map(|g| g.cluster.as_deref()).collect();
    assert_eq!(named, [Some("a"), None, None]);
}

#[test]
fn age_is_elapsed_time_even_across_days_or_clock_skew() {
    assert_eq!(super::age(-1), "<1m");
    assert_eq!(super::age(90), "1m");
    assert_eq!(super::age(3660), "1h 1m");
    assert_eq!(super::age(90000), "1d 1h");
}

#[gpui_kit::test]
async fn filtering_and_snoozing_from_the_sidebar_affects_only_the_chosen_alert(
    cx: &mut gpui_kit::TestAppContext,
) {
    use super::super::{Alerts, install};
    use crate::ui::support_tests::open_workspace;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        install(&t.model, cx);
        cx.global::<Alerts>().0.clone()
    });
    let [alpha, beta] = center.update(cx, |center, cx| {
        ["kind-alpha", "kind-beta"].map(|name| center.summary_alert_for_test(name, cx))
    });
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    t.click(cx, "open-alerts");
    let alpha_actions = format!("alert-actions-{alpha}");
    let beta_actions = format!("alert-actions-{beta}");
    assert!(t.find(cx, alpha_actions.clone()).is_some());
    assert!(t.find(cx, beta_actions.clone()).is_some());
    assert_eq!(
        t.label(cx, "alerts-ack-all").as_deref(),
        Some("Acknowledge All 2")
    );

    t.click(cx, "alerts-filter-Cluster");
    // All, then alpha.
    for key in ["down", "down", "enter"] {
        t.press(cx, key);
    }
    assert!(t.find(cx, beta_actions.clone()).is_none());
    t.click(cx, alpha_actions.clone());
    // Open, Acknowledge, Snooze 1 h.
    for key in ["down", "down", "down", "enter"] {
        t.press(cx, key);
    }
    center.read_with(cx, |center, _| {
        assert!(center.tracker.find(&alpha).unwrap().snoozed_until.is_some());
        assert!(center.tracker.find(&beta).unwrap().snoozed_until.is_none());
        assert_eq!(center.view_count(), 1);
    });
    assert!(t.find(cx, alpha_actions.clone()).is_some());
    assert!(
        t.label(cx, format!("alert-row-{alpha}"))
            .unwrap()
            .starts_with("Snoozed: ")
    );
    t.click(cx, "alerts-clear");
    t.click(cx, "alerts-filter-Cluster");
    // All, alpha, beta. The snoozed alpha is hidden, so it is left alone.
    for key in ["down", "down", "down", "enter"] {
        t.press(cx, key);
    }
    assert!(t.find(cx, alpha_actions).is_none());
    assert!(t.find(cx, beta_actions).is_some());
    assert_eq!(
        t.label(cx, "alerts-ack-all").as_deref(),
        Some("Acknowledge 1 Shown")
    );
    t.click(cx, "alerts-clear");
    assert_eq!(
        t.label(cx, "alerts-ack-all").as_deref(),
        Some("Acknowledge All 2 (including 1 snoozed)")
    );
}

#[gpui_kit::test]
async fn alert_actions_follow_kubeconfig_changes_while_the_menu_is_open(
    cx: &mut gpui_kit::TestAppContext,
) {
    use super::super::{Alerts, install};
    use crate::ui::support_tests::open_workspace;
    use flint_core::{ClustersSnapshot, Event};
    use gpui_kit::AppContext as _;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        install(&t.model, cx);
        cx.global::<Alerts>().0.clone()
    });
    let tag = center.update(cx, |center, cx| {
        center.summary_alert_for_test("kind-alpha", cx)
    });
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    let window = t.window;
    let mut clusters = t.model.read_with(cx, |model, _| model.clusters.clone());
    let mut pause = |cx: &mut gpui_kit::TestAppContext, paused| {
        clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap()
            .paused = paused;
        t.feed(
            cx,
            Event::ClustersChanged(Arc::new(ClustersSnapshot {
                clusters: clusters.clone(),
                ..Default::default()
            })),
        );
    };

    pause(cx, true);
    t.click(cx, format!("alert-actions-{tag}"));
    pause(cx, false);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for label in ["Open", "Investigate with agent (copies a prompt)"] {
            assert_ne!(
                window.find_by_label(label).disabled(),
                Some(true),
                "{label}"
            );
        }
    })
    .unwrap();

    // The same menu must also stop offering both actions immediately.
    pause(cx, true);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for action in ["Open", "Investigate"] {
            let label = format!(
                "{action} unavailable: cluster is paused until its kubeconfig is confirmed"
            );
            assert_eq!(
                window.find_by_label(&label).disabled(),
                Some(true),
                "{label}"
            );
        }
    })
    .unwrap();
}
