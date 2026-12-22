//! View tests for the navigation in the main window: what discovery puts in it, opening kinds
//! from it, the failure states that offer a retry, and what a cluster switch does to it.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::settings::EMPTY_GROUPS_KEY;
use flint_core::{
    ClusterDiscovery, ConnectionState, Event, KindId, ObjectCount, RefusalCause, SyncState,
};
use gpui_kit::accesskit::{Node, Role};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Element as _, Entity, IntoElement as _, TestAppContext};
use serde_json::{Value, json};

use super::{NavEvent, NavPanel, NavRow};
use crate::ui::registry::ActionError;
use crate::ui::support_tests::{
    CURRENT_GENERATION, TestWorkspace, discovery, entry, objects, open_workspace, pods,
    standard_sections,
};

fn nav(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<NavPanel> {
    t.workspace.read_with(cx, |ws, _| ws.nav_view())
}

#[gpui_kit::test]
async fn the_overview_row_is_a_named_button(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let nav = nav(cx, &t);
    nav.read_with(cx, |nav, cx| {
        let row = nav.render_overview(cx.theme()).into_element();
        let mut node = Node::new(row.a11y_role().expect("a node in the accessibility tree"));
        row.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some("Overview"));
    });
}

#[gpui_kit::test]
async fn kind_buttons_name_their_watch_state_and_listing_restrictions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let nav = nav(cx, &t);
    let mut pods = entry("", "pods", "Pod", "Pods", true);
    for (state, listable, label) in [
        (SyncState::Synced, true, "Pods"),
        (SyncState::Loading, true, "Pods, loading"),
        (
            SyncState::Reconnecting { error: None },
            true,
            "Pods, reconnecting",
        ),
        (
            SyncState::Failed {
                error: "gone".into(),
                cause: Some(RefusalCause::NotFound),
            },
            true,
            "Pods, failed",
        ),
        (
            SyncState::Failed {
                error: "forbidden".into(),
                cause: Some(RefusalCause::Denied),
            },
            true,
            "Pods, cannot be listed",
        ),
        (SyncState::Idle, false, "Pods, cannot be listed"),
    ] {
        pods.listable = listable;
        nav.update(cx, |nav, cx| {
            nav.set_states(vec![(pods.id.clone(), state)], vec![], cx);
            let row = nav.render_entry(&pods, cx.theme(), false).into_element();
            let mut node = Node::new(row.a11y_role().expect("a kind button"));
            row.write_a11y_info(&mut node);
            assert_eq!(node.role(), Role::Button);
            assert_eq!(node.label(), Some(label));
        });
    }
}

fn nav_selected(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<KindId> {
    let nav = nav(cx, t);
    nav.read_with(cx, |nav, _| nav.selected.clone())
}

fn collapsed(cx: &mut TestAppContext, t: &TestWorkspace, section: &str) -> Option<bool> {
    let nav = nav(cx, t);
    nav.read_with(cx, |nav, _| nav.is_collapsed(section))
}

fn open_kind(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<KindId> {
    let list = t.list(cx)?;
    Some(list.read_with(cx, |l, _| l.kind().clone()))
}

fn count(objects: usize) -> ObjectCount {
    ObjectCount {
        objects,
        ..ObjectCount::default()
    }
}

#[gpui_kit::test]
async fn more_expands_in_place_and_remembers_the_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let mut sections = standard_sections();
    sections[0]
        .entries
        .push(entry("batch", "jobs", "Job", "Jobs", true));
    t.connect_alpha(cx, sections).await;
    let nav = nav(cx, &t);
    let pods = KindId::pods();
    let deployments = KindId::new("apps", "deployments");
    let jobs = KindId::new("batch", "jobs");
    nav.update(cx, |nav, cx| {
        assert!(nav.folding());
        nav.set_states(
            vec![
                (pods.clone(), SyncState::Synced),
                (deployments.clone(), SyncState::Synced),
                (jobs.clone(), SyncState::Synced),
            ],
            vec![(pods, count(1)), (deployments, count(0)), (jobs, count(0))],
            cx,
        );
    });
    assert!(t.find(cx, "nav-more-Workloads").is_some());
    assert_eq!(
        t.label(cx, "nav-more-Workloads").as_deref(),
        Some("2 empty")
    );
    assert_eq!(
        t.label(cx, "nav-more-Workloads-chevron").as_deref(),
        Some("collapsed")
    );
    assert!(t.find(cx, "nav-deployments.apps").is_none());
    assert!(t.find(cx, "nav-jobs.batch").is_none());

    let events = Rc::new(RefCell::new(Vec::new()));
    let seen = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&nav, move |_, event: &NavEvent, _| {
            seen.borrow_mut().push(event.clone());
        })
    });
    t.click(cx, "nav-more-Workloads");
    assert!(t.find(cx, "nav-deployments.apps").is_some());
    assert!(t.find(cx, "nav-jobs.batch").is_some());
    assert_eq!(
        t.label(cx, "nav-more-Workloads-chevron").as_deref(),
        Some("expanded")
    );
    assert_eq!(
        *events.borrow(),
        [NavEvent::MoreToggled {
            cluster: "kind-alpha".into(),
            expanded: ["Workloads".to_owned()].into(),
        }]
    );
    let state = nav.read_with(cx, |n, _| n.view_state().unwrap());
    let workloads = &state.sections[0];
    assert_eq!(
        (workloads.count, workloads.more, workloads.more_expanded),
        (1, 2, true)
    );
    t.click(cx, ("nav-section", 0usize));
    let state = nav.read_with(cx, |n, _| n.view_state().unwrap());
    assert!(state.sections[0].collapsed);
    assert_eq!(state.sections[0].count, 1);
    assert!(t.find(cx, "nav-more-Workloads").is_none());
    t.click(cx, ("nav-section", 0usize));
    assert!(t.find(cx, "nav-deployments.apps").is_some());
}

#[gpui_kit::test]
async fn single_empty_kind_shows_inline_without_more_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let nav = nav(cx, &t);
    let pods = KindId::pods();
    let deployments = KindId::new("apps", "deployments");
    nav.update(cx, |nav, cx| {
        nav.set_states(
            vec![
                (pods.clone(), SyncState::Synced),
                (deployments.clone(), SyncState::Synced),
            ],
            vec![(pods, count(1)), (deployments, count(0))],
            cx,
        );
    });
    assert!(t.find(cx, "nav-more-Workloads").is_none());
    assert!(t.find(cx, "nav-deployments.apps").is_some());
    let state = nav.read_with(cx, |n, _| n.view_state().unwrap());
    let workloads = &state.sections[0];
    assert_eq!(workloads.more, 0);
    let kinds: Vec<&str> = workloads.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["pods", "deployments.apps"]);
    // Shown inline, the empty kind is still drawn dimmed.
    let empty: Vec<bool> = workloads.entries.iter().map(|e| e.empty).collect();
    assert_eq!(empty, [false, true]);
}

