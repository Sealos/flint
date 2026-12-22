//! The Problems filter against the fake API fixture, and what it says when it cannot check.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flint_core::dashboard::{ProblemSnapshot, ProblemSummariser};
use flint_core::problems::{
    Classifier, Problem, ProblemDetail, ProblemId, ProblemKind, ProblemSubject, ReplicaSetIndex,
};
use flint_core::telemetry::{
    Availability, CheckFailure, CheckedObjects, FailureCause, KindCheck, TelemetrySnapshot,
    WatchedKind,
};
use flint_core::{Cell, ConnectionState, KindId, Row};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Options};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestAppContextExt as _;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::Timestamp;

use super::problems::{ClusterProblems, ProblemBadge, ProblemFilter, UNJUDGED, nav_badges};
use crate::ui::dashboard::overview::described;
use crate::ui::support_tests::open_workspace_with;
use crate::ui::workspace::problems::{FeedIdentity, ProblemFeed};

const WAIT: Duration = Duration::from_secs(30);
const FIXTURE_PODS: &str = include_str!("../../../flint-e2e/fixtures/objects/core/v1/pods.json");

fn fixture_problems() -> Vec<Problem> {
    let list: serde_json::Value = serde_json::from_str(FIXTURE_PODS).unwrap();
    let pods: Vec<Pod> = serde_json::from_value(list["items"].clone()).unwrap();
    let now: Timestamp = "2026-01-01T01:00:00Z".parse().unwrap();
    Classifier::new("fixture", now).pods_with_replica_sets(&pods, &ReplicaSetIndex::unavailable())
}

/// The uids of the fixture's pods, and of the healthy row the tests add.
fn fixture_uids() -> Vec<String> {
    let list: serde_json::Value = serde_json::from_str(FIXTURE_PODS).unwrap();
    let items = list["items"].as_array().unwrap();
    items
        .iter()
        .map(|pod| pod["metadata"]["uid"].as_str().unwrap().to_owned())
        .chain(["uid-healthy".to_owned()])
        .collect()
}

fn snapshot(
    problems: Vec<Problem>,
    availability: Availability,
    pods: KindCheck,
) -> TelemetrySnapshot {
    snapshot_judging(problems, availability, pods, fixture_uids())
}

/// A snapshot whose pass judged exactly the pods with `judged` uids.
fn snapshot_judging(
    problems: Vec<Problem>,
    availability: Availability,
    pods: KindCheck,
    judged: Vec<String>,
) -> TelemetrySnapshot {
    let at = Timestamp::UNIX_EPOCH;
    let mut kinds = WatchedKind::ALL.map(|kind| (kind, KindCheck::Current));
    kinds[WatchedKind::Pods as usize].1 = pods;
    let mut checked = CheckedObjects::default();
    checked.record_uids(WatchedKind::Pods, judged);
    let mut snapshot = TelemetrySnapshot {
        suppressed: Vec::new(),
        hidden: Default::default(),
        suppressed_count: 0,
        cluster: "fixture".into(),
        at,
        availability,
        kinds,
        problems: problems.into(),
        unchecked: Vec::new(),
        unverified: Vec::new(),
        partial: Vec::new(),
        settling: Vec::new(),
        checked: Arc::new(checked),
        grouped_external_secrets: Arc::default(),
        objects: Arc::default(),
        counts: ProblemSummariser::default().summarise(&ProblemSnapshot::unavailable(), at),
        metrics: Default::default(),
        held: Default::default(),
        capacity: None,
        unready_nodes: Default::default(),
        pods: None,
        inventory: Default::default(),
        rollouts: Default::default(),
        version: Default::default(),
    };
    snapshot.recount_problems();
    snapshot
}

fn row(name: &str, uid: &str) -> Row {
    Row {
        uid: uid.into(),
        name: name.into(),
        namespace: Some("default".into()),
        resource_version: "1".into(),
        generation: None,
        controller_owner: None,
        created: Some(0),
        labels: Box::new([]),
        cells: Box::new([Cell::Name]),
    }
}

fn filter_of(cluster: &str, problems: ClusterProblems) -> ProblemFilter {
    let mut filter = ProblemFilter::default();
    filter.toggle();
    filter.update(HashMap::from([(cluster.to_owned(), problems)]));
    filter
}

/// A cluster checked in full, whose one problem is the pod `name` with `uid`, and whose pass also
/// judged the healthy pods `healthy`.
pub(super) fn checked_with_pod(name: &str, uid: &str, healthy: &[&str]) -> ClusterProblems {
    let problem = crash_loop(name, uid);
    let judged = healthy
        .iter()
        .copied()
        .chain([uid])
        .map(str::to_owned)
        .collect();
    ClusterProblems::read(Some(&snapshot_judging(
        vec![problem],
        Availability::Checked,
        KindCheck::Current,
        judged,
    )))
}

/// A cluster checked in full without a problem, whose pass judged the pods `judged`.
pub(super) fn healthy(judged: &[&str]) -> ClusterProblems {
    let judged = judged.iter().map(|uid| (*uid).to_owned()).collect();
    ClusterProblems::read(Some(&snapshot_judging(
        Vec::new(),
        Availability::Checked,
        KindCheck::Current,
        judged,
    )))
}

