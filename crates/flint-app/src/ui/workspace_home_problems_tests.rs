//! Opening a problem from a dashboard: which rows may open, and what ends a waiting click.

use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use super::{ProblemActivation, Reselect};
use crate::ui::clusters::PickedCluster;
use crate::ui::registry::{OpenCrossClusterProblem, OpenObject};
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace};

fn picked() -> PickedCluster {
    PickedCluster {
        name: "kind-alpha".into(),
        pin: flint_core::handle::ReadPin {
            definition: 7,
            server: Some("https://alpha.invalid".into()),
        },
        generation: 3,
        at: 0,
    }
}

#[test]
fn a_pick_is_asked_again_only_while_an_activation_is_out() {
    let mut state = ProblemActivation::default();
    state.activating(&picked());
    assert!(state.reselect.is_none());
    state.activations_out = 1;
    state.activating(&picked());
    let Reselect {
        cluster,
        pin,
        generation,
    } = state.reselect.expect("asked for again");
    assert_eq!((cluster.as_str(), generation), ("kind-alpha", 3));
    assert_eq!(pin, picked().pin);
}

#[test]
fn navigating_forgets_the_pick_and_keeps_counting_activations() {
    let mut state = ProblemActivation {
        activations_out: 2,
        adopt: true,
        ..Default::default()
    };
    state.activating(&picked());
    state.navigated();
    assert_eq!(state.epoch, 1);
    assert!(state.reselect.is_none() && state.opening_problem.is_none() && !state.adopt);
    // The answers are still to come.
    assert_eq!(state.activations_out, 2);
}

/// Home showing one card for `kind-alpha`, on its own server, with `demo/web` short there.
async fn home_with_a_row(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};

    let t = open_workspace(cx, dir).await;
    t.model.update(cx, |model, cx| {
        let view = KeepWatchView {
            status: KeepWatching::Watching,
            sign_in: BackgroundSignIn::NotNeeded,
            command: None,
            shown_sign_in: None,
            definition: Some(1),
            refusal: None,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: false,
            connect_failure: None,
            retry_at: None,
            session: None,
            saved: true,
            route: None,
            grant_route: None,
        };
        model.set_keep_watching_for_test([("kind-alpha".to_owned(), view)].into());
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();

    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-alpha".into();
    snapshot.problems = vec![Problem {
        id: ProblemId {
            cluster: "kind-alpha".into(),
            kind: ProblemKind::WorkloadShort,
            subject: ProblemSubject::Workload {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: "web".into(),
                uid: None,
            },
        },
        owner: None,
        owner_known: true,
        affected: 0,
        reason: None,
        since: None,
    }]
    .into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    let server = row(cx, &t).object.server.expect("kind-alpha has a server");
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition: 0,
                cluster: "kind-alpha".into(),
                shown: "kind-alpha".into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server,
                thresholds: Default::default(),
            },
            status: KeepWatching::Watching,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    // Read from no feed the core runs, so Home keeps it.
    card.card.feed = None;
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![card], cx));
    cx.run_until_parked();
    t
}

/// The click on that row.
fn row(cx: &mut TestAppContext, t: &TestWorkspace) -> OpenCrossClusterProblem {
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    });
    OpenCrossClusterProblem {
        object: OpenObject {
            kind: "deployments".into(),
            namespace: Some("demo".into()),
            name: "web".into(),
            cluster: Some("kind-alpha".into()),
            server,
        },
        feed: None,
    }
}

#[gpui_kit::test]
async fn a_row_opens_only_while_the_dashboard_shows_it_for_its_server(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    let shown = row(cx, &t);
    let mut other_server = shown.clone();
    other_server.object.server = Some("https://elsewhere.invalid".into());
    let mut no_server = shown.clone();
    no_server.object.server = None;
    let mut no_cluster = shown.clone();
    no_cluster.object.cluster = None;
    let mut gone = shown.clone();
    gone.object.name = "api".into();
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.check_cross_cluster_problem(&shown, cx).is_ok());
        for refused in [&other_server, &no_server, &no_cluster, &gone] {
            let error = ws
                .check_cross_cluster_problem(refused, cx)
                .expect_err("refused");
            assert_eq!(
                error.for_person(),
                "This problem is no longer on the dashboard."
            );
        }
    });
}

/// A click on a pod of `kind-beta`, with `pin_of`'s identity.
fn click_on_beta(cx: &mut TestAppContext, t: &TestWorkspace, pin_of: &str) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let pin = ws.cluster_summary(pin_of, cx).unwrap().read_pin();
            let beta = ws.cluster_summary("kind-beta", cx).unwrap();
            let (slot, server) = (beta.slot_binding(), beta.info.server.clone());
            let object = OpenObject {
                kind: "pods".into(),
                namespace: Some("demo".into()),
                name: "web".into(),
                cluster: Some("kind-beta".into()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
}

async fn answered(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).home.activations_out == 0
    })
    .await;
}

// The cluster is not the one the row was drawn for any more: the click is refused out loud.
#[gpui_kit::test]
async fn a_refused_activation_ends_the_click_and_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-alpha");
    answered(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none());
        assert_eq!(
            ws.action_error.as_deref(),
            Some("The problem's cluster could not be selected.")
        );
    });
}

#[gpui_kit::test]
async fn a_waiting_click_is_dropped_when_the_cluster_moves_away(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-beta");
    answered(cx, &t).await;
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            assert!(ws.home.opening_problem.is_some(), "waits for discovery");
            ws.cluster = Some("kind-alpha".into());
            assert!(!ws.finish_cross_cluster_problem(true, window, cx));
            assert!(ws.home.opening_problem.is_none());
        });
    })
    .unwrap();
}

#[gpui_kit::test]
async fn a_waiting_click_is_dropped_when_its_cluster_was_replaced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-beta");
    answered(cx, &t).await;
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let pending = ws.home.opening_problem.as_mut().expect("waits");
            pending.slot.generation += 1;
            assert!(!ws.finish_cross_cluster_problem(false, window, cx));
            assert!(ws.home.opening_problem.is_none());
        });
    })
    .unwrap();
}

// #1261: leaving Home keeps the Warning-event and claim reads of a kept cluster whose card it
// shows, so coming back finds them read. A cluster no longer kept lets them go.
#[gpui_kit::test]
async fn leaving_home_keeps_a_kept_cards_counts_read(cx: &mut TestAppContext) {
    use flint_core::telemetry::SideNeed;

    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    let wanted = |cx: &mut TestAppContext, t: &TestWorkspace| {
        t.model.read_with(cx, |model, _| {
            model
                .core()
                .side_reads_wanted_for_tests("kind-alpha", SideNeed::EventsAndClaims)
        })
    };
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.workspace
        .update(cx, |ws, cx| ws.refresh_home_for_test(cx));
    cx.run_until_parked();
    assert!(
        !t.workspace.read_with(cx, |ws, cx| ws.home_shown(cx)),
        "Home is hidden"
    );
    assert!(wanted(cx, &t), "a kept card's counts are still read");

    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(Default::default());
        cx.notify();
    });
    t.workspace
        .update(cx, |ws, cx| ws.refresh_home_for_test(cx));
    cx.run_until_parked();
    assert!(!wanted(cx, &t), "no longer kept, nothing is read for it");
}
