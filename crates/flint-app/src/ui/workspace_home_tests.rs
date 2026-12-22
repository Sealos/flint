//! View tests for the fleet home screen (#806): shown on launch and from the sidebar's Home
//! entry, cards only for the clusters kept watching, and the active cluster kept meanwhile.

use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::SignInWait;
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatchView, KeepWatching, SharedCredential, SignInAsk, SignInQueueView,
    SignInResult, SignInTarget, WatchedCluster,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use crate::ui::registry;
#[cfg(feature = "automation")]
use crate::ui::support_tests::serve_pods;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, open_workspace, open_workspace_with, standard_sections,
};
use crate::ui::view_state::{AppState, Focus, HomeCardState, HomeRowState, HomeSignInsState, Main};

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

fn render(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn shown(cx: &mut TestAppContext, t: &TestWorkspace, id: &'static str) -> bool {
    cx.update_window(t.window, |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

fn dispatch(cx: &mut TestAppContext, t: &TestWorkspace, name: &str, args: serde_json::Value) {
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(name, args, window, cx)
    })
    .unwrap()
    .unwrap();
}

fn view(status: KeepWatching) -> KeepWatchView {
    KeepWatchView {
        status,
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
        saved: false,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn keep_watching(cx: &mut TestAppContext, t: &TestWorkspace, views: &[(&str, KeepWatching)]) {
    let views: BTreeMap<String, KeepWatchView> = views
        .iter()
        .map(|(cluster, status)| ((*cluster).to_owned(), view(*status)))
        .collect();
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views);
        cx.notify();
    });
}

fn row(cluster: &str, keep_watching: bool) -> HomeRowState {
    HomeRowState {
        cluster: cluster.to_owned(),
        label: cluster.to_owned(),
        keep_watching,
    }
}

// covers UP-01: launch shows the home screen, listing every context with its actions when none
// is kept watching, and connects nothing.
#[gpui_kit::test]
async fn launch_shows_home_with_every_cluster_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Off),
            ("kind-beta", KeepWatching::Off),
        ],
    );
    render(cx, &t);
    let s = state(cx, &t);
    let Main::Home {
        watched, unwatched, ..
    } = s.main
    else {
        panic!("not the home screen");
    };
    assert!(watched.is_empty());
    assert_eq!(unwatched, [row("kind-alpha", true), row("kind-beta", true)]);
    assert_eq!(s.active_cluster, None);
    assert!(shown(cx, &t, "home"));
    assert!(shown(cx, &t, "home-no-watched"));
    assert!(!shown(cx, &t, "cross-cluster-problems"));
    assert!(shown(cx, &t, "home-entry"));
    for cluster in ["kind-alpha", "kind-beta"] {
        assert_eq!(
            s.clusters
                .iter()
                .find(|c| c.name == cluster)
                .unwrap()
                .connection,
            "disconnected"
        );
    }
}

#[gpui_kit::test]
async fn before_the_first_card_read_home_is_checking_the_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(cx, &t, &[("kind-alpha", KeepWatching::Watching)]);
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![], cx));
    render(cx, &t);
    cx.update_window(t.window, |_, window, _| {
        let note = window.try_find("home-note-kind-alpha").unwrap();
        assert_eq!(note.label(), Some("Checking this cluster…"));
        let status = window.try_find("cross-cluster-problem-status").unwrap();
        assert_eq!(
            status.label(),
            Some("No watched cluster has been read yet.")
        );
    })
    .unwrap();
}

// Clusters kept watching get a card, in sidebar order, or a row under Needs attention when they
// need a sign-in; the rest stay in the list.
#[gpui_kit::test]
async fn watched_clusters_get_cards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Off),
            ("kind-beta", KeepWatching::NeedsConfirming),
        ],
    );
    render(cx, &t);
    let Main::Home {
        watched,
        unwatched,
        problems,
        ..
    } = state(cx, &t).main
    else {
        panic!("not the home screen");
    };
    assert_eq!(unwatched, [row("kind-alpha", true)]);
    assert_eq!(problems.not_covered, ["kind-beta"]);
    assert_eq!(
        problems.status,
        "Sign in to kind-beta to check its problems."
    );
    assert!(shown(cx, &t, "cross-cluster-problems"));
    assert!(!shown(cx, &t, "set-card-kind-beta-failing_pods"));
    assert_eq!(watched.len(), 1);
    let HomeCardState {
        cluster,
        status,
        attention,
        ..
    } = &watched[0];
    assert_eq!(
        (cluster.as_str(), status.as_str()),
        ("kind-beta", "sign-in needed")
    );
    // #1296: a compact row under Needs attention, not a card.
    assert!(*attention);
    assert!(shown(cx, &t, "home-attention-kind-beta"));
    assert!(!shown(cx, &t, "home-card-kind-beta"));
    assert!(shown(cx, &t, "home-open-kind-beta"));
    assert!(!shown(cx, &t, "home-no-watched"));
}

// ADR-0022: a cluster whose sign-in waits for another cluster's says whose, on its card and in
// the cluster list, and says nothing of it once the wait ends. While it waits, its card offers
// Cancel and no Sign in, so no second click is spent.
#[gpui_kit::test]
async fn a_sign_in_waiting_for_another_names_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(cx, &t, &[("kind-beta", KeepWatching::SignInNeeded)]);
    let waits = |waits: &[(&str, &str)]| -> BTreeMap<String, SignInWait> {
        waits
            .iter()
            .map(|(waiting, holder)| {
                let wait = match *holder {
                    "" => SignInWait::Background,
                    holder => SignInWait::Behind(holder.to_owned()),
                };
                ((*waiting).to_owned(), wait)
            })
            .collect()
    };
    let shown = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(t.window, |_, window, _| window.try_find(id).is_some())
            .unwrap()
    };
    t.model.update(cx, |model, cx| {
        model.set_sign_in_waits_for_test(waits(&[("kind-beta", "kind-alpha")]));
        cx.notify();
    });
    render(cx, &t);
    let s = state(cx, &t);
    let Main::Home { watched, .. } = s.main else {
        panic!("not the home screen");
    };
    let waiting = Some("waiting for the sign-in of kind-alpha");
    assert_eq!(watched[0].sign_in_wait.as_deref(), waiting);
    assert!(!watched[0].sign_in, "no second click while it waits");
    let beta = s.clusters.iter().find(|c| c.name == "kind-beta").unwrap();
    assert_eq!(beta.sign_in_wait.as_deref(), waiting);
    let alpha = s.clusters.iter().find(|c| c.name == "kind-alpha").unwrap();
    assert_eq!(
        alpha.sign_in_wait, None,
        "the one signing in waits for nobody"
    );
    let label = cx
        .update_window(t.window, |_, window, _| {
            window
                .try_find("home-status-kind-beta")
                .and_then(|node| node.label().map(str::to_owned))
        })
        .unwrap();
    assert_eq!(label.as_deref(), waiting);
    // Never selected, so its own connection is idle: the sidebar still says what it waits for.
    let sidebar = cx
        .update_window(t.window, |_, window, _| {
            window
                .try_find("cluster-kind-beta")
                .and_then(|node| node.description().map(str::to_owned))
        })
        .unwrap()
        .unwrap_or_default();
    assert!(
        sidebar.contains("Waiting for the sign-in of kind-alpha"),
        "{sidebar}"
    );
    assert!(shown(cx, "home-cancel-sign-in-kind-beta"));
    assert!(!shown(cx, "home-sign-in-kind-beta"));

    t.model.update(cx, |model, cx| {
        model.set_sign_in_waits_for_test(waits(&[("kind-beta", "")]));
        cx.notify();
    });
    render(cx, &t);
    let s = state(cx, &t);
    let Main::Home { watched, .. } = s.main else {
        panic!("not the home screen");
    };
    assert_eq!(
        watched[0].sign_in_wait.as_deref(),
        Some("waiting for background sign-ins to finish")
    );

    t.model.update(cx, |model, cx| {
        model.set_sign_in_waits_for_test(waits(&[]));
        cx.notify();
    });
    render(cx, &t);
    let s = state(cx, &t);
    let Main::Home { watched, .. } = s.main else {
        panic!("not the home screen");
    };
    assert_eq!(watched[0].sign_in_wait, None);
    assert_eq!(watched[0].status, "sign-in needed");
    assert!(!shown(cx, "home-cancel-sign-in-kind-beta"));
}

