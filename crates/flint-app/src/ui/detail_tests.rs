//! View tests for the detail pane in the main window: what it shows of a fetched object, its
//! tabs and toggles (through the registry and their keys), Secret values, and the banners for
//! a stale or deleted object.
//!
//! The silent cluster never answers, so the core's fetch fails ("not connected"). Tests check
//! that failure, then show an object as a finished fetch would ([`show_fetched`]).

use flint_core::{KindId, KindSnapshot, ObjectDetail, SyncState};
use gpui_kit::component::input::EditorState;
use gpui_kit::test::{TestAppContextExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{DetailTab, DetailView, Fetch};
use crate::ui::object::MASK;
use crate::ui::registry::ActionError;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, assert_focused_input, entry, objects, open_workspace, standard_sections,
    weaken,
};

/// Shows `detail` as a fetch that succeeds does ([`DetailView::show_fetched`]).
fn show_fetched(cx: &mut TestAppContext, t: &TestWorkspace, detail: ObjectDetail) {
    let view = t.detail(cx).expect("the detail pane is open");
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |view, cx| view.show_fetched(detail, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

/// An object as the core returns it: managedFields split off, YAML rendered.
fn fetched(mut object: Value, events: Vec<Value>) -> ObjectDetail {
    let managed_fields = object["metadata"]
        .as_object_mut()
        .and_then(|m| m.remove("managedFields"));
    ObjectDetail {
        yaml: serde_saphyr::to_string(&object).unwrap(),
        object,
        managed_fields,
        events: events
            .into_iter()
            .map(|e| serde_json::from_value(e).unwrap())
            .collect(),
        events_truncated: false,
        events_error: None,
    }
}

fn pod(name: &str) -> ObjectDetail {
    fetched(
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name,
                "namespace": "demo",
                "uid": format!("uid-{name}"),
                "resourceVersion": "1",
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "labels": {"app": "api", "tier": "backend"},
                "annotations": {"note": "hello"},
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "api-5d9f",
                    "uid": "rs-1", "controller": true
                }],
                "managedFields": [{"manager": "kubectl", "operation": "Apply"}]
            },
            "spec": {"containers": [{"name": "app", "image": "nginx"}]},
            "status": {"conditions": [{
                "type": "Ready", "status": "False", "reason": "ContainersNotReady",
                "message": "containers with unready status: [app]",
                "lastTransitionTime": "2026-01-01T00:01:00Z"
            }]}
        }),
        vec![json!({
            "metadata": {"name": format!("{name}.1"), "namespace": "demo"},
            "involvedObject": {"kind": "Pod", "name": name, "namespace": "demo"},
            "type": "Warning", "reason": "BackOff", "message": "Back-off restarting",
            "count": 3, "lastTimestamp": "2026-01-01T00:02:00Z"
        })],
    )
}

fn view(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<DetailView> {
    t.detail(cx).expect("the detail pane is open")
}

/// Opens `kind` on a connected `kind-alpha` with `rows`, and selects `name` in `demo`.
async fn open_and_select(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    kind: KindId,
    rows: &[(&str, &str, i64)],
    name: &str,
) {
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(
        cx,
        kind.plural(),
        objects(kind.clone(), rows, SyncState::Synced, 1),
    )
    .await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": name}),
    )
    .unwrap();
}

/// Waits until the core's fetch has failed (the cluster is not connected in the core).
async fn wait_for_failed_fetch(cx: &mut TestAppContext, t: &TestWorkspace) {
    let view = view(cx, t);
    cx.wait_for(t.window, WAIT, move |_, cx| {
        matches!(&view.read(cx).fetch, Fetch::Failed(e) if e.contains("not connected"))
    })
    .await;
}

// covers UP-23, UP-47: a pane of a kind with neither logs nor a shell (a ConfigMap) draws no
// Logs or Shell button and no caption, loading or failed.
#[gpui_kit::test]
async fn a_configmap_pane_has_no_logs_or_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let mut sections = standard_sections();
    sections[2]
        .entries
        .push(entry("", "configmaps", "ConfigMap", "Config Maps", true));
    t.connect_alpha(cx, sections).await;
    let kind = KindId::new("", "configmaps");
    t.open_kind(
        cx,
        "configmaps",
        objects(kind, &[("demo", "settings", 0)], SyncState::Synced, 1),
    )
    .await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "settings"}),
    )
    .unwrap();
    t.wait_for_element(cx, "detail").await;
    let none = |cx: &mut TestAppContext| {
        ["detail-logs", "detail-shell", "detail-captions"].map(|id| t.find(cx, id).is_some())
    };
    assert_eq!(none(cx), [false; 3], "loading");
    wait_for_failed_fetch(cx, &t).await;
    assert_eq!(none(cx), [false; 3], "failed");
}

