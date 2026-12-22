//! The cluster overview in the main window: opening it, its tiles, and a cluster switch.

use std::collections::HashMap;
use std::sync::Arc;

use flint_core::compare::SideRead as ObjectRead;
use flint_core::dashboard::{ProblemCategory, ProblemSnapshot, ProblemSummariser};
use flint_core::problem_objects::ProblemObjects;
use flint_core::problems::{
    Problem, ProblemId, ProblemKind, ProblemSeverity, ProblemSubject, WORKLOAD_HOLD_DOWN,
    WorkloadKind,
};
use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
use flint_core::{ClusterDiscovery, ConnectionState, Event, ObjectDetail, ServerVersion};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::dashboard::{
    DashboardModel, DashboardView, FeedId, HistoryRange, Missing, ProblemList, ProblemLists,
    ProblemRow, ProblemTile, ProblemsPanel, WarningRow, WarningsPanel, lists_of, overview_for_test,
    slot_to_read,
};
use super::list::{CountedObjects, ObjectFilter};
use super::registry::{OpenObject, Scope, tests::assert_binds_scope};
use super::support_tests::{
    CURRENT_GENERATION, TestWorkspace, WAIT, discovery, open_workspace, pods, standard_sections,
};
use flint_core::thresholds::ThresholdLevel;

const OPEN: &str = "workspace::OpenClusterOverview";
const OPEN_LIST: &str = "dashboard::OpenProblemList";
const OPEN_SHORT: &str = "dashboard::OpenShortWorkloads";
/// The button of the row `show_warning_row` draws.
const WARNING_WEB_0: &str = "dashboard-warning-event-web-0";

fn dashboard(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<Entity<DashboardView>> {
    t.workspace.read_with(cx, |ws, _| ws.dashboard_view())
}

async fn open(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<DashboardView> {
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    dashboard(cx, t).expect("the overview is open")
}

/// The overview with its feed held, so a background read cannot replace values set by hand.
async fn open_held(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<DashboardView> {
    let view = open(cx, t).await;
    let feed = FeedId::for_test("kind-alpha");
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(feed.clone()));
        let (model, lists) = (view.model().clone(), ProblemLists::new());
        view.finish_read_for_test(Some(feed), model, lists, cx);
    });
    view
}

/// `(namespace, name, uid)` of each object. The fake lists give a row the UID `uid-<name>`.
fn counted(objects: &[(&str, &str, &str)]) -> CountedObjects {
    let mut counted = CountedObjects::default();
    for (namespace, name, uid) in objects {
        counted.insert(Some(namespace), name, Some(uid));
    }
    counted
}

fn model_counting(view: &DashboardView, category: ProblemCategory, count: u32) -> DashboardModel {
    let mut model: DashboardModel = view.model().clone();
    let at = ProblemCategory::ALL
        .iter()
        .position(|c| *c == category)
        .expect("every category has a tile");
    model.tiles[at] = ProblemTile {
        category,
        label: "Problems",
        count: Some(count),
        missing: Missing::Loading,
        level: ThresholdLevel::Warning,
    };
    model
}

fn pod_list(objects: CountedObjects) -> ProblemLists {
    let list = ProblemList {
        kind: "pods",
        filter: ObjectFilter {
            found_by: Default::default(),
            label: "failing pods".to_owned(),
            objects: Arc::new(objects),
        },
    };
    HashMap::from([(ProblemCategory::FailingPods, vec![list])])
}

/// Shows failing pods, as a read of the feed would.
fn show_failing_pods(
    cx: &mut TestAppContext,
    view: &Entity<DashboardView>,
    objects: &[(&str, &str, &str)],
) {
    let lists = pod_list(counted(objects));
    let count = objects.len() as u32;
    view.update(cx, |view, cx| {
        let model = model_counting(view, ProblemCategory::FailingPods, count);
        view.set_data(model, lists, cx);
    });
    cx.run_until_parked();
}

