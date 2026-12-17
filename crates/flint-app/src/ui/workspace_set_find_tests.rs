//! View tests for finding things across a cluster set: Cmd-P and Open Kind… over its members,
//! and its namespace filter. Rows and stores are fed by hand; nothing is written.

use std::sync::Arc;

use flint_core::handle::StoredForTests;
use flint_core::{KindId, SyncState};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, SharedString, TestAppContext};
use serde_json::{Value, json};

use super::super::super::unapplied_tests::{answered, asked, has_edit};
use super::super::tests::{
    connect, editing_a_row, open_both, open_quiet_workspace, pods_of, select_row,
};
use crate::ui::list::combined::row_id;
use crate::ui::palette::Mode;
use crate::ui::support_tests::{TestWorkspace, WAIT, objects};
use crate::ui::view_state::PaletteState;

async fn connected_set(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_quiet_workspace(cx, dir).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t
}

/// Puts a deployment called `name` in the core's store for `cluster`, as its watch would.
fn store_deployment(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
    name: &str,
) -> StoredForTests {
    let kind = KindId::new("apps", "deployments");
    let mut snapshot = (*objects(kind, &[("demo", name, 0)], SyncState::Synced, 1)).clone();
    snapshot.cluster = cluster.into();
    t.model
        .read_with(cx, |m, _| m.core().store_for_tests(snapshot))
}

async fn open_switcher(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.focus_workspace(cx);
    t.press_key_of(cx, "palette::ToggleResourceSwitcher");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).palette_view().is_some_and(|p| {
            let p = p.read(cx);
            p.mode() == Mode::Resources && p.view_state().footer.is_some_and(|f| !loading(&f))
        })
    })
    .await;
}

fn loading(footer: &str) -> bool {
    footer.contains("reading the objects") || footer.contains("Reading the objects")
}

fn switcher(cx: &mut TestAppContext, t: &TestWorkspace) -> PaletteState {
    t.workspace
        .read_with(cx, |ws, cx| {
            ws.palette_view().map(|p| p.read(cx).view_state())
        })
        .expect("the switcher is open")
}

/// The switcher's object rows, as `(cluster, text)`.
fn found(state: &PaletteState) -> Vec<(String, String)> {
    state
        .rows
        .iter()
        .filter(|r| r.label.contains('/'))
        .map(|r| (r.cluster.clone().unwrap_or_default(), r.label.clone()))
        .collect()
}

fn open_kind_of_set(cx: &mut TestAppContext, t: &TestWorkspace) -> KindId {
    t.workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().kind.clone())
}

fn set_filter(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.workspace
        .read_with(cx, |ws, cx| ws.open_set_filter(cx))
        .expect("a set is open")
}

fn row_shown(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, name: &str) -> bool {
    cx.run_until_parked();
    let id = SharedString::from(row_id(cluster, &format!("uid-{name}")));
    t.find(cx, id).is_some()
}

async fn wait_for_row(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, name: &str) {
    let id = SharedString::from(row_id(cluster, &format!("uid-{name}")));
    cx.wait_for(t.window, WAIT, move |window, _| {
        window.try_find(id.clone()).is_some()
    })
    .await;
}

/// Feeds alpha a pod in `default` and beta one in `demo`.
async fn two_namespaces(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.feed_member(pods_of("kind-alpha", &[("default", "api", 1)]), window, cx);
            ws.feed_member(pods_of("kind-beta", &[("demo", "worker", 2)]), window, cx);
        })
    })
    .unwrap();
    wait_for_row(cx, t, "kind-beta", "worker").await;
}

