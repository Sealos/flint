//! The set's Helm matrix on two fake API servers: what it says of the releases, and what a cell
//! opens.

use flint_core::ConnectionState;
use flint_e2e::fake_api::{
    FakeApiServer, Fault, Gvr, Options, Verb, helm_release_secret, write_kubeconfigs,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use serde_json::{Value, json};

use super::super::SetDashboardView;
use super::{List, Release, Text};
use crate::ui::support_tests::{TestWorkspace, WAIT, kubeconfig_yaml, open_workspace_with};
use crate::ui::workspace::SettingsDir;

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
    // Said now: a refusal's notice is gone by the time the wait below gives up.
    let refused = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(refused, None, "the click was refused");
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

/// The lines the Helm tab shown lists.
fn helm_rows(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.workspace.read_with(cx, |ws, cx| {
        let helm = ws.dock_view().read(cx).active_helm();
        helm.map(|helm| helm.read(cx).row_labels())
            .unwrap_or_default()
    })
}

#[gpui_kit::test]
async fn a_cell_opens_on_the_definition_its_releases_were_read_on(cx: &mut TestAppContext) {
    const CHANGED: &str = "This cluster's kubeconfig changed. Reopen Helm releases.";
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    t.wait_for_element(cx, cell("b", "demo", "shop")).await;
    // What a kubeconfig read again between the check and the tab does: the matrix's pin no
    // longer names what `b` is now.
    let own = view.update(cx, |view, _| {
        let other = view.helm.pins["a"].clone();
        view.helm.pins.insert("b".into(), other)
    });
    let shop = json!({"cluster": "b", "namespace": "demo", "name": "shop"});
    t.dispatch(cx, OPEN_RELEASE, shop.clone()).unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let helm = workspace.read(cx).dock_view().read(cx).active_helm();
        helm.is_some_and(|helm| helm.read(cx).row_labels() != ["Loading\u{2026}"])
    })
    .await;
    assert_eq!(helm_rows(cx, &t), [CHANGED]);
    assert_eq!(selected(cx, &t), None);
    // The tab already open is put on the matrix's own definition.
    view.update(cx, |view, _| {
        view.helm.pins.insert("b".into(), own.expect("b's pin"))
    });
    t.dispatch(cx, OPEN_RELEASE, shop).unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let helm = workspace.read(cx).dock_view().read(cx).active_helm();
        helm.is_some_and(|helm| helm.read(cx).view_state().release.as_deref() == Some("demo/shop"))
    })
    .await;
}

#[gpui_kit::test]
async fn a_read_under_way_finishes_when_only_differences_show(cx: &mut TestAppContext) {
    let (a, b) = servers();
    // Alike in the lists, not in the chart version.
    release(&a, "demo", "api", "deployed", "1.0.0");
    release(&b, "demo", "api", "deployed", "2.0.0");
    let (fault, hold) = Fault::hold();
    // Every record of `b`, so reads of rows shown and hidden are both under way.
    b.inject(fault.on(&Gvr::core("secrets")).verb(Verb::Get));
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path(), &a, &b).await;
    t.wait_for_label(
        cx,
        "set-helm-summary",
        "2 differ · 0 of 4 releases compared",
    )
    .await;
    t.dispatch(cx, "cluster_sets::CompareSetHelmVersions", Value::Null)
        .unwrap();
    hold.reached().await;
    t.dispatch(cx, "cluster_sets::ToggleSetHelmDifferences", Value::Null)
        .unwrap();
    hold.release();
    t.wait_for_label(
        cx,
        "set-helm-summary",
        "3 differ · 3 of 4 releases compared",
    )
    .await;
}

