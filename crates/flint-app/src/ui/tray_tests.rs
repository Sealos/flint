use flint_core::problem_objects::SeverityCounts;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};

use super::{Choice, Icon, SignInRow, State, Stopped, alert_center, rebuild_sign_in_rows};
use crate::ui::closing::Quits;
use crate::ui::support_tests::{open_fake_shell_in, open_workspace};
use crate::ui::watch_gaps::SettingsProblem;

fn counts(critical: u32, warning: u32, incomplete: bool) -> SeverityCounts {
    SeverityCounts {
        critical,
        warning,
        incomplete,
    }
}

fn rows(clusters: &[&str]) -> Vec<SignInRow> {
    let row = |cluster: &&str| SignInRow {
        cluster: (*cluster).to_owned(),
        label: (*cluster).to_owned(),
    };
    clusters.iter().map(row).collect()
}

/// [`super::state`] with nothing stopped but by sign-ins.
fn state(
    watching: usize,
    checked: impl Iterator<Item = SeverityCounts>,
    sign_in: Vec<SignInRow>,
) -> Option<State> {
    super::state(watching, checked, sign_in, Stopped::default())
}

// covers UP-159: with nothing watched and something meant to be, the item stays and says why.
#[test]
fn blocked_watches_keep_the_item_and_say_why() {
    let blocked = |sign_in: &[&str], stopped| {
        super::state(0, std::iter::empty(), rows(sign_in), stopped).map(|state| {
            assert_eq!(state.icon, Icon::Blocked);
            assert_eq!(state.count, "!");
            assert_eq!(state.sign_in, rows(sign_in));
            state.summary
        })
    };
    assert_eq!(blocked(&[], Stopped::default()), None);
    assert_eq!(
        blocked(&["alpha", "beta"], Stopped::default()).unwrap(),
        "Flint · Monitoring blocked · 2 clusters need sign-in"
    );
    let missing = Stopped {
        missing: 1,
        ..Stopped::default()
    };
    assert_eq!(
        blocked(&["alpha"], missing).unwrap(),
        "Flint · Monitoring blocked · 1 cluster needs sign-in · 1 cluster not in kubeconfig"
    );
    // What Home calls "not listed" is not said to be gone here.
    let unlisted = Stopped {
        unlisted: 2,
        ..Stopped::default()
    };
    assert_eq!(
        blocked(&[], unlisted).unwrap(),
        "Flint · Monitoring blocked · 2 clusters not listed"
    );
    let settings = |problem| Stopped {
        settings: Some(problem),
        by_settings: Some(1),
        ..Stopped::default()
    };
    assert_eq!(
        blocked(&[], settings(SettingsProblem::Invalid)).unwrap(),
        "Flint · Monitoring blocked · settings.toml can't be read"
    );
    assert!(
        blocked(&[], settings(SettingsProblem::RestartNeeded))
            .unwrap()
            .contains("restart Flint")
    );

    // Beside a quiet watched cluster, a missing one is never a green zero.
    let mixed = super::state(1, [counts(0, 0, false)].into_iter(), rows(&[]), missing).unwrap();
    assert_eq!(mixed.icon, Icon::NotChecked);
    assert_eq!(mixed.summary, "Flint · Not checked · 1 cluster not checked");
}

// covers UP-159: a sign-in row opens a window on that cluster's row on Home, and selects nothing.
#[gpui_kit::test]
async fn a_sign_in_row_opens_home_at_its_cluster(cx: &mut TestAppContext) {
    use crate::ui::background_tests::installed;
    use flint_core::keep_watching::KeepWatching::SignInNeeded;

    let dir = tempfile::tempdir().unwrap();
    let statuses = [("kind-alpha", SignInNeeded), ("kind-beta", SignInNeeded)];
    let (t, _) = installed(cx, dir.path(), &statuses).await;
    t.dispatch(cx, "recordings::ShowRecordings", serde_json::Value::Null)
        .unwrap();
    cx.update(|cx| Choice::SignIn("kind-beta".to_owned()).perform(cx));
    cx.run_until_parked();
    assert!(t.find(cx, "home-attention-kind-beta").is_some());
    assert_eq!(
        t.find(cx, "home-open-kind-beta").unwrap().focused(),
        Some(true),
        "on Open, never on a sign-in"
    );
    assert_eq!(t.model.read_with(cx, |m, _| m.active.clone()), None);
    let sent = t.model.read_with(cx, |m, _| m.sent.len());
    assert_eq!(sent, 0, "the core is asked for nothing");
}

