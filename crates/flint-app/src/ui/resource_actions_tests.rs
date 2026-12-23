//! View tests for the resource actions (UP-53, UP-54): the row menu per kind, a protected
//! cluster, the scale and drain dialogs, and a whole write against a small local API server
//! whose first write answers with a conflict.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::{ConnectionState, Event, KindId, ObjectDetail, SyncState};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::InputEvent;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::row_actions_tests::{draw, menu, right_click, show_fetched};
use crate::ui::confirm;
use crate::ui::detail::{DetailView, TestPodLister};
use crate::ui::registry;
use crate::ui::resource_actions::{
    ResourceAction, RunningWrite, WriteKey, claim, record_progress, release, request, running_on,
};
use crate::ui::row_menu;
use crate::ui::support_tests::{
    CURRENT_GENERATION, TestWorkspace, WAIT, discovery, kubeconfig_yaml, objects,
    open_workspace_with, standard_sections,
};

const WRITES: [&str; 3] = ["Scale…", "Rollout Restart…", "Undo Rollout…"];

/// Connects `kind-alpha` with a discovery in which every kind can be deleted.
pub(super) async fn connect_deletable(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.connect_alpha(cx, standard_sections()).await;
    let mut found = discovery(standard_sections());
    for kind in &mut found.kinds {
        kind.verbs.push("delete".into());
    }
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(found)),
            error: None,
        },
    );
}

fn fetched(object: Value) -> ObjectDetail {
    ObjectDetail {
        object,
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }
}

fn node(name: &str, cordoned: bool) -> ObjectDetail {
    fetched(json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": name, "uid": format!("uid-{name}")},
        "spec": {"unschedulable": cordoned},
    }))
}

async fn open_nodes(cx: &mut TestAppContext, t: &TestWorkspace) {
    let nodes = objects(
        KindId::new("", "nodes"),
        &[("", "node-1", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "nodes", nodes).await;
}

async fn open_deployments(cx: &mut TestAppContext, t: &TestWorkspace) {
    let deployments = objects(
        KindId::new("apps", "deployments"),
        &[("demo", "web", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "deployments.apps", deployments).await;
}

async fn open_alpha(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    settings: &str,
) -> TestWorkspace {
    std::fs::write(dir.join("settings.toml"), settings).unwrap();
    open_workspace_with(cx, dir, crate::ui::support_tests::alpha_and_beta).await
}

// covers UP-53: a node's menu offers Cordon or Uncordon, whichever applies, Drain and Delete.
#[gpui_kit::test]
async fn a_nodes_menu_follows_whether_it_is_cordoned(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_nodes(cx, &t).await;
    right_click(cx, &t, "node-1").await;
    show_fetched(cx, &t, node("node-1", false));
    assert_eq!(
        menu(cx, &t),
        ["Copy Name", "", "Cordon…", "Drain…", "Delete…"]
    );
    show_fetched(cx, &t, node("node-1", true));
    assert_eq!(
        menu(cx, &t),
        ["Copy Name", "", "Uncordon…", "Drain…", "Delete…"]
    );
    assert!(
        t.dispatch(cx, "workspace::CordonNode", Value::Null)
            .is_err()
    );
    assert!(t.available(cx).contains(&"workspace::UncordonNode"));
}

// covers UP-140: Protect from Disruption and Allow Disruption are offered only on a cluster that
// serves Karpenter, on a node Karpenter manages once it has loaded, whichever applies.
#[gpui_kit::test]
async fn a_nodes_protection_is_offered_only_where_karpenter_manages_it(cx: &mut TestAppContext) {
    use flint_core::SectionKind;
    use flint_core::karpenter_protect::{DO_NOT_DISRUPT, NODE_POOL_LABEL};

    use super::row_actions_tests::show_loading;
    use crate::ui::support_tests::{entry, section};
    const ACTIONS: [&str; 2] = ["workspace::ProtectNode", "workspace::UnprotectNode"];
    let karpenter_node = |annotations: Value| {
        fetched(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "uid": "uid-node-1",
                         "labels": {NODE_POOL_LABEL: "general"}, "annotations": annotations},
            "spec": {},
        }))
    };
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    let offered = |cx: &mut TestAppContext| {
        let available = t.available(cx);
        ACTIONS.map(|action| available.contains(&action))
    };

    // A cluster that does not serve Karpenter offers neither, even on a node labelled as its.
    connect_deletable(cx, &t).await;
    open_nodes(cx, &t).await;
    right_click(cx, &t, "node-1").await;
    show_fetched(cx, &t, karpenter_node(json!({})));
    assert_eq!(
        menu(cx, &t),
        ["Copy Name", "", "Cordon…", "Drain…", "Delete…"]
    );
    assert_eq!(offered(cx), [false, false]);
    t.press(cx, "escape");

    let mut sections = standard_sections();
    sections.push(section(
        "karpenter.sh",
        SectionKind::ApiGroup,
        vec![entry(
            "karpenter.sh",
            "nodeclaims",
            "NodeClaim",
            "NodeClaims",
            false,
        )],
    ));
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
    show_loading(cx, &t);
    assert_eq!(offered(cx), [false, false], "nothing before the node loads");
    show_fetched(cx, &t, node("node-1", false));
    assert_eq!(
        offered(cx),
        [false, false],
        "a node Karpenter does not manage"
    );
    show_fetched(cx, &t, karpenter_node(json!({})));
    assert_eq!(offered(cx), [true, false]);
    right_click(cx, &t, "node-1").await;
    assert_eq!(
        menu(cx, &t),
        [
            "Copy Name",
            "",
            "Cordon…",
            "Drain…",
            "Protect from Disruption…"
        ]
    );
    t.press(cx, "escape");
    assert_eq!(t.label(cx, "detail-held"), None, "not protected");
    show_fetched(cx, &t, karpenter_node(json!({DO_NOT_DISRUPT: "true"})));
    assert_eq!(offered(cx), [false, true]);
    // The header says so without opening the menu.
    assert_eq!(
        t.label(cx, "detail-held").as_deref(),
        Some("Protected from Karpenter disruption (karpenter.sh/do-not-disrupt)")
    );
    show_fetched(cx, &t, karpenter_node(json!({DO_NOT_DISRUPT: "false"})));
    assert_eq!(offered(cx), [true, false], "only \"true\" protects");
    // #1468: the header says that the value does not protect it.
    let said = t.label(cx, "detail-held").unwrap_or_default();
    assert!(said.starts_with("Not protected from Karpenter"), "{said}");
}

/// Answers the detail pane's pod lists with one ready pod, `web-1`.
fn list_one_pod(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(TestPodLister(std::rc::Rc::new(|_, _, _, _| {
            Box::pin(async {
                Ok(vec![flint_core::WorkloadPod {
                    name: "web-1".to_owned(),
                    uid: Some("uid-web-1".to_owned()),
                    ready: true,
                    containers: vec!["app".to_owned()],
                    default_container: Some("app".to_owned()),
                }])
            })
        })));
    });
}

// covers #267: a context whose kubeconfig is in doubt, or whose connection was replaced, stops
// showing a refusal at once, before the pane next draws.
#[gpui_kit::test]
async fn a_refusal_ends_with_its_connection(cx: &mut TestAppContext) {
    use flint_core::access::Access;

    use crate::ui::detail::access::Gated;

    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    list_one_pod(cx);
    right_click(cx, &t, "web").await;
    cx.run_until_parked();
    let detail = t.workspace.read_with(cx, |ws, _| ws.detail_view().unwrap());
    let delete = Gated::Write(ResourceAction::Delete);
    let enabled = |cx: &mut TestAppContext| {
        let actions = t
            .workspace
            .read_with(cx, |ws, cx| row_menu::row_actions(ws, cx).unwrap());
        let (_, entries) = row_menu::menu_state(&actions);
        entries
            .into_iter()
            .find(|e| e.label.starts_with("Delete…"))
            .unwrap()
            .enabled
    };
    let connection = Some((1, 1));

    detail.update(cx, |d, cx| {
        d.set_access_connection(connection, false, cx);
        d.set_access_for_tests(delete, Access::Forbidden, cx);
    });
    assert!(!enabled(cx));
    detail.update(cx, |d, cx| d.set_access_connection(connection, true, cx));
    assert!(enabled(cx), "a provisional context shows no refusal");
    assert!(detail.read_with(cx, |d, _| !d.access_checks_running()));

    detail.update(cx, |d, cx| {
        d.set_access_connection(connection, false, cx);
        d.set_access_for_tests(delete, Access::Forbidden, cx);
    });
    assert!(!enabled(cx));
    detail.update(cx, |d, cx| {
        d.set_access_connection(Some((2, 1)), false, cx);
    });
    assert!(enabled(cx), "a replaced connection shows no refusal");
}

