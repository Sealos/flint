use flint_core::problem_objects::SeverityCounts;
use gpui_kit::{TestAppContext, VisualTestContext};

use super::{Choice, Icon, alert_center, rebuild_sign_in_rows, state};
use crate::ui::closing::Quits;
use crate::ui::support_tests::{open_fake_shell_in, open_workspace};

fn counts(critical: u32, warning: u32, incomplete: bool) -> SeverityCounts {
    SeverityCounts {
        critical,
        warning,
        incomplete,
    }
}

#[test]
fn only_changed_sign_in_names_rebuild_the_menu_rows() {
    let names = vec!["alpha".to_owned(), "beta".to_owned()];
    let mut next = state(1, [counts(0, 1, false)].into_iter(), names.clone()).unwrap();
    assert!(!rebuild_sign_in_rows(&names, &next));
    next.sign_in.reverse();
    assert!(rebuild_sign_in_rows(&names, &next));
    next.sign_in.clear();
    assert!(rebuild_sign_in_rows(&names, &next));
}

#[test]
fn the_item_follows_kept_watches_and_the_worst_problem() {
    let sign_in = vec!["alpha".to_owned(), "beta".to_owned()];
    assert_eq!(state(0, std::iter::empty(), sign_in.clone()), None);

    let quiet = state(1, [counts(0, 0, false)].into_iter(), sign_in.clone()).unwrap();
    assert_eq!(quiet.icon, Icon::Watching);
    assert_eq!(quiet.count, "0");
    assert_eq!(quiet.summary, "Flint · Watching · 0 problems");
    assert_eq!(quiet.sign_in, sign_in);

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
    assert!(pending.sign_in.iter().any(|label| label.contains("beta")));
    assert!(pending.sign_in.iter().any(|label| label.contains("gamma")));

    cx.update(|cx| Choice::Open.perform(cx));
    assert_eq!(cx.windows().len(), 1);
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views(&[("kind-beta", SignInNeeded)]));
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
