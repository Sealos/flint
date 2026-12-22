//! Tests for running with no window while clusters are kept watching: the decision, the notice,
//! and a window coming back.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use flint_core::ClusterId;
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use gpui_kit::{AppContext as _, Empty, IntoElement, Render, TestAppContext, WindowOptions};

use super::background::{
    self, Kept, LastWindow, NOTICE_TAG, after_last_window, kept_watching, notice,
};
use super::closing::Quits;
use super::support_tests::{TestWorkspace, open_workspace};
use crate::notifications::{DeliveryError, Notification, NotificationSender};

const ONE: Kept = Kept {
    watching: 1,
    blocked: 0,
};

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
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    }
}

pub(super) fn views(statuses: &[(&str, KeepWatching)]) -> BTreeMap<ClusterId, KeepWatchView> {
    statuses
        .iter()
        .map(|(name, status)| (ClusterId::from(*name), view(*status)))
        .collect()
}

// Watching, or paused until a kubeconfig file reads again, keeps Flint running; a cluster that
// waits for a sign-in, or is off, does not.
#[test]
fn only_clusters_still_kept_watching_count() {
    use KeepWatching::*;
    assert_eq!(kept_watching(&views(&[])), 0);
    assert_eq!(
        kept_watching(&views(&[
            ("a", Watching),
            ("b", Paused),
            ("c", SignInNeeded),
            ("d", NeedsConfirming),
            ("e", Off),
        ])),
        2
    );
}

// With watches, closing the last window keeps Flint running; with none, it quits. With no way to
// bring a window back, it quits too.
#[test]
fn watches_keep_flint_running_and_none_quits() {
    let kept = |watching, blocked| Kept { watching, blocked };
    assert_eq!(after_last_window(kept(0, 0), true), LastWindow::Quit);
    for some in [kept(1, 0), kept(3, 1), kept(0, 2)] {
        assert_eq!(after_last_window(some, true), LastWindow::KeepRunning(some));
        assert_eq!(after_last_window(some, false), LastWindow::Quit);
    }
}

#[test]
fn an_off_selection_is_released_even_with_a_saved_watch() {
    use super::background::released_on_close;
    let off = view(KeepWatching::Off);
    let unsaved = KeepWatchView {
        saved: false,
        ..off.clone()
    };
    assert!(released_on_close(None));
    assert!(released_on_close(Some(&unsaved)));
    assert!(
        released_on_close(Some(&off)),
        "saved on, off for the session"
    );
    let session = KeepWatchView {
        session: Some(false),
        ..unsaved.clone()
    };
    assert!(released_on_close(Some(&session)));
    for status in [
        KeepWatching::Watching,
        KeepWatching::Paused,
        KeepWatching::NeedsConfirming,
        KeepWatching::SignInNeeded,
    ] {
        assert!(!released_on_close(Some(&view(status))));
    }
}

#[test]
fn the_notice_says_how_many_and_how_to_stop() {
    let watching = |watching| {
        notice(Kept {
            watching,
            blocked: 1,
        })
    };
    let one = watching(1);
    assert_eq!(
        one.body,
        "Flint is still watching 1 cluster in the background. Quit from the menu to stop."
    );
    assert_eq!(one.tag, NOTICE_TAG);
    assert!(watching(2).body.contains("watching 2 clusters"));
}

/// Records what it is asked to send.
#[derive(Default)]
pub(super) struct Recording(Mutex<Vec<Notification>>);

impl NotificationSender for Recording {
    fn prepare(&self) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn send(&self, notification: &Notification) -> Result<(), DeliveryError> {
        self.0.lock().unwrap().push(notification.clone());
        Ok(())
    }
}

struct Blank;

impl Render for Blank {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl IntoElement {
        Empty
    }
}

/// The workspace, with [`background::install`] as the app runs it; a reopen opens a blank
/// window.
pub(super) async fn installed(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    statuses: &[(&str, KeepWatching)],
) -> (TestWorkspace, Arc<Recording>) {
    let t = open_workspace(cx, dir).await;
    let watched = views(statuses);
    t.model
        .update(cx, |model, _| model.set_keep_watching_for_test(watched));
    let sender = Arc::new(Recording::default());
    let model = t.model.clone();
    let sending = sender.clone();
    cx.update(|cx| {
        background::install(
            model,
            sending,
            |cx| {
                cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Blank))
                    .unwrap();
            },
            true,
            cx,
        )
    });
    (t, sender)
}

pub(super) fn close_all(cx: &mut TestAppContext) {
    for window in cx.windows() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
    cx.run_until_parked();
}

fn quits(cx: &mut TestAppContext) -> usize {
    cx.update(|cx| cx.try_global::<Quits>().map_or(0, |q| q.0))
}