// covers UP-03: Home opens over the active cluster without disconnecting it, and selecting the
// cluster again goes back to its view.
#[gpui_kit::test]
async fn home_keeps_the_active_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-alpha")
    })
    .await;
    render(cx, &t);
    assert!(!matches!(state(cx, &t).main, Main::Home { .. }));

    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    let s = state(cx, &t);
    assert!(matches!(s.main, Main::Home { .. }), "{:?}", s.main);
    assert_eq!(s.active_cluster.as_deref(), Some("kind-alpha"));
    assert_ne!(
        s.clusters
            .iter()
            .find(|c| c.name == "kind-alpha")
            .unwrap()
            .connection,
        "disconnected"
    );
    assert!(shown(cx, &t, "home"));

    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    render(cx, &t);
    let s = state(cx, &t);
    assert!(!matches!(s.main, Main::Home { .. }), "{:?}", s.main);
    assert_eq!(s.active_cluster.as_deref(), Some("kind-alpha"));
    assert!(!shown(cx, &t, "home"));
}

// #1261, #1214: the selected cluster gets a card as soon as its feed starts, even before
// its first read. Selecting another cluster puts it back in the list.
#[gpui_kit::test]
async fn the_selected_cluster_is_watching_on_home_as_in_the_sidebar(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Off),
            ("kind-beta", KeepWatching::Off),
        ],
    );
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-alpha")
    })
    .await;
    // The core's store says its feed reads it, as once its slot connects.
    t.model.update(cx, |model, _| {
        model.set_presence_for_test(
            "kind-alpha",
            flint_core::cluster_status::Presence::Watching {
                source: flint_core::cluster_status::FeedSource::Slot,
            },
        )
    });
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    let s = state(cx, &t);
    let presence = s
        .clusters
        .iter()
        .find(|c| c.name == "kind-alpha")
        .unwrap()
        .presence;
    assert_eq!(presence, "live");
    let Main::Home {
        watched, unwatched, ..
    } = s.main
    else {
        panic!("not the home screen");
    };
    assert_eq!(
        watched
            .iter()
            .map(|card| (card.cluster.as_str(), card.status.as_str()))
            .collect::<Vec<_>>(),
        [("kind-alpha", "starting")]
    );
    assert_eq!(unwatched, [row("kind-beta", true)]);

    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
    t.model.update(cx, |model, _| {
        model.set_presence_for_test("kind-alpha", flint_core::cluster_status::Presence::Idle)
    });
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    let Main::Home { unwatched, .. } = state(cx, &t).main else {
        panic!("not the home screen");
    };
    assert!(
        unwatched.iter().any(|row| row.cluster == "kind-alpha"),
        "{unwatched:?}"
    );
}

// Choosing another cluster while Home shows over the active one leaves Home for it.
#[gpui_kit::test]
async fn selecting_another_cluster_leaves_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-alpha")
    })
    .await;
    render(cx, &t);
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    assert!(matches!(state(cx, &t).main, Main::Home { .. }));
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
    render(cx, &t);
    assert!(!matches!(state(cx, &t).main, Main::Home { .. }));
}

// A card's name is a link: Down reaches it and Enter selects its cluster.
#[gpui_kit::test]
async fn a_home_card_selects_its_cluster_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Off),
            ("kind-beta", KeepWatching::NeedsConfirming),
        ],
    );
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    // The first stops are the summary's links (not checked, watched and need sign-in), then the
    // order, layout, severity and coverage buttons over the cards.
    for _ in 0..8 {
        t.press(cx, "down");
    }
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
}

/// A watched cluster's view that signs in through an exec plugin.
pub(in crate::ui) fn plugin_view(status: KeepWatching, sign_in: BackgroundSignIn) -> KeepWatchView {
    KeepWatchView {
        sign_in,
        command: Some("plugin".to_owned()),
        shown_sign_in: Some(7),
        ..view(status)
    }
}

/// `kind-beta` kept watching with `view`, its Keep Watching turned on for the route it has now.
pub(in crate::ui) fn keep_watching_beta(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: KeepWatchView,
) {
    let route = t.model.read_with(cx, |model, _| {
        let beta = model.clusters.iter().find(|c| c.info.name == "kind-beta");
        beta.and_then(|c| c.info.grant_server()).expect("a server")
    });
    keep_watching_beta_on(cx, t, view, &route);
}

/// `kind-beta` kept watching with `view`, its Keep Watching turned on for `route`.
fn keep_watching_beta_on(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: KeepWatchView,
    route: &str,
) {
    let view = KeepWatchView {
        route: Some(route.to_owned()),
        ..view
    };
    let views = BTreeMap::from([("kind-beta".to_owned(), view)]);
    t.model.update(cx, |model, cx| {
        let mut settings = (*model.settings).clone();
        settings.watched_clusters = vec![WatchedCluster::new("kind-beta", route)];
        model.settings = Arc::new(settings);
        model.set_keep_watching_for_test(views);
        cx.notify();
    });
}

fn offers_sign_in(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> bool {
    let Main::Home { watched, .. } = state(cx, t).main else {
        panic!("not the home screen");
    };
    watched
        .iter()
        .any(|card| card.cluster == cluster && card.sign_in)
}

// Only a card that needs a sign-in through an exec plugin offers Sign in: not one signing in
// through an auth provider (it keeps "select the cluster"), one that runs nothing, or one that
// watches.
#[gpui_kit::test]
async fn only_an_exec_plugin_card_needing_a_sign_in_offers_sign_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let cases = [
        (KeepWatching::NeedsConfirming, BackgroundSignIn::Off, true),
        (KeepWatching::SignInNeeded, BackgroundSignIn::On, true),
        (KeepWatching::Watching, BackgroundSignIn::On, false),
        (KeepWatching::Paused, BackgroundSignIn::Off, false),
        (
            KeepWatching::NeedsConfirming,
            BackgroundSignIn::Unavailable,
            false,
        ),
        (
            KeepWatching::SignInNeeded,
            BackgroundSignIn::NotNeeded,
            false,
        ),
    ];
    for (status, sign_in, offered) in cases {
        keep_watching_beta(cx, &t, plugin_view(status, sign_in));
        render(cx, &t);
        assert_eq!(
            offers_sign_in(cx, &t, "kind-beta"),
            offered,
            "{status:?} {sign_in:?}"
        );
        assert_eq!(shown(cx, &t, "home-sign-in-kind-beta"), offered);
        assert!(shown(cx, &t, "home-open-kind-beta"), "Open stays");
    }
}

