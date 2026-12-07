//! A problem opened while a cluster set is open leaves the set, so what the set says of its
//! member no longer holds it back: the cluster's own rules decide.

use std::sync::Arc;

use flint_core::Event;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use super::{connect, open_both, open_quiet_workspace};
use crate::ui::dashboard::HELM_RELEASES_KIND;
use crate::ui::registry::OpenObject;
use crate::ui::support_tests::{CURRENT_GENERATION, TestWorkspace, discovery, standard_sections};

/// Both clusters open as a set over the active `kind-alpha`.
async fn set_over_alpha(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_quiet_workspace(cx, dir).await;
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    cx.run_until_parked();
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.cluster.as_deref(), Some("kind-alpha"));
        assert!(ws.sets.is_open());
    });
    t
}

fn disconnect_member(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.update(cx, |ws, _| {
        let run = ws.sets.running.as_mut().expect("a set is open");
        run.disconnected.insert("kind-alpha".into());
    });
}

fn change_member(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.update(cx, |ws, cx| {
        ws.discard_member("kind-alpha", "kind-alpha changed".into(), cx)
    });
}

/// The click on a problem of `kind-alpha`, past the question about leaving the set.
fn click(cx: &mut TestAppContext, t: &TestWorkspace, kind: &str) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let summary = ws.cluster_summary("kind-alpha", cx).unwrap();
            let (pin, slot, server) = (
                summary.read_pin(),
                summary.slot_binding(),
                summary.info.server.clone(),
            );
            let object = OpenObject {
                kind: kind.into(),
                namespace: Some("default".into()),
                name: "web".into(),
                cluster: Some("kind-alpha".into()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}

fn assert_left_the_set(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.action_error, None);
        assert!(ws.home.opening_problem.is_none());
        assert!(!ws.sets.is_open(), "the set is closed");
    });
}

#[gpui_kit::test]
async fn a_problem_of_a_disconnected_member_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = set_over_alpha(cx, dir.path()).await;
    disconnect_member(cx, &t);
    click(cx, &t, "pods");
    assert_left_the_set(cx, &t);
    assert!(t.list(cx).is_some(), "its list is shown");
}

#[gpui_kit::test]
async fn a_problem_of_a_changed_member_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = set_over_alpha(cx, dir.path()).await;
    change_member(cx, &t);
    click(cx, &t, "pods");
    assert_left_the_set(cx, &t);
    assert!(t.list(cx).is_some(), "its list is shown");
}

#[gpui_kit::test]
async fn a_helm_release_problem_of_a_disconnected_member_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = set_over_alpha(cx, dir.path()).await;
    disconnect_member(cx, &t);
    click(cx, &t, HELM_RELEASES_KIND);
    assert_left_the_set(cx, &t);
}

// The wait for a fuller discovery ends on the cluster's own answer too: it does not serve the
// kind, whatever the set says of the member.
#[gpui_kit::test]
async fn the_partial_discovery_wait_refuses_by_the_clusters_own_rules(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = set_over_alpha(cx, dir.path()).await;
    let mut found = discovery(standard_sections());
    found.incomplete_groups = vec!["metrics.k8s.io".to_owned()];
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(found)),
            error: None,
        },
    );
    disconnect_member(cx, &t);
    click(cx, &t, "statefulsets");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.home.opening_problem.is_some()),
        "waits for a full discovery"
    );
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(21));
    cx.run_until_parked();
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none());
        let error = ws.action_error.as_deref().expect("a refusal is shown");
        assert!(error.contains("does not serve statefulsets"), "{error}");
        assert!(ws.sets.is_open(), "a refused click leaves the set open");
    });
}