fn short(kind: WorkloadKind, name: &str) -> Problem {
    Problem {
        id: ProblemId {
            cluster: Arc::from("kind-alpha"),
            kind: ProblemKind::WorkloadShort,
            subject: ProblemSubject::Workload {
                kind,
                namespace: "demo".to_owned(),
                name: name.to_owned(),
                uid: Some(format!("uid-{name}")),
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

fn tally(
    problems: &[Problem],
    summariser: &mut ProblemSummariser,
    at: Timestamp,
) -> ProblemObjects {
    summariser.tally(
        &ProblemSnapshot {
            problems,
            unchecked: &[],
            warning_events: 0,
            pending_claims: 0,
        },
        at,
    )
}

/// Each list of the short-workloads tile: its kind and the objects it shows.
fn short_lists(objects: &ProblemObjects) -> Vec<(&'static str, Arc<CountedObjects>)> {
    lists_of(
        objects,
        CountedObjects::default(),
        CountedObjects::default(),
    )[&ProblemCategory::ShortWorkloads]
        .iter()
        .map(|list| (list.kind, Arc::clone(&list.filter.objects)))
        .collect()
}

/// Short workloads of `kind` in namespace `demo`, as `short` makes them.
fn shorts(kind: &'static str, names: &[&str]) -> (&'static str, Arc<CountedObjects>) {
    let uids: Vec<String> = names.iter().map(|name| format!("uid-{name}")).collect();
    let objects: Vec<(&str, &str, &str)> = names
        .iter()
        .zip(&uids)
        .map(|(name, uid)| ("demo", *name, uid.as_str()))
        .collect();
    (kind, Arc::new(counted(&objects)))
}

#[test]
fn short_workloads_list_only_what_the_tile_counted() {
    let start = Timestamp::UNIX_EPOCH;
    let later = start + WORKLOAD_HOLD_DOWN;
    let mut summariser = ProblemSummariser::default();
    let both = [
        short(WorkloadKind::Deployment, "web"),
        short(WorkloadKind::StatefulSet, "db"),
    ];
    // Inside its grace period the StatefulSet is not counted, so it is not listed.
    let first = tally(&both, &mut summariser, start);
    assert_eq!(first.counts().get(ProblemCategory::ShortWorkloads), Some(1));
    assert_eq!(short_lists(&first), [shorts("deployments", &["web"])]);
    // Once it counts, each kind has its own list.
    let second = tally(&both, &mut summariser, later);
    assert_eq!(
        second.counts().get(ProblemCategory::ShortWorkloads),
        Some(2)
    );
    assert_eq!(
        short_lists(&second),
        [
            shorts("deployments", &["web"]),
            shorts("statefulsets", &["db"]),
        ]
    );
}

// Two short StatefulSets, one past its hold-down and one still settling: the tile counts one, and
// the list it opens holds exactly that one (#1263).
#[test]
fn a_tile_and_its_list_agree_when_only_some_statefulsets_have_settled() {
    let start = Timestamp::UNIX_EPOCH;
    let later = start + WORKLOAD_HOLD_DOWN;
    let mut summariser = ProblemSummariser::default();
    tally(
        &[short(WorkloadKind::StatefulSet, "db")],
        &mut summariser,
        start,
    );
    let mixed = [
        short(WorkloadKind::StatefulSet, "db"),
        short(WorkloadKind::StatefulSet, "cache"),
    ];
    let objects = tally(&mixed, &mut summariser, later);
    assert_eq!(
        objects.counts().get(ProblemCategory::ShortWorkloads),
        Some(1)
    );
    assert_eq!(objects.settling().len(), 1, "cache is still settling");
    assert_eq!(short_lists(&objects), [shorts("statefulsets", &["db"])]);
}

#[gpui_kit::test]
async fn an_opened_alert_shows_the_overview_only_on_its_own_cluster(cx: &mut TestAppContext) {
    use super::alert_center::{AlertCenter, Alerts};
    use crate::notifications::FreedesktopSender;
    use gpui_kit::AppContext as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    let model = t.model.clone();
    let center = cx.update(|cx| {
        let center = cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx));
        cx.set_global(Alerts(center.clone()));
        center
    });
    // On a list, so that only the alert can bring the overview back.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    cx.run_until_parked();
    assert!(
        dashboard(cx, &t).is_none(),
        "the list replaced the overview"
    );
    let generation = t.model.read_with(cx, |model, _| {
        model.active_cluster().expect("alpha is active").generation
    });
    let ask = |cx: &mut TestAppContext, context: &'static str, generation: u64| {
        center.update(cx, |center, _| center.want_overview(context, generation));
        t.model.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    };

    ask(cx, "kind-beta", generation);
    assert!(dashboard(cx, &t).is_none(), "another cluster's alert");
    ask(cx, "kind-alpha", generation + 1);
    assert!(dashboard(cx, &t).is_none(), "a re-pointed cluster's alert");

    ask(cx, "kind-alpha", generation);
    assert!(dashboard(cx, &t).is_some(), "the active cluster's alert");
    assert!(center.read_with(cx, |center, _| center.wanted_overview().is_none()));
}

#[gpui_kit::test]
async fn each_counted_kind_opens_its_own_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let lists = HashMap::from([(
        ProblemCategory::ShortWorkloads,
        vec![
            ProblemList {
                kind: "deployments",
                filter: ObjectFilter {
                    found_by: Default::default(),
                    label: "short Deployments".to_owned(),
                    objects: Arc::new(counted(&[("demo", "web", "uid-web")])),
                },
            },
            ProblemList {
                kind: "statefulsets",
                filter: ObjectFilter {
                    found_by: Default::default(),
                    label: "short StatefulSets".to_owned(),
                    objects: Arc::new(counted(&[("demo", "db", "uid-db")])),
                },
            },
        ],
    )]);
    view.update(cx, |view, cx| {
        let model = model_counting(view, ProblemCategory::ShortWorkloads, 2);
        view.set_data(model, lists, cx);
    });
    cx.run_until_parked();
    // The tile alone cannot open two kinds.
    let _ = t.dispatch(cx, OPEN_LIST, json!({"category": "short_workloads"}));
    assert!(dashboard(cx, &t).is_some());
    t.dispatch(cx, OPEN_SHORT, json!({"kind": "deployments"}))
        .unwrap();
    let list = t.list(cx).expect("the Deployments list is open");
    let filter = list.read_with(cx, |list, _| list.only().cloned());
    assert_eq!(filter.expect("narrowed").label, "short Deployments");
}

#[gpui_kit::test]
async fn a_read_of_a_stopped_feed_is_not_shown_or_opened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    let old = FeedId::for_test("kind-alpha");
    let new = FeedId::for_test("kind-alpha");
    let lists = pod_list(counted(&[("demo", "web-0", "uid-web-0")]));
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(old.clone()));
        let model = model_counting(view, ProblemCategory::FailingPods, 1);
        view.finish_read_for_test(Some(old.clone()), model, lists.clone(), cx);
    });
    let failing = |view: &DashboardView| view.model().tiles[0].count;
    assert_eq!(view.read_with(cx, |v, _| failing(v)), Some(1));

    // A restart under the same cluster name: the old read no longer publishes.
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(new.clone()));
        let model = model_counting(view, ProblemCategory::FailingPods, 9);
        view.finish_read_for_test(Some(old.clone()), model, lists.clone(), cx);
    });
    assert_eq!(view.read_with(cx, |v, _| failing(v)), Some(1));

    // The tile still drawn opens nothing, and takes the old values down.
    let _ = t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}));
    cx.run_until_parked();
    assert!(t.list(cx).is_none());
    assert_eq!(view.read_with(cx, |v, _| failing(v)), None);

    // Paused: nothing comes back from the old feed.
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(None);
        view.refresh(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(failing(view), None);
        assert!(view.problem_list(ProblemCategory::FailingPods).is_none());
    });
}

// A tile opening a list is a navigation: a problem click still waiting from Home is over.
#[gpui_kit::test]
async fn opening_a_tile_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_failing_pods(cx, &view, &[("prod", "api", "uid-api")]);
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.begin_problem_for_test("kind-beta", window, cx)
        });
    })
    .unwrap();
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
    );
    t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}))
        .unwrap();
    assert!(
        !t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
    );
}

#[gpui_kit::test]
async fn a_tile_opens_objects_outside_the_namespace_picker(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    t.dispatch(
        cx,
        "workspace::ToggleNamespace",
        json!({"namespace": "dev"}),
    )
    .unwrap();
    show_failing_pods(cx, &view, &[("prod", "api", "uid-api")]);
    t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}))
        .unwrap();
    t.feed_list(cx, pods(&[("dev", "web", 0), ("prod", "api", 0)]))
        .await;
    assert_eq!(t.row_count(cx), 1, "the counted pod shows");
    let saved = t
        .workspace
        .read_with(cx, |ws, _| ws.saved_namespace_filter("kind-alpha"));
    assert_eq!(saved, ["dev"], "the saved picker is unchanged");
    // Asking for the kind again returns to the picker's scope.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(t.row_count(cx), 1);
    let list = t.list(cx).unwrap();
    assert!(list.read_with(cx, |list, _| list.only().is_none()));
}

