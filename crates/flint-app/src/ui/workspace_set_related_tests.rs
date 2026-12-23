//! View tests for a link of a cluster set's row (#1445): it stays on the row's own cluster, and
//! never opens an object that only has the name of the one meant.

use gpui_kit::TestAppContext;
use serde_json::json;

use super::*;

/// Shows the set's pod `web` of `kind-beta` as fetched, owned by the pod `parent` with `uid`,
/// and follows the link to it. The set then lists `parent` on both members.
async fn follow_owner(cx: &mut TestAppContext, dir: &std::path::Path, uid: &str) -> TestWorkspace {
    let t = open_quiet_workspace(cx, dir).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    let detail = flint_core::ObjectDetail {
        object: json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web",
                "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "parent",
                                     "uid": uid}]}}),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    let view = t.detail(cx).unwrap();
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |view, cx| view.show_fetched(detail, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
    t.click(cx, "block-owner-0");
    let (workspace, window) = (t.workspace.clone(), t.window);
    for cluster in ["kind-alpha", "kind-beta"] {
        let rows = [("demo", "parent", 0), ("demo", "web", 0)];
        cx.update_window(window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.feed_member(pods_of(cluster, &rows), window, cx);
            })
        })
        .unwrap();
    }
    t
}

#[gpui_kit::test]
async fn a_set_rows_link_opens_on_its_own_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = follow_owner(cx, dir.path(), "uid-parent").await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).detail_view().is_some_and(|detail| {
            let object = detail.read(cx).object();
            object.name == "parent" && object.cluster == "kind-beta"
        })
    })
    .await;
}

#[gpui_kit::test]
async fn a_set_rows_link_refuses_a_replacement(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = follow_owner(cx, dir.path(), "uid-before").await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .action_error()
            .is_some_and(|why| why.starts_with("Pod parent was replaced"))
    })
    .await;
    assert!(t.detail(cx).is_none(), "nothing is shown as the owner");
}