// A card whose cluster's server or proxy changed since Keep Watching was turned on shows its Sign
// in disabled, saying why: the core would refuse the click.
#[gpui_kit::test]
async fn a_card_whose_route_changed_disables_sign_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching_beta_on(
        cx,
        &t,
        plugin_view(KeepWatching::NeedsConfirming, BackgroundSignIn::Off),
        "https://moved.example:6443",
    );
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);

    let Main::Home { watched, .. } = state(cx, &t).main else {
        panic!("not the home screen");
    };
    let card = watched.iter().find(|c| c.cluster == "kind-beta").unwrap();
    assert!(!card.sign_in, "not offered");
    assert_eq!(card.sign_in_disabled, Some(crate::ui::home::ROUTE_CHANGED));
    let reason = card.card.as_deref().or(card.note.as_deref()).unwrap();
    assert!(reason.contains(crate::ui::home::ROUTE_CHANGED), "{reason}");
    assert!(shown(cx, &t, "home-sign-in-kind-beta"), "shown disabled");
}

// The card's Sign in is a button: Down reaches it as the card's other buttons, and Enter sends
// the click to the core, which refuses a card it does not recognise and says why on Home.
#[gpui_kit::test]
async fn a_cards_sign_in_is_reachable_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching_beta(
        cx,
        &t,
        plugin_view(KeepWatching::NeedsConfirming, BackgroundSignIn::Off),
    );
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    assert!(offers_sign_in(cx, &t, "kind-beta"));

    // The first stops are the summary's links (not checked, watched and need sign-in), the
    // order, layout, severity and coverage buttons over the cards, then the card's Open header.
    for _ in 0..9 {
        t.press(cx, "down");
    }
    t.press(cx, "enter");

    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).home.sign_in_error.is_some()
    })
    .await;
    render(cx, &t);
    assert!(shown(cx, &t, "home-error"));
    assert_eq!(state(cx, &t).active_cluster, None, "Enter selected nothing");
}

// The selected cluster signs in as the selected cluster: its card offers no Sign in.
#[gpui_kit::test]
async fn the_selected_clusters_card_offers_no_sign_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
    keep_watching_beta(
        cx,
        &t,
        plugin_view(KeepWatching::NeedsConfirming, BackgroundSignIn::Off),
    );
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    render(cx, &t);
    assert!(!offers_sign_in(cx, &t, "kind-beta"));
}

fn begin(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let summary = ws.cluster_summary(cluster, cx).expect("cluster is listed");
            let (pin, slot, server) = (
                summary.read_pin(),
                summary.slot_binding(),
                summary.info.server.clone(),
            );
            let object = crate::ui::registry::OpenObject {
                kind: "pods".into(),
                namespace: Some("demo".into()),
                name: "web".into(),
                cluster: Some(cluster.to_owned()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
}

async fn settled(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).home.activations_out == 0
    })
    .await;
    cx.run_until_parked();
}

async fn select(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &'static str) {
    dispatch(
        cx,
        t,
        "workspace::SelectCluster",
        json!({"cluster": cluster}),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some(cluster)
    })
    .await;
}

fn active(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.model
        .read_with(cx, |m, _| m.active_cluster().map(|c| c.info.name.clone()))
}

// A pick made after a problem click wins: the core reads the click's activation apart from the
// pick, so the pick is asked again once the activation is answered.
#[gpui_kit::test]
async fn a_pick_after_a_problem_click_wins(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    begin(cx, &t, "kind-beta");
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none());
        assert_eq!(
            ws.home.reselect.as_ref().map(|r| r.cluster.as_str()),
            Some("kind-alpha")
        );
    });
    settled(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.reselect.is_none(), "asked again")
    });
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
}

// A click on the active cluster's problem, while an earlier click's activation is still out,
// waits behind it: that activation would otherwise move the cluster away from the opened object.
#[cfg(feature = "automation")]
#[gpui_kit::test]
async fn a_click_on_the_active_cluster_waits_for_an_activation_still_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    select(cx, &t, "kind-alpha").await;
    serve_pods(cx, &t);
    begin(cx, &t, "kind-beta");
    begin(cx, &t, "kind-alpha");
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_some(), "not opened at once");
        assert_eq!(ws.home.activations_out, 2);
    });
    settled(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none(), "opened once answered");
    });
}

// Opening Home ends a waiting click and the pick to ask again.
#[gpui_kit::test]
async fn navigating_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    begin(cx, &t, "kind-beta");
    t.workspace.update(cx, |ws, cx| {
        let picked = ws.picked("kind-alpha", cx).expect("kind-alpha is listed");
        ws.home.activating(&picked)
    });
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none());
        assert!(ws.home.reselect.is_none());
    });
    settled(cx, &t).await;
}

// A second click while the first activation is out keeps its target when the first click's
// cluster becomes active.
#[gpui_kit::test]
async fn a_second_problem_click_survives_the_first_activation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    select(cx, &t, "kind-alpha").await;
    begin(cx, &t, "kind-beta");
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.home.activations_out, 1);
        assert!(ws.home.opening_problem.is_some());
    });
    // The earlier click's cluster became active: moved, and not the second click's.
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            assert!(!ws.finish_cross_cluster_problem(true, window, cx));
            assert!(
                ws.home.opening_problem.is_some(),
                "the second click was lost"
            );
        });
    })
    .unwrap();
    settled(cx, &t).await;
}

fn pending(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace
        .read_with(cx, |ws, _| ws.home.opening_problem.is_some())
}

/// A workspace with `kind-alpha` selected and connected, and a click waiting on `kind-beta`.
async fn waiting_click(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    begin(cx, &t, "kind-beta");
    assert!(pending(cx, &t), "the click is waiting");
    t
}

// Each way of navigating ends a waiting click, whatever else it does.
#[gpui_kit::test]
async fn open_view_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(cx, &t, "workspace::OpenView", json!({"kind": "pods"}));
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

#[gpui_kit::test]
async fn open_object_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(
        cx,
        &t,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "web"}),
    );
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

#[gpui_kit::test]
async fn the_cluster_overview_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(cx, &t, "workspace::OpenClusterOverview", json!(null));
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

/// `kind-alpha` connected with a place to go back to.
async fn with_history(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    t.dispatch(cx, "workspace::OpenClusterOverview", json!(null))
        .unwrap();
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    t
}

#[gpui_kit::test]
async fn go_back_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = with_history(cx, dir.path()).await;
    begin(cx, &t, "kind-beta");
    assert!(pending(cx, &t));
    t.press_key_of(cx, "workspace::GoBack");
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

#[gpui_kit::test]
async fn go_forward_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = with_history(cx, dir.path()).await;
    t.press_key_of(cx, "workspace::GoBack");
    begin(cx, &t, "kind-beta");
    assert!(pending(cx, &t));
    t.press_key_of(cx, "workspace::GoForward");
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

// Keys and picks that do nothing keep the click.
#[gpui_kit::test]
async fn a_key_that_does_nothing_keeps_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    // Nothing to go back or forward to; not the narrow layout; no set open; no such cluster.
    t.press_key_of(cx, "workspace::GoBack");
    t.press_key_of(cx, "workspace::GoForward");
    t.press_key_of(cx, "workspace::BackToList");
    for (name, args) in [
        ("cluster_sets::OpenClusterSetDashboard", json!(null)),
        ("workspace::SelectCluster", json!({"cluster": "no-such"})),
    ] {
        let _ = cx
            .update_window(t.window, |_, window, cx| {
                registry::dispatch(name, args, window, cx)
            })
            .unwrap();
    }
    assert!(pending(cx, &t), "the click was dropped by a no-op");
    settled(cx, &t).await;
}

// Home opened while an activation is out: it ends the click, but the activation arriving does
// not dismiss Home.
#[gpui_kit::test]
async fn home_stays_when_an_activation_still_out_arrives(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-beta"));
    render(cx, &t);
    t.workspace.read_with(cx, |ws, _| assert!(ws.home.open));
}