#[gpui_kit::test]
async fn a_tile_counting_zero_opens_an_empty_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_failing_pods(cx, &view, &[]);
    t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}))
        .unwrap();
    t.feed_list(cx, pods(&[("demo", "web-0", 0)])).await;
    assert_eq!(t.row_count(cx), 0);
}

#[gpui_kit::test]
async fn a_replaced_pod_of_the_same_name_is_not_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_failing_pods(cx, &view, &[("demo", "web-0", "uid-of-the-old-pod")]);
    t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}))
        .unwrap();
    t.feed_list(cx, pods(&[("demo", "web-0", 0)])).await;
    assert_eq!(t.row_count(cx), 0);
}

#[test]
fn the_dashboard_binds_its_actions() {
    assert_binds_scope(Scope::Dashboard, DashboardView::bind_actions);
}

#[gpui_kit::test]
async fn overview_opens_from_the_navigation_for_the_active_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    assert!(!t.available(cx).contains(&OPEN), "no cluster is active");
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    t.click(cx, "nav-overview");
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some());
    assert!(t.list(cx).is_none());
    // Opening a kind replaces it.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    assert!(dashboard(cx, &t).is_none());
    assert!(t.list(cx).is_some());
}

#[gpui_kit::test]
async fn with_no_feed_every_tile_is_unavailable_and_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    view.read_with(cx, |view, _| {
        assert!(view.model().tiles.iter().all(|tile| tile.count.is_none()));
    });
    let _ = t.dispatch(cx, OPEN_LIST, json!({"category": "pending_claims"}));
    assert!(dashboard(cx, &t).is_some(), "an unread tile opens no list");
    assert!(t.list(cx).is_none());
}

#[gpui_kit::test]
async fn a_problem_tile_opens_its_objects_and_the_kind_shows_all_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_failing_pods(cx, &view, &[("demo", "web-0", "uid-web-0")]);
    t.dispatch(cx, OPEN_LIST, json!({"category": "failing_pods"}))
        .unwrap();
    assert!(dashboard(cx, &t).is_none());
    let list = t.list(cx).expect("the pods list is open");
    t.feed_list(cx, pods(&[("demo", "web-0", 0), ("demo", "web-1", 0)]))
        .await;
    assert_eq!(t.row_count(cx), 1);
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    assert!(list.read_with(cx, |list, _| list.only().is_none()));
    // The rows are computed on a core thread, which `run_until_parked` does not wait for.
    let widened = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| widened.read(cx).shown().1 != 1)
        .await;
    cx.run_until_parked();
    // The list filters off the UI thread, so the wider result lands a moment later.
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    assert_eq!(t.row_count(cx), 2);
}

/// The overview showing one problem row that opens `web-0`, for `cluster` on `server`.
fn show_problem_row(
    cx: &mut TestAppContext,
    view: &Entity<DashboardView>,
    cluster: &str,
    server: Option<String>,
) {
    let row = ProblemRow {
        affected: 0,
        problems: 1,
        severity: ProblemSeverity::Critical,
        summary: "Container keeps crashing and restarting",
        detail: None,
        id: "row".to_owned(),
        since: None,
        object: "Pod demo/web-0 (app)".to_owned(),
        open: OpenObject {
            kind: "pods".to_owned(),
            namespace: Some("demo".to_owned()),
            name: "web-0".to_owned(),
            cluster: Some(cluster.to_owned()),
            server,
        },
    };
    view.update(cx, |view, cx| {
        let mut model = view.model().clone();
        model.problems = ProblemsPanel::Rows {
            rows: vec![row],
            settling: 0,
            suppressed: 0,
            incomplete: false,
        };
        view.set_model(model, cx);
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn a_later_slot_does_not_label_this_feed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _view = open(cx, &t).await;
    let summary = t
        .workspace
        .read_with(cx, |ws, cx| ws.cluster_summary("kind-alpha", cx).cloned())
        .expect("connected");
    let followed = summary.generation;
    assert!(slot_to_read(Some(&summary), "kind-alpha", followed).is_some());

    let mut moved = summary;
    moved.generation = followed + 1;
    moved.info.server = Some("https://moved.example".to_owned());
    assert!(
        slot_to_read(Some(&moved), "kind-alpha", followed).is_none(),
        "the moved context's server must not label the followed slot's feed"
    );
}

#[gpui_kit::test]
async fn an_overview_link_of_a_gone_feed_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    });
    let old = FeedId::for_test("kind-alpha");
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(old.clone()));
        let (model, lists) = (view.model().clone(), ProblemLists::new());
        view.finish_read_for_test(Some(old.clone()), model, lists, cx);
    });
    show_problem_row(cx, &view, "kind-alpha", server);
    let link = view.read_with(cx, |view, _| match &view.model().problems {
        ProblemsPanel::Rows { rows, .. } => rows[0].open.clone(),
        ProblemsPanel::Unknown => panic!("no rows"),
    });

    // Replaced: the row is still drawn, and its click must not reach the workspace.
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(FeedId::for_test("kind-alpha")));
        assert!(view.refuses_link(|model| model.links_object(&link), cx));
    });
    t.click(cx, ("dashboard-problem", 0usize));
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some(), "the stale row opened nothing");
    assert!(t.list(cx).is_none());
}

#[gpui_kit::test]
async fn a_link_from_the_frame_before_a_feed_stopped_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    let old = FeedId::for_test("kind-alpha");
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(old.clone()));
        let (model, lists) = (view.model().clone(), ProblemLists::new());
        view.finish_read_for_test(Some(old.clone()), model, lists, cx);
    });
    show_problem_row(cx, &view, "kind-alpha", Some("https://one".to_owned()));
    let link = view.read_with(cx, |view, _| match &view.model().problems {
        ProblemsPanel::Rows { rows, .. } => rows[0].open.clone(),
        ProblemsPanel::Unknown => panic!("no rows"),
    });
    // Cleared but not yet redrawn: the old frame's row is still under the pointer.
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(None);
        view.refresh(cx);
        assert!(view.refuses_link(|model| model.links_object(&link), cx));
    });
}

