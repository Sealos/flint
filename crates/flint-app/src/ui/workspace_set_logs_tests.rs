//! One workload's logs across clusters (#1345), from a problem row on Home: one tab, one bound
//! session per cluster, and a cluster that can't be read listed with why.

use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind,
};
use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
use flint_core::{ConnectionState, Event, ServerVersion};
use gpui_kit::{TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use super::ONE_CLUSTER;
use crate::ui::dock::DockTab;
use crate::ui::support_tests::{TestWorkspace, open_workspace, standard_sections};

fn watching(feed_up: bool) -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn connect_beta(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Connected(ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
}

/// Deployment `demo/web` short of replicas on `cluster`.
fn short_web(cluster: &str) -> ClusterTelemetry {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = cluster.into();
    snapshot.problems = vec![Problem {
        id: ProblemId {
            cluster: cluster.into(),
            kind: ProblemKind::WorkloadShort,
            subject: ProblemSubject::Workload {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: "web".into(),
                uid: Some(format!("uid-web-{cluster}")),
            },
        },
        owner: Some(ProblemOwner {
            group: "apps".into(),
            kind: "Deployment".into(),
            name: "web".into(),
        }),
        owner_known: true,
        affected: 0,
        reason: None,
        detail: None,
        since: None,
        configured_hold_down: None,
    }]
    .into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.counts = *snapshot.objects.counts();
    telemetry
}

/// `cluster`'s Home card showing `telemetry`, read on its connection now, or on another
/// definition of it (`moved`).
fn home_card(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
    telemetry: ClusterTelemetry,
    status: KeepWatching,
    moved: bool,
) -> crate::ui::home::HomeCard {
    let (server, definition, fingerprint) = t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary(cluster, cx).expect("a cluster");
        (
            summary.info.server.clone().expect("a server"),
            summary.definition,
            summary.fingerprint.expect("a whole-definition fingerprint"),
        )
    });
    let fingerprint = match moved {
        false => fingerprint,
        true => fingerprint.wrapping_add(1),
    };
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition,
                fingerprint,
                cluster: cluster.into(),
                shown: cluster.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server,
                thresholds: Default::default(),
            },
            status,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    card.card.feed = None;
    card
}

/// Home with `demo/web` short on open kind-alpha and on kept-watching kind-beta, beta's card
/// read on another definition when `beta_moved`. kind-alpha's row id.
async fn home_with_web_on_both(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    beta_moved: bool,
) -> (TestWorkspace, String) {
    let t = open_workspace(cx, dir).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1100.), px(1000.)));
    t.connect_alpha(cx, standard_sections()).await;
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test([("kind-beta".to_owned(), watching(true))].into());
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();
    let alpha = home_card(
        cx,
        &t,
        "kind-alpha",
        short_web("kind-alpha"),
        KeepWatching::Off,
        false,
    );
    let beta = home_card(
        cx,
        &t,
        "kind-beta",
        short_web("kind-beta"),
        KeepWatching::Watching,
        beta_moved,
    );
    t.workspace.update(cx, |ws, cx| {
        ws.show_home_cards_for_test(vec![alpha, beta], cx)
    });
    cx.run_until_parked();
    // Home draws the workload as one collapsed group; its clusters' rows are drawn once expanded.
    t.dispatch(
        cx,
        "home::ToggleProblemGroup",
        json!({ "row": "problem-group-WorkloadShort-Deployment-4:demo-web" }),
    )
    .unwrap();
    let row = t.workspace.read_with(cx, |ws, cx| {
        let problems = ws.home_problems(cx);
        let ids = problems.row_ids();
        assert_eq!(ids.len(), 2, "a row on each cluster");
        ids.into_iter()
            .find(|id| problems.row_target(id).unwrap().cluster == "kind-alpha")
            .expect("kind-alpha's row")
    });
    (t, row)
}

/// The merged log tabs open: their clusters, and each member's status.
fn set_log_tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(Vec<String>, Vec<String>)> {
    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        dock.tab_ids()
            .into_iter()
            .filter_map(|id| match dock.tab(id)? {
                DockTab::SetLogs(view) => {
                    let view = view.read(cx);
                    Some((
                        view.request().clusters.clone(),
                        view.member_lines().into_iter().map(|(_, s)| s).collect(),
                    ))
                }
                _ => None,
            })
            .collect()
    })
}