// A cluster kept watching keeps Flint running with no window, the notice is posted once per run,
// and showing a window opens one again.
#[gpui_kit::test]
async fn closing_the_last_window_while_watching_runs_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_t, sender) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;

    close_all(cx);
    assert!(cx.windows().is_empty());
    assert_eq!(quits(cx), 0, "Flint runs on");
    let sent = sender.0.lock().unwrap().clone();
    assert_eq!(sent, [notice(ONE)], "the notice is posted");
    let state = cx.update(|cx| background::view_state(cx));
    assert_eq!(state.windows, 0);
    assert_eq!(state.watching, 1);
    assert_eq!(state.notice.as_deref(), Some(notice(ONE).body.as_str()));
    assert_eq!(state.delivery, "accepted");

    cx.update(background::show_window);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "a window comes back");
    // Showing again brings that window forward: no second one.
    cx.update(background::show_window);
    assert_eq!(cx.windows().len(), 1);

    close_all(cx);
    assert_eq!(quits(cx), 0);
    assert_eq!(sender.0.lock().unwrap().len(), 1, "once per run");
}

// The core's a_disconnect_keeps_off_for_the_session_and_the_saved_choice covers
// preservation of the session override. Check the last-window path sends that disconnect.
#[gpui_kit::test]
async fn closing_releases_a_selection_with_a_session_off(cx: &mut TestAppContext) {
    use gpui_kit::test::TestAppContextExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-beta", KeepWatching::Watching)]).await;
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, flint_core::ConnectionState::Connecting)
    })
    .await;
    let mut choices = views(&[
        ("kind-alpha", KeepWatching::Off),
        ("kind-beta", KeepWatching::Watching),
    ]);
    choices.get_mut("kind-alpha").unwrap().session = Some(false);
    t.model
        .update(cx, |model, _| model.set_keep_watching_for_test(choices));
    close_all(cx);
    assert_eq!(quits(cx), 0);
    cx.update(background::show_window);
    let window = cx.windows()[0];
    cx.wait_for(window, std::time::Duration::from_secs(5), move |_, cx| {
        let model = t.model.read(cx);
        model.active.is_none()
            && model.clusters.iter().any(|c| {
                c.info.name == "kind-alpha"
                    && matches!(c.state, flint_core::ConnectionState::Disconnected)
            })
    })
    .await;
}

// covers UP-159: with every watch waiting for a sign-in, Flint runs on so the menu bar can say
// so, and the notice does not claim that anything is watched.
#[gpui_kit::test]
async fn closing_the_last_window_with_every_watch_blocked_runs_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let blocked = [
        ("kind-alpha", KeepWatching::SignInNeeded),
        ("kind-beta", KeepWatching::NeedsConfirming),
    ];
    let (_t, sender) = installed(cx, dir.path(), &blocked).await;
    close_all(cx);
    assert_eq!(quits(cx), 0, "Flint runs on");
    let sent = sender.0.lock().unwrap().clone();
    assert_eq!(
        sent[0].body,
        "Monitoring is blocked for 2 clusters. Open Flint to see why, or quit from the menu to stop."
    );
}

// With nothing kept watching, closing the last window quits, as before, and posts nothing.
#[gpui_kit::test]
async fn closing_the_last_window_with_nothing_watched_quits(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_t, sender) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Off)]).await;

    close_all(cx);
    assert_eq!(quits(cx), 1);
    assert!(sender.0.lock().unwrap().is_empty());
}

// Quit from a menu, the palette or the tray, with a window open and a cluster kept watching, asks
// first, saying watching stops; confirming quits.
#[gpui_kit::test]
async fn quitting_while_watching_asks_first(cx: &mut TestAppContext) {
    use gpui_kit::test::TestAppContextExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;
    cx.update(|cx| cx.dispatch_action(&super::registry::Quit));
    cx.wait_for(t.window, super::support_tests::WAIT, |window, cx| {
        super::confirm::any_open(window, cx)
    })
    .await;
    let workspace = t.workspace.clone();
    let dialog = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).dialog)
        })
        .unwrap()
        .expect("a dialog is open");
    assert_eq!(dialog.title, "Quit Flint?");
    assert!(
        dialog
            .text
            .contains("stops watching 1 cluster in the background"),
        "{}",
        dialog.text
    );
    assert_eq!(quits(cx), 0, "nothing quits before the answer");
    t.dispatch(cx, "ui::Confirm", serde_json::Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(quits(cx), 1);
}

/// The quit shortcut's message, if it shows.
fn quit_message(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.find(cx, "quit-again")
        .map(|message| message.label().expect("the message has a name").to_owned())
}

/// The text of the quit question, once it is open.
async fn quit_question(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    use gpui_kit::test::TestAppContextExt as _;
    cx.wait_for(t.window, super::support_tests::WAIT, |window, cx| {
        super::confirm::any_open(window, cx)
    })
    .await;
    let workspace = t.workspace.clone();
    let dialog = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).dialog)
        })
        .unwrap()
        .expect("a dialog is open");
    assert_eq!(dialog.title, "Quit Flint?");
    dialog.text
}

fn pass_a_moment(cx: &mut TestAppContext) {
    cx.executor()
        .advance_clock(super::quit_prompt::SHOWN_FOR / 4);
}