/// The dashboard of a set of six, too large to open together, shown over Home. Its clusters
/// never answer, so the matrix is filled by hand with releases of the first two.
async fn open_home_set(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (TestWorkspace, Entity<SetDashboardView>) {
    let names: Vec<String> = (0..6).map(|i| format!("prod-{i}")).collect();
    let t = open_workspace_with(cx, dir, |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), servers.silent.as_str()))
            .collect();
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.to_owned())));
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for name in &names {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": name }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::SaveClusterSet", json!({"name": "prod"}))
        .unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while t
        .dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name": "prod"}))
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the set was not saved"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = workspace.read(cx).set_dashboard();
        view.is_some_and(|view| view.read(cx).model.cards.len() == 6)
    })
    .await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.set_dashboard())
        .expect("the dashboard is open");
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    view.update(cx, |view, cx| {
        let mut members: Vec<_> = view
            .model
            .cards
            .iter()
            .map(|c| {
                (
                    c.cluster.clone(),
                    c.feed.clone().filter(|_| c.state.counts()),
                )
            })
            .collect();
        members.sort_by(|a, b| a.0.cmp(&b.0));
        view.helm.core = Some(core);
        view.helm.members = members;
        view.helm.loading = false;
        for member in ["prod-0", "prod-1"] {
            let releases = ["api", "web"]
                .into_iter()
                .map(|name| {
                    let release = Release {
                        status: Text::new("deployed"),
                        versions: None,
                    };
                    ((name.to_owned(), "apps".to_owned()), release)
                })
                .collect();
            let list = List {
                partial: None,
                releases,
            };
            view.helm.insert(member.to_owned(), list);
        }
        view.helm.loaded();
        cx.notify();
    });
    cx.run_until_parked();
    (t, view)
}

/// Whether the element `id` is inside the dashboard's view, top to bottom.
fn in_view(cx: &mut TestAppContext, t: &TestWorkspace, id: impl Into<gpui_kit::ElementId>) -> bool {
    let screen = t.find(cx, "set-dashboard").expect("the dashboard").bounds();
    let element = t.find(cx, id).expect("drawn").bounds();
    element.top() >= screen.top() && element.bottom() <= screen.bottom()
}

fn holds_focus(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<SetDashboardView>,
    block: &str,
) -> bool {
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let handle = view.read(cx).blocks.handle(block);
        handle.is_some_and(|handle| handle.contains_focused(window, cx))
    })
    .unwrap()
}

/// Presses Down from the top until the Helm controls and then each row have focus, each in the
/// view as it takes it.
fn down_reaches_the_matrix(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<SetDashboardView>,
) {
    let (rows, columns) = view.read_with(cx, |view, _| {
        let rows = view.helm.rows();
        (rows.len(), rows[0].cells.len())
    });
    let last = ("set-helm-slot", (rows - 1) * columns);
    assert!(!in_view(cx, t, last), "the matrix starts out of view");
    cx.update_window(t.window, |_, window, cx| {
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
    })
    .unwrap();
    let mut blocks = vec![(
        "set-helm-controls".to_owned(),
        gpui_kit::ElementId::from("set-helm-differences"),
    )];
    blocks.extend((0..rows).map(|at| {
        (
            format!("set-helm-row-{at}"),
            ("set-helm-slot", at * columns).into(),
        )
    }));
    let mut next = 0;
    for _ in 0..200 {
        t.press(cx, "down");
        let (block, element) = &blocks[next];
        if holds_focus(cx, t, view, block) {
            assert!(in_view(cx, t, element.clone()), "{block} is out of view");
            next += 1;
            if next == blocks.len() {
                return;
            }
        }
    }
    panic!("Down never reached {}", blocks[next].0);
}

#[gpui_kit::test]
async fn down_reaches_the_helm_section_of_a_set_and_scrolls_to_it(cx: &mut TestAppContext) {
    let (a, b) = servers();
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1400.), px(500.)));
    cx.run_until_parked();
    down_reaches_the_matrix(cx, &t, &view);
}

#[gpui_kit::test]
async fn over_home_down_reaches_the_helm_section_and_shift_right_scrolls_it(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_home_set(cx, dir.path()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(900.), px(500.)));
    cx.run_until_parked();
    down_reaches_the_matrix(cx, &t, &view);
    let offset = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| f32::from(view.helm.scroll.offset().x))
    };
    let before = offset(cx);
    t.press(cx, "shift-right");
    assert!(offset(cx) < before, "{} {before}", offset(cx));
    // Offered by name here too, not only on a running set's dashboard.
    t.dispatch(cx, "cluster_sets::ScrollSetHelmLeft", Value::Null)
        .expect("available over Home");
    assert_eq!(offset(cx), before);
}