// covers UP-23: an object Argo CD manages says so in the header, and one nothing manages does not.
#[gpui_kit::test]
async fn the_header_marks_an_object_a_gitops_controller_manages(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    assert!(t.find(cx, "detail-managed-by").is_none(), "nothing loaded");

    show_fetched(cx, &t, pod("api"));
    assert!(t.find(cx, "detail-managed-by").is_none(), "not managed");

    let mut managed = pod("api");
    managed.object["metadata"]["annotations"]["argocd.argoproj.io/tracking-id"] =
        json!("shop:/Pod:demo/api");
    show_fetched(cx, &t, managed);
    assert!(t.find(cx, "detail-managed-by").is_some());
    let v = view(cx, &t);
    let shown = v.read_with(cx, |v, _| match &v.fetch {
        Fetch::Loaded { overview, .. } => overview.managed_by.as_ref().map(ToString::to_string),
        _ => None,
    });
    assert_eq!(shown.as_deref(), Some("Argo CD: shop"));
}

// covers UP-132: a Secret an ExternalSecret syncs says so in a "Synced by" line, from its owner
// reference only; one nothing syncs has no such line, and its values stay masked.
#[gpui_kit::test]
async fn a_synced_secret_shows_a_synced_by_line(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let secrets = KindId::new("", "secrets");
    open_and_select(cx, &t, secrets, &[("demo", "db-creds", 0)], "db-creds").await;
    wait_for_failed_fetch(cx, &t).await;
    let secret = |owners: Value| {
        fetched(
            json!({
                "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
                "metadata": {"name": "db-creds", "namespace": "demo", "uid": "uid-db-creds",
                             "resourceVersion": "1", "ownerReferences": owners},
                "data": {"password": "aHVudGVyMg=="}
            }),
            Vec::new(),
        )
    };
    show_fetched(cx, &t, secret(json!([])));
    assert!(t.find(cx, "detail-synced-by").is_none(), "not synced");
    show_fetched(
        cx,
        &t,
        secret(
            json!([{"apiVersion": "external-secrets.io/v1beta1", "kind": "ExternalSecret",
                       "name": "db", "uid": "o", "controller": true}]),
        ),
    );
    assert!(t.find(cx, "detail-synced-by").is_some());
    assert!(t.find(cx, "detail-managed-by").is_none());
    let v = view(cx, &t);
    let shown = v.read_with(cx, |v, _| match &v.fetch {
        Fetch::Loaded { overview, .. } => overview.managed_by.as_ref().map(ToString::to_string),
        _ => None,
    });
    assert_eq!(shown.as_deref(), Some("External Secrets: demo/db"));
    assert_eq!(
        t.description(cx, "reveal-password").as_deref(),
        Some("Reveal value")
    );
}

