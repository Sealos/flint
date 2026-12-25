//! UP-06: the question about the selected cluster's edited definition over what else the main area
//! shows: an open set, a YAML edit, Recordings and a maximized dock. The definitions are edited on
//! disk and the core asks by itself.

use flint_core::ConnectionState;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestAppContextExt as _;
use serde_json::{Value, json};

use super::super::super::unapplied_tests::{editing, has_edit};
use super::super::SettingsDir;
use super::{open_both, open_quiet_workspace, pick, set_is_open};
use crate::ui::support_tests::{
    Program, TestWorkspace, WAIT, kubeconfig_yaml, open_workspace_with,
};

const BETA: &str = "kind-beta";

/// Whether the question is drawn, with its Connect.
fn asks(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.find(cx, "connection-command").is_some() && t.find(cx, "connection-retry").is_some()
}

fn select(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({ "cluster": cluster }),
    )
    .unwrap();
}

/// Waits until `program` ran, once.
async fn ran(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &'static str, program: &Program) {
    t.wait_for_state(
        cx,
        cluster,
        |state| matches!(state, ConnectionState::Failed(why) if !why.waits_for_connect()),
    )
    .await;
    assert_eq!(program.runs(), 1);
}

// The question of a member shows over its set, unsaved or saved. Nothing asks about the set or
// closes it, and Connect works by click and by key.
#[gpui_kit::test]
async fn a_members_question_shows_over_the_open_set(cx: &mut TestAppContext) {
    for (saved, by_key) in [(false, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        t.activate(cx, BETA).await;
        if saved {
            cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
            t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
                .unwrap();
            pick(cx, &t, "kind-alpha");
            pick(cx, &t, BETA);
            t.dispatch(cx, "cluster_sets::SaveClusterSet", json!({"name": "both"}))
                .unwrap();
            let workspace = t.workspace.clone();
            cx.wait_for(t.window, WAIT, move |_, cx| {
                !workspace.read(cx).sets.saved.is_empty()
            })
            .await;
            t.dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name": "both"}))
                .unwrap();
            t.wait_for_element(cx, "cluster-set-view").await;
        } else {
            open_both(cx, &t).await;
        }

        let program = Program::new(dir.path(), "cloud-login");
        program.sign_in(cx, &t, BETA).await;
        assert!(set_is_open(cx, &t) && asks(cx, &t), "saved: {saved}");
        let heading = t.label(cx, "connection-failed").unwrap();
        assert!(heading.contains(BETA), "{heading}");

        select(cx, &t, BETA);
        assert!(set_is_open(cx, &t) && asks(cx, &t));
        assert!(!t.has_dialog(cx), "nothing to ask about the set");
        program.assert_did_not_run(cx);

        // From Home, Retry brings the set back with the question, and answers nothing.
        t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
        assert!(!asks(cx, &t));
        t.dispatch(cx, "workspace::RetryConnection", Value::Null)
            .unwrap();
        assert!(set_is_open(cx, &t) && asks(cx, &t) && !t.has_dialog(cx));
        program.assert_did_not_run(cx);

        if by_key {
            t.focus_workspace(cx);
            t.press_key_of(cx, "workspace::RetryConnection");
        } else {
            t.click(cx, "connection-retry");
        }
        ran(cx, &t, BETA, &program).await;
        assert!(set_is_open(cx, &t));
    }
}

// A selected cluster beside the set asks over it too. Only picking it leaves the set, and that is
// asked about as ever.
#[gpui_kit::test]
async fn a_question_beside_the_set_does_not_close_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = ["kind-alpha", BETA, "kind-gamma"].map(|name| (name, &*servers.silent));
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, "kind-gamma").await;
    open_both(cx, &t).await;
    let program = Program::new(dir.path(), "cloud-login");
    program.sign_in(cx, &t, "kind-gamma").await;
    assert!(set_is_open(cx, &t) && asks(cx, &t));

    select(cx, &t, "kind-gamma");
    assert!(t.has_dialog(cx), "leaving an unsaved set asks");
    t.press(cx, "escape");
    super::answered(cx, &t).await;
    assert!(set_is_open(cx, &t) && asks(cx, &t));
    program.assert_did_not_run(cx);

    t.click(cx, "connection-retry");
    ran(cx, &t, "kind-gamma", &program).await;
    assert!(set_is_open(cx, &t));
}

// An edit that is not applied keeps the main area. The question shows above it, and answering it
// leaves the text as it was.
#[gpui_kit::test]
async fn a_question_shows_above_an_unapplied_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, detail) = editing(cx, dir.path()).await;
    let program = Program::new(dir.path(), "cloud-login");
    program.sign_in(cx, &t, "kind-alpha").await;
    assert!(t.find(cx, "held-edit-pane").is_some());
    assert!(asks(cx, &t) && has_edit(cx, &detail));

    select(cx, &t, "kind-alpha");
    assert!(asks(cx, &t) && has_edit(cx, &detail) && !t.has_dialog(cx));
    program.assert_did_not_run(cx);

    t.click(cx, "connection-retry");
    ran(cx, &t, "kind-alpha", &program).await;
    assert_eq!(t.detail(cx).as_ref(), Some(&detail));
    assert!(has_edit(cx, &detail));
}

// Behind Recordings, or a maximized dock, the question is not on screen: Retry and a pick of the
// row bring it up and answer nothing.
#[gpui_kit::test]
async fn retry_and_a_pick_bring_up_a_covered_question(cx: &mut TestAppContext) {
    for cover in ["recordings::ShowRecordings", "workspace::MaximizeDock"] {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        t.activate(cx, BETA).await;
        let program = Program::new(dir.path(), "cloud-login");
        program.sign_in(cx, &t, BETA).await;
        for pick in [false, true] {
            if cover == "workspace::MaximizeDock" {
                t.workspace.update(cx, |ws, cx| {
                    ws.dock_maximized = true;
                    cx.notify();
                });
            } else {
                t.dispatch(cx, cover, Value::Null).unwrap();
            }
            assert!(!asks(cx, &t), "{cover} covers it");
            if pick {
                select(cx, &t, BETA);
            } else {
                t.dispatch(cx, "workspace::RetryConnection", Value::Null)
                    .unwrap();
            }
            assert!(asks(cx, &t), "{cover}, picked: {pick}");
            program.assert_did_not_run(cx);
        }
    }
}