// A pick made while an activation is out is asked for again pinned to what was picked.
#[gpui_kit::test]
async fn a_re_pick_is_pinned_to_the_cluster_as_picked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(
        cx,
        &t,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    );
    t.workspace.read_with(cx, |ws, cx| {
        let again = ws.home.reselect.as_ref().expect("asked for again");
        let summary = ws.cluster_summary("kind-alpha", cx).unwrap();
        assert_eq!(again.pin, summary.read_pin());
        assert_eq!(again.generation, summary.generation);
    });
    settled(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
}

#[gpui_kit::test]
async fn open_settings_ends_a_waiting_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    dispatch(cx, &t, "flint::OpenSettings", json!(null));
    assert!(!pending(cx, &t));
    settled(cx, &t).await;
}

// An alert overview for the cluster a Home click waits on replaces that click.
#[gpui_kit::test]
async fn an_alert_overview_ends_a_waiting_click_on_its_cluster(cx: &mut TestAppContext) {
    use crate::notifications::FreedesktopSender;
    use crate::ui::alert_center::AlertCenter;
    let dir = tempfile::tempdir().unwrap();
    let t = waiting_click(cx, dir.path()).await;
    // The click's cluster is active now and has no discovery yet: the click still waits.
    settled(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-beta"));
    assert!(pending(cx, &t), "the click waits for discovery");
    let model = t.model.clone();
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx)));
    cx.update(|cx| cx.set_global(crate::ui::alert_center::Alerts(center.clone())));
    let generation = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-beta", cx).unwrap().generation
    });
    center.update(cx, |center, _| {
        center.want_overview("kind-beta", generation)
    });
    cx.update_window(t.window, |_, window, cx| {
        t.workspace
            .update(cx, |ws, cx| ws.show_alert_overview_for_test(window, cx))
    })
    .unwrap();
    assert!(!pending(cx, &t), "the alert overview replaced the click");
}

/// Feeds `kind-alpha` a discovery of the standard kinds, plus StatefulSets if asked, that could
/// not vouch for `incomplete`.
fn feed_discovery(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    with_statefulsets: bool,
    incomplete: &[&str],
) {
    let mut sections = standard_sections();
    if with_statefulsets {
        sections[0].entries.push(crate::ui::support_tests::entry(
            "apps",
            "statefulsets",
            "StatefulSet",
            "StatefulSets",
            true,
        ));
    }
    let mut found = crate::ui::support_tests::discovery(sections);
    found.incomplete_groups = incomplete.iter().map(|g| (*g).to_owned()).collect();
    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(found)),
            error: None,
        },
    );
}

/// A click on a StatefulSet of the active `kind-alpha`, which the first discovery lacks.
async fn click_on_a_statefulset(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let summary = ws.cluster_summary("kind-alpha", cx).unwrap();
            let (pin, slot, server) = (
                summary.read_pin(),
                summary.slot_binding(),
                summary.info.server.clone(),
            );
            let object = registry::OpenObject {
                kind: "statefulsets".into(),
                namespace: Some("demo".into()),
                name: "db".into(),
                cluster: Some("kind-alpha".to_owned()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
    settled(cx, t).await;
}

fn finish(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.finish_cross_cluster_problem(false, window, cx);
        });
    })
    .unwrap();
}

// One API group that timed out leaves a kind out of discovery: the click waits for the next
// result instead of being refused by the partial one.
#[gpui_kit::test]
async fn a_partial_discovery_does_not_consume_the_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    feed_discovery(cx, &t, false, &["metrics.k8s.io"]);
    click_on_a_statefulset(cx, &t).await;
    assert!(pending(cx, &t), "waits for a full discovery");
    // The next result has the kind: it opens.
    feed_discovery(cx, &t, true, &[]);
    finish(cx, &t);
    assert!(!pending(cx, &t), "opened by the full discovery");
}

// A second result that lacks the kind too refuses the click.
#[gpui_kit::test]
async fn a_second_partial_discovery_refuses_the_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    feed_discovery(cx, &t, false, &["metrics.k8s.io"]);
    click_on_a_statefulset(cx, &t).await;
    assert!(pending(cx, &t));
    feed_discovery(cx, &t, false, &["metrics.k8s.io"]);
    finish(cx, &t);
    assert!(!pending(cx, &t), "refused after the retry");
}

// A fuller discovery that never comes does not leave the click waiting for good: it is refused.
#[gpui_kit::test]
async fn a_partial_discovery_with_no_successor_refuses_the_click_in_time(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    feed_discovery(cx, &t, false, &["metrics.k8s.io"]);
    click_on_a_statefulset(cx, &t).await;
    assert!(pending(cx, &t), "waits for a full discovery");
    cx.executor().advance_clock(
        super::home_entry::PARTIAL_DISCOVERY_WAIT + std::time::Duration::from_secs(1),
    );
    cx.run_until_parked();
    assert!(!pending(cx, &t), "refused once the wait ran out");
    let error = t.workspace.read_with(cx, |ws, _| ws.action_error.clone());
    assert!(
        error.is_some_and(|e| e.contains("does not serve statefulsets")),
        "a plain refusal is shown"
    );
}

/// A click on the Helm release `web` of the active `kind-alpha`, as read on `server`.
async fn click_on_a_helm_release(cx: &mut TestAppContext, t: &TestWorkspace, server: Option<&str>) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let summary = ws.cluster_summary("kind-alpha", cx).unwrap();
            let (pin, slot) = (summary.read_pin(), summary.slot_binding());
            let server = server.map_or_else(|| summary.info.server.clone(), |s| Some(s.to_owned()));
            let object = registry::OpenObject {
                kind: crate::ui::dashboard::HELM_RELEASES_KIND.into(),
                namespace: Some("apps".into()),
                name: "web".into(),
                cluster: Some("kind-alpha".to_owned()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
    settled(cx, t).await;
}

fn dock_tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_count())
}

// covers UP-162: a Helm release is no discovered kind, so a discovery that could not vouch for
// every group does not hold its click: the cluster's Helm releases open at once.
#[gpui_kit::test]
async fn a_helm_release_problem_opens_through_a_partial_discovery(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    feed_discovery(cx, &t, false, &["metrics.k8s.io"]);
    let before = dock_tabs(cx, &t);
    click_on_a_helm_release(cx, &t, None).await;
    assert!(!pending(cx, &t), "nothing to wait for");
    assert_eq!(
        dock_tabs(cx, &t),
        before + 1,
        "the Helm releases tab opened"
    );
}

// covers UP-162: a Helm release problem read on another server than the cluster's now opens
// nothing, whether it is clicked on Home or sent as an action.
#[gpui_kit::test]
async fn a_helm_release_problem_keeps_its_server_pin(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    let before = dock_tabs(cx, &t);
    click_on_a_helm_release(cx, &t, Some("https://replaced.invalid")).await;
    assert!(!pending(cx, &t));
    assert_eq!(
        dock_tabs(cx, &t),
        before,
        "nothing opened on another server"
    );

    let helm = |server: Option<String>| {
        json!({"kind": crate::ui::dashboard::HELM_RELEASES_KIND, "namespace": "apps",
               "name": "web", "cluster": "kind-alpha", "server": server})
    };
    let refused = t.dispatch(
        cx,
        "workspace::OpenObject",
        helm(Some("https://replaced.invalid".into())),
    );
    assert!(refused.is_err(), "another server is refused");
    assert_eq!(dock_tabs(cx, &t), before);
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    });
    t.dispatch(cx, "workspace::OpenObject", helm(server))
        .unwrap();
    assert_eq!(
        dock_tabs(cx, &t),
        before + 1,
        "its own server opens the tab"
    );
}