// covers UP-23: the pane shows the object's metadata, labels, owners, conditions and events,
// and read-only YAML without managedFields until asked. Its tabs switch with the registry, their
// keys and clicks, and moving to another row keeps the tab.
#[gpui_kit::test]
async fn the_detail_pane_shows_the_fetched_object(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(
        cx,
        &t,
        KindId::pods(),
        &[("demo", "api", 0), ("demo", "web", 1)],
        "api",
    )
    .await;
    wait_for_failed_fetch(cx, &t).await;
    assert!(t.find(cx, "detail").is_some());

    show_fetched(cx, &t, pod("api"));
    let v = view(cx, &t);
    let (overview, events) = v.read_with(cx, |v, _| match &v.fetch {
        Fetch::Loaded { detail, overview } => ((**overview).clone(), detail.events.len()),
        _ => panic!("not loaded"),
    });
    assert_eq!(overview.name, "api");
    assert_eq!(overview.namespace.as_deref(), Some("demo"));
    assert_eq!(
        overview.labels,
        [
            ("app".to_owned(), "api".to_owned()),
            ("tier".to_owned(), "backend".to_owned())
        ]
    );
    assert_eq!(overview.owners.len(), 1);
    assert!(overview.owners[0].controller);
    assert_eq!(overview.conditions[0].type_, "Ready");
    assert_eq!(overview.conditions[0].status, "False");
    assert_eq!(events, 1);
    let yaml = v.read_with(cx, |v, _| v.yaml_text.clone());
    assert!(yaml.contains("name: api"), "{yaml}");
    assert!(!yaml.contains("managedFields"), "{yaml}");
    // Labels start open, annotations closed.
    assert_eq!(
        v.read_with(cx, |v, _| (v.labels_open(), v.show_annotations)),
        (true, false)
    );
    t.dispatch(cx, "detail::ToggleLabels", Value::Null).unwrap();
    t.dispatch(cx, "detail::ToggleAnnotations", Value::Null)
        .unwrap();
    assert_eq!(
        v.read_with(cx, |v, _| (v.labels_open(), v.show_annotations)),
        (false, true)
    );
    // Not a Secret: no values to reveal.
    assert!(!t.available(cx).contains(&"detail::ToggleSecretValue"));

    // Show YAML's key shows the YAML, where managedFields can be shown.
    t.press_key_of(cx, "detail::ShowYaml");
    assert_eq!(v.read_with(cx, |v, _| v.tab()), DetailTab::Yaml);
    let yaml_tab = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            window.find_by_label("YAML").selected()
        })
        .unwrap();
    assert_eq!(yaml_tab, Some(true));
    assert_eq!(
        t.label(cx, "toggle-managed-fields").as_deref(),
        Some("Show managedFields")
    );
    t.click(cx, "toggle-managed-fields");
    let shown = v.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        shown.read(cx).yaml_text.contains("managedFields")
    })
    .await;
    assert_eq!(
        t.label(cx, "toggle-managed-fields").as_deref(),
        Some("Hide managedFields")
    );

    // The next row opens on the same tab; Show Overview's key goes back to the overview.
    t.dispatch(cx, "resource_list::SelectNext", Value::Null)
        .unwrap();
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    let next = view(cx, &t);
    assert_eq!(next.read_with(cx, |v, _| v.object().name.clone()), "web");
    assert_eq!(next.read_with(cx, |v, _| v.tab()), DetailTab::Yaml);
    t.press_key_of(cx, "detail::ShowOverview");
    assert_eq!(next.read_with(cx, |v, _| v.tab()), DetailTab::Overview);
    // The tabs are clickable too.
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let tab = window.find_by_label("YAML");
        window.click(tab.path().last().unwrap().clone(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(next.read_with(cx, |v, _| v.tab()), DetailTab::Yaml);
}

// covers UP-23: a Secret's values stay masked, in the Overview and in the YAML, until revealed
// one key at a time.
#[gpui_kit::test]
async fn secret_values_stay_masked_until_revealed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let secrets = KindId::new("", "secrets");
    open_and_select(cx, &t, secrets, &[("demo", "db-creds", 0)], "db-creds").await;
    wait_for_failed_fetch(cx, &t).await;
    // "hunter2", base64.
    show_fetched(
        cx,
        &t,
        fetched(
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "type": "Opaque",
                "metadata": {"name": "db-creds", "namespace": "demo", "uid": "uid-db-creds",
                             "resourceVersion": "1"},
                "data": {"password": "aHVudGVyMg=="}
            }),
            Vec::new(),
        ),
    );
    let v = view(cx, &t);
    assert!(v.read_with(cx, |v, _| v.revealed.is_empty()));
    assert_eq!(
        t.description(cx, "reveal-password").as_deref(),
        Some("Reveal value")
    );
    assert!(t.available(cx).contains(&"detail::ToggleSecretValue"));
    assert!(matches!(
        t.dispatch(cx, "detail::ToggleSecretValue", json!({"key": "token"})),
        Err(ActionError::Rejected { .. })
    ));

    t.click(cx, "reveal-password");
    assert!(v.read_with(cx, |v, _| v.revealed.contains("password")));
    assert_eq!(
        t.description(cx, "reveal-password").as_deref(),
        Some("Hide value")
    );
    t.dispatch(cx, "detail::ToggleSecretValue", json!({"key": "password"}))
        .unwrap();
    assert!(v.read_with(cx, |v, _| v.revealed.is_empty()));

    t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
    let yaml = v.read_with(cx, |v, _| v.yaml_text.clone());
    assert!(yaml.contains(MASK), "{yaml}");
    assert!(
        !yaml.contains("aHVudGVyMg") && !yaml.contains("hunter2"),
        "{yaml}"
    );
}

