//! View tests for Disconnect: it asks only while a live shell would end, says what ends and
//! whether the cluster stays watched, and keeps an open set when its selected member leaves.

use std::collections::BTreeMap;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::{ConnectionState, Event};
use gpui_kit::TestAppContext;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestAppContextExt as _;
use serde_json::json;

use super::super::super::dock_model::LiveSessions;
use super::super::super::support_tests::{TestWorkspace, WAIT, open_fake_shell_in, open_workspace};
use super::{confirm_dialog, done_note, stays_watched};

const DISCONNECT: &str = "workspace::DisconnectCluster";

#[test]
fn the_confirmation_says_what_ends_and_that_it_stays_disconnected() {
    let live = LiveSessions { shells: 1, logs: 2 };
    let dialog = confirm_dialog("prod", live, "", false);
    assert_eq!(dialog.title, "Disconnect prod?");
    assert!(dialog.text.contains("1 shell and 2 log streams"));
    assert!(dialog.text.contains(
        "output stays in the dock, and they do not come back by themselves. A command still \
         running in the shell may go on in the pod. "
    ));
    assert!(dialog.text.contains("until you select it again"));
    assert!(!dialog.text.contains("watched"));
    assert!(dialog.default_cancel, "Enter must not end a shell");
}

#[test]
fn the_note_names_what_ended() {
    assert_eq!(
        done_note("dev", LiveSessions::default(), false),
        "Disconnected dev. Select it to connect again."
    );
    let note = done_note("dev", LiveSessions { shells: 0, logs: 1 }, false);
    assert!(note.contains("closed 1 log stream"), "{note}");
    assert!(!note.contains("may go on"), "{note}");
    let note = done_note("dev", LiveSessions { shells: 2, logs: 0 }, false);
    assert_eq!(
        note,
        "Disconnected dev and closed 2 shells. The output stays in the dock. Commands still \
         running in the shells may go on in the pods. Select it to connect again."
    );
}

// A cluster whose saved Keep Watching is on: the confirmation and the note say it stays watched
// in the background, and how to stop that.
#[test]
fn a_watched_cluster_is_said_to_stay_watched() {
    let live = LiveSessions { shells: 1, logs: 0 };
    let dialog = confirm_dialog("prod", live, "", true);
    assert!(
        dialog.text.contains("Keep Watching stays on for"),
        "{}",
        dialog.text
    );
    assert!(dialog.text.contains("Stop Watching"), "{}", dialog.text);
    assert!(
        !dialog.text.contains("stays disconnected"),
        "{}",
        dialog.text
    );
    assert_eq!(
        done_note("dev", LiveSessions::default(), true),
        "Disconnected dev. Keep Watching stays on for dev in the background. \
         Choose Stop Watching to stop that. Select it to connect again."
    );
}

fn view(saved: bool, session: Option<bool>) -> KeepWatchView {
    KeepWatchView {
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
        session,
        saved,
        route: None,
        grant_route: None,
        credential: None,
    }
}

// Only the saved choice outlasts a disconnect: on for the session alone does not, and off for
// the session keeps it off.
#[test]
fn only_the_saved_choice_stays_watched() {
    assert!(stays_watched(Some(&view(true, None))));
    assert!(
        !stays_watched(Some(&view(false, Some(true)))),
        "for the session alone"
    );
    assert!(
        stays_watched(Some(&view(true, Some(true)))),
        "the session's choice ends, the saved one goes on"
    );
    assert!(!stays_watched(Some(&view(true, Some(false)))));
    assert!(!stays_watched(Some(&view(false, None))));
    assert!(!stays_watched(None));
}

fn watched(cx: &mut TestAppContext, t: &TestWorkspace, saved: bool, session: Option<bool>) {
    let views: BTreeMap<String, KeepWatchView> =
        BTreeMap::from([("kind-alpha".to_owned(), view(saved, session))]);
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views);
        cx.notify();
    });
}

