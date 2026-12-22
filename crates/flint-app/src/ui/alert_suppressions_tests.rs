//! The Suppressed list: what it says, which filters apply, and ending one from it.

use flint_core::display::ClusterNames;
use flint_core::problems::{ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind};
use flint_core::suppressions::{Scope, Suppression};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestAppContextExt as _;
use jiff::Timestamp;
use jiff::tz::{TimeZone, offset};
use serde_json::{Value, json};

use super::super::{FilterField, Filters};
use super::{Entry, FOLDED_ROWS, entries, heading};
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace};

const NOW: i64 = 1_800_000_000;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(NOW + seconds).unwrap()
}

fn rule(cluster: &str, scope: Scope, kind: ProblemKind, left: i64) -> Suppression {
    Suppression {
        cluster: cluster.into(),
        server: format!("https://user:secret@{cluster}.example"),
        kind,
        scope,
        reason: "planned upgrade".into(),
        who: "operator".into(),
        expires_at: at(left),
    }
}

fn node(name: &str) -> Scope {
    Scope::Object(ProblemSubject::Node {
        name: name.into(),
        uid: None,
    })
}

fn listed(rules: Vec<Suppression>) -> Vec<Entry> {
    let zone = TimeZone::fixed(offset(2));
    entries(rules, &ClusterNames::default(), &[], at(0), &zone)
}

#[test]
fn a_row_says_in_local_time_when_it_ends_and_no_server() {
    let soon = rule("prod", node("n1"), ProblemKind::NodeNotReady, 7500);
    let late = rule("prod", node("n2"), ProblemKind::NodeNotReady, 90_000);
    let rows = listed(vec![late, soon]);
    // It is 10:00 there.
    assert_eq!(rows[0].until, "Until 12:05 (2h 5m left)");
    assert_eq!(rows[1].until, "Until Jan 16, 11:00 (1d 1h left)");
    assert_eq!(
        rows[0].text,
        "prod · Node n1 · Node is not ready · planned upgrade by operator"
    );
    assert!(!format!("{rows:?}").contains("secret"));
}

#[test]
fn filters_keep_only_the_suppressions_they_match() {
    let owner = Scope::Owner {
        namespace: "shop".into(),
        owner: ProblemOwner::workload(WorkloadKind::Deployment, "web"),
    };
    let rows = listed(vec![
        rule("prod", node("n1"), ProblemKind::NodeNotReady, 60),
        rule("prod", owner, ProblemKind::CrashLoop, 120),
        rule(
            "dev",
            Scope::Namespace("shop".into()),
            ProblemKind::OomKilled,
            180,
        ),
    ]);
    let kept = |field, value: &str| {
        let mut filters = Filters::default();
        filters.choices.insert(field, value.into());
        rows.iter()
            .map(|row| row.matches(&filters))
            .collect::<Vec<_>>()
    };
    assert_eq!(kept(FilterField::Cluster, "prod"), [true, true, false]);
    assert_eq!(kept(FilterField::Namespace, "shop"), [false, true, true]);
    // A whole namespace covers every workload in it.
    assert_eq!(kept(FilterField::Workload, "web"), [false, true, true]);
    assert_eq!(kept(FilterField::Workload, "api"), [false, false, true]);
    assert_eq!(kept(FilterField::Severity, "Warning"), [false, false, true]);
    assert_eq!(kept(FilterField::Set, "all"), [false, false, false]);
    assert_eq!(kept(FilterField::Time, "Last hour"), [true, true, true]);
    assert_eq!(heading(3, 3), "3 suppressions in force");
    assert_eq!(
        heading(1, 3),
        "1 of 3 suppressions in force match these filters"
    );
}