#[gpui_kit::test]
async fn expanding_opens_empty_kinds_below_their_row_dimmed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let mut sections = standard_sections();
    sections[0].entries = vec![
        entry("", "pods", "Pod", "Pods", true),
        entry("apps", "deployments", "Deployment", "Deployments", true),
        entry(
            "",
            "replicationcontrollers",
            "ReplicationController",
            "Replication Controllers",
            true,
        ),
        entry("batch", "jobs", "Job", "Jobs", true),
        entry("batch", "cronjobs", "CronJob", "Cron Jobs", true),
    ];
    t.connect_alpha(cx, sections).await;
    let nav = nav(cx, &t);
    let pods = KindId::pods();
    let deployments = KindId::new("apps", "deployments");
    let rc = KindId::new("", "replicationcontrollers");
    let jobs = KindId::new("batch", "jobs");
    let cronjobs = KindId::new("batch", "cronjobs");
    nav.update(cx, |nav, cx| {
        nav.set_states(
            vec![
                (pods.clone(), SyncState::Synced),
                (deployments.clone(), SyncState::Synced),
                (rc.clone(), SyncState::Synced),
                (jobs.clone(), SyncState::Synced),
                (cronjobs.clone(), SyncState::Synced),
            ],
            vec![
                (pods.clone(), count(1)),
                (deployments.clone(), count(0)),
                (rc.clone(), count(0)),
                (jobs.clone(), count(0)),
                (cronjobs.clone(), count(1)),
            ],
            cx,
        );
    });

    let workload_kinds = |cx: &mut TestAppContext| -> Vec<String> {
        nav.read_with(cx, |n, _| {
            n.view_state().unwrap().sections[0]
                .entries
                .iter()
                .map(|e| e.kind.clone())
                .collect()
        })
    };
    let expected_all = [
        "pods",
        "cronjobs.batch",
        "deployments.apps",
        "replicationcontrollers",
        "jobs.batch",
    ];
    let empty_kinds = |cx: &mut TestAppContext| -> Vec<String> {
        nav.read_with(cx, |n, _| {
            n.view_state().unwrap().sections[0]
                .entries
                .iter()
                .filter(|e| e.empty)
                .map(|e| e.kind.clone())
                .collect()
        })
    };

    assert_eq!(workload_kinds(cx), ["pods", "cronjobs.batch"]);
    assert_eq!(
        t.label(cx, "nav-more-Workloads").as_deref(),
        Some("3 empty")
    );
    // The more row sits at the end of Workloads, after the last kind and before Network.
    let rows = nav.read_with(cx, |n, _| n.rows());
    assert_eq!(
        rows[..5],
        [
            NavRow::Section("Workloads".into()),
            NavRow::Kind(pods.clone()),
            NavRow::Kind(cronjobs.clone()),
            NavRow::More("Workloads".into()),
            NavRow::Section("Network".into()),
        ]
    );

    // Expanding keeps the more row in place and opens the empty kinds below it, dimmed, in
    // discovery order.
    t.click(cx, "nav-more-Workloads");
    assert_eq!(workload_kinds(cx), expected_all);
    assert_eq!(
        empty_kinds(cx),
        ["deployments.apps", "replicationcontrollers", "jobs.batch"]
    );
    let rows = nav.read_with(cx, |n, _| n.rows());
    assert_eq!(
        rows[..8],
        [
            NavRow::Section("Workloads".into()),
            NavRow::Kind(pods.clone()),
            NavRow::Kind(cronjobs.clone()),
            NavRow::More("Workloads".into()),
            NavRow::Kind(deployments.clone()),
            NavRow::Kind(rc.clone()),
            NavRow::Kind(jobs.clone()),
            NavRow::Section("Network".into()),
        ]
    );

    // Opening an empty kind under the expanded row keeps it there: nothing moves.
    nav.update(cx, |nav, cx| nav.set_selected(Some(rc.clone()), cx));
    assert_eq!(workload_kinds(cx), expected_all);
    assert_eq!(
        t.label(cx, "nav-more-Workloads").as_deref(),
        Some("3 empty")
    );
    let rows = nav.read_with(cx, |n, _| n.rows());
    assert_eq!(
        rows[3..6],
        [
            NavRow::More("Workloads".into()),
            NavRow::Kind(deployments.clone()),
            NavRow::Kind(rc.clone()),
        ]
    );

    // Collapsing with a hidden kind open shows it in its discovery place, still dimmed.
    t.click(cx, "nav-more-Workloads");
    assert_eq!(
        workload_kinds(cx),
        ["pods", "replicationcontrollers", "cronjobs.batch"]
    );
    assert_eq!(empty_kinds(cx), ["replicationcontrollers"]);
    assert_eq!(
        t.label(cx, "nav-more-Workloads").as_deref(),
        Some("2 empty")
    );

    // Expanding again puts the open empty kind back under the row with the others.
    t.click(cx, "nav-more-Workloads");
    assert_eq!(workload_kinds(cx), expected_all);
}

// covers UP-57: On view mode shows the full tree, and nothing is folded while folding is off.
#[gpui_kit::test]
async fn without_folding_the_navigation_shows_every_kind(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let nav = nav(cx, &t);
    let deployments = KindId::new("apps", "deployments");
    nav.update(cx, |nav, cx| {
        nav.set_folding(false, cx);
        nav.set_states(
            vec![(deployments.clone(), SyncState::Synced)],
            vec![(deployments, count(0))],
            cx,
        );
    });
    assert!(t.find(cx, "nav-deployments.apps").is_some());
    assert!(t.find(cx, "nav-more-Workloads").is_none());
    assert!(t.find(cx, "nav-empty-groups").is_none());
}

#[gpui_kit::test]
async fn empty_groups_expand_to_collapsed_headers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let nav = nav(cx, &t);
    let widgets = KindId::new("example.com", "widgets");
    nav.update(cx, |nav, cx| {
        nav.set_states(
            vec![(widgets.clone(), SyncState::Synced)],
            vec![(widgets, count(0))],
            cx,
        );
    });
    assert!(t.find(cx, "nav-empty-groups").is_some());
    assert_eq!(
        t.label(cx, "nav-empty-groups-chevron").as_deref(),
        Some("collapsed")
    );
    assert!(t.find(cx, ("nav-section", 4usize)).is_none());
    let state = nav.read_with(cx, |n, _| n.view_state().unwrap());
    assert_eq!(state.empty_groups, 1);
    assert!(!state.empty_groups_expanded);
    t.dispatch(
        cx,
        "workspace::ToggleNavSection",
        json!({"section": "", "more": true}),
    )
    .unwrap();
    assert_eq!(
        t.label(cx, "nav-empty-groups-chevron").as_deref(),
        Some("expanded")
    );
    assert!(t.find(cx, ("nav-section", 4usize)).is_some());
    let state = nav.read_with(cx, |n, _| n.view_state().unwrap());
    assert!(state.empty_groups_expanded);
    assert!(state.sections.last().unwrap().collapsed);
    t.click(cx, ("nav-section", 4usize));
    assert!(t.find(cx, "nav-widgets.example.com").is_some());
    assert!(t.find(cx, "nav-more-example.com").is_none());
    t.dispatch(
        cx,
        "workspace::ToggleNavSection",
        json!({"section": EMPTY_GROUPS_KEY, "more": true}),
    )
    .unwrap();
    assert!(t.find(cx, "nav-widgets.example.com").is_none());
}