// covers UP-159: under a dialog Home would open behind it and take its keys, so the row says to close
// it first, as Alerts does.
#[gpui_kit::test]
async fn a_sign_in_row_stays_out_from_behind_a_dialog(cx: &mut TestAppContext) {
    use crate::ui::background_tests::installed;
    use flint_core::keep_watching::KeepWatching::{SignInNeeded, Watching};
    use gpui_kit::component::WindowExt as _;
    use serde_json::Value;

    for settings in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let statuses = [("kind-alpha", Watching), ("kind-beta", SignInNeeded)];
        let (t, _) = installed(cx, dir.path(), &statuses).await;
        t.dispatch(cx, "recordings::ShowRecordings", Value::Null)
            .unwrap();
        if settings {
            t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
        } else {
            cx.update(|cx| cx.dispatch_action(&crate::ui::registry::Quit));
        }
        cx.run_until_parked();
        let state = |cx: &mut TestAppContext| {
            cx.update_window(t.window, |_, window, cx| {
                (window.has_active_dialog(cx), window.focused(cx))
            })
            .unwrap()
        };
        let before = state(cx);
        assert!(before.0, "a dialog is open");
        cx.update(|cx| Choice::SignIn("kind-beta".to_owned()).perform(cx));
        cx.run_until_parked();
        assert!(state(cx) == before, "the dialog keeps the keys");
        assert!(t.find(cx, "home-attention-kind-beta").is_none());
        let said = t.model.read_with(cx, |m, _| m.last_error.clone());
        assert_eq!(
            said.as_deref(),
            Some("Close the open dialog to show this cluster.")
        );
        crate::ui::background_tests::close_all(cx);
    }
}

// covers UP-159: with settings.toml unreadable since launch nobody knows what else was meant to be
// watched, so a quiet cluster watched for this session is no all-clear.
#[test]
fn an_unknown_number_of_stopped_watches_is_no_all_clear() {
    let unknown = Stopped {
        settings: Some(SettingsProblem::Invalid),
        ..Stopped::default()
    };
    let quiet = super::state(1, [counts(0, 0, false)].into_iter(), rows(&[]), unknown).unwrap();
    assert_eq!((quiet.icon, quiet.count.as_str()), (Icon::NotChecked, "?"));
    assert_eq!(
        quiet.summary,
        "Flint · Not checked · settings.toml can't be read"
    );
    let bad = super::state(1, [counts(0, 1, false)].into_iter(), rows(&[]), unknown).unwrap();
    assert_eq!((bad.icon, bad.count.as_str()), (Icon::Warning, "1+"));
}

#[test]
fn only_changed_sign_in_names_rebuild_the_menu_rows() {
    let names = rows(&["alpha", "beta"]);
    let mut next = state(1, [counts(0, 1, false)].into_iter(), names.clone()).unwrap();
    assert!(!rebuild_sign_in_rows(&names, &next));
    next.sign_in.reverse();
    assert!(rebuild_sign_in_rows(&names, &next));
    next.sign_in.clear();
    assert!(rebuild_sign_in_rows(&names, &next));
}

