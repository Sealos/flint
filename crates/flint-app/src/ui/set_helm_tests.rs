//! The set's Helm matrix on two fake API servers: what it says of the releases, and what a cell
//! opens.

use flint_core::ConnectionState;
use flint_e2e::fake_api::{
    FakeApiServer, Fault, Gvr, Options, helm_release_secret, write_kubeconfigs,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use serde_json::{Value, json};

use super::super::SetDashboardView;
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace_with};

const OPEN_RELEASE: &str = "cluster_sets::OpenSetHelmRelease";

fn release(server: &FakeApiServer, namespace: &str, name: &str, status: &str, chart: &str) {
    let record = json!({
        "name": name, "namespace": namespace, "version": 1,
        "info": {"status": status},
        "chart": {"metadata": {"name": name, "version": chart, "appVersion": "1"}},
    });
    server.set_object(
        &Gvr::core("secrets"),
        helm_release_secret(namespace, name, 1, status, &record),
    );
}

/// `demo/shop` failed on `b` and deployed on `a`, at another chart version; `other/shop` on `a`
/// alone. The fixtures give both the same `demo/podinfo`.
fn servers() -> (FakeApiServer, FakeApiServer) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    release(&a, "demo", "shop", "deployed", "1.0.0");
    release(&b, "demo", "shop", "failed", "1.1.0");
    release(&a, "other", "shop", "deployed", "1.0.0");
    (a, b)
}

/// The set of contexts `a` and `b`, its dashboard open and the release lists answered.
async fn open_set(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    a: &FakeApiServer,
    b: &FakeApiServer,
) -> (TestWorkspace, Entity<SetDashboardView>) {
    cx.executor().allow_parking();
    let t = open_workspace_with(cx, dir, |dir, _| {
        let path = dir.join("kubeconfig");
        let servers = [(a, "a", Some("demo")), (b, "b", Some("demo"))];
        write_kubeconfigs(&path, &servers).unwrap();
        vec![path]
    })
    .await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1400.), px(1200.)));
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["a", "b"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    for cluster in ["a", "b"] {
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
    }
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.set_dashboard())
        .expect("the dashboard is open");
    // The matrix is read again as each member first answers: wait for the read with both.
    let answered = view.clone();
    cx.wait_for(t.window, WAIT, move |window, cx| {
        let matrix = &answered.read(cx).helm;
        !matrix.loading
            && matrix.members.len() == 2
            && matrix.members.iter().all(|(_, feed)| feed.is_some())
            && window.try_find("set-helm-summary").is_some()
    })
    .await;
    (t, view)
}

fn cell(cluster: &str, namespace: &str, name: &str) -> gpui_kit::SharedString {
    format!(
        "set-helm-cell-{}:{cluster}-{}:{namespace}-{name}",
        cluster.len(),
        namespace.len()
    )
    .into()
}

/// The release the Helm tab shown has selected.
fn selected(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        let helm = ws.dock_view().read(cx).active_helm()?;
        helm.read(cx).view_state().release
    })
}

#[gpui_kit::test]
async fn drift_is_counted_and_only_compared_releases_are_called_compared(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    // Known from the lists alone, before any record is read.
    t.wait_for_label(
        cx,
        "set-helm-summary",
        "2 differ · 0 of 3 releases compared",
    )
    .await;
    assert!(t.find(cx, "set-helm-read-at").is_some());
    t.dispatch(cx, "cluster_sets::CompareSetHelmVersions", Value::Null)
        .unwrap();
    // The fixtures' `demo/podinfo` record can't be read, so it is not called compared.
    t.wait_for_label(
        cx,
        "set-helm-summary",
        "2 differ · 2 of 3 releases compared",
    )
    .await;
    assert_eq!(view.read_with(cx, |view, _| view.helm.rows().len()), 3);
    t.dispatch(cx, "cluster_sets::ToggleSetHelmDifferences", Value::Null)
        .unwrap();
    assert_eq!(view.read_with(cx, |view, _| view.helm.rows().len()), 2);
}