// #1299: the coverage link brings the sign-in cluster into view without starting a sign-in;
// since #1296 that is its compact row under Needs attention.
#[gpui_kit::test]
async fn home_sign_in_count_shows_the_first_matching_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(cx, &t, &[("kind-alpha", KeepWatching::SignInNeeded)]);
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(900.), px(300.)));
    assert!(t.find(cx, "home-card-kind-alpha").is_none());
    assert_eq!(
        t.label(cx, "home-coverage-sign-in").as_deref(),
        Some("1 sign-in needed")
    );
    let view = t.find(cx, "home").unwrap().bounds();
    let before = t.find(cx, "home-attention-kind-alpha").unwrap().bounds();
    t.click(cx, "home-coverage-sign-in");
    render(cx, &t);
    let after = t.find(cx, "home-attention-kind-alpha").unwrap().bounds();
    // Scrolled into view, if it was below it.
    if before.bottom() > view.bottom() {
        assert!(after.top() < before.top());
    }
    assert!(after.top() < view.bottom(), "{after:?} below {view:?}");
    assert!(matches!(state(cx, &t).main, Main::Home { .. }));
    assert_eq!(
        state(cx, &t).active_cluster,
        None,
        "the link selected nothing"
    );
}

// covers UP-128: Home says how many watched clusters were fully checked, need sign-in or are
// unavailable, and its order and problem list toggles flip from the registry.
#[gpui_kit::test]
async fn home_states_its_coverage_and_toggles_its_order_and_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Watching),
            ("kind-beta", KeepWatching::SignInNeeded),
        ],
    );
    render(cx, &t);
    let home = |cx: &mut TestAppContext| {
        let Main::Home {
            coverage,
            worst_first,
            problems,
            ..
        } = state(cx, &t).main
        else {
            panic!("not the home screen");
        };
        (coverage, worst_first, problems)
    };
    let (coverage, worst_first, problems) = home(cx);
    assert_eq!(
        coverage,
        "2 watched · 0 fully checked · 1 starting · 1 sign-in needed"
    );
    assert!(worst_first);
    assert!(!problems.expanded);
    // Nothing was read in full, so an empty list never says "No problems found."
    assert_eq!(
        problems.status,
        "Sign in to kind-beta to check its problems. 1 cluster is still starting."
    );
    let line = cx
        .update_window(t.window, |_, window, _| {
            window
                .try_find("home-coverage")
                .and_then(|node| node.label().map(str::to_owned))
        })
        .unwrap();
    assert_eq!(line.as_deref(), Some(coverage.as_str()));

    dispatch(cx, &t, "workspace::ToggleHomeOrder", json!(null));
    render(cx, &t);
    assert!(!home(cx).1);
    dispatch(cx, &t, "workspace::ToggleHomeOrder", json!(null));
    render(cx, &t);
    assert!(home(cx).1);
    dispatch(cx, &t, "workspace::ToggleHomeProblems", json!(null));
    render(cx, &t);
    assert!(home(cx).2.expanded);
    dispatch(cx, &t, "workspace::ToggleHomeProblems", json!(null));
    render(cx, &t);
    assert!(!home(cx).2.expanded);
}

fn focus(cx: &mut TestAppContext, t: &TestWorkspace) -> Focus {
    render(cx, t);
    state(cx, t).focus
}

// covers UP-33 (#1075): the home screen is a pane Tab stops on, ringed while it has focus
// itself; Up and Down then move through its controls.
#[gpui_kit::test]
async fn tab_reaches_the_home_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(cx, &t, &[("kind-beta", KeepWatching::Watching)]);
    t.focus_workspace(cx);
    for wanted in [Focus::Sidebar, Focus::ClusterFilter] {
        t.press(cx, "tab");
        assert_eq!(focus(cx, &t), wanted);
    }
    for id in [
        "open-home",
        "open-recordings",
        "open-action-log",
        "toggle-cluster-picking",
        "open-settings",
    ] {
        t.press(cx, "tab");
        assert_eq!(
            t.find(cx, id).unwrap().focused(),
            Some(true),
            "Tab reaches {id}"
        );
    }
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Home);
    assert!(shown(cx, &t, "home-focus-ring"));
    t.press(cx, "down");
    assert_eq!(focus(cx, &t), Focus::Home);
    assert!(
        !shown(cx, &t, "home-focus-ring"),
        "the control rings itself"
    );
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    t.press(cx, "shift-tab");
    assert_eq!(focus(cx, &t), Focus::Home);
}

// covers UP-33 (#1075): in a window too short for the home screen, the control Up and Down move
// to is inside the view, including each card's Open header.
#[gpui_kit::test]
async fn up_and_down_scroll_home_to_the_focused_control(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Watching),
            ("kind-beta", KeepWatching::Watching),
        ],
    );
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(900.), px(150.)));
    render(cx, &t);
    const IDS: [&str; 3] = ["home-order", "home-open-kind-alpha", "home-open-kind-beta"];
    for key in ["up", "down"] {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..30 {
            t.press(cx, key);
            let view = t.find(cx, "home").unwrap().bounds();
            for id in IDS {
                let Some(control) = t.find(cx, id) else {
                    continue;
                };
                if control.focused() != Some(true) {
                    continue;
                }
                let at = control.bounds();
                assert!(
                    at.top() >= view.top() - px(1.) && at.bottom() <= view.bottom() + px(1.),
                    "{key}: {id} at {at:?}, outside {view:?}"
                );
                seen.insert(id);
            }
        }
        assert_eq!(seen.len(), IDS.len(), "{key} reached {seen:?}");
    }
}

// #1302: closing a dialog over Home returns focus to Home (home_focus), not the workspace, so
// Down moves through Home's controls without clicking first.
#[gpui_kit::test]
async fn closing_a_dialog_over_home_returns_focus_to_home(cx: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Off),
            ("kind-beta", KeepWatching::NeedsConfirming),
        ],
    );
    render(cx, &t);

    // Launch Home (home.open is false, home_shown is true) and Home opened via OpenHome.
    for open_explicitly in [false, true] {
        if open_explicitly {
            dispatch(cx, &t, "workspace::OpenHome", json!(null));
            render(cx, &t);
        }
        // Focus sits on Home itself when the dialog opens, as it does for a user on Home.
        t.focus_workspace(cx);
        for _ in 0..12 {
            if focus(cx, &t) == Focus::Home {
                break;
            }
            t.press(cx, "tab");
        }
        assert_eq!(focus(cx, &t), Focus::Home);
        dispatch(cx, &t, "flint::About", json!(null));
        cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
            .await;
        dispatch(cx, &t, "ui::Confirm", json!(null));
        cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
            .await;
        assert_eq!(focus(cx, &t), Focus::Home);
        t.press(cx, "down");
        render(cx, &t);
        assert_eq!(
            t.find(cx, "home-health-not-checked").unwrap().focused(),
            Some(true),
            "Down moves into Home's controls after the dialog closes"
        );
        // Step past the summary's links and the toolbar buttons (order, layout, severity,
        // coverage) to the card header.
        for _ in 0..7 {
            t.press(cx, "down");
            render(cx, &t);
            if t.find(cx, "home-open-kind-beta")
                .is_some_and(|el| el.focused() == Some(true))
            {
                break;
            }
        }
        assert_eq!(
            t.find(cx, "home-open-kind-beta").unwrap().focused(),
            Some(true),
            "Down reaches the card header"
        );
    }
}