#[test]
fn the_item_follows_kept_watches_and_the_worst_problem() {
    let sign_in = rows(&["alpha", "beta"]);
    assert_eq!(state(0, std::iter::empty(), Vec::new()), None);

    let quiet = state(1, [counts(0, 0, false)].into_iter(), Vec::new()).unwrap();
    assert_eq!(quiet.icon, Icon::Watching);
    assert_eq!(quiet.count, "0");
    assert_eq!(quiet.summary, "Flint · Watching · 0 problems");

    // Those that wait for a sign-in are not checked, however quiet the others are.
    let waiting = state(1, [counts(0, 0, false)].into_iter(), sign_in.clone()).unwrap();
    assert_eq!(waiting.icon, Icon::NotChecked);
    assert_eq!(waiting.count, "?");
    assert_eq!(
        waiting.summary,
        "Flint · Not checked · 2 clusters not checked"
    );
    assert_eq!(waiting.sign_in, sign_in);

    let warning = counts(0, 1, false);
    let one = state(1, [warning].into_iter(), vec![]).unwrap();
    assert_eq!(one.icon, Icon::Warning);
    assert_eq!(one.summary, "Flint · Warning · 1 problem");

    let critical = counts(2, 1, true);
    for badges in [[warning, critical], [critical, warning]] {
        let worst = state(2, badges.into_iter(), vec![]).unwrap();
        assert_eq!(worst.icon, Icon::Critical);
        assert_eq!(worst.count, "4+");
        assert_eq!(worst.summary, "Flint · Critical · at least 4 problems");
    }
}

#[test]
fn a_kept_watch_that_is_not_read_is_never_a_green_zero() {
    // Paused or unreachable: no counts for it at all.
    let none = state(1, std::iter::empty(), vec![]).unwrap();
    assert_eq!(none.icon, Icon::NotChecked);
    assert_eq!(none.count, "?");
    assert_eq!(none.summary, "Flint · Not checked · 1 cluster not checked");

    let beside_a_quiet_one = state(2, [counts(0, 0, false)].into_iter(), vec![]).unwrap();
    assert_eq!(beside_a_quiet_one.icon, Icon::NotChecked);
    assert_eq!(
        beside_a_quiet_one.summary,
        "Flint · Not checked · 1 cluster not checked"
    );

    let beside_problems = state(3, [counts(0, 2, false)].into_iter(), vec![]).unwrap();
    assert_eq!(beside_problems.icon, Icon::Warning);
    assert_eq!(beside_problems.count, "2+");
    assert_eq!(
        beside_problems.summary,
        "Flint · Warning · at least 2 problems · 2 clusters not checked"
    );
}

#[test]
fn a_zero_count_keeps_its_incomplete_flag() {
    let partial = state(1, [counts(0, 0, true)].into_iter(), vec![]).unwrap();
    assert_eq!(partial.icon, Icon::Watching);
    assert_eq!(partial.count, "0+");
    assert_eq!(partial.summary, "Flint · Watching · at least 0 problems");

    // A partial cluster with nothing found still marks another cluster's exact count.
    let mixed = state(
        2,
        [counts(0, 0, true), counts(1, 0, false)].into_iter(),
        vec![],
    )
    .unwrap();
    assert_eq!(mixed.count, "1+");
    assert_eq!(mixed.summary, "Flint · Critical · at least 1 problem");
}

#[gpui_kit::test]
async fn quit_brings_the_shell_confirmation_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (_, _shell) = open_fake_shell_in(cx, &t, "web");
    VisualTestContext::from_window(t.window, cx).deactivate_window();
    assert_eq!(cx.update(|cx| cx.active_window()), None);

    cx.update(|cx| Choice::Quit.perform(cx));
    t.wait_for_element(cx, "quit-description").await;
    assert_eq!(cx.update(|cx| cx.active_window()), Some(t.window));
    assert_eq!(cx.update(|cx| cx.default_global::<Quits>().0), 0);
}

#[gpui_kit::test]
async fn quit_without_a_window_does_not_open_one(cx: &mut TestAppContext) {
    use crate::ui::background_tests::{close_all, installed};
    use flint_core::keep_watching::KeepWatching;

    let dir = tempfile::tempdir().unwrap();
    let (_t, _) = installed(cx, dir.path(), &[("kind-alpha", KeepWatching::Watching)]).await;
    close_all(cx);
    cx.update(|cx| Choice::Quit.perform(cx));
    assert!(cx.windows().is_empty());
    assert_eq!(cx.update(|cx| cx.default_global::<Quits>().0), 1);
}

#[gpui_kit::test]
async fn alerts_opens_the_view_without_an_extra_keypress(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    assert!(t.find(cx, "alerts-menu").is_some());
    cx.update(|cx| Choice::Alerts.perform(cx));
    t.wait_for_element(cx, "alerts-view").await;
}