#[gpui_kit::test]
async fn enter_toggles_more_and_the_cursor_follows_visible_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let mut sections = standard_sections();
    sections[0]
        .entries
        .push(entry("batch", "jobs", "Job", "Jobs", true));
    t.connect_alpha(cx, sections).await;
    let nav = nav(cx, &t);
    let deployments = KindId::new("apps", "deployments");
    let jobs = KindId::new("batch", "jobs");
    nav.update(cx, |nav, cx| {
        nav.set_states(
            vec![
                (deployments.clone(), SyncState::Synced),
                (jobs.clone(), SyncState::Synced),
            ],
            vec![(deployments.clone(), count(0)), (jobs.clone(), count(0))],
            cx,
        );
    });
    let focus = nav.read_with(cx, |n, _| n.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    t.press(cx, "down"); // Pods
    t.press(cx, "down"); // Workloads' more row
    assert_eq!(
        nav.read_with(cx, |n, _| n.cursor()),
        Some(NavRow::More("Workloads".into()))
    );
    t.press(cx, "enter");
    assert!(t.find(cx, "nav-deployments.apps").is_some());
    assert!(t.find(cx, "nav-jobs.batch").is_some());
    t.press(cx, "enter");
    assert!(t.find(cx, "nav-deployments.apps").is_none());
    assert!(t.find(cx, "nav-jobs.batch").is_none());

    // Only the count changes: one empty kind left is not worth a row, so it shows inline and the
    // cursor returns to a visible row.
    nav.update(cx, |nav, cx| {
        assert!(nav.set_states(
            vec![
                (deployments.clone(), SyncState::Synced),
                (jobs.clone(), SyncState::Synced),
            ],
            vec![(deployments, count(1)), (jobs, count(0))],
            cx,
        ));
    });
    assert_eq!(
        nav.read_with(cx, |n, _| n.cursor()),
        Some(NavRow::Section("Workloads".into()))
    );
    assert!(t.find(cx, "nav-more-Workloads").is_none());
    assert!(t.find(cx, "nav-deployments.apps").is_some());
    assert!(t.find(cx, "nav-jobs.batch").is_some());
}

// covers UP-03, UP-20, UP-22: the cluster shows "connecting", then "connected" with the server
// version. Discovery fills the navigation (Workloads open, the other sections and the custom
// resources collapsed, a CRD under its API group). A kind opens from the registry (a CRD by
// plural) or a click on its entry: its list opens with focus, it is marked in the navigation,
// and its section opens. Section headers toggle on click. Rows follow the watch.
#[gpui_kit::test]
async fn discovery_fills_the_navigation_and_kinds_open_from_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connecting)
    })
    .await;
    let state = t.description(cx, "cluster-kind-alpha").unwrap();
    assert!(state.contains("\nConnecting…\n"), "{state}");
    // Connecting, before discovery: nothing to open yet.
    assert!(!nav(cx, &t).read_with(cx, |n, _| n.has_sections()));
    assert!(matches!(
        t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"})),
        Err(ActionError::Rejected { .. })
    ));

    t.connect_alpha(cx, standard_sections()).await;
    let state = t.description(cx, "cluster-kind-alpha").unwrap();
    assert!(state.contains("Connected, Kubernetes v1.33.1"), "{state}");
    assert!(nav(cx, &t).read_with(cx, |n, _| n.has_sections()));
    assert_eq!(collapsed(cx, &t, "Workloads"), Some(false));
    assert_eq!(collapsed(cx, &t, "Network"), Some(true));
    assert_eq!(collapsed(cx, &t, "example.com"), Some(true));
    assert_eq!(nav_selected(cx, &t), None);

    // A custom resource, by plural without its group.
    t.open_kind(
        cx,
        "widgets",
        objects(
            KindId::new("example.com", "widgets"),
            &[("demo", "w1", 0)],
            SyncState::Synced,
            1,
        ),
    )
    .await;
    let widgets = KindId::new("example.com", "widgets");
    assert_eq!(open_kind(cx, &t), Some(widgets.clone()));
    assert_eq!(nav_selected(cx, &t), Some(widgets));
    assert_eq!(collapsed(cx, &t, "example.com"), Some(false));
    let list_focused = cx
        .update_window(t.window, |_, window, cx| {
            let list = t.workspace.read(cx).list_view().unwrap();
            list.read(cx).focus_handle().is_focused(window)
        })
        .unwrap();
    assert!(list_focused, "an opened list takes focus");

    // A click on an entry: Deployments.
    t.click(cx, "nav-deployments.apps");
    assert_eq!(open_kind(cx, &t), Some(KindId::new("apps", "deployments")));
    assert_eq!(
        nav_selected(cx, &t),
        Some(KindId::new("apps", "deployments"))
    );

    // Pods, then the watch adds a pod and removes another.
    t.open_kind(cx, "pods", pods(&[("demo", "api", 0), ("demo", "web", 0)]))
        .await;
    assert_eq!(nav_selected(cx, &t), Some(KindId::pods()));
    assert_eq!(t.row_count(cx), 2);
    t.feed_list(
        cx,
        objects(
            KindId::pods(),
            &[("demo", "api", 0), ("demo", "db", 0)],
            SyncState::Synced,
            2,
        ),
    )
    .await;
    assert!(t.find(cx, "row-uid-db").is_some());
    assert!(t.find(cx, "row-uid-web").is_none());

    // Section headers toggle on click (Network is the second), and by title.
    t.click(cx, ("nav-section", 1usize));
    assert_eq!(collapsed(cx, &t, "Network"), Some(false));
    t.dispatch(
        cx,
        "workspace::ToggleNavSection",
        json!({"section": "network"}),
    )
    .unwrap();
    assert_eq!(collapsed(cx, &t, "Network"), Some(true));
    // Unknown kinds are refused.
    assert!(matches!(
        t.dispatch(cx, "workspace::OpenView", json!({"kind": "gadgets"})),
        Err(ActionError::Rejected { .. })
    ));
}

/// Waits until kind-beta has started connecting `attempts` times, that attempt has failed, and the
/// main area's Retry button is drawn again.
async fn retried(cx: &mut TestAppContext, t: &TestWorkspace, attempts: usize) {
    t.wait_for_attempts(cx, "kind-beta", attempts).await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.wait_for_element(cx, "connection-retry").await;
}