// #1157 and #1261: a cluster whose Keep Watching needs confirming, selected and read by its own
// feed, is connected on Home as in the sidebar, not said to be watched but waiting to be
// confirmed, and its card shows the counts that feed reads.
// Against the fake API server: `b` is selected, but its Keep Watching was turned on for another
// server.
#[gpui_kit::test]
async fn a_selected_cluster_needing_confirmation_is_connected_with_its_counts(
    cx: &mut TestAppContext,
) {
    use std::time::{Duration, Instant};

    use flint_core::settings::SETTINGS_FILE;
    use flint_core::telemetry::Availability;
    use flint_e2e::fake_api::{FakeApiServer, Gvr, Options, RequestRecord, write_kubeconfigs};

    fn counts_polled(server: &FakeApiServer) -> usize {
        let is_poll = |r: &RequestRecord| {
            (r.is_about(&Gvr::core("events"))
                && r.parsed_query().field_selector.as_deref() == Some("type=Warning"))
                || r.path == Gvr::core("persistentvolumeclaims").collection_path(None)
        };
        server.requests().iter().filter(|r| is_poll(r)).count()
    }

    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        write_kubeconfigs(&path, &[(&b, "b", Some("demo"))]).unwrap();
        let settings = "[[watched_clusters]]\ncontext = \"b\"\n\
                        server = \"https://moved.example:6443\"\n";
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let until = |cx: &mut TestAppContext,
                 what: &str,
                 limit: Duration,
                 check: &dyn Fn(&TestAppContext) -> bool| {
        let deadline = Instant::now() + limit;
        loop {
            cx.run_until_parked();
            if check(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out on {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    dispatch(cx, &t, "workspace::SelectCluster", json!({"cluster": "b"}));
    let model = t.model.clone();
    until(cx, "b's feed", WAIT, &|cx| {
        model.read_with(cx, |model, _| {
            model
                .core()
                .telemetry("b")
                .is_some_and(|feed| feed.snapshot.availability == Availability::Checked)
        })
    });
    // Away from the cluster's overview, which reads its counts while it shows, to a list that
    // reads none, and then Home over it.
    dispatch(cx, &t, "workspace::OpenView", json!({"kind": "nodes"}));
    dispatch(cx, &t, "workspace::OpenHome", json!(null));
    // Wait for the checked feed to reach the asynchronously built card.
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        matches!(workspace.read(cx).home_state(cx), Main::Home { watched, .. }
            if watched.iter().any(|w| w.cluster == "b" && w.status == "connected · watch not confirmed"))
    })
    .await;
    render(cx, &t);
    let Main::Home { watched, .. } = state(cx, &t).main else {
        panic!("not the home screen");
    };
    assert_eq!(
        watched
            .iter()
            .map(|card| (card.cluster.as_str(), card.status.as_str()))
            .collect::<Vec<_>>(),
        [("b", "connected · watch not confirmed")]
    );
    // Its card shows counts, so Home has them read.
    let before = counts_polled(&b);
    let deadline = Instant::now() + Duration::from_secs(60);
    while counts_polled(&b) == before {
        assert!(Instant::now() < deadline, "timed out on b's counts read");
        render(cx, &t);
        std::thread::sleep(Duration::from_millis(50));
    }
}

// #1300: toggling Home's layout switches between cards and compact table and saves the choice.
#[gpui_kit::test]
async fn home_toggles_compact_table_and_persists_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Watching),
            ("kind-beta", KeepWatching::SignInNeeded),
        ],
    );
    render(cx, &t);
    let compact = |cx: &mut TestAppContext| {
        let Main::Home { compact, .. } = state(cx, &t).main else {
            panic!("not the home screen");
        };
        compact
    };
    assert!(!compact(cx));
    assert!(shown(cx, &t, "home-cards"));
    assert!(!shown(cx, &t, "home-table"));

    dispatch(cx, &t, "workspace::ToggleHomeLayout", json!(null));
    render(cx, &t);
    assert!(compact(cx));
    assert!(shown(cx, &t, "home-table"));
    assert!(shown(cx, &t, "home-table-row-kind-alpha"));
    // A cluster that needs sign-in stays a Needs attention row above the table.
    assert!(shown(cx, &t, "home-attention-kind-beta"));
    assert!(!shown(cx, &t, "home-table-row-kind-beta"));
    assert!(!shown(cx, &t, "home-cards"));

    // Persisted in UiState.
    let saved = t.workspace.read_with(cx, |ws, _| ws.ui_state.home_layout());
    assert_eq!(saved, Some(flint_core::settings::HomeLayout::Compact));

    dispatch(cx, &t, "workspace::ToggleHomeLayout", json!(null));
    render(cx, &t);
    assert!(!compact(cx));
    assert!(shown(cx, &t, "home-cards"));
    let saved = t.workspace.read_with(cx, |ws, _| ws.ui_state.home_layout());
    assert_eq!(saved, Some(flint_core::settings::HomeLayout::Cards));
}

// #1300: healthy, fully checked clusters fold into one "N healthy clusters" line and expand on
// ToggleHomeHealthy.
#[gpui_kit::test]
async fn home_folds_and_expands_healthy_clusters(cx: &mut TestAppContext) {
    use crate::ui::dashboard::cluster_card::{CardState, ClusterRead};
    use crate::ui::home::{self, HomeRead};
    use jiff::Timestamp;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Watching),
            ("kind-beta", KeepWatching::SignInNeeded),
        ],
    );
    let mut healthy = home::build(
        vec![HomeRead {
            read: ClusterRead {
                cluster: "kind-alpha".into(),
                shown: "kind-alpha".into(),
                tag: None,
                blocked: None,
                telemetry: None,
                server: "https://alpha.example:6443".into(),
                definition: 0,
                fingerprint: 0,
                thresholds: Default::default(),
            },
            status: KeepWatching::Watching,
            latest_alert: None,
            last_read: None,
        }],
        Timestamp::now(),
    )
    .remove(0);
    healthy.card.state = CardState::Live;
    healthy.card.complete = true;
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![healthy], cx));
    render(cx, &t);

    let Main::Home {
        healthy_expanded,
        folded_healthy,
        ..
    } = state(cx, &t).main
    else {
        panic!("not the home screen");
    };
    assert!(!healthy_expanded);
    assert_eq!(folded_healthy, 1);
    assert!(shown(cx, &t, "home-healthy-fold"));
    assert!(!shown(cx, &t, "home-card-kind-alpha"));
    assert!(shown(cx, &t, "home-attention-kind-beta"));

    dispatch(cx, &t, "workspace::ToggleHomeHealthy", json!(null));
    render(cx, &t);
    let Main::Home {
        healthy_expanded,
        folded_healthy,
        ..
    } = state(cx, &t).main
    else {
        panic!("not the home screen");
    };
    assert!(healthy_expanded);
    assert_eq!(folded_healthy, 0);
    assert!(shown(cx, &t, "home-card-kind-alpha"));
}

// #1300: Home follows the sidebar's cluster filter.
#[gpui_kit::test]
async fn home_follows_sidebar_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(
        cx,
        &t,
        &[
            ("kind-alpha", KeepWatching::Watching),
            ("kind-beta", KeepWatching::SignInNeeded),
        ],
    );
    render(cx, &t);
    assert!(shown(cx, &t, "home-card-kind-alpha"));
    assert!(shown(cx, &t, "home-attention-kind-beta"));

    t.click(cx, "cluster-filter");
    t.type_text(cx, "alpha");
    render(cx, &t);
    assert!(shown(cx, &t, "home-card-kind-alpha"));
    // Home filters apply to the Needs attention rows too.
    assert!(!shown(cx, &t, "home-attention-kind-beta"));
    assert!(shown(cx, &t, "home-filter-query"));
    assert!(shown(cx, &t, "home-filter-count"));
}