// covers UP-20, UP-23: the pane never passes stale data off as current. A refresh that fails
// keeps the last copy under an error banner; an object deleted from the list stays shown,
// marked as deleted. Esc in the list closes the pane.
#[gpui_kit::test]
async fn banners_mark_a_stale_or_deleted_object(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(
        cx,
        &t,
        KindId::pods(),
        &[("demo", "api", 0), ("demo", "web", 0)],
        "api",
    )
    .await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let v = view(cx, &t);

    t.click(cx, "detail-refresh");
    let refreshed = v.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let v = refreshed.read(cx);
        !v.fetching && v.refresh_error.is_some()
    })
    .await;
    let (loaded, error) = v.read_with(cx, |v, _| {
        (
            matches!(v.fetch, Fetch::Loaded { .. }),
            v.refresh_error.clone().unwrap(),
        )
    });
    assert!(loaded, "the last copy stays");
    assert!(error.contains("not connected"), "{error}");
    assert!(!v.read_with(cx, |v, _| v.gone));

    // The watch reports api deleted.
    t.feed_list(
        cx,
        objects(KindId::pods(), &[("demo", "web", 0)], SyncState::Synced, 2),
    )
    .await;
    assert!(v.read_with(cx, |v, _| v.gone));
    assert!(t.detail(cx).is_some());

    // Esc, with focus on the list, clears the selection and closes the pane.
    let list = t.list(cx).unwrap();
    let focus = list.read_with(cx, |l, _| l.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    t.press(cx, "escape");
    assert!(t.detail(cx).is_none());
    assert_eq!(t.selected(cx), None);
}

/// Publishes `state` for Pods on `kind-alpha` as a watch would. Keep the value while the test runs.
fn publish_sync(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    state: SyncState,
) -> impl Sized + use<> {
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.store_for_tests(KindSnapshot {
        cluster: "kind-alpha".into(),
        kind: KindId::pods(),
        state,
        ..Default::default()
    })
}

fn stale_banner(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    view(cx, t).read_with(cx, |v, _| {
        v.view_state()
            .banners
            .into_iter()
            .find(|b| b.id == "detail-stale")
            .map(|b| b.text)
    })
}

/// Waits until the stale notice contains `text`.
async fn wait_for_stale(cx: &mut TestAppContext, t: &TestWorkspace, text: &'static str) {
    let v = view(cx, t);
    cx.wait_for(t.window, WAIT, move |_, cx| {
        v.read(cx)
            .view_state()
            .banners
            .iter()
            .any(|b| b.id == "detail-stale" && b.text.contains(text))
    })
    .await;
}

// covers UP-20, UP-23: while the kind is not current, an open pod says it may be out of date and
// when it last updated, on every state that is not current. The return of the connection fetches
// it again, and the notice stays until a fetch has succeeded. Nothing about editing changes.
#[gpui_kit::test]
async fn a_pod_open_through_an_outage_stays_marked_until_fetched(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    assert_eq!(stale_banner(cx, &t), None);
    let v = view(cx, &t);
    let editable = v.read_with(cx, |v, _| v.can_start_edit());

    let _sync = publish_sync(
        cx,
        &t,
        SyncState::Reconnecting {
            error: Some("connection refused".into()),
        },
    );
    wait_for_stale(cx, &t, "connection refused").await;
    let text = stale_banner(cx, &t).unwrap();
    assert!(text.contains("may be out of date"), "{text}");
    assert!(text.contains("Last updated"), "{text}");
    assert_eq!(v.read_with(cx, |v, _| v.can_start_edit()), editable);

    let _sync = publish_sync(
        cx,
        &t,
        SyncState::RetryingRefusal {
            error: "forbidden for now".into(),
            cause: Some(flint_core::RefusalCause::Denied),
        },
    );
    wait_for_stale(cx, &t, "forbidden for now").await;

    // Back: the fetch runs and fails here, so the copy is still not known to be current.
    let _sync = publish_sync(cx, &t, SyncState::Synced);
    let fetched = v.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let v = fetched.read(cx);
        !v.fetching
            && v.refresh_error
                .as_deref()
                .is_some_and(|e| e.contains("not connected"))
    })
    .await;
    assert!(stale_banner(cx, &t).is_some(), "not fetched since");
    assert!(t.find(cx, "detail-retry").is_some());

    show_fetched(cx, &t, pod("api"));
    assert_eq!(stale_banner(cx, &t), None);
}

// covers UP-20, UP-23: a pane that failed during an outage fetches again when the connection
// returns, and its error has a Retry.
#[gpui_kit::test]
async fn a_failed_pane_refetches_when_the_connection_returns(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    let v = view(cx, &t);
    v.update(cx, |v, cx| v.show_failed("connection refused".into(), cx));
    cx.run_until_parked();
    assert!(t.find(cx, "detail-retry").is_some());

    let _sync = publish_sync(cx, &t, SyncState::Synced);
    wait_for_failed_fetch(cx, &t).await;

    v.update(cx, |v, cx| v.show_failed("connection refused".into(), cx));
    cx.run_until_parked();
    t.click(cx, "detail-retry");
    wait_for_failed_fetch(cx, &t).await;
}