// covers UP-04: a connection that fails says so in the main area with a Retry button (once:
// the navigation has none), and Retry Connection is offered (it is not while connecting). A
// failed discovery offers a Retry in the navigation.
#[gpui_kit::test]
async fn failures_offer_a_retry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-alpha").await;
    assert!(!t.available(cx).contains(&"workspace::RetryConnection"));
    assert!(t.find(cx, "nav-retry").is_none());

    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.wait_for_element(cx, "connection-retry").await;
    assert!(t.find(cx, "nav-retry").is_none());
    assert!(nav(cx, &t).read_with(cx, |n, _| n.connection_failed));
    assert!(t.available(cx).contains(&"workspace::RetryConnection"));
    // Each Retry connects again, and this server refuses again. While that attempt runs the
    // cluster is "connecting" and no Retry button is drawn, so each step waits for the attempt
    // to start, then for it to fail and the button to be back.
    let attempts = t.connection_attempts("kind-beta");
    t.click(cx, "connection-retry");
    retried(cx, &t, attempts + 1).await;
    t.dispatch(cx, "workspace::RetryConnection", Value::Null)
        .unwrap();
    retried(cx, &t, attempts + 2).await;

    // Back on kind-alpha, connected, a discovery that failed with nothing to show: the navigation's
    // Retry connects (and discovers) again.
    t.activate(cx, "kind-alpha").await;
    assert!(t.find(cx, "nav-retry").is_none());
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connecting)
    })
    .await;
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-alpha".into(),
            state: ConnectionState::Connected(flint_core::ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: None,
            error: Some("the server could not find the requested resource".into()),
        },
    );
    t.wait_for_element(cx, "nav-retry").await;
    assert!(t.available(cx).contains(&"workspace::RetryConnection"));
    assert!(!nav(cx, &t).read_with(cx, |n, _| n.has_sections()));
    let attempts = t.connection_attempts("kind-alpha");
    t.click(cx, "nav-retry");
    t.wait_for_attempts(cx, "kind-alpha", attempts + 1).await;
}

// covers UP-24: switching clusters closes the old cluster's list and detail pane, and the old
// list is released (with it, its subscription to the old cluster). Switching back opens the
// kind that was open, as a new list that loads fresh data rather than showing the old rows.
#[gpui_kit::test]
async fn switching_clusters_closes_views_and_reopens_the_last_kind(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(cx, "pods", pods(&[("demo", "api", 0)])).await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert!(t.detail(cx).is_some());
    let old = t.list(cx).unwrap().downgrade();
    let old_id = old.entity_id();

    t.activate(cx, "kind-beta").await;
    assert!(t.list(cx).is_none());
    assert!(t.detail(cx).is_none());
    assert_eq!(nav_selected(cx, &t), None);
    assert!(t.find(cx, "row-uid-api").is_none());
    cx.run_until_parked();
    assert!(old.upgrade().is_none(), "the old list is released");

    t.connect_alpha(cx, standard_sections()).await;
    assert_eq!(open_kind(cx, &t), Some(KindId::pods()));
    assert_ne!(t.list(cx).unwrap().entity_id(), old_id, "a new list");
    assert_eq!(nav_selected(cx, &t), Some(KindId::pods()));
    assert!(t.detail(cx).is_none());
    assert_eq!(t.selected(cx), None);
    assert!(t.find(cx, "row-uid-api").is_none(), "no stale rows");
}

// The open sections remembered for a context go when the context leaves the kubeconfig, so
// contexts that come and go do not pile up navigation prefs (#143).
#[gpui_kit::test]
async fn stale_nav_prefs_go_with_their_context(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-alpha").await;
    t.connect_alpha(cx, standard_sections()).await;
    t.click(cx, ("nav-section", 1usize));
    assert_eq!(collapsed(cx, &t, "Network"), Some(false));
    let remembered =
        |cx: &mut TestAppContext| nav(cx, &t).read_with(cx, |n, _| n.remembered_clusters());
    assert_eq!(remembered(cx), 1);

    let snapshot = t.model.read_with(cx, |m, _| flint_core::ClustersSnapshot {
        clusters: m
            .clusters
            .iter()
            .filter(|c| c.info.name != "kind-alpha")
            .cloned()
            .collect(),
        ..Default::default()
    });
    t.feed(cx, Event::ClustersChanged(std::sync::Arc::new(snapshot)));
    assert_eq!(
        remembered(cx),
        0,
        "the removed context's sections are forgotten"
    );
}

fn discover(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
    found: Option<ClusterDiscovery>,
    error: Option<&str>,
) {
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: cluster.into(),
            generation: CURRENT_GENERATION,
            discovery: found.map(Arc::new),
            error: error.map(str::to_owned),
        },
    );
}

/// [`standard_sections`] after the `example.com` CRDs were uninstalled.
fn without_widgets() -> ClusterDiscovery {
    let mut sections = standard_sections();
    sections.retain(|s| s.title != "example.com");
    discovery(sections)
}

/// Connects `kind-alpha` and toggles its Network and `example.com` sections.
async fn toggled_sections(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.connect_alpha(cx, standard_sections()).await;
    for section in ["Network", "example.com"] {
        t.dispatch(
            cx,
            "workspace::ToggleNavSection",
            json!({"section": section}),
        )
        .unwrap();
    }
    assert_eq!(sections_of_alpha(cx, t), ["Network", "example.com"]);
}

fn sections_of_alpha(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    nav(cx, t).read_with(cx, |n, _| {
        let titles = n.remembered_sections("kind-alpha");
        titles.into_iter().map(str::to_owned).collect()
    })
}

// A section discovery no longer reports takes its remembered toggle with it, but only once the
// discovery is whole: not while it is failed, lost or partial (#143).
#[gpui_kit::test]
async fn stale_section_prefs_go_with_their_api_group(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    toggled_sections(cx, &t).await;
    let both = ["Network", "example.com"];

    discover(cx, &t, "kind-alpha", None, Some("discovery failed"));
    assert_eq!(sections_of_alpha(cx, &t), both, "failed");
    discover(cx, &t, "kind-alpha", Some(without_widgets()), Some("stale"));
    assert_eq!(sections_of_alpha(cx, &t), both, "with an error");
    let mut partial = without_widgets();
    partial.incomplete_groups = vec!["example.com".into()];
    discover(cx, &t, "kind-alpha", Some(partial), None);
    assert_eq!(sections_of_alpha(cx, &t), both, "partial");

    discover(cx, &t, "kind-alpha", Some(without_widgets()), None);
    assert_eq!(sections_of_alpha(cx, &t), ["Network"]);
    discover(
        cx,
        &t,
        "kind-alpha",
        Some(discovery(standard_sections())),
        None,
    );
    assert_eq!(
        collapsed(cx, &t, "example.com"),
        Some(true),
        "back at its default"
    );
    assert_eq!(collapsed(cx, &t, "Network"), Some(false));
}

/// Opens a set of `kind-alpha` and `kind-beta` in the navigation, and closes it again.
fn share_a_set(cx: &mut TestAppContext, t: &TestWorkspace) {
    use crate::ui::set_kinds::MemberKinds;
    let member = |name: &str| MemberKinds {
        cluster: name.into(),
        shown: name.into(),
        discovery: Some(Arc::new(discovery(standard_sections()))),
        complete: true,
        signed_out: false,
        invalid: false,
    };
    nav(cx, t).update(cx, |nav, cx| {
        nav.set_cluster_set(
            Some(vec![member("kind-alpha"), member("kind-beta")]),
            None,
            cx,
        );
        nav.set_cluster_set(None, None, cx);
    });
}