// #1300: disabling the last watch while a Home filter is active keeps Clear filters reachable.
#[gpui_kit::test]
async fn home_keeps_filter_controls_visible_when_last_watch_removed_with_active_filter(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_watching(cx, &t, &[("kind-alpha", KeepWatching::Watching)]);
    render(cx, &t);

    dispatch(cx, &t, "workspace::CycleHomeSeverityFilter", json!(null));
    render(cx, &t);
    assert!(shown(cx, &t, "home-filter-clear"));

    // Disabling the last background watch leaves zero watched clusters while the severity filter
    // still hides every unwatched row; the toolbar and Clear filters must stay visible.
    keep_watching(cx, &t, &[]);
    render(cx, &t);
    assert!(shown(cx, &t, "home-no-watched"));
    assert!(shown(cx, &t, "home-filter-clear"));
    assert!(!shown(cx, &t, "home-unwatched"));

    // Clearing filters from Home restores the unwatched list and hides the toolbar again.
    dispatch(cx, &t, "workspace::ClearHomeFilters", json!(null));
    render(cx, &t);
    assert!(shown(cx, &t, "home-no-watched"));
    assert!(!shown(cx, &t, "home-filter-clear"));
    assert!(shown(cx, &t, "home-unwatched"));
}

// #1307: Home hides "Since you last looked" when there are no unacknowledged incidents since last
// looked.
#[gpui_kit::test]
async fn home_since_last_looked_is_hidden_when_nothing_new(cx: &mut TestAppContext) {
    use crate::notifications::FreedesktopSender;
    use crate::ui::alert_center::install_full;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let model = t.model.clone();
    cx.update(|cx| install_full(&model, Arc::new(FreedesktopSender), None, cx));
    render(cx, &t);

    assert!(!shown(cx, &t, "home-since-last-looked"));
}

// #1307: Incidents from an earlier run appear in Home's "Since you last looked" strip after a
// restart (in both Cards and Compact layouts), link to their alert and recording, and clear via
// the existing inbox acknowledge.
#[gpui_kit::test]
async fn home_since_last_looked_shows_earlier_run_incidents_and_clears_on_acknowledge(
    cx: &mut TestAppContext,
) {
    use flint_core::alerts::{Alert, AlertEvent, AlertKey, AlertSubject};
    use flint_core::incident_history::{Incident, IncidentDelivery, IncidentStore};
    use flint_core::problems::{ProblemKind, ProblemOwner};
    use flint_core::recordings::{RecordingId, RecordingSummary, RecordingTarget};
    use jiff::Timestamp;

    use crate::notifications::FreedesktopSender;
    use crate::ui::alert_center::{Alerts, install_full};

    let dir = tempfile::tempdir().unwrap();
    let last_looked = Timestamp::now() - jiff::SignedDuration::from_secs(3600);
    let before_looked = last_looked - jiff::SignedDuration::from_secs(3600);
    let after_looked = last_looked + jiff::SignedDuration::from_secs(1800);

    // Persist typed `last_looked_at` before opening the workspace, as an earlier run would.
    let mut ui_state = crate::ui::ui_state::UiState::load(dir.path().to_owned());
    let save = ui_state.set_last_looked_at(Some(last_looked)).unwrap();
    crate::ui::ui_state::save(save);

    let t = open_workspace(cx, dir.path()).await;
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .unwrap()
            .info
            .server
            .clone()
            .unwrap()
    });

    // Save two earlier-run incidents: one before `last_looked_at` (filtered out) and one after
    // (shown in the strip, even with notifications muted).
    let make_incident = |id: &str, name: &str, at: Timestamp| Incident {
        id: id.to_owned(),
        history: flint_core::incident_history::IncidentHistory::new(at),
        recording: None,
        revision: 1,
        cluster: Arc::from("kind-alpha"),
        server: server.clone(),
        at,
        title: "kind-alpha: Failing pods".to_owned(),
        body: format!("Deployment default/{name}: CrashLoopBackOff"),
        delivery: IncidentDelivery::Off,
        acknowledged: false,
        ack_changed: None,
        in_summary: false,
        notes_recovery: true,
        suppressed: false,
        snoozed_until: None,
        event: AlertEvent::Raised(Alert {
            cluster: Arc::from("kind-alpha"),
            affected: 1,
            summary: "Container keeps crashing and restarting",
            key: AlertKey {
                kind: ProblemKind::CrashLoop,
                subject: AlertSubject::Workload {
                    namespace: "default".to_owned(),
                    owner: ProblemOwner {
                        group: "apps".to_owned(),
                        kind: "Deployment".to_owned(),
                        name: name.to_owned(),
                    },
                },
            },
        }),
    };
    let store = IncidentStore::new(dir.path());
    store
        .save(
            1,
            vec![
                make_incident("old-inc", "legacy", before_looked),
                make_incident("new-inc", "checkout", after_looked),
            ],
        )
        .unwrap();

    let model = t.model.clone();
    let history = IncidentStore::new(dir.path());
    cx.update(|cx| install_full(&model, Arc::new(FreedesktopSender), Some(history), cx));
    cx.run_until_parked();

    // Find the tag assigned to the resumed earlier-run incident after `last_looked_at`.
    let (old_tag, new_tag) = cx.read_global::<Alerts, _>(|alerts, cx| {
        let recent = alerts.0.read(cx).view_state().recent;
        assert_eq!(recent.len(), 2);
        assert!(recent.iter().all(|r| r.earlier_run));
        let old = recent
            .iter()
            .find(|r| r.body.contains("legacy"))
            .unwrap()
            .tag
            .clone();
        let new = recent
            .iter()
            .find(|r| r.body.contains("checkout"))
            .unwrap()
            .tag
            .clone();
        (old, new)
    });

    // Attach a matching recording for `checkout` around `after_looked`.
    t.workspace.update(cx, |ws, cx| {
        ws.set_home_recordings_for_test(
            vec![RecordingSummary {
                id: RecordingId(42),
                cluster: 1,
                context: "kind-alpha".to_owned(),
                namespace: "default".to_owned(),
                target: RecordingTarget::Workload {
                    kind: "Deployment".to_owned(),
                    name: "checkout".to_owned(),
                },
                started_ms: after_looked.as_millisecond() + 5_000,
                ended_ms: None,
                starred: false,
                paused: false,
                bytes: 2048,
                server: Some(server.clone()),
                object: None,
                abandoned: false,
                uncaptured: Default::default(),
            }],
            cx,
        );
    });

    // Verify the strip renders in both Cards and Compact layouts.
    let find_dyn = |cx: &mut TestAppContext, id: String| -> bool {
        cx.update_window(t.window, |_, window, _| {
            window.try_find(gpui_kit::SharedString::from(id)).is_some()
        })
        .unwrap()
    };

    for toggle in [false, true] {
        if toggle {
            dispatch(cx, &t, "workspace::ToggleHomeLayout", json!(null));
        }
        render(cx, &t);
        assert!(shown(cx, &t, "home-since-last-looked"));
        // Folded, the cluster is one line of counts.
        assert!(find_dyn(cx, "home-since-cluster-kind-alpha".to_owned()));
        assert!(!find_dyn(cx, format!("home-since-row-{new_tag}")));
        dispatch(
            cx,
            &t,
            "workspace::ToggleSinceLastLookedCluster",
            json!({ "cluster": "kind-alpha" }),
        );
        render(cx, &t);
        assert!(find_dyn(cx, format!("home-since-row-{new_tag}")));
        assert!(find_dyn(cx, format!("home-since-open-{new_tag}")));
        assert!(find_dyn(cx, format!("home-since-recording-{new_tag}")));
        assert!(find_dyn(cx, format!("home-since-ack-{new_tag}")));
        assert!(!find_dyn(cx, format!("home-since-row-{old_tag}")));
        // Folded again for the other layout.
        dispatch(
            cx,
            &t,
            "workspace::ToggleSinceLastLookedCluster",
            json!({ "cluster": "kind-alpha" }),
        );
        render(cx, &t);
        assert!(!find_dyn(cx, format!("home-since-row-{new_tag}")));
    }

    // Acknowledging via the existing inbox acknowledge clears the strip.
    dispatch(
        cx,
        &t,
        "workspace::AcknowledgeAlert",
        json!({ "tag": new_tag }),
    );
    t.workspace.update(cx, |_, cx| cx.notify());
    render(cx, &t);

    assert!(!shown(cx, &t, "home-since-last-looked"));
    cx.read_global::<Alerts, _>(|alerts, cx| {
        let recent = alerts.0.read(cx).view_state().recent;
        let acked = recent.iter().find(|r| r.tag == new_tag).unwrap();
        assert!(acked.acknowledged);
    });
}