// covers #267: what RBAC forbids is disabled with its reason, what it allows stays enabled, and an
// answer that is not clear leaves the action to the server.
#[gpui_kit::test]
async fn a_forbidden_action_is_disabled_saying_why(cx: &mut TestAppContext) {
    use flint_core::access::Access;

    use crate::ui::detail::access::Gated;

    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    list_one_pod(cx);
    right_click(cx, &t, "web").await;
    cx.run_until_parked();
    let set = |cx: &mut TestAppContext, what, access| {
        let detail = t.workspace.read_with(cx, |ws, _| ws.detail_view().unwrap());
        detail.update(cx, |d, cx| d.set_access_for_tests(what, access, cx));
    };
    let entry = |cx: &mut TestAppContext, label: &str| {
        let actions = t
            .workspace
            .read_with(cx, |ws, cx| row_menu::row_actions(ws, cx).unwrap());
        let (_, entries) = row_menu::menu_state(&actions);
        let found = entries
            .into_iter()
            .find(|e| e.label.starts_with(label))
            .unwrap_or_else(|| panic!("no entry {label}"));
        (found.enabled, found.reason)
    };

    let delete = Gated::Write(ResourceAction::Delete);
    set(cx, delete, Access::Forbidden);
    set(cx, Gated::Write(ResourceAction::Scale), Access::Allowed);
    set(cx, Gated::Logs, Access::Forbidden);
    set(cx, Gated::Shell, Access::Unknown);
    assert_eq!(
        entry(cx, "Delete…"),
        (
            false,
            Some(
                "your access does not allow delete on deployments.apps named web in demo"
                    .to_owned()
            )
        )
    );
    assert_eq!(entry(cx, "Scale…"), (true, None));
    assert_eq!(
        entry(cx, "Logs"),
        (
            false,
            Some("your access does not allow get on pods/log named web-1 in demo".to_owned())
        )
    );
    assert!(entry(cx, "Shell").0, "an unknown answer stays enabled");
    assert!(
        t.dispatch(cx, "workspace::DeleteObject", Value::Null)
            .is_err()
    );

    set(cx, delete, Access::Unknown);
    assert_eq!(entry(cx, "Delete…"), (true, None));
}

// covers #267: a workload's Logs button says why once every pod's logs are refused.
#[gpui_kit::test]
async fn a_workloads_logs_button_follows_a_refusal(cx: &mut TestAppContext) {
    use flint_core::access::Access;

    use crate::ui::detail::access::Gated;

    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    list_one_pod(cx);
    right_click(cx, &t, "web").await;
    // The detail the right-click opened takes its room once the menu is closed.
    t.press(cx, "escape");
    cx.run_until_parked();
    let detail = t.workspace.read_with(cx, |ws, _| ws.detail_view().unwrap());
    detail.update(cx, |d, cx| {
        d.set_access_for_tests(Gated::Logs, Access::Forbidden, cx);
    });
    draw(cx, &t);
    let button = cx
        .update_window(t.window, |_, window, _| {
            window
                .try_find("detail-logs")
                .map(|b| b.disabled() == Some(true))
        })
        .unwrap();
    assert_eq!(button, Some(true));
    assert_eq!(
        t.description(cx, "detail-logs").as_deref(),
        Some("your access does not allow get on pods/log named web-1 in demo")
    );
}

// covers UP-53: a kind with no logs or shell gets only what it can do.
#[gpui_kit::test]
async fn a_deletable_kind_has_a_menu_with_delete(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    let services = objects(
        KindId::new("", "services"),
        &[("demo", "api", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "services", services).await;
    right_click(cx, &t, "api").await;
    // The fixture's fetch fails, and Forward Port says so; Delete is reviewed later.
    assert_eq!(
        menu(cx, &t),
        [
            "Forward Port",
            "api could not be fetched: \"kind-alpha\" is not connected",
            "",
            "Copy Name",
            "",
            "Delete…"
        ]
    );
}

// covers UP-54: on a protected cluster each action is disabled, says why once, and Unlock is
// offered in place; the automation state describes the same entries.
#[gpui_kit::test]
async fn a_protected_clusters_actions_are_disabled_with_unlock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "protect_local_clusters = true\n").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    let rows = menu(cx, &t);
    let start = rows.iter().position(|r| r == "Scale…").expect("Scale");
    // The Unlock entry draws its own label, read below.
    assert_eq!(
        rows[start..rows.len() - 1],
        [
            WRITES[0],
            WRITES[1],
            WRITES[2],
            "Delete…",
            crate::ui::detail::PROTECTED_NOTE,
        ]
    );
    let unlock = t.find(cx, "menu-unlock").expect("the Unlock entry");
    assert_eq!(unlock.label(), Some("Unlock kind-alpha…"));
    assert_eq!(
        rows.iter()
            .filter(|r| *r == crate::ui::detail::PROTECTED_NOTE)
            .count(),
        1,
        "said once: {rows:?}"
    );
    let actions = t
        .workspace
        .read_with(cx, |ws, cx| row_menu::row_actions(ws, cx).unwrap());
    let (_, entries) = row_menu::menu_state(&actions);
    for label in ["Scale…", "Rollout Restart…", "Undo Rollout…", "Delete…"] {
        let entry = entries.iter().find(|e| e.label == label).expect(label);
        assert!(!entry.enabled, "{label}");
        assert_eq!(
            entry.reason.as_deref(),
            Some(crate::ui::detail::PROTECTED_NOTE)
        );
    }
    for action in ["DeleteObject", "ScaleObject", "RestartObject"] {
        assert!(
            t.dispatch(cx, &format!("workspace::{action}"), Value::Null)
                .is_err(),
            "{action} is refused"
        );
    }
    assert!(!t.has_dialog(cx));
}

// covers UP-53: the scale dialog keeps asking until the count is a non-negative whole number.
#[gpui_kit::test]
async fn the_scale_dialog_validates_the_count(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    t.press(cx, "escape");
    show_fetched(
        cx,
        &t,
        fetched(json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {"replicas": 3},
        })),
    );
    t.dispatch(cx, "workspace::ScaleObject", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "scale-input").await;
    let text = t.label(cx, "scale-description").unwrap();
    assert!(text.starts_with("Replicas now: 3."), "{text}");
    t.press(cx, "secondary-a");
    t.type_text(cx, "-2");
    t.click(cx, "ok");
    draw(cx, &t);
    assert_eq!(
        t.label(cx, "scale-error").as_deref(),
        Some("Enter a whole number of replicas, 0 or more.")
    );
    assert!(t.has_dialog(cx), "it stays open");
}