/// Two servers with only the fixtures' releases, which are alike.
fn alike() -> (FakeApiServer, FakeApiServer) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    (a, b)
}

/// The record of a deployed release with these fields, on `server`.
fn record_of(server: &FakeApiServer, name: &str, record: Value) {
    server.set_object(
        &Gvr::core("secrets"),
        helm_release_secret("demo", name, 1, "deployed", &record),
    );
}

/// Compare Versions, then the header once every read has its answer.
async fn compared(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<SetDashboardView>,
) -> String {
    t.dispatch(cx, "cluster_sets::CompareSetHelmVersions", Value::Null)
        .unwrap();
    let answered = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        answered.read(cx).helm.reading.is_empty()
    })
    .await;
    t.label(cx, "set-helm-summary").expect("the header")
}

#[gpui_kit::test]
async fn an_object_without_a_status_label_does_not_differ(cx: &mut TestAppContext) {
    let (a, b) = alike();
    release(&a, "demo", "api", "deployed", "1.0.0");
    let record = json!({
        "name": "api", "namespace": "demo", "version": 1,
        "info": {"status": "deployed"},
        "chart": {"metadata": {"name": "api", "version": "1.0.0", "appVersion": "1"}},
    });
    let mut unlabelled = helm_release_secret("demo", "api", 1, "deployed", &record);
    let labels = unlabelled["metadata"]["labels"].as_object_mut().unwrap();
    labels.remove("status").expect("a status label");
    b.set_object(&Gvr::core("secrets"), unlabelled);
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path(), &a, &b).await;
    assert_eq!(
        t.label(cx, "set-helm-summary").unwrap(),
        "None known to differ · 0 of 2 releases compared"
    );
}

#[gpui_kit::test]
async fn a_record_without_a_chart_version_is_not_compared(cx: &mut TestAppContext) {
    let (a, b) = alike();
    for server in [&a, &b] {
        let record = json!({
            "name": "api", "namespace": "demo", "version": 1,
            "info": {"status": "deployed"},
        });
        record_of(server, "api", record);
    }
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    // Neither `api` nor the fixtures' `podinfo` has a record that says its version.
    assert_eq!(
        compared(cx, &t, &view).await,
        "None known to differ · 0 of 2 releases compared"
    );
}

#[gpui_kit::test]
async fn a_hidden_app_version_leaves_the_chart_version_compared(cx: &mut TestAppContext) {
    const SECRET: &str = "q7-helm-hunter";
    let (a, b) = alike();
    for (server, chart, app) in [(&a, "1.0.0", SECRET), (&b, "2.0.0", "1")] {
        let record = json!({
            "name": "api", "namespace": "demo", "version": 1,
            "info": {"status": "deployed"},
            "chart": {"metadata": {"name": "api", "version": chart, "appVersion": app}},
            "config": {"db": {"password": SECRET}},
        });
        record_of(server, "api", record);
    }
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    // The chart versions differ; with one app version hidden, `api` is not fully compared.
    assert_eq!(
        compared(cx, &t, &view).await,
        "1 differs · 0 of 2 releases compared"
    );
}

#[gpui_kit::test]
async fn a_release_that_comes_onto_the_page_is_read_too(cx: &mut TestAppContext) {
    let (a, b) = alike();
    // One release more than a page. `b` labels each failed, its records say deployed: each
    // stops differing as it is read.
    for at in 0..13 {
        let name = format!("r{at:02}");
        release(&a, "demo", &name, "deployed", "1.0.0");
        let record = json!({
            "name": name, "namespace": "demo", "version": 1,
            "info": {"status": "deployed"},
            "chart": {"metadata": {"name": name, "version": "1.0.0", "appVersion": "1"}},
        });
        b.set_object(
            &Gvr::core("secrets"),
            helm_release_secret("demo", &name, 1, "failed", &record),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path(), &a, &b).await;
    t.dispatch(cx, "cluster_sets::ToggleSetHelmDifferences", Value::Null)
        .unwrap();
    // `podinfo` alone is left, on no page asked for.
    assert_eq!(
        compared(cx, &t, &view).await,
        "None known to differ · 13 of 14 releases compared"
    );
}