// A set keeps its members' sections under one name, so a section a peer may serve stays: also
// while the peer has no discovery (its connection started over) or could not tell.
#[gpui_kit::test]
async fn a_set_peers_sections_are_remembered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    toggled_sections(cx, &t).await;
    share_a_set(cx, &t);
    let both = ["Network", "example.com"];

    discover(cx, &t, "kind-alpha", Some(without_widgets()), None);
    assert_eq!(sections_of_alpha(cx, &t), both, "no discovery of the peer");
    discover(
        cx,
        &t,
        "kind-beta",
        Some(discovery(standard_sections())),
        None,
    );
    assert_eq!(sections_of_alpha(cx, &t), both, "the peer serves it");
    discover(cx, &t, "kind-beta", None, Some("discovery failed"));
    assert_eq!(sections_of_alpha(cx, &t), both, "the peer failed");
    discover(cx, &t, "kind-beta", Some(without_widgets()), Some("stale"));
    assert_eq!(sections_of_alpha(cx, &t), both, "the peer's refresh failed");
    let mut partial = without_widgets();
    partial.incomplete_groups = vec!["example.com".into()];
    discover(cx, &t, "kind-beta", Some(partial), None);
    assert_eq!(sections_of_alpha(cx, &t), both, "the peer could not tell");
    discover(cx, &t, "kind-beta", Some(without_widgets()), None);
    assert_eq!(sections_of_alpha(cx, &t), ["Network"]);
}

// Clusters that never shared a set keep their toggles apart.
#[gpui_kit::test]
async fn another_clusters_sections_do_not_keep_a_toggle(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    toggled_sections(cx, &t).await;
    discover(
        cx,
        &t,
        "kind-beta",
        Some(discovery(standard_sections())),
        None,
    );
    discover(cx, &t, "kind-alpha", Some(without_widgets()), None);
    assert_eq!(sections_of_alpha(cx, &t), ["Network"]);
}

fn synced(kinds: &[&KindId]) -> Vec<(KindId, SyncState)> {
    kinds
        .iter()
        .map(|kind| ((*kind).clone(), SyncState::Synced))
        .collect()
}

fn entries_of(sections: &[flint_core::NavSection]) -> Vec<KindId> {
    sections
        .iter()
        .flat_map(|s| s.entries.iter().map(|e| e.id.clone()))
        .collect()
}

fn shown(nav: &Entity<NavPanel>, cx: &mut TestAppContext) -> crate::ui::view_state::NavState {
    nav.read_with(cx, |nav, _| nav.view_state().unwrap())
}

// covers UP-57: a discovery refresh (a CRD added) keeps what is known of the kinds that stayed;
// losing the discovery with the connection, or another cluster, starts over.
#[gpui_kit::test]
fn a_discovery_refresh_keeps_usage_but_a_new_connection_starts_over(cx: &mut TestAppContext) {
    use crate::ui::support_tests::section;
    let nav = cx.new(NavPanel::new);
    let mut base = standard_sections();
    base[0]
        .entries
        .push(entry("batch", "jobs", "Job", "Jobs", true));
    let first = std::sync::Arc::new(discovery(base.clone()));
    nav.update(cx, |nav, cx| {
        nav.set_cluster(Some("a".into()), Some(first.clone()), None, cx);
        nav.set_folding(true, cx);
    });
    let ids = entries_of(&base);
    let all: Vec<&KindId> = ids.iter().collect();
    let counts: Vec<_> = ids
        .iter()
        .map(|id| (id.clone(), count(usize::from(*id == KindId::pods()))))
        .collect();
    nav.update(cx, |nav, cx| nav.set_states(synced(&all), counts, cx));
    let workloads = |cx: &mut TestAppContext| {
        let state = shown(&nav, cx);
        (state.sections[0].entries.len(), state.sections[0].more)
    };
    assert_eq!(workloads(cx), (1, 2));

    // A CRD appears: a new discovery, with the same kinds beside it.
    let mut sections = base;
    sections.push(section(
        "gadgets.example.com",
        flint_core::SectionKind::ApiGroup,
        vec![entry(
            "gadgets.example.com",
            "gadgets",
            "Gadget",
            "Gadgets",
            true,
        )],
    ));
    let refreshed = std::sync::Arc::new(discovery(sections));
    nav.update(cx, |nav, cx| {
        nav.set_cluster(Some("a".into()), Some(refreshed.clone()), None, cx)
    });
    assert_eq!(workloads(cx), (1, 2), "empty workloads stay folded");

    // The connection is lost and comes back: nothing is known, so every kind shows.
    nav.update(cx, |nav, cx| {
        nav.set_cluster(Some("a".into()), None, None, cx)
    });
    nav.update(cx, |nav, cx| {
        nav.set_cluster(Some("a".into()), Some(refreshed), None, cx)
    });
    assert_eq!(workloads(cx), (3, 0));
}

#[gpui_kit::test]
fn a_denied_kind_stays_visible_and_is_not_counted_as_empty(cx: &mut TestAppContext) {
    let nav = cx.new(NavPanel::new);
    let mut base = standard_sections();
    base[0]
        .entries
        .push(entry("batch", "jobs", "Job", "Jobs", true));
    base[0]
        .entries
        .push(entry("batch", "cronjobs", "CronJob", "Cron Jobs", true));
    let found = Arc::new(discovery(base.clone()));
    nav.update(cx, |nav, cx| {
        nav.set_cluster(Some("a".into()), Some(found), None, cx);
        nav.set_folding(true, cx);
    });
    let pods = KindId::pods();
    let deployments = KindId::new("apps", "deployments");
    let ids = entries_of(&base);
    let states: Vec<_> = ids
        .iter()
        .map(|id| {
            let state = if *id == deployments {
                SyncState::Failed {
                    error: "forbidden".into(),
                    cause: Some(RefusalCause::Denied),
                }
            } else {
                SyncState::Synced
            };
            (id.clone(), state)
        })
        .collect();
    let counts: Vec<_> = ids
        .iter()
        .map(|id| (id.clone(), count(usize::from(*id == pods))))
        .collect();
    nav.update(cx, |nav, cx| nav.set_states(states, counts, cx));

    let state = shown(&nav, cx);
    let workloads = &state.sections[0];
    let kinds: Vec<&str> = workloads.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["pods", "deployments.apps"]);
    assert_eq!(workloads.entries[1].marker, Some("failed"));
    assert_eq!(workloads.more, 2);
}