fn crash_loop(name: &str, uid: &str) -> Problem {
    Problem {
        id: ProblemId {
            cluster: "c".into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "default".to_owned(),
                pod: name.to_owned(),
                pod_uid: Some(uid.to_owned()),
                container: "app".to_owned(),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

#[test]
fn a_recreated_pod_the_feed_has_not_judged_stays_and_is_named() {
    let problems = checked_with_pod("web", "uid-old", &["uid-healthy"]);
    let mut filter = filter_of("c", problems);
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    let recreated = row("web", "uid-new");
    assert!(keep.keeps(&recreated), "not judged yet, so not hidden");
    assert!(keep.awaits_check(&recreated));
    let healthy = row("healthy", "uid-healthy");
    assert!(!keep.keeps(&healthy), "judged and healthy, so hidden");
    assert!(!keep.awaits_check(&healthy));
    assert!(!keep.awaits_check(&row("web", "uid-old")));

    filter.set_awaiting(1);
    assert!(filter.awaiting_note().unwrap().contains("not been checked"));
    filter.toggle();
    assert_eq!(filter.awaiting_note(), None);
}

#[test]
fn a_badge_counts_only_the_namespaces_shown() {
    let problems = checked_with_pod("web", "uid-web", &[]);
    let in_scope = nav_badges(std::slice::from_ref(&problems), &["default".to_owned()]);
    assert_eq!(in_scope[&KindId::pods()].text, "1");
    let out_of_scope = nav_badges(std::slice::from_ref(&problems), &["other".to_owned()]);
    assert!(!out_of_scope.contains_key(&KindId::pods()));
    let all = nav_badges(&[problems], &[]);
    assert_eq!(all[&KindId::pods()].text, "1");
}

#[test]
fn nav_badges_use_the_worst_severity_among_counted_objects() {
    use flint_core::problems::ProblemSeverity::{Critical, Warning};

    let mut warning = crash_loop("web", "uid-web");
    warning.id.kind = ProblemKind::OomKilled;
    let mut critical = crash_loop("worker", "uid-worker");
    if let ProblemSubject::Container { namespace, .. } = &mut critical.id.subject {
        *namespace = "other".to_owned();
    }
    let read = |problems| {
        ClusterProblems::read(Some(&snapshot(
            problems,
            Availability::Checked,
            KindCheck::Current,
        )))
    };
    let clusters = [
        read(vec![critical, warning.clone()]),
        read(vec![warning]),
        ClusterProblems::unchecked(),
    ];
    let pods = KindId::pods();
    let scoped = nav_badges(&clusters, &["default".to_owned()]);
    assert_eq!(scoped[&pods].text, "2+");
    assert_eq!(scoped[&pods].severity, Some(Warning));
    let all = nav_badges(&clusters, &[]);
    assert_eq!(all[&pods].text, "3+");
    assert_eq!(all[&pods].severity, Some(Critical));
    let unknown = nav_badges(&clusters, &["empty".to_owned()]);
    assert_eq!(unknown[&pods].text, "?");
    assert_eq!(unknown[&pods].severity, None);
}

// covers #1206: a badge counting only the chosen namespaces says so, so that it is not read
// against the cluster's own count in the sidebar or on its tiles.
#[test]
fn a_scoped_badge_says_it_counts_only_the_selected_namespaces() {
    let problems = checked_with_pod("web", "uid-web", &[]);
    let scoped = nav_badges(std::slice::from_ref(&problems), &["default".to_owned()]);
    assert_eq!(
        scoped[&KindId::pods()].detail,
        "1 problem in the selected namespaces"
    );
    let all = nav_badges(&[problems], &[]);
    assert_eq!(all[&KindId::pods()].detail, "1 problem");
}

#[test]
fn an_unknown_badge_still_names_the_namespace_scope() {
    let badges = nav_badges(&[ClusterProblems::unchecked()], &["default".to_owned()]);
    let badge = &badges[&KindId::pods()];
    assert_eq!(badge.text, "?");
    assert_eq!(
        badge.detail,
        "Problems cannot be checked in the selected namespaces"
    );
}

#[test]
fn a_problem_on_two_containers_of_one_pod_counts_once_in_its_namespace() {
    let mut second = crash_loop("web", "uid-web");
    if let ProblemSubject::Container { container, .. } = &mut second.id.subject {
        *container = "sidecar".to_owned();
    }
    let problems = ClusterProblems::read(Some(&snapshot(
        vec![crash_loop("web", "uid-web"), second],
        Availability::Checked,
        KindCheck::Current,
    )));
    let badges = nav_badges(&[problems], &["default".to_owned()]);
    assert_eq!(badges[&KindId::pods()].text, "1");
}

#[test]
fn a_stuck_pending_pod_is_kept_by_the_filter_and_counted() {
    let problem = Problem {
        id: ProblemId {
            cluster: "c".into(),
            kind: ProblemKind::PodPending,
            subject: ProblemSubject::Pod {
                namespace: "default".to_owned(),
                name: "stuck".to_owned(),
                uid: Some("uid-stuck".to_owned()),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    };
    let problems = ClusterProblems::read(Some(&snapshot_judging(
        vec![problem],
        Availability::Checked,
        KindCheck::Current,
        vec!["uid-stuck".to_owned()],
    )));
    assert_eq!(
        nav_badges(std::slice::from_ref(&problems), &[])[&KindId::pods()].text,
        "1"
    );
    let filter = filter_of("c", problems);
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    assert!(keep.keeps(&row("stuck", "uid-stuck")));
}

fn identity(endpoint: u64) -> FeedIdentity {
    FeedIdentity {
        cluster: "c".to_owned(),
        generation: 1,
        endpoint,
    }
}

#[test]
fn a_repointed_context_drops_values_and_refuses_an_earlier_read() {
    let values = || HashMap::from([("c".to_owned(), checked_with_pod("web", "uid-web", &[]))]);
    let mut feed = ProblemFeed::default();
    feed.follow(vec![identity(1)]);
    let read = feed.begin_read();
    feed.finish(vec![identity(1)], &read, values());
    assert!(feed.value("c").is_some());

    let old_read = feed.begin_read();
    feed.follow(vec![identity(2)]);
    assert!(
        feed.value("c").is_none(),
        "the old server's values are gone"
    );
    feed.finish(vec![identity(2)], &old_read, values());
    assert!(
        feed.value("c").is_none(),
        "a read of the old server is dropped"
    );
    let read = feed.begin_read();
    feed.finish(vec![identity(2)], &read, values());
    assert!(feed.value("c").is_some());
}

#[test]
fn a_read_is_checked_against_the_live_connection_not_the_last_tick() {
    let values = || HashMap::from([("c".to_owned(), checked_with_pod("web", "uid-web", &[]))]);
    let mut feed = ProblemFeed::default();
    feed.follow(vec![identity(1)]);
    let read = feed.begin_read();
    // The context moved during the read, and no tick has noted it yet.
    feed.finish(vec![identity(2)], &read, values());
    assert!(feed.value("c").is_none());
}

#[test]
fn a_read_that_outlived_a_move_and_back_is_refused() {
    let values = || HashMap::from([("c".to_owned(), checked_with_pod("web", "uid-web", &[]))]);
    let mut feed = ProblemFeed::default();
    feed.follow(vec![identity(1)]);
    let read = feed.begin_read();
    feed.follow(vec![identity(2)]);
    feed.follow(vec![identity(1)]);
    feed.finish(vec![identity(1)], &read, values());
    assert!(
        feed.value("c").is_none(),
        "A to B to A is not the same read"
    );

    let read = feed.begin_read();
    feed.finish(vec![identity(1)], &read, values());
    assert!(feed.value("c").is_some());
}

#[test]
fn namespaces_arriving_in_reverse_are_collected_in_order() {
    // Keeping the namespaces ordered on every insert shifts the whole list when they arrive in
    // reverse, which is quadratic. Inserting must build no order, and reading sorts once.
    let sorts = || super::NAMESPACE_SORTS.with(std::cell::Cell::get);
    let before = sorts();
    let mut objects = super::CountedObjects::default();
    for n in (0..20_000).rev() {
        let namespace = format!("ns-{n:05}");
        objects.insert(Some(&namespace), "pod", Some(&format!("uid-{n}")));
        objects.insert(Some(&namespace), "other", Some(&format!("uid-other-{n}")));
    }
    assert_eq!(sorts(), before, "inserting sorts nothing");
    let first = objects.namespaces().as_ptr();
    assert_eq!(
        objects.namespaces().as_ptr(),
        first,
        "read again from the cache"
    );
    assert_eq!(sorts(), before + 1, "sorted once for any number of inserts");
    let namespaces = objects.namespaces();
    assert_eq!(namespaces.len(), 20_000);
    assert!(namespaces.windows(2).all(|pair| pair[0] < pair[1]));

    objects.insert(Some("ns-new"), "pod", Some("uid-new"));
    assert_eq!(objects.namespaces().len(), 20_001);
    assert_eq!(sorts(), before + 2, "a new namespace sorts again once");
}

#[test]
fn the_fixture_has_exactly_two_problem_pods() {
    let problems = ClusterProblems::read(Some(&snapshot(
        fixture_problems(),
        Availability::Checked,
        KindCheck::Current,
    )));
    let list: serde_json::Value = serde_json::from_str(FIXTURE_PODS).unwrap();
    let filter = filter_of("fixture", problems)
        .row_filter(&KindId::pods(), "fixture")
        .unwrap();
    let mut kept: Vec<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pod| {
            let meta = &pod["metadata"];
            let name = meta["name"].as_str().unwrap();
            let mut listed = row(name, meta["uid"].as_str().unwrap());
            listed.namespace = meta["namespace"].as_str().map(Into::into);
            listed
        })
        .filter(|listed| filter.keeps(listed))
        .map(|listed| listed.name.to_string())
        .collect();
    kept.sort();
    assert_eq!(kept, ["broken-image", "crash-loop"]);
}

#[test]
fn a_kind_that_cannot_be_checked_keeps_its_rows_and_is_never_zero() {
    for read in [
        ClusterProblems::read(None),
        ClusterProblems::read(Some(&snapshot(
            Vec::new(),
            Availability::Partial,
            KindCheck::Starting,
        ))),
        // Last values of an unreachable cluster still say Current for each kind.
        ClusterProblems::read(Some(&snapshot(
            Vec::new(),
            Availability::CannotBeChecked(None),
            KindCheck::Current,
        ))),
    ] {
        let filter = filter_of("c", read.clone());
        let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
        assert!(keep.keeps(&row("healthy", "uid")));
        assert!(!filter.is_checked(&KindId::pods(), "c"));
        let note = filter.unchecked_note(&KindId::pods(), "Pods", [("c", "c")].into_iter());
        assert!(note.unwrap().contains("cannot be checked"));
        assert_eq!(nav_badges(&[read], &[])[&KindId::pods()].text, "?");
    }
}

#[test]
fn a_checked_kind_with_no_problem_has_no_badge() {
    let clean = ClusterProblems::read(Some(&snapshot(
        Vec::new(),
        Availability::Checked,
        KindCheck::Current,
    )));
    assert!(!nav_badges(&[clean], &[]).contains_key(&KindId::pods()));
}

/// What a member's feed found for the pod `stuck`, Pending for 90 seconds: a problem past a
/// 60-second threshold, nothing under a 300-second one. Either way the pass judged it.
fn pending_member(threshold_passed: bool) -> ClusterProblems {
    let problem = Problem {
        id: ProblemId {
            cluster: "c".into(),
            kind: ProblemKind::PodPending,
            subject: ProblemSubject::Pod {
                namespace: "default".to_owned(),
                name: "stuck".to_owned(),
                uid: Some("uid-stuck".to_owned()),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    };
    ClusterProblems::read(Some(&snapshot_judging(
        threshold_passed.then_some(problem).into_iter().collect(),
        Availability::Checked,
        KindCheck::Current,
        vec!["uid-stuck".to_owned()],
    )))
}

#[test]
fn each_member_of_a_set_is_filtered_by_its_own_pending_threshold() {
    let mut filter = ProblemFilter::default();
    filter.toggle();
    filter.update(HashMap::from([
        ("short".to_owned(), pending_member(true)),
        ("long".to_owned(), pending_member(false)),
    ]));
    let keep = filter
        .member_filter(Some(&KindId::pods()), ["short", "long"].into_iter())
        .unwrap();
    let stuck = row("stuck", "uid-stuck");
    assert!(keep.keeps(0, &stuck), "past the member's 60 seconds");
    assert!(!keep.keeps(1, &stuck), "under the member's 300 seconds");
    let badges = nav_badges(&[pending_member(true), pending_member(false)], &[]);
    assert_eq!(badges[&KindId::pods()].text, "1");
}

#[test]
fn a_set_counts_what_it_could_check_and_says_the_rest_is_unknown() {
    let found = ClusterProblems::read(Some(&snapshot(
        fixture_problems(),
        Availability::Checked,
        KindCheck::Current,
    )));
    let badges = nav_badges(&[found.clone(), ClusterProblems::unchecked()], &[]);
    let ProblemBadge { text, detail, .. } = &badges[&KindId::pods()];
    assert_eq!(text, "2+");
    assert_eq!(
        detail,
        "2 problems, some checks couldn't run (1 of 2 clusters)"
    );

    let mut filter = ProblemFilter::default();
    filter.toggle();
    filter.update(HashMap::from([
        ("a".to_owned(), found),
        ("b".to_owned(), ClusterProblems::unchecked()),
    ]));
    let keep = filter
        .member_filter(Some(&KindId::pods()), ["a", "b"].into_iter())
        .unwrap();
    let healthy = row("healthy", "uid-healthy");
    assert!(
        !keep.keeps(0, &healthy),
        "checked member hides healthy rows"
    );
    assert!(keep.keeps(1, &healthy), "unchecked member keeps its rows");
    let note = filter
        .unchecked_note(
            &KindId::pods(),
            "Pods",
            [("a", "A"), ("b", "B")].into_iter(),
        )
        .unwrap();
    assert!(note.contains('B') && !note.contains("A,"));
}

#[test]
fn other_kinds_have_no_filter() {
    let filter = filter_of("c", ClusterProblems::unchecked());
    assert!(
        filter
            .row_filter(&KindId::new("", "configmaps"), "c")
            .is_none()
    );
    assert!(
        filter
            .row_filter(&KindId::new("example.com", "pods"), "c")
            .is_none()
    );
}

#[test]
fn filtering_ten_thousand_rows_stays_responsive() {
    let cluster: Arc<str> = "c".into();
    let problems: Vec<Problem> = (0..10_000)
        .step_by(100)
        .map(|i| Problem {
            id: ProblemId {
                cluster: Arc::clone(&cluster),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Container {
                    namespace: "default".to_owned(),
                    pod: format!("pod-{i}"),
                    pod_uid: Some(format!("uid-{i}")),
                    container: "app".to_owned(),
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: None,
            detail: None,
        })
        .collect();
    let base = ClusterProblems::read(Some(&snapshot_judging(
        problems,
        Availability::Checked,
        KindCheck::Current,
        (0..10_000).map(|i| format!("uid-{i}")).collect(),
    )));
    let filter = filter_of("c", base);
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    let rows: Vec<Arc<Row>> = (0..10_000)
        .map(|i| Arc::new(row(&format!("pod-{i}"), &format!("uid-{i}"))))
        .collect();
    let started = Instant::now();
    let kept = rows.iter().filter(|row| keep.keeps(row)).count();
    assert_eq!(kept, 100);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[gpui_kit::test]
async fn the_toggle_on_the_fake_api_shows_exactly_the_failing_pods(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered(CONTEXT)
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "pods" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::json!({}),
    )
    .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = watched.read(cx).view_state();
        view.problems_only && view.banners.is_empty() && view.rows.len() == 2
    })
    .await;
    let names: Vec<String> = list.read_with(cx, |list, _| {
        list.view_state().rows.into_iter().map(|r| r.name).collect()
    });
    assert_eq!(names, ["broken-image", "crash-loop"]);
}

#[gpui_kit::test]
async fn a_hidden_row_cannot_become_the_target(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered(CONTEXT)
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "pods" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let toggle = serde_json::json!({});
    t.dispatch(cx, "resource_list::ToggleProblemsOnly", toggle.clone())
        .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = watched.read(cx).view_state();
        view.banners.is_empty() && view.rows.len() == 2
    })
    .await;
    let (namespace, name) = list.read_with(cx, |list, _| {
        let healthy = list
            .latest
            .rows
            .iter()
            .find(|row| !["broken-image", "crash-loop"].contains(&&*row.name))
            .expect("a healthy pod");
        (
            healthy.namespace.as_deref().map(str::to_owned),
            healthy.name.to_string(),
        )
    });

    // Asked for by name, as the resource switcher does.
    list.update(cx, |list, cx| {
        list.select_listed(namespace.clone(), name.clone(), None, cx);
        assert!(list.selected.is_none(), "a row the filter hides");
        let note = list.problems_note().expect("the list says why");
        assert!(note.contains(&name) && note.contains("Problems"), "{note}");
    });

    t.dispatch(cx, "resource_list::ToggleProblemsOnly", toggle.clone())
        .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).view_state().rows.len() > 2
    })
    .await;
    let select = serde_json::json!({ "namespace": namespace, "name": name });
    t.dispatch(cx, "resource_list::SelectRow", select.clone())
        .unwrap();
    assert!(list.read_with(cx, |list, _| list.selected.is_some()));

    // While the filtered rows are still being computed.
    let permits = list.update(cx, |list, _| list.hold_computes());
    t.dispatch(cx, "resource_list::ToggleProblemsOnly", toggle)
        .unwrap();
    assert!(
        list.read_with(cx, |list, _| list.selected.is_none()),
        "cleared before the new rows are published"
    );
    t.dispatch(cx, "resource_list::SelectRow", select).unwrap();
    assert!(
        list.read_with(cx, |list, _| list.selected.is_none()),
        "a row still drawn but already filtered out"
    );
    drop(permits);
}

#[gpui_kit::test]
async fn turning_problems_on_closes_a_row_it_hides(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered(CONTEXT)
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "pods" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).view_state().rows.len() > 2
    })
    .await;
    let (namespace, name) = list.read_with(cx, |list, _| {
        let healthy = list
            .shown
            .rows
            .iter()
            .find(|row| !["broken-image", "crash-loop"].contains(&&*row.name))
            .expect("a healthy pod");
        (
            healthy.namespace.as_deref().map(str::to_owned),
            healthy.name.to_string(),
        )
    });
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        serde_json::json!({ "namespace": namespace, "name": name }),
    )
    .unwrap();
    assert!(list.read_with(cx, |list, _| list.selected.is_some()));
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::json!({}),
    )
    .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let list = watched.read(cx);
        list.view_state().rows.len() == 2 && list.selected.is_none()
    })
    .await;
}