#[gpui_kit::test]
async fn a_problem_row_opens_its_exact_object(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    });
    show_problem_row(cx, &view, "kind-alpha", server);
    t.click(cx, ("dashboard-problem", 0usize));
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_none(), "the overview gave way");
    t.feed_list(cx, pods(&[("demo", "web-0", 0), ("demo", "web-1", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web-0"));
}

#[gpui_kit::test]
async fn a_problem_row_from_another_server_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_problem_row(
        cx,
        &view,
        "kind-alpha",
        Some("https://replaced.invalid".to_owned()),
    );
    t.click(cx, ("dashboard-problem", 0usize));
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some(), "the overview stays");
    assert!(t.list(cx).is_none());
}

fn show_warning_row(
    cx: &mut TestAppContext,
    view: &Entity<DashboardView>,
    server: Option<String>,
) -> OpenObject {
    let open = OpenObject {
        kind: "Pod.v1".to_owned(),
        namespace: Some("demo".to_owned()),
        name: "web-0".to_owned(),
        cluster: Some("kind-alpha".to_owned()),
        server,
    };
    let row = WarningRow {
        age: "1m".to_owned(),
        reason: "BackOff".to_owned(),
        object: "Pod demo/web-0".to_owned(),
        message: "Back-off restarting failed container".to_owned(),
        occurrences: 1,
        open: Some(open.clone()),
        object_uid: Some("uid-web-0".to_owned()),
        key: "event-web-0".to_owned(),
        rollout: None,
    };
    view.update(cx, |view, cx| {
        view.set_object_read_for_test(object_with_uid("web-0", "uid-web-0"));
        let mut model = view.model().clone();
        model.warnings = WarningsPanel::Rows {
            notice: None,
            rows: vec![row],
            total: 1,
            loading: false,
        };
        view.set_model(model, cx);
    });
    cx.run_until_parked();
    open
}

/// The API server's answer: `name` in `demo`, with `uid`.
fn object_with_uid(name: &str, uid: &str) -> ObjectRead {
    ObjectRead::Present(Arc::new(ObjectDetail {
        object: json!({"metadata": {"namespace": "demo", "name": name, "uid": uid}}),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }))
}

fn warning_on(name: &str, key: &str, server: Option<String>) -> WarningRow {
    WarningRow {
        age: "1m".to_owned(),
        reason: "BackOff".to_owned(),
        object: format!("Pod demo/{name}"),
        message: "Back-off restarting failed container".to_owned(),
        occurrences: 1,
        open: Some(OpenObject {
            kind: "Pod.v1".to_owned(),
            namespace: Some("demo".to_owned()),
            name: name.to_owned(),
            cluster: Some("kind-alpha".to_owned()),
            server,
        }),
        object_uid: Some(format!("uid-{name}")),
        key: key.to_owned(),
        rollout: None,
    }
}

fn show_warnings(cx: &mut TestAppContext, view: &Entity<DashboardView>, rows: Vec<WarningRow>) {
    view.update(cx, |view, cx| {
        let mut model = view.model().clone();
        let total = rows.len();
        model.warnings = WarningsPanel::Rows {
            rows,
            total,
            notice: None,
            loading: false,
        };
        view.set_model(model, cx);
    });
    cx.run_until_parked();
}

fn action_error(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
}

fn incomplete_without_widgets() -> ClusterDiscovery {
    let sections = standard_sections()
        .into_iter()
        .filter(|section| section.title != "example.com")
        .collect();
    let mut partial = discovery(sections);
    partial.incomplete_groups = vec!["example.com".to_owned()];
    partial
}

fn feed_discovery(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    found: Option<ClusterDiscovery>,
    error: Option<&str>,
) {
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: found.map(Arc::new),
            error: error.map(str::to_owned),
        },
    );
}

/// `kind-alpha` connected, with no discovery reported yet.
async fn connect_alpha_undiscovered(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connecting)
    })
    .await;
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-alpha".into(),
            state: ConnectionState::Connected(ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
}

fn alpha_server(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    })
}

#[gpui_kit::test]
async fn a_connected_cluster_opens_on_its_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some());
    assert!(t.list(cx).is_none());
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    assert!(nav.read_with(cx, |nav, _| nav.overview_open()));
}

#[gpui_kit::test]
async fn a_paused_cluster_does_not_open_an_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |model, cx| {
        let alpha = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap();
        alpha.paused = true;
        cx.notify();
    });
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_none(), "no overview, so no feed");
}

#[gpui_kit::test]
async fn a_warning_row_opens_its_exact_object(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    t.click(cx, WARNING_WEB_0);
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_none(), "the overview gave way");
    t.feed_list(cx, pods(&[("demo", "web-0", 0), ("demo", "web-1", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web-0"));
}

// The waiting overview has no other link, so the first Down lands on the row.
#[gpui_kit::test]
async fn a_warning_row_opens_from_the_keyboard(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::test::TestWindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.press(cx, "down");
    t.press(cx, "enter");
    assert!(dashboard(cx, &t).is_none(), "the overview gave way");
    t.feed_list(cx, pods(&[("demo", "web-0", 0), ("demo", "web-1", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web-0"));
}

#[gpui_kit::test]
async fn a_warning_row_from_another_server_opens_nothing_and_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    show_warning_row(cx, &view, Some("https://replaced.invalid".to_owned()));
    t.click(cx, WARNING_WEB_0);
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some(), "the overview stays");
    assert!(t.list(cx).is_none());
    let error = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(
        error.as_deref(),
        Some("Cannot open Pod demo/web-0 on this cluster.")
    );
}

#[gpui_kit::test]
async fn a_warning_row_of_a_gone_feed_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    let link = show_warning_row(cx, &view, server);
    view.update(cx, |view, cx| {
        view.set_running_feed_for_test(Some(FeedId::for_test("kind-alpha")));
        assert!(view.refuses_link(|model| model.links_object(&link), cx));
    });
    t.click(cx, WARNING_WEB_0);
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some(), "the stale row opened nothing");
    assert!(t.list(cx).is_none());
}

#[gpui_kit::test]
async fn a_warning_for_a_replaced_object_stays_on_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    view.update(cx, |view, _| {
        view.set_object_read_for_test(object_with_uid("web-0", "uid-of-the-replacement"));
    });
    t.click(cx, WARNING_WEB_0);
    assert!(dashboard(cx, &t).is_some(), "the overview stays");
    assert!(t.list(cx).is_none());
    assert_eq!(
        action_error(cx, &t).as_deref(),
        Some("Pod demo/web-0 was replaced by a new object with the same name.")
    );
}

#[gpui_kit::test]
async fn a_warning_for_a_deleted_object_stays_on_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    view.update(cx, |view, _| {
        view.set_object_read_for_test(ObjectRead::Missing);
    });
    t.click(cx, WARNING_WEB_0);
    assert!(dashboard(cx, &t).is_some(), "the overview stays");
    assert!(t.list(cx).is_none());
    assert_eq!(
        action_error(cx, &t).as_deref(),
        Some("Pod demo/web-0 no longer exists.")
    );
}

#[gpui_kit::test]
async fn a_warning_whose_object_cannot_be_checked_stays_on_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    view.update(cx, |view, _| {
        view.set_object_read_for_test(ObjectRead::Unavailable("timed out".to_owned()));
    });
    t.click(cx, WARNING_WEB_0);
    assert!(dashboard(cx, &t).is_some(), "the overview stays");
    assert!(t.list(cx).is_none());
    assert_eq!(
        action_error(cx, &t).as_deref(),
        Some("Could not check Pod demo/web-0, so it was not opened.")
    );
}