#[gpui_kit::test]
async fn the_item_tracks_changes_even_after_the_last_window_closes(cx: &mut TestAppContext) {
    use crate::ui::background_tests::{close_all, installed, views};
    use flint_core::keep_watching::KeepWatching::*;
    use std::{cell::RefCell, rc::Rc};

    let dir = tempfile::tempdir().unwrap();
    let (t, _) = installed(cx, dir.path(), &[("kind-alpha", Watching)]).await;
    let changes = Rc::new(RefCell::new(Vec::new()));
    let recorded = changes.clone();
    cx.update(|cx| super::observe(&t.model, move |item| recorded.borrow_mut().push(item), cx));
    close_all(cx);
    assert_eq!(changes.borrow().len(), 1);
    // No feed reads it in this test, so it is kept watching but not checked.
    assert_eq!(changes.borrow()[0].as_ref().unwrap().icon, Icon::NotChecked);

    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views(&[
            ("kind-alpha", Paused),
            ("kind-beta", SignInNeeded),
            ("gamma", NeedsConfirming),
            ("delta", Off),
        ]));
        cx.notify();
    });
    let pending = changes.borrow().last().unwrap().clone().unwrap();
    assert_eq!(pending.sign_in.len(), 2);
    assert!(pending.sign_in.iter().any(|row| row.label.contains("beta")));
    assert!(
        pending
            .sign_in
            .iter()
            .any(|row| row.label.contains("gamma"))
    );

    cx.update(|cx| Choice::Open.perform(cx));
    assert_eq!(cx.windows().len(), 1);
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views(&[("kind-beta", SignInNeeded)]));
        cx.notify();
    });
    let blocked = changes.borrow().last().unwrap().clone().unwrap();
    assert_eq!(blocked.icon, Icon::Blocked);
    assert_eq!(blocked.sign_in.len(), 1);

    // It goes only when no cluster is meant to be kept watching.
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views(&[("kind-beta", Off)]));
        cx.notify();
    });
    assert_eq!(changes.borrow().last(), Some(&None));
}

#[gpui_kit::test]
async fn alerts_from_the_tray_keeps_the_alerts_view_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    cx.update(|cx| Choice::Alerts.perform(cx));
    t.wait_for_element(cx, "alerts-view").await;
    cx.update(|cx| Choice::Alerts.perform(cx));
    cx.run_until_parked();
    assert!(t.find(cx, "alerts-view").is_some());
}

#[gpui_kit::test]
async fn the_item_follows_problems_from_the_feed(cx: &mut TestAppContext) {
    use crate::ui::background_tests::views;
    use crate::ui::support_tests::{WAIT, open_workspace_with};
    use flint_core::keep_watching::KeepWatching;
    use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Options};
    use std::{cell::RefCell, rc::Rc};

    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let config = dir.join("kubeconfig");
        server.write_kubeconfig(&config, Some("demo")).unwrap();
        vec![config]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.model.update(cx, |model, _| {
        model.set_keep_watching_for_test(views(&[(CONTEXT, KeepWatching::Watching)]))
    });
    let changes = Rc::new(RefCell::new(Vec::new()));
    let recorded = changes.clone();
    cx.update(|cx| super::observe(&t.model, move |item| recorded.borrow_mut().push(item), cx));
    let shows = |summary: &str| {
        changes
            .borrow()
            .last()
            .and_then(|item| item.as_ref())
            .is_some_and(|item| item.summary.contains(summary))
    };
    let wait = async |summary: &str, cx: &mut TestAppContext| {
        let deadline = std::time::Instant::now() + WAIT;
        while !shows(summary) {
            assert!(
                std::time::Instant::now() < deadline,
                "the item never showed {summary:?}: {:?}",
                changes.borrow().last()
            );
            cx.executor()
                .timer(std::time::Duration::from_millis(20))
                .await;
            cx.run_until_parked();
        }
    };
    wait("2 problems", cx).await;
    // Only the feed changes: nothing in the model notifies.
    server.force_delete_pod("demo", "crash-loop");
    wait(" 1 problem", cx).await;
}