// covers UP-57: in a cluster set a kind is in use if any member has an object, the set folds only
// while every member is in watch mode All, and the full tree shows otherwise.
#[gpui_kit::test]
fn a_cluster_set_folds_by_the_usage_of_all_its_members(cx: &mut TestAppContext) {
    use crate::ui::set_kinds::MemberKinds;
    use crate::ui::support_tests::discovery;
    let mut base = standard_sections();
    base[1].entries.push(entry(
        "networking.k8s.io",
        "ingresses",
        "Ingress",
        "Ingresses",
        true,
    ));
    let member = |name: &str| MemberKinds {
        cluster: name.into(),
        shown: name.into(),
        discovery: Some(std::sync::Arc::new(discovery(base.clone()))),
        complete: true,
        signed_out: false,
        invalid: false,
    };
    let nav = cx.new(NavPanel::new);
    nav.update(cx, |nav, cx| {
        nav.set_cluster_set(Some(vec![member("a"), member("b")]), None, cx);
        nav.set_folding(true, cx);
    });
    let ids = entries_of(&base);
    let all: Vec<&KindId> = ids.iter().collect();
    let counts = |used: &KindId| {
        ids.iter()
            .map(|id| (id.clone(), count(usize::from(id == used))))
            .collect::<Vec<_>>()
    };
    let pods = KindId::pods();
    let deployments = KindId::new("apps", "deployments");
    // Only one member has listed so far: the other's kinds are unknown, so nothing folds.
    nav.update(cx, |nav, cx| {
        nav.set_member_states("a", &synced(&all), &counts(&pods), cx)
    });
    let state = shown(&nav, cx);
    assert_eq!(state.sections[0].entries.len(), 2);
    assert_eq!(state.sections[0].more, 0);

    // The second lists with a Deployment: pods (on a) and deployments (on b) are both in use,
    // and Network, with nothing anywhere, folds.
    nav.update(cx, |nav, cx| {
        nav.set_member_states("b", &synced(&all), &counts(&deployments), cx)
    });
    let state = shown(&nav, cx);
    assert_eq!(state.sections[0].entries.len(), 2);
    assert_eq!(state.sections[0].more, 0);
    assert_eq!(state.sections[1].more, 2);
    assert_eq!(state.empty_groups, 1);

    // One member on On view: the set shows the full tree.
    nav.update(cx, |nav, cx| nav.set_folding(false, cx));
    let state = shown(&nav, cx);
    assert_eq!(state.sections[1].more, 0);
    assert_eq!(state.empty_groups, 0);
}

// covers UP-57: in a set a kind is denied only when no serving member can list it, whichever
// cluster is active, and the denial shows with no active cluster.
#[gpui_kit::test]
fn a_set_row_is_denied_only_when_no_serving_member_lists_it(cx: &mut TestAppContext) {
    use crate::ui::set_kinds::MemberKinds;
    use crate::ui::support_tests::discovery;
    use flint_core::RefusalCause;
    let member = |name: &str| MemberKinds {
        cluster: name.into(),
        shown: name.into(),
        discovery: Some(std::sync::Arc::new(discovery(standard_sections()))),
        complete: true,
        signed_out: false,
        invalid: false,
    };
    let nav = cx.new(NavPanel::new);
    nav.update(cx, |nav, cx| {
        nav.set_cluster_set(Some(vec![member("a"), member("b")]), None, cx);
        nav.set_folding(true, cx);
    });
    let pods = KindId::pods();
    let denied = || {
        vec![(
            pods.clone(),
            SyncState::Failed {
                error: "forbidden".into(),
                cause: Some(RefusalCause::Denied),
            },
        )]
    };
    let is_denied = |cx: &mut TestAppContext| nav.read_with(cx, |nav, _| nav.denied(&pods));
    // No active cluster: one member denied, the other lists.
    nav.update(cx, |nav, cx| {
        nav.set_member_states("a", &denied(), &[], cx);
        nav.set_member_states("b", &synced(&[&pods]), &[], cx);
    });
    assert!(!is_denied(cx));
    // The active member's denial alone does not dim it.
    nav.update(cx, |nav, cx| nav.set_states(denied(), vec![], cx));
    assert!(!is_denied(cx));
    // Every serving member denied: the row is denied, active cluster or not.
    nav.update(cx, |nav, cx| nav.set_member_states("b", &denied(), &[], cx));
    assert!(is_denied(cx));
    nav.update(cx, |nav, cx| nav.set_states(vec![], vec![], cx));
    assert!(is_denied(cx));
}

// covers UP-57: a member whose discovery refresh failed, but whose watch is live, keeps a
// denial on the other member from being set-wide; a refusal's reason shows with folding off.
#[gpui_kit::test]
fn a_live_watch_on_an_unconfirmed_member_and_the_unfolded_tree(cx: &mut TestAppContext) {
    use crate::ui::set_kinds::MemberKinds;
    use crate::ui::support_tests::discovery;
    use flint_core::RefusalCause;
    let member = |name: &str, complete: bool| MemberKinds {
        cluster: name.into(),
        shown: name.into(),
        discovery: Some(std::sync::Arc::new(discovery(standard_sections()))),
        complete,
        signed_out: false,
        invalid: false,
    };
    let nav = cx.new(NavPanel::new);
    nav.update(cx, |nav, cx| {
        nav.set_cluster_set(Some(vec![member("a", true), member("b", false)]), None, cx);
        nav.set_folding(true, cx);
    });
    let pods = KindId::pods();
    let denied = || {
        vec![(
            pods.clone(),
            SyncState::Failed {
                error: "forbidden".into(),
                cause: Some(RefusalCause::Denied),
            },
        )]
    };
    nav.update(cx, |nav, cx| {
        nav.set_member_states("a", &denied(), &[], cx);
        nav.set_member_states("b", &synced(&[&pods]), &[], cx);
    });
    assert!(!nav.read_with(cx, |nav, _| nav.denied(&pods)));
    // On view for one member: no folding, yet the reason is still the refusal's.
    nav.update(cx, |nav, cx| {
        nav.set_cluster_set(Some(vec![member("a", true), member("b", true)]), None, cx);
        nav.set_folding(false, cx);
        nav.set_member_states("a", &denied(), &[], cx);
        nav.set_member_states("b", &denied(), &[], cx);
        nav.set_states(denied(), vec![], cx);
    });
    let text = nav.read_with(cx, |nav, _| nav.state_text_of(&pods));
    assert!(text.starts_with("no access"), "{text}");
}

// covers UP-57: a collapsed header counts the kinds in use while folding, and every kind in On
// view.
#[gpui_kit::test]
fn a_collapsed_header_counts_the_kinds_in_use_only_while_folding(cx: &mut TestAppContext) {
    use crate::ui::support_tests::discovery;
    let nav = cx.new(NavPanel::new);
    nav.update(cx, |nav, cx| {
        nav.set_cluster(
            Some("a".into()),
            Some(std::sync::Arc::new(discovery(standard_sections()))),
            None,
            cx,
        );
        nav.set_folding(true, cx);
    });
    // Services lists empty: Network is collapsed by default and has nothing in use.
    let services = KindId::new("", "services");
    nav.update(cx, |nav, cx| {
        nav.set_states(synced(&[&services]), vec![(services.clone(), count(0))], cx)
    });
    let network = |cx: &mut TestAppContext| {
        let state = shown(&nav, cx);
        let section = state
            .sections
            .iter()
            .find(|s| s.title == "Network")
            .unwrap();
        (section.collapsed, section.count)
    };
    assert_eq!(network(cx), (true, 0));
    nav.update(cx, |nav, cx| nav.set_folding(false, cx));
    assert_eq!(network(cx), (true, 1));
}