// covers UP-42, UP-159: with only kept watches to stop, the quit shortcut's message says how many
// instead of asking, and the second press quits.
#[gpui_kit::test]
async fn the_quit_key_says_watching_stops(cx: &mut TestAppContext) {
    use KeepWatching::Watching;
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[]).await;
    let key = super::registry::key_hint("secondary-q");
    let cases: [(&[_], &str); 2] = [
        (&[("kind-alpha", Watching)], "1 cluster"),
        (
            &[("kind-alpha", Watching), ("kind-beta", Watching)],
            "2 clusters",
        ),
    ];
    for (quit, (statuses, clusters)) in cases.into_iter().enumerate() {
        t.model.update(cx, |model, _| {
            model.set_keep_watching_for_test(views(statuses));
        });
        t.press_key_of(cx, "flint::Quit");
        assert_eq!(
            quit_message(cx, &t),
            Some(format!(
                "Press {key} again to quit and stop watching {clusters}"
            ))
        );
        assert!(!t.has_dialog(cx));
        assert_eq!(quits(cx), quit);

        pass_a_moment(cx);
        t.press_key_of(cx, "flint::Quit");
        assert_eq!(quits(cx), quit + 1);
        assert!(!t.has_dialog(cx), "no question");
    }
}

// covers UP-42: with a shell running too, the first press opens the question, kept watches
// included. One that starts between the presses is asked about on the second.
#[gpui_kit::test]
async fn the_quit_key_asks_when_more_than_watching_ends(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;
    t.press_key_of(cx, "flint::Quit");
    assert!(quit_message(cx, &t).is_some());
    let (_, _shell) = super::support_tests::open_fake_shell(cx, &t);
    // On Linux a focused shell keeps Ctrl-Q.
    t.focus_workspace(cx);

    for press in ["second", "first"] {
        pass_a_moment(cx);
        t.press_key_of(cx, "flint::Quit");
        let text = quit_question(cx, &t).await;
        assert!(text.contains("1 shell"), "{press}: {text}");
        assert!(
            text.contains("stops watching 1 cluster in the background"),
            "{press}: {text}"
        );
        assert_eq!(quit_message(cx, &t), None, "{press}");
        t.dispatch(cx, "ui::Cancel", serde_json::Value::Null)
            .unwrap();
        t.wait_for_no_confirmation(cx).await;
        assert_eq!(quits(cx), 0, "{press}");
    }
}

// covers UP-42: a cluster kept watching since the message came is not in it, so the second press
// asks.
#[gpui_kit::test]
async fn the_quit_key_asks_about_watching_it_did_not_mention(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[]).await;
    t.press_key_of(cx, "flint::Quit");
    assert!(quit_message(cx, &t).is_some());
    t.model.update(cx, |model, _| {
        model.set_keep_watching_for_test(views(&[("kind-alpha", KeepWatching::Watching)]));
    });
    pass_a_moment(cx);
    t.press_key_of(cx, "flint::Quit");
    let text = quit_question(cx, &t).await;
    assert!(text.contains("stops watching 1 cluster"), "{text}");
    assert_eq!(quits(cx), 0);
}

fn explicit_quit(cx: &mut TestAppContext) {
    cx.update(|cx| cx.dispatch_action(&super::registry::Quit));
    cx.run_until_parked();
}

// covers UP-42, UP-159: while Quit's question is open the shortcut does nothing: no message over
// it, and no way past it.
#[gpui_kit::test]
async fn the_quit_key_does_nothing_over_the_quit_question(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;
    explicit_quit(cx);
    quit_question(cx, &t).await;
    for _ in 0..3 {
        t.press_key_of(cx, "flint::Quit");
        assert_eq!(quit_message(cx, &t), None);
        pass_a_moment(cx);
    }
    assert_eq!(quits(cx), 0);
    t.dispatch(cx, "ui::Cancel", serde_json::Value::Null)
        .unwrap();
    t.wait_for_no_confirmation(cx).await;
    assert!(!t.has_dialog(cx), "one question, answered once");
}

// covers UP-42, UP-159: Quit's question takes the shortcut's message away, so after Cancel the
// shortcut starts over.
#[gpui_kit::test]
async fn cancelling_quit_starts_the_quit_key_over(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;
    t.press_key_of(cx, "flint::Quit");
    assert!(quit_message(cx, &t).is_some());
    explicit_quit(cx);
    quit_question(cx, &t).await;
    assert_eq!(quit_message(cx, &t), None);
    t.dispatch(cx, "ui::Cancel", serde_json::Value::Null)
        .unwrap();
    t.wait_for_no_confirmation(cx).await;

    cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    t.press_key_of(cx, "flint::Quit");
    assert_eq!(quits(cx), 0, "a first press again");
    assert!(quit_message(cx, &t).is_some());
    pass_a_moment(cx);
    t.press_key_of(cx, "flint::Quit");
    assert_eq!(quits(cx), 1);
}

// Closing one of two windows is not closing the last.
#[gpui_kit::test]
async fn closing_another_window_neither_quits_nor_notices(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, sender) = installed(cx, dir.path(), &[]).await;
    let other = cx
        .update(|cx| cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Blank)))
        .unwrap();
    other
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(quits(cx), 0);
    assert!(sender.0.lock().unwrap().is_empty());
    drop(t);
}