/// An HPA from one to five replicas, in `demo`, whose `condition` changed two hours before the
/// fixtures' "now".
fn hpa_object(name: &str, condition: (&str, &str, &str)) -> serde_json::Value {
    let (type_, status, reason) = condition;
    let since = Timestamp::from_second(flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS - 7200)
        .unwrap()
        .to_string();
    serde_json::json!({
        "apiVersion": "autoscaling/v2",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}"),
                     "creationTimestamp": since},
        "spec": {"minReplicas": 1, "maxReplicas": 5,
                 "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": name}},
        "status": {"currentReplicas": 5, "desiredReplicas": 5, "conditions": [
            {"type": type_, "status": status, "reason": reason, "lastTransitionTime": since}]},
    })
}

// covers UP-133: on the fake API an HPA at its maximum gets the navigation badge, the Problems
// toggle keeps only it, and the overview counts it; a healthy one is none of these.
#[gpui_kit::test]
async fn an_hpa_at_its_maximum_is_badged_filtered_and_counted(cx: &mut TestAppContext) {
    use flint_core::dashboard::ProblemCategory;

    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let hpas = flint_e2e::fake_api::Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    let at_max = ("ScalingLimited", "True", "TooManyReplicas");
    server.set_object(&hpas, hpa_object("full-hpa", at_max));
    let fine = ("ScalingLimited", "False", "DesiredWithinRange");
    server.set_object(&hpas, hpa_object("fine-hpa", fine));
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;

    let kind = KindId::new("autoscaling", "horizontalpodautoscalers");
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    let badged = kind.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        nav.read(cx)
            .problem_badge(&badged)
            .is_some_and(|badge| badge.text == "1")
    })
    .await;

    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "horizontalpodautoscalers" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).view_state().rows.len() == 2
    })
    .await;
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::json!({}),
    )
    .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = watched.read(cx).view_state();
        view.problems_only && view.banners.is_empty() && view.rows.len() == 1
    })
    .await;
    let names: Vec<String> = list.read_with(cx, |list, _| {
        list.view_state().rows.into_iter().map(|r| r.name).collect()
    });
    assert_eq!(names, ["full-hpa"]);

    t.dispatch(
        cx,
        "workspace::OpenClusterOverview",
        serde_json::Value::Null,
    )
    .unwrap();
    let dashboard = t
        .workspace
        .read_with(cx, |ws, _| ws.dashboard_view())
        .expect("the overview is open");
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let tiles = &dashboard.read(cx).model().tiles;
        tiles
            .iter()
            .any(|tile| tile.category == ProblemCategory::Hpas && tile.count == Some(1))
    })
    .await;
    assert!(server.writes().is_empty());
}