// covers UP-57: switching the watch mode All -> On view -> All unfolds and folds again.
#[gpui_kit::test]
async fn switching_the_watch_mode_refreshes_the_folding(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let nav = nav(cx, &t);
    assert!(nav.read_with(cx, |n, _| n.folding()));
    t.dispatch(cx, "workspace::WatchOpenViewsOnly", json!(null))
        .unwrap();
    t.wait_for_label(cx, "watch-mode", "Live: on view").await;
    assert!(!nav.read_with(cx, |n, _| n.folding()));
    assert!(t.find(cx, "nav-more-Workloads").is_none());
    t.dispatch(cx, "workspace::WatchAllKinds", json!(null))
        .unwrap();
    t.wait_for_label(cx, "watch-mode", "Live: all kinds").await;
    assert!(nav.read_with(cx, |n, _| n.folding()));
}

// covers UP-150: the scrollbar thumb, in its own column beside the rows, follows a drag with the
// button held.
#[gpui_kit::test]
async fn dragging_the_scrollbar_thumb_scrolls_the_navigation(cx: &mut TestAppContext) {
    use gpui_kit::{Modifiers, MouseButton, VisualTestContext, point, px, size};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1200.), px(200.)));
    draw(cx, &t);
    let bounds = cx
        .update_window(t.window, |_, window, _| window.find("nav").bounds())
        .unwrap();
    let nav = nav(cx, &t);
    let offset = |cx: &mut TestAppContext| nav.read_with(cx, |n, _| f32::from(n.scroll.offset().y));
    let thumb = point(bounds.right() + px(8.), bounds.top() + px(24.));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut VisualTestContext)| {
        let mut vcx = VisualTestContext::from_window(t.window, cx);
        f(&mut vcx);
        drop(vcx);
        draw(cx, &t);
    };
    step(cx, &|v| {
        v.simulate_mouse_move(thumb, None, Modifiers::default())
    });
    step(cx, &|v| {
        v.simulate_mouse_down(thumb, MouseButton::Left, Modifiers::default())
    });
    assert_eq!(offset(cx), 0., "a press alone scrolls nothing");
    step(cx, &|v| {
        v.simulate_mouse_move(
            thumb + point(px(0.), px(40.)),
            MouseButton::Left,
            Modifiers::default(),
        )
    });
    assert!(
        offset(cx) < -1.,
        "the drag scrolled the list: {}",
        offset(cx)
    );
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

// #1411: problems found on `clusters`, as the navigation's badges are made from them. `blind`
// is a kind that could not be read.
fn problems_on(
    problems: Vec<flint_core::problems::Problem>,
    blind: Option<flint_core::telemetry::WatchedKind>,
) -> crate::ui::list::problems::ClusterProblems {
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.problems = problems.into();
    snapshot.unchecked.clear();
    for (kind, check) in &mut snapshot.kinds {
        *check = if Some(*kind) == blind {
            KindCheck::Failed(flint_core::telemetry::CheckFailure {
                cause: flint_core::telemetry::FailureCause::Forbidden,
                detail: flint_core::SafeErrorText::reduced("forbidden"),
            })
        } else {
            KindCheck::Current
        };
    }
    snapshot.recount_problems();
    // Every category read, so only `blind` is unchecked.
    snapshot.counts = flint_core::dashboard::ProblemSummariser::default().summarise(
        &flint_core::dashboard::ProblemSnapshot {
            problems: &snapshot.problems,
            unchecked: &[],
            warning_events: 0,
            pending_claims: 0,
        },
        snapshot.at,
    );
    crate::ui::list::problems::ClusterProblems::read(Some(snapshot))
}

/// The accessible name of `id` once the window is drawn again.
fn drawn(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    id: impl Into<gpui_kit::ElementId>,
) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.label(cx, id)
}