/// Connects `kind-alpha` with Widgets deletable, and with a `scale` subresource as `scale` says.
async fn connect_widgets(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    scale: flint_core::action_kinds::ScaleSubresource,
) {
    t.connect_alpha(cx, standard_sections()).await;
    let mut found = discovery(standard_sections());
    for kind in &mut found.kinds {
        kind.verbs.push("delete".into());
        if kind.plural() == "widgets" {
            kind.scale = scale.clone();
        }
    }
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(found)),
            error: None,
        },
    );
    let widgets = objects(
        KindId::new("example.com", "widgets"),
        &[("demo", "w1", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "widgets.example.com", widgets).await;
    right_click(cx, t, "w1").await;
}

// covers UP-53: a custom resource offers Scale once its definition's replica paths are read, and
// the dialog starts from the count at that path.
#[gpui_kit::test]
async fn a_custom_resource_offers_scale_with_readable_paths(cx: &mut TestAppContext) {
    use flint_core::action_kinds::{ScalePaths, ScaleSubresource};
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_widgets(cx, &t, ScaleSubresource::Unread).await;
    assert!(!menu(cx, &t).iter().any(|r| r == "Scale…"));
    assert!(
        t.dispatch(cx, "workspace::ScaleObject", Value::Null)
            .is_err()
    );
    t.press(cx, "escape");

    let paths = ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
    connect_widgets(cx, &t, ScaleSubresource::Paths(paths)).await;
    let rows = menu(cx, &t);
    assert!(rows.iter().any(|r| r == "Scale…"), "{rows:?}");
    assert!(!rows.iter().any(|r| r == "Rollout Restart…"), "{rows:?}");
    t.press(cx, "escape");
    show_fetched(
        cx,
        &t,
        fetched(json!({
            "apiVersion": "example.com/v1",
            "kind": "Widget",
            "metadata": {"name": "w1", "namespace": "demo", "uid": "uid-w1"},
            "spec": {"size": 4, "replicas": 9},
        })),
    );
    t.dispatch(cx, "workspace::ScaleObject", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "scale-input").await;
    let text = t.label(cx, "scale-description").unwrap();
    assert!(text.starts_with("Replicas now: 4."), "{text}");
}

// covers UP-134: Pause, Hold Replicas and Resume all wait for the scaler to load; once it has,
// Pause is disabled on a paused scaler or over a `paused: "false"`, whose effect depends on the
// KEDA version, and Resume on one that scales.
#[gpui_kit::test]
async fn a_scalers_actions_follow_its_loaded_pause(cx: &mut TestAppContext) {
    use flint_core::SectionKind;

    use super::row_actions_tests::show_loading;
    use crate::ui::support_tests::{entry, section};
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    let mut sections = standard_sections();
    sections.push(section(
        "keda.sh",
        SectionKind::ApiGroup,
        vec![entry(
            "keda.sh",
            "scaledobjects",
            "ScaledObject",
            "ScaledObjects",
            true,
        )],
    ));
    t.connect_alpha(cx, sections.clone()).await;
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
    let scalers = objects(
        KindId::new("keda.sh", "scaledobjects"),
        &[("demo", "web", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "scaledobjects.keda.sh", scalers).await;
    right_click(cx, &t, "web").await;
    t.press(cx, "escape");
    const ACTIONS: [&str; 3] = [
        "workspace::PauseAutoscaler",
        "workspace::HoldReplicas",
        "workspace::ResumeAutoscaler",
    ];
    let offered = |cx: &mut TestAppContext| {
        let available = t.available(cx);
        ACTIONS.map(|action| available.contains(&action))
    };
    show_loading(cx, &t);
    assert_eq!(offered(cx), [false; 3], "nothing before the scaler loads");
    let scaler = |annotations: Value| {
        fetched(json!({
            "apiVersion": "keda.sh/v1alpha1",
            "kind": "ScaledObject",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web",
                         "annotations": annotations},
        }))
    };
    for (annotations, expected) in [
        (json!({}), [true, true, false]),
        (
            json!({"autoscaling.keda.sh/paused": "true"}),
            [false, true, true],
        ),
        (
            json!({"autoscaling.keda.sh/paused": "false"}),
            [false, true, true],
        ),
        (
            json!({"autoscaling.keda.sh/paused-replicas": "2"}),
            [true, true, true],
        ),
    ] {
        show_fetched(cx, &t, scaler(annotations.clone()));
        assert_eq!(offered(cx), expected, "{annotations}");
    }

    // #1468: KEDA reports it paused with no annotation: Resume is refused for that, not as "not
    // paused", and Hold's dialog does not say that it scales.
    let reported = json!({
        "apiVersion": "keda.sh/v1alpha1",
        "kind": "ScaledObject",
        "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
        "status": {"conditions": [{"type": "Paused", "status": "True"}]},
    });
    show_fetched(cx, &t, fetched(reported));
    assert_eq!(offered(cx), [true, true, false]);
    // The menu says why; the action itself is only not available.
    right_click(cx, &t, "web").await;
    let said = menu(cx, &t).join("\n");
    assert!(said.contains("though KEDA reports it paused"), "{said}");
    assert!(!said.contains("is not paused or held"), "{said}");
    t.press(cx, "escape");
    t.dispatch(cx, "workspace::HoldReplicas", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "hold-input").await;
    let text = t.label(cx, "hold-description").unwrap();
    assert!(text.contains("Now: KEDA reports it paused"), "{text}");
}

// covers UP-160, UP-161: a CronJob offers Suspend, or Resume Schedule once suspended, and
// Trigger Now either way, only once it has loaded, and none over a suspend field Flint can't read.
#[gpui_kit::test]
async fn a_cron_jobs_suspension_follows_its_loaded_spec(cx: &mut TestAppContext) {
    use flint_core::SectionKind;

    use super::row_actions_tests::show_loading;
    use crate::ui::support_tests::{entry, section};
    // The row menu looks up the CronJob's latest Job for Logs: it has none.
    cx.update(|cx| {
        cx.set_global(crate::ui::detail::TestJobLister(std::rc::Rc::new(
            |_, _, _, _| Box::pin(async { Ok(None) }),
        )));
    });
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    let mut sections = standard_sections();
    sections.push(section(
        "batch",
        SectionKind::ApiGroup,
        vec![entry("batch", "cronjobs", "CronJob", "CronJobs", true)],
    ));
    t.connect_alpha(cx, sections.clone()).await;
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
    let cron_jobs = objects(
        KindId::new("batch", "cronjobs"),
        &[("demo", "nightly", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "cronjobs.batch", cron_jobs).await;
    right_click(cx, &t, "nightly").await;
    t.press(cx, "escape");
    const ACTIONS: [&str; 3] = [
        "workspace::SuspendCronJob",
        "workspace::ResumeCronJob",
        "workspace::TriggerCronJob",
    ];
    let offered = |cx: &mut TestAppContext| {
        let available = t.available(cx);
        ACTIONS.map(|action| available.contains(&action))
    };
    show_loading(cx, &t);
    assert_eq!(offered(cx), [false; 3], "nothing before the CronJob loads");
    let cron_job = |spec: Value| {
        fetched(json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "uid-nightly"},
            "spec": spec,
        }))
    };
    for (spec, expected) in [
        (json!({"schedule": "0 3 * * *"}), [true, false, true]),
        (json!({"suspend": false}), [true, false, true]),
        (json!({"suspend": true}), [false, true, true]),
        (json!({"suspend": "yes"}), [false, false, false]),
    ] {
        show_fetched(cx, &t, cron_job(spec.clone()));
        assert_eq!(offered(cx), expected, "{spec}");
    }
    show_fetched(cx, &t, cron_job(json!({"suspend": true})));
    let refused = t.dispatch(cx, "workspace::SuspendCronJob", Value::Null);
    assert!(refused.is_err(), "{refused:?}");
}

// covers UP-135: an HPA's Hold Replicas and Resume wait for it to load; once it has, Resume is
// offered only over a saved hold Flint reads, and neither is offered over one it can't read or
// on an HPA a KEDA ScaledObject runs. An HPA has no Pause.
#[gpui_kit::test]
async fn an_hpas_actions_follow_its_loaded_hold(cx: &mut TestAppContext) {
    use flint_core::SectionKind;

    use super::row_actions_tests::show_loading;
    use crate::ui::support_tests::{entry, section};
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    let mut sections = standard_sections();
    sections.push(section(
        "autoscaling",
        SectionKind::ApiGroup,
        vec![entry(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            "HorizontalPodAutoscalers",
            true,
        )],
    ));
    t.connect_alpha(cx, sections.clone()).await;
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
    let hpas = objects(
        KindId::new("autoscaling", "horizontalpodautoscalers"),
        &[("demo", "web", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "horizontalpodautoscalers.autoscaling", hpas)
        .await;
    right_click(cx, &t, "web").await;
    t.press(cx, "escape");
    const ACTIONS: [&str; 3] = [
        "workspace::PauseAutoscaler",
        "workspace::HoldReplicas",
        "workspace::ResumeAutoscaler",
    ];
    let offered = |cx: &mut TestAppContext| {
        let available = t.available(cx);
        ACTIONS.map(|action| available.contains(&action))
    };
    show_loading(cx, &t);
    assert_eq!(offered(cx), [false; 3], "nothing before the HPA loads");
    let hpa = |min: u32, max: u32, metadata: Value| {
        let mut object = json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {"minReplicas": min, "maxReplicas": max},
        });
        for (key, value) in metadata.as_object().unwrap() {
            object["metadata"][key] = value.clone();
        }
        fetched(object)
    };
    let held = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
    for (min, max, metadata, expected) in [
        (2, 10, json!({}), [false, true, false]),
        (
            3,
            3,
            json!({"annotations": {"flint.dev/held-replicas": held}}),
            [false, true, true],
        ),
        (
            3,
            3,
            json!({"annotations": {"flint.dev/held-replicas": "{\"minReplicas\":2}"}}),
            [false; 3],
        ),
        (
            1,
            5,
            json!({"ownerReferences": [{"apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject",
                                        "name": "web", "uid": "uid-scaler"}]}),
            [false; 3],
        ),
    ] {
        show_fetched(cx, &t, hpa(min, max, metadata.clone()));
        assert_eq!(offered(cx), expected, "{metadata}");
    }

    // covers #1427: Hold's dialog names the workload, by another name than the HPA's, with its
    // replicas now, and starts from them; it says when they are not reported.
    for (status, says, start) in [
        (json!({"currentReplicas": 4}), "4", "4"),
        (json!({}), "not reported by the autoscaler", ""),
    ] {
        show_fetched(
            cx,
            &t,
            fetched(json!({
                "apiVersion": "autoscaling/v2",
                "kind": "HorizontalPodAutoscaler",
                "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
                "spec": {
                    "minReplicas": 2, "maxReplicas": 10,
                    "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment",
                                       "name": "checkout"},
                },
                "status": status,
            })),
        );
        t.dispatch(cx, "workspace::HoldReplicas", Value::Null)
            .unwrap();
        t.wait_for_element(cx, "hold-input").await;
        draw(cx, &t);
        let text = t.label(cx, "hold-description").unwrap();
        let expected = format!(
            "Scales Deployment checkout. Replicas now: {says}. Now: its range is 2 to 10 replicas."
        );
        assert!(text.starts_with(&expected), "{text}");
        assert_eq!(focused_text(cx, &t), start);
        // #1468: a count an HPA can't hold at is refused here, before any review.
        for outside in ["0", "100001"] {
            t.press(cx, "secondary-a");
            t.type_text(cx, outside);
            t.click(cx, "ok");
            draw(cx, &t);
            let why = t.label(cx, "hold-error").unwrap_or_default();
            assert!(
                why.contains("from 1 to 100000 replicas"),
                "{outside}: {why}"
            );
            assert!(t.has_dialog(cx), "it stays open");
        }
        t.press(cx, "escape");
        t.wait_for_no_confirmation(cx).await;
    }
}