// The click lands on the last frame, which still draws a row the model has dropped.
#[gpui_kit::test]
async fn a_warning_gone_from_the_model_opens_nothing_from_the_last_frame(cx: &mut TestAppContext) {
    use gpui_kit::{
        AppContext as _, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
        PlatformInput,
    };

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    let position = t
        .find(cx, WARNING_WEB_0)
        .expect("the row is drawn")
        .bounds()
        .center();
    let held = view.clone();
    // Raw events: `window.click` draws the changed model first, which is the frame not yet here.
    cx.update_window(t.window, move |_, window, cx| {
        held.update(cx, |view, cx| {
            let mut model = view.model().clone();
            model.warnings = WarningsPanel::Rows {
                notice: None,
                rows: Vec::new(),
                total: 0,
                loading: false,
            };
            view.set_model(model, cx);
        });
        let (button, modifiers) = (MouseButton::Left, Modifiers::default());
        let events = [
            PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }),
            PlatformInput::MouseDown(MouseDownEvent {
                button,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            PlatformInput::MouseUp(MouseUpEvent {
                button,
                position,
                modifiers,
                click_count: 1,
            }),
        ];
        for event in events {
            window.dispatch_event(event, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        dashboard(cx, &t).is_some(),
        "the removed row opened nothing"
    );
    assert!(t.list(cx).is_none());
}

// A newer event lands above the focused row: Enter still opens the row that had focus.
#[gpui_kit::test]
async fn keyboard_focus_stays_on_its_warning_when_a_newer_one_arrives(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::test::TestWindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let server = alpha_server(cx, &t);
    let older = warning_on("web-0", "event-web-0", server.clone());
    let newer = warning_on("web-1", "event-web-1", server);
    show_warnings(cx, &view, vec![older.clone()]);
    view.update(cx, |view, _| {
        view.set_object_read_for_test(object_with_uid("web-0", "uid-web-0"));
    });
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.press(cx, "down");
    show_warnings(cx, &view, vec![newer, older]);
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.press(cx, "enter");
    assert!(dashboard(cx, &t).is_none(), "the overview gave way");
    t.feed_list(cx, pods(&[("demo", "web-0", 0), ("demo", "web-1", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web-0"));
}

#[gpui_kit::test]
async fn a_saved_kind_missing_from_partial_discovery_is_restored_on_retry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.workspace.update(cx, |ws, _| {
        ws.save_last_view_for_test("kind-alpha", "widgets.example.com");
    });
    connect_alpha_undiscovered(cx, &t).await;
    feed_discovery(cx, &t, Some(incomplete_without_widgets()), None);
    assert!(dashboard(cx, &t).is_none(), "the saved kind may still come");
    feed_discovery(cx, &t, Some(discovery(standard_sections())), None);
    assert!(dashboard(cx, &t).is_none());
    let list = t.list(cx).expect("the saved kind is restored");
    let kind = list.read_with(cx, |list, _| list.kind().as_str().to_owned());
    assert_eq!(kind, "widgets.example.com");
}

#[gpui_kit::test]
async fn a_saved_kind_the_cluster_no_longer_serves_opens_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.workspace.update(cx, |ws, _| {
        ws.save_last_view_for_test("kind-alpha", "gadgets.example.com");
    });
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    assert!(
        dashboard(cx, &t).is_some(),
        "complete discovery rules it out"
    );
}

#[gpui_kit::test]
async fn failing_discovery_opens_the_overview_when_nothing_is_pending(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    connect_alpha_undiscovered(cx, &t).await;
    feed_discovery(cx, &t, None, Some("discovery failed"));
    assert!(dashboard(cx, &t).is_some(), "no kinds to pick from");
}

#[gpui_kit::test]
async fn failing_discovery_keeps_a_saved_kind_pending(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.workspace.update(cx, |ws, _| {
        ws.save_last_view_for_test("kind-alpha", "widgets.example.com");
    });
    connect_alpha_undiscovered(cx, &t).await;
    feed_discovery(cx, &t, None, Some("discovery failed"));
    assert!(
        dashboard(cx, &t).is_none(),
        "the saved kind is still wanted"
    );
    feed_discovery(cx, &t, Some(discovery(standard_sections())), None);
    assert!(t.list(cx).is_some(), "restored once discovery works");
}

#[gpui_kit::test]
async fn connecting_from_the_sidebar_keeps_its_focus(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let sidebar = t
        .workspace
        .read_with(cx, |ws, _| ws.sidebar_focus_for_test());
    let focus = sidebar.clone();
    cx.update_window(t.window, move |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_some());
    cx.update_window(t.window, |_, window, _| {
        assert!(sidebar.is_focused(window), "Down still moves the sidebar");
    })
    .unwrap();
}

#[gpui_kit::test]
async fn opening_the_overview_focuses_the_panel_not_a_link(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::Focusable as _;
    use gpui_kit::test::TestWindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    // A warning row makes the overview hold a link, so the check below tells the two apart.
    let server = alpha_server(cx, &t);
    show_warning_row(cx, &view, server);
    cx.run_until_parked();
    let overview = view.read_with(cx, |view, cx| view.focus_handle(cx));
    cx.update_window(t.window, move |_, window, cx| {
        window.render_frame(cx);
        assert!(overview.is_focused(window), "the overview itself has focus");
        let on_link = window.focused(cx).is_some_and(|h| h != overview);
        assert!(!on_link, "no link has focus");
    })
    .unwrap();
}

#[gpui_kit::test]
async fn tab_reaches_the_overview_and_a_lost_focus_returns_to_it(cx: &mut TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::Focusable as _;
    use gpui_kit::test::TestWindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    let overview = view.read_with(cx, |view, cx| view.focus_handle(cx));
    let sidebar = t
        .workspace
        .read_with(cx, |ws, _| ws.sidebar_focus_for_test());
    let focus = sidebar.clone();
    cx.update_window(t.window, move |_, window, cx| {
        window.render_frame(cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    // Sidebar, its filter, its buttons, navigation, then the overview.
    for _ in 0..12 {
        t.press(cx, "tab");
        if cx
            .update_window(t.window, |_, window, _| overview.is_focused(window))
            .unwrap()
        {
            break;
        }
    }
    let held = overview.clone();
    cx.update_window(t.window, move |_, window, _| {
        assert!(held.is_focused(window), "Tab reaches the overview");
    })
    .unwrap();
    cx.update_window(t.window, |_, window, cx| {
        window.blur(cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(t.window, move |_, window, _| {
        assert!(overview.is_focused(window), "recovery returns to it");
    })
    .unwrap();
}

#[gpui_kit::test]
async fn a_cluster_switch_closes_the_overview_and_its_values(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open(cx, &t).await;
    show_failing_pods(cx, &view, &[("demo", "web-0", "uid-web-0")]);
    t.activate(cx, "kind-beta").await;
    cx.run_until_parked();
    assert!(
        dashboard(cx, &t).is_none(),
        "the old cluster's overview closed"
    );
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    assert!(!nav.read_with(cx, |nav, _| nav.overview_open()));
}

/// An alert center the workspace listens to, with its click answered by hand.
fn alert_center(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> Entity<super::alert_center::AlertCenter> {
    use super::alert_center::{AlertCenter, Alerts};
    use crate::notifications::FreedesktopSender;

    let model = t.model.clone();
    cx.update(|cx| {
        let center = cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx));
        cx.set_global(Alerts(center.clone()));
        center
    })
}

/// Asks the workspace to open `goal` for `kind-alpha`, as an answered alert click does.
fn want_goal(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    center: &Entity<super::alert_center::AlertCenter>,
    goal: super::alert_center::AlertGoal,
) {
    let generation = t.model.read_with(cx, |model, _| {
        model.active_cluster().expect("alpha is active").generation
    });
    center.update(cx, |center, _| center.want("kind-alpha", generation, goal));
    t.model.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

fn pod_goal(name: &str) -> super::alert_center::AlertGoal {
    use super::alert_center::{AlertGoal, AlertObject};
    AlertGoal::Object(AlertObject {
        kind: "pods".into(),
        namespace: Some("demo".into()),
        name: name.into(),
    })
}

// An alert about a pod opens the pod's list with the pod selected and its detail shown, where
// Logs and Shell are one click away.
#[gpui_kit::test]
async fn an_alert_for_a_pod_opens_its_detail(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open(cx, &t).await;
    let center = alert_center(cx, &t);
    want_goal(cx, &t, &center, pod_goal("web"));
    assert!(
        dashboard(cx, &t).is_none(),
        "the object replaced the overview"
    );
    t.feed_list(cx, pods(&[("demo", "api", 0), ("demo", "web", 7)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    assert!(t.detail(cx).is_some());
    assert!(center.read_with(cx, |center, _| center.wanted_overview().is_none()));
    // Once its detail shows, nothing follows the alert any more.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(center.read_with(cx, |center, _| center.following().is_none()));
}

// An alert for an object that is gone says so and shows the cluster's overview.
#[gpui_kit::test]
async fn an_alert_for_a_gone_object_says_so_and_shows_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open(cx, &t).await;
    let center = alert_center(cx, &t);
    want_goal(cx, &t, &center, pod_goal("web"));
    t.feed_list(cx, pods(&[("demo", "api", 0)])).await;
    assert_eq!(t.selected(cx), None);
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let said = t
        .model
        .read_with(cx, |model, _| model.last_error.clone())
        .expect("the alert says what happened");
    assert!(said.contains("web no longer exists in demo."), "{said}");
    assert!(dashboard(cx, &t).is_some(), "it falls back to the overview");
    assert!(center.read_with(cx, |center, _| center.following().is_none()));
}

// A person who moved on while the object was awaited is not taken back.
#[gpui_kit::test]
async fn an_alert_does_not_pull_back_a_person_who_moved_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open(cx, &t).await;
    let center = alert_center(cx, &t);
    want_goal(cx, &t, &center, pod_goal("web"));
    t.feed_list(cx, pods(&[("demo", "api", 0)])).await;
    // Before the next check, the person opens the overview themselves.
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(center.read_with(cx, |center, _| center.following().is_none()));
    assert!(
        t.model
            .read_with(cx, |model, _| model.last_error.clone())
            .is_none_or(|said| !said.contains("no longer exists"))
    );
}

// An alert about many clusters opens Home and selects none of them.
#[gpui_kit::test]
async fn a_fleet_alert_opens_home_without_selecting_a_cluster(cx: &mut TestAppContext) {
    use super::alert_center::AlertGoal;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open(cx, &t).await;
    let center = alert_center(cx, &t);
    want_goal(cx, &t, &center, AlertGoal::Fleet);
    assert!(t.workspace.read_with(cx, |ws, cx| ws.home_shown(cx)));
    assert!(center.read_with(cx, |center, _| center.wanted_overview().is_none()));
}

// An alert whose object never opens is given up after a while: the open it held is dropped, so
// nothing opens later on its own, and the person is told.
#[gpui_kit::test]
async fn an_alert_whose_object_never_opens_is_given_up(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open(cx, &t).await;
    let center = alert_center(cx, &t);
    // The kind is served but its list is never fed: the object cannot be proven either way.
    want_goal(
        cx,
        &t,
        &center,
        super::alert_center::AlertGoal::Object(super::alert_center::AlertObject {
            kind: "widgets.example.com".into(),
            namespace: Some("demo".into()),
            name: "w".into(),
        }),
    );
    for _ in 0..50 {
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
    }
    assert!(center.read_with(cx, |center, _| center.following().is_none()));
    assert!(
        !t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
    );
    let said = t.model.read_with(cx, |model, _| model.last_error.clone());
    assert!(said.is_some_and(|said| said.contains("did not open in time")));
}

#[gpui_kit::test]
async fn chosen_history_range_survives_reopening_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let first = open(cx, &t).await;
    assert_eq!(
        first.read_with(cx, |view, _| view.history_range()),
        HistoryRange::OneHour
    );

    t.dispatch(cx, "dashboard::SetHistoryRange", json!({"range": "24h"}))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        first.read_with(cx, |view, _| view.history_range()),
        HistoryRange::OneDay
    );

    // Leave the overview for a list, dropping the view, then come back.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    cx.run_until_parked();
    assert!(dashboard(cx, &t).is_none());

    t.dispatch(cx, OPEN, Value::Null).unwrap();
    cx.run_until_parked();
    let reopened = dashboard(cx, &t).expect("the overview is open again");
    assert_eq!(
        reopened.read_with(cx, |view, _| view.history_range()),
        HistoryRange::OneDay
    );
}

// A pod with two crash-looping containers has two problems and is one object: the sidebar badge,
// the tile, the list it opens, the Pods nav badge and the card's ordering count it once (#1263).
#[test]
fn a_pod_with_two_crash_looping_containers_counts_once_everywhere() {
    use super::clusters::sidebar_problem_counts;
    use super::dashboard::cluster_card::{self, ClusterRead};
    use super::list::problems::{ClusterProblems, nav_badges};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};

    let crash = |container: &str| Problem {
        id: ProblemId {
            cluster: Arc::from("kind-alpha"),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "demo".to_owned(),
                pod: "twin".to_owned(),
                pod_uid: Some("uid-twin".to_owned()),
                container: container.to_owned(),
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
    let problems = [crash("app"), crash("side")];
    let at = Timestamp::UNIX_EPOCH;
    let objects = tally(&problems, &mut ProblemSummariser::default(), at);
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-alpha".into();
    snapshot.problems = problems.into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.counts = *objects.counts();
    snapshot.objects = Arc::new(objects);

    let sidebar = sidebar_problem_counts(snapshot).expect("a badge");
    assert_eq!((sidebar.critical, sidebar.count()), (1, 1), "sidebar");
    assert_eq!(
        snapshot.counts.get(ProblemCategory::FailingPods),
        Some(1),
        "tile"
    );
    let lists = lists_of(
        &snapshot.objects,
        CountedObjects::default(),
        CountedObjects::default(),
    );
    assert_eq!(
        lists[&ProblemCategory::FailingPods][0].filter.objects,
        Arc::new(counted(&[("demo", "twin", "uid-twin")])),
        "the tile's list"
    );
    let nav = nav_badges(&[ClusterProblems::read(Some(snapshot))], &[]);
    assert_eq!(nav[&flint_core::KindId::pods()].text, "1", "nav badge");

    let card = cluster_card::card(
        ClusterRead {
            definition: 0,
            fingerprint: 0,
            cluster: "kind-alpha".into(),
            shown: "kind-alpha".into(),
            tag: None,
            blocked: None,
            telemetry: Some(telemetry),
            server: "https://alpha".to_owned(),
            thresholds: Default::default(),
        },
        at,
    );
    assert_eq!(card.problem_count(), 1, "the card's ordering");
    assert_eq!(
        card.counts.get(ProblemCategory::FailingPods),
        Some(1),
        "card tile"
    );
}

#[test]
fn a_short_deployment_shows_while_daemonsets_cannot_be_read() {
    use super::clusters::sidebar_problem_counts;
    use super::dashboard::cluster_card::{self, ClusterRead, WORRY_WARNING};
    use super::home_sets::{MemberState, rank};
    use flint_core::cluster_sets::ClusterSet;
    use flint_core::keep_watching::KeepWatching;
    use flint_core::settings::ClusterPin;
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck, WatchedKind};

    let start = Timestamp::UNIX_EPOCH;
    let later = start + WORKLOAD_HOLD_DOWN;
    let problems = [short(WorkloadKind::Deployment, "web")];
    let mut summariser = ProblemSummariser::default();
    let pass = |summariser: &mut ProblemSummariser, at| {
        summariser.tally(
            &ProblemSnapshot {
                problems: &problems,
                unchecked: &[ProblemCategory::ShortWorkloads],
                warning_events: 0,
                pending_claims: 0,
            },
            at,
        )
    };
    pass(&mut summariser, start);
    let objects = pass(&mut summariser, later);
    // The tile can't say how many workloads are short, but the Deployment is known.
    assert_eq!(objects.counts().get(ProblemCategory::ShortWorkloads), None);

    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Partial, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-alpha".into();
    snapshot.problems = problems.clone().into();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.kinds[WatchedKind::DaemonSets as usize].1 = KindCheck::TooLarge;
    snapshot.unchecked = vec![ProblemKind::WorkloadShort];
    snapshot.counts = *objects.counts();
    snapshot.objects = Arc::new(objects);

    let sidebar = sidebar_problem_counts(snapshot).expect("a badge");
    assert_eq!((sidebar.count(), sidebar.incomplete), (1, true), "sidebar");
    assert_eq!(sidebar.text(), "1+");
    assert_eq!(
        sidebar.details(),
        "1 problem, 0 critical\nSome checks couldn't run, so there may be more"
    );

    let card = cluster_card::card(
        ClusterRead {
            definition: 0,
            fingerprint: 0,
            cluster: "kind-alpha".into(),
            shown: "kind-alpha".into(),
            tag: None,
            blocked: None,
            telemetry: Some(telemetry),
            server: "https://alpha".to_owned(),
            thresholds: Default::default(),
        },
        later,
    );
    assert_eq!(card.problem_count(), 1, "the card's count");
    assert_eq!(card.worry(), WORRY_WARNING, "the card's ordering");

    let set = ClusterSet::new(
        "team",
        vec![
            ClusterPin::new("kind-alpha", "https://alpha"),
            ClusterPin::new("kind-beta", "https://beta"),
        ],
    )
    .unwrap();
    let sets = rank(&[set], |context| {
        if context == "kind-alpha" {
            MemberState::Watched {
                status: KeepWatching::Watching,
                unreachable: false,
                card: Some(&card),
            }
        } else {
            MemberState::NotWatched
        }
    });
    assert_eq!(sets[0].problems, 1, "the set's count");
    assert!(
        sets[0].line.contains("0 critical, 1 warning"),
        "the set's line: {}",
        sets[0].line
    );
}

// #1166: a view of one cluster follows that cluster's telemetry, so the others' changes don't
// wake it. Only what shows every cluster (Home and the sidebar, the alerts) follows them all.
// Each count is what the views open then hold.
#[gpui_kit::test]
async fn views_of_one_cluster_follow_only_its_telemetry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let followers = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        let (alpha, all) = core.telemetry_followers_for_tests("kind-alpha");
        (
            alpha,
            core.telemetry_followers_for_tests("kind-beta").0,
            all,
        )
    };
    let (none, _, all) = followers(cx);
    assert_eq!(none, 0, "nothing shows kind-alpha yet");

    // A connected cluster opens on its overview.
    t.connect_alpha(cx, standard_sections()).await;
    let first = dashboard(cx, &t).expect("the overview opened on connect");
    assert_eq!(followers(cx), (1, 0, all), "the overview");

    // Asked for again, it stays the same view, following once.
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let again = dashboard(cx, &t).expect("the overview");
    assert_eq!(first.entity_id(), again.entity_id());
    drop((first, again));
    assert_eq!(followers(cx), (1, 0, all), "one overview");

    // The pod list takes the overview's place, and follows for its usage column.
    t.open_pods(cx, &[("default", "web-0", 0)]).await;
    assert!(dashboard(cx, &t).is_none() && t.list(cx).is_some());
    assert_eq!(followers(cx), (1, 0, all), "the pod list");

    // The Helm tab opens in the dock, beside the list.
    t.dispatch(
        cx,
        "workspace::ShowHelmReleases",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    assert!(t.list(cx).is_some());
    assert_eq!(followers(cx), (2, 0, all), "the list and the Helm tab");
}

/// A telemetry read of kind-alpha with a crash loop of each pod, since so many seconds ago.
fn crash_loops(pods: &[(&str, i64)], now: Timestamp) -> ClusterTelemetry {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-alpha".into();
    snapshot.problems = pods
        .iter()
        .map(|&(pod, ago)| Problem {
            id: ProblemId {
                cluster: "kind-alpha".into(),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Container {
                    namespace: "demo".into(),
                    pod: pod.into(),
                    pod_uid: Some(format!("uid-{pod}")),
                    container: "app".into(),
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            detail: None,
            since: Some(now - jiff::SignedDuration::from_secs(ago)),
        })
        .collect();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.counts = *snapshot.objects.counts();
    telemetry
}

fn show_crash_loops(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DashboardView>,
    pods: &[(&str, i64)],
) -> Vec<String> {
    let now = Timestamp::now();
    let telemetry = crash_loops(pods, now);
    let summary = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .cloned()
            .expect("a cluster")
    });
    let (model, lists) = overview_for_test(&telemetry, &summary, now);
    view.update(cx, |view, cx| {
        let feed = FeedId::for_test("kind-alpha");
        view.set_running_feed_for_test(Some(feed.clone()));
        view.finish_read_for_test(Some(feed), model, lists, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| match &view.model().problems {
        ProblemsPanel::Rows { rows, .. } => rows.iter().map(ProblemRow::label).collect(),
        ProblemsPanel::Unknown => Vec::new(),
    })
}

// A problem's row keeps the focus as others rank above it, says how long ago it started, and has
// the menu its row on Home has.
#[gpui_kit::test]
async fn an_overview_problem_row_has_the_menu_and_keeps_its_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let labels = show_crash_loops(cx, &t, &view, &[("web-1", 190)]);
    assert!(labels[0].contains(", last exit 3m ago, on "), "{labels:?}");

    let row = view.read_with(cx, |view, _| view.actions().row_ids()[0].clone());
    let handle = view
        .read_with(cx, |view, _| view.actions().focus_of(&row))
        .expect("rows have handles");
    cx.update_window(t.window, |_, window, cx| window.focus(&handle, cx))
        .unwrap();
    cx.run_until_parked();

    let labels = show_crash_loops(cx, &t, &view, &[("web-1", 190), ("web-2", 5)]);
    assert!(labels[0].contains("demo/web-2"), "{labels:?}");
    let focused = cx
        .update_window(t.window, |_, window, _| handle.is_focused(window))
        .unwrap();
    assert!(focused, "focus stays on web-1");

    t.press(cx, "shift-f10");
    let owner = gpui_kit::ElementId::from(gpui_kit::SharedString::from(format!("row-menu-{row}")));
    assert!(
        t.find(cx, "popup-menu")
            .is_some_and(|popup| popup.path().contains(&owner)),
        "the row-menu key opens web-1's menu"
    );
    // Its label, then Open, then Logs.
    t.press(cx, "down");
    t.press(cx, "down");
    t.press(cx, "enter");
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.action_error(), None);
        let tabs = ws.dock_view().read(cx).log_views().count();
        assert_eq!(tabs, 1, "Logs ran: {row}");
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
    });
}

// A read carried over from an earlier feed keeps its rows and their menu, which says why its
// entries are off.
#[gpui_kit::test]
async fn a_carried_read_keeps_the_rows_and_refuses_their_actions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = open_held(cx, &t).await;
    let now = Timestamp::now();
    let mut telemetry = crash_loops(&[("web-1", 190)], now);
    telemetry.carried = true;
    let summary = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .cloned()
            .expect("a cluster")
    });
    let (model, lists) = overview_for_test(&telemetry, &summary, now);
    view.update(cx, |view, cx| {
        let feed = FeedId::for_test("kind-alpha");
        view.set_running_feed_for_test(Some(feed.clone()));
        view.finish_read_for_test(Some(feed), model, lists, cx);
    });
    cx.run_until_parked();
    let row = view.read_with(cx, |view, _| view.actions().row_ids()[0].clone());
    let refused = t
        .dispatch(cx, "home::ShowProblemRowMenu", json!({ "row": row }))
        .unwrap_err();
    assert!(
        refused.to_string().contains("reading this cluster again"),
        "{refused}"
    );
}