// covers UP-31, UP-84: Cmd-P in a set lists every member's objects, each naming its cluster,
// and Enter on one opens its kind across the set with that object selected.
#[gpui_kit::test]
async fn the_switcher_searches_every_member(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let _alpha = store_deployment(cx, &t, "kind-alpha", "web");
    let _beta = store_deployment(cx, &t, "kind-beta", "billing");
    open_switcher(cx, &t).await;
    let state = switcher(cx, &t);
    let objects = found(&state);
    assert!(
        objects.contains(&("kind-alpha".into(), "demo/web".into())),
        "{objects:?}"
    );
    assert!(
        objects.contains(&("kind-beta".into(), "demo/billing".into())),
        "{objects:?}"
    );
    assert_eq!(state.rows[0].cluster.as_deref(), Some("2 clusters"));

    t.type_text(cx, "billing");
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(open_kind_of_set(cx, &t), KindId::new("apps", "deployments"));
    let narrowed = t.workspace.read_with(cx, |ws, cx| {
        let list = ws.sets.running.as_ref().unwrap().list.read(cx);
        list.objects_label().map(str::to_owned)
    });
    assert_eq!(narrowed.as_deref(), Some("Deployment billing on kind-beta"));
}

// covers UP-31, UP-84: Enter on a kind opens it across the set, which stays open.
#[gpui_kit::test]
async fn a_switcher_kind_opens_across_the_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    open_switcher(cx, &t).await;
    t.type_text(cx, "services");
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(open_kind_of_set(cx, &t), KindId::new("", "services"));
}

// covers UP-84: a member that was disconnected leaves the open switcher.
#[gpui_kit::test]
async fn a_disconnected_member_leaves_the_switcher(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let _alpha = store_deployment(cx, &t, "kind-alpha", "web");
    let _beta = store_deployment(cx, &t, "kind-beta", "billing");
    open_switcher(cx, &t).await;
    t.workspace.update(cx, |ws, cx| {
        ws.sets.mark_disconnected("kind-beta");
        ws.refresh_set_kinds_for_test(cx);
    });
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let state = workspace
            .read(cx)
            .palette_view()
            .unwrap()
            .read(cx)
            .view_state();
        found(&state) == [("kind-alpha".to_owned(), "demo/web".to_owned())]
    })
    .await;
}

// covers UP-31, UP-84: opening another object from the switcher asks before an unapplied edit is
// lost; Keep editing changes nothing.
#[gpui_kit::test]
async fn a_switcher_object_asks_before_losing_an_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, detail) = editing_a_row(cx, dir.path()).await;
    let server = t
        .workspace
        .read_with(cx, |ws, _| ws.set_member_server_for_test("kind-alpha"))
        .unwrap();
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({
            "kind": "deployments.apps", "namespace": "demo", "name": "web",
            "cluster": "kind-alpha", "server": server,
        }),
    )
    .unwrap();
    asked(cx, &t).await;
    t.click(cx, "cancel");
    answered(cx, &t).await;
    assert!(has_edit(cx, &detail));
    assert_eq!(open_kind_of_set(cx, &t), KindId::pods());
}

// covers UP-84: Open Kind… in a set offers what any member serves.
#[gpui_kit::test]
async fn open_kind_offers_the_sets_kinds(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let offered: Vec<String> = t.workspace.read_with(cx, |ws, cx| {
        ws.set_kind_choices(cx)
            .into_iter()
            .map(|c| c.value)
            .collect()
    });
    assert!(
        offered.contains(&"deployments.apps".to_owned()),
        "{offered:?}"
    );
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "services" }))
        .unwrap();
    assert_eq!(open_kind_of_set(cx, &t), KindId::new("", "services"));
}