/// `pod(name)` as the object that took the name after the first one was deleted.
fn replacement(name: &str) -> ObjectDetail {
    let mut detail = pod(name);
    detail.object["metadata"]["uid"] = "uid-replacement".into();
    detail.object["metadata"]["labels"]["replacement"] = "yes".into();
    detail
}

// covers UP-20, UP-23: a pod deleted and recreated under its name during an outage: the fetch on
// the return finds the new pod. The old copy stays, marked deleted, and no edit can start from it.
#[gpui_kit::test]
async fn a_replacement_under_the_same_name_is_not_shown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let v = view(cx, &t);
    let before = v.read_with(cx, |v, _| v.yaml_text.clone());

    show_fetched(cx, &t, replacement("api"));

    v.read_with(cx, |v, _| {
        assert!(v.gone);
        assert_eq!(v.yaml_text, before);
        assert!(!v.yaml_text.contains("replacement"));
        let Fetch::Loaded { detail, .. } = &v.fetch else {
            panic!("the old copy stays");
        };
        assert_eq!(detail.object["metadata"]["uid"], "uid-api");
        assert!(!v.can_start_edit());
        assert_eq!(v.edit_blocked().as_deref(), Some("This object was deleted"));
    });
}

// covers UP-20, UP-23: with no copy to keep, the replacement is still not shown as the object.
#[gpui_kit::test]
async fn a_replacement_is_not_shown_in_a_pane_with_no_copy(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;

    show_fetched(cx, &t, replacement("api"));

    let v = view(cx, &t);
    v.read_with(cx, |v, _| {
        assert!(v.gone);
        assert!(matches!(&v.fetch, Fetch::Failed(e) if e.contains("new one")));
        assert!(!v.can_start_edit());
    });
}

// covers UP-20: a list that publishes rows while another namespace loads does not make a fetched
// copy read as current.
#[gpui_kit::test]
async fn a_fetched_copy_is_stale_while_the_kind_loads(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));

    let _sync = publish_sync(cx, &t, SyncState::Loading);
    wait_for_stale(cx, &t, "Still loading").await;
}

// covers UP-27: a pane with no copy says reconnecting during an outage, without a spinner or a
// fetch error, and goes back to its own message when the connection returns.
#[gpui_kit::test]
async fn a_pane_without_a_copy_says_reconnecting(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;

    let _sync = publish_sync(
        cx,
        &t,
        SyncState::Reconnecting {
            error: Some("the connection dropped".into()),
        },
    );
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("detail-reconnecting").is_some()
            && window.try_find("detail-fetch-error").is_none()
    })
    .await;

    let _sync = publish_sync(cx, &t, SyncState::Synced);
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("detail-reconnecting").is_none()
    })
    .await;
}

// covers UP-20, UP-23: an outage the subscription skipped (it only saw the kind current again)
// still retries a held error, and further updates during a lasting failure wait their turn.
#[gpui_kit::test]
async fn a_held_error_retries_on_a_skipped_outage_within_a_limit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    let v = view(cx, &t);
    let _sync = publish_sync(cx, &t, SyncState::Synced);
    cx.run_until_parked();
    cx.executor()
        .advance_clock(crate::ui::detail::sync::error_retry_delay(16));
    cx.run_until_parked();
    wait_for_failed_fetch(cx, &t).await;

    v.update(cx, |v, cx| v.show_failed("connection refused".into(), cx));
    let _sync = publish_sync(cx, &t, SyncState::Synced);
    wait_for_failed_fetch(cx, &t).await;

    v.update(cx, |v, cx| v.show_failed("connection refused".into(), cx));
    let _sync = publish_sync(cx, &t, SyncState::Synced);
    cx.run_until_parked();
    assert!(
        v.read_with(cx, |v, _| {
            matches!(&v.fetch, Fetch::Failed(e) if e == "connection refused")
        }),
        "the next retry waits"
    );
    cx.executor()
        .advance_clock(crate::ui::detail::sync::error_retry_delay(16));
    wait_for_failed_fetch(cx, &t).await;
}