/// A ScaledObject in `demo`, ready, whose HPA `keda-hpa-<name>` it owns has been at its maximum
/// for two hours.
fn keda_objects(server: &FakeApiServer, name: &str) {
    let scaled = serde_json::json!({
        "apiVersion": "keda.sh/v1alpha1",
        "kind": "ScaledObject",
        "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}"),
                     "resourceVersion": "1"},
        "spec": {"scaleTargetRef": {"name": name}, "maxReplicaCount": 5},
        "status": {"conditions": [
            {"type": "Ready", "status": "True", "reason": "ScaledObjectReady"}]},
    });
    server.set_object(&flint_e2e::fake_api::fixtures::scaled_objects(), scaled);
    let mut hpa = hpa_object(
        &format!("keda-hpa-{name}"),
        ("ScalingLimited", "True", "TooManyReplicas"),
    );
    hpa["metadata"]["ownerReferences"] = serde_json::json!([{
        "apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": name,
        "uid": format!("uid-{name}"), "controller": true}]);
    let hpas = flint_e2e::fake_api::Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    server.set_object(&hpas, hpa);
}

// covers UP-136: on the fake API serving KEDA, a ScaledObject whose HPA sits at its maximum gets
// the ScaledObjects navigation badge, not the HPA one, the Problems toggle keeps only it, and the
// overview counts it under KEDA.
#[gpui_kit::test]
async fn a_scaled_object_at_its_maximum_is_badged_filtered_and_counted(cx: &mut TestAppContext) {
    use flint_core::dashboard::ProblemCategory;
    use flint_e2e::fake_api::fixtures::{FIXTURES_DIR, copy_with_keda};

    cx.executor().allow_parking();
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(std::path::Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    keda_objects(&server, "busy");
    let fine = serde_json::json!({
        "apiVersion": "keda.sh/v1alpha1",
        "kind": "ScaledObject",
        "metadata": {"name": "calm", "namespace": "demo", "uid": "uid-calm",
                     "resourceVersion": "1"},
        "spec": {"scaleTargetRef": {"name": "calm"}},
        "status": {"conditions": [
            {"type": "Ready", "status": "True", "reason": "ScaledObjectReady"}]},
    });
    server.set_object(&flint_e2e::fake_api::fixtures::scaled_objects(), fine);
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;

    let kind = KindId::new("keda.sh", "scaledobjects");
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    let badged = kind.clone();
    let watched_nav = nav.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched_nav
            .read(cx)
            .problem_badge(&badged)
            .is_some_and(|badge| badge.text == "1")
    })
    .await;
    let hpas = KindId::new("autoscaling", "horizontalpodautoscalers");
    nav.read_with(cx, |nav, _| {
        assert!(
            nav.problem_badge(&hpas).is_none(),
            "one problem, under KEDA"
        );
    });

    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "scaledobjects" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).view_state().rows.len() == 2
    })
    .await;
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::json!({}),
    )
    .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = watched.read(cx).view_state();
        view.problems_only && view.banners.is_empty() && view.rows.len() == 1
    })
    .await;
    let names: Vec<String> = list.read_with(cx, |list, _| {
        list.view_state().rows.into_iter().map(|r| r.name).collect()
    });
    assert_eq!(names, ["busy"]);

    t.dispatch(
        cx,
        "workspace::OpenClusterOverview",
        serde_json::Value::Null,
    )
    .unwrap();
    let dashboard = t
        .workspace
        .read_with(cx, |ws, _| ws.dashboard_view())
        .expect("the overview is open");
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let tiles = &dashboard.read(cx).model().tiles;
        let count = |category| {
            tiles
                .iter()
                .find(|tile| tile.category == category)
                .and_then(|tile| tile.count)
        };
        count(ProblemCategory::Keda) == Some(1) && count(ProblemCategory::Hpas) == Some(0)
    })
    .await;
    assert!(server.writes().is_empty());
}