// covers UP-53: a drain's two options start unchecked and each says what is lost.
#[gpui_kit::test]
async fn the_drain_dialog_says_what_each_option_loses(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_nodes(cx, &t).await;
    right_click(cx, &t, "node-1").await;
    t.press(cx, "escape");
    show_fetched(cx, &t, node("node-1", false));
    t.dispatch(cx, "workspace::DrainNode", Value::Null).unwrap();
    t.wait_for_element(cx, "drain-emptydir").await;
    draw(cx, &t);
    for id in ["drain-emptydir", "drain-force"] {
        let checked = t.find(cx, id).expect(id).checked();
        assert_eq!(checked, Some(false), "{id} starts unchecked");
    }
    assert!(
        t.label(cx, "drain-emptydir-note")
            .unwrap()
            .contains("data is lost")
    );
    assert!(
        t.label(cx, "drain-force-note")
            .unwrap()
            .contains("Nothing recreates them")
    );
    t.click(cx, "drain-force");
    draw(cx, &t);
    assert_eq!(t.find(cx, "drain-force").unwrap().checked(), Some(true));
    assert_eq!(t.find(cx, "drain-emptydir").unwrap().checked(), Some(false));
}

// covers UP-53: a refusal from the core is said the way a refused action is.
#[gpui_kit::test]
async fn a_refused_review_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    t.press(cx, "escape");
    t.dispatch(cx, "workspace::DeleteObject", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).action_error().is_some()
    })
    .await;
    let why = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
        .unwrap();
    assert!(why.starts_with("Can't delete it: "), "{why}");
    assert!(!t.has_dialog(cx), "no confirmation without a review");
}

/// How the local API server answers.
#[derive(Default)]
struct Control {
    watches: Mutex<WatchConnections>,
    /// PATCH requests received.
    patches: AtomicUsize,
    /// DELETE requests received that were not dry runs.
    deletes: AtomicUsize,
    /// GET requests for `web`: the detail pane's fetches and every review's read.
    web_reads: AtomicUsize,
    /// The status of the next PATCH and DELETE requests; 200 once empty.
    statuses: Mutex<VecDeque<u16>>,
    /// PATCH requests wait while this is set, so a write stays running.
    hold: AtomicBool,
    /// A drain's list of the node's pods fails once it has cordoned the node.
    fail_pods: AtomicBool,
    /// Set by that cordon.
    pods_down: AtomicBool,
    /// The body of each PATCH request.
    patch_bodies: Mutex<Vec<Value>>,
    /// Each PUT of `web`: whether it was a dry run, and the object sent. Answered with that
    /// object, so a YAML edit has a change to review.
    puts: Mutex<Vec<(bool, Value)>>,
}

#[derive(Default)]
struct WatchConnections {
    down: bool,
    streams: HashMap<SocketAddr, TcpStream>,
}

/// A small local API server: a Deployment `web` with 2 replicas and a Node `node-1`.
pub(in crate::ui::workspace) struct LocalApi {
    pub(in crate::ui::workspace) url: String,
    control: Arc<Control>,
}

impl LocalApi {
    pub(in crate::ui::workspace) fn start(statuses: &[u16]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let control = Arc::new(Control {
            statuses: Mutex::new(statuses.iter().copied().collect()),
            ..Default::default()
        });
        let shared = control.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        LocalApi { url, control }
    }

    pub(in crate::ui::workspace) fn open_watches(&self) -> usize {
        self.control.watches.lock().unwrap().streams.len()
    }

    pub(in crate::ui::workspace) fn set_watches_down(&self, down: bool) {
        let mut watches = self.control.watches.lock().unwrap();
        watches.down = down;
        if down {
            for stream in watches.streams.values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }

    /// Each PUT of `web`: whether it was a dry run, and the object sent.
    pub(in crate::ui::workspace) fn puts(&self) -> Vec<(bool, Value)> {
        self.control.puts.lock().unwrap().clone()
    }

    pub(super) fn patches(&self) -> usize {
        self.control.patches.load(Ordering::SeqCst)
    }

    /// DELETE requests that were not dry runs.
    fn deletes(&self) -> usize {
        self.control.deletes.load(Ordering::SeqCst)
    }

    /// GET requests for `web` so far.
    fn web_reads(&self) -> usize {
        self.control.web_reads.load(Ordering::SeqCst)
    }

    pub(super) fn hold(&self, held: bool) {
        self.control.hold.store(held, Ordering::SeqCst);
    }
}

fn deployment() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        // One generation throughout: a fleet wait reads this object and must find the generation
        // its write answered with.
        "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web", "resourceVersion": "7",
                     "generation": 1},
        // The API server requires template labels that match the selector.
        "spec": {
            "replicas": 2,
            "selector": {"matchLabels": {"app": "web"}},
            "template": {"metadata": {"labels": {"app": "web"}}},
        },
        // Rolled out, so a fleet run that waits for its rollout moves on at once.
        "status": {"observedGeneration": 1, "replicas": 2, "updatedReplicas": 2,
                   "availableReplicas": 2},
    })
}

/// The Deployment with a JSON Patch's `add` operations in `body` applied, as a PATCH answers:
/// a restart's answer carries the `restartedAt` it sent.
fn patched(body: &[u8]) -> Value {
    let mut object = deployment();
    let operations: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    for operation in operations.as_array().into_iter().flatten() {
        let path = operation["path"].as_str().unwrap_or_default();
        if operation["op"] == "add"
            && let Some((parent, key)) = path.rsplit_once('/')
            && let Some(parent) = object.pointer_mut(parent).and_then(Value::as_object_mut)
        {
            parent.insert(key.to_owned(), operation["value"].clone());
        }
    }
    object
}

/// Answers one connection's requests.
fn serve(stream: TcpStream, control: &Control) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            if header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let mut parts = request.split_whitespace();
        let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if query.contains("watch=true") || query.contains("watch=1") {
            serve_watch(&mut stream, reader, query, control);
            return;
        }
        let (status, answer) = answer(method, path, query, &body, control);
        let text = answer.to_string();
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            text.len()
        );
        if stream.write_all(head.as_bytes()).is_err() || stream.write_all(text.as_bytes()).is_err()
        {
            return;
        }
    }
}

fn serve_watch(
    stream: &mut TcpStream,
    mut reader: BufReader<TcpStream>,
    query: &str,
    control: &Control,
) {
    let mut watches = control.watches.lock().unwrap();
    if watches.down || stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n").is_err() {
        return;
    }
    if query.contains("sendInitialEvents=true") {
        // End the initial list while leaving the watch open for further events.
        let bookmark = concat!(
            r#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"1","annotations":{"k8s.io/initial-events-end":"true"}}}}"#,
            "\n"
        );
        if write!(stream, "{:x}\r\n{bookmark}\r\n", bookmark.len()).is_err() {
            return;
        }
    }
    let peer = stream.peer_addr().unwrap();
    watches.streams.insert(peer, stream.try_clone().unwrap());
    drop(watches);
    let _ = reader.read_to_end(&mut Vec::new());
    control.watches.lock().unwrap().streams.remove(&peer);
}

fn answer(method: &str, path: &str, query: &str, body: &[u8], control: &Control) -> (u16, Value) {
    // Who a sign-in command's credential is, asked before a write with it.
    if path == "/apis/authentication.k8s.io/v1/selfsubjectreviews" {
        let review = json!({
            "apiVersion": "authentication.k8s.io/v1", "kind": "SelfSubjectReview",
            "metadata": {}, "status": {"userInfo": {"username": "casey"}},
        });
        return (201, review);
    }
    let resource = |name: &str, kind: &str, namespaced: bool| {
        json!({"name": name, "singularName": kind.to_lowercase(), "namespaced": namespaced,
               "kind": kind, "verbs": ["get", "list", "watch", "patch", "delete"]})
    };
    const WEB: &str = "/apis/apps/v1/namespaces/demo/deployments/web";
    const WEB_SCALE: &str = "/apis/apps/v1/namespaces/demo/deployments/web/scale";
    const NODE: &str = "/api/v1/nodes/node-1";
    match (method, path) {
        ("GET", "/version") => (
            200,
            json!({"major": "1", "minor": "33", "gitVersion": "v1.33.1", "platform": "linux/arm64"}),
        ),
        ("GET", "/api") => (200, json!({"kind": "APIVersions", "versions": ["v1"]})),
        ("GET", "/apis") => (
            200,
            json!({"kind": "APIGroupList", "apiVersion": "v1", "groups": [{
                "name": "apps",
                "versions": [{"groupVersion": "apps/v1", "version": "v1"}],
                "preferredVersion": {"groupVersion": "apps/v1", "version": "v1"},
            }]}),
        ),
        ("GET", "/api/v1") => (
            200,
            json!({"kind": "APIResourceList", "apiVersion": "v1", "groupVersion": "v1",
                   "resources": [resource("pods", "Pod", true), resource("nodes", "Node", false)]}),
        ),
        ("GET", "/apis/apps/v1") => (
            200,
            json!({"kind": "APIResourceList", "apiVersion": "v1", "groupVersion": "apps/v1",
                   "resources": [resource("deployments", "Deployment", true)]}),
        ),
        ("GET", WEB) => {
            control.web_reads.fetch_add(1, Ordering::SeqCst);
            (200, deployment())
        }
        ("GET", NODE) => (
            200,
            json!({"apiVersion": "v1", "kind": "Node",
                   "metadata": {"name": "node-1", "uid": "uid-node-1", "resourceVersion": "3"},
                   "spec": {}}),
        ),
        ("GET", "/api/v1/pods")
            if query.contains("fieldSelector") && control.pods_down.load(Ordering::SeqCst) =>
        {
            (
                500,
                json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                       "reason": "InternalError", "code": 500, "message": "pods unavailable"}),
            )
        }
        ("PUT", WEB) => {
            let sent: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let dry_run = query.contains("dryRun");
            control.puts.lock().unwrap().push((dry_run, sent.clone()));
            while control.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut stored = sent;
            stored["metadata"]["generation"] = json!(1);
            (200, stored)
        }
        ("DELETE", WEB) => {
            while control.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            if !query.contains("dryRun") {
                control.deletes.fetch_add(1, Ordering::SeqCst);
            }
            match control.statuses.lock().unwrap().pop_front().unwrap_or(200) {
                200 => (200, deployment()),
                code => (
                    code,
                    json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                           "reason": "Invalid", "code": code, "message": "refused"}),
                ),
            }
        }
        ("PATCH", WEB | WEB_SCALE | NODE) => {
            control
                .patch_bodies
                .lock()
                .unwrap()
                .push(serde_json::from_slice(body).unwrap_or(Value::Null));
            control.patches.fetch_add(1, Ordering::SeqCst);
            if path == NODE && control.fail_pods.load(Ordering::SeqCst) {
                control.pods_down.store(true, Ordering::SeqCst);
            }
            while control.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            let status = control.statuses.lock().unwrap().pop_front().unwrap_or(200);
            match status {
                200 if path == NODE => (
                    200,
                    json!({"apiVersion": "v1", "kind": "Node",
                           "metadata": {"name": "node-1", "uid": "uid-node-1"}, "spec": {}}),
                ),
                200 if path == WEB_SCALE => (
                    200,
                    json!({"apiVersion": "autoscaling/v1", "kind": "Scale",
                           "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web",
                                        "resourceVersion": "7"},
                           "spec": {"replicas": 2}}),
                ),
                200 => (200, patched(body)),
                code => (
                    code,
                    json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                           "reason": "Conflict", "code": code, "message": "it changed"}),
                ),
            }
        }
        ("GET", _) => (
            200,
            json!({"kind": "List", "apiVersion": "v1", "metadata": {"resourceVersion": "1"},
                   "items": []}),
        ),
        _ => (
            404,
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                   "reason": "NotFound", "code": 404, "message": "not found"}),
        ),
    }
}