#[test]
fn a_filter_never_hides_a_rule_that_may_be_about_it() {
    use flint_core::problems::HelmIssue;

    let pod = Scope::Object(ProblemSubject::Container {
        namespace: "shop".into(),
        pod: "web-7d9f-x2x".into(),
        pod_uid: None,
        container: "app".into(),
    });
    let release = Scope::Object(ProblemSubject::HelmRelease {
        namespace: "shop".into(),
        name: "web".into(),
    });
    let stuck = ProblemKind::HelmRelease(HelmIssue::StuckPending);
    let failed = ProblemKind::HelmRelease(HelmIssue::Failed);
    let rows = listed(vec![
        rule("prod", pod, ProblemKind::CrashLoop, 60),
        rule("prod", release, stuck, 120),
    ]);
    let kept = |row: &Entry, field, value: &str| {
        let mut filters = Filters::default();
        filters.choices.insert(field, value.into());
        row.matches(&filters)
    };
    // The rule names a pod and not the controller the filter names.
    assert!(kept(&rows[0], FilterField::Workload, "web"));
    // Both issues of a release are one alert, named after the failure.
    assert!(kept(&rows[1], FilterField::Problem, failed.summary()));
    assert_eq!(rows[1].object.as_deref(), Some("web"));
}

/// Alerts installed, with `count` nodes of `kind-alpha` suppressed.
async fn with_suppressed(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    count: usize,
) -> (TestWorkspace, Vec<Suppression>) {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| crate::ui::alert_center::install(&t.model, cx));
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    for n in 0..count {
        let mut rule = rule(
            "kind-alpha",
            node(&format!("n{n}")),
            ProblemKind::NodeNotReady,
            0,
        );
        let left = jiff::SignedDuration::from_hours(1 + i64::try_from(n).unwrap());
        rule.expires_at = Timestamp::now() + left;
        core.suppress_problem(rule).unwrap();
    }
    let rules = core.problem_suppressions();
    (t, rules)
}

// covers UP-124
#[gpui_kit::test]
async fn ending_a_suppression_takes_it_off_the_list_and_out_of_the_file(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, rules) = with_suppressed(cx, dir.path(), 2).await;
    t.dispatch(cx, "workspace::ShowAlerts", Value::Null)
        .unwrap();
    assert_eq!(
        t.label(cx, "alerts-suppressed").as_deref(),
        Some("2 suppressions in force")
    );
    t.click(cx, format!("end-suppression-{}", rules[0].id()));
    let model = t.model.clone();
    let left = rules[1].clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).core().problem_suppressions() == [left.clone()]
    })
    .await;
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "alerts-suppressed").as_deref(),
        Some("1 suppression in force")
    );

    let last = format!("end-suppression-{}", rules[1].id());
    t.click(cx, last);
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).core().problem_suppressions().is_empty()
    })
    .await;
    cx.run_until_parked();
    assert!(t.find(cx, "alerts-suppressed").is_none());
}

#[gpui_kit::test]
async fn a_long_list_folds_and_a_count_opens_it_whole_without_filters(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, rules) = with_suppressed(cx, dir.path(), FOLDED_ROWS + 2).await;
    let shown = |cx: &mut TestAppContext| {
        rules
            .iter()
            .filter(|rule| {
                t.find(cx, format!("end-suppression-{}", rule.id()))
                    .is_some()
            })
            .count()
    };
    t.dispatch(cx, "workspace::ShowAlerts", Value::Null)
        .unwrap();
    assert_eq!(shown(cx), FOLDED_ROWS);
    t.click(cx, "alerts-suppressed-toggle");
    assert_eq!(shown(cx), FOLDED_ROWS + 2);
    t.click(cx, "alerts-suppressed-toggle");
    t.dispatch(
        cx,
        "workspace::SetAlertFilter",
        json!({"field": "Severity", "value": "Warning"}),
    )
    .unwrap();
    assert_eq!(shown(cx), 0);
    assert_eq!(
        t.label(cx, "alerts-suppressed").as_deref(),
        Some("0 of 7 suppressions in force match these filters")
    );

    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    t.dispatch(cx, "workspace::ShowSuppressed", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(shown(cx), FOLDED_ROWS + 2);
    let first = format!("end-suppression-{}", rules[0].id());
    assert_eq!(t.find(cx, first).unwrap().focused(), Some(true));
}

#[gpui_kit::test]
async fn showing_what_is_suppressed_with_nothing_suppressed_keeps_the_keyboard(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = with_suppressed(cx, dir.path(), 0).await;
    t.dispatch(cx, "workspace::ShowSuppressed", Value::Null)
        .unwrap();
    cx.run_until_parked();
    t.press(cx, "secondary-shift-m");
    let opened = t
        .workspace
        .read_with(cx, |ws, _| ws.palette_view().is_some());
    assert!(opened, "the workspace's keys still work");
}