/// Every context of the test workspace kept watching on its own route, waiting for a sign-in
/// through the plugin run its entry in `runs` names: (cluster, command, source, execution).
fn keep_watching_plugins(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    runs: &[(&str, &str, u64, u64)],
) {
    t.model.update(cx, |model, cx| {
        let mut views = BTreeMap::new();
        let mut settings = (*model.settings).clone();
        settings.watched_clusters.clear();
        for (cluster, command, source, execution) in runs {
            let summary = model.clusters.iter().find(|c| c.info.name == *cluster);
            let route = summary.and_then(|c| c.info.grant_server()).unwrap();
            settings
                .watched_clusters
                .push(WatchedCluster::new(*cluster, &route));
            let view = KeepWatchView {
                command: Some((*command).to_owned()),
                credential: Some(SharedCredential {
                    source: *source,
                    execution: *execution,
                }),
                route: Some(route),
                ..plugin_view(KeepWatching::SignInNeeded, BackgroundSignIn::Off)
            };
            views.insert((*cluster).to_owned(), view);
        }
        model.settings = Arc::new(settings);
        model.set_keep_watching_for_test(views);
        cx.notify();
    });
}

fn sign_ins(cx: &mut TestAppContext, t: &TestWorkspace) -> HomeSignInsState {
    render(cx, t);
    let Main::Home { sign_ins, .. } = state(cx, t).main else {
        panic!("not the home screen");
    };
    *sign_ins
}

/// A workspace on Home with three clusters, none selected.
async fn three_clusters(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let contexts: String = ["one", "two", "three"]
        .iter()
        .map(|name| format!("- name: {name}\n  context:\n    cluster: {name}\n    user: {name}\n"))
        .collect();
    let clusters: String = ["one", "two", "three"]
        .iter()
        .map(|name| format!("- name: {name}\n  cluster:\n    server: https://{name}.example\n"))
        .collect();
    let users: String = ["one", "two", "three"]
        .iter()
        .map(|name| format!("- name: {name}\n  user: {{}}\n"))
        .collect();
    let yaml = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n{clusters}users:\n{users}contexts:\n{contexts}"
    );
    open_workspace_with(cx, dir, |dir, _| {
        let path = dir.join("three-clusters");
        std::fs::write(&path, yaml).unwrap();
        vec![path]
    })
    .await
}

// covers UP-123: clusters signing in with one exec definition share one Sign in, which names them
// and their command. One with another definition is in no group with them (#1306).
#[gpui_kit::test]
async fn clusters_sharing_a_credential_sign_in_together(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = three_clusters(cx, dir.path()).await;
    keep_watching_plugins(
        cx,
        &t,
        &[
            ("one", "gke-auth", 1, 1),
            ("two", "gke-auth", 1, 1),
            ("three", "aws eks", 2, 2),
        ],
    );

    let shown_ins = sign_ins(cx, &t);
    assert_eq!(shown_ins.groups.len(), 1, "{shown_ins:?}");
    let (label, text) = &shown_ins.groups[0];
    assert_eq!(label, "Sign in to these 2");
    assert!(
        text.contains("Runs gke-auth once for one and two,"),
        "{text}"
    );
    assert!(!text.contains("three"), "{text}");
    assert!(shown(cx, &t, "home-sign-ins-0"));
    for cluster in ["one", "two", "three"] {
        assert!(offers_sign_in(cx, &t, cluster), "{cluster} keeps its own");
    }

    // One source, run another way for the third: in the group, but not under its first consent.
    keep_watching_plugins(
        cx,
        &t,
        &[
            ("one", "aws one", 1, 1),
            ("two", "aws one", 1, 1),
            ("three", "aws three", 1, 3),
        ],
    );
    let (label, text) = sign_ins(cx, &t).groups.remove(0);
    assert_eq!(label, "Sign in to these 3");
    assert!(
        text.contains("Runs aws one once for one and two,"),
        "{text}"
    );
    assert!(text.contains("Asks again before three,"), "{text}");

    // A group of one is that cluster's own Sign in once.
    keep_watching_plugins(cx, &t, &[("one", "aws", 1, 1), ("three", "aws", 2, 2)]);
    assert!(sign_ins(cx, &t).groups.is_empty());
}

// While the queue goes on Home says where it is and offers no second one. It names the next
// consent before asking for it, and its Stop goes to the core.
#[gpui_kit::test]
async fn the_sign_in_queue_shows_its_progress_and_asks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = three_clusters(cx, dir.path()).await;
    let runs = [
        ("one", "aws one", 1, 1),
        ("two", "aws one", 1, 1),
        ("three", "aws three", 1, 3),
    ];
    keep_watching_plugins(cx, &t, &runs);
    let queue = SignInQueueView {
        id: 4,
        running: Some("one".to_owned()),
        waiting: vec!["two".to_owned(), "three".to_owned()],
        asks: None,
        finished: Vec::new(),
        stopped: None,
    };
    let set = |cx: &mut TestAppContext, queue: &SignInQueueView| {
        t.model.update(cx, |model, cx| {
            model.set_sign_in_queue_for_test(Some(queue.clone()));
            cx.notify();
        });
    };

    set(cx, &queue);
    let going = sign_ins(cx, &t);
    assert!(going.groups.is_empty(), "one queue at a time");
    assert_eq!(
        going.queue.unwrap(),
        ["Signing in to one. Then two and three."]
    );
    assert_eq!(going.asks, None);
    assert!(!shown(cx, &t, "home-sign-ins-allow"));

    let target = SignInTarget {
        cluster: "three".to_owned(),
        server: "https://three.example".to_owned(),
        definition: Some(1),
        shown: Some(7),
    };
    let asking = SignInQueueView {
        running: None,
        waiting: vec!["three".to_owned()],
        asks: Some(SignInAsk {
            command: "aws three".to_owned(),
            targets: vec![target],
            again: false,
        }),
        finished: vec![("two".to_owned(), SignInResult::Failed)],
        ..queue.clone()
    };
    set(cx, &asking);
    let asks = sign_ins(cx, &t);
    assert_eq!(
        asks.queue.unwrap(),
        [
            "Next runs aws three once for three.",
            "Sign-in failed for two."
        ]
    );
    assert_eq!(asks.asks.as_deref(), Some("Sign in to three"));
    assert!(shown(cx, &t, "home-sign-ins-allow"));

    dispatch(cx, &t, "workspace::StopHomeSignIns", json!(null));
    t.model.read_with(cx, |model, _| {
        assert!(matches!(
            model.sent.last(),
            Some(flint_core::Command::StopSignInQueue(4))
        ));
    });

    let stopped = SignInQueueView {
        waiting: Vec::new(),
        asks: None,
        stopped: Some("\"three\" changed.".to_owned()),
        ..asking
    };
    set(cx, &stopped);
    let over = sign_ins(cx, &t);
    assert_eq!(
        over.queue.unwrap()[0],
        "Stopped, and nothing more runs. \"three\" changed."
    );
    assert_eq!(over.groups.len(), 1, "what still needs it is offered again");
}