/// Waits until an open confirmation's text contains `wanted` and its dialog is active, and
/// returns the text. The last drawn frame alone can still show a dialog that is closing or not
/// yet active, which `ui::Confirm` would not reach.
async fn wait_for_confirmation(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    wanted: &'static str,
) -> String {
    let matching = move |window: &gpui_kit::Window| {
        window
            .find_all("write-confirm-description")
            .iter()
            .filter_map(|e| e.label().map(str::to_owned))
            .find(|l| l.contains(wanted))
    };
    cx.wait_for(t.window, WAIT, move |window, cx| {
        matching(window).is_some() && gpui_kit::component::WindowExt::has_active_dialog(window, cx)
    })
    .await;
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| matching(window))
        .unwrap()
        .expect("the confirmation")
}

/// Waits until only one dialog's OK button is drawn: one that closed is gone.
async fn wait_for_one_ok(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    draw(cx, t);
}

/// Waits until no dialog is open.
async fn wait_for_no_dialog(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| {
        !gpui_kit::component::WindowExt::has_active_dialog(window, cx)
    })
    .await;
    draw(cx, t);
}

/// Opens the confirmation of scaling `web` from 2 to 5 on a [`LocalApi`] answering `statuses`,
/// through the menu's entry, clicked for real.
async fn confirm_scaling_web(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    statuses: &[u16],
) -> (TestWorkspace, LocalApi) {
    let api = LocalApi::start(statuses);
    let url = api.url.clone();
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&[("kind-alpha", &url)])).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connected(_))
    })
    .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered("kind-alpha")
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        detail
            .read(cx)
            .replicas(&flint_core::action_kinds::ScalePaths::built_in())
            == Some(2)
    })
    .await;

    // The menu's entry, clicked for real: the count field takes focus from the closing menu.
    let scale = menu(cx, &t)
        .iter()
        .position(|r| r == "Scale…")
        .expect("Scale");
    cx.update_window(t.window, |_, window, cx| {
        window.within("popup-menu").click(scale, cx)
    })
    .unwrap();
    t.wait_for_element(cx, "scale-input").await;
    draw(cx, &t);
    t.press(cx, "secondary-a");
    t.type_text(cx, "5");
    t.click(cx, "ok");
    let first = wait_for_confirmation(cx, &t, "Replicas: 2 to 5.").await;
    assert!(!first.contains("changed since"), "{first}");
    assert_eq!(api.patches(), 0, "nothing ran yet");
    (t, api)
}

// covers UP-52, UP-53: a write the server answers with a conflict is not run again: a new
// review opens, saying the object changed, and only its confirmation writes.
#[gpui_kit::test]
async fn a_conflict_opens_a_new_review(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, api) = confirm_scaling_web(cx, dir.path(), &[409]).await;

    wait_for_one_ok(cx, &t).await;
    t.click(cx, "ok");
    let again = wait_for_confirmation(cx, &t, "changed since the last review").await;
    assert!(again.contains("Replicas: 2 to 5."), "{again}");
    assert_eq!(api.patches(), 1, "the conflict is not retried");
    let shown = cx
        .update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .expect("the new review");
    assert_eq!(shown.title, "Scale web on kind-alpha?");

    wait_for_one_ok(cx, &t).await;
    t.click(cx, "ok");
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.patches.load(Ordering::SeqCst) == 2
    })
    .await;
    draw(cx, &t);
    assert!(!t.has_dialog(cx));
}

/// Connects `kind-alpha` to a [`LocalApi`] and shows deployment `web` selected, with `settings`
/// in the config dir and the rows focused.
async fn web_selected_on_local_api(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    settings: &str,
) -> (TestWorkspace, LocalApi) {
    std::fs::write(dir.join("settings.toml"), settings).unwrap();
    let api = LocalApi::start(&[]);
    let url = api.url.clone();
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&[("kind-alpha", &url)])).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connected(_))
    })
    .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered("kind-alpha")
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        detail
            .read(cx)
            .replicas(&flint_core::action_kinds::ScalePaths::built_in())
            == Some(2)
    })
    .await;
    t.press(cx, "escape");
    t.focus_workspace(cx);
    draw(cx, &t);
    (t, api)
}

// covers UP-155: with the terminal-style keymap, Ctrl-D reviews the delete and asks: nothing is
// deleted until the confirmation is answered, and cancelling deletes nothing. Without the
// keymap the key does nothing.
#[gpui_kit::test]
async fn the_terminal_keymaps_delete_key_asks_first(cx: &mut TestAppContext) {
    let off = tempfile::tempdir().unwrap();
    let (t, api) = web_selected_on_local_api(cx, off.path(), "").await;
    t.press(cx, "ctrl-d");
    draw(cx, &t);
    assert!(!t.has_dialog(cx), "the key is not bound");
    assert_eq!(api.deletes(), 0);
    drop(t);

    let on = tempfile::tempdir().unwrap();
    let (t, api) = web_selected_on_local_api(cx, on.path(), "keymap = \"terminal\"\n").await;
    t.press(cx, "ctrl-d");
    let text = wait_for_confirmation(cx, &t, "This cannot be undone.").await;
    assert!(text.contains("web"), "{text}");
    assert_eq!(api.deletes(), 0, "asking deletes nothing");
    t.press(cx, "escape");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(api.deletes(), 0, "cancelling deletes nothing");
    // Only the confirmation's button deletes.
    t.press(cx, "ctrl-d");
    wait_for_confirmation(cx, &t, "This cannot be undone.").await;
    wait_for_one_ok(cx, &t).await;
    t.click(cx, "ok");
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.deletes.load(Ordering::SeqCst) == 1
    })
    .await;
}

// covers UP-155: a review that comes back once Home covers its object opens no question there, and
// says that it was dropped.
#[gpui_kit::test]
async fn a_review_that_returns_over_home_is_dropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, api) = web_selected_on_local_api(cx, dir.path(), "").await;
    // The server answers the delete's dry run only once Home is open.
    api.hold(true);
    t.dispatch(cx, "workspace::DeleteObject", Value::Null)
        .unwrap();
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    api.hold(false);
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .action_error()
            .is_some_and(|why| why.contains("no longer on screen"))
    })
    .await;
    draw(cx, &t);
    assert!(!t.has_confirmation(cx));
    assert_eq!(api.deletes(), 0, "only a dry run was sent");
}

/// Gives the real API call a moment to arrive, as a key that wrongly started a review would.
fn settle(cx: &mut TestAppContext, t: &TestWorkspace) {
    std::thread::sleep(Duration::from_millis(300));
    draw(cx, t);
}

const TERMINAL_KEYS: [&str; 12] = [
    "j", "k", "g", "e", "l", "s", "d", "y", "p", "m", "ctrl-d", "/",
];