// The issue's check, at the workspace: a workload short on two clusters opens one tab reading
// both, each through its own connection, with the active cluster unchanged.
#[gpui_kit::test]
async fn a_grouped_row_opens_one_tab_on_every_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_web_on_both(cx, dir.path(), false).await;
    connect_beta(cx, &t);
    let entry = t
        .workspace
        .read_with(cx, |ws, cx| ws.across_entry(&row, cx))
        .expect("an entry");
    assert_eq!(entry.0, "Logs on all 2 clusters");
    assert_eq!(entry.1, Ok(()));
    t.dispatch(cx, "home::OpenProblemLogsAcross", json!({ "row": row }))
        .unwrap();
    let tabs = set_log_tabs(cx, &t);
    assert_eq!(tabs.len(), 1, "one tab");
    assert_eq!(tabs[0].0, ["kind-alpha", "kind-beta"]);
    for status in &tabs[0].1 {
        assert!(!status.starts_with("not read"), "{status}");
    }
    t.workspace.update(cx, |ws, cx| {
        assert_eq!(
            ws.shown_cluster(),
            Some("kind-alpha"),
            "the active cluster stays"
        );
        assert!(ws.home_shown(cx));
    });
}

// A cluster whose definition changed since its card was read is not read: it is listed with
// why, and the other cluster still is.
#[gpui_kit::test]
async fn a_changed_cluster_is_listed_and_not_read(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_web_on_both(cx, dir.path(), true).await;
    connect_beta(cx, &t);
    t.dispatch(cx, "home::OpenProblemLogsAcross", json!({ "row": row }))
        .unwrap();
    let tabs = set_log_tabs(cx, &t);
    assert_eq!(tabs.len(), 1);
    assert!(!tabs[0].1[0].starts_with("not read"), "{:?}", tabs[0].1);
    assert!(
        tabs[0].1[1].starts_with("not read") && tabs[0].1[1].contains("has changed"),
        "{:?}",
        tabs[0].1
    );
    // A tab with a cluster it does not read does not answer for the request: opening it again
    // tries every cluster again in a new tab.
    t.dispatch(cx, "home::OpenProblemLogsAcross", json!({ "row": row }))
        .unwrap();
    assert_eq!(set_log_tabs(cx, &t).len(), 2);
}

// A row whose workload has a problem on one cluster only has no merged entry, and a pod's row
// is not merged.
#[gpui_kit::test]
async fn a_row_on_one_cluster_has_nothing_to_merge(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();
    let alpha = home_card(
        cx,
        &t,
        "kind-alpha",
        short_web("kind-alpha"),
        KeepWatching::Off,
        false,
    );
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![alpha], cx));
    cx.run_until_parked();
    let row = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_problems(cx).row_ids()[0].clone());
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws.across_entry(&row, cx))
            .is_none()
    );
    let why = t
        .dispatch(cx, "home::OpenProblemLogsAcross", json!({ "row": row }))
        .expect_err("refused")
        .for_person();
    assert!(
        why.to_lowercase().contains(&ONE_CLUSTER.to_lowercase()),
        "{why}"
    );
    assert!(set_log_tabs(cx, &t).is_empty());
}

// Opened from either cluster's row, the tab has the same key and binding, so the second finds
// the first while its streams are live.
#[gpui_kit::test]
async fn either_clusters_row_names_the_same_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, alpha) = home_with_web_on_both(cx, dir.path(), false).await;
    connect_beta(cx, &t);
    let beta = t.workspace.read_with(cx, |ws, cx| {
        let ids = ws.home_problems(cx).row_ids();
        ids.into_iter().find(|id| *id != alpha).unwrap()
    });
    let mut opened = Vec::new();
    for row in [alpha, beta] {
        t.dispatch(cx, "home::OpenProblemLogsAcross", json!({ "row": row }))
            .unwrap();
        opened.push(t.workspace.read_with(cx, |ws, cx| {
            let dock = ws.dock.read(cx);
            // The sessions may have ended by now (this core connects to nothing), which opens
            // a new tab; its identity must be the same either way.
            let id = *dock.tab_ids().last().expect("a tab");
            let tab = dock.tab(id).expect("the tab");
            (
                tab.item(cx).tab_key(),
                dock.tab_cluster(id).expect("its cluster").0.clone(),
            )
        }));
    }
    assert_eq!(opened[0], opened[1]);
}
