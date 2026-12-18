use gpui_kit::{TestAppContext, VisualTestContext};

use super::{Choice, Icon, ProblemBadge, alert_center, rebuild_sign_in_rows, state};
use crate::ui::closing::Quits;
use crate::ui::support_tests::{open_fake_shell_in, open_workspace};

#[test]
fn only_changed_sign_in_names_rebuild_the_menu_rows() {
    let names = vec!["alpha".to_owned(), "beta".to_owned()];
    let warning = ProblemBadge {
        warning: 1,
        ..Default::default()
    };
    let mut next = state(1, [warning].into_iter(), names.clone()).unwrap();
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

    let quiet = state(1, std::iter::empty(), sign_in.clone()).unwrap();
    assert_eq!(quiet.icon, Icon::Watching);
    assert_eq!(quiet.count, "0");
    assert_eq!(quiet.summary, "Flint · Watching · 0 problems");
    assert_eq!(quiet.sign_in, sign_in);

    let warning = ProblemBadge {
        warning: 1,
        ..Default::default()
    };
    let one = state(1, [warning].into_iter(), vec![]).unwrap();
    assert_eq!(one.icon, Icon::Warning);
    assert_eq!(one.summary, "Flint · Warning · 1 problem");

    let critical = ProblemBadge {
        critical: 2,
        warning: 1,
        incomplete: true,
    };
    for badges in [[warning, critical], [critical, warning]] {
        let worst = state(2, badges.into_iter(), vec![]).unwrap();
        assert_eq!(worst.icon, Icon::Critical);
        assert_eq!(worst.count, "4+");
        assert_eq!(worst.summary, "Flint · Critical · at least 4 problems");
    }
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
async fn alerts_opens_the_inbox_without_an_extra_keypress(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    assert!(t.find(cx, "alerts-menu").is_some());
    cx.update(|cx| Choice::Alerts.perform(cx));
    t.wait_for_element(cx, "popup-menu").await;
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
    assert_eq!(changes.borrow()[0].as_ref().unwrap().icon, Icon::Watching);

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