// covers UP-155: typing in the YAML editor, with the keymap on, types: no alias runs, nothing
// opens, no review starts.
#[gpui_kit::test]
async fn the_terminal_keys_do_not_fire_in_the_yaml_editor(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.toml"), "keymap = \"terminal\"\n").unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;
    t.dispatch(cx, "detail::EditYaml", Value::Null).unwrap();
    draw(cx, &t);
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| window.focused_input(cx))
            .unwrap()
            .and_then(|input| input.as_editor().cloned())
    };
    let editor = focused(cx).expect("the YAML editor has focus");
    settle(cx, &t);
    let reads = api.web_reads();
    for key in TERMINAL_KEYS {
        t.press(cx, key);
    }
    settle(cx, &t);
    assert!(!t.has_dialog(cx), "no confirmation");
    assert_eq!(api.web_reads(), reads, "Ctrl-D started no review");
    assert_eq!(api.deletes(), 0);
    assert!(
        focused(cx).is_some_and(|e| e == editor),
        "the editor keeps focus and stays open"
    );
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids().is_empty()),
        "no logs or shell opened"
    );
}

// covers UP-155: with a confirmation open, or Settings, the keys do nothing: Ctrl-D does not
// start a second review.
#[gpui_kit::test]
async fn the_terminal_keys_do_not_fire_behind_a_dialog_or_settings(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, api) = web_selected_on_local_api(cx, dir.path(), "keymap = \"terminal\"\n").await;
    t.press(cx, "ctrl-d");
    wait_for_confirmation(cx, &t, "This cannot be undone.").await;
    settle(cx, &t);
    let reads = api.web_reads();
    for key in TERMINAL_KEYS {
        t.press(cx, key);
    }
    settle(cx, &t);
    assert_eq!(api.web_reads(), reads, "no second review");
    assert_eq!(api.deletes(), 0);
    wait_for_one_ok(cx, &t).await;
    t.press(cx, "escape");
    wait_for_no_dialog(cx, &t).await;

    // Settings.
    t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
    draw(cx, &t);
    for key in TERMINAL_KEYS {
        t.press(cx, key);
    }
    settle(cx, &t);
    assert_eq!(api.web_reads(), reads, "Settings took the keys");
    assert!(!t.has_confirmation(cx));
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids().is_empty())
    );
}

/// `web` as the detail pane fetches it once its review came back, with `replicas` and `uid`.
fn refetch_web(cx: &mut TestAppContext, t: &TestWorkspace, replicas: u32, uid: &str) {
    let mut web = deployment();
    web["spec"]["replicas"] = replicas.into();
    web["metadata"]["uid"] = uid.into();
    show_fetched(cx, t, fetched(web));
    draw(cx, t);
}

// covers UP-52, UP-53: a confirmation left open closes, unanswered, once a copy fetched after its
// review shows another count or another object, and says why; a copy that still matches leaves
// it open. Nothing is written.
#[gpui_kit::test]
async fn a_confirmation_closes_when_its_object_changes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, api) = confirm_scaling_web(cx, dir.path(), &[]).await;
    refetch_web(cx, &t, 2, "uid-web");
    assert!(t.has_dialog(cx), "the same count keeps it open");
    refetch_web(cx, &t, 3, "uid-web");
    wait_for_no_dialog(cx, &t).await;
    let said = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(
        said.as_deref(),
        Some(
            "web changed since it was reviewed, so its confirmation was closed. Nothing was applied."
        )
    );

    // Back at the reviewed count, under another uid: the restart's confirmation closes too.
    refetch_web(cx, &t, 2, "uid-web");
    t.dispatch(cx, "workspace::RestartObject", Value::Null)
        .unwrap();
    wait_for_confirmation(cx, &t, "Replaces its pods").await;
    refetch_web(cx, &t, 2, "uid-web-2");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(api.patches(), 0);
}

// covers UP-53: a restart's confirmation left open closes once a copy shows that a restart ran
// since its review (another `restartedAt`); a status update leaves it open.
#[gpui_kit::test]
async fn a_restart_confirmation_closes_after_another_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, api) = confirm_scaling_web(cx, dir.path(), &[]).await;
    t.press(cx, "escape");
    wait_for_no_dialog(cx, &t).await;
    t.dispatch(cx, "workspace::RestartObject", Value::Null)
        .unwrap();
    wait_for_confirmation(cx, &t, "Replaces its pods").await;
    let mut web = deployment();
    web["status"] = json!({"observedGeneration": 4});
    show_fetched(cx, &t, fetched(web.clone()));
    draw(cx, &t);
    assert!(t.has_dialog(cx), "a status update keeps it open");
    web["spec"]["template"] =
        json!({"metadata": {"annotations": {"kubectl.kubernetes.io/restartedAt": "t1"}}});
    show_fetched(cx, &t, fetched(web));
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(api.patches(), 0);
}

/// The text field that has focus.
fn focused_text(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    cx.update_window(t.window, |_, window, cx| {
        window.focused_input(cx).map(|input| input.value(cx))
    })
    .unwrap()
    .expect("a focused text field")
    .to_string()
}

fn edit_phase(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<&'static str> {
    let detail = t.detail(cx).unwrap();
    detail.read_with(cx, |d, _| d.view_state().edit)
}

// Undo and redo in the scale dialog: the review, and the write it confirms, carry the count the
// field held when Continue was pressed. Undo with the review open changes neither.
#[gpui_kit::test]
async fn undo_and_redo_in_the_scale_dialog_match_what_is_sent(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;
    t.dispatch(cx, "workspace::ScaleObject", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "scale-input").await;
    draw(cx, &t);

    t.press(cx, "secondary-a");
    t.type_text(cx, "5");
    assert_eq!(focused_text(cx, &t), "5");
    t.press_key_of(cx, "input::Undo");
    assert_eq!(focused_text(cx, &t), "2");
    t.press_key_of(cx, "input::Redo");
    assert_eq!(focused_text(cx, &t), "5");

    t.click(cx, "ok");
    wait_for_confirmation(cx, &t, "Replicas: 2 to 5.").await;
    wait_for_one_ok(cx, &t).await;
    t.press_key_of(cx, "input::Undo");
    wait_for_confirmation(cx, &t, "Replicas: 2 to 5.").await;
    assert_eq!(api.patches(), 0, "nothing ran yet");

    t.click(cx, "ok");
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.patches.load(Ordering::SeqCst) == 1
    })
    .await;
    draw(cx, &t);
    let bodies = api.control.patch_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0][1],
        json!({"op": "test", "path": "/spec/replicas", "value": 2})
    );
    assert_eq!(
        bodies[0][2],
        json!({"op": "replace", "path": "/spec/replicas", "value": 5})
    );
}

// Undo and redo work while editing and report the change. Once Review has the text, undo cannot
// change the editor, and nothing done to the editor later changes what Apply sends.
#[gpui_kit::test]
async fn undo_cannot_change_a_reviewed_yaml_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;
    t.dispatch(cx, "detail::EditYaml", Value::Null).unwrap();
    draw(cx, &t);
    let editor = cx
        .update_window(t.window, |_, window, cx| window.focused_input(cx))
        .unwrap()
        .and_then(|input| input.as_editor().cloned())
        .expect("the YAML editor has focus");
    let changes = Arc::new(AtomicUsize::new(0));
    let counted = changes.clone();
    cx.update(|cx| {
        cx.subscribe(&editor, move |_, event: &InputEvent, _| {
            if matches!(event, InputEvent::Change) {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        })
        .detach();
    });

    let original = editor.read_with(cx, |e, _| e.value().to_string());
    let reviewed = original.replace("replicas: 2", "replicas: 5");
    assert_ne!(reviewed, original);
    let text = reviewed.clone();
    cx.update_window(t.window, |_, window, cx| {
        editor.update(cx, |e, cx| e.replace_all(text, window, cx));
    })
    .unwrap();
    draw(cx, &t);

    let before = changes.load(Ordering::SeqCst);
    t.press_key_of(cx, "input::Undo");
    assert_eq!(editor.read_with(cx, |e, _| e.value().to_string()), original);
    assert_eq!(
        changes.load(Ordering::SeqCst),
        before + 1,
        "undo reports it"
    );
    t.press_key_of(cx, "input::Redo");
    assert_eq!(editor.read_with(cx, |e, _| e.value().to_string()), reviewed);
    assert_eq!(
        changes.load(Ordering::SeqCst),
        before + 2,
        "redo reports it"
    );

    // Reviewing: the drawn editor is read-only, so undo has no effect.
    api.hold(true);
    t.dispatch(cx, "detail::ReviewYamlEdit", Value::Null)
        .unwrap();
    draw(cx, &t);
    assert_eq!(edit_phase(cx, &t), Some("reviewing"));
    assert!(!editor.read_with(cx, |e, _| e.is_editable()));
    t.press_key_of(cx, "input::Undo");
    // A read-only field has no undo handler, so the menu and the palette cannot reach it either.
    assert_eq!(
        t.dispatch(cx, "input::Undo", Value::Null),
        Err(registry::ActionError::NotAvailable("input::Undo".into()))
    );
    assert_eq!(
        t.dispatch(cx, "input::Redo", Value::Null),
        Err(registry::ActionError::NotAvailable("input::Redo".into()))
    );
    assert_eq!(editor.read_with(cx, |e, _| e.value().to_string()), reviewed);
    api.hold(false);

    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        detail.read(cx).view_state().edit == Some("reviewed")
    })
    .await;
    draw(cx, &t);

    // Reviewed: whatever happens to the editor now, Apply sends what the review showed.
    t.press(cx, "secondary-z");
    let later = original.replace("replicas: 2", "replicas: 9");
    cx.update_window(t.window, |_, window, cx| {
        editor.update(cx, |e, cx| e.set_value(later, window, cx));
    })
    .unwrap();
    draw(cx, &t);
    assert_eq!(edit_phase(cx, &t), Some("reviewed"));

    t.dispatch(cx, "detail::ApplyYamlEdit", Value::Null)
        .unwrap();
    wait_for_one_ok(cx, &t).await;
    t.click(cx, "ok");
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.puts.lock().unwrap().len() == 2
    })
    .await;
    draw(cx, &t);
    let puts = api.control.puts.lock().unwrap().clone();
    assert!(puts[0].0, "the review is a dry run");
    assert!(!puts[1].0, "the apply is the write");
    assert_eq!(puts[1].1.pointer("/spec/replicas"), Some(&json!(5)));
    assert_eq!(puts[0].1, puts[1].1, "the write is the object reviewed");
}