// covers UP-20: the state's notice keeps the time after a long server error, with its values
// hidden.
#[gpui_kit::test]
async fn the_stale_state_keeps_the_time_after_a_long_error(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));

    let error = format!("refused \"hidden-value\" {}", "long ".repeat(200));
    let _sync = publish_sync(cx, &t, SyncState::Reconnecting { error: Some(error) });
    wait_for_stale(cx, &t, "Last updated").await;
    let text = stale_banner(cx, &t).unwrap();
    assert!(!text.contains("hidden-value"), "{text}");
    assert!(text.ends_with("Ages are as of then."), "{text}");
}

// covers UP-04, UP-23: Cmd-R (Refresh and Retry Connection share it) fetches the shown object
// again on a connected cluster, and retries the connection on a failed one.
#[gpui_kit::test]
async fn the_refresh_key_refetches_or_retries(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let v = view(cx, &t);
    assert!(v.read_with(cx, |v, _| v.refresh_error.is_none()));
    let attempts = t.connection_attempts("kind-alpha");

    t.press_key_of(cx, "detail::Refresh");
    let refetched = v.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        refetched.read(cx).refresh_error.is_some()
    })
    .await;
    assert_eq!(
        t.connection_attempts("kind-alpha"),
        attempts,
        "no reconnect"
    );

    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| {
        matches!(s, flint_core::ConnectionState::Failed(_))
    })
    .await;
    let attempts = t.connection_attempts("kind-beta");
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::RetryConnection");
    t.wait_for_attempts(cx, "kind-beta", attempts + 1).await;
}

/// Shows the open pane's YAML and moves focus into it, as a click to select and copy does, so the
/// window holds the editor as its focused text field. Returns the pane and the editor.
fn focus_yaml(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> (Entity<DetailView>, Entity<EditorState>) {
    t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
    cx.run_until_parked();
    let pane = view(cx, t);
    let yaml = pane.read_with(cx, |d, _| d.yaml.clone());
    cx.update_window(t.window, |_, window, cx| {
        let focus = gpui_kit::Focusable::focus_handle(yaml.read(cx), cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_focused_input(cx, t.window, "the YAML");
    (pane, yaml)
}

// A detail pane closed while its YAML has focus is freed with its editor. The window keeps the
// focused text field registered (gpui-component's `WindowState`, a strong handle) until asked
// after focus moved on.
#[gpui_kit::test]
async fn a_detail_pane_closed_from_its_yaml_is_released(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(
        cx,
        "pods",
        objects(KindId::pods(), &[("demo", "api", 0)], SyncState::Synced, 1),
    )
    .await;

    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "api"}),
    )
    .unwrap();
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let (pane, yaml) = focus_yaml(cx, &t);
    let (pane, yaml) = (weaken(pane), weaken(yaml));
    t.dispatch(cx, "detail::Close", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(t.detail(cx).is_none());
    pane.assert_released();
    yaml.assert_released();
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

// A detail pane whose YAML had focus when a dock tab took it, replaced by another row's pane
// before it draws again, is freed with its editor: focus stays in the dock, so only the
// replacement itself can let the window drop the field.
#[gpui_kit::test]
async fn a_detail_pane_replaced_from_the_dock_is_released(cx: &mut TestAppContext) {
    use crate::ui::log_view::LogRequest;
    use crate::ui::registry::{self, SelectRow};
    use flint_core::{LogSubject, LogTarget};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(
        cx,
        &t,
        KindId::pods(),
        &[("demo", "api", 0), ("demo", "web", 0)],
        "api",
    )
    .await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let (pane, yaml) = focus_yaml(cx, &t);
    let (pane, yaml) = (weaken(pane), weaken(yaml));
    let list = t.list(cx).unwrap();

    // A log tab takes focus, and another row is selected before the pane draws again.
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let request = LogRequest {
                cluster: "kind-alpha".into(),
                subject: LogSubject::Pod(LogTarget {
                    namespace: "demo".into(),
                    pod: "api".into(),
                    container: None,
                }),
                previous: false,
            };
            ws.open_logs(request, true, window, cx);
        });
        let focus = list.read(cx).focus_handle().clone();
        let select = SelectRow {
            namespace: Some("demo".into()),
            name: "web".into(),
        };
        registry::dispatch_in(&focus, &select, window, cx).unwrap();
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    pane.assert_released();
    yaml.assert_released();
}

// A closed detail pane is freed, with its YAML editor and fetch task.
#[gpui_kit::test]
async fn a_closed_detail_pane_is_released(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(
        cx,
        "pods",
        objects(KindId::pods(), &[("demo", "api", 0)], SyncState::Synced, 1),
    )
    .await;

    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "api"}),
    )
    .unwrap();
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod("api"));
    let pane = view(cx, &t).downgrade();
    t.dispatch(cx, "detail::Close", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(t.detail(cx).is_none());
    pane.assert_released();
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

/// A quick measure of what one frame of the YAML view costs for a large document (a Pod with
/// 8,000 annotations, about 8,000 lines). Ignored: run it with an optimized build,
/// `--ignored --nocapture`.
#[gpui_kit::test]
#[ignore = "measurement: run with --release --ignored --nocapture"]
async fn measure_frame_cost_with_a_large_yaml_document(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    let annotations: serde_json::Map<String, Value> = (0..8_000)
        .map(|i| {
            (
                format!("example.com/key-{i:05}"),
                json!(format!("value {i}")),
            )
        })
        .collect();
    let big = fetched(
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": "api", "namespace": "demo", "uid": "uid-api",
                "resourceVersion": "1", "annotations": annotations
            },
            "spec": {"containers": [{"name": "app", "image": "nginx"}]}
        }),
        vec![],
    );
    show_fetched(cx, &t, big);
    focus_yaml(cx, &t);
    let frames = 300usize;
    let mut times = Vec::with_capacity(frames);
    for _ in 0..frames {
        let started = std::time::Instant::now();
        cx.update_window(t.window, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        times.push(started.elapsed());
    }
    times.sort();
    let (p50, p95) = (times[frames / 2], times[frames * 95 / 100]);
    eprintln!("large YAML: p50 {p50:?}, p95 {p95:?} per frame (headless, {frames} frames)");
}

