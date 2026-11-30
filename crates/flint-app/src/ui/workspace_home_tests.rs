//! View tests for the fleet home screen (#806): shown on launch and from the sidebar's Home
//! entry, cards only for the clusters kept watching, and the active cluster kept meanwhile.

use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching, WatchedCluster};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use crate::ui::registry;
#[cfg(feature = "automation")]
use crate::ui::support_tests::serve_pods;
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace};
use crate::ui::view_state::{AppState, HomeCardState, HomeRowState, Main};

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

// Clusters kept watching get a card, in sidebar order, saying whether they watch or need a
// sign-in; the rest stay in the list.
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
    } = state(cx, &t).main
    else {
        panic!("not the home screen");
    };
    assert_eq!(unwatched, [row("kind-alpha", true)]);
    assert_eq!(problems.not_covered, ["kind-beta"]);
    assert_eq!(watched.len(), 1);
    let HomeCardState {
        cluster, status, ..
    } = &watched[0];
    assert_eq!((cluster.as_str(), *status), ("kind-beta", "sign-in needed"));
    assert!(shown(cx, &t, "home-card-kind-beta"));
    assert!(shown(cx, &t, "home-open-kind-beta"));
    assert!(!shown(cx, &t, "home-no-watched"));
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
    t.press(cx, "down");
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
}

/// A watched cluster's view that signs in through an exec plugin.
fn plugin_view(status: KeepWatching, sign_in: BackgroundSignIn) -> KeepWatchView {
    KeepWatchView {
        sign_in,
        command: Some("plugin".to_owned()),
        shown_sign_in: Some(7),
        ..view(status)
    }
}

/// `kind-beta` kept watching with `view`, its Keep Watching turned on for the route it has now.
fn keep_watching_beta(cx: &mut TestAppContext, t: &TestWorkspace, view: KeepWatchView) {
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
    let views = BTreeMap::from([("kind-beta".to_owned(), view)]);
    t.model.update(cx, |model, cx| {
        let mut settings = (*model.settings).clone();
        settings.watched_clusters = vec![WatchedCluster {
            context: "kind-beta".to_owned(),
            server: route.to_owned(),
        }];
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

    t.press(cx, "down");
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
        assert_eq!(ws.home.reselect.as_deref(), Some("kind-alpha"));
    });
    settled(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.reselect.is_none(), "asked again")
    });
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
}

// A click on the active cluster's problem, while an earlier click's activation is still out,
// opens at once and is not moved away by that activation.
#[cfg(feature = "automation")]
#[gpui_kit::test]
async fn a_click_on_the_active_cluster_wins_over_an_activation_still_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    select(cx, &t, "kind-alpha").await;
    serve_pods(cx, &t);
    begin(cx, &t, "kind-beta");
    begin(cx, &t, "kind-alpha");
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none(), "opened at once");
        assert_eq!(ws.home.reselect.as_deref(), Some("kind-alpha"));
    });
    settled(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
}

// Opening Home ends a waiting click and the pick to ask again.
#[gpui_kit::test]
async fn navigating_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    begin(cx, &t, "kind-beta");
    t.workspace
        .update(cx, |ws, _| ws.home.activating("kind-alpha"));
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