// covers UP-33, UP-84: the set's namespace filter narrows every member's rows, offers their
// namespaces, stays across a kind change, and leaves each cluster's own filter alone.
#[gpui_kit::test]
async fn the_set_has_a_namespace_filter_of_its_own(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    two_namespaces(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    let offered = t.workspace.read_with(cx, |ws, _| ws.namespace_names());
    assert_eq!(offered, ["default", "demo"]);

    t.click(cx, "list-namespace-filter");
    t.wait_for_element(cx, "ns-demo").await;
    t.click(cx, "ns-demo");
    cx.run_until_parked();
    assert_eq!(set_filter(cx, &t), ["demo"]);
    assert!(row_shown(cx, &t, "kind-beta", "worker"));
    assert!(!row_shown(cx, &t, "kind-alpha", "api"));
    for cluster in ["kind-alpha", "kind-beta"] {
        let own = t
            .workspace
            .read_with(cx, |ws, _| ws.namespace_filter_of(&cluster.to_owned()));
        assert!(own.is_empty(), "{cluster}: {own:?}");
    }

    t.press(cx, "escape");
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "services" }))
        .unwrap();
    assert_eq!(set_filter(cx, &t), ["demo"]);

    t.dispatch(cx, "workspace::ShowAllNamespaces", Value::Null)
        .unwrap();
    assert!(set_filter(cx, &t).is_empty());
}

// covers UP-84: the filter is off where it would narrow nothing shown: a cluster-scoped kind,
// and the set's dashboard.
#[gpui_kit::test]
async fn the_set_filter_is_off_where_nothing_shown_has_namespaces(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let shown = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.set_namespace_filter_shown(cx))
    };
    assert!(shown(cx));
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "nodes" }))
        .unwrap();
    cx.run_until_parked();
    assert!(!shown(cx));
    let button = t.find(cx, "namespace-filter-button").unwrap();
    assert!(t.find(cx, "list-namespace-filter").is_none());
    assert_eq!(button.disabled(), Some(true));

    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    cx.run_until_parked();
    let refused = t.dispatch(
        cx,
        "workspace::SetNamespaces",
        json!({ "namespaces": ["demo"] }),
    );
    assert!(refused.is_err());
}

// covers UP-84: choosing namespaces ends a narrowing to one object, so the choice shows.
#[gpui_kit::test]
async fn choosing_namespaces_ends_a_narrowing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().list.clone());
    list.update(cx, |list, cx| {
        let mut objects = flint_core::combined::CombinedObjects::default();
        objects.extend("kind-beta", [], ["default/web".to_owned()]);
        list.show_objects("one".into(), Arc::new(objects), cx);
    });
    t.dispatch(
        cx,
        "workspace::SetNamespaces",
        json!({ "namespaces": ["default"] }),
    )
    .unwrap();
    assert!(list.read_with(cx, |list, _| list.objects_label().is_none()));
}

fn narrow_to_one_object(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> gpui_kit::Entity<crate::ui::list::combined::CombinedResourceList> {
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().list.clone());
    list.update(cx, |list, cx| {
        let mut objects = flint_core::combined::CombinedObjects::default();
        objects.extend("kind-beta", [], ["default/web".to_owned()]);
        list.show_objects("one".into(), Arc::new(objects), cx);
    });
    list
}

// covers UP-84: choosing all namespaces, or the namespaces already chosen, still ends a narrowing.
#[gpui_kit::test]
async fn the_same_namespaces_end_a_narrowing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let list = narrow_to_one_object(cx, &t);
    t.dispatch(cx, "workspace::ShowAllNamespaces", Value::Null)
        .unwrap();
    assert!(list.read_with(cx, |list, _| list.objects_label().is_none()));

    t.dispatch(
        cx,
        "workspace::SetNamespaces",
        json!({ "namespaces": ["default"] }),
    )
    .unwrap();
    let list = narrow_to_one_object(cx, &t);
    t.dispatch(
        cx,
        "workspace::SetNamespaces",
        json!({ "namespaces": ["default"] }),
    )
    .unwrap();
    assert!(list.read_with(cx, |list, _| list.objects_label().is_none()));
}

// covers UP-84: opening the kind that is already open shows all of it again.
#[gpui_kit::test]
async fn opening_the_open_kind_ends_a_narrowing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = connected_set(cx, dir.path()).await;
    let list = narrow_to_one_object(cx, &t);
    t.dispatch(cx, "workspace::OpenView", json!({ "kind": "pods" }))
        .unwrap();
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.objects_label().is_none()));
}