#[gpui_kit::test]
async fn a_cell_opens_its_release_on_that_member_and_leaves_the_dashboard(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    t.wait_for_element(cx, cell("b", "demo", "shop")).await;
    // Not installed there: nothing to open.
    assert!(t.find(cx, cell("a", "other", "shop")).is_some());
    assert!(t.find(cx, cell("b", "other", "shop")).is_none());
    t.click(cx, cell("b", "demo", "shop"));
    let (window, workspace) = (t.window, t.workspace.clone());
    cx.wait_for(window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.dock_view()
            .read(cx)
            .active_helm()
            .is_some_and(|helm| helm.read(cx).view_state().release.as_deref() == Some("demo/shop"))
    })
    .await;
    assert_eq!(selected(cx, &t).as_deref(), Some("demo/shop"));
    let title = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock_view().read(cx);
        let id = dock.tab_ids().into_iter().next().expect("a tab");
        dock.tab_cluster(id)
            .map(|(cluster, _)| cluster.context.clone())
    });
    assert_eq!(title.as_deref(), Some("b"));
    assert_eq!(
        t.workspace.read_with(cx, |ws, _| ws.set_dashboard()),
        Some(view)
    );
}

#[gpui_kit::test]
async fn a_release_of_a_member_no_longer_read_is_refused(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    t.wait_for_element(cx, cell("b", "demo", "shop")).await;
    view.update(cx, |view, _| {
        view.helm
            .servers
            .insert("b".into(), "https://replaced.invalid".into());
    });
    let shop = json!({"cluster": "b", "namespace": "demo", "name": "shop"});
    let refused = t.dispatch(cx, OPEN_RELEASE, shop).unwrap_err().to_string();
    assert!(
        refused.contains("changed since its releases were read"),
        "{refused}"
    );
    let drawn_before = json!({"cluster": "a", "namespace": "demo", "name": "shop", "drawn": 999});
    assert!(t.dispatch(cx, OPEN_RELEASE, drawn_before).is_err());
    let not_there = json!({"cluster": "b", "namespace": "other", "name": "shop"});
    assert!(t.dispatch(cx, OPEN_RELEASE, not_there).is_err());
    assert_eq!(selected(cx, &t), None, "no tab opened");
}

#[gpui_kit::test]
async fn a_member_that_cannot_be_listed_says_why_and_is_not_counted_as_the_same(
    cx: &mut TestAppContext,
) {
    let (a, b) = servers();
    for gvr in [Gvr::core("secrets"), Gvr::core("configmaps")] {
        b.inject(Fault::forbidden().on(&gvr));
    }
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path(), &a, &b).await;
    let header = t.label(cx, "set-helm-member-b").expect("b's column");
    assert!(
        header.starts_with("b: Not allowed to list releases."),
        "{header}"
    );
    let summary = t.label(cx, "set-helm-summary").unwrap();
    assert_eq!(
        summary,
        "None known to differ · 0 of 3 releases compared · Not read: b"
    );
}

#[gpui_kit::test]
async fn a_column_lines_up_whether_or_not_its_cells_hold_a_release(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    t.wait_for_element(cx, "set-helm-table").await;
    let rows = view.read_with(cx, |view, _| view.helm.rows().len());
    // Both edges: a cell that takes more than its share also narrows its neighbour.
    let edges = |cx: &mut TestAppContext, row: usize, column: usize| {
        let slot = t.find(cx, ("set-helm-slot", row * 2 + column));
        let bounds = slot.expect("a cell").bounds();
        (f32::from(bounds.origin.x), f32::from(bounds.size.width))
    };
    // `other/shop` is on `a` alone, so one row has no release in the second column.
    for row in 1..rows {
        for column in 0..2 {
            assert_eq!(
                edges(cx, row, column),
                edges(cx, 0, column),
                "{row} {column}"
            );
        }
    }
}

#[gpui_kit::test]
async fn the_member_columns_scroll_from_the_keyboard(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(620.), px(1200.)));
    cx.run_until_parked();
    t.wait_for_element(cx, "set-helm-table").await;
    let offset = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| f32::from(view.helm.scroll.offset().x))
    };
    assert_eq!(offset(cx), 0.);
    let (window, dashboard) = (t.window, view.clone());
    let focus_cell = |cx: &mut TestAppContext, cluster: &str| {
        let id = cell(cluster, "demo", "shop");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let handle = dashboard.read(cx).blocks.handle(&id).expect("a cell drawn");
            window.focus(&handle, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    // The first column is in view, so focusing its cell moves nothing.
    focus_cell(cx, "a");
    assert_eq!(offset(cx), 0.);
    t.press(cx, "shift-right");
    assert!(offset(cx) < 0., "{}", offset(cx));
    t.press(cx, "shift-left");
    assert_eq!(offset(cx), 0.);
    // Focus moving to a cell outside the view brings its column in.
    focus_cell(cx, "b");
    assert!(offset(cx) < 0., "{}", offset(cx));
}
