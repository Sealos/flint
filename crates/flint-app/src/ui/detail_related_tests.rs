//! View tests for the detail pane's links to other objects (#1445): they open exactly the object
//! meant, on the cluster and connection the pane's object was read on, or say why not.

use flint_core::{KindId, NavSection, SyncState};
use gpui_kit::{TestAppContext, VisualTestContext, px, size};
use serde_json::{Value, json};

use super::*;
use crate::ui::support_tests::pods;

const OWNER: &str = "block-owner-0";

/// The usual kinds, with ReplicaSets, HPAs and the External Secrets Operator's.
fn sections() -> Vec<NavSection> {
    let eso =
        |plural, kind, namespaced| entry("external-secrets.io", plural, kind, kind, namespaced);
    let mut sections = standard_sections();
    sections[0].entries.extend([
        entry("apps", "replicasets", "ReplicaSet", "Replica Sets", true),
        entry(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            "Horizontal Pod Autoscalers",
            true,
        ),
        eso("externalsecrets", "ExternalSecret", true),
        eso("secretstores", "SecretStore", true),
        eso("clustersecretstores", "ClusterSecretStore", false),
    ]);
    sections
}

/// The workspace with `object` selected and shown as fetched.
async fn showing(
    cx: &mut TestAppContext,
    dir: &tempfile::TempDir,
    kind: KindId,
    object: ObjectDetail,
) -> TestWorkspace {
    let t = open_workspace(cx, dir.path()).await;
    // Tall enough for every section without scrolling.
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1500.), px(1400.)));
    let name = object.object["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    t.connect_alpha(cx, sections()).await;
    let rows = objects(kind.clone(), &[("demo", &name, 0)], SyncState::Synced, 1);
    t.open_kind(cx, kind.as_str(), rows).await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": name}),
    )
    .unwrap();
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, object);
    t
}

/// `pod("api")`, on node `n1`, whose owner has `uid`.
fn owned_pod(uid: &str) -> ObjectDetail {
    let mut detail = pod("api");
    detail.object["metadata"]["ownerReferences"][0]["uid"] = uid.into();
    detail.object["spec"]["nodeName"] = "n1".into();
    detail.object["status"]["podIP"] = "10.244.0.7".into();
    detail
}

async fn show_owned_pod(
    cx: &mut TestAppContext,
    dir: &tempfile::TempDir,
    uid: &str,
) -> TestWorkspace {
    showing(cx, dir, KindId::pods(), owned_pod(uid)).await
}

fn kind_shown(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    let list = t.list(cx).expect("a list is open");
    list.read_with(cx, |list, _| list.kind().to_string())
}

fn refusal(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
}

/// The kind, namespace and name the pane shows.
fn shown(cx: &mut TestAppContext, t: &TestWorkspace) -> (String, Option<String>, String) {
    view(cx, t).read_with(cx, |v, _| {
        let o = v.object();
        (o.kind.to_string(), o.namespace.clone(), o.name.clone())
    })
}

/// Moves focus to the pane, then with one Tab to its first link.
fn tab_to_first_link(cx: &mut TestAppContext, t: &TestWorkspace) {
    let v = view(cx, t);
    let focus = v.read_with(cx, |v, _| v.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    t.press(cx, "tab");
    let link = v.read_with(cx, |v, _| v.link_stops()[0].clone());
    let focused = cx.update_window(t.window, |_, window, _| link.is_focused(window));
    assert!(focused.unwrap(), "Tab goes from the pane to its first link");
}

// covers #1445: a pod's owner opens on the same cluster, and Go Back returns to the pod.
#[gpui_kit::test]
async fn an_owner_opens_and_back_returns(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = show_owned_pod(cx, &dir, "uid-api-5d9f").await;
    assert_eq!(
        t.label(cx, OWNER).as_deref(),
        Some("Open ReplicaSet api-5d9f")
    );
    t.click(cx, OWNER);
    assert_eq!(kind_shown(cx, &t), "replicasets.apps");
    let kind = KindId::new("apps", "replicasets");
    let rows = [("demo", "api-5d9f", 0), ("demo", "other", 0)];
    t.feed_list(cx, objects(kind, &rows, SyncState::Synced, 2))
        .await;
    let owner = (
        "replicasets.apps".into(),
        Some("demo".into()),
        "api-5d9f".into(),
    );
    assert_eq!(shown(cx, &t), owner);
    assert_eq!(refusal(cx, &t), None);

    t.dispatch(cx, "workspace::GoBack", Value::Null).unwrap();
    assert_eq!(kind_shown(cx, &t), "pods");
    t.feed_list(cx, pods(&[("demo", "api", 0)])).await;
    assert_eq!(shown(cx, &t).2, "api");
}

// covers #1445: another object that took the owner's name is not opened in its place, and the
// reason shows.
#[gpui_kit::test]
async fn a_replaced_owner_is_reported_and_not_opened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = show_owned_pod(cx, &dir, "uid-of-the-one-before").await;
    t.click(cx, OWNER);
    let kind = KindId::new("apps", "replicasets");
    let rows = objects(kind, &[("demo", "api-5d9f", 0)], SyncState::Synced, 2);
    t.feed_list(cx, rows).await;
    assert!(t.detail(cx).is_none(), "nothing is shown as the owner");
    assert_eq!(t.selected(cx), None);
    let why = refusal(cx, &t).expect("says why");
    assert!(why.starts_with("ReplicaSet api-5d9f was replaced"), "{why}");

    // Picking that row by hand is another matter.
    t.click(cx, "row-uid-api-5d9f");
    assert_eq!(shown(cx, &t).2, "api-5d9f");
}