// A ScaledObject's problems are its own and its HPA's: while HPAs cannot be read, its rows stay
// with the toggle on and its count is unknown, never a healthy zero.
#[test]
fn scaled_objects_are_unchecked_while_hpas_cannot_be_read() {
    let scaled_objects = KindId::new("keda.sh", "scaledobjects");
    let mut read = snapshot(Vec::new(), Availability::Partial, KindCheck::Current);
    let filter = filter_of("c", ClusterProblems::read(Some(&read)));
    assert!(filter.is_checked(&scaled_objects, "c"));

    read.kinds[WatchedKind::HorizontalPodAutoscalers as usize].1 = KindCheck::Starting;
    let problems = ClusterProblems::read(Some(&read));
    let filter = filter_of("c", problems.clone());
    assert!(!filter.is_checked(&scaled_objects, "c"));
    let keep = filter.row_filter(&scaled_objects, "c").unwrap();
    assert!(keep.keeps(&row("busy", "uid-busy")));
    assert_eq!(nav_badges(&[problems], &[])[&scaled_objects].text, "?");

    // Without KEDA there are none to check, whatever HPAs say.
    read.kinds[WatchedKind::ScaledObjects as usize].1 =
        KindCheck::Failed(flint_core::telemetry::CheckFailure {
            cause: flint_core::telemetry::FailureCause::NotServed,
            detail: flint_core::SafeErrorText::reduced("not served"),
        });
    let filter = filter_of("c", ClusterProblems::read(Some(&read)));
    assert!(filter.is_checked(&scaled_objects, "c"));
}