/// How long the annotation's key is: far more than the pane fits.
const LONG_KEY: usize = 400;

/// A pod whose annotation is far wider than the pane. In its key: a long value would be written
/// as a folded block of short lines.
fn long_line_pod() -> ObjectDetail {
    fetched(
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": "api", "namespace": "demo", "uid": "uid-api", "resourceVersion": "1",
                "annotations": {"x".repeat(LONG_KEY): "note"}
            },
            "spec": {"containers": [{"name": "app", "image": "nginx"}]}
        }),
        vec![],
    )
}

/// The heights of the long annotation's line and of the first line, and how far right the editor
/// reaches past the window.
fn yaml_layout(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    editor: &Entity<EditorState>,
) -> (f32, f32, f32) {
    for _ in 0..2 {
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    cx.update_window(t.window, |_, window, cx| {
        let editor = editor.read(cx);
        let long = editor
            .value()
            .lines()
            .position(|line| line.len() > LONG_KEY)
            .expect("the annotation is one line of the YAML");
        let height = |row| f32::from(editor.row_bounds(row).expect("laid out").size.height);
        let past = editor.input_bounds().right() - window.viewport_size().width;
        (height(long), height(0), f32::from(past))
    })
    .unwrap()
}

// covers UP-23: a long line wraps in the read-only YAML. The edit keeps it on one line, which
// scrolls inside the pane.
#[gpui_kit::test]
async fn long_yaml_lines_wrap_when_read_and_scroll_when_edited(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, long_line_pod());
    t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
    cx.run_until_parked();

    let pane = view(cx, &t);
    let yaml = pane.read_with(cx, |d, _| d.yaml.clone());
    let (long, short, past) = yaml_layout(cx, &t, &yaml);
    assert!(long >= short * 2., "wrapped: {long} against {short}");
    assert!(past <= 0.5, "inside the window: {past}");

    cx.update_window(t.window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.start_edit(window, cx))
    })
    .unwrap();
    let editor = pane.read_with(cx, |d, _| d.edit.as_ref().expect("editing").editor.clone());
    let (long, short, past) = yaml_layout(cx, &t, &editor);
    assert!(
        (long - short).abs() < 0.5,
        "one line: {long} against {short}"
    );
    assert!(past <= 0.5, "inside the window: {past}");
}

fn deployment(name: &str, containers: &[&str]) -> ObjectDetail {
    let containers: Vec<Value> = containers
        .iter()
        .map(|c| json!({"name": c, "image": format!("{c}:1")}))
        .collect();
    fetched(
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": name, "namespace": "demo", "uid": format!("uid-{name}"),
                "resourceVersion": "1", "creationTimestamp": "2026-01-01T00:00:00Z"
            },
            "spec": {"template": {"spec": {
                "initContainers": [{"name": "migrate", "image": "migrate:1"}],
                "containers": containers
            }}}
        }),
        Vec::new(),
    )
}