// covers #1445: a link is not followed once its cluster is on another connection, or to a kind
// the cluster does not serve: the pane stays and the reason shows.
#[gpui_kit::test]
async fn a_link_that_cannot_be_followed_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut custom = owned_pod("uid-api-5d9f");
    let owners = custom.object["metadata"]["ownerReferences"]
        .as_array_mut()
        .unwrap();
    owners.push(
        json!({"apiVersion": "other.io/v1", "kind": "ReplicaSet", "name": "x",
                       "uid": "x"}),
    );
    let t = showing(cx, &dir, KindId::pods(), custom).await;
    t.click(cx, "block-owner-1");
    let why = refusal(cx, &t).expect("says why");
    assert!(
        why.contains("does not serve ReplicaSet of other.io"),
        "{why}"
    );
    assert_eq!(shown(cx, &t).2, "api");

    change_connections(cx, &t);
    t.click(cx, OWNER);
    let why = refusal(cx, &t).expect("says why");
    assert!(
        why.contains("has changed since this object was read"),
        "{why}"
    );
    assert_eq!(
        (kind_shown(cx, &t).as_str(), shown(cx, &t).2.as_str()),
        ("pods", "api")
    );
}

// covers #1445: a pod's Overview has its node, as a link, and its address.
#[gpui_kit::test]
async fn a_pod_links_to_its_node(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = show_owned_pod(cx, &dir, "uid-api-5d9f").await;
    assert_eq!(
        t.label(cx, "block-related-0").as_deref(),
        Some("Open Node n1")
    );
    t.click(cx, "block-related-0");
    assert_eq!(kind_shown(cx, &t), "nodes");
    let nodes = objects(
        KindId::new("", "nodes"),
        &[("", "n1", 0)],
        SyncState::Synced,
        2,
    );
    t.feed_list(cx, nodes).await;
    assert_eq!(shown(cx, &t), ("nodes".into(), None, "n1".into()));
}

fn synced_secret() -> ObjectDetail {
    fetched(
        json!({
            "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
            "metadata": {"name": "db-creds", "namespace": "demo", "uid": "uid-db-creds",
                "resourceVersion": "1",
                "annotations": {"meta.helm.sh/release-name": "web",
                                "meta.helm.sh/release-namespace": "shop"},
                "ownerReferences": [{"apiVersion": "external-secrets.io/v1",
                    "kind": "ExternalSecret", "name": "db", "uid": "uid-db",
                    "controller": true}]},
            "data": {"password": "aHVudGVyMg=="}
        }),
        Vec::new(),
    )
}

fn helm_tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock_view().read(cx).tab_count())
}

/// Puts every cluster on another connection than the one its objects were read on.
fn change_connections(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.stop_core_events(cx);
    t.model.update(cx, |model, _| {
        for cluster in &mut model.clusters {
            cluster.fingerprint = cluster.fingerprint.map(|now| now.wrapping_add(1));
        }
    });
}

// covers UP-164, #1445: the Helm link opens the release on the connection the object was read
// on, and is refused like every other link once that changed.
#[gpui_kit::test]
async fn a_helm_link_is_checked_like_the_others(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = showing(cx, &dir, KindId::new("", "secrets"), synced_secret()).await;
    change_connections(cx, &t);
    t.click(cx, "detail-helm-release");
    let why = refusal(cx, &t).expect("says why");
    assert!(
        why.contains("has changed since this object was read"),
        "{why}"
    );
    assert_eq!(helm_tabs(cx, &t), 0);

    let dir = tempfile::tempdir().unwrap();
    let t = showing(cx, &dir, KindId::new("", "secrets"), synced_secret()).await;
    t.click(cx, "detail-helm-release");
    assert_eq!((refusal(cx, &t), helm_tabs(cx, &t)), (None, 1));
}