fn failed(cause: FailureCause, detail: &str) -> KindCheck {
    KindCheck::Failed(CheckFailure {
        cause,
        detail: flint_core::SafeErrorText::reduced(detail),
    })
}

// #1468: the note says which kind could not be read and why, so that it is known which permission
// to ask for: a ScaledObject is judged with its HPA.
#[test]
fn the_unchecked_note_names_the_blocking_kind_and_its_cause() {
    let scaled_objects = KindId::new("keda.sh", "scaledobjects");
    let with = |kind: WatchedKind, check: KindCheck| {
        let mut read = snapshot(Vec::new(), Availability::Partial, KindCheck::Current);
        read.kinds[kind as usize].1 = check;
        read
    };
    let note = |read: Option<&TelemetrySnapshot>| {
        filter_of("c", ClusterProblems::read(read))
            .unchecked_note(&scaled_objects, "ScaledObjects", [("c", "c")].into_iter())
            .expect("a note")
    };
    let forbidden = || failed(FailureCause::Forbidden, "forbidden");
    let hpas = WatchedKind::HorizontalPodAutoscalers;
    assert_eq!(
        note(Some(&with(hpas, forbidden()))),
        "Problems in ScaledObjects cannot be checked right now (no permission to list and watch \
         HorizontalPodAutoscalers), so every row is shown."
    );
    for (kind, check, why) in [
        (
            WatchedKind::ScaledObjects,
            forbidden(),
            "(no permission to list and watch ScaledObjects)",
        ),
        (
            hpas,
            KindCheck::Starting,
            "(HorizontalPodAutoscalers are still loading)",
        ),
        (
            hpas,
            KindCheck::TooLarge,
            "(too many HorizontalPodAutoscalers to check)",
        ),
        (
            hpas,
            failed(FailureCause::Failed, "timed out"),
            "(HorizontalPodAutoscalers could not be read: timed out)",
        ),
    ] {
        let note = note(Some(&with(kind, check)));
        assert!(note.contains(why), "{note}");
    }

    // Kept from before the cluster was lost, each kind is still current: the cluster is why.
    let mut lost = snapshot(Vec::new(), Availability::Checked, KindCheck::Current);
    lost.availability = Availability::CannotBeChecked(Some(CheckFailure {
        cause: FailureCause::LoginFailed,
        detail: flint_core::SafeErrorText::reduced("expired"),
    }));
    assert!(note(Some(&lost)).contains("right now (login failed), so"));
    // Nothing is known of why: nothing is made up.
    assert!(note(None).contains("right now, so every row"));
}

// #1468: clusters that share a cause are named together, and several read as several.
#[test]
fn the_unchecked_note_groups_clusters_by_cause() {
    let read =
        |pods| ClusterProblems::read(Some(&snapshot(Vec::new(), Availability::Partial, pods)));
    let forbidden = || read(failed(FailureCause::Forbidden, "forbidden"));
    let mut filter = ProblemFilter::default();
    filter.toggle();
    filter.update(HashMap::from([
        ("a".to_owned(), forbidden()),
        ("b".to_owned(), read(KindCheck::Starting)),
        ("c".to_owned(), forbidden()),
        ("d".to_owned(), read(KindCheck::Current)),
    ]));
    let note = |ids: &[&'static str]| {
        let clusters = ids.iter().map(|id| (*id, *id));
        filter.unchecked_note(&KindId::pods(), "Pods", clusters)
    };
    assert_eq!(
        note(&["a", "b", "c", "d"]).as_deref(),
        Some(
            "Problems in Pods cannot be checked on a, c (no permission to list and watch Pods); \
             b (Pods are still loading), so all of their rows are shown."
        )
    );
    assert_eq!(
        note(&["b", "d"]).as_deref(),
        Some(
            "Problems in Pods cannot be checked on b (Pods are still loading), so all of its rows \
             are shown."
        )
    );
    assert_eq!(note(&["d"]), None);
}

// #1468: with the toggle on, a row says what the overview says of it: each of its problems once,
// the worst first, with the limit or message the overview adds, and one not checked says that.
#[test]
fn a_row_says_why_it_is_shown() {
    let of = |container: &str, kind: ProblemKind, detail: Option<ProblemDetail>| {
        let mut problem = crash_loop("web", "uid-web");
        problem.id.kind = kind;
        if let ProblemSubject::Container { container: c, .. } = &mut problem.id.subject {
            *c = container.to_owned();
        }
        problem.detail = detail;
        problem
    };
    let message = flint_core::SafeErrorText::reduced("no such\u{7}image");
    let pull = of(
        "app",
        ProblemKind::ImagePull,
        Some(ProblemDetail::Message(message)),
    );
    let crash = of("app", ProblemKind::CrashLoop, None);
    let same = of("sidecar", ProblemKind::CrashLoop, None);
    let mut expected: Vec<_> = [&pull, &crash]
        .map(|p| {
            let said = described(p.summary(), p.detail.as_ref(), p.affected);
            (std::cmp::Reverse(p.severity()), said.into_owned())
        })
        .into();
    expected.sort_by_key(|(severity, _)| *severity);
    let expected: Vec<_> = expected.into_iter().map(|(_, said)| said).collect();

    let judged = vec!["uid-web".to_owned(), "uid-healthy".to_owned()];
    let read = snapshot_judging(
        vec![pull, crash, same],
        Availability::Checked,
        KindCheck::Current,
        judged,
    );
    let filter = filter_of("c", ClusterProblems::read(Some(&read)));
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    assert!(keep.says_why());
    let reason = |name: &str, uid: &str| keep.reason(&row(name, uid)).to_string();
    let said = reason("web", "uid-web");
    assert_eq!(said, expected.join("; "));
    assert!(!said.contains('\u{7}'), "{said:?}");
    assert_eq!(reason("web", "uid-new"), UNJUDGED);
    assert_eq!(reason("healthy", "uid-healthy"), "No problem found now");

    // One still in its hold-down is not counted, so it is no reason either.
    let mut settling = read.clone();
    settling.settling = vec![settling.problems[0].id.clone()];
    settling.recount_problems();
    let filter = filter_of("c", ClusterProblems::read(Some(&settling)));
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    let crash = settling.problems[1].summary();
    assert_eq!(keep.reason(&row("web", "uid-web")).as_ref(), crash);

    // Nothing was checked: the banner says so once, not every row.
    let filter = filter_of("c", ClusterProblems::unchecked());
    let keep = filter.row_filter(&KindId::pods(), "c").unwrap();
    assert!(!keep.says_why());
}