fn failing(
    kind: flint_core::problems::ProblemKind,
    subject: flint_core::problems::ProblemSubject,
) -> flint_core::problems::Problem {
    flint_core::problems::Problem {
        id: flint_core::problems::ProblemId {
            cluster: "kind-alpha".into(),
            kind,
            subject,
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 1,
        reason: None,
        since: None,
        detail: None,
    }
}

fn node_down(name: &str) -> flint_core::problems::Problem {
    failing(
        flint_core::problems::ProblemKind::NodeNotReady,
        flint_core::problems::ProblemSubject::Node {
            name: name.into(),
            uid: None,
        },
    )
}

fn store_down(name: &str) -> flint_core::problems::Problem {
    use flint_core::external_secrets::{EsKind, Subject};
    use flint_core::problems::{ExternalSecretsIssue, ProblemKind, ProblemSubject};
    failing(
        ProblemKind::ExternalSecrets(EsKind::SecretStore, ExternalSecretsIssue::StoreNotReady),
        ProblemSubject::ExternalSecrets(Subject {
            kind: EsKind::SecretStore,
            namespace: Some("default".into()),
            name: name.into(),
            uid: None,
        }),
    )
}

#[gpui_kit::test]
async fn a_collapsed_section_says_the_problems_of_the_kinds_inside_it(cx: &mut TestAppContext) {
    use crate::ui::list::problems::nav_badges;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let sections = standard_sections();
    t.connect_alpha(cx, sections.clone()).await;
    let nav = nav(cx, &t);
    assert_eq!(collapsed(cx, &t, "Cluster"), Some(true));
    let header = ("nav-section", 3_usize);
    // Nothing has read the cluster yet, which is not a clean section.
    assert_eq!(
        drawn(cx, &t, header).as_deref(),
        Some("Cluster, Problems cannot be checked: Nodes")
    );
    nav.update(cx, |nav, cx| {
        let healthy = problems_on(vec![], None);
        nav.set_problem_badges(nav_badges(&[healthy], &[]), cx);
    });
    assert_eq!(drawn(cx, &t, header).as_deref(), Some("Cluster"));

    nav.update(cx, |nav, cx| {
        let one = problems_on(vec![node_down("a")], None);
        nav.set_problem_badges(nav_badges(&[one], &[]), cx);
    });
    assert_eq!(
        drawn(cx, &t, "nav-section-problems-3").as_deref(),
        Some("1 problem: 1 Nodes")
    );
    assert_eq!(
        drawn(cx, &t, header).as_deref(),
        Some("Cluster, 1 problem: 1 Nodes")
    );
    // Open, its entries say it, not the header.
    nav.update(cx, |nav, cx| {
        nav.collapsed
            .entry("kind-alpha".into())
            .or_default()
            .open_titled("Cluster");
        cx.notify();
    });
    assert_eq!(drawn(cx, &t, header).as_deref(), Some("Cluster"));
    assert_eq!(drawn(cx, &t, "nav-section-problems-3"), None);
    nav.update(cx, |nav, cx| {
        nav.collapsed.clear();
        cx.notify();
    });

    // A set: the members' objects are summed, and an unread member is said.
    nav.update(cx, |nav, cx| {
        let members = [
            problems_on(vec![node_down("a")], None),
            problems_on(vec![node_down("b")], None),
            crate::ui::list::problems::ClusterProblems::unchecked(),
        ];
        nav.set_problem_badges(nav_badges(&members, &[]), cx);
    });
    assert_eq!(
        drawn(cx, &t, "nav-section-problems-3").as_deref(),
        Some("2 problems: 2 Nodes, some checks couldn't run (Nodes)")
    );

    // Nothing found and nothing readable is not a clean header.
    nav.update(cx, |nav, cx| {
        let unread = [crate::ui::list::problems::ClusterProblems::unchecked()];
        nav.set_problem_badges(nav_badges(&unread, &[]), cx);
    });
    assert_eq!(
        drawn(cx, &t, "nav-section-problems-3").as_deref(),
        Some("Problems cannot be checked: Nodes")
    );
}

#[gpui_kit::test]
async fn the_external_secrets_entry_counts_its_four_kinds_once(cx: &mut TestAppContext) {
    use crate::ui::list::problems::nav_badges;
    use flint_core::telemetry::WatchedKind;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let sections = vec![flint_core::NavSection {
        title: super::CONFIG_AND_STORAGE.into(),
        ..standard_sections()[2].clone()
    }];
    t.connect_alpha(cx, sections.clone()).await;
    let nav = nav(cx, &t);
    let show = |cx: &mut TestAppContext, problems, blind, open: bool| {
        let config = sections[0].clone();
        nav.update(cx, |nav, cx| {
            nav.external_secrets = true;
            if open {
                nav.collapsed
                    .entry("kind-alpha".into())
                    .or_default()
                    .open_titled(&config.title);
            }
            let read = [problems_on(problems, blind)];
            nav.set_problem_badges(nav_badges(&read, &[]), cx);
            cx.notify();
        });
    };

    show(cx, vec![store_down("vault")], None, false);
    assert_eq!(
        drawn(cx, &t, "nav-section-problems-0").as_deref(),
        Some("1 problem: 1 External Secrets")
    );
    show(cx, vec![store_down("vault")], None, true);
    assert_eq!(
        drawn(cx, &t, "nav-problems-external-secrets").as_deref(),
        Some("1 problem: 1 SecretStore")
    );

    show(cx, vec![], None, true);
    assert_eq!(drawn(cx, &t, "nav-problems-external-secrets"), None);
    t.wait_for_element(cx, "nav-external-secrets").await;

    show(cx, vec![], Some(WatchedKind::SecretStores), true);
    assert_eq!(
        drawn(cx, &t, "nav-problems-external-secrets").as_deref(),
        Some("No problems found, some checks couldn't run (SecretStore)")
    );
}

// Some kinds of a section read and clean, and the rest: `?` is only for none read. A kind still
// loading has not failed.
#[test]
fn a_section_is_unknown_only_when_none_of_its_kinds_could_be_checked() {
    use crate::ui::list::problems::{ProblemBadge, nav_badges};
    use flint_core::telemetry::WatchedKind;
    let nodes = KindId::new("", "nodes");
    let read = [problems_on(vec![], Some(WatchedKind::Nodes))];
    let failed = nav_badges(&read, &[]);
    let beside_clean =
        ProblemBadge::combined([("Nodes", failed.get(&nodes)), ("Pods", None)]).expect("partial");
    assert_eq!(beside_clean.text, "partial");
    let alone = ProblemBadge::combined([("Nodes", failed.get(&nodes))]).expect("unknown");
    assert_eq!(alone.text, "?");

    let mut telemetry = flint_core::telemetry::ClusterTelemetry::for_tests(
        flint_core::telemetry::Availability::Partial,
        Default::default(),
        false,
    );
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    for (kind, check) in &mut snapshot.kinds {
        if *kind != WatchedKind::Nodes {
            *check = flint_core::telemetry::KindCheck::Current;
        }
    }
    let loading = nav_badges(
        &[crate::ui::list::problems::ClusterProblems::read(Some(
            snapshot,
        ))],
        &[],
    );
    assert_eq!(
        ProblemBadge::combined([("Nodes", loading.get(&nodes)), ("Pods", None)]),
        None
    );
}

// All four External Secrets kinds are read, but a target Secret may not be: the entry keeps
// its mark, as that is not loading.
#[test]
fn an_external_secret_with_an_unread_target_is_not_taken_for_loading() {
    use crate::ui::list::problems::{ClusterProblems, ProblemBadge, nav_badges};
    use flint_core::external_secrets::{EsKind, Subject};
    let mut telemetry = flint_core::telemetry::ClusterTelemetry::for_tests(
        flint_core::telemetry::Availability::Checked,
        Default::default(),
        false,
    );
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    for (_, check) in &mut snapshot.kinds {
        *check = flint_core::telemetry::KindCheck::Current;
    }
    snapshot.counts = flint_core::dashboard::ProblemCounts::from_fn(|_| Some(0));
    snapshot.unverified = vec![flint_core::alerts::AlertKey::external_secret_target(
        &Subject {
            kind: EsKind::ExternalSecret,
            namespace: Some("default".into()),
            name: "pending".into(),
            uid: None,
        },
    )];
    let badges = nav_badges(&[ClusterProblems::read(Some(snapshot))], &[]);
    let id = EsKind::ExternalSecret.id();
    let entry =
        ProblemBadge::combined([("ExternalSecret", badges.get(&id)), ("SecretStore", None)]);
    assert_eq!(entry.map(|badge| badge.text), Some("partial".to_owned()));
}

// A kind that failed is not hidden by another that is still loading.
#[test]
fn a_failed_kind_shows_while_another_is_still_loading() {
    use crate::ui::list::problems::{ClusterProblems, ProblemBadge, nav_badges};
    use flint_core::telemetry::{KindCheck, WatchedKind};
    let mut telemetry = flint_core::telemetry::ClusterTelemetry::for_tests(
        flint_core::telemetry::Availability::Partial,
        Default::default(),
        false,
    );
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    for (kind, check) in &mut snapshot.kinds {
        *check = match kind {
            WatchedKind::Nodes => KindCheck::Failed(flint_core::telemetry::CheckFailure {
                cause: flint_core::telemetry::FailureCause::Forbidden,
                detail: flint_core::SafeErrorText::reduced("forbidden"),
            }),
            WatchedKind::Jobs => KindCheck::Starting,
            _ => KindCheck::Current,
        };
    }
    let badges = nav_badges(&[ClusterProblems::read(Some(snapshot))], &[]);
    let nodes = KindId::new("", "nodes");
    let section = ProblemBadge::combined([("Nodes", badges.get(&nodes)), ("Pods", None)]);
    assert_eq!(section.map(|badge| badge.text), Some("partial".to_owned()));
}