fn web_key() -> WriteKey {
    WriteKey::new(
        "kind-alpha",
        &KindId::new("apps", "deployments"),
        Some("demo"),
        "web",
    )
}

fn node_key(name: &str) -> WriteKey {
    WriteKey::new("kind-alpha", &KindId::new("", "nodes"), None, name)
}

/// Every resource action the selected row's menu has, with why it cannot run.
fn writes(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(ResourceAction, Result<(), String>)> {
    t.workspace.read_with(cx, |ws, cx| {
        row_menu::row_actions(ws, cx)
            .unwrap()
            .writes
            .into_iter()
            .map(|w| (w.action, w.can))
            .collect()
    })
}

/// The workspace connected for real to `api`, its discovery in.
pub(super) async fn connected(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    api: &LocalApi,
) -> TestWorkspace {
    let url = api.url.clone();
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&[("kind-alpha", &url)])).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connected(_))
    })
    .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered("kind-alpha")
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t
}

/// Selects `web`, or `node-1`, and waits for its object.
async fn select_loaded(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    right_click(cx, t, name).await;
    t.press(cx, "escape");
    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let d = detail.read(cx);
        d.replicas(&flint_core::action_kinds::ScalePaths::built_in())
            .is_some()
            || d.node_cordoned().is_ok()
    })
    .await;
    draw(cx, t);
}

/// Confirms the dialog on top, as Enter does.
fn confirm_top(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch("ui::Confirm", Value::Null, window, cx)
    })
    .unwrap()
    .unwrap();
    cx.run_until_parked();
}

async fn wait_running(cx: &mut TestAppContext, t: &TestWorkspace, key: WriteKey, running: bool) {
    cx.wait_for(t.window, WAIT, move |_, cx| {
        running_on(&key, cx).is_some() == running
    })
    .await;
    draw(cx, t);
}

// covers UP-53: while a write runs on an object, every action on it says so, in the menu, the
// guards and the handler; it is available again once the write ended.
#[gpui_kit::test]
async fn a_second_action_is_disabled_while_one_runs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    open_deployments(cx, &t).await;
    right_click(cx, &t, "web").await;
    t.press(cx, "escape");
    cx.update(|cx| claim(&web_key(), ResourceAction::Scale, cx))
        .unwrap();
    draw(cx, &t);
    let shown = writes(cx, &t);
    assert_eq!(shown.len(), 4);
    for (action, can) in shown {
        assert_eq!(can, Err("web is being scaled".to_owned()), "{action:?}");
    }
    assert!(
        t.dispatch(cx, "workspace::DeleteObject", Value::Null)
            .is_err()
    );
    right_click(cx, &t, "web").await;
    assert!(
        menu(cx, &t).iter().any(|r| r == "web is being scaled"),
        "the menu says why"
    );
    t.press(cx, "escape");
    assert_eq!(
        cx.update(|cx| claim(&web_key(), ResourceAction::Delete, cx)),
        Err("web is being scaled".to_owned()),
        "a claim on a claimed object fails"
    );
    cx.update(|cx| release(&web_key(), cx));
    draw(cx, &t);
    assert!(writes(cx, &t).iter().all(|(_, can)| can.is_ok()));
}

// covers UP-53: during a drain nothing else runs on that node, and another node stays available.
#[gpui_kit::test]
async fn a_draining_node_blocks_every_action_on_it_only(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    connect_deletable(cx, &t).await;
    let nodes = objects(
        KindId::new("", "nodes"),
        &[("", "node-1", 0), ("", "node-2", 0)],
        SyncState::Synced,
        1,
    );
    t.open_kind(cx, "nodes", nodes).await;
    cx.update(|cx| claim(&node_key("node-1"), ResourceAction::Drain, cx))
        .unwrap();
    right_click(cx, &t, "node-1").await;
    t.press(cx, "escape");
    show_fetched(cx, &t, node("node-1", true));
    for (action, can) in writes(cx, &t) {
        assert_eq!(can, Err("node-1 is being drained".to_owned()), "{action:?}");
    }
    right_click(cx, &t, "node-2").await;
    t.press(cx, "escape");
    show_fetched(cx, &t, node("node-2", false));
    assert!(writes(cx, &t).iter().all(|(_, can)| can.is_ok()));
    assert_eq!(
        t.label(cx, "drain-status").as_deref(),
        Some("Draining node-1…")
    );
}

// covers UP-53: the strip shows where a running drain is, and progress told after it ended, or
// for an object no drain runs on, shows nowhere.
#[gpui_kit::test]
async fn the_strip_shows_a_running_drains_progress(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_alpha(cx, dir.path(), "").await;
    let key = node_key("node-1");
    let mut progress = flint_core::write::DrainProgress::default();
    progress.to_evict = 2;
    progress.tried = 1;
    progress.evicted = 1;
    progress.current = Some(flint_core::write::PodName {
        namespace: "demo".into(),
        name: "web".into(),
    });
    cx.update(|cx| record_progress(&key, progress.clone(), cx));
    draw(cx, &t);
    assert!(t.find(cx, "drain-status").is_none(), "no drain runs");

    cx.update(|cx| claim(&key, ResourceAction::Drain, cx))
        .unwrap();
    cx.update(|cx| record_progress(&key, progress.clone(), cx));
    draw(cx, &t);
    assert_eq!(
        t.label(cx, "drain-status").as_deref(),
        Some("Draining node-1: evicting demo/web, 2 of 2 (1 evicted, 0 blocked)…")
    );

    cx.update(|cx| release(&key, cx));
    cx.update(|cx| claim(&key, ResourceAction::Drain, cx))
        .unwrap();
    draw(cx, &t);
    assert_eq!(
        t.label(cx, "drain-status").as_deref(),
        Some("Draining node-1…"),
        "a new drain starts without the last one's progress"
    );
    cx.update(|cx| release(&key, cx));
}

// covers UP-53: two confirmations open for one object run one write: the second is refused at
// the moment it is confirmed, saying what runs.
#[gpui_kit::test]
async fn two_confirmations_run_one_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;
    api.hold(true);

    t.dispatch(cx, "workspace::RestartObject", Value::Null)
        .unwrap();
    wait_for_confirmation(cx, &t, "Replaces its pods").await;
    // A second review of the object, as another window would open: this window's open dialog
    // keeps its own keys and menus from asking.
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            request(ws, ResourceAction::RolloutRestart, window, cx)
        })
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| {
        window.find_all("write-confirm-description").len() == 2
    })
    .await;
    draw(cx, &t);

    confirm_top(cx, &t);
    wait_running(cx, &t, web_key(), true).await;
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.patches.load(Ordering::SeqCst) == 1
    })
    .await;
    wait_for_one_ok(cx, &t).await;
    t.click(cx, "ok");
    draw(cx, &t);
    let why = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(
        why.as_deref(),
        Some("Can't restart it: web is being restarted.")
    );
    assert_eq!(api.patches(), 1, "the second confirmation sent nothing");

    api.hold(false);
    wait_running(cx, &t, web_key(), false).await;
    assert_eq!(api.patches(), 1, "exactly one write");
}

// covers UP-53: a claim ends with its write, on success, on failure and on a conflict, and a
// conflict's new review can run.
#[gpui_kit::test]
async fn the_claim_is_released_however_a_write_ends(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[200, 500, 409]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;

    for (ix, status) in [200, 500, 409].into_iter().enumerate() {
        api.hold(true);
        t.dispatch(cx, "workspace::RestartObject", Value::Null)
            .unwrap();
        wait_for_confirmation(cx, &t, "Replaces its pods").await;
        confirm_top(cx, &t);
        wait_for_no_dialog(cx, &t).await;
        wait_running(cx, &t, web_key(), true).await;
        let control = api.control.clone();
        cx.wait_for(t.window, WAIT, move |_, _| {
            control.patches.load(Ordering::SeqCst) == ix + 1
        })
        .await;
        api.hold(false);
        wait_running(cx, &t, web_key(), false).await;
        assert!(
            writes(cx, &t).iter().all(|(_, can)| can.is_ok()),
            "after {status}"
        );
    }
    let again = wait_for_confirmation(cx, &t, "changed since the last review").await;
    assert!(again.contains("Replaces its pods"), "{again}");
    confirm_top(cx, &t);
    let control = api.control.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        control.patches.load(Ordering::SeqCst) == 4
    })
    .await;
    wait_running(cx, &t, web_key(), false).await;
}