/// A NodeClaim of the NodePool `general`, registered two hours ago, initialized as `initialized`
/// says.
fn node_claim_object(name: &str, initialized: (&str, &str)) -> serde_json::Value {
    let (status, reason) = initialized;
    let since = Timestamp::from_second(flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS - 7200)
        .unwrap()
        .to_string();
    let condition = |type_: &str, status: &str, reason: &str| {
        serde_json::json!({"type": type_, "status": status, "reason": reason,
                           "lastTransitionTime": since})
    };
    serde_json::json!({
        "apiVersion": "karpenter.sh/v1",
        "kind": "NodeClaim",
        "metadata": {"name": name, "uid": format!("uid-{name}"), "creationTimestamp": since,
                     "resourceVersion": "1",
                     "ownerReferences": [{"apiVersion": "karpenter.sh/v1", "kind": "NodePool",
                                          "name": "general", "uid": "uid-general"}]},
        "status": {"conditions": [
            condition("Launched", "True", "Launched"),
            condition("Registered", "True", "Registered"),
            condition("Initialized", status, reason),
        ]},
    })
}

// covers UP-137: on the fake API serving Karpenter, a NodeClaim whose node never initializes
// gets the NodeClaims navigation badge, the Problems toggle keeps only it, and the overview
// counts it under NodeClaims, apart from NodePools.
#[gpui_kit::test]
async fn a_stuck_node_claim_is_badged_filtered_and_counted(cx: &mut TestAppContext) {
    use flint_core::dashboard::ProblemCategory;
    use flint_e2e::fake_api::fixtures::{FIXTURES_DIR, copy_with_karpenter, node_claims};

    cx.executor().allow_parking();
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_karpenter(std::path::Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    let stuck = node_claim_object("general-stuck", ("Unknown", "StartupTaintsExist"));
    server.set_object(&node_claims(), stuck);
    let done = node_claim_object("general-done", ("True", "Initialized"));
    server.set_object(&node_claims(), done);
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;

    let kind = KindId::new("karpenter.sh", "nodeclaims");
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    let badged = kind.clone();
    let watched_nav = nav.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched_nav
            .read(cx)
            .problem_badge(&badged)
            .is_some_and(|badge| badge.text == "1")
    })
    .await;
    let pools = KindId::new("karpenter.sh", "nodepools");
    nav.read_with(cx, |nav, _| {
        assert!(nav.problem_badge(&pools).is_none(), "counted apart");
    });

    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "nodeclaims" }),
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).view_state().rows.len() == 2
    })
    .await;
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::json!({}),
    )
    .unwrap();
    let watched = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = watched.read(cx).view_state();
        view.problems_only && view.banners.is_empty() && view.rows.len() == 1
    })
    .await;
    let names: Vec<String> = list.read_with(cx, |list, _| {
        list.view_state().rows.into_iter().map(|r| r.name).collect()
    });
    assert_eq!(names, ["general-stuck"]);

    t.dispatch(
        cx,
        "workspace::OpenClusterOverview",
        serde_json::Value::Null,
    )
    .unwrap();
    let dashboard = t
        .workspace
        .read_with(cx, |ws, _| ws.dashboard_view())
        .expect("the overview is open");
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let tiles = &dashboard.read(cx).model().tiles;
        let count = |category| {
            tiles
                .iter()
                .find(|tile| tile.category == category)
                .and_then(|tile| tile.count)
        };
        count(ProblemCategory::Karpenter) == Some(1)
    })
    .await;
    // No NodePool has a problem, so the Karpenter count opens the NodeClaims, by group.
    let dashboard = t
        .workspace
        .read_with(cx, |ws, _| ws.dashboard_view())
        .expect("the overview is open");
    let opens = dashboard.read_with(cx, |dashboard, _| {
        dashboard
            .problem_list(ProblemCategory::Karpenter)
            .map(|list| (list.kind, list.filter.objects.len()))
    });
    assert_eq!(opens, Some(("nodeclaims.karpenter.sh", 1)));
    t.dispatch(
        cx,
        "dashboard::OpenProblemList",
        serde_json::json!({ "category": "karpenter" }),
    )
    .unwrap();
    let list = t.list(cx).expect("the NodeClaims list is open");
    let (opened, filter) =
        list.read_with(cx, |list, _| (list.kind().clone(), list.only().cloned()));
    assert_eq!(opened, kind);
    assert_eq!(
        filter.expect("narrowed").label,
        "NodeClaims whose node is stuck joining"
    );
    assert!(server.writes().is_empty());
}

// A Karpenter kind the cluster does not serve has nothing to check; one it may not read keeps
// its rows and is never a healthy zero.
#[test]
fn karpenter_lists_are_checked_only_when_read_or_not_served() {
    let node_pools = KindId::new("karpenter.sh", "nodepools");
    let mut read = snapshot(Vec::new(), Availability::Partial, KindCheck::Current);
    read.kinds[WatchedKind::NodePools as usize].1 =
        KindCheck::Failed(flint_core::telemetry::CheckFailure {
            cause: flint_core::telemetry::FailureCause::Forbidden,
            detail: flint_core::SafeErrorText::reduced("forbidden"),
        });
    let problems = ClusterProblems::read(Some(&read));
    assert!(!filter_of("c", problems.clone()).is_checked(&node_pools, "c"));
    assert_eq!(nav_badges(&[problems], &[])[&node_pools].text, "?");

    read.kinds[WatchedKind::NodePools as usize].1 =
        KindCheck::Failed(flint_core::telemetry::CheckFailure {
            cause: flint_core::telemetry::FailureCause::NotServed,
            detail: flint_core::SafeErrorText::reduced("not served"),
        });
    let filter = filter_of("c", ClusterProblems::read(Some(&read)));
    assert!(filter.is_checked(&node_pools, "c"));
}