// covers #1168: a workload's Logs reads one container of every pod when one is named from its
// pod template; a name the template lacks, or a previous instance, is refused.
#[gpui_kit::test]
async fn a_workload_logs_one_container_of_every_pod(cx: &mut TestAppContext) {
    use crate::ui::log_view::LogRequest;
    use crate::ui::registry::OpenContainerLogs;
    use flint_core::{LogSubject, PodSet, WorkloadKind, WorkloadTarget};

    use super::Plan;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let kind = KindId::new("apps", "deployments");
    open_and_select(cx, &t, kind, &[("demo", "web", 0)], "web").await;
    wait_for_failed_fetch(cx, &t).await;
    let pane = view(cx, &t);
    let plan = |cx: &mut TestAppContext, container: Option<&str>, previous: bool| {
        pane.read_with(cx, |view, _| {
            view.log_plan::<OpenContainerLogs>(container, previous)
                .map(|plan| match plan {
                    Plan::Open(request) => Some(request),
                    Plan::Wait => None,
                })
                .map_err(|e| e.to_string())
        })
    };
    assert!(
        plan(cx, Some("app"), false).is_err(),
        "the containers are not known before the fetch"
    );
    show_fetched(cx, &t, deployment("web", &["app", "proxy"]));
    let request = |container: Option<&str>| LogRequest {
        cluster: "kind-alpha".into(),
        subject: LogSubject::Workload(WorkloadTarget {
            namespace: "demo".into(),
            pods: PodSet::Workload {
                kind: WorkloadKind::Deployment,
                name: "web".into(),
            },
            container: container.map(str::to_owned),
        }),
        previous: false,
    };
    assert_eq!(plan(cx, None, false), Ok(Some(request(None))));
    assert_eq!(
        plan(cx, Some("proxy"), false),
        Ok(Some(request(Some("proxy"))))
    );
    assert_eq!(
        plan(cx, Some("migrate"), false),
        Ok(Some(request(Some("migrate"))))
    );
    let unknown = plan(cx, Some("other"), false).unwrap_err();
    assert!(unknown.contains("no container other"), "{unknown}");
    let previous = plan(cx, Some("app"), true).unwrap_err();
    assert!(previous.contains("previous instance"), "{previous}");
    assert_eq!(
        pane.read_with(cx, |view, _| view.workload_log_containers().len()),
        3
    );
    // The picker's entry passes the registry's guard, as a click dispatches it.
    t.dispatch(
        cx,
        "detail::OpenContainerLogs",
        json!({"container": "proxy", "previous": false}),
    )
    .expect("a template container is a choice");

    // A deleted workload's pane opens no logs: a replacement may have its name.
    pane.update(cx, |view, cx| view.mark_gone(cx));
    let gone = plan(cx, None, false).unwrap_err();
    assert!(gone.contains("was deleted"), "{gone}");
    assert!(
        t.dispatch(
            cx,
            "detail::OpenContainerLogs",
            json!({"container": "proxy", "previous": false}),
        )
        .is_err(),
        "not offered on a deleted pane"
    );
}

// covers #1154: a workload's pane follows the use of its pods, so its Usage rings can show.
#[gpui_kit::test]
async fn a_workload_pane_follows_its_pods_usage(cx: &mut TestAppContext) {
    use crate::ui::list_usage::UsageSubject;
    use crate::ui::list_usage_workloads::OwnerChain;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let kind = KindId::new("apps", "deployments");
    open_and_select(cx, &t, kind, &[("demo", "web", 0)], "web").await;
    let pane = view(cx, &t);
    assert_eq!(
        pane.read_with(cx, |view, _| view.usage_subject),
        Some(UsageSubject::Workloads(OwnerChain::ViaReplicaSets))
    );
}

// covers #1154: a Pod's overview has a Containers section with each container's state, so a
// crash-looping container is seen without the YAML.
#[gpui_kit::test]
async fn a_pod_overview_shows_its_containers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    let mut detail = pod("api");
    detail.object["status"]["containerStatuses"] = json!([{
        "name": "app", "ready": false, "restartCount": 4,
        "state": {"waiting": {"reason": "CrashLoopBackOff"}},
        "lastState": {"terminated": {"reason": "Error", "exitCode": 2}}
    }]);
    show_fetched(cx, &t, detail);
    let state = t
        .find(cx, "container-state-app")
        .expect("a Containers section");
    assert_eq!(state.label(), Some("Waiting: CrashLoopBackOff"));
}

#[path = "detail_current_tests.rs"]
mod current_tests;

#[path = "detail_related_tests.rs"]
mod related_tests;