// Disconnecting the selected cluster whose saved Keep Watching is on says it stays watched. Once
// it is in the background, there is nothing to disconnect; one kept for the session alone still
// can be.
#[gpui_kit::test]
async fn a_watched_cluster_says_it_stays_watched(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    watched(cx, &t, true, None);

    t.dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap();
    cx.run_until_parked();
    let note = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error.clone())
        .expect("a note");
    assert!(note.contains("Keep Watching stays on for"), "{note}");

    t.feed(cx, Event::ActiveChanged(None));
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-alpha".into(),
            state: ConnectionState::Disconnected,
        },
    );
    let error = t
        .dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap_err();
    assert!(error.to_string().contains("not connected"), "{error}");

    watched(cx, &t, false, Some(true));
    t.dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap();
    cx.run_until_parked();
    let note = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error.clone())
        .expect("a note");
    assert!(!note.contains("watched"), "{note}");
}

#[gpui_kit::test]
async fn a_live_shell_is_asked_about_and_cancel_keeps_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let (tab, _fake) = open_fake_shell_in(cx, &t, "web");

    t.dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    t.dispatch(cx, "ui::Cancel", serde_json::Value::Null)
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
        .await;

    let live = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock_view();
        let dock = dock.read(cx);
        assert!(dock.tab(tab).is_some());
        dock.live_sessions_on("kind-alpha", cx)
    });
    assert_eq!(live.shells, 1, "the shell goes on");
}

#[gpui_kit::test]
async fn confirming_ends_the_shell_and_keeps_its_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let (tab, _fake) = open_fake_shell_in(cx, &t, "web");

    t.dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    t.dispatch(cx, "ui::Confirm", serde_json::Value::Null)
        .unwrap();
    cx.run_until_parked();

    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock_view();
        let dock = dock.read(cx);
        let item = dock.tab(tab).expect("the output stays").item(cx);
        assert_eq!(item.tab_status_text(), "disconnected", "no context change");
        assert_eq!(dock.live_sessions_on("kind-alpha", cx).shells, 0);
    });
}

#[gpui_kit::test]
async fn the_selected_member_leaves_and_its_set_stays_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.dispatch(
        cx,
        "cluster_sets::ToggleClusterPicking",
        serde_json::Value::Null,
    )
    .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(
        cx,
        "cluster_sets::OpenPickedClusters",
        serde_json::Value::Null,
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    t.feed(cx, Event::ActiveChanged(Some("kind-alpha".into())));

    t.dispatch(cx, DISCONNECT, json!({ "cluster": "kind-alpha" }))
        .unwrap();
    t.feed(cx, Event::ActiveChanged(None));
    cx.run_until_parked();

    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.sets.is_open(), "the other member's rows stay");
        assert!(ws.sets.member_disconnected("kind-alpha"));
        assert!(!ws.sets.member_disconnected("kind-beta"));
    });
}

#[gpui_kit::test]
async fn with_nothing_running_it_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Disconnected,
        },
    );
    let error = t
        .dispatch(cx, DISCONNECT, json!({ "cluster": "kind-beta" }))
        .unwrap_err();
    assert!(error.to_string().contains("not connected"), "{error}");
}

// covers #270: a sidebar cluster with a live shell open on it carries a badge saying so, and
// loses it once the shell ends.
#[gpui_kit::test]
async fn a_cluster_with_a_live_shell_carries_a_badge(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let badge = |cx: &mut TestAppContext, cluster: &str| {
        t.find(cx, format!("cluster-live-{cluster}"))
            .map(|found| found.label().unwrap_or_default().to_owned())
    };
    assert_eq!(badge(cx, "kind-alpha"), None, "nothing open");
    let (_tab, mut fake) = open_fake_shell_in(cx, &t, "web");
    cx.run_until_parked();
    let said = badge(cx, "kind-alpha").expect("a badge");
    assert!(
        said.starts_with("1 live: 1 shell open on this cluster"),
        "{said}"
    );
    assert_eq!(badge(cx, "kind-beta"), None, "only the cluster it runs on");
    fake.set_state(flint_core::ExecState::Exited { code: Some(0) });
    cx.run_until_parked();
    assert_eq!(badge(cx, "kind-alpha"), None, "an ended shell is not live");
}