// covers UP-33, #1445: Tab goes through every link in the order they are drawn, then on.
#[gpui_kit::test]
async fn tab_goes_through_every_link(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = showing(cx, &dir, KindId::new("", "secrets"), synced_secret()).await;
    tab_to_first_link(cx, &t);
    let v = view(cx, &t);
    let at = |cx: &mut TestAppContext| {
        let links = v.read_with(cx, |v, _| v.link_stops().to_vec());
        cx.update_window(t.window, |_, window, _| {
            links.iter().position(|link| link.is_focused(window))
        })
        .unwrap()
    };
    // The ExternalSecret and the release in the header, then the owner.
    assert_eq!(v.read_with(cx, |v, _| v.link_stops().len()), 3);
    for wanted in [Some(1), Some(2), None] {
        t.press(cx, "tab");
        assert_eq!(at(cx), wanted);
    }
    t.press(cx, "shift-tab");
    assert_eq!(at(cx), Some(2));
}

/// Follows the Secret's "Synced by" line with `open`, and checks where it leads.
async fn follow_synced_by(cx: &mut TestAppContext, open: fn(&mut TestAppContext, &TestWorkspace)) {
    let dir = tempfile::tempdir().unwrap();
    let t = showing(cx, &dir, KindId::new("", "secrets"), synced_secret()).await;
    open(cx, &t);
    assert_eq!(kind_shown(cx, &t), "externalsecrets.external-secrets.io");
    let kind = KindId::new("external-secrets.io", "externalsecrets");
    let rows = objects(kind.clone(), &[("demo", "db", 0)], SyncState::Synced, 2);
    t.feed_list(cx, rows).await;
    assert_eq!(
        shown(cx, &t),
        (kind.to_string(), Some("demo".into()), "db".into())
    );
}

// covers UP-132, #1445: a synced Secret names its ExternalSecret and opens it by mouse and by
// keyboard, and a Helm release it carries the annotations of is a link of its own.
#[gpui_kit::test]
async fn synced_by_opens_the_external_secret(cx: &mut TestAppContext) {
    follow_synced_by(cx, |cx, t| {
        let line = t.label(cx, "detail-synced-by").unwrap();
        assert!(line.starts_with("Synced by ExternalSecret db."), "{line}");
        let release = t.label(cx, "detail-helm-release").unwrap();
        assert!(release.contains("Helm release: shop/web"), "{release}");
        t.click(cx, "detail-synced-by");
    })
    .await;
}

#[gpui_kit::test]
async fn synced_by_opens_the_external_secret_from_the_keyboard(cx: &mut TestAppContext) {
    follow_synced_by(cx, |cx, t| {
        tab_to_first_link(cx, t);
        t.press(cx, "enter");
    })
    .await;
}

// covers #1445: an ExternalSecret links to its store and the Secret it writes; an autoscaler to
// what it scales.
#[gpui_kit::test]
async fn external_secrets_and_autoscalers_link_to_what_they_name(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let object = |version: &str, kind: &str, spec: Value| {
        fetched(
            json!({"apiVersion": version, "kind": kind,
                   "metadata": {"name": "db", "namespace": "demo", "uid": "uid-db"},
                   "spec": spec}),
            Vec::new(),
        )
    };
    let es = object(
        "external-secrets.io/v1",
        "ExternalSecret",
        json!({"secretStoreRef": {"name": "vault", "kind": "ClusterSecretStore"},
               "target": {"name": "db-creds"}}),
    );
    let kind = KindId::new("external-secrets.io", "externalsecrets");
    let t = showing(cx, &dir, kind, es).await;
    let label = |cx: &mut TestAppContext, id: &'static str| t.label(cx, id).unwrap();
    assert_eq!(
        label(cx, "block-related-0"),
        "Open ClusterSecretStore vault"
    );
    assert_eq!(label(cx, "block-related-1"), "Open Secret db-creds");
    t.click(cx, "block-related-1");
    assert_eq!(kind_shown(cx, &t), "secrets");

    let dir = tempfile::tempdir().unwrap();
    let hpa = object(
        "autoscaling/v2",
        "HorizontalPodAutoscaler",
        json!({"scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "db"}}),
    );
    let kind = KindId::new("autoscaling", "horizontalpodautoscalers");
    let t = showing(cx, &dir, kind, hpa).await;
    t.click(cx, "block-related-0");
    assert_eq!(kind_shown(cx, &t), "deployments.apps");
}