/// Starts a drain of `node-1` through its two dialogs.
async fn start_drain(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, "workspace::DrainNode", Value::Null).unwrap();
    t.wait_for_element(cx, "drain-emptydir").await;
    wait_for_one_ok(cx, t).await;
    t.click(cx, "ok");
    wait_for_confirmation(cx, t, "DaemonSet and mirror pods stay").await;
    wait_for_one_ok(cx, t).await;
    t.click(cx, "ok");
    wait_for_no_dialog(cx, t).await;
    wait_running(cx, t, node_key("node-1"), true).await;
}

// covers UP-53: a running drain shows in a strip; its end replaces it with a button, no dialog
// opens by itself, and the button opens the report, for a finished and for a stopped drain.
#[gpui_kit::test]
async fn a_drain_shows_in_a_strip_then_offers_its_report(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_nodes(cx, &t).await;
    select_loaded(cx, &t, "node-1").await;

    for (fails, ends, says) in [
        (
            false,
            "Drain of node-1 on kind-alpha finished",
            "Drained node-1 on kind-alpha",
        ),
        (
            true,
            "Drain of node-1 on kind-alpha stopped",
            "Drain of node-1 on kind-alpha stopped",
        ),
    ] {
        api.control.fail_pods.store(fails, Ordering::SeqCst);
        api.hold(true);
        start_drain(cx, &t).await;
        t.wait_for_label(cx, "drain-status", "Draining node-1…")
            .await;
        api.hold(false);
        wait_running(cx, &t, node_key("node-1"), false).await;
        t.wait_for_label(cx, "drain-result", ends).await;
        assert!(
            t.find(cx, "drain-status").is_none(),
            "the strip is replaced"
        );
        assert!(!t.has_dialog(cx), "nothing pops up by itself");

        t.click(cx, "drain-view-result");
        t.wait_for_element(cx, "drain-report-description").await;
        draw(cx, &t);
        let shown = cx
            .update_window(t.window, |_, window, cx| confirm::shown(window, cx))
            .unwrap()
            .expect("the report");
        assert_eq!(shown.title, says);
        assert!(shown.text.contains("Cordoned: yes."), "{}", shown.text);
        assert_eq!(
            shown.text.contains("Stopped early:"),
            fails,
            "{}",
            shown.text
        );
        confirm_top(cx, &t);
        wait_for_no_dialog(cx, &t).await;
        assert!(t.find(cx, "drain-result").is_none(), "viewed");
    }
}

/// Opens `web`'s YAML for editing, its replicas changed.
async fn edit_web(cx: &mut TestAppContext, t: &TestWorkspace) -> gpui_kit::Entity<DetailView> {
    open_deployments(cx, t).await;
    select_loaded(cx, t, "web").await;
    t.dispatch(cx, "detail::EditYaml", Value::Null).unwrap();
    draw(cx, t);
    let detail = t.detail(cx).unwrap();
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| {
            d.replace_in_edit("replicas: 2", "replicas: 3", window, cx)
        })
    })
    .unwrap();
    detail
}

// A write claimed elsewhere between the review and the confirmation is refused in the editor.
#[gpui_kit::test]
async fn a_yaml_apply_refused_by_a_claim_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    let detail = edit_web(cx, &t).await;
    let core = detail.read_with(cx, |d, _| d.write_core().clone());
    let target = flint_core::write::WriteTarget {
        cluster: "kind-alpha".into(),
        server: Some(api.url.clone()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
        uid: Some("uid-web".to_owned()),
        resource_version: Some("7".to_owned()),
    };
    let review = core
        .review_write(target, flint_core::write::WriteProposal::Scale { to: 3 })
        .await
        .expect("the review");
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let guard = ws.connection_guard("kind-alpha", cx);
            ws.confirm_detail_write(&review, guard, window, cx)
        })
    })
    .unwrap();
    t.wait_for_element(cx, "write-confirm-description").await;
    draw(cx, &t);
    cx.update(|cx| claim(&web_key(), ResourceAction::Scale, cx))
        .unwrap();

    confirm_top(cx, &t);
    let refused = detail.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        refused
            .read(cx)
            .edit_error()
            .is_some_and(|e| e.contains("web is being scaled"))
    })
    .await;
    assert_eq!(api.patches(), 0);
    cx.update(|cx| release(&web_key(), cx));
}

// A YAML edit is bound to the connection its review started on: a move away and back while the
// review runs keeps the server, but Apply opens no confirmation and nothing is written.
#[gpui_kit::test]
async fn a_yaml_review_across_a_connection_change_cannot_be_applied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    let detail = edit_web(cx, &t).await;
    api.hold(true);
    t.dispatch(cx, "detail::ReviewYamlEdit", Value::Null)
        .unwrap();
    draw(cx, &t);
    assert_eq!(edit_phase(cx, &t), Some("reviewing"));
    // Moved and put back: the same server on a definition the review did not start on.
    t.model.update(cx, |m, cx| {
        if let Some(c) = m.clusters.iter_mut().find(|c| c.info.name == "kind-alpha") {
            c.definition += 1;
        }
        cx.notify();
    });
    draw(cx, &t);
    api.hold(false);
    let reviewed = detail.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        reviewed.read(cx).view_state().edit == Some("reviewed")
    })
    .await;
    draw(cx, &t);

    t.dispatch(cx, "detail::ApplyYamlEdit", Value::Null)
        .unwrap();
    draw(cx, &t);
    assert!(
        !t.has_dialog(cx),
        "no confirmation for a replaced connection"
    );
    let why = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(
        why,
        Some(crate::ui::write_binding::connection_changed_text())
    );
    let puts = api.control.puts.lock().unwrap().clone();
    assert!(
        puts.iter().all(|(dry_run, _)| *dry_run),
        "only the review ran"
    );
    assert_eq!(api.patches(), 0);
}

// Leaving the YAML tab with the editor focused keeps focus in the detail pane.
#[gpui_kit::test]
async fn leaving_the_yaml_tab_keeps_focus_in_the_detail(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    let detail = edit_web(cx, &t).await;
    cx.update_window(t.window, |_, window, cx| {
        assert!(detail.read(cx).editor_has_focus(window, cx));
    })
    .unwrap();
    t.dispatch(cx, "detail::ShowOverview", Value::Null).unwrap();
    draw(cx, &t);
    draw(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        assert!(detail.read(cx).focus_handle().is_focused(window));
    })
    .unwrap();
}

// In a narrow window, Tab back to a detail with an edit open puts the keys in the editor.
#[gpui_kit::test]
async fn tab_back_to_a_hidden_edit_focuses_the_editor(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    let detail = edit_web(cx, &t).await;
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(gpui_kit::size(gpui_kit::px(760.), gpui_kit::px(480.)));
    draw(cx, &t);
    t.dispatch(cx, "workspace::BackToList", Value::Null)
        .unwrap();
    draw(cx, &t);
    t.dispatch(cx, "workspace::FocusNextPane", Value::Null)
        .unwrap();
    draw(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        assert!(detail.read(cx).editor_has_focus(window, cx));
    })
    .unwrap();
}

// covers UP-53: a YAML edit and a row action share one claim per object.
#[gpui_kit::test]
async fn a_yaml_edit_and_a_row_action_cannot_overlap(cx: &mut TestAppContext) {
    cx.update(|cx| claim(&web_key(), RunningWrite::YamlEdit, cx))
        .unwrap();
    assert_eq!(
        cx.update(|cx| claim(&web_key(), ResourceAction::Delete, cx)),
        Err("web is being edited".to_owned())
    );
    cx.update(|cx| release(&web_key(), cx));
    cx.update(|cx| claim(&web_key(), ResourceAction::Scale, cx))
        .unwrap();
    assert_eq!(
        cx.update(|cx| claim(&web_key(), RunningWrite::YamlEdit, cx)),
        Err("web is being scaled".to_owned())
    );
    cx.update(|cx| release(&web_key(), cx));
}

// covers UP-53: a review that comes back once its row is no longer selected opens no
// confirmation: nothing would watch its object while it stayed open.
#[gpui_kit::test]
async fn a_review_of_a_row_no_longer_selected_is_not_opened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    open_deployments(cx, &t).await;
    select_loaded(cx, &t, "web").await;
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            request(ws, ResourceAction::RolloutRestart, window, cx);
            ws.close_detail(window, cx);
        })
    })
    .unwrap();
    let ws = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        ws.read(cx).action_error().is_some()
    })
    .await;
    draw(cx, &t);
    assert!(!t.has_dialog(cx));
    let why = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert_eq!(
        why.as_deref(),
        Some("web is no longer selected, so its review was not opened. Nothing was applied.")
    );
    assert_eq!(api.patches(), 0);
}