/// What the item says of `model` now.
fn summary(cx: &mut TestAppContext, t: &crate::ui::support_tests::TestWorkspace) -> Option<String> {
    t.model.read_with(cx, |model, _| {
        super::snapshot(model).map(|item| item.summary)
    })
}

// covers UP-159: with settings.toml unreadable since launch nobody knows whether anything was
// watched, so the item names the file and does not claim that monitoring is blocked. A watch
// stopped for this session is not blocked either, for the item and for the last window alike.
#[gpui_kit::test]
async fn the_item_claims_no_block_it_does_not_know_of(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{KeepWatching, WatchedCluster};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.toml"), "appearance = [").unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let said = summary(cx, &t).expect("the item says so");
    assert!(!said.contains("blocked"), "{said}");
    assert!(said.contains("settings.toml can't be read"), "{said}");
    assert_eq!(t.model.read_with(cx, |model, _| model.blocked_watches()), 0);

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |model, _| model.stop_core_events());
    let settings =
        |watched: Vec<WatchedCluster>, error: Option<&str>| flint_core::Event::SettingsChanged {
            settings: std::sync::Arc::new(flint_core::Settings {
                watched_clusters: watched,
                ..Default::default()
            }),
            error: error.map(str::to_owned),
            restart_needed: false,
            trust_settled: 0,
        };
    let watched = vec![WatchedCluster::new("kind-beta", t.server.clone())];
    t.feed(cx, settings(watched.clone(), None));
    let mut stopped = crate::ui::background_tests::views(&[("kind-beta", KeepWatching::Off)]);
    stopped.get_mut("kind-beta").unwrap().session = Some(false);
    t.feed(
        cx,
        flint_core::Event::KeepWatchingChanged(std::sync::Arc::new(stopped)),
    );
    t.feed(cx, settings(Vec::new(), Some("bad")));
    assert_eq!(summary(cx, &t), None, "stopped, then settings.toml broke");
    t.feed(cx, settings(watched, None));
    let mut clusters = t.model.read_with(cx, |model, _| model.clusters.clone());
    clusters.retain(|c| c.info.name != "kind-beta");
    let snapshot = flint_core::ClustersSnapshot {
        clusters,
        ..Default::default()
    };
    t.feed(
        cx,
        flint_core::Event::ClustersChanged(std::sync::Arc::new(snapshot)),
    );
    assert_eq!(summary(cx, &t), None, "stopped, then its context left");
    assert_eq!(t.model.read_with(cx, |model, _| model.blocked_watches()), 0);
}

// covers UP-12, UP-159: beside a healthy cluster watched for this session, the saved watches that an
// unreadable settings.toml stopped are not checked, so the item gives no all-clear.
#[gpui_kit::test]
async fn watches_stopped_by_settings_are_not_checked(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{KeepWatching, WatchedCluster};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |model, _| model.stop_core_events());
    let settings =
        |watched: Vec<WatchedCluster>, error: Option<&str>| flint_core::Event::SettingsChanged {
            settings: std::sync::Arc::new(flint_core::Settings {
                watched_clusters: watched,
                ..Default::default()
            }),
            error: error.map(str::to_owned),
            restart_needed: false,
            trust_settled: 0,
        };
    let saved = vec![WatchedCluster::new("kind-alpha", t.server.clone())];
    t.feed(cx, settings(saved, None));
    let mut on = crate::ui::background_tests::views(&[("kind-beta", KeepWatching::Watching)]);
    let beta = on.get_mut("kind-beta").unwrap();
    (beta.session, beta.saved, beta.feed_up) = (Some(true), false, true);
    t.feed(
        cx,
        flint_core::Event::KeepWatchingChanged(std::sync::Arc::new(on)),
    );
    t.model.update(cx, |model, _| {
        model.publish_quiet_read_for_test("kind-beta")
    });
    assert_eq!(
        summary(cx, &t).unwrap(),
        "Flint · Watching · 0 problems",
        "all is well before"
    );
    t.feed(cx, settings(Vec::new(), Some("bad")));
    assert_eq!(
        summary(cx, &t).unwrap(),
        "Flint · Not checked · 1 cluster not checked · settings.toml can't be read"
    );
}