// covers UP-141
#[gpui_kit::test]
async fn up_141_external_secrets_lists_badge_and_filter_grouped_and_standalone_findings(
    cx: &mut TestAppContext,
) {
    use flint_core::dashboard::ProblemCategory;
    use flint_core::external_secrets::EsKind;
    use flint_e2e::fake_api::fixtures::{
        FIXTURES_DIR, copy_with_external_secrets, external_secrets_gvr, external_secrets_object,
    };
    use serde_json::json;

    cx.executor().allow_parking();
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_external_secrets(std::path::Path::new(FIXTURES_DIR), fixtures.path(), "v1").unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    for kind in EsKind::ALL {
        let gvr = external_secrets_gvr("v1", kind);
        let mut troubled = external_secrets_object(
            "v1",
            kind,
            "broken",
            json!({
                "conditions": [{"type": "Ready", "status": "False", "reason": "SecretSyncedError"}],
            }),
        );
        if kind == EsKind::ExternalSecret {
            troubled["spec"]["secretStoreRef"]["name"] = json!("broken");
        }
        server.set_object(&gvr, troubled);
        server.set_object(
            &gvr,
            external_secrets_object(
                "v1",
                kind,
                "fine",
                json!({
                    "conditions": [{"type": "Ready", "status": "True"}],
                }),
            ),
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    cx.wait_for(t.window, WAIT, move |_, cx| {
        EsKind::ALL.into_iter().all(|kind| {
            nav.read(cx)
                .problem_badge(&kind.id())
                .is_some_and(|badge| badge.text == "1")
        })
    })
    .await;

    for kind in EsKind::ALL {
        t.dispatch(
            cx,
            "workspace::OpenView",
            json!({"kind": kind.qualified_plural()}),
        )
        .unwrap();
        let list = t.list(cx).unwrap();
        let watching = list.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            watching.read(cx).view_state().rows.len() == 2
        })
        .await;
        t.dispatch(cx, "resource_list::ToggleProblemsOnly", json!({}))
            .unwrap();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let view = list.read(cx).view_state();
            view.problems_only
                && view.banners.is_empty()
                && view.rows.len() == 1
                && view.rows[0].name == "broken"
        })
        .await;
        t.dispatch(cx, "resource_list::ToggleProblemsOnly", json!({}))
            .unwrap();
    }

    t.dispatch(
        cx,
        "workspace::OpenClusterOverview",
        serde_json::Value::Null,
    )
    .unwrap();
    let overview = t
        .workspace
        .read_with(cx, |ws, _| ws.dashboard_view())
        .unwrap();
    let store = EsKind::SecretStore;
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = overview.read(cx);
        view.model()
            .tiles
            .iter()
            .any(|tile| tile.category == ProblemCategory::ExternalSecrets && tile.count == Some(3))
            && view
                .problem_list(ProblemCategory::ExternalSecrets)
                .is_some_and(|list| {
                    list.kind == store.qualified_plural() && list.filter.objects.len() == 1
                })
    })
    .await;
    t.click(
        cx,
        ("dashboard-tile", ProblemCategory::ExternalSecrets as usize),
    );
    let (kind, filter) = t
        .list(cx)
        .unwrap()
        .read_with(cx, |list, _| (list.kind().clone(), list.only().cloned()));
    assert_eq!(kind, store.id());
    assert_eq!(filter.unwrap().objects.len(), 1);
    assert!(server.writes().is_empty());
}

// covers UP-141
#[test]
fn up_141_forbidden_external_secrets_lists_keep_rows_and_badge_unknown() {
    use flint_core::external_secrets::EsKind;
    use flint_core::telemetry::{CheckFailure, FailureCause};

    let mut read = snapshot(Vec::new(), Availability::Partial, KindCheck::Current);
    for kind in EsKind::ALL {
        let watched = WatchedKind::of_external_secrets(kind);
        read.kinds[watched as usize].1 = KindCheck::Failed(CheckFailure {
            cause: FailureCause::Forbidden,
            detail: flint_core::SafeErrorText::reduced("forbidden"),
        });
    }
    let problems = ClusterProblems::read(Some(&read));
    let badges = nav_badges(std::slice::from_ref(&problems), &[]);
    let filter = filter_of("c", problems);
    for kind in EsKind::ALL.map(EsKind::id) {
        assert_eq!(badges[&kind].text, "?");
        assert!(!filter.is_checked(&kind, "c"));
        assert!(
            filter
                .row_filter(&kind, "c")
                .unwrap()
                .keeps(&row("unknown", "uid-unknown"))
        );
    }
}

// An ExternalSecret whose target is not verified yet leaves the kind's count unknown, so its nav
// badge says so, while the toggle still hides the ExternalSecrets the feed judged healthy.
#[test]
fn an_unverified_target_leaves_the_count_unknown_and_the_filter_working() {
    use flint_core::external_secrets::{EsKind, Subject};
    let mut read = snapshot(Vec::new(), Availability::Checked, KindCheck::Current);
    read.counts = flint_core::dashboard::ProblemCounts::from_fn(|_| Some(0));
    let mut checked = CheckedObjects::default();
    checked.record_uids(WatchedKind::ExternalSecrets, vec!["uid-healthy".to_owned()]);
    read.checked = Arc::new(checked);
    read.unverified = vec![flint_core::alerts::AlertKey::external_secret_target(
        &Subject {
            kind: EsKind::ExternalSecret,
            namespace: Some("default".to_owned()),
            name: "pending".to_owned(),
            uid: Some("uid-pending".to_owned()),
        },
    )];
    let problems = ClusterProblems::read(Some(&read));
    let kind = EsKind::ExternalSecret.id();
    assert_eq!(
        nav_badges(std::slice::from_ref(&problems), &[])[&kind].text,
        "?"
    );
    let filter = filter_of("c", problems);
    assert!(filter.is_checked(&kind, "c"));
    assert!(filter.hides(&kind, "c", &row("healthy", "uid-healthy")));
    assert!(!filter.hides(&kind, "c", &row("pending", "uid-pending")));
}

#[test]
fn an_unknown_toolbar_width_is_wide_and_not_compact() {
    // Before the first layout nothing is measured: a wide list must not flash the compact toolbar.
    assert!(!super::compact_toolbar(None));
    assert!(!super::problems::icon_only(None));
    assert!(super::compact_toolbar(Some(499.)));
    assert!(!super::compact_toolbar(Some(500.)));
    assert!(super::problems::icon_only(Some(359.)));
    assert!(!super::problems::icon_only(Some(360.)));
}

#[test]
fn the_icon_only_problems_toggle_shows_its_state_by_shape() {
    use gpui_kit::component::IconName;
    assert!(matches!(
        super::problems::icon_only_icon(true),
        IconName::Check
    ));
    assert!(matches!(
        super::problems::icon_only_icon(false),
        IconName::TriangleAlert
    ));
}
