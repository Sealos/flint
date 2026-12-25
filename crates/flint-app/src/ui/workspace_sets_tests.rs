//! View tests for cluster sets: choosing clusters, the combined list, a row's action reaching
//! only its own cluster, and Cmd-F. Rows are fed by hand; no write leaves the process.

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use flint_core::handle::{FailedNext, MemberReport, MemberStatus, OpenedSet};
use flint_core::protection::WriteRefusal;
use flint_core::settings::ClusterPin;
use flint_core::write::{WriteError, WriteProposal, WriteReview};
use flint_core::{
    ClusterSummary, ConnectionState, Event, KindId, KindSnapshot, NavEntry, SafeErrorText,
    ServerVersion, SyncState,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, Modifiers, TestAppContext};
use serde_json::{Value, json};

use super::super::Workspace;
use super::super::actions::resource_actions_tests::LocalApi;
use super::super::unapplied_tests::{answered, asked, has_edit, type_edit};
use super::{
    ClusterSet, CombinedListEvent, PendingOpen, SettingsDir, click_chooses, member_refusal,
    rename_problem, sidebar_set_members,
};
use crate::ui::clusters::ClustersModel;
use crate::ui::confirm;
use crate::ui::dashboard::set::SetDashboardView;
use crate::ui::fleet_plan::FleetChoice;
use crate::ui::fleet_view;
use crate::ui::list::combined::row_id;
use crate::ui::resource_actions::{ResourceAction, WriteKey, available, request, target_of};
use crate::ui::support_tests::{
    CURRENT_GENERATION, TestWorkspace, WAIT, discovery, kubeconfig_yaml, objects, open_window_over,
    open_workspace_with, standard_sections,
};
use crate::ui::view_state::Focus;
use crate::ui::workspace::recording::RecordButton;

pub(super) fn pods_of(cluster: &str, rows: &[(&str, &str, i64)]) -> Arc<KindSnapshot> {
    let mut snapshot = (*objects(flint_core::KindId::pods(), rows, SyncState::Synced, 1)).clone();
    snapshot.cluster = cluster.into();
    Arc::new(snapshot)
}

/// The workspace over `kind-alpha` and `kind-beta`, both on the server that accepts connections
/// and never answers. The tests feed each member's state by hand; a server refusing connections
/// would let the core's own attempt fail and replace a fed `Connected` at a time that depends on
/// the machine's speed.
pub(super) async fn open_quiet_workspace(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> TestWorkspace {
    open_workspace_with(cx, dir, |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await
}

const SIDEBAR_CONTEXTS: [(&str, &str); 3] = [
    ("kind-alpha", "https://alpha.invalid"),
    ("kind-beta", "https://beta.invalid"),
    ("kind-gamma", "https://gamma.invalid"),
];

// These contexts can join a set but won't connect without background sign-in consent.
async fn open_sidebar_workspace(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (AnyWindowHandle, Entity<Workspace>, Entity<ClustersModel>) {
    cx.executor().allow_parking();
    let path = dir.join("kubeconfig");
    let yaml = kubeconfig_yaml(&SIDEBAR_CONTEXTS).replace(
        "user: {token: t}",
        "user:\n    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      \
         command: /usr/bin/false\n      interactiveMode: Never",
    );
    std::fs::write(&path, yaml).unwrap();
    let (window, workspace, model) = open_window_over(cx, dir, vec![path]);
    let loaded = model.clone();
    cx.wait_for(window, WAIT, move |_, cx| loaded.read(cx).loaded)
        .await;
    (window, workspace, model)
}

fn pick(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    t.dispatch(
        cx,
        "cluster_sets::TogglePickedCluster",
        json!({ "cluster": cluster }),
    )
    .unwrap();
}

/// Opens both test clusters as a set, with a pod called `web` in each, and stops the live feeds.
pub(super) async fn open_both(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, t, "kind-alpha");
    pick(cx, t, "kind-beta");
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    let window = t.window;
    let workspace = t.workspace.clone();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.sets.running.as_mut().unwrap()._feeds.clear();
            ws.feed_member(pods_of("kind-alpha", &[("default", "web", 1)]), window, cx);
            ws.feed_member(pods_of("kind-beta", &[("default", "web", 2)]), window, cx);
        })
    })
    .unwrap();
    let row = gpui_kit::SharedString::from(row_id("kind-beta", "uid-web"));
    cx.wait_for(t.window, WAIT, move |window, _| {
        window.try_find(row.clone()).is_some()
    })
    .await;
}

pub(super) fn connect(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: cluster.into(),
            state: ConnectionState::Connected(ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
    let mut found = discovery(standard_sections());
    for kind in &mut found.kinds {
        kind.verbs.push("delete".into());
    }
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: cluster.into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(found)),
            error: None,
        },
    );
}

pub(super) fn select_row(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    t.dispatch(
        cx,
        "combined_list::SelectCombinedRow",
        json!({ "cluster": cluster, "uid": "uid-web" }),
    )
    .unwrap();
}

fn detail_cluster(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        ws.detail_view()
            .map(|d| d.read(cx).object().cluster.clone())
    })
}

#[gpui_kit::test]
async fn choosing_clusters_never_connects_and_is_limited(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    assert!(
        t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
            .is_err(),
        "nothing chosen"
    );
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, &t, "kind-alpha");
    assert!(
        t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
            .is_err(),
        "one is not a set"
    );
    pick(cx, &t, "kind-beta");
    pick(cx, &t, "kind-beta");
    assert_eq!(t.connection_attempts("kind-alpha"), 0);
    assert!(!t.server_was_contacted(), "choosing connects to nothing");
}

async fn prod_workspace(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (TestWorkspace, Vec<String>) {
    let names: Vec<_> = (0..13).map(|i| format!("prod-{i:02}")).collect();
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
    (t, names)
}

async fn open_prod_set(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    count: usize,
) -> (TestWorkspace, Vec<String>) {
    let (t, names) = prod_workspace(cx, dir).await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for name in &names[..count] {
        pick(cx, &t, name);
    }
    t.dispatch(cx, "cluster_sets::SaveClusterSet", json!({"name":"prod"}))
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    t.dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name":"prod"}))
        .unwrap();
    (t, names)
}

// covers #1313: choosing a large set never starts its connections.
#[gpui_kit::test]
async fn twelve_clusters_open_on_home_and_its_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, names) = prod_workspace(cx, dir.path()).await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for name in &names[..6] {
        pick(cx, &t, name);
    }
    let error = t
        .dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Open Together accepts at most 5 clusters"),
        "{error}"
    );
    for name in &names[6..12] {
        pick(cx, &t, name);
    }
    t.dispatch(cx, "cluster_sets::SaveClusterSet", json!({"name":"prod"}))
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    t.dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name":"prod"}))
        .unwrap();
    t.workspace.read_with(cx, |ws, cx| {
        let crate::ui::view_state::Main::Home {
            sets, unwatched, ..
        } = ws.home_state(cx)
        else {
            panic!("expected Home");
        };
        assert_eq!(sets[0].name, "prod");
        assert!(sets[0].line.starts_with("12 clusters"));
        assert_eq!(unwatched.len(), 12);
        assert!(ws.sets.running.is_none());
    });
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .set_dashboard()
            .is_some_and(|view| view.read(cx).model.cards.len() == 12)
    })
    .await;
    assert!(!t.server_was_contacted());
    for name in &names {
        connect(cx, &t, name);
    }
    t.workspace.read_with(cx, |ws, cx| {
        let columns = ws.compare_candidates(&names[0], cx).columns(&names[0]);
        assert_eq!(columns, names[..12], "the 13th cluster is outside the set");
    });
}

/// Renames the only saved set, and waits until the new name is written.
async fn rename_saved_set(cx: &mut TestAppContext, t: &TestWorkspace, name: &'static str) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let id = ws.sets.saved[0].id.clone();
            ws.rename_set(id, name.to_owned(), window, cx);
        });
    })
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.saved[0].name == name
    })
    .await;
}

// A large set is open on Home by its name: a rename keeps its filter and its dashboard.
#[gpui_kit::test]
async fn renaming_a_large_set_keeps_its_home_filter_and_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = open_prod_set(cx, dir.path(), 6).await;
    rename_saved_set(cx, &t, "regions").await;
    cx.run_until_parked();
    let on_home = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.large_home_set(cx).map(|s| s.name.clone()))
    };
    assert_eq!(on_home(cx).as_deref(), Some("regions"));

    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "back-to-set-filter").await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.set_dashboard().unwrap());
    rename_saved_set(cx, &t, "fleet").await;
    cx.run_until_parked();
    assert_eq!(on_home(cx).as_deref(), Some("fleet"));
    let kept = t.workspace.read_with(cx, |ws, _| ws.set_dashboard());
    assert_eq!(kept, Some(view), "the same dashboard stays open");
    assert!(t.find(cx, "back-to-set-filter").is_some());
    assert!(!t.server_was_contacted());
}

#[gpui_kit::test]
async fn a_saved_set_opens_its_combined_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-beta");
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    assert!(t.settings_toml().contains("both"));
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    assert!(t.find(cx, "cluster-set-view").is_none());
}

// A set opened with no active cluster shows the more rows saved under its first member, the
// name its tree keeps them under.
#[gpui_kit::test]
async fn a_set_opened_without_a_cluster_restores_its_more_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    let saved = std::collections::BTreeSet::from(["Workloads".to_owned()]);
    t.workspace.update(cx, |ws, _| {
        for cluster in ["kind-alpha", "kind-beta"] {
            ws.ui_state.set_nav_more(cluster, saved.clone());
        }
    });
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-beta");
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.cluster, None, "no cluster is active");
        let nav = ws.nav.read(cx);
        let key = nav.tree_key().expect("the set keys its tree").clone();
        assert_eq!(nav.expanded_more_of(&key), saved);
    });
}

/// Forwards to `upstream`, counting the PATCH, PUT and DELETE requests that pass.
fn counting_proxy(upstream: &str) -> (String, Arc<AtomicUsize>) {
    counting_proxy_holding(upstream, Arc::new(AtomicBool::new(false)))
}

/// [`counting_proxy`], which keeps each write it has counted from reaching `upstream` while
/// `hold` is set.
fn counting_proxy_holding(upstream: &str, hold: Arc<AtomicBool>) -> (String, Arc<AtomicUsize>) {
    let upstream = upstream.trim_start_matches("http://").to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let patches = Arc::new(AtomicUsize::new(0));
    let counted = patches.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(server) = TcpStream::connect(&upstream) else {
                continue;
            };
            let (mut from_client, mut to_server) = (client.try_clone().unwrap(), server);
            let (mut from_server, mut to_client) = (to_server.try_clone().unwrap(), client);
            let counted = counted.clone();
            let hold = hold.clone();
            std::thread::spawn(move || {
                let mut buffer = [0; 16 * 1024];
                while let Ok(read @ 1..) = from_client.read(&mut buffer) {
                    let sent = &buffer[..read];
                    if [&b"PATCH "[..], b"PUT ", b"DELETE "]
                        .iter()
                        .any(|verb| sent.starts_with(verb))
                    {
                        counted.fetch_add(1, Ordering::SeqCst);
                        while hold.load(Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                    if to_server.write_all(&buffer[..read]).is_err() {
                        break;
                    }
                }
                let _ = to_server.shutdown(Shutdown::Write);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_server, &mut to_client);
                let _ = to_client.shutdown(Shutdown::Write);
            });
        }
    });
    (url, patches)
}

fn deployments_entry() -> NavEntry {
    NavEntry {
        id: KindId::new("apps", "deployments"),
        label: "Deployments".into(),
        kind: "Deployment".into(),
        singular: String::new(),
        short_names: Vec::new(),
        api_version: "apps/v1".into(),
        namespaced: true,
        listable: true,
        watchable: true,
    }
}

/// A set of two fake API servers, each with a Deployment `web`, and `kind-beta`'s row open.
struct OpenRow {
    t: TestWorkspace,
    alpha_url: String,
    beta_url: String,
    alpha_writes: Arc<AtomicUsize>,
    beta_writes: Arc<AtomicUsize>,
    /// While set, a write to `kind-alpha` waits before it reaches the API.
    hold_alpha: Arc<AtomicBool>,
    _apis: (LocalApi, LocalApi),
}

async fn open_beta_row(cx: &mut TestAppContext, dir: &std::path::Path) -> OpenRow {
    open_beta_row_answering(cx, dir, &[]).await
}

/// [`open_beta_row`], with `kind-alpha` answering its writes with `alpha_statuses` in turn.
async fn open_beta_row_answering(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    alpha_statuses: &[u16],
) -> OpenRow {
    let (alpha_api, beta_api) = (LocalApi::start(alpha_statuses), LocalApi::start(&[]));
    let hold_alpha = Arc::new(AtomicBool::new(false));
    let (alpha_url, alpha_writes) = counting_proxy_holding(&alpha_api.url, hold_alpha.clone());
    let (beta_url, beta_writes) = counting_proxy(&beta_api.url);
    let urls = (alpha_url.clone(), beta_url.clone());
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        let contexts = [("kind-alpha", &*urls.0), ("kind-beta", &*urls.1)];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-beta");
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            model
                .read(cx)
                .discovered(cluster)
                .is_some_and(|d| d.discovery.is_some())
        })
        .await;
    }
    let deployments = KindId::new("apps", "deployments");
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            assert!(ws.show_kind_in_set(&deployments_entry(), window, cx));
            ws.sets.running.as_mut().unwrap()._feeds.clear();
            for cluster in ["kind-alpha", "kind-beta"] {
                let rows = [("demo", "web", 2)];
                let listed = objects(deployments.clone(), &rows, SyncState::Synced, 1);
                let mut listed = (*listed).clone();
                listed.cluster = cluster.into();
                ws.feed_member(Arc::new(listed), window, cx);
            }
        })
    })
    .unwrap();
    let row = gpui_kit::SharedString::from(row_id("kind-beta", "uid-web"));
    cx.wait_for(t.window, WAIT, move |window, _| {
        window.try_find(row.clone()).is_some()
    })
    .await;
    select_row(cx, &t, "kind-beta");
    let detail = t.detail(cx).expect("the row's detail");
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    cx.wait_for(t.window, WAIT, move |_, cx| {
        detail
            .read(cx)
            .replicas(&flint_core::action_kinds::ScalePaths::built_in())
            == Some(2)
    })
    .await;
    OpenRow {
        t,
        alpha_url,
        beta_url,
        alpha_writes,
        beta_writes,
        hold_alpha,
        _apis: (alpha_api, beta_api),
    }
}

/// Offers a restart of the open row and waits for its confirmation.
async fn offer_restart(cx: &mut TestAppContext, t: &TestWorkspace) {
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            assert_eq!(available(ws, ResourceAction::RolloutRestart, cx), Ok(()));
            request(ws, ResourceAction::RolloutRestart, window, cx);
        })
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

/// Points `kind-beta` at a new fake API server. Returns its count of writes.
async fn repoint_beta(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    row: &OpenRow,
) -> (String, Arc<AtomicUsize>, LocalApi) {
    let api = LocalApi::start(&[]);
    let (url, writes) = counting_proxy(&api.url);
    let contexts = [("kind-alpha", &*row.alpha_url), ("kind-beta", &*url)];
    std::fs::write(dir.join("kubeconfig"), kubeconfig_yaml(&contexts)).unwrap();
    let core = row.t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.reload_kubeconfig().await.unwrap();
    cx.run_until_parked();
    (url, writes, api)
}

fn is_moved(result: Result<WriteReview, WriteError>) -> bool {
    matches!(result, Err(WriteError::Refused(WriteRefusal::Moved { .. })))
}

// Two clusters each hold a Deployment `web` with one uid: the write reaches only the row's.
#[gpui_kit::test]
async fn a_rows_action_writes_only_to_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_restart(cx, t).await;
    let shown = cx
        .update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .expect("the review");
    assert_eq!(shown.title, "Restart web on kind-beta?");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "nothing ran yet");
    t.click(cx, "ok");
    let written = row.beta_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        written.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        0,
        "the other cluster"
    );
}

// Re-pointed after the confirmation opened: Confirm reaches neither server.
#[gpui_kit::test]
async fn a_row_repointed_before_confirm_writes_nowhere(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_restart(cx, t).await;
    let (_url, replacement, _api) = repoint_beta(cx, dir.path(), &row).await;
    if cx
        .update_window(t.window, |_, window, _| window.find_all("ok").len())
        .unwrap()
        == 1
    {
        t.click(cx, "ok");
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(replacement.load(Ordering::SeqCst), 0, "the replacement");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "the old server");
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 0, "the other one");
}

// The row's target keeps its pin whatever the context shows, and the core refuses it, for an
// action and for a YAML edit alike, before any request is written.
#[gpui_kit::test]
async fn a_rows_writes_stay_pinned_and_the_gate_refuses_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    let (url, replacement, _api) = repoint_beta(cx, dir.path(), &row).await;
    // The row closes on the change; a write already on its way still holds this view's pin.
    let (target, core) = t.workspace.update(cx, |ws, cx| {
        ws.detail = Some(detail.clone());
        detail.update(cx, |d, _| d.set_server(Some(url.clone())));
        (
            target_of(ws, cx).unwrap(),
            detail.read(cx).write_core().clone(),
        )
    });
    assert_eq!(target.server.as_deref(), Some(&*row.beta_url));
    detail.read_with(cx, |d, _| {
        assert_eq!(d.edit_server(), Some(&*row.beta_url), "a YAML edit too");
    });
    let action = core.review_write(target.clone(), WriteProposal::RolloutRestart);
    assert!(is_moved(action.await), "a resource action");
    let edit = WriteProposal::ApplyYaml {
        yaml: "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n".to_owned(),
    };
    assert!(
        is_moved(core.review_write(target, edit).await),
        "a YAML edit"
    );
    assert_eq!(replacement.load(Ordering::SeqCst), 0, "the replacement");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "the old server");
}

// covers UP-110: a row's detail kept open after its member moves records on the server the row
// was admitted on or nowhere: Record names that server, and the workspace refuses it.
#[gpui_kit::test]
async fn a_rows_record_stays_pinned_and_is_refused_once_repointed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    let (url, replacement, _api) = repoint_beta(cx, dir.path(), &row).await;
    let (record, checked) = t.workspace.update(cx, |ws, cx| {
        ws.detail = Some(detail.clone());
        detail.update(cx, |d, _| d.set_server(Some(url.clone())));
        let record = ws.selected_record(cx).expect("a workload's Record");
        let checked = ws.check_record(&record, cx).map(drop);
        (record, checked)
    });
    assert_eq!(record.server, *row.beta_url, "the admitted server");
    let why = crate::ui::detail::reason(&checked.expect_err("refused"));
    assert!(why.contains("has changed"), "{why}");
    assert_eq!(replacement.load(Ordering::SeqCst), 0, "the replacement");
}

// covers UP-110, #1200: Record read on a row is bound to the whole definition and the object's
// uid: once the context is given another user on the same server (its confirmed definition
// unchanged), it is refused, even when Record is built after the change; and one that does not
// know the uid is refused too.
#[gpui_kit::test]
async fn a_rows_record_is_refused_after_another_user_on_the_same_server(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    let (record, checked) = t.workspace.update(cx, |ws, cx| {
        ws.detail = Some(detail.clone());
        let record = ws.selected_record(cx).expect("a workload's Record");
        let checked = ws.check_record(&record, cx).map(drop);
        (record, checked)
    });
    assert!(
        checked.is_ok(),
        "{:?}",
        checked.map_err(|e| crate::ui::detail::reason(&e))
    );
    assert_ne!(record.fingerprint, 0, "bound to the whole definition");
    // A recording of the name bound to an earlier object, such as a pod since recreated, is
    // not this one's: the pane offers Record, not Stop for the other.
    let shown = t.workspace.update(cx, |ws, cx| {
        ws.pretend_detail_recorded(Some("an-earlier-uid"), cx);
        ws.record_button(cx)
    });
    assert_eq!(
        shown,
        Some(RecordButton::Record),
        "another object's recording"
    );
    let shown = t.workspace.update(cx, |ws, cx| {
        ws.pretend_detail_recorded(None, cx);
        ws.record_button(cx)
    });
    assert_eq!(
        shown,
        Some(RecordButton::Stop),
        "the pane offers Stop while it records"
    );
    assert!(!record.uid.is_empty(), "bound to the object's uid");
    let no_uid = crate::ui::registry::RecordObject {
        uid: String::new(),
        ..record.clone()
    };
    let why = t.workspace.read_with(cx, |ws, cx| {
        crate::ui::detail::reason(&ws.check_record(&no_uid, cx).expect_err("refused"))
    });
    assert!(why.contains("uid"), "{why}");

    let contexts = [
        ("kind-alpha", &*row.alpha_url),
        ("kind-beta", &*row.beta_url),
    ];
    let other_user = kubeconfig_yaml(&contexts).replace("token: t", "token: other");
    std::fs::write(dir.path().join("kubeconfig"), other_user).unwrap();
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.reload_kubeconfig().await.unwrap();
    let model = t.model.clone();
    let before = record.fingerprint;
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .clusters
            .iter()
            .any(|c| c.info.name == "kind-beta" && c.fingerprint.is_some_and(|f| f != before))
    })
    .await;
    let (definition, why) = t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary("kind-beta", cx).expect("kind-beta");
        let refused = ws.check_record(&record, cx).expect_err("refused");
        (summary.definition, crate::ui::detail::reason(&refused))
    });
    assert_eq!(
        definition, record.definition,
        "the same confirmed definition"
    );
    assert!(why.contains("has changed"), "{why}");
    // Record built only now, from the pane read before the change, the set dashboard's member or
    // the row menu, is still bound to what the row was read on, and refused.
    let (rebuilt, admitted, why) = t.workspace.update(cx, |ws, cx| {
        let rebuilt = ws.selected_record(cx).expect("a workload's Record");
        let admitted = ws.sets.member("kind-beta").and_then(|m| m.fingerprint());
        let why = ws
            .check_record(&rebuilt, cx)
            .map(drop)
            .map_err(|e| crate::ui::detail::reason(&e));
        (rebuilt, admitted, why)
    });
    assert_eq!(
        rebuilt.fingerprint, before,
        "the fingerprint the row was read on"
    );
    assert_eq!(admitted, Some(before), "the member's, as admitted");
    let shown = t.workspace.read_with(cx, |ws, cx| ws.record_button(cx));
    assert_eq!(
        shown,
        Some(RecordButton::Record),
        "a pane read before the change stops nothing"
    );
    // And its Record is disabled, saying why, as the row menu's is.
    let refused = t.workspace.update(cx, |ws, cx| {
        ws.tell_detail_recording(cx);
        detail.read(cx).record_refused()
    });
    let refused = refused.expect("Record is disabled");
    assert!(
        refused.contains("has changed since this row was read"),
        "{refused}"
    );
    let why = why.expect_err("refused");
    assert!(why.contains("has changed"), "{why}");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "reads only");
}

// covers UP-110, #1264: a set member that can't run a session now (disconnected here; waiting
// for a sign-in or paused alike), on the connection the pane was read on, still offers Stop
// Recording, since stopping is always safe; and Record says why it can't run, not that the
// connection changed.
#[gpui_kit::test]
async fn a_blocked_members_recording_can_still_be_stopped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    let (before, after, stops, menu_open, menu_after) = t.workspace.update(cx, |ws, cx| {
        ws.detail = Some(detail.clone());
        ws.pretend_detail_recorded(None, cx);
        let before = ws.record_button(cx);
        let opened = crate::ui::row_menu::row_actions_opened(ws, cx).expect("a row menu");
        ws.sets
            .running
            .as_mut()
            .expect("a running set")
            .disconnected
            .insert("kind-beta".into());
        ws.tell_detail_sessions_blocked(cx);
        let record = |actions: Option<crate::ui::row_menu::RowActions>| {
            let entry = actions.and_then(|a| a.record).expect("a record entry");
            (entry.stop.is_some(), entry.can)
        };
        (
            before,
            ws.record_button(cx),
            ws.selected_running(cx),
            record(opened(ws, cx)),
            record(crate::ui::row_menu::row_actions(ws, cx)),
        )
    });
    // A row menu, whether open before the member was blocked or opened after, offers Stop
    // Recording, as the detail pane does.
    assert_eq!(menu_open, (true, Ok(())), "a menu already open");
    assert_eq!(menu_after, (true, Ok(())), "a menu opened since");
    assert_eq!(before, Some(RecordButton::Stop));
    assert_eq!(
        after,
        Some(RecordButton::Stop),
        "Stop stays on a blocked member"
    );
    assert!(stops.is_some(), "Stop Recording ends it");

    // Not recorded: Record is disabled for the disconnection, not for a change.
    let refused = t.workspace.update(cx, |ws, cx| {
        ws.pretend_detail_recorded(Some("another-object"), cx);
        ws.tell_detail_sessions_blocked(cx);
        detail.read(cx).record_refused()
    });
    let refused = refused.expect("Record is disabled");
    assert!(refused.contains("disconnected"), "{refused}");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "reads only");
}

// A Scale dialog left open while the context goes away and comes back on the same URL with
// another user: confirming reaches no server, and the core refuses the row's handle.
#[gpui_kit::test]
async fn a_stale_dialog_writes_nothing_after_away_and_back_with_another_user(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    let (target, bound) = t.workspace.read_with(cx, |ws, cx| {
        (
            target_of(ws, cx).unwrap(),
            detail.read(cx).write_core().clone(),
        )
    });
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            request(ws, ResourceAction::Scale, window, cx);
        })
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();

    let (_url, replacement, _api) = repoint_beta(cx, dir.path(), &row).await;
    let contexts = [
        ("kind-alpha", &*row.alpha_url),
        ("kind-beta", &*row.beta_url),
    ];
    let other_user = kubeconfig_yaml(&contexts).replace("token: t", "token: other");
    std::fs::write(dir.path().join("kubeconfig"), other_user).unwrap();
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.reload_kubeconfig().await.unwrap();
    cx.run_until_parked();
    // Back and connected with the new user, so only the admitted definition can refuse it.
    t.model
        .update(cx, |model, _| model.activate("kind-beta".into()));
    t.wait_for_state(cx, "kind-beta", |s| {
        matches!(s, ConnectionState::Connected(_))
    })
    .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered("kind-beta")
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;

    if cx
        .update_window(t.window, |_, window, _| window.find_all("ok").len())
        .unwrap()
        == 1
    {
        t.click(cx, "ok");
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    let refused = bound
        .review_write(target, WriteProposal::Scale { to: 7 })
        .await;
    assert!(
        matches!(refused, Err(WriteError::ConnectionChanged)),
        "{:?}",
        refused.map(|_| ())
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        0,
        "the row's server"
    );
    assert_eq!(replacement.load(Ordering::SeqCst), 0, "the replacement");
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 0, "the other one");
}

#[gpui_kit::test]
async fn a_protected_members_row_refuses_its_actions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    let why = t.workspace.read_with(cx, |ws, cx| {
        available(ws, ResourceAction::Delete, cx).unwrap_err()
    });
    assert!(why.contains("kind-beta"), "{why}");
}

// A member whose definition can't be confirmed keeps its row to read, says writes are paused,
// and offers none of them, however it is unlocked. They come back once it is confirmed.
#[gpui_kit::test]
async fn a_member_with_paused_writes_keeps_its_row_and_offers_no_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    let detail = t.detail(cx).expect("the row's detail");
    let set_provisional = |provisional, cx: &mut TestAppContext| {
        t.model.update(cx, |model, cx| {
            let beta = model
                .clusters
                .iter_mut()
                .find(|c| c.info.name == "kind-beta")
                .unwrap();
            beta.provisional = provisional;
            cx.notify();
        });
        cx.run_until_parked();
    };
    set_provisional(true, cx);
    assert_eq!(
        member_note(cx, &t, "kind-beta").as_deref(),
        Some("Writes paused")
    );
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    t.workspace.read_with(cx, |ws, cx| {
        let why = available(ws, ResourceAction::Delete, cx).unwrap_err();
        assert!(why.contains("paused"), "{why}");
        let edit = detail.read(cx).edit_blocked().unwrap();
        assert!(edit.contains("paused"), "{edit}");
        assert!(ws.session_member("kind-beta", cx).is_ok(), "reads go on");
    });
    let request = crate::ui::terminal_model::ShellRequest {
        cluster: "kind-beta".into(),
        namespace: "default".into(),
        pod: "web".into(),
        container: None,
        command: Default::default(),
        uid: None,
        on: None,
    };
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_shell(request, true, window, cx))
    })
    .unwrap();
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.dock.read(cx).tab_ids().is_empty(), "no shell opened");
        let why = ws.action_error().unwrap();
        assert!(why.contains("paused"), "{why}");
    });

    set_provisional(false, cx);
    assert_eq!(member_note(cx, &t, "kind-beta"), None);
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.writes_paused_why("kind-beta", cx), None);
        assert!(
            !detail
                .read(cx)
                .edit_blocked()
                .is_some_and(|w| w.contains("paused"))
        );
    });
}

#[gpui_kit::test]
async fn a_member_needing_sign_in_is_shown_and_its_row_closes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    let report = MemberReport {
        cluster: "kind-beta".into(),
        status: MemberStatus::SignInNeeded {
            reason: SafeErrorText::reduced("expired"),
        },
        paused: false,
    };
    t.workspace.update(cx, |ws, cx| {
        ws.set_member_reports(vec![report], cx);
    });
    cx.run_until_parked();
    assert_eq!(detail_cluster(cx, &t), None, "no action stays on offer");
    assert_eq!(
        member_note(cx, &t, "kind-beta").as_deref(),
        Some("Sign-in needed")
    );
}

#[gpui_kit::test]
async fn a_member_that_changed_loses_its_rows_and_offers_no_action(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    let header = t.label(cx, "detail-cluster").expect("the exact context");
    assert!(header.contains("kind-beta"), "{header}");

    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.discard_member("kind-beta", "kind-beta changed".into(), cx);
            ws.check_set_row(cx);
            // A snapshot still on its way is not taken for the member's rows.
            ws.feed_member(pods_of("kind-beta", &[("default", "web", 3)]), window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(detail_cluster(cx, &t), None, "its row closed");
    let (rows, refused) = t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        let beta = run.snapshots.iter().find(|s| s.cluster == "kind-beta");
        (
            beta.unwrap().rows.len(),
            ws.session_member("kind-beta", cx).unwrap_err(),
        )
    });
    assert_eq!(rows, 0);
    assert!(refused.contains("changed"), "{refused}");
    assert_eq!(member_note(cx, &t, "kind-beta").as_deref(), Some("Changed"));
    // Its watch state is not looked up by name, which may be another server's now.
    assert_eq!(
        t.label(cx, "set-member-watch-kind-beta").as_deref(),
        Some(format!("kind-beta: {}", crate::ui::set_watch::MEMBER_CHANGED).as_str())
    );
}

// covers UP-40, UP-45: a set row's log tab reconnects on its member's connection, pinned as before,
// and is refused once that member has another user or certificate authority at the same URL.
#[gpui_kit::test]
async fn a_row_tab_reconnects_only_on_its_members_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    let request = crate::ui::log_view::LogRequest {
        cluster: "kind-beta".into(),
        subject: flint_core::LogSubject::Pod(flint_core::LogTarget {
            namespace: "default".into(),
            pod: "web".into(),
            container: None,
        }),
        previous: false,
    };
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_logs(request, true, window, cx))
    })
    .unwrap();
    let tabs = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids())
    };
    let id = tabs(cx)[0];
    let restart = |cx: &mut TestAppContext| {
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.restart_tab(id, window, cx))
        })
        .unwrap();
    };
    restart(cx);
    let waiting = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        waiting.read(cx).dock.read(cx).tab_count() == 2
    })
    .await;
    t.workspace.read_with(cx, |ws, cx| {
        let new = ws.dock.read(cx).tab_ids()[1];
        assert!(ws.sets.tab_pin(new).is_some(), "it keeps the row's pin");
    });

    t.model.update(cx, |model, _| {
        let mut clusters = model.clusters.iter_mut();
        let beta = clusters.find(|c| c.info.name == "kind-beta").unwrap();
        beta.fingerprint = beta.fingerprint.map(|f| f.wrapping_add(1));
    });
    restart(cx);
    let waiting = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        waiting.read(cx).action_error().is_some()
    })
    .await;
    assert_eq!(tabs(cx).len(), 2, "nothing more opened");
}

#[gpui_kit::test]
async fn a_row_tab_does_not_restart_once_its_context_moved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    let (workspace, window) = (t.workspace.clone(), t.window);
    let request = crate::ui::log_view::LogRequest {
        cluster: "kind-beta".into(),
        subject: flint_core::LogSubject::Pod(flint_core::LogTarget {
            namespace: "default".into(),
            pod: "web".into(),
            container: None,
        }),
        previous: false,
    };
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_logs(request, true, window, cx))
    })
    .unwrap();
    let (id, core) = t.workspace.read_with(cx, |ws, cx| {
        let id = ws.dock.read(cx).tab_ids()[0];
        assert!(ws.sets.tab_pin(id).is_some(), "the tab keeps the row's pin");
        (id, ws.core(cx).clone())
    });

    std::fs::write(
        dir.path().join("kubeconfig"),
        kubeconfig_yaml(&[
            ("kind-alpha", "https://127.0.0.1:1"),
            ("kind-beta", "https://replacement.invalid"),
        ]),
    )
    .unwrap();
    core.reload_kubeconfig().await.unwrap();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.restart_tab(id, window, cx))
    })
    .unwrap();
    let waiting = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        waiting.read(cx).action_error().is_some()
    })
    .await;
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.dock.read(cx).tab_ids(), vec![id], "nothing restarted");
        // The sweep or the restart's own check may say it first.
        let why = ws.action_error().unwrap();
        assert!(
            why.contains("changed") || why.contains("another server"),
            "{why}"
        );
    });
}

#[gpui_kit::test]
async fn a_selected_row_comes_back_in_front_of_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    t.workspace.update(cx, |ws, _| ws.list_in_front = true);
    select_row(cx, &t, "kind-beta");
    cx.run_until_parked();
    assert!(
        t.workspace.read_with(cx, |ws, _| !ws.list_in_front),
        "a repeated click reopens it"
    );

    t.workspace.update(cx, |ws, _| ws.list_in_front = true);
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        let list = workspace
            .read(cx)
            .sets
            .running
            .as_ref()
            .unwrap()
            .list
            .clone();
        let focus = list.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
    })
    .unwrap();
    t.dispatch(cx, "resource_list::OpenSelectedRow", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(
        t.workspace.read_with(cx, |ws, _| !ws.list_in_front),
        "Enter reopens it"
    );
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
}

// A set has a header like a cluster's: the set and its kind, and the controls in their places,
// off because each belongs to one cluster (#763).
#[gpui_kit::test]
async fn a_set_has_a_header_with_its_watch_controls_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    open_both(cx, &t).await;
    t.wait_for_element(cx, ("crumb", 1usize)).await;
    assert_eq!(t.label(cx, ("crumb", 1usize)).as_deref(), Some("Pods"));
    for id in ["keep-watching", "watch-mode"] {
        assert_eq!(t.find(cx, id).unwrap().disabled(), Some(true), "{id}");
    }
    // The namespace filter is the set's own.
    let filter = t.find(cx, "namespace-filter-button").unwrap();
    assert_ne!(filter.disabled(), Some(true));
}

// Changing kinds in a set swaps the kind in the same list: the filter text, the grouping and the
// cluster chips stay, and the old kind's selection does not (#763). A row's detail names its kind,
// not the list's title.
#[gpui_kit::test]
async fn changing_the_kind_of_a_set_keeps_the_list_and_its_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    assert_eq!(
        t.workspace
            .read_with(cx, |ws, cx| ws.detail_view().map(|d| d
                .read(cx)
                .object()
                .kind_label
                .clone())),
        Some("Pods".to_owned())
    );
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().list.clone());
    list.update(cx, |list, cx| {
        list.set_group_by_cluster(true, cx);
        list.toggle_cluster_filter("kind-beta", cx);
    });
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            assert!(ws.show_kind_in_set(&deployments_entry(), window, cx));
        })
    })
    .unwrap();
    cx.run_until_parked();
    let same = t.workspace.read_with(cx, |ws, _| {
        ws.sets.running.as_ref().unwrap().list.entity_id() == list.entity_id()
    });
    assert!(same, "the list is the one the set opened with");
    list.read_with(cx, |list, _| {
        assert!(list.query.group_by_cluster);
        assert_eq!(list.query.clusters, ["kind-beta"]);
        assert!(list.label.starts_with("Deployments"), "{}", list.label);
        assert!(list.selected().is_none());
    });
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.detail_view().is_none())
    );
}

#[gpui_kit::test]
async fn cmd_f_reaches_the_combined_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    open_both(cx, &t).await;
    t.focus_workspace(cx);
    assert!(
        t.available(cx).contains(&"resource_list::FocusFilter"),
        "offered with only a combined list open"
    );
    t.press_key_of(cx, "resource_list::FocusFilter");
    let (workspace, window) = (t.workspace.clone(), t.window);
    let focused = cx
        .update_window(window, |_, window, cx| {
            let ws = workspace.read(cx);
            let list = ws.sets.running.as_ref().unwrap().list.read(cx);
            list.filter_handle(cx).is_focused(window)
        })
        .unwrap();
    assert!(focused, "focus is in the combined list's filter");
}

#[test]
fn a_member_is_refused_unless_it_is_the_pinned_confirmed_cluster() {
    let pin = ClusterPin::new("prod", "https://a.example");
    let summary = |server: &str, confirmed: bool| ClusterSummary {
        info: flint_core::kubeconfig::ContextInfo {
            name: "prod".into(),
            cluster: None,
            user: None,
            namespace: None,
            server: Some(server.into()),
            proxy_url: None,
            proxy_source: None,
            source: "kubeconfig".into(),
        },
        state: ConnectionState::Disconnected,
        generation: 1,
        definition: 1,
        endpoint: 1,
        fingerprint: Some(1),
        write_epoch: 0,
        confirmed,
        provisional: !confirmed,
        paused: false,
    };
    let report = |paused, status| MemberReport {
        cluster: "prod".into(),
        status,
        paused,
    };
    let current = summary("https://a.example", true);
    assert_eq!(member_refusal(&pin, Some(&current), None, "prod"), None);
    let live = report(false, MemberStatus::Live);
    assert_eq!(
        member_refusal(&pin, Some(&current), Some(&live), "prod"),
        None
    );
    // Unchanged while a file is unreadable: it keeps reading, and only its writes are paused.
    let writes_paused = ClusterSummary {
        provisional: true,
        ..current.clone()
    };
    assert_eq!(
        member_refusal(&pin, Some(&writes_paused), Some(&live), "prod"),
        None
    );
    // The summary says so before the next member report does.
    let paused = ClusterSummary {
        provisional: true,
        paused: true,
        ..current.clone()
    };
    let why = member_refusal(&pin, Some(&paused), None, "prod").unwrap();
    assert!(why.contains("paused"), "{why}");
    for (summary, report, says) in [
        (None, None, "no longer"),
        (
            Some(summary("https://a.example", false)),
            None,
            "provisional",
        ),
        (
            Some(summary("https://b.example", true)),
            None,
            "another server",
        ),
        (
            Some(current.clone()),
            Some(report(true, MemberStatus::Live)),
            "paused",
        ),
        (
            Some(current.clone()),
            Some(report(
                false,
                MemberStatus::SignInNeeded {
                    reason: SafeErrorText::reduced("expired"),
                },
            )),
            "sign-in",
        ),
    ] {
        let why = member_refusal(&pin, summary.as_ref(), report.as_ref(), "prod").unwrap();
        assert!(why.contains(says), "{why}");
    }
}

/// Saves `kind-alpha` and `kind-beta` as the set `both`.
async fn save_both(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, t, "kind-alpha");
    pick(cx, t, "kind-beta");
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
}

fn saved_names(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.workspace.read_with(cx, |ws, _| {
        ws.sets.saved.iter().map(|s| s.name.clone()).collect()
    })
}

#[gpui_kit::test]
async fn a_saved_set_is_renamed_and_its_open_view_follows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    save_both(cx, &t).await;
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    t.dispatch(
        cx,
        "cluster_sets::RenameClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    cx.run_until_parked();
    t.press(
        cx,
        if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        },
    );
    t.type_text(cx, "pair");
    t.click(cx, "ok");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .sets
            .saved
            .iter()
            .any(|s| s.name == "pair")
    })
    .await;
    assert_eq!(saved_names(cx, &t), ["pair"]);
    assert!(t.settings_toml().contains("pair"));
    let (label, title) = t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        (run.label.clone(), run.list.read(cx).label.clone())
    });
    assert_eq!((label.as_str(), title.as_str()), ("pair", "Pods · pair"));
}

#[gpui_kit::test]
async fn a_set_rollout_closes_the_old_revision_unless_it_has_an_edit(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{entry, replicasets};

    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    for cluster in ["kind-alpha", "kind-beta"] {
        connect(cx, &t, cluster);
        let mut sections = standard_sections();
        sections[0].entries.push(entry(
            "apps",
            "replicasets",
            "ReplicaSet",
            "Replica Sets",
            true,
        ));
        t.feed(
            cx,
            Event::DiscoveryChanged {
                cluster: cluster.into(),
                generation: CURRENT_GENERATION,
                discovery: Some(Arc::new(discovery(sections))),
                error: None,
            },
        );
    }
    open_both(cx, &t).await;
    let feed = |cx: &mut TestAppContext, count, version| {
        let mut snapshot = replicasets(&[("web", count)], version);
        Arc::make_mut(&mut snapshot).cluster = "kind-beta".into();
        cx.update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| {
                ws.feed_set_rows_for_test(vec![snapshot], window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
    };
    cx.update_window(t.window, |_, window, cx| {
        window.activate_window();
        t.workspace.update(cx, |ws, cx| {
            ws.show_set_kind(
                flint_core::KindId::new("apps", "replicasets"),
                "Replica Sets".into(),
                window,
                cx,
            );
        })
    })
    .unwrap();
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().list.clone());
    feed(cx, 1, 1);
    select_row(cx, &t, "kind-beta");
    cx.run_until_parked();
    assert!(t.detail(cx).is_some());
    feed(cx, 0, 2);
    assert!(t.detail(cx).is_none());
    assert!(list.read_with(cx, |list, _| list.selected().is_none()));

    feed(cx, 1, 3);
    select_row(cx, &t, "kind-beta");
    cx.run_until_parked();
    let detail = t.detail(cx).unwrap();
    type_edit(cx, &t, &detail, "demo", "web");
    assert!(has_edit(cx, &detail));
    feed(cx, 0, 4);
    assert_eq!(t.detail(cx).unwrap().entity_id(), detail.entity_id());
    assert!(has_edit(cx, &detail));
    assert!(list.read_with(cx, |list, _| list.selected_object().is_some()));
    assert!(!t.has_dialog(cx));
}

/// Both clusters as a set with `kind-beta`'s `web` open and an edit typed.
pub(super) async fn editing_a_row(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (
    TestWorkspace,
    gpui_kit::Entity<crate::ui::detail::DetailView>,
) {
    let t = open_quiet_workspace(cx, dir).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    select_row(cx, &t, "kind-beta");
    cx.run_until_parked();
    let detail = t.detail(cx).expect("the row's detail");
    type_edit(cx, &t, &detail, "default", "web");
    assert!(has_edit(cx, &detail));
    (t, detail)
}

// An edit typed while a set is being admitted survives the set opening.
#[gpui_kit::test]
async fn an_edit_typed_during_admission_is_kept(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, detail) = editing_a_row(cx, dir.path()).await;
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let members = ws.sets.running.as_ref().unwrap().members.clone();
            ws.sets.opening = Some(PendingOpen {
                token: 99,
                pins: Vec::new(),
                set_id: None,
            });
            let opened = OpenedSet {
                members,
                left_out: Vec::new(),
            };
            ws.finish_open(99, None, Ok(opened), window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(t.detail(cx).as_ref(), Some(&detail), "the same pane");
    assert!(has_edit(cx, &detail));
}

// Reopening the edited row after its label changed, or once it needs a sign-in, keeps the pane.
#[gpui_kit::test]
async fn reopening_the_edited_row_keeps_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, detail) = editing_a_row(cx, dir.path()).await;
    t.workspace.update(cx, |ws, cx| {
        let list = ws.sets.running.as_ref().unwrap().list.clone();
        list.update(cx, |list, _| list.label = "Pods · renamed".into());
    });
    cx.run_until_parked();
    let (workspace, window) = (t.workspace.clone(), t.window);
    let reopen = |cx: &mut TestAppContext| {
        let workspace = workspace.clone();
        cx.update_window(window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                let list = ws.sets.running.as_ref().unwrap().list.clone();
                let id = list.read(cx).selected().cloned().expect("the row");
                ws.on_combined_event(&list, &CombinedListEvent::Reopened(id), window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
    };
    reopen(cx);
    assert_eq!(t.detail(cx).as_ref(), Some(&detail), "after a rename");
    assert!(!t.has_dialog(cx), "the same object: nothing to ask");

    let report = MemberReport {
        cluster: "kind-beta".into(),
        status: MemberStatus::SignInNeeded {
            reason: SafeErrorText::reduced("expired"),
        },
        paused: false,
    };
    t.workspace.update(cx, |ws, cx| {
        ws.set_member_reports(vec![report], cx);
    });
    cx.run_until_parked();
    reopen(cx);
    assert_eq!(t.detail(cx).as_ref(), Some(&detail), "needing a sign-in");
    assert!(has_edit(cx, &detail));
}

// Discard replays a saved set with its original members: the moved one is still marked.
#[gpui_kit::test]
async fn discarding_keeps_the_left_out_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let detail = t.detail(cx).expect("the row's detail");
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    type_edit(cx, t, &detail, "demo", "web");
    let (moved_to, _connections) = counting_listener();
    let contexts = [
        ("kind-alpha", &*row.alpha_url),
        ("kind-beta", &*row.beta_url),
        ("kind-gamma", &*moved_to),
    ];
    std::fs::write(dir.path().join("kubeconfig"), kubeconfig_yaml(&contexts)).unwrap();
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.reload_kubeconfig().await.unwrap();
    cx.run_until_parked();
    let pins = vec![
        ClusterPin::new("kind-alpha".to_owned(), row.alpha_url.clone()),
        ClusterPin::new("kind-beta".to_owned(), row.beta_url.clone()),
        ClusterPin::new("kind-gamma".to_owned(), "https://old.invalid".to_owned()),
    ];
    t.workspace.update(cx, |ws, _| {
        ws.sets.saved = vec![ClusterSet::new("three", pins).unwrap()];
    });
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "three" }),
    )
    .unwrap();
    asked(cx, t).await;
    t.click(cx, "ok");
    // The set it replaces was never saved: that asks as well.
    asked_about_unsaved_set(cx, t).await;
    t.click(cx, "alternative");
    answered(cx, t).await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .sets
            .running
            .as_ref()
            .is_some_and(|run| run.set_id.is_some())
    })
    .await;
    let left_out = t.workspace.read_with(cx, |ws, _| {
        ws.sets.running.as_ref().unwrap().left_out.clone()
    });
    let left_out: Vec<&str> = left_out.iter().map(|m| m.context.as_str()).collect();
    assert_eq!(left_out, ["kind-gamma"]);
}

#[test]
fn a_rename_refuses_another_sets_name_but_keeps_its_own() {
    let pins = || {
        vec![
            ClusterPin::new("a".to_owned(), "https://a.example".to_owned()),
            ClusterPin::new("b".to_owned(), "https://b.example".to_owned()),
        ]
    };
    let saved = [
        ClusterSet::new("prod-eu", pins()).unwrap(),
        ClusterSet::new("staging", pins()).unwrap(),
    ];
    let id = saved[0].id.clone();
    assert_eq!(rename_problem(&saved, &id, "PROD_EU"), None);
    assert_eq!(rename_problem(&saved, &id, "other"), None);
    assert!(rename_problem(&saved, &id, "Staging").is_some());
    assert!(rename_problem(&saved, &id, "   ").is_some());
}

fn server_of(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> String {
    t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary(cluster, cx).unwrap();
        summary.info.server.clone().unwrap()
    })
}

#[gpui_kit::test]
async fn deleting_the_open_set_closes_it_and_stops_the_core(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    save_both(cx, &t).await;
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    let id = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.saved[0].id.clone());
    let window = t.window;
    let workspace = t.workspace.clone();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.delete_set(id, super::Confirmed::none(), window, cx)
        })
    })
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.is_open()
    })
    .await;
    let core = t
        .workspace
        .read_with(cx, |ws, cx| ws.model.read(cx).core().clone());
    let members = core.running_set().await;
    assert!(members.is_empty(), "the core runs nothing: {members:?}");
}

#[gpui_kit::test]
async fn deleting_a_set_stops_its_open_on_the_way(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    save_both(cx, &t).await;
    let id = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.saved[0].id.clone());
    let window = t.window;
    let workspace = t.workspace.clone();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let set = ws.sets.saved[0].clone();
            let saved = super::SavedOpening {
                name: set.name,
                id: set.id,
            };
            ws.open_set(set.members, Some(saved), window, cx);
            assert!(ws.sets.opening.is_some(), "still on its way");
            ws.close_deleted_set(&id, &super::Confirmed::none(), window, cx);
            assert!(ws.sets.opening.is_none(), "no longer wanted");
        })
    })
    .unwrap();
    let core = t
        .workspace
        .read_with(cx, |ws, cx| ws.model.read(cx).core().clone());
    // The core answers on its own thread, and only that answer can stop what it admitted.
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        cx.run_until_parked();
        let members = core.running_set().await;
        if members.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the core runs nothing: {members:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(t.workspace.read_with(cx, |ws, _| !ws.sets.is_open()));
}

// Chosen on one server, the context moves: neither saving nor opening pins the new server.
#[gpui_kit::test]
async fn a_choice_stays_on_the_server_it_was_made_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    let alpha = server_of(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-beta");
    let held = t.workspace.read_with(cx, |ws, _| ws.sets.picked.clone());
    assert_eq!(held[0], ClusterPin::new("kind-alpha", alpha));

    // The choice as it would stand had the context moved since it was made.
    t.workspace.update(cx, |ws, _| {
        ws.sets.picked[1].server = "https://chosen-before.invalid".to_owned();
    });
    let pinned = t.workspace.read_with(cx, |ws, cx| ws.picked_pins(cx));
    assert_eq!(pinned[1].server, "https://chosen-before.invalid");

    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "moved" }),
    )
    .unwrap();
    cx.run_until_parked();
    let (saved, error) = t.workspace.read_with(cx, |ws, _| {
        (ws.sets.saved.is_empty(), ws.sets.error.clone())
    });
    assert!(saved, "nothing is saved");
    let error = error.expect("says why");
    assert!(error.contains("another server"), "{error}");

    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    wait_until_answered(cx, &t).await;
    let (open, error) = t
        .workspace
        .read_with(cx, |ws, _| (ws.sets.is_open(), ws.sets.error.clone()));
    assert!(!open, "one member left is too few");
    assert!(error.expect("says why").contains("kind-beta"));
    assert!(!t.server_was_contacted(), "nothing started");
}

#[gpui_kit::test]
async fn deleting_a_set_waits_for_the_confirmation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    save_both(cx, &t).await;
    t.dispatch(
        cx,
        "cluster_sets::DeleteClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    let shown = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            confirm::shown(window, cx)
        })
        .unwrap()
        .expect("the confirmation");
    assert_eq!(shown.title, "Delete both?");
    assert_eq!(saved_names(cx, &t), ["both"], "nothing is deleted yet");
    assert!(t.settings_toml().contains("both"));
    t.click(cx, "ok");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    assert!(!t.settings_toml().contains("both"));
}

/// A listener that counts the connections made to it.
fn counting_listener() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        for _ in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    (url, connections)
}

#[gpui_kit::test]
async fn a_repointed_member_is_left_out_and_never_contacted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (alpha, beta) = (LocalApi::start(&[]), LocalApi::start(&[]));
    let (moved_to, connections) = counting_listener();
    let urls = (alpha.url.clone(), beta.url.clone(), moved_to);
    let t = open_workspace_with(cx, dir.path(), move |dir, _| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", &*urls.0),
            ("kind-beta", &*urls.1),
            ("kind-gamma", &*urls.2),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    let pins = vec![
        ClusterPin::new("kind-alpha".to_owned(), alpha.url.clone()),
        ClusterPin::new("kind-beta".to_owned(), beta.url.clone()),
        ClusterPin::new("kind-gamma".to_owned(), "https://old.invalid".to_owned()),
    ];
    t.workspace.update(cx, |ws, _| {
        ws.sets.saved = vec![ClusterSet::new("three", pins).unwrap()];
    });
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "three" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    cx.run_until_parked();
    let (members, refused) = t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        let members: Vec<String> = run.members.iter().map(|m| m.context().to_owned()).collect();
        (members, ws.session_member("kind-gamma", cx))
    });
    assert_eq!(members, ["kind-alpha", "kind-beta"]);
    assert!(
        matches!(refused, Ok(None)),
        "it is no member to act through"
    );
    let label = t.label(cx, "set-member-kind-gamma").unwrap();
    assert!(label.ends_with("Changed, left out"), "{label}");
    assert_eq!(connections.load(Ordering::SeqCst), 0, "never contacted");
}

#[gpui_kit::test]
async fn a_set_left_with_one_member_does_not_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    let alpha = t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary("kind-alpha", cx).unwrap();
        summary.info.server.clone().unwrap()
    });
    let pins = vec![
        ClusterPin::new("kind-alpha".to_owned(), alpha),
        ClusterPin::new("kind-beta".to_owned(), "https://old.invalid".to_owned()),
    ];
    t.workspace.update(cx, |ws, _| {
        ws.sets.saved = vec![ClusterSet::new("pair", pins).unwrap()];
    });
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "pair" }),
    )
    .unwrap();
    wait_until_answered(cx, &t).await;
    let (open, error) = t
        .workspace
        .read_with(cx, |ws, _| (ws.sets.is_open(), ws.sets.error.clone()));
    assert!(!open);
    let error = error.expect("says why");
    assert!(
        error.contains("kind-beta") && error.contains("too few"),
        "{error}"
    );
    assert!(!t.server_was_contacted(), "nothing started");
}

/// Waits for the core's answer to the open on its way, which arrives from its own thread.
async fn wait_until_answered(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.opening.is_none()
    })
    .await;
    cx.run_until_parked();
}

/// A saved set whose last member, `kind-gamma`, is defined in a file after one that can break.
struct SavedSet {
    t: TestWorkspace,
    _apis: (LocalApi, LocalApi),
    middle: std::path::PathBuf,
    last: std::path::PathBuf,
    gamma_url: String,
    gamma_connections: Arc<AtomicUsize>,
    settings: String,
}

const SPARE: (&str, &str) = ("kind-spare", "http://127.0.0.1:1");

/// Saves `members` as the set `saved`, over three kubeconfig files.
async fn saved_set(cx: &mut TestAppContext, dir: &std::path::Path, members: &[&str]) -> SavedSet {
    let (alpha, beta) = (LocalApi::start(&[]), LocalApi::start(&[]));
    let (gamma_url, gamma_connections) = counting_listener();
    let (first, middle, last) = (
        dir.join("kubeconfig-a"),
        dir.join("kubeconfig-b"),
        dir.join("kubeconfig-c"),
    );
    let files = vec![first.clone(), middle.clone(), last.clone()];
    let contexts = [("kind-alpha", &*alpha.url), ("kind-beta", &*beta.url)];
    std::fs::write(&first, kubeconfig_yaml(&contexts)).unwrap();
    std::fs::write(&middle, kubeconfig_yaml(&[SPARE])).unwrap();
    std::fs::write(&last, kubeconfig_yaml(&[("kind-gamma", &gamma_url)])).unwrap();
    let t = open_workspace_with(cx, dir, move |_, _| files).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.to_owned())));
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for member in members {
        pick(cx, &t, member);
    }
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "saved" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    let settings = t.settings_toml();
    SavedSet {
        t,
        _apis: (alpha, beta),
        middle,
        last,
        gamma_url,
        gamma_connections,
        settings,
    }
}

impl SavedSet {
    async fn reload(&self, cx: &mut TestAppContext) {
        let core = self.t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
        core.reload_kubeconfig().await.ok();
        cx.run_until_parked();
    }

    fn open(&self, cx: &mut TestAppContext) {
        self.t
            .dispatch(
                cx,
                "cluster_sets::OpenClusterSet",
                json!({ "name": "saved" }),
            )
            .unwrap();
    }

    fn members(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.t.workspace.read_with(cx, |ws, _| {
            let run = ws.sets.running.as_ref().unwrap();
            run.members.iter().map(|m| m.context().to_owned()).collect()
        })
    }

    fn break_middle_file(&self) {
        std::fs::write(&self.middle, "clusters: [").unwrap();
    }

    /// Opens the set and checks it runs without `kind-gamma`, shown as `says`, which it never
    /// contacted, and that the saved list did not change.
    async fn opens_without_gamma(&self, cx: &mut TestAppContext, says: &str) {
        self.open(cx);
        self.t.wait_for_element(cx, "cluster-set-view").await;
        cx.run_until_parked();
        assert_eq!(self.members(cx), ["kind-alpha", "kind-beta"]);
        let label = self.t.label(cx, "set-member-kind-gamma").unwrap();
        assert_eq!(label, format!("kind-gamma: {says}, left out"));
        let acts = self
            .t
            .workspace
            .read_with(cx, |ws, cx| ws.session_member("kind-gamma", cx));
        assert!(matches!(acts, Ok(None)), "it is no member to act through");
        assert_eq!(self.gamma_connections.load(Ordering::SeqCst), 0);
        assert_eq!(self.t.settings_toml(), self.settings, "the list is kept");
    }
}

const THREE: [&str; 3] = ["kind-alpha", "kind-beta", "kind-gamma"];

#[gpui_kit::test]
async fn a_removed_member_is_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    std::fs::write(&set.last, kubeconfig_yaml(&[SPARE])).unwrap();
    set.reload(cx).await;
    set.opens_without_gamma(cx, "Removed").await;
}

#[gpui_kit::test]
async fn a_provisional_member_is_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    set.break_middle_file();
    set.reload(cx).await;
    let (provisional, paused) = set.t.workspace.read_with(cx, |ws, cx| {
        let gamma = ws.cluster_summary("kind-gamma", cx).unwrap();
        (gamma.provisional, gamma.paused)
    });
    assert!(provisional && !paused, "unchanged behind a broken file");
    set.opens_without_gamma(cx, "Provisional").await;
}

#[gpui_kit::test]
async fn a_paused_member_is_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    let (elsewhere, elsewhere_connections) = counting_listener();
    set.break_middle_file();
    std::fs::write(&set.last, kubeconfig_yaml(&[("kind-gamma", &elsewhere)])).unwrap();
    set.reload(cx).await;
    let paused = set.t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-gamma", cx).unwrap().paused
    });
    assert!(paused, "its definition differs behind a broken file");
    set.opens_without_gamma(cx, "Paused").await;
    assert_eq!(elsewhere_connections.load(Ordering::SeqCst), 0);
}

impl SavedSet {
    fn shown_clusters(&self, cx: &mut TestAppContext) -> Vec<ClusterSummary> {
        self.t
            .workspace
            .read_with(cx, |ws, cx| ws.model.read(cx).clusters.clone())
    }

    /// Puts the workspace's view of the clusters back to `shown`, while the core has moved on.
    fn show_stale_clusters(&self, cx: &mut TestAppContext, shown: Vec<ClusterSummary>) {
        self.t.workspace.update(cx, |ws, cx| {
            ws.model.update(cx, |model, _| model.clusters = shown);
        });
    }
}

#[gpui_kit::test]
async fn a_member_turning_provisional_after_the_view_looked_is_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    let before = set.shown_clusters(cx);
    set.break_middle_file();
    set.reload(cx).await;
    set.show_stale_clusters(cx, before);
    set.opens_without_gamma(cx, "Provisional").await;
}

#[gpui_kit::test]
async fn a_member_back_after_the_view_looked_joins(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    std::fs::write(&set.last, kubeconfig_yaml(&[SPARE])).unwrap();
    set.reload(cx).await;
    let without_gamma = set.shown_clusters(cx);
    let back = kubeconfig_yaml(&[("kind-gamma", &set.gamma_url)]);
    std::fs::write(&set.last, back).unwrap();
    set.reload(cx).await;
    set.show_stale_clusters(cx, without_gamma);
    set.open(cx);
    set.t.wait_for_element(cx, "cluster-set-view").await;
    cx.run_until_parked();
    assert_eq!(set.members(cx), THREE);
}

#[gpui_kit::test]
async fn in_the_sidebar_space_chooses_a_cluster_and_enter_does_not_connect(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    let focus_rows = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            let rows = t.workspace.read(cx).sidebar_focus_for_test();
            window.focus(&rows, cx);
        })
        .unwrap();
    };
    let picked = |cx: &mut TestAppContext| t.workspace.read_with(cx, |ws, _| ws.sets.picked.len());
    // Every pick bumps the navigation epoch before it asks for the cluster, so it is the
    // synchronous sign of an activation request.
    let epoch = |cx: &mut TestAppContext| t.model.read_with(cx, |model, _| model.navigation_epoch);
    focus_rows(cx);
    // Outside choosing, Space does nothing, and the menu and palette do not offer it.
    t.press(cx, "space");
    assert_eq!(picked(cx), 0);
    assert!(
        t.dispatch(cx, "sidebar::ToggleSelectedClusterInChoice", Value::Null)
            .is_err()
    );

    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    focus_rows(cx);
    let before = epoch(cx);
    t.press(cx, "space");
    assert_eq!(picked(cx), 1);
    t.press(cx, "down");
    t.press(cx, "space");
    assert_eq!(picked(cx), 2);
    // Enter while choosing asks for no cluster and leaves the choice as it was; it is not
    // offered either.
    t.press(cx, "enter");
    assert_eq!(epoch(cx), before, "Enter requested no activation");
    assert_eq!(picked(cx), 2);
    assert!(
        t.dispatch(cx, "sidebar::ActivateSelectedCluster", Value::Null)
            .is_err()
    );
    assert_eq!(epoch(cx), before);
    t.press(cx, "space");
    assert_eq!(picked(cx), 1);
}

// A refused Space shows as a notice, as a refused click does, whatever the sidebar's width.
#[gpui_kit::test]
async fn in_the_sidebar_a_refused_space_shows_a_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    t.workspace.update(cx, |ws, cx| {
        ws.sets.picked = (0..32)
            .map(|n| ClusterPin::new(format!("other-{n}"), format!("https://other-{n}.example")))
            .collect();
        cx.notify();
    });
    cx.update_window(t.window, |_, window, cx| {
        let rows = t.workspace.read(cx).sidebar_focus_for_test();
        window.focus(&rows, cx);
    })
    .unwrap();
    t.press(cx, "space");
    let (notice, error, picked) = t.workspace.read_with(cx, |ws, _| {
        (
            ws.action_error().map(str::to_owned),
            ws.sets.error.clone(),
            ws.sets.picked.len(),
        )
    });
    assert!(
        notice.is_some_and(|n| n.contains("at most 32")),
        "the refusal is a notice"
    );
    assert_eq!(error, None);
    assert_eq!(picked, 32);
}

#[gpui_kit::test]
async fn sidebar_marks_and_counts_current_set_members(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, workspace, _) = open_sidebar_workspace(cx, dir.path()).await;
    workspace.update(cx, |ws, cx| {
        let members = SIDEBAR_CONTEXTS[..2]
            .iter()
            .map(|&(name, server)| ClusterPin::new(name, server))
            .collect();
        ws.sets
            .saved
            .push(ClusterSet::new("saved", members).unwrap());
        assert!(sidebar_set_members(ws.sets.running.as_ref()).is_none());
        cx.notify();
    });
    let assert_sidebar = |cx: &mut TestAppContext, alpha, beta, count| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.try_find("cluster-set-mark-kind-alpha").is_some(),
                alpha
            );
            assert_eq!(
                window.try_find("cluster-set-mark-kind-beta").is_some(),
                beta
            );
            assert!(window.try_find("cluster-set-mark-kind-gamma").is_none());
            assert_eq!(window.find("open-set-saved").label(), Some(count));
        })
        .unwrap();
    };
    assert_sidebar(cx, false, false, "saved (2)");
    cx.update_window(window, |_, window, cx| window.click("open-set-saved", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("cluster-set-view").is_some()
    })
    .await;
    assert_sidebar(cx, true, true, "saved (2)");

    workspace.update(cx, |ws, cx| {
        ws.discard_member("kind-beta", "kind-beta changed".into(), cx);
        assert_eq!(
            sidebar_set_members(ws.sets.running.as_ref()).unwrap(),
            ["kind-alpha"]
        );
    });
    assert_sidebar(cx, true, false, "saved (1)");

    cx.update_window(window, |_, window, cx| {
        window.click("close-cluster-set", cx);
        workspace.update(cx, |ws, cx| {
            ws.sets.picking = true;
            ws.sets.picked = ws.sets.saved[0].members.clone();
            cx.notify();
        });
        window.render_frame(cx);
        window.click("open-picked-clusters", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("open-unsaved-set")
            .is_some_and(|entry| entry.label() == Some("Open set (2)"))
    })
    .await;
}

#[gpui_kit::test]
async fn an_unsaved_set_is_titled_by_the_members_admitted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    set.t.workspace.update(cx, |ws, _| {
        ws.sets.picked = ws.sets.saved[0].members.clone();
    });
    std::fs::write(&set.last, kubeconfig_yaml(&[SPARE])).unwrap();
    set.reload(cx).await;
    set.t
        .dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    set.t.wait_for_element(cx, "cluster-set-view").await;
    let label = set
        .t
        .workspace
        .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().label.clone());
    assert_eq!(label, "2 clusters");
}

#[gpui_kit::test]
async fn a_refused_open_stops_the_open_it_replaced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let window = set.t.window;
    let workspace = set.t.workspace.clone();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let saved = ws.sets.saved[0].clone();
            let mut stale = saved.members.clone();
            stale[1] = ClusterPin::new("kind-beta".to_owned(), "https://old.invalid".to_owned());
            ws.open_set(saved.members, None, window, cx);
            ws.open_set(stale, None, window, cx);
        })
    })
    .unwrap();
    let core = set.t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        cx.run_until_parked();
        let settled = set
            .t
            .workspace
            .read_with(cx, |ws, _| ws.sets.opening.is_none());
        if settled && core.running_set().await.is_empty() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the core kept a set");
        cx.background_executor
            .timer(std::time::Duration::from_millis(10))
            .await;
    }
    let (open, error) = set
        .t
        .workspace
        .read_with(cx, |ws, _| (ws.sets.is_open(), ws.sets.error.clone()));
    assert!(!open, "no view is left over a set nobody asked for");
    assert!(error.expect("says why").contains("too few"));
}

#[gpui_kit::test]
async fn too_few_current_members_refuse_the_set_and_name_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &["kind-alpha", "kind-gamma"]).await;
    set.break_middle_file();
    set.reload(cx).await;
    set.open(cx);
    wait_until_answered(cx, &set.t).await;
    let (open, error) = set
        .t
        .workspace
        .read_with(cx, |ws, _| (ws.sets.is_open(), ws.sets.error.clone()));
    assert!(!open);
    let error = error.expect("says why");
    assert!(
        error.contains("kind-gamma (provisional)") && error.contains("too few"),
        "{error}"
    );
    assert_eq!(set.gamma_connections.load(Ordering::SeqCst), 0);
    assert_eq!(set.t.settings_toml(), set.settings);
}

#[gpui_kit::test]
async fn a_member_that_returns_is_back_the_next_time_the_set_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let set = saved_set(cx, dir.path(), &THREE).await;
    std::fs::write(&set.last, kubeconfig_yaml(&[SPARE])).unwrap();
    set.reload(cx).await;
    set.opens_without_gamma(cx, "Removed").await;
    set.t
        .dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    cx.run_until_parked();

    let back = kubeconfig_yaml(&[("kind-gamma", &set.gamma_url)]);
    std::fs::write(&set.last, back).unwrap();
    set.reload(cx).await;
    set.open(cx);
    set.t.wait_for_element(cx, "cluster-set-view").await;
    cx.run_until_parked();
    assert_eq!(set.members(cx), THREE);
    assert!(
        set.t.label(cx, "set-member-kind-gamma").is_none(),
        "no longer left out"
    );
    assert_eq!(set.t.settings_toml(), set.settings);
}

#[gpui_kit::test]
async fn a_cmd_click_chooses_and_a_plain_click_does_not(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| {
        let cmd = gpui_kit::Modifiers::secondary_key(cx);
        assert!(click_chooses(false, cmd, cx));
        assert!(click_chooses(true, gpui_kit::Modifiers::default(), cx));
        assert!(!click_chooses(false, gpui_kit::Modifiers::default(), cx));
    });
    pick(cx, &t, "kind-beta");
    let (picking, picked) = t
        .workspace
        .read_with(cx, |ws, _| (ws.sets.picking(), ws.sets.picked.clone()));
    assert!(picking, "the first choice starts choosing");
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].context, "kind-beta");
    assert!(!t.server_was_contacted(), "choosing connects to nothing");
}

#[gpui_kit::test]
async fn cmd_click_seeds_the_active_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, workspace, model) = open_sidebar_workspace(cx, dir.path()).await;
    model.update(cx, |model, cx| {
        model.feed(Event::ActiveChanged(Some("kind-beta".into())), cx)
    });
    let cmd_click = |cx: &mut TestAppContext, row| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click_with_modifiers(row, Modifiers::secondary_key(cx), cx);
        })
        .unwrap();
    };
    let toggle_picking = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.click("toggle-cluster-picking", cx)
        })
        .unwrap();
    };
    let picked = |cx: &mut TestAppContext| {
        workspace.read_with(cx, |ws, _| {
            assert!(ws.sets.picking());
            assert!(!ws.sets.is_open());
            ws.sets
                .picked
                .iter()
                .map(|pin| pin.context.clone())
                .collect::<Vec<_>>()
        })
    };

    cmd_click(cx, "cluster-kind-alpha");
    assert_eq!(picked(cx), ["kind-beta", "kind-alpha"]);
    cx.update_window(window, |_, window, _| {
        assert_ne!(window.find("open-picked-clusters").disabled(), Some(true));
    })
    .unwrap();

    toggle_picking(cx);
    cmd_click(cx, "cluster-kind-beta");
    assert_eq!(picked(cx), ["kind-beta"]);

    toggle_picking(cx);
    toggle_picking(cx);
    cmd_click(cx, "cluster-kind-alpha");
    assert_eq!(picked(cx), ["kind-alpha"]);

    toggle_picking(cx);
    model.update(cx, |model, cx| {
        let active = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        active.info.server = None;
        cx.notify();
    });
    cmd_click(cx, "cluster-kind-alpha");
    assert_eq!(picked(cx), ["kind-alpha"]);
}

#[test]
fn every_set_and_combined_action_is_bound() {
    use crate::ui::list::combined::CombinedResourceList;
    use crate::ui::registry::{Scope, tests::assert_binds_scope};
    assert_binds_scope(Scope::ClusterSets, Workspace::bind_set_actions);
    assert_binds_scope(Scope::CombinedList, CombinedResourceList::bind_actions);
}

/// Asks for a fleet restart of the open row, keeps every member its target list offers, and
/// waits for its one confirmation.
async fn offer_fleet_restart(cx: &mut TestAppContext, t: &TestWorkspace) -> confirm::DialogText {
    ask_fleet(cx, t, FleetChoice::RolloutRestart);
    keep_restart_targets(cx, t).await
}

/// Goes on from a restart's target list with the members chosen there, and waits for the plan to
/// be the only dialog left.
async fn keep_restart_targets(cx: &mut TestAppContext, t: &TestWorkspace) -> confirm::DialogText {
    wait_for_dialog(cx, t, "Restart web: choose the clusters").await;
    press_only_ok(cx, t).await;
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").len() == 1
            && confirm::shown(window, cx).is_some_and(|d| d.title.starts_with("Restart web on "))
    })
    .await;
    cx.update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .expect("the plan")
}

// covers UP-100: one confirmation names both members after a dry run on each, and the run
// restarts each once, reporting each.
#[gpui_kit::test]
async fn a_fleet_restart_runs_on_each_member_after_one_confirmation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let plan = offer_fleet_restart(cx, t).await;
    assert_eq!(plan.title, "Restart web on 2 of 2 clusters?");
    assert!(
        plan.text.contains("Runs on: kind-alpha, kind-beta"),
        "{}",
        plan.text
    );
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 1, "its dry run");
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
    assert_eq!(
        t.label(cx, ("fleet-result", 0usize)).as_deref(),
        Some("kind-alpha: rolled out")
    );
}

// covers #1404: a fleet restart's plan opens with no ring on a button, its footer says Enter
// cancels, and Enter does: no cluster is sent more than its dry run.
#[gpui_kit::test]
async fn enter_cancels_a_fleet_restarts_plan(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let plan = offer_fleet_restart(cx, t).await;
    assert_eq!(plan.title, "Restart web on 2 of 2 clusters?");
    for id in ["ok", "cancel"] {
        assert_ne!(t.find(cx, id).unwrap().focused(), Some(true), "{id}");
    }
    assert_eq!(
        t.label(cx, "confirm-enter-hint").as_deref(),
        Some("Enter cancels")
    );
    t.press(cx, "enter");
    t.wait_for_no_confirmation(cx).await;
    assert!(t.workspace.read_with(cx, |ws, _| ws.fleet_run.is_none()));
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 1, "its dry run");
}

/// The Deployment `web` on `cluster`, as a write there names it.
fn web_written(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
) -> crate::ui::write_notices::Written {
    let server = t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary(cluster, cx).unwrap();
        summary.info.server.clone()
    });
    let deployments = KindId::new("apps", "deployments");
    crate::ui::write_notices::Written {
        key: WriteKey::new(cluster, &deployments, Some("demo"), "web"),
        server,
    }
}

// covers #1416: a fleet write ends the follow of an earlier rollout of the same object, which
// would otherwise end on this change, and says nothing of it.
#[gpui_kit::test]
async fn a_fleet_write_stops_following_its_objects(cx: &mut TestAppContext) {
    use crate::ui::write_follow;
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let window = Some(t.window.window_id());
    for cluster in ["kind-alpha", "kind-beta"] {
        let written = web_written(cx, t, cluster);
        cx.update(|cx| write_follow::start(written, "Scaled web.".to_owned(), window, cx));
    }
    offer_fleet_restart(cx, t).await;
    assert!(cx.update(|cx| write_follow::is_following(cx)));
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert!(!cx.update(|cx| write_follow::is_following(cx)));
}

/// Keeps a failed rollout's notice for each member's `web`, runs a fleet restart with alpha
/// answering its writes with `alpha`, and returns how many notices are left once it ended.
async fn notices_after_a_fleet_restart(
    cx: &mut TestAppContext,
    alpha: &[u16],
    summary: &'static str,
) -> usize {
    use crate::ui::write_confirm::Tone;
    use crate::ui::write_notices;
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row_answering(cx, dir.path(), alpha).await;
    let t = &row.t;
    for cluster in ["kind-alpha", "kind-beta"] {
        let written = web_written(cx, t, cluster);
        let text = "Rollout failed.".to_owned();
        cx.update(|cx| write_notices::keep(&written, text, Tone::Failed, cx));
    }
    offer_fleet_restart(cx, t).await;
    t.click(cx, "ok");
    cx.wait_for(t.window, WAIT, move |window, cx| {
        window.render_frame(cx);
        window
            .try_find("fleet-summary")
            .and_then(|e| e.label().map(str::to_owned))
            .is_some_and(|said| said.starts_with(summary))
    })
    .await;
    cx.update(|cx| write_notices::kept(cx).len())
}

// covers #1416: a fleet run takes down the notice of each object it wrote.
#[gpui_kit::test]
async fn a_fleet_write_clears_its_objects_notices(cx: &mut TestAppContext) {
    let left = notices_after_a_fleet_restart(cx, &[], "2 of 2 changed.").await;
    assert_eq!(left, 0);
}

// covers #1416: a member whose write was refused, and one the run then never reached, keep theirs.
#[gpui_kit::test]
async fn a_failed_fleet_write_keeps_the_notices(cx: &mut TestAppContext) {
    // Alpha takes its dry run, then refuses the write.
    let left = notices_after_a_fleet_restart(cx, &[200, 403], "0 of 2 changed, 1 failed").await;
    assert_eq!(left, 2);
}

// covers #891: the plan closes when the run starts, so closing the results leaves no dialog.
#[gpui_kit::test]
async fn confirming_a_fleet_plan_leaves_only_the_results_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    // The results are the newest dialog; closing them must leave none, once any exit animation
    // has ended: a plan left underneath would stay. The closing plan's own "ok" can still be
    // drawn for a frame, so click once the results' is the only one.
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").len() == 1
    })
    .await;
    t.click(cx, "ok");
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").is_empty() && !confirm::any_open(window, cx)
    })
    .await;
}

/// Waits until the results are the only dialog with an OK, then closes them with it.
async fn close_fleet_results(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").len() == 1
    })
    .await;
    t.click(cx, "ok");
    // Its exit animation over too: no OK of it is left drawn.
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").is_empty() && !confirm::any_open(window, cx)
    })
    .await;
}

/// Waits until the fleet run's strip says something with `part` in it, and returns it all.
async fn wait_for_strip(cx: &mut TestAppContext, t: &TestWorkspace, part: &str) -> String {
    let part = part.to_owned();
    cx.wait_for(t.window, WAIT, move |window, cx| {
        window.render_frame(cx);
        window
            .try_find("fleet-run-status")
            .and_then(|e| e.label().map(str::to_owned))
            .is_some_and(|said| said.contains(&part))
    })
    .await;
    t.label(cx, "fleet-run-status").unwrap()
}

// covers UP-102: closing the results only hides them: the run goes on to the next member, the
// window's strip says how it ended, and Show Fleet Run Report opens the results again.
#[gpui_kit::test]
async fn closing_the_fleet_results_keeps_the_run_going(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    row.hold_alpha.store(false, Ordering::SeqCst);
    t.wait_for_label(
        cx,
        "fleet-run-status",
        "2 of 2 changed. Restart of deployments.apps web in namespace demo.",
    )
    .await;
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        2,
        "its dry run and write"
    );
    t.dispatch(cx, "cluster_sets::ShowFleetRun", Value::Null)
        .unwrap();
    // Once the hidden results' exit has ended: only the reopened ones are drawn.
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("fleet-summary").len() == 1
    })
    .await;
    assert_eq!(
        t.label(cx, "fleet-summary").as_deref(),
        Some("2 of 2 changed.")
    );
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::DismissFleetRun", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(t.label(cx, "fleet-run-status"), None);
}

// covers UP-102: a hidden run whose next member's connection changes stops before that member,
// and says why.
#[gpui_kit::test]
async fn a_changed_connection_stops_a_hidden_fleet_run(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    // Beta's connection is replaced while alpha's write is on its way.
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.write_epoch += 1;
        cx.notify();
    });
    row.hold_alpha.store(false, Ordering::SeqCst);
    // Alpha was written; its rollout was not awaited once the run stopped.
    let said = wait_for_strip(cx, t, "Stopped: ").await;
    assert_eq!(
        said,
        "1 of 2 changed, 1 rollout not awaited, 1 not tried. Stopped: the connection of kind-beta \
         changed. Restart of deployments.apps web in namespace demo."
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "beta had its dry run and no write"
    );
}

// covers UP-102: a stopped run's remaining member is reviewed and confirmed again before
// Continue runs on it.
#[gpui_kit::test]
async fn a_stopped_fleet_run_continues_with_the_rest_after_a_new_review(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    row.hold_alpha.store(false, Ordering::SeqCst);
    let said = wait_for_strip(cx, t, "Stopped: ").await;
    assert_eq!(
        said,
        "1 of 2 changed, 1 rollout not awaited, 1 not tried. Stopped: you stopped it. Restart of \
         deployments.apps web in namespace demo."
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 1 cluster?");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2, "a new dry run");
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 2, "alpha is done");
    // While that Continue's confirmation is open, a second Continue is not offered.
    let continues = |cx: &mut TestAppContext| t.workspace.read_with(cx, fleet_view::can_continue);
    assert!(!continues(cx));
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "2 of 2 changed, 1 rollout not awaited.",
    )
    .await;
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 3);
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 2);
    assert!(!continues(cx), "nothing is left");
}

/// Draws the window at `size`, a few frames, so what depends on the layout has settled.
fn settle_at(cx: &mut TestAppContext, t: &TestWorkspace, size: (f32, f32)) {
    use gpui_kit::{px, size as sized};
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(sized(px(size.0), px(size.1)));
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
}

// covers #1442, UP-100, UP-102: the plan puts beta first and pauses after it. Alpha gets no write
// until Continue has reviewed it again and that second plan is confirmed.
#[gpui_kit::test]
async fn a_canary_runs_first_and_the_rest_waits_for_a_new_review(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let writes = || {
        let count = |writes: &Arc<AtomicUsize>| writes.load(Ordering::SeqCst);
        (count(&row.alpha_writes), count(&row.beta_writes))
    };
    offer_fleet_restart(cx, t).await;
    let order = |cx: &mut TestAppContext| t.label(cx, "fleet-plan-order").unwrap();
    assert_eq!(order(cx), "Runs on: kind-alpha, kind-beta");
    t.click(cx, "fleet-run-first-kind-beta");
    assert_eq!(order(cx), "Runs on: kind-beta, kind-alpha");
    t.click(cx, "fleet-plan-pause");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Restart web on 1 of 2 clusters, then pause?")
    );
    assert_eq!(writes(), (1, 1), "their dry runs only");
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "1 of 2 changed, 1 not tried. Paused after the first cluster.",
    )
    .await;
    assert_eq!(writes(), (1, 2), "beta alone was written");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Paused: restarted web on 1 of 2 clusters")
    );
    assert_eq!(
        t.label(cx, ("fleet-result", 0usize)).as_deref(),
        Some("kind-beta: rolled out")
    );
    // Once the plan's exit has ended, the report's button is the only one of its kind.
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("ok").len() == 1
    })
    .await;
    t.click(cx, "fleet-run-continue");
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 1 cluster?");
    assert_eq!(
        writes(),
        (2, 2),
        "a new dry run, and no write before its OK"
    );
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert_eq!(writes(), (3, 2));
    // The canary is still in the report, which now covers both clusters.
    let line = |cx: &mut TestAppContext, i: usize| t.label(cx, ("fleet-result", i));
    assert_eq!(
        line(cx, 0).as_deref(),
        Some("kind-beta: rolled out (in the earlier run)")
    );
    assert_eq!(line(cx, 1).as_deref(), Some("kind-alpha: rolled out"));
}

// covers #1465, UP-100: each cluster's row in the plan names its server.
#[gpui_kit::test]
async fn the_fleet_plan_names_each_clusters_server(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    for (i, name, url) in [
        (0usize, "kind-alpha", &row.alpha_url),
        (1, "kind-beta", &row.beta_url),
    ] {
        let said = t.label(cx, ("fleet-plan-row", i)).unwrap();
        let server = flint_core::redact::server_origin(url);
        assert_eq!(said, format!("{name}\n  Server: {server}"));
    }
}

/// A cluster's name about as long as a cloud's own.
fn long_name(name: &str) -> String {
    format!("example-provider-region-1-000000000000-cluster-payments-production-{name}")
}

/// Five members with long names, as a plan that writes each and says a long warning of it.
fn five_members() -> Vec<crate::ui::fleet_plan::PlanLine> {
    use crate::ui::fleet_plan::{PlanLine, Verdict};
    ["one", "two", "three", "four", "five"]
        .map(|name| PlanLine {
            cluster: long_name(name),
            shown: long_name(name),
            server: Some(format!("https://{name}.example.invalid:6443")),
            verdict: Verdict::Acts {
                change: vec!["Replaces its pods.".to_owned()],
                warnings: vec!["Argo CD manages it and may revert this change. ".repeat(3)],
                blast: Vec::new(),
                unscaled: None,
                diff: Vec::new(),
            },
        })
        .to_vec()
}

fn five_member_plan() -> crate::ui::fleet_plan::Plan {
    let object = flint_core::fleet::FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
    };
    crate::ui::fleet_plan::Plan::new(
        flint_core::fleet::FleetAction::RolloutRestart,
        object,
        Some(flint_core::fleet::ROLLOUT_TIMEOUT),
        five_members(),
    )
}

/// Asserts that each of `controls` is drawn whole: inside the window and, but for the dialog's own
/// buttons, above them, since the dialog clips what does not fit there.
fn assert_controls_in_reach(cx: &mut TestAppContext, t: &TestWorkspace, controls: &[&'static str]) {
    let bottom = gpui_kit::px(crate::ui::workspace::MIN_WINDOW_SIZE.1);
    let buttons = t.find(cx, "ok").unwrap().bounds().origin.y;
    for control in controls {
        let at = t.find(cx, *control).expect("it is drawn").bounds();
        let limit = match *control {
            "ok" | "cancel" => bottom,
            _ => buttons,
        };
        assert!(at.bottom() <= limit, "{control}: {at:?} past {limit:?}");
    }
}

/// Asserts that each of `controls` is in reach and that the last of the rows `row`, below
/// the end of `area` at first, scrolls into it by the keyboard.
fn assert_rows_scroll_beside(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    area: &'static str,
    row: &'static str,
    controls: &[&'static str],
) {
    let bounds = |cx: &mut TestAppContext, id: gpui_kit::ElementId| {
        t.find(cx, id).expect("it is drawn").bounds()
    };
    let all_in_reach = |cx: &mut TestAppContext| {
        assert_controls_in_reach(cx, t, controls);
        let area = bounds(cx, area.into());
        for control in controls {
            let at = bounds(cx, (*control).into());
            let apart = at.bottom() <= area.origin.y || at.origin.y >= area.bottom();
            assert!(apart, "{control}: {at:?} over {area:?}");
        }
    };
    all_in_reach(cx);
    let last = bounds(cx, (row, 4usize).into());
    assert!(
        last.origin.y >= bounds(cx, area.into()).bottom(),
        "{last:?}"
    );
    for _ in 0..12 {
        if t.find(cx, area).unwrap().focused() == Some(true) {
            break;
        }
        t.press(cx, "tab");
    }
    t.press(cx, "end");
    let (last, view) = (bounds(cx, (row, 4usize).into()), bounds(cx, area.into()));
    assert!(
        last.origin.y < view.bottom() && last.bottom() <= view.bottom() + gpui_kit::px(2.),
        "{last:?} in {view:?}"
    );
    all_in_reach(cx);
}

/// Opens the plan of [`five_members`] at the smallest window.
fn open_five_member_plan(cx: &mut TestAppContext, t: &TestWorkspace) {
    use crate::ui::write_binding::ConnectionGuard;
    let plan = five_member_plan();
    cx.update_window(t.window, |_, window, cx| {
        let (text, pinned) = plan.dialog();
        let guard = ConnectionGuard::always();
        let marks = guard.clone();
        let view = cx.new(|cx| fleet_view::plan::FleetPlanView::new(plan, marks, cx));
        let read = view.downgrade();
        let words: confirm::Words =
            Rc::new(move |cx| Some(read.upgrade()?.read(cx).plan.dialog().0));
        let content = view.into();
        confirm::open_plan_guarded(window, cx, text, words, pinned, content, guard, |_, _| true);
    })
    .unwrap();
    settle_at(cx, t, crate::ui::workspace::MIN_WINDOW_SIZE);
}

// covers #1465, UP-100: at the smallest window a plan of five clusters with long names, each with a
// long warning, keeps the object, the run order, the pause and the buttons in sight, also once it
// pauses; its rows scroll.
#[gpui_kit::test]
async fn a_fleet_plan_keeps_its_target_and_buttons_at_the_smallest_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = &open_quiet_workspace(cx, dir.path()).await;
    open_five_member_plan(cx, t);
    let controls = [
        "confirm-target",
        "fleet-plan-order-area",
        "fleet-plan-pause",
        "ok",
        "cancel",
    ];
    assert_rows_scroll_beside(cx, t, "fleet-plan-rows", "fleet-plan-row", &controls);
    t.click(cx, "fleet-plan-pause");
    t.click(cx, "fleet-plan-order-area");
    t.press(cx, "home");
    settle_at(cx, t, crate::ui::workspace::MIN_WINDOW_SIZE);
    assert_controls_in_reach(cx, t, &controls);
}

// covers #1442: a cluster's Run First, reached by Tab, is scrolled into view, and keeps the focus
// once pressed: pressing it again changes nothing.
#[gpui_kit::test]
async fn run_first_is_in_view_and_keeps_its_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = &open_quiet_workspace(cx, dir.path()).await;
    open_five_member_plan(cx, t);
    let last = gpui_kit::SharedString::from(format!("fleet-run-first-{}", long_name("five")));
    let focused = |cx: &mut TestAppContext| t.find(cx, last.clone()).unwrap().focused();
    for _ in 0..16 {
        if focused(cx) == Some(true) {
            break;
        }
        t.press(cx, "tab");
    }
    settle_at(cx, t, crate::ui::workspace::MIN_WINDOW_SIZE);
    assert_eq!(focused(cx), Some(true));
    let area = t.find(cx, "fleet-plan-rows").unwrap().bounds();
    let button = t.find(cx, last.clone()).unwrap().bounds();
    assert!(
        button.origin.y >= area.origin.y && button.bottom() <= area.bottom(),
        "{button:?} in {area:?}"
    );
    for _ in 0..2 {
        t.press(cx, "space");
        let order = t.label(cx, "fleet-plan-order").unwrap();
        let first = format!("Runs on: {}, {}", long_name("five"), long_name("one"));
        assert!(order.starts_with(&first), "{order}");
        assert_eq!(focused(cx), Some(true));
    }
}

// covers #1442: the second click of a double click on Run First asks for the same cluster again.
#[gpui_kit::test]
async fn a_double_click_on_run_first_moves_one_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    for _ in 0..2 {
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            let at = window.find("fleet-run-first-kind-beta").bounds().center();
            for click_count in [1, 2] {
                let (button, modifiers) = (gpui_kit::MouseButton::Left, Modifiers::default());
                let down = gpui_kit::MouseDownEvent {
                    button,
                    position: at,
                    modifiers,
                    click_count,
                    first_mouse: false,
                };
                window.dispatch_event(gpui_kit::PlatformInput::MouseDown(down), cx);
                let up = gpui_kit::MouseUpEvent {
                    button,
                    position: at,
                    modifiers,
                    click_count,
                };
                window.dispatch_event(gpui_kit::PlatformInput::MouseUp(up), cx);
                window.render_frame(cx);
            }
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            t.label(cx, "fleet-plan-order").as_deref(),
            Some("Runs on: kind-beta, kind-alpha")
        );
    }
}

// covers #1442: a run that would not write exactly the plan's clusters, in its order, does not
// follow it, which keeps it from starting.
#[gpui_kit::test]
async fn a_preview_that_differs_from_the_plan_does_not_follow_it(cx: &mut TestAppContext) {
    use crate::ui::fleet_plan::{Plan, plan_lines};
    use flint_core::fleet::{FleetAction, FleetObject, FleetPlan};
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    let members = t.workspace.read_with(cx, |ws, cx| {
        let members = ws.set_members_to_act_on(cx).unwrap();
        members.into_iter().map(|(m, _)| m).collect::<Vec<_>>()
    });
    let object = FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
    };
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let asked = FleetPlan::new(FleetAction::RolloutRestart, object.clone(), members).unwrap();
    let mut preview = core.preview_fleet(asked).await;
    let order = ["kind-alpha", "kind-beta"].map(str::to_owned);
    let plan = |only: &[String], preview: &flint_core::fleet::FleetPreview| {
        let lines = plan_lines(only, &[], Some(preview), str::to_owned);
        Plan::new(FleetAction::RolloutRestart, object.clone(), None, lines)
    };
    let (whole, one) = (plan(&order, &preview), plan(&order[..1], &preview));
    let mut other_order = whole.clone();
    other_order.lines.reverse();
    assert!(fleet_view::follow_plan(&mut preview, &whole));
    assert!(
        !fleet_view::follow_plan(&mut preview, &one),
        "it writes beta too"
    );
    assert!(fleet_view::follow_plan(&mut preview, &other_order));
    // A cluster left out since is not written, and the plan says it is.
    assert!(preview.set_dropped("kind-beta", true));
    assert!(!fleet_view::follow_plan(&mut preview, &whole));
    assert!(!fleet_view::follow_plan(&mut preview, &other_order));
}

// covers #1465, UP-102: at the smallest window the results of five clusters scroll, and Stop Run,
// then the outcome and Continue, stay in reach.
#[gpui_kit::test]
async fn fleet_results_scroll_and_keep_their_buttons(cx: &mut TestAppContext) {
    use crate::ui::fleet_plan::{RunAbout, result_lines};
    use flint_core::fleet::{FleetResult, FleetSkip, FleetStatus};
    let dir = tempfile::tempdir().unwrap();
    let t = &open_quiet_workspace(cx, dir.path()).await;
    let plan = five_member_plan();
    let hear = |view: &gpui_kit::Entity<fleet_view::FleetRunView>,
                cx: &mut TestAppContext,
                results: Vec<(&str, FleetStatus)>| {
        view.update(cx, |view, cx| {
            for (name, status) in results {
                let cluster = long_name(name);
                view.heard(&FleetResult { cluster, status }, cx);
            }
        })
    };
    let view = cx.new(|cx| {
        let cancel = flint_core::fleet::FleetCancel::new();
        let lines = result_lines(&plan.lines);
        fleet_view::FleetRunView::new(RunAbout::from(&plan), lines, cancel, cx)
    });
    // Longer than any run says at once, on every line: only the layout counts here.
    let refused = flint_core::write::WriteError::Rejected(
        "admission webhook \"policy.example.invalid\" denied the request. ".repeat(3),
    );
    hear(
        &view,
        cx,
        ["one", "two", "three", "four"]
            .map(|name| (name, FleetStatus::Failed(refused.clone())))
            .to_vec(),
    );
    let shown = view.clone();
    cx.update_window(t.window, |_, window, cx| {
        let read = shown.downgrade();
        let words: confirm::Words = Rc::new(move |cx| Some(read.upgrade()?.read(cx).words().0));
        let text = shown.read(cx).words();
        confirm::open_report(window, cx, text, words, shown.into(), || {});
    })
    .unwrap();
    settle_at(cx, t, crate::ui::workspace::MIN_WINDOW_SIZE);
    let (area, row) = ("fleet-result-rows", "fleet-result");
    assert_rows_scroll_beside(
        cx,
        t,
        area,
        row,
        &["confirm-target", "fleet-run-stop", "ok"],
    );

    hear(
        &view,
        cx,
        vec![("five", FleetStatus::Skipped(FleetSkip::AfterFailure))],
    );
    view.update(cx, |view, cx| view.finish(cx));
    t.press(cx, "home");
    settle_at(cx, t, crate::ui::workspace::MIN_WINDOW_SIZE);
    let controls = [
        "confirm-target",
        "fleet-headline",
        "fleet-run-continue",
        "ok",
    ];
    assert_rows_scroll_beside(cx, t, area, row, &controls);
}

// covers UP-102, UP-155: a set's preview that comes back once a filter hid its row, in a window
// showing only the list, opens no question and says so.
#[gpui_kit::test]
async fn a_set_preview_is_dropped_once_its_row_left_the_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.dispatch(cx, "cluster_sets::RestartAcrossSet", Value::Null)
        .unwrap();
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 1
    })
    .await;
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(gpui_kit::size(gpui_kit::px(500.), gpui_kit::px(700.)));
    t.workspace.update(cx, |ws, cx| {
        ws.list_in_front = true;
        cx.notify();
    });
    cx.run_until_parked();
    t.click(cx, "list-filter");
    t.type_text(cx, "nothing-is-called-this");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |window, cx| {
        window.render_frame(cx);
        let ws = workspace.read(cx);
        ws.drawn_panes(cx).list && ws.shown_detail(cx).is_err()
    })
    .await;
    row.hold_alpha.store(false, Ordering::SeqCst);
    dropped(cx, t).await;
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
}

/// Waits until the window says a review was dropped, and checks that no question opened.
async fn dropped(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let why = workspace.read(cx).action_error();
        why.is_some_and(|why| why.contains("no longer on screen"))
    })
    .await;
    assert!(!t.has_confirmation(cx));
}

// covers UP-102: a set's preview that comes back once another row is selected opens no question
// about the one it was asked for on.
#[gpui_kit::test]
async fn a_set_preview_is_dropped_once_another_row_is_selected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.dispatch(cx, "cluster_sets::RestartAcrossSet", Value::Null)
        .unwrap();
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 1
    })
    .await;
    select_row(cx, t, "kind-alpha");
    assert_eq!(detail_cluster(cx, t).as_deref(), Some("kind-alpha"));
    row.hold_alpha.store(false, Ordering::SeqCst);
    dropped(cx, t).await;
}

// covers UP-103: a preview asked for on Home opens its question only while Home is in front: not
// over Settings, nor once Home was left.
#[gpui_kit::test]
async fn a_home_preview_is_dropped_once_home_is_not_in_front(cx: &mut TestAppContext) {
    for settings in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
        let t = &home.t;
        home.hold_alpha.store(true, Ordering::SeqCst);
        perform_home_restart(cx, t);
        let alpha = home.alpha_writes.clone();
        cx.wait_for(t.window, WAIT, move |_, _| {
            alpha.load(Ordering::SeqCst) == 1
        })
        .await;
        if settings {
            t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
        } else {
            leave_home(cx, t);
        }
        home.hold_alpha.store(false, Ordering::SeqCst);
        dropped(cx, t).await;
    }
}

/// Opens the Alerts inbox in Home's place.
fn leave_home(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update(|cx| crate::ui::alert_center::install(&t.model, cx));
    t.workspace.update(cx, |ws, cx| {
        assert!(ws.home_in_front(cx), "Home is in front at first");
        ws.home.alerts = Some(Default::default());
        assert!(!ws.home_in_front(cx));
        cx.notify();
    });
    cx.run_until_parked();
}

// covers UP-103: the plan after the target list opens only while Home is still in front.
#[gpui_kit::test]
async fn a_home_plan_is_dropped_once_home_was_left_behind_its_targets(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    perform_home_restart(cx, t);
    wait_for_dialog(cx, t, "Restart web: choose the clusters").await;
    leave_home(cx, t);
    press_only_ok(cx, t).await;
    dropped(cx, t).await;
}

// covers UP-102: Continue is offered by the run's strip over any view, so its review opens there
// too, over Home for one.
#[gpui_kit::test]
async fn continue_opens_its_review_over_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    start_held_fleet_restart(cx, &row).await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    row.hold_alpha.store(false, Ordering::SeqCst);
    wait_for_strip(cx, t, "Stopped: ").await;
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 1 cluster?");
}

/// Confirms a fleet restart of the open row and waits until alpha's write is held on its way.
async fn start_held_fleet_restart(cx: &mut TestAppContext, row: &OpenRow) {
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    row.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = row.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
}

// covers UP-102: the run checks every acting member's connection against the core right before
// each member's turn: a change this window never acted on still stops it before beta's write.
#[gpui_kit::test]
async fn the_core_stops_a_fleet_run_on_a_change_the_window_missed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    start_held_fleet_restart(cx, &row).await;
    close_fleet_results(cx, t).await;
    // Only the core's own check is left: this window no longer watches the connections.
    let workspace = t.workspace.clone();
    cx.update(|cx| {
        workspace.update(cx, |ws, cx| fleet_view::forget_run_guards(ws, cx));
    });
    // Beta is disconnected while alpha's write is on its way.
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    core.send(flint_core::Command::DisconnectCluster("kind-beta".into()));
    t.wait_for_state(cx, "kind-beta", |s| {
        matches!(s, ConnectionState::Disconnected)
    })
    .await;
    row.hold_alpha.store(false, Ordering::SeqCst);
    let said = wait_for_strip(cx, t, "Stopped: ").await;
    assert_eq!(
        said,
        "1 of 2 changed, 1 not tried. Stopped: the connection of kind-beta changed. Restart of \
         deployments.apps web in namespace demo."
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
}

// covers UP-102: while a run goes, its results' Stop Run button stops it through the registered
// action; Dismiss, Continue and a second fleet action are refused until it has ended.
#[gpui_kit::test]
async fn a_going_fleet_run_offers_only_its_stop(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    start_held_fleet_restart(cx, &row).await;
    close_fleet_results(cx, t).await;
    for action in [
        "cluster_sets::DismissFleetRun",
        "cluster_sets::ContinueFleetRun",
        "cluster_sets::ApplyAcrossSet",
        "cluster_sets::RestartAcrossSet",
    ] {
        assert!(t.dispatch(cx, action, Value::Null).is_err(), "{action}");
    }
    let refused = t.workspace.read_with(cx, |ws, cx| {
        fleet_view::available(ws, FleetChoice::ApplyYaml, cx)
    });
    assert_eq!(
        refused,
        Err("a fleet run is still going in this window".to_owned())
    );
    assert!(t.label(cx, "fleet-run-status").is_some(), "not dismissed");
    t.dispatch(cx, "cluster_sets::ShowFleetRun", Value::Null)
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window.find_all("fleet-run-stop").len() == 1
    })
    .await;
    t.click(cx, "fleet-run-stop");
    t.wait_for_label(
        cx,
        "fleet-stopping",
        "Stopping after the current cluster: you stopped it.",
    )
    .await;
    row.hold_alpha.store(false, Ordering::SeqCst);
    t.wait_for_label(
        cx,
        "fleet-summary",
        "1 of 2 changed, 1 rollout not awaited, 1 not tried. Stopped: you stopped it.",
    )
    .await;
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::DismissFleetRun", Value::Null)
        .unwrap();
    assert_eq!(t.label(cx, "fleet-run-status"), None);
}

// covers UP-102: Continue plans only on the cluster set the run ran on: with another set open,
// it reviews nothing and says to open that set again.
#[gpui_kit::test]
async fn continue_refuses_once_another_set_is_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    start_held_fleet_restart(cx, &row).await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    row.hold_alpha.store(false, Ordering::SeqCst);
    wait_for_strip(cx, t, "Stopped: ").await;
    // Another set is open now: alpha alone.
    let workspace = t.workspace.clone();
    cx.update(|cx| {
        workspace.update(cx, |ws, _| {
            let run = ws.sets.running.as_mut().unwrap();
            run.members.retain(|m| m.context() == "kind-alpha");
        })
    });
    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    cx.run_until_parked();
    let said = t.workspace.read_with(cx, |ws, _| ws.action_error.clone());
    assert_eq!(
        said.as_deref(),
        Some("Can't restart it: open the same clusters together again to continue.")
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "nothing reviewed again"
    );
    assert!(
        t.label(cx, "fleet-run-status")
            .is_some_and(|s| s.contains("Stopped: you stopped it.")),
        "the report is kept"
    );
}

// covers UP-102: closing the window while its fleet run goes asks first, and Enter cancels; the
// run then goes on.
#[gpui_kit::test]
async fn closing_the_window_asks_while_a_fleet_run_goes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    start_held_fleet_restart(cx, &row).await;
    close_fleet_results(cx, t).await;
    let closed = gpui_kit::VisualTestContext::from_window(t.window, cx).simulate_close();
    assert!(!closed, "it asks first");
    let asked = wait_for_dialog(cx, t, "Close the window?").await;
    assert_eq!(
        asked.text,
        "Closing the window stops a fleet run still going before its next cluster and loses its \
         report."
    );
    assert!(asked.default_cancel, "Enter cancels");
    t.press(cx, "enter");
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        !confirm::any_open(window, cx)
    })
    .await;
    row.hold_alpha.store(false, Ordering::SeqCst);
    t.wait_for_label(
        cx,
        "fleet-run-status",
        "2 of 2 changed. Restart of deployments.apps web in namespace demo.",
    )
    .await;
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers UP-100: the first member's failure stops the run: the next gets its dry run and nothing
// else, and the results say which failed and which was not tried.
#[gpui_kit::test]
async fn a_fleet_failure_stops_the_run_and_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // Alpha's dry run passes; its restart is refused.
    let row = open_beta_row_answering(cx, dir.path(), &[200, 422]).await;
    let t = &row.t;
    offer_fleet_restart(cx, t).await;
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "0 of 2 changed, 1 failed, 1 not tried.",
    )
    .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        2,
        "sent once, not retried"
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(
        t.label(cx, ("fleet-result", 1usize)).as_deref(),
        Some("kind-beta: not tried: an earlier cluster failed")
    );
}

/// Asks for `choice` on the open row across the set, without waiting.
fn ask_fleet(cx: &mut TestAppContext, t: &TestWorkspace, choice: FleetChoice) {
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            assert_eq!(fleet_view::available(ws, choice, cx), Ok(()));
            fleet_view::request(ws, choice, window, cx);
        })
    })
    .unwrap();
}

/// Waits until the newest confirmation's title is `title`, and returns it.
async fn wait_for_dialog(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    title: &'static str,
) -> confirm::DialogText {
    let shown = move |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            confirm::shown(window, cx)
        })
        .unwrap()
    };
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Some(dialog) = shown(cx).filter(|d| d.title == title) {
            return dialog;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no dialog \"{title}\": {:?}",
            shown(cx).map(|d| d.title)
        );
        cx.background_executor
            .timer(std::time::Duration::from_millis(10))
            .await;
        cx.run_until_parked();
    }
}

/// Waits until a single dialog is open, so its OK is the only one, and presses it.
async fn press_only_ok(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    t.click(cx, "ok");
}

/// Moves `cluster`'s connection on, as a disconnect and reconnect would.
fn reconnect(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    t.model.update(cx, |model, cx| {
        let member = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == cluster)
            .unwrap();
        member.write_epoch += 1;
        cx.notify();
    });
    cx.run_until_parked();
}

/// The title of the dialog shown now, if one is.
fn shown_title(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        confirm::shown(window, cx).map(|d| d.title)
    })
    .unwrap()
}

// covers #1160, UP-101: a fleet confirmation holds only while the members it writes keep their
// connections. Alpha, left out by its failed dry run, reconnecting leaves it open; beta, which it
// writes, reconnecting closes it, and nothing more is sent.
#[gpui_kit::test]
async fn a_left_out_member_reconnecting_keeps_the_fleet_confirmation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row_answering(cx, dir.path(), &[422]).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Delete);
    wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
    reconnect(cx, t, "kind-alpha");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Delete web: choose the clusters"),
        "alpha can't be chosen: its connection holds nothing"
    );
    t.click(cx, "ok");
    wait_for_dialog(cx, t, "Delete web on 1 of 2 clusters?").await;
    reconnect(cx, t, "kind-alpha");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Delete web on 1 of 2 clusters?")
    );
    reconnect(cx, t, "kind-beta");
    t.wait_for_no_confirmation(cx).await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(
        row.beta_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
}

// covers #1160, UP-101: a member unchecked in the target list reconnecting leaves the
// confirmation open; the run then writes only the member chosen.
#[gpui_kit::test]
async fn an_unchecked_member_reconnecting_keeps_the_fleet_confirmation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Delete);
    wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    t.click(cx, "ok");
    wait_for_dialog(cx, t, "Delete web on 1 of 2 clusters?").await;
    reconnect(cx, t, "kind-alpha");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Delete web on 1 of 2 clusters?")
    );
    press_only_ok(cx, t).await;
    t.wait_for_label(
        cx,
        "fleet-summary",
        "1 of 2 deletions requested, 1 left out by you.",
    )
    .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers UP-101: a delete across the set lists each member with its dry run; one whose dry run
// failed cannot be chosen and is sent nothing more, and the rest run after one confirmation.
#[gpui_kit::test]
async fn a_fleet_delete_leaves_a_failed_dry_run_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // Alpha refuses its delete's dry run.
    let row = open_beta_row_answering(cx, dir.path(), &[422]).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Delete);
    wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
    let alpha = t.label(cx, ("fleet-target-says", 0usize)).unwrap();
    assert!(alpha.starts_with("left out: "), "{alpha}");
    assert_eq!(
        t.label(cx, ("fleet-target-says", 1usize)).as_deref(),
        Some("Deletes it. This cannot be undone.")
    );
    assert_eq!(
        t.find(cx, ("fleet-target", 0usize)).unwrap().checked(),
        Some(false)
    );
    assert_eq!(
        t.find(cx, ("fleet-target", 1usize)).unwrap().checked(),
        Some(true)
    );
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 1, "its dry run");
    // A member whose dry run failed cannot be put back.
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    assert_eq!(
        t.find(cx, ("fleet-target", 0usize)).unwrap().checked(),
        Some(false)
    );
    t.click(cx, "ok");
    let plan = wait_for_dialog(cx, t, "Delete web on 1 of 2 clusters?").await;
    assert!(plan.text.contains("Runs on: kind-beta"), "{}", plan.text);
    assert_eq!(plan.ok, "Delete on 1 Cluster");
    assert!(plan.default_cancel, "Enter cancels a delete");
    press_only_ok(cx, t).await;
    t.wait_for_label(
        cx,
        "fleet-summary",
        "1 of 2 deletions requested, 1 left out.",
    )
    .await;
    // The report says why the dropped member got nothing.
    let dropped = t.label(cx, ("fleet-result", 0usize)).unwrap();
    assert_eq!(dropped, format!("kind-alpha: {alpha}"));
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "left out: nothing more"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers UP-101, ADR-0015: a member whose dry run passed can still be left out of a delete; the
// plan names only the members chosen, and the one left out gets nothing more.
#[gpui_kit::test]
async fn a_healthy_member_can_be_left_out_of_a_fleet_delete(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Delete);
    wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    assert_eq!(
        t.find(cx, ("fleet-target", 0usize)).unwrap().checked(),
        Some(false)
    );
    // With none chosen there is nothing to go on to.
    t.click(cx, ("fleet-target", 1usize));
    cx.run_until_parked();
    t.click(cx, "ok");
    cx.run_until_parked();
    let shown = cx
        .update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .map(|d| d.title);
    assert_eq!(shown.as_deref(), Some("Delete web: choose the clusters"));
    t.click(cx, ("fleet-target", 1usize));
    cx.run_until_parked();
    t.click(cx, "ok");
    let plan = wait_for_dialog(cx, t, "Delete web on 1 of 2 clusters?").await;
    assert!(plan.text.contains("Runs on: kind-beta"), "{}", plan.text);
    assert!(
        plan.text.contains("kind-alpha: left out: you left it out"),
        "{}",
        plan.text
    );
    press_only_ok(cx, t).await;
    t.wait_for_label(
        cx,
        "fleet-summary",
        "1 of 2 deletions requested, 1 left out by you.",
    )
    .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

/// From `choice`'s target list, titled `list`: with no member chosen it does not go on; with
/// only beta chosen, the plan, titled `plan`, and the run leave alpha out. Returns once beta is
/// written.
async fn leave_alpha_out(
    cx: &mut TestAppContext,
    row: &OpenRow,
    list: &'static str,
    plan: &'static str,
) {
    let t = &row.t;
    wait_for_dialog(cx, t, list).await;
    for i in [0usize, 1] {
        assert_eq!(
            t.find(cx, ("fleet-target", i)).unwrap().checked(),
            Some(true)
        );
        t.click(cx, ("fleet-target", i));
        cx.run_until_parked();
    }
    assert_eq!(
        t.label(cx, "confirm-footer-note").as_deref(),
        Some("Choose a cluster to run on.")
    );
    t.click(cx, "ok");
    cx.run_until_parked();
    assert_eq!(shown_title(cx, t).as_deref(), Some(list), "none is chosen");
    t.click(cx, ("fleet-target", 1usize));
    cx.run_until_parked();
    press_only_ok(cx, t).await;
    let plan = wait_for_dialog(cx, t, plan).await;
    assert!(plan.text.contains("Runs on: kind-beta"), "{}", plan.text);
    assert!(
        plan.text.contains("kind-alpha: left out: you left it out"),
        "{}",
        plan.text
    );
    press_only_ok(cx, t).await;
    let beta = row.beta_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| beta.load(Ordering::SeqCst) == 2)
        .await;
    assert_eq!(
        t.label(cx, ("fleet-result", 0usize)).as_deref(),
        Some("kind-alpha: left out: you left it out")
    );
}

// covers #1153, UP-100: a member whose dry run passed can be left out of a restart.
#[gpui_kit::test]
async fn a_healthy_member_can_be_left_out_of_a_fleet_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    ask_fleet(cx, &row.t, FleetChoice::RolloutRestart);
    leave_alpha_out(
        cx,
        &row,
        "Restart web: choose the clusters",
        "Restart web on 1 of 2 clusters?",
    )
    .await;
    row.t
        .wait_for_label(cx, "fleet-summary", "1 of 2 changed, 1 left out by you.")
        .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers #1153, UP-100: a member whose dry run passed can be left out of a scale, whose list
// says each member's replicas.
#[gpui_kit::test]
async fn a_healthy_member_can_be_left_out_of_a_fleet_scale(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Scale);
    wait_for_dialog(cx, t, "Scale web across the set").await;
    t.type_text(cx, "5");
    press_only_ok(cx, t).await;
    wait_for_dialog(cx, t, "Scale web to 5: choose the clusters").await;
    assert_eq!(
        t.label(cx, ("fleet-target-says", 0usize)).as_deref(),
        Some("Replicas: 2 to 5.")
    );
    leave_alpha_out(
        cx,
        &row,
        "Scale web to 5: choose the clusters",
        "Scale web to 5 on 1 of 2 clusters?",
    )
    .await;
    // The fake API answers every scale with 2 replicas, which the run reports: it is the write
    // to beta alone that matters here, sent once.
    t.wait_for_label(
        cx,
        "fleet-summary",
        "0 of 2 scaled, 1 changed otherwise than asked, 1 left out by you.",
    )
    .await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers #1153, UP-100: a member whose connection changes while a restart's target list is open
// closes it, and nothing is written.
#[gpui_kit::test]
async fn a_changed_member_closes_a_fleet_restarts_target_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::RolloutRestart);
    wait_for_dialog(cx, t, "Restart web: choose the clusters").await;
    reconnect(cx, t, "kind-alpha");
    t.wait_for_no_confirmation(cx).await;
    for writes in [&row.alpha_writes, &row.beta_writes] {
        assert_eq!(writes.load(Ordering::SeqCst), 1, "its dry run only");
    }
}

// covers #1153, UP-100: with every dry run refused there is no member to choose: the restart
// says why at once, as when every member is left out before its dry run.
#[gpui_kit::test]
async fn a_fleet_restart_with_no_dry_run_passed_lists_no_targets(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row_answering(cx, dir.path(), &[422]).await;
    let t = &row.t;
    // Beta takes no writes, so only alpha, which refuses its dry run, is asked.
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.provisional = true;
        cx.notify();
    });
    cx.run_until_parked();
    ask_fleet(cx, t, FleetChoice::RolloutRestart);
    let dialog = wait_for_dialog(cx, t, "Nothing to restart for web").await;
    assert!(dialog.cancel.is_empty(), "only Close");
    assert!(
        dialog.text.contains("kind-alpha: left out: "),
        "{}",
        dialog.text
    );
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0);
}

/// Says whether `cluster`'s definition can't be confirmed now, which leaves it with no settled
/// connection. Once it is confirmed again, its connection's identity is the one it had.
fn set_unconfirmed(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, unconfirmed: bool) {
    t.model.update(cx, |model, cx| {
        let member = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == cluster)
            .unwrap();
        member.provisional = unconfirmed;
        cx.notify();
    });
    cx.run_until_parked();
}

/// Whether the target list's `i`th member is chosen.
fn target_checked(cx: &mut TestAppContext, t: &TestWorkspace, i: usize) -> Option<bool> {
    t.find(cx, ("fleet-target", i)).unwrap().checked()
}

/// From `choice`'s target list, titled `list`: alpha, unchecked, reconnects. The list stays with
/// beta chosen, alpha can't be chosen again on its old dry run, and the run writes beta alone.
async fn unchecked_alpha_reconnects(
    cx: &mut TestAppContext,
    choice: FleetChoice,
    list: &'static str,
    plan: &'static str,
    summary: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, choice);
    wait_for_dialog(cx, t, list).await;
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    reconnect(cx, t, "kind-alpha");
    assert_eq!(shown_title(cx, t).as_deref(), Some(list), "the list stays");
    assert_eq!(target_checked(cx, t, 1), Some(true), "beta is kept");
    assert_eq!(
        t.label(cx, ("fleet-target-says", 0usize)).as_deref(),
        Some("left out: its connection changed since its dry run")
    );
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    assert_eq!(target_checked(cx, t, 0), Some(false), "not chosen again");
    press_only_ok(cx, t).await;
    let plan = wait_for_dialog(cx, t, plan).await;
    assert!(plan.text.contains("Runs on: kind-beta"), "{}", plan.text);
    press_only_ok(cx, t).await;
    t.wait_for_label(cx, "fleet-summary", summary).await;
    assert_eq!(
        row.alpha_writes.load(Ordering::SeqCst),
        1,
        "its dry run only"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers #1153, #1160, UP-100: a restart's open target list is held to the members chosen in it.
#[gpui_kit::test]
async fn an_unchecked_member_reconnecting_keeps_a_restarts_target_list(cx: &mut TestAppContext) {
    unchecked_alpha_reconnects(
        cx,
        FleetChoice::RolloutRestart,
        "Restart web: choose the clusters",
        "Restart web on 1 of 2 clusters?",
        "1 of 2 changed, 1 left out by you.",
    )
    .await;
}

// covers #1160, UP-101: so is a delete's.
#[gpui_kit::test]
async fn an_unchecked_member_reconnecting_keeps_a_deletes_target_list(cx: &mut TestAppContext) {
    unchecked_alpha_reconnects(
        cx,
        FleetChoice::Delete,
        "Delete web: choose the clusters",
        "Delete web on 1 of 2 clusters?",
        "1 of 2 deletions requested, 1 left out by you.",
    )
    .await;
}

// covers #1160, UP-101: an unchecked member whose connection was unsettled for a while can't be
// chosen again, even once its connection reads as the one it was reviewed on.
#[gpui_kit::test]
async fn a_member_unsettled_while_unchecked_stays_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::Delete);
    wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    set_unconfirmed(cx, t, "kind-alpha", true);
    set_unconfirmed(cx, t, "kind-alpha", false);
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Delete web: choose the clusters")
    );
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    assert_eq!(target_checked(cx, t, 0), Some(false));
    assert_eq!(target_checked(cx, t, 1), Some(true));
}

// covers #1160, UP-101: a member chosen now closes the list when it reconnects, whatever was
// unchecked: beta with alpha left out, and alpha once it is chosen again. Nothing is written.
#[gpui_kit::test]
async fn a_chosen_member_reconnecting_closes_the_target_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    for (reviews, clicks, moves) in [(1, 1, "kind-beta"), (2, 2, "kind-alpha")] {
        ask_fleet(cx, t, FleetChoice::Delete);
        wait_for_dialog(cx, t, "Delete web: choose the clusters").await;
        for _ in 0..clicks {
            t.click(cx, ("fleet-target", 0usize));
            cx.run_until_parked();
        }
        assert_eq!(target_checked(cx, t, 0), Some(clicks == 2));
        // As the core reports a definition that can't be confirmed for a while: the member can
        // be asked again afterwards, on the connection this fake core still has.
        set_unconfirmed(cx, t, moves, true);
        // The next list opens only once this one has left, or both would be drawn.
        t.wait_for_closed_dialog(cx, 0).await;
        set_unconfirmed(cx, t, moves, false);
        for writes in [&row.alpha_writes, &row.beta_writes] {
            assert_eq!(writes.load(Ordering::SeqCst), reviews, "dry runs only");
        }
    }
}

// covers #1160, UP-101: the manifest is not opened again for members one of which reconnected:
// it says so, and nothing is sent.
#[gpui_kit::test]
async fn an_apply_does_not_edit_again_once_a_member_changed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::ApplyYaml);
    wait_for_dialog(cx, t, "Apply YAML to web across the set").await;
    t.click(cx, "ok");
    wait_for_dialog(cx, t, "Apply YAML to web: choose the clusters").await;
    t.click(cx, ("fleet-target", 0usize));
    cx.run_until_parked();
    reconnect(cx, t, "kind-alpha");
    assert_eq!(
        shown_title(cx, t).as_deref(),
        Some("Apply YAML to web: choose the clusters")
    );
    t.click(cx, "fleet-edit-again");
    t.wait_for_no_confirmation(cx).await;
    let said = t.workspace.read_with(cx, |ws, _| ws.action_error.clone());
    assert!(
        said.is_some_and(|why| why.starts_with("The cluster connection changed")),
        "it says why"
    );
    for writes in [&row.alpha_writes, &row.beta_writes] {
        assert_eq!(writes.load(Ordering::SeqCst), 1, "its dry run only");
    }
}

// covers UP-101: an apply across the set opens the selected object's manifest, dry-runs it on
// each member, shows each member's change, and after one confirmation applies it on each.
#[gpui_kit::test]
async fn a_fleet_apply_reviews_the_manifest_on_each_member_then_applies_it(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::ApplyYaml);
    wait_for_dialog(cx, t, "Apply YAML to web across the set").await;
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 0);
    t.click(cx, "ok");
    wait_for_dialog(cx, t, "Apply YAML to web: choose the clusters").await;
    press_only_ok(cx, t).await;
    let plan = wait_for_dialog(cx, t, "Apply YAML to web on 2 of 2 clusters?").await;
    assert!(plan.text.contains("kind-alpha"), "{}", plan.text);
    assert_eq!(plan.ok, "Apply on 2 Clusters");
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 1, "its dry run");
    press_only_ok(cx, t).await;
    t.wait_for_label(cx, "fleet-summary", "2 of 2 applied.")
        .await;
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 2);
}

// covers UP-101: from an apply's target list the manifest opens again as typed, to edit and
// review again; nothing is written meanwhile.
#[gpui_kit::test]
async fn a_fleet_apply_goes_back_to_its_manifest_as_typed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::ApplyYaml);
    wait_for_dialog(cx, t, "Apply YAML to web across the set").await;
    t.type_text(cx, "x-draft: kept\n");
    t.click(cx, "ok");
    wait_for_dialog(cx, t, "Apply YAML to web: choose the clusters").await;
    t.click(cx, "fleet-edit-again");
    wait_for_dialog(cx, t, "Apply YAML to web across the set").await;
    press_only_ok(cx, t).await;
    wait_for_dialog(cx, t, "Apply YAML to web: choose the clusters").await;
    let puts = row._apis.0.puts();
    assert_eq!(puts.len(), 2, "two reviews, each a dry run");
    assert!(puts.iter().all(|(dry_run, _)| *dry_run));
    assert!(
        puts.iter().all(|(_, sent)| sent["x-draft"] == "kept"),
        "the draft went to both reviews: {puts:?}"
    );
}

// covers UP-100, UP-54: protected members are left out before any request; with every member
// protected there is nothing to confirm.
#[gpui_kit::test]
async fn a_fleet_action_leaves_protected_members_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    ask_fleet(cx, t, FleetChoice::RolloutRestart);
    let plan = wait_for_dialog(cx, t, "Nothing to restart for web").await;
    assert!(plan.cancel.is_empty());
    assert!(plan.text.contains("kind-beta: left out: "), "{}", plan.text);
    t.click(cx, "ok");
    cx.run_until_parked();
    assert_eq!(row.alpha_writes.load(Ordering::SeqCst), 0);
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0);
}

// A set's row whose member the set reports paused offers no Shell: the row menu says why, and
// the action's guard agrees. It comes back once the member runs again.
#[gpui_kit::test]
async fn a_paused_set_member_shows_shell_disabled_with_the_reason(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-beta");
    let set_paused = |paused, cx: &mut TestAppContext| {
        t.workspace.update(cx, |ws, cx| {
            // Set directly: the row stays selected, as it does while an edit is unapplied.
            ws.sets.running.as_mut().unwrap().reports = vec![MemberReport {
                cluster: "kind-beta".into(),
                status: MemberStatus::Live,
                paused,
            }];
            cx.notify();
        });
    };
    let shell = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let menu = crate::ui::row_menu::row_actions(ws, cx).unwrap();
            let guard = ws.sessions_blocked("kind-beta", cx);
            (menu.shell, guard)
        })
    };
    set_paused(true, cx);
    let (menu, guard) = shell(cx);
    let why = menu.unwrap_err();
    assert!(why.contains("paused"), "{why}");
    assert_eq!(guard.as_deref(), Some(why.as_str()));

    set_paused(false, cx);
    // Any check of the open row while paused closes it, as it should: choose it again.
    select_row(cx, &t, "kind-beta");
    let (menu, guard) = shell(cx);
    // The pod itself may not be fetched in this test; the pause is no longer the reason.
    assert!(!menu.is_err_and(|why| why.contains("paused")));
    assert_eq!(guard, None);
}

// covers UP-53: a row that leaves the selection takes its pane, which watched the object of the
// open confirmation: the confirmation closes, unanswered, and nothing is written.
#[gpui_kit::test]
async fn a_rows_confirmation_closes_when_the_row_leaves_the_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    offer_restart(cx, t).await;
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, _, cx| {
        workspace.update(cx, |ws, cx| {
            let list = ws.sets.running.as_ref().unwrap().list.clone();
            list.update(cx, |list, cx| list.clear_selection(cx));
        })
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!t.has_dialog(cx), "the confirmation closed");
    let said = t
        .workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
    assert!(
        said.as_deref()
            .is_some_and(|s| s.contains("changed since it was reviewed")),
        "{said:?}"
    );
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0);
}

/// Waits for the unsaved-set question and checks what it offers.
async fn asked_about_unsaved_set(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |window, cx| {
        workspace
            .update(cx, |ws, cx| ws.view_state(window, cx).dialog)
            .is_some_and(|dialog| dialog.title == "Leave this unsaved set?")
    })
    .await;
}

fn set_is_open(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace.read_with(cx, |ws, _| ws.sets.is_open())
}

// #766, #1220: closing a set opened together asks first; Keep open keeps it, Enter saves and
// keeps it too, and only the Discard button closes it.
#[gpui_kit::test]
async fn leaving_an_unsaved_set_asks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    open_both(cx, &t).await;
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    asked_about_unsaved_set(cx, &t).await;
    t.press(cx, "escape");
    answered(cx, &t).await;
    assert!(set_is_open(cx, &t), "Keep open keeps the set");
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    asked_about_unsaved_set(cx, &t).await;
    t.click(cx, "alternative");
    answered(cx, &t).await;
    assert!(!set_is_open(cx, &t), "Discard closes it");
}

// #1220: Enter never discards an unsaved set. It answers Save..., which keeps the set open and
// unsaved and puts the cursor in the bar's name field.
#[gpui_kit::test]
async fn enter_keeps_an_unsaved_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    open_both(cx, &t).await;
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    asked_about_unsaved_set(cx, &t).await;
    let workspace = t.workspace.clone();
    let asked = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).dialog)
        })
        .unwrap()
        .expect("a dialog is open");
    assert_eq!(asked.buttons, ["Save\u{2026}", "Keep open"]);
    assert!(
        t.find(cx, "alternative").is_some(),
        "Discard is its own button"
    );
    // A key pressed as the question appears answers nothing.
    crate::ui::confirm_keys::settle(cx, t.window);
    t.press(cx, "enter");
    answered(cx, &t).await;
    cx.run_until_parked();
    assert!(set_is_open(cx, &t), "Enter keeps the set");
    assert!(
        t.workspace.read_with(cx, |ws, _| ws.sets.is_unsaved()),
        "Enter saves nothing by itself"
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |window, cx| {
        let input = workspace.read(cx).sets.bar_name_input.clone();
        gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window)
    })
    .await;
}

// #762, #766: a set opened together is saved from its own bar, after which leaving asks nothing.
#[gpui_kit::test]
async fn an_open_set_is_saved_from_its_bar(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    open_both(cx, &t).await;
    assert!(t.find(cx, "save-open-set").is_some(), "the bar offers Save");
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "pair" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.is_unsaved() && !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    assert_eq!(saved_names(cx, &t), ["pair"]);
    assert!(t.settings_toml().contains("pair"));
    assert!(t.find(cx, "save-open-set").is_none(), "saved: no Save left");
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    assert!(!set_is_open(cx, &t), "a saved set closes without asking");
}

// #767: saving chosen clusters leaves choosing mode.
#[gpui_kit::test]
async fn saving_chosen_clusters_leaves_choosing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    save_both(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert!(!ws.sets.picking(), "choosing is off after the save");
        assert!(ws.sets.picked.is_empty());
    });
}

// #759, #1068: with a set open the namespace actions change the set's own filter and never a
// cluster's saved one.
#[gpui_kit::test]
async fn an_open_sets_namespace_actions_change_only_its_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    open_both(cx, &t).await;
    let set_filter = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            ws.sets
                .running
                .as_ref()
                .unwrap()
                .list
                .read(cx)
                .namespaces()
                .to_vec()
        })
    };
    for (action, args) in [
        ("workspace::SetNamespaces", json!({ "namespaces": ["a"] })),
        ("workspace::ToggleNamespace", json!({ "namespace": "b" })),
        ("workspace::AddNamespace", json!({ "namespace": "c" })),
    ] {
        t.dispatch(cx, action, args).unwrap();
    }
    assert_eq!(set_filter(cx), ["a", "b", "c"]);
    for cluster in ["kind-alpha", "kind-beta"] {
        let own = t
            .workspace
            .read_with(cx, |ws, _| ws.namespace_filter_of(&cluster.to_owned()));
        assert!(own.is_empty(), "{cluster}: {own:?}");
    }
}

// #760: clicking a cluster outside the set leaves it, also when that cluster is already active,
// and the main area shows that cluster again instead of an empty page.
#[gpui_kit::test]
async fn clicking_the_active_non_member_leaves_the_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
            ("kind-gamma", servers.silent.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({ "cluster": "kind-gamma" }),
    )
    .unwrap();
    open_both(cx, &t).await;
    assert!(set_is_open(cx, &t));
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({ "cluster": "kind-gamma" }),
    )
    .unwrap();
    asked_about_unsaved_set(cx, &t).await;
    t.click(cx, "alternative");
    answered(cx, &t).await;
    assert!(!set_is_open(cx, &t), "the set closed");
    assert!(t.find(cx, "cluster-set-view").is_none());
}

// #834: leaving an unsaved set by a cluster outside it, with an edit unapplied, asks about the
// edit once and then the set once: Discard on the edit does not bring the first question back.
#[gpui_kit::test]
async fn leaving_an_unsaved_set_with_an_edit_asks_each_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
            ("kind-gamma", servers.silent.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    select_row(cx, &t, "kind-beta");
    cx.run_until_parked();
    let detail = t.detail(cx).expect("the row's detail");
    type_edit(cx, &t, &detail, "default", "web");
    assert!(has_edit(cx, &detail));

    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({ "cluster": "kind-gamma" }),
    )
    .unwrap();
    asked(cx, &t).await;
    t.click(cx, "ok");
    asked_about_unsaved_set(cx, &t).await;
    t.click(cx, "alternative");
    answered(cx, &t).await;
    cx.run_until_parked();
    assert!(!set_is_open(cx, &t), "the set closed");
    assert!(t.find(cx, "cluster-set-view").is_none());
}

// #767: Return in the set name field saves, as the Save Set button does.
#[gpui_kit::test]
async fn return_in_the_name_field_saves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    pick(cx, &t, "kind-alpha");
    pick(cx, &t, "kind-beta");
    let input = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.name_input.clone());
    cx.update_window(t.window, |_, window, cx| {
        input.update(cx, |input, cx| input.set_value("pair", window, cx));
        input.update(cx, |_, cx| {
            cx.emit(gpui_kit::component::input::InputEvent::PressEnter {
                secondary: false,
                shift: false,
            })
        });
    })
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).sets.saved.is_empty()
    })
    .await;
    assert_eq!(saved_names(cx, &t), ["pair"]);
}

/// What the set's state says is wrong with `cluster`, as the automation channel reads it.
fn member_note(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        let open = ws.sets_view_state(cx).open.expect("an open set");
        open.members
            .into_iter()
            .find(|m| m.cluster == cluster)
            .expect("a member")
            .note
    })
}

fn report(cluster: &str, status: MemberStatus, paused: bool) -> MemberReport {
    MemberReport {
        cluster: cluster.into(),
        status,
        paused,
    }
}

/// Where keyboard focus is, as drawn now.
fn focus_now(cx: &mut TestAppContext, t: &TestWorkspace) -> Focus {
    cx.run_until_parked();
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
    .focus
}

/// Presses Tab until `done` holds, at most once round the panes.
fn tab_until(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) -> bool {
    (0..16).any(|_| {
        t.press(cx, "tab");
        done(cx)
    })
}

#[gpui_kit::test]
async fn tab_and_focus_recovery_reach_the_large_set_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = open_prod_set(cx, dir.path(), 6).await;
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    let ring = "set-dashboard-focus-ring";
    t.wait_for_element(cx, ring).await;
    t.press(cx, "tab");
    assert!(t.find(cx, ring).is_none());
    t.press(cx, "shift-tab");
    assert!(t.find(cx, ring).is_some());
    t.press(cx, "shift-tab");
    assert!(t.find(cx, ring).is_none());
    t.press(cx, "tab");
    assert!(t.find(cx, ring).is_some());
    t.focus_workspace(cx);
    cx.update_window(t.window, |_, window, cx| {
        t.workspace
            .update(cx, |ws, cx| ws.recover_focus(window, cx));
    })
    .unwrap();
    cx.run_until_parked();
    assert!(t.find(cx, ring).is_some());
}

// covers UP-33 (#1075): the set view is in the Tab cycle: its list, ringed while it has focus,
// and its dashboard in the list's place.
#[gpui_kit::test]
async fn tab_reaches_the_set_list_and_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t.focus_workspace(cx);
    assert!(tab_until(cx, &t, |cx| focus_now(cx, &t) == Focus::List));
    assert!(t.find(cx, "combined-list-focus-ring").is_some());
    t.press(cx, "tab");
    assert_ne!(focus_now(cx, &t), Focus::List);
    assert!(t.find(cx, "combined-list-focus-ring").is_none());
    t.press(cx, "shift-tab");
    assert_eq!(focus_now(cx, &t), Focus::List);

    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert_eq!(focus_now(cx, &t), Focus::Overview);
    assert!(t.find(cx, "set-dashboard-focus-ring").is_some());
    t.press(cx, "tab");
    assert_ne!(focus_now(cx, &t), Focus::Overview);
    t.press(cx, "shift-tab");
    assert_eq!(focus_now(cx, &t), Focus::Overview);
}

// #1166: an open set follows its members' telemetry alone, in its list and in its dashboard.
#[gpui_kit::test]
async fn a_set_follows_only_its_members_telemetry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let followers = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        ["kind-alpha", "kind-beta", "elsewhere"]
            .map(|cluster| core.telemetry_followers_for_tests(cluster))
    };
    let [(_, all), ..] = followers(cx);
    open_both(cx, &t).await;
    let [alpha, beta, other] = followers(cx);
    assert_eq!((other, alpha.1), ((0, all), all), "the list");
    assert!(alpha.0 > 0 && beta.0 > 0, "the list");

    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    assert_eq!(
        followers(cx),
        [(alpha.0 + 1, all), (beta.0 + 1, all), (0, all)],
        "the dashboard"
    );
}

// covers UP-33 (#1075): with no member able to show rows, Tab reaches the block that stands in
// for the list, and Down moves to its buttons.
#[gpui_kit::test]
async fn tab_reaches_the_signed_out_members(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![signed_out("kind-alpha"), signed_out("kind-beta")],
    )
    .await;
    t.wait_for_element(cx, "set-members-empty").await;
    let within = |cx: &mut TestAppContext| {
        focus_now(cx, &t);
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            let around = workspace.read(cx).set_members_focus.clone();
            (
                around.is_focused(window),
                around.contains_focused(window, cx),
            )
        })
        .unwrap()
    };
    t.focus_workspace(cx);
    assert!(
        tab_until(cx, &t, |cx| within(cx).0),
        "Tab reaches the block"
    );
    assert!(t.find(cx, "set-members-focus-ring").is_some());
    t.press(cx, "down");
    assert_eq!(within(cx), (false, true), "on one of its buttons");
    assert!(t.find(cx, "set-members-focus-ring").is_none());
    t.press(cx, "tab");
    assert!(!within(cx).1);
}

fn signed_out(cluster: &str) -> MemberReport {
    let reason = SafeErrorText::reduced("expired");
    report(cluster, MemberStatus::SignInNeeded { reason }, false)
}

fn failed(cluster: &str) -> MemberReport {
    failed_until(cluster, FailedNext::Retry)
}

/// `cluster`'s connection failed, and `next` brings it back.
fn failed_until(cluster: &str, next: FailedNext) -> MemberReport {
    let error = SafeErrorText::reduced("refused");
    report(cluster, MemberStatus::Failed { error, next }, false)
}

/// The empty-state block's rows as `(cluster, cause line, action label)`.
fn empty_block(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> Option<Vec<(String, &'static str, Option<&'static str>)>> {
    t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref()?;
        Some(
            ws.set_empty_state(run, cx)?
                .into_iter()
                .map(|l| {
                    (
                        l.cluster,
                        l.cause.line(),
                        l.cause.action().map(|a| a.label()),
                    )
                })
                .collect(),
        )
    })
}

async fn open_with_reports(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    reports: Vec<MemberReport>,
) -> TestWorkspace {
    let t = open_quiet_workspace(cx, dir).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t.workspace
        .update(cx, |ws, cx| ws.set_member_reports(reports, cx));
    cx.run_until_parked();
    t
}

#[gpui_kit::test]
async fn no_member_signed_in_shows_one_row_each_instead_of_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![signed_out("kind-alpha"), signed_out("kind-beta")],
    )
    .await;
    assert_eq!(
        empty_block(cx, &t).unwrap(),
        [
            ("kind-alpha".into(), "Sign-in needed", Some("Sign In")),
            ("kind-beta".into(), "Sign-in needed", Some("Sign In")),
        ]
    );
    t.wait_for_element(cx, "set-members-empty").await;
    assert_eq!(
        t.label(cx, "set-member-empty-kind-alpha").as_deref(),
        Some("kind-alpha: Sign-in needed")
    );
    assert!(t.label(cx, "set-member-action-kind-beta").is_some());
    // The chips, the empty table and the footer are gone with the list.
    assert!(t.find(cx, "combined-members").is_none());
    assert!(t.find(cx, "combined-kind-note").is_none());
    // No consent toggle, no command, no per-member header chip.
    assert!(t.find(cx, "background-sign-in-row-kind-alpha").is_none());
    assert!(t.find(cx, "set-member-kind-alpha").is_none());
}

// A member's Sign in asks the core to sign that member in once, bound to the member as the set
// admitted it; it selects nothing. Here the core's own member is not waiting for a sign-in, so
// it refuses, and the set says why.
#[gpui_kit::test]
async fn sign_in_asks_the_core_for_that_member_and_selects_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![signed_out("kind-alpha"), signed_out("kind-beta")],
    )
    .await;
    let active = t.workspace.read_with(cx, |ws, cx| {
        ws.model
            .read(cx)
            .active_cluster()
            .map(|c| c.info.name.clone())
    });
    t.wait_for_element(cx, "set-member-action-kind-beta").await;

    t.click(cx, "set-member-action-kind-beta");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.error.is_some()
    })
    .await;

    let (error, now) = t.workspace.read_with(cx, |ws, cx| {
        (
            ws.sets.error.clone(),
            ws.model
                .read(cx)
                .active_cluster()
                .map(|c| c.info.name.clone()),
        )
    });
    let error = error.expect("the core answered");
    assert!(error.contains("kind-beta"), "{error}");
    assert_eq!(now, active, "nothing was selected");
}

// Beside a working member, the signed-out member's chip keeps its filter toggle, and its
// "Sign-in needed" is a control of its own that asks the core to sign it in.
#[gpui_kit::test]
async fn a_chips_sign_in_is_its_own_control(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(cx, dir.path(), vec![signed_out("kind-beta")]).await;
    t.wait_for_element(cx, "member-sign-in-kind-beta").await;
    assert_eq!(
        t.label(cx, "member-sign-in-kind-beta").as_deref(),
        Some("Sign In")
    );

    t.click(cx, "member-sign-in-kind-beta");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.error.is_some()
    })
    .await;
    let error = t.workspace.read_with(cx, |ws, _| ws.sets.error.clone());
    assert!(
        error.is_some_and(|e| e.contains("kind-beta")),
        "the core answered"
    );
}

// #1423: beside a working member a failed one has a Retry of its own. It asks the core for that
// member, keeps the set and its filter, and goes once the member connects.
#[gpui_kit::test]
async fn a_failed_member_beside_a_working_one_is_retried_in_the_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(cx, dir.path(), vec![failed("kind-beta")]).await;
    t.wait_for_element(cx, "member-retry-kind-beta").await;
    assert_eq!(
        t.label(cx, "member-retry-kind-beta").as_deref(),
        Some("Retry kind-beta")
    );
    assert!(t.find(cx, "member-retry-kind-alpha").is_none());
    let active = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let active = ws.model.read(cx).active_cluster();
            active.map(|c| c.info.name.clone())
        })
    };
    let before = active(cx);

    t.click(cx, "member-retry-kind-beta");
    cx.run_until_parked();
    assert_eq!(active(cx), before, "nothing is selected");
    t.workspace.read_with(cx, |ws, cx| {
        let shown = ws.model.read(cx).keep_watching("kind-beta");
        let definition = shown.and_then(|view| view.definition);
        assert!(definition.is_some());
        assert_eq!(
            ws.sets.retried,
            [("kind-beta".to_owned(), definition)],
            "the core was asked once, for the definition shown"
        );
        let run = ws.sets.running.as_ref().expect("the set stays open");
        assert_eq!(run.members.len(), 2);
        assert!(run.list.read(cx).query.clusters.is_empty(), "no filter");
    });

    let live = report("kind-beta", MemberStatus::Live, false);
    t.workspace
        .update(cx, |ws, cx| ws.set_member_reports(vec![live], cx));
    cx.run_until_parked();
    assert!(t.find(cx, "member-retry-kind-beta").is_none());
}

// #1423: the cards of the set's dashboard say what keeps a member from being read, and offer
// what the list offers for it.
#[gpui_kit::test]
async fn dashboard_cards_offer_retry_and_sign_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![
            report("kind-alpha", MemberStatus::Live, false),
            failed("kind-beta"),
        ],
    )
    .await;
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "set-card-retry-kind-beta").await;
    t.wait_for_element(cx, "set-card-note-kind-beta").await;
    assert_eq!(
        t.label(cx, "set-card-note-kind-beta").as_deref(),
        Some("Connection failed: refused.")
    );
    assert!(t.find(cx, "set-card-retry-kind-alpha").is_none());
    assert!(t.find(cx, "set-card-sign-in-kind-beta").is_none());

    // Signed out: the one-time Sign In, bound as the chip's is, says what it runs.
    t.workspace.update(cx, |ws, cx| {
        ws.set_member_reports(vec![signed_out("kind-beta")], cx)
    });
    t.wait_for_element(cx, "set-card-sign-in-kind-beta").await;
    assert!(t.find(cx, "set-card-retry-kind-beta").is_none());
    t.click(cx, "set-card-sign-in-kind-beta");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.error.is_some()
    })
    .await;
    let error = t.workspace.read_with(cx, |ws, _| ws.sets.error.clone());
    assert!(error.unwrap().contains("kind-beta"), "the core answered");

    // A failed one whose sign-in nothing lets run needs its Sign In, not a Retry, and one ended
    // until it is selected needs that.
    for (next, offered) in [
        (FailedNext::SignIn, "set-card-sign-in-kind-beta"),
        (FailedNext::Select, "set-card-select-kind-beta"),
    ] {
        t.workspace.update(cx, |ws, cx| {
            ws.set_member_reports(vec![failed_until("kind-beta", next)], cx)
        });
        t.wait_for_element(cx, offered).await;
        assert!(t.find(cx, "set-card-retry-kind-beta").is_none(), "{next:?}");
        let retry = t.dispatch(
            cx,
            "cluster_sets::RetrySetMember",
            json!({ "cluster": "kind-beta" }),
        );
        assert!(retry.is_err(), "{next:?}");
    }

    // A paused member offers nothing.
    t.workspace.update(cx, |ws, cx| {
        ws.set_member_reports(vec![report("kind-beta", MemberStatus::Live, true)], cx)
    });
    cx.run_until_parked();
    for action in ["retry", "sign-in", "select"] {
        let id = format!("set-card-{action}-kind-beta");
        assert!(
            !cx.update_window(t.window, |_, window, _| window.try_find(id).is_some())
                .unwrap()
        );
    }
}

// ADR-0022: a member whose Sign in waits for another cluster's sign-in names it on its chip,
// with a Cancel in place of its Sign in, so no second click is spent while it waits.
#[gpui_kit::test]
async fn a_waiting_members_chip_names_the_sign_in_and_offers_cancel(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(cx, dir.path(), vec![signed_out("kind-beta")]).await;
    t.wait_for_element(cx, "member-sign-in-kind-beta").await;

    t.model.update(cx, |model, cx| {
        let wait = flint_core::SignInWait::Behind("kind-alpha".to_owned());
        model.set_sign_in_waits_for_test([("kind-beta".to_owned(), wait)].into());
        cx.notify();
    });

    t.wait_for_element(cx, "member-cancel-sign-in-kind-beta")
        .await;
    assert_eq!(
        t.label(cx, "member-sign-in-wait-kind-beta").as_deref(),
        Some("waiting for the sign-in of kind-alpha")
    );
    let sign_in = cx
        .update_window(t.window, |_, window, _| {
            window.try_find("member-sign-in-kind-beta").is_some()
        })
        .unwrap();
    assert!(!sign_in, "no Sign in while it waits");
}

#[gpui_kit::test]
async fn paused_members_keep_the_rows_their_watches_still_supply(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let paused = |c: &str| report(c, MemberStatus::Live, true);
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![paused("kind-alpha"), paused("kind-beta")],
    )
    .await;
    // The pause says why in the model; the list stays while it still holds rows.
    assert_eq!(empty_block(cx, &t), None);
}

#[gpui_kit::test]
async fn failed_members_are_listed_with_retry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![failed("kind-alpha"), failed("kind-beta")],
    )
    .await;
    assert_eq!(
        empty_block(cx, &t).unwrap(),
        [
            ("kind-alpha".into(), "Connection failed", Some("Retry")),
            ("kind-beta".into(), "Connection failed", Some("Retry")),
        ]
    );
}

#[gpui_kit::test]
async fn mixed_causes_each_get_their_own_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(
        cx,
        dir.path(),
        vec![signed_out("kind-alpha"), failed("kind-beta")],
    )
    .await;
    let rows = empty_block(cx, &t).unwrap();
    assert_eq!(rows[0].2, Some("Sign In"));
    assert_eq!(rows[1].2, Some("Retry"));
}

#[gpui_kit::test]
async fn a_signed_out_member_beside_a_working_one_is_only_a_chip(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_with_reports(cx, dir.path(), vec![signed_out("kind-beta")]).await;
    assert_eq!(empty_block(cx, &t), None, "kind-alpha can still show rows");
    let (signed_out, note) = t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        (
            ws.signed_out_members(run, cx),
            run.list.read(cx).kind_note().map(str::to_owned),
        )
    });
    assert_eq!(
        signed_out,
        std::collections::HashSet::from(["kind-beta".to_owned()])
    );
    // No "not confirmed" footer for the sign-in cause.
    assert!(
        note.as_deref().is_none_or(|n| !n.contains("kind-beta")),
        "{note:?}"
    );
    assert!(t.find(cx, "set-members-empty").is_none());
    assert!(t.find(cx, "background-sign-in-row-kind-beta").is_none());
    assert!(
        t.find(cx, "set-member-kind-beta").is_none(),
        "no header chip"
    );
}

// "Watch Set" turns Keep Watching on for a member whose credential runs nothing, and skips one
// whose sign-in runs a command without its own consent, saying so: watching a set grants no
// sign-in consent (#1067). The bar shows each member's watch and alert state.
#[gpui_kit::test]
async fn watching_a_set_skips_a_member_without_its_own_sign_in_consent(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
        ];
        let yaml = kubeconfig_yaml(&contexts)
            .replace(
                "context: {cluster: \"c1-kind-beta\", user: u}",
                "context: {cluster: \"c1-kind-beta\", user: p}",
            )
            .replace(
                "contexts:\n",
                "- name: p\n  user:\n    exec:\n      apiVersion: \
                 client.authentication.k8s.io/v1\n      command: /usr/bin/false\n      \
                 interactiveMode: Never\ncontexts:\n",
            );
        std::fs::write(&path, yaml).unwrap();
        vec![path]
    })
    .await;
    open_both(cx, &t).await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let m = model.read(cx);
        ["kind-alpha", "kind-beta"]
            .iter()
            .all(|c| m.keep_watching(c).is_some_and(|v| v.definition.is_some()))
    })
    .await;
    t.wait_for_element(cx, "watch-cluster-set").await;
    assert_eq!(
        t.label(cx, "set-member-watch-kind-alpha").as_deref(),
        Some("kind-alpha: not watched")
    );

    t.dispatch(cx, "cluster_sets::WatchClusterSet", Value::Null)
        .unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .keep_watching("kind-alpha")
            .is_some_and(|v| v.saved)
    })
    .await;
    // The core's answer, not the request: what it saved, and each member skipped with why.
    let answered = format!(
        "Keep Watching turned on for kind-alpha. kind-beta skipped: {}.",
        crate::ui::set_watch::NEEDS_OWN_CONSENT
    );
    t.wait_for_label(cx, "set-watch-note", &answered).await;
    let beta = t
        .model
        .read_with(cx, |m, _| m.keep_watching("kind-beta").cloned())
        .unwrap();
    assert!(!beta.saved && beta.session.is_none(), "{beta:?}");
    assert_eq!(
        beta.sign_in,
        flint_core::keep_watching::BackgroundSignIn::Off,
        "no consent was given"
    );
    // Alerts turn on once a cluster is kept watching. Its server never answers, so its kept
    // connection is still being made: the set bar says so, as the sidebar does (#1261).
    t.wait_for_label(
        cx,
        "set-member-watch-kind-alpha",
        "kind-alpha: connecting… · alerts on, but not now",
    )
    .await;

    // Turned off from the cluster afterwards: the note no longer says what is so, and goes.
    t.model.update(cx, |m, _| {
        m.set_keep_watching("kind-alpha".to_owned(), None)
    });
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("set-watch-note").is_none()
    })
    .await;
    assert!(
        !t.model
            .read_with(cx, |m, _| m.keep_watching("kind-alpha").map(|v| v.saved))
            .unwrap_or(true)
    );
}

#[path = "workspace_set_row_menu_tests.rs"]
mod row_menu_tests;

#[path = "workspace_set_home_problem_tests.rs"]
mod home_problem_tests;

/// Two clusters on fake APIs, connected by selecting each in turn with no set open, and Home
/// showing `web`'s problem on both: a fleet action from Home's problem list.
struct HomeProblem {
    t: TestWorkspace,
    alpha_writes: Arc<AtomicUsize>,
    beta_writes: Arc<AtomicUsize>,
    hold_alpha: Arc<AtomicBool>,
    _apis: (LocalApi, LocalApi),
}

/// The card of `cluster` on `server`, its feed reading a short `demo/web` Deployment there.
fn home_card(cluster: &str, server: &str) -> crate::ui::home::HomeCard {
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = cluster.into();
    snapshot.problems = vec![Problem {
        id: ProblemId {
            cluster: cluster.into(),
            kind: ProblemKind::WorkloadShort,
            subject: ProblemSubject::Workload {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: "web".into(),
                uid: None,
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }]
    .into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: cluster.into(),
                shown: cluster.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server: server.into(),
                thresholds: Default::default(),
            },
            status: flint_core::keep_watching::KeepWatching::Watching,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    // Read from no feed the core runs, so Home keeps it.
    card.card.feed = None;
    card
}

async fn home_with_problem(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    connected: &[&'static str],
) -> HomeProblem {
    home_with_problem_also_on(cx, dir, connected, &[]).await
}

/// [`home_with_problem`], with the problem also on each of `others`: contexts kept watching at
/// servers that never answer, never connected, so nothing can be sent there.
async fn home_with_problem_also_on(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    connected: &[&'static str],
    others: &'static [&'static str],
) -> HomeProblem {
    let (alpha_api, beta_api) = (LocalApi::start(&[]), LocalApi::start(&[]));
    let unanswered = |cluster: &str| format!("https://{cluster}.invalid:6443");
    let hold_alpha = Arc::new(AtomicBool::new(false));
    let (alpha_url, alpha_writes) = counting_proxy_holding(&alpha_api.url, hold_alpha.clone());
    let (beta_url, beta_writes) = counting_proxy(&beta_api.url);
    let urls = (alpha_url.clone(), beta_url.clone());
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        let other_urls: Vec<(&str, String)> = others
            .iter()
            .map(|cluster| (*cluster, unanswered(cluster)))
            .collect();
        let mut contexts = vec![("kind-alpha", &*urls.0), ("kind-beta", &*urls.1)];
        contexts.extend(other_urls.iter().map(|(c, u)| (*c, u.as_str())));
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    for cluster in connected {
        t.dispatch(
            cx,
            "workspace::SelectCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            model
                .read(cx)
                .discovered(cluster)
                .is_some_and(|d| d.discovery.is_some())
        })
        .await;
    }
    let views = ["kind-alpha", "kind-beta"]
        .into_iter()
        .chain(others.iter().copied())
        .map(|cluster| {
            let view = flint_core::keep_watching::KeepWatchView {
                status: flint_core::keep_watching::KeepWatching::Watching,
                sign_in: flint_core::keep_watching::BackgroundSignIn::NotNeeded,
                command: None,
                shown_sign_in: None,
                definition: Some(1),
                refusal: None,
                may_need_browser: false,
                waiting_turn: false,
                feed_up: false,
                connect_failure: None,
                retry_at: None,
                session: None,
                saved: true,
                route: None,
                grant_route: None,
                credential: None,
            };
            (cluster.to_owned(), view)
        })
        .collect();
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views);
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    let mut cards = vec![
        home_card("kind-alpha", &alpha_url),
        home_card("kind-beta", &beta_url),
    ];
    cards.extend(others.iter().map(|c| home_card(c, &unanswered(c))));
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(cards, cx));
    cx.run_until_parked();
    HomeProblem {
        t,
        alpha_writes,
        beta_writes,
        hold_alpha,
        _apis: (alpha_api, beta_api),
    }
}

const HOME_RESTART: &str = "home-fleet-restart-deployments-4:demo-3:web";

/// Waits for the one dialog with an OK and returns what it says.
async fn wait_for_plan(cx: &mut TestAppContext, t: &TestWorkspace) -> confirm::DialogText {
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .expect("the plan")
}

/// Performs Home's restart of `web`, as drawn, as a click on it does, keeps every cluster its
/// target list offers, and waits for the plan.
/// The entry sits under the problem list, below the test window's fold.
async fn offer_home_restart(cx: &mut TestAppContext, t: &TestWorkspace) -> confirm::DialogText {
    perform_home_restart(cx, t);
    keep_restart_targets(cx, t).await
}

fn perform_home_restart(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(t.find(cx, HOME_RESTART).is_some(), "Home draws it");
    let drawn = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_fleet_for_test(false, cx))
        .expect("offered");
    cx.update_window(t.window, |_, window, cx| {
        crate::ui::registry::perform(&drawn, window, cx)
    })
    .unwrap()
    .unwrap();
}

// covers UP-103: a workload whose problem Home shows on two connected clusters is restarted on
// both from Home, after the same dry run on each and one confirmation as from a cluster set,
// with no set opened.
#[gpui_kit::test]
async fn home_restarts_a_workload_on_the_clusters_its_problem_is_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    assert_eq!(
        t.label(cx, "home-fleet-deployments-4:demo-3:web")
            .as_deref(),
        Some("Deployment demo/web on kind-alpha and kind-beta")
    );
    let plan = offer_home_restart(cx, t).await;
    assert_eq!(plan.title, "Restart web on 2 of 2 clusters?");
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 1, "its dry run");
    assert!(!set_is_open(cx, t), "no set was opened");
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 2);
}

// covers UP-103: a cluster Home shows the problem on but that is not connected is left out with
// why before any request, and the other still runs.
#[gpui_kit::test]
async fn home_leaves_a_cluster_that_is_not_connected_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha"]).await;
    let t = &home.t;
    let plan = offer_home_restart(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 2 clusters?");
    assert!(
        plan.text
            .contains("kind-beta: left out: kind-beta is not connected"),
        "{}",
        plan.text
    );
    t.click(cx, "ok");
    t.wait_for_label(cx, ("fleet-result", 0usize), "kind-alpha: rolled out")
        .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0, "sent nothing");
}

// covers #1152, UP-103: with none of its clusters connected, and none read by a live background
// connection, Home's fleet actions are disabled, saying why and how to connect one. A Scale
// dispatched anyway has nothing to run, says so in Scale's words, and sends nothing.
#[gpui_kit::test]
async fn home_disables_fleet_actions_when_no_cluster_can_be_changed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &[]).await;
    let t = &home.t;
    for scale in [false, true] {
        let why = t
            .workspace
            .read_with(cx, |ws, cx| ws.home_fleet_for_test(scale, cx))
            .unwrap_err();
        assert!(
            why.starts_with("none of these clusters can be changed now")
                && why
                    .contains("kind-alpha is not being read in the background now: select it once")
                && why.contains("kind-beta is not being read in the background now"),
            "{why}"
        );
    }
    let args = json!({
        "action": "scale", "kind": "deployments", "namespace": "demo", "name": "web",
        "clusters": ["kind-alpha", "kind-beta"],
    });
    t.dispatch(cx, "workspace::FleetFromHomeProblem", args)
        .unwrap();
    let plan = wait_for_plan(cx, t).await;
    // A Scale click says scale in every dialog it opens.
    assert_eq!(plan.title, "Nothing to scale for web");
    assert!(
        plan.text
            .contains("kind-beta: left out: kind-beta is not connected"),
        "{}",
        plan.text
    );
    t.click(cx, "ok");
    cx.run_until_parked();
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 0);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
}

// covers #1152, UP-103: with the problem on more clusters than a run takes, the click asks which
// of them to act on first, the ones that can be changed chosen and the others saying why not;
// more than five or fewer than two can't go on. The ones chosen then get the usual review, plan
// and run, and nothing reaches the others.
#[gpui_kit::test]
async fn home_asks_which_clusters_when_more_than_a_run_takes(cx: &mut TestAppContext) {
    const OTHERS: &[&str] = &["kind-c", "kind-d", "kind-e", "kind-f"];
    let dir = tempfile::tempdir().unwrap();
    let home =
        home_with_problem_also_on(cx, dir.path(), &["kind-alpha", "kind-beta"], OTHERS).await;
    let t = &home.t;
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let label = t.label(cx, HOME_RESTART).unwrap_or_default();
    assert!(
        label.starts_with("Restart on Up to 5 of 6 Clusters…"),
        "{label}"
    );
    let drawn = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_fleet_for_test(false, cx))
        .expect("offered");
    assert_eq!(drawn.clusters.len(), 6);
    cx.update_window(t.window, |_, window, cx| {
        crate::ui::registry::perform(&drawn, window, cx)
    })
    .unwrap()
    .unwrap();
    wait_for_dialog(cx, t, "Restart web: choose up to 5 clusters").await;
    assert_eq!(
        home.alpha_writes.load(Ordering::SeqCst),
        0,
        "nothing reviewed yet"
    );
    let says = t
        .label(cx, ("fleet-target-says", 2usize))
        .unwrap_or_default();
    assert!(
        says.contains("kind-c is not being read in the background now"),
        "{says}"
    );
    let checked =
        |cx: &mut TestAppContext, i: usize| t.find(cx, ("fleet-target", i)).unwrap().checked();
    assert_eq!(checked(cx, 0), Some(true));
    assert_eq!(checked(cx, 1), Some(true));
    assert_eq!(checked(cx, 2), Some(false));
    // Leaving beta out leaves too few to go on.
    t.click(cx, ("fleet-target", 1usize));
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "confirm-footer-note").as_deref(),
        Some("Choose at least 2 clusters.")
    );
    t.click(cx, "ok");
    cx.run_until_parked();
    let shown = cx
        .update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
        .map(|d| d.title);
    assert_eq!(
        shown.as_deref(),
        Some("Restart web: choose up to 5 clusters")
    );
    // One that can't be changed can't be chosen.
    t.click(cx, ("fleet-target", 2usize));
    cx.run_until_parked();
    assert_eq!(checked(cx, 2), Some(false));
    t.click(cx, ("fleet-target", 1usize));
    cx.run_until_parked();
    t.click(cx, "ok");
    // Chosen once: the plan comes next, with no second list to answer.
    let plan = wait_for_dialog(cx, t, "Restart web on 2 of 2 clusters?").await;
    assert!(
        plan.text.contains("Runs on: kind-alpha, kind-beta"),
        "{}",
        plan.text
    );
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 2);
}

/// Home showing `web`'s problem on `kind-alpha` and `kind-beta`, both only kept watching by the
/// core, their feeds up, and no cluster selected. With `plugin`, `kind-beta` signs in with that
/// program, which the test agrees to once for its feed, as its home card's Sign in does.
async fn home_only_watched(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    plugin: Option<&std::path::Path>,
) -> HomeProblem {
    use flint_core::keep_watching::KeepWatching;
    let home = home_with_problem(cx, dir, &[]).await;
    let t = &home.t;
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    if let Some(program) = plugin {
        let path = dir.join("kubeconfig");
        let text = std::fs::read_to_string(&path).unwrap();
        let (before, contexts) = text.split_once("contexts:\n").unwrap();
        let beta = "cluster: \"c1-kind-beta\", user: ";
        assert!(contexts.contains(beta), "{text}");
        let contexts = contexts.replace(&format!("{beta}u"), &format!("{beta}p"));
        let user = format!(
            "- name: p\n  user:\n    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      \
             command: {}\n      interactiveMode: Never\n",
            program.display()
        );
        std::fs::write(&path, format!("{before}{user}contexts:\n{contexts}")).unwrap();
        core.reload_kubeconfig().await.unwrap();
    }
    for cluster in ["kind-alpha", "kind-beta"] {
        let view = core.keep_watching().await[cluster].clone();
        core.send(flint_core::Command::SetKeepWatching {
            cluster: cluster.to_owned(),
            definition: view.definition,
        });
        if cluster == "kind-beta" && plugin.is_some() {
            while core.keep_watching().await[cluster].status != KeepWatching::NeedsConfirming {
                cx.background_executor
                    .timer(std::time::Duration::from_millis(10))
                    .await;
            }
            let url = home_url(cx, t, cluster);
            let now = flint_core::sign_in_click::SignInClick::now();
            core.sign_in_watched(cluster, &url, view.definition, view.shown_sign_in, now)
                .await
                .unwrap();
        }
    }
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        ["kind-alpha", "kind-beta"].iter().all(|cluster| {
            model
                .read(cx)
                .keep_watching(cluster)
                .is_some_and(|view| view.feed_up && view.status == KeepWatching::Watching)
        })
    })
    .await;
    let cards = ["kind-alpha", "kind-beta"].map(|c| home_card(c, &home_url(cx, t, c)));
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(cards.into(), cx));
    cx.run_until_parked();
    home
}

/// Performs Home's fleet action on `web` as drawn now.
fn perform_home_fleet(cx: &mut TestAppContext, t: &TestWorkspace, scale: bool) {
    let drawn = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_fleet_for_test(scale, cx))
        .expect("offered");
    cx.update_window(t.window, |_, window, cx| {
        crate::ui::registry::perform(&drawn, window, cx)
    })
    .unwrap()
    .unwrap();
}

fn is_disconnected(state: &ConnectionState) -> bool {
    matches!(state, ConnectionState::Disconnected)
}

// covers #1176, #1152, UP-103: with both clusters only kept watching, Home connects them first,
// without selecting either, then reviews, plans and runs as ever, and lets go of them at the end.
#[gpui_kit::test]
async fn home_connects_the_clusters_it_only_watches_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    assert_eq!(
        t.label(cx, ("fleet-connect-says", 1usize)).as_deref(),
        Some("connected")
    );
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 0, "no review yet");
    press_only_ok(cx, t).await;
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 2 of 2 clusters?");
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "2 of 2 changed.")
        .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 2);
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }
    t.model
        .read_with(cx, |model, _| assert_eq!(model.active, None));
    assert!(!set_is_open(cx, t));
}

// covers #1176, UP-103: cancelling the connect step, or the plan after it, lets go of the
// clusters and leaves their watches; one left out of the step is left out of the plan. A Scale's
// step says scale.
#[gpui_kit::test]
async fn leaving_the_flow_lets_go_of_the_clusters_home_connected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    perform_home_fleet(cx, t, true);
    let step = wait_for_dialog(cx, t, "Scale web: connect its clusters").await;
    assert!(!step.text.to_lowercase().contains("restart"));
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    t.click(cx, "cancel");
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").is_empty())
        .await;

    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.click(cx, ("fleet-connect", 1usize));
    t.wait_for_label(cx, "confirm-footer-note", "1 of 2 connected.")
        .await;
    press_only_ok(cx, t).await;
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 2 clusters?");
    assert!(
        plan.text.contains("kind-beta: left out: you left it out"),
        "{}",
        plan.text
    );
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
    t.click(cx, "cancel");
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 1, "its dry run");
    let watched = t.model.read_with(cx, |model, _| {
        ["kind-alpha", "kind-beta"]
            .iter()
            .all(|c| model.keep_watching(c).is_some_and(|view| view.feed_up))
    });
    assert!(watched, "their watches run on");
}

/// A sign-in command in `dir` that notes each run, waits while `login-waits` exists and answers
/// with a token.
fn login_program(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let program = dir.join("login");
    let token = json!({
        "apiVersion": "client.authentication.k8s.io/v1", "kind": "ExecCredential",
        "status": {"token": "t"},
    });
    let dir = dir.display();
    let script = format!(
        "#!/bin/sh\necho run >> '{dir}/login-runs'\n\
         while [ -e '{dir}/login-waits' ]; do sleep 0.02; done\necho '{token}'\n"
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program
}

/// How often [`login_program`] in `dir` ran.
fn login_runs(dir: &std::path::Path) -> usize {
    let ran = std::fs::read_to_string(dir.join("login-runs")).unwrap_or_default();
    ran.lines().count()
}

/// Connects `clusters` for a fleet action of its own, as one whose window was closed still holds
/// them, and waits until this window shows them connected.
async fn held_by_another_action(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    clusters: &[&'static str],
) -> flint_core::fleet_connect::FleetConnection {
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let drawn = core.connection_identities().await;
    let targets = clusters
        .iter()
        .map(|cluster| flint_core::fleet_connect::FleetConnectTarget {
            cluster: (*cluster).to_owned(),
            connection: drawn[*cluster].clone(),
        })
        .collect();
    let held = core.connect_fleet(targets).await.unwrap();
    for cluster in clusters {
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
    }
    held
}

// covers UP-103: clusters that show connected only because another fleet action holds them (its
// window closed while it writes) are refused with why, not acted on with its connections. Once it
// is over they connect for this one.
#[gpui_kit::test]
async fn home_refuses_clusters_another_fleet_action_holds(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    let held = held_by_another_action(cx, t, &["kind-alpha", "kind-beta"]).await;
    perform_home_fleet(cx, t, false);
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .action_error()
            .is_some_and(|why| why.contains("Another fleet action holds its clusters"))
    })
    .await;
    assert_eq!(shown_title(cx, t), None);
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 0, "no review");

    drop(held);
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    t.click(cx, "cancel");
}

// covers UP-103: a cluster still connecting when the action was clicked is left out of it, though
// it is up by the time the replica count is confirmed: nothing asked whose connection that is.
#[gpui_kit::test]
async fn a_cluster_still_connecting_at_the_click_is_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    let set_beta = |cx: &mut TestAppContext, state: ConnectionState| {
        t.model.update(cx, |model, cx| {
            let beta = model
                .clusters
                .iter_mut()
                .find(|c| c.info.name == "kind-beta");
            let was = std::mem::replace(&mut beta.unwrap().state, state);
            cx.notify();
            was
        })
    };
    let up = set_beta(cx, ConnectionState::Connecting);
    perform_home_fleet(cx, t, true);
    let asks = wait_for_dialog(cx, t, "Scale web on these clusters").await;
    assert!(
        asks.text.contains("each of the 1 clusters"),
        "{}",
        asks.text
    );
    set_beta(cx, up);
    t.type_text(cx, "5");
    press_only_ok(cx, t).await;
    wait_for_dialog(cx, t, "Scale web to 5: choose the clusters").await;
    press_only_ok(cx, t).await;
    let plan = wait_for_dialog(cx, t, "Scale web to 5 on 1 of 2 clusters?").await;
    assert!(
        plan.text.contains("kind-beta is still connecting"),
        "{}",
        plan.text
    );
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
}

// covers UP-103: clusters the core connected just now, before this window showed them gone, stay
// connected through the review though no dialog asked for them.
#[gpui_kit::test]
async fn clusters_connected_without_the_dialog_are_held(cx: &mut TestAppContext) {
    use fleet_view::connect::{Next, next};
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    let opened = held_by_another_action(cx, t, &["kind-alpha", "kind-beta"]).await;
    let slots = opened.changes();
    cx.wait_for(t.window, WAIT, move |_, _| {
        slots
            .borrow()
            .iter()
            .all(|slot| slot.state == flint_core::fleet_connect::FleetSlotState::Connected)
    })
    .await;
    let Next::Review(reached) = next(false, Ok(opened)) else {
        panic!("nothing is waited for");
    };
    let connection = reached.connection.expect("held for the review");
    assert!(reached.left.is_empty());
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    core.reload_kubeconfig().await.unwrap();
    cx.run_until_parked();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
    }
    drop(connection);
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }
}

// covers UP-103: with one of two clusters gone by the time of Continue, the one that remains is
// reviewed, on the connection and row the person kept, though it is the only one Home shows.
#[gpui_kit::test]
async fn continue_reviews_the_one_cluster_that_remains(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    let alpha = home_url(cx, t, "kind-alpha");
    let path = dir.path().join("kubeconfig");
    let text = std::fs::read_to_string(&path).unwrap();
    let without: Vec<&str> = text
        .lines()
        .filter(|line| !line.contains("name: \"kind-beta\"") && !line.contains("c1-kind-beta\","))
        .collect();
    std::fs::write(&path, without.join("\n")).unwrap();
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    core.reload_kubeconfig().await.unwrap();
    t.wait_for_label(cx, "confirm-footer-note", "1 of 2 connected.")
        .await;
    assert_eq!(
        t.label(cx, ("fleet-connect-says", 1usize)).as_deref(),
        Some("left out: it is no longer in the kubeconfig")
    );
    t.workspace.update(cx, |ws, cx| {
        ws.show_home_cards_for_test(vec![home_card("kind-alpha", &alpha)], cx)
    });
    press_only_ok(cx, t).await;
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 2 clusters?");
    assert!(
        plan.text.contains("it is no longer in the kubeconfig"),
        "{}",
        plan.text
    );
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "1 of 2 changed, 1 left out.")
        .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
}

// The one that remains is held to what was kept too: changed in turn, it is refused.
#[gpui_kit::test]
async fn the_one_cluster_that_remains_is_held_to_what_was_kept(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.click(cx, ("fleet-connect", 1usize));
    t.wait_for_label(cx, "confirm-footer-note", "1 of 2 connected.")
        .await;
    // Moved on under the dialog, which goes by the core's word and not this window's.
    reconnect(cx, t, "kind-alpha");
    press_only_ok(cx, t).await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .action_error()
            .is_some_and(|why| why.contains("Home no longer shows"))
    })
    .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 0);
}

// covers UP-103: a cluster left out while its sign-in command runs is never connected by it, also
// once Continue went on to the review.
#[gpui_kit::test]
async fn a_cluster_left_out_of_the_step_never_signs_in(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let program = login_program(dir.path());
    let home = home_only_watched(cx, dir.path(), Some(&program)).await;
    let t = &home.t;
    let before = login_runs(dir.path());
    let waits = dir.path().join("login-waits");
    std::fs::write(&waits, "").unwrap();
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "Waiting for kind-beta.")
        .await;
    t.click(cx, "fleet-connect-sign-in-0");
    let ran = dir.path().to_owned();
    cx.wait_for(t.window, WAIT, move |_, _| login_runs(&ran) == before + 1)
        .await;

    t.click(cx, ("fleet-connect", 1usize));
    t.wait_for_label(cx, ("fleet-connect-says", 1usize), "left out")
        .await;
    t.wait_for_label(cx, "confirm-footer-note", "1 of 2 connected.")
        .await;
    press_only_ok(cx, t).await;
    std::fs::remove_file(&waits).unwrap();
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 2 clusters?");
    t.wait_for_state(cx, "kind-beta", is_disconnected).await;
    t.click(cx, "ok");
    t.wait_for_label(cx, "fleet-summary", "1 of 2 changed, 1 left out by you.")
        .await;
    t.model.read_with(cx, |model, _| {
        let beta = model.clusters.iter().find(|c| c.info.name == "kind-beta");
        assert!(is_disconnected(&beta.unwrap().state));
    });
    assert_eq!(login_runs(dir.path()), before + 1);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
}

// covers UP-103: a cluster whose connection ended under the open plan, with nothing about it
// changed, stops the confirmed run before any write, also to the cluster before it.
#[gpui_kit::test]
async fn a_connection_lost_under_the_plan_stops_the_run_from_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let program = login_program(dir.path());
    let home = home_only_watched(cx, dir.path(), Some(&program)).await;
    let t = &home.t;
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "Waiting for kind-beta.")
        .await;
    t.click(cx, "fleet-connect-sign-in-0");
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    press_only_ok(cx, t).await;
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 2 of 2 clusters?");
    // A cluster set takes nothing of that sign-in over: with no consent of its own it ends it.
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let pins = ["kind-alpha", "kind-beta"].map(|c| ClusterPin::new(c, home_url(cx, t, c)));
    core.open_running_set(pins.into()).await.unwrap();
    let alpha = home.alpha_writes.load(Ordering::SeqCst);
    let beta = home.beta_writes.load(Ordering::SeqCst);
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "0 of 2 changed, 2 not tried. Stopped: the connection of kind-beta ended.",
    )
    .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), alpha);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), beta);
}

// covers #1176, UP-103: a cluster that signs in with a command waits in the connect step for a
// click on a button naming it and the command, which runs it once; nothing runs before.
#[gpui_kit::test]
async fn a_watched_cluster_signs_in_from_the_connect_step(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let program = login_program(dir.path());
    let runs = || login_runs(dir.path());
    let home = home_only_watched(cx, dir.path(), Some(&program)).await;
    let t = &home.t;
    let before = runs();

    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "Waiting for kind-beta.")
        .await;
    let says = t.label(cx, "fleet-connect-sign-in-text-0").unwrap();
    assert!(
        says.contains("login once for kind-beta.") && says.contains("Nothing is saved"),
        "{says}"
    );
    // Neither OK nor a tick runs it.
    t.click(cx, "ok");
    t.click(cx, ("fleet-connect", 1usize));
    t.wait_for_label(cx, "confirm-footer-note", "1 of 2 connected.")
        .await;
    assert!(t.find(cx, "fleet-connect-sign-in-0").is_none());
    t.click(cx, ("fleet-connect", 1usize));
    t.wait_for_label(cx, ("fleet-connect-says", 1usize), "needs a sign-in")
        .await;
    assert_eq!(runs(), before, "nothing ran without the click");

    t.click(cx, "fleet-connect-sign-in-0");
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    assert_eq!(runs(), before + 1);
    assert!(t.find(cx, "fleet-connect-sign-in-0").is_none());
    t.click(cx, "cancel");
    t.wait_for_state(cx, "kind-beta", is_disconnected).await;
    assert_eq!(runs(), before + 1);
}

/// The server `cluster` names now.
fn home_url(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> String {
    t.model.read_with(cx, |model, _| {
        model
            .clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .and_then(|c| c.info.server.clone())
            .unwrap()
    })
}

// covers UP-103: a click drawn before a cluster's connection changed is refused, and so is the
// same action dispatched once Home no longer shows the problem on those clusters; nothing is
// reviewed or sent.
#[gpui_kit::test]
async fn home_refuses_a_fleet_action_once_its_row_or_connection_changed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    let drawn = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_fleet_for_test(false, cx))
        .expect("offered");
    assert_eq!(drawn.clusters, ["kind-alpha", "kind-beta"]);
    // Beta's connection moves on, as a disconnect would move it.
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.write_epoch += 1;
        cx.notify();
    });
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            fleet_view::home::request(ws, &drawn, window, cx);
            let why = ws.action_error().unwrap();
            assert!(
                why.starts_with("Can't restart") && why.contains("Home no longer shows"),
                "{why}"
            );
        })
    })
    .unwrap();
    cx.run_until_parked();

    let alpha = home_card("kind-alpha", &home_url(cx, t, "kind-alpha"));
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![alpha], cx));
    let args = json!({
        "action": "restart", "kind": "deployments", "namespace": "demo", "name": "web",
        "clusters": ["kind-alpha", "kind-beta"],
    });
    let refused = t
        .dispatch(cx, "workspace::FleetFromHomeProblem", args)
        .unwrap_err();
    assert!(
        format!("{refused:?}").contains("no longer shows"),
        "{refused:?}"
    );
    cx.run_until_parked();
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 0);
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 0);
}

// covers UP-103: a run started from Home and stopped continues with the cluster it did not try,
// reviewed and confirmed again, with no cluster set open.
#[gpui_kit::test]
async fn a_stopped_fleet_run_from_home_continues_with_the_rest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    offer_home_restart(cx, t).await;
    home.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = home.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    home.hold_alpha.store(false, Ordering::SeqCst);
    wait_for_strip(cx, t, "Stopped: ").await;
    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 1 cluster?");
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 2, "a new dry run");
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "2 of 2 changed, 1 rollout not awaited.",
    )
    .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2, "not again");
    assert_eq!(home.beta_writes.load(Ordering::SeqCst), 3);
}

// covers #1176, UP-103: a run on clusters Home connected lets go of them when it stops, and
// Continue connects the one left again, through the same step.
#[gpui_kit::test]
async fn continue_connects_the_watched_clusters_left_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_only_watched(cx, dir.path(), None).await;
    let t = &home.t;
    perform_home_fleet(cx, t, false);
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "2 of 2 connected.")
        .await;
    press_only_ok(cx, t).await;
    keep_restart_targets(cx, t).await;
    home.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = home.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    home.hold_alpha.store(false, Ordering::SeqCst);
    wait_for_strip(cx, t, "Stopped: ").await;
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, is_disconnected).await;
    }

    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    wait_for_dialog(cx, t, "Restart web: connect its clusters").await;
    t.wait_for_label(cx, "confirm-footer-note", "1 of 1 connected.")
        .await;
    press_only_ok(cx, t).await;
    let plan = keep_restart_targets(cx, t).await;
    assert_eq!(plan.title, "Restart web on 1 of 1 cluster?");
    t.click(cx, "ok");
    t.wait_for_label(
        cx,
        "fleet-summary",
        "2 of 2 changed, 1 rollout not awaited.",
    )
    .await;
    assert_eq!(home.alpha_writes.load(Ordering::SeqCst), 2, "not again");
    assert_eq!(
        home.beta_writes.load(Ordering::SeqCst),
        3,
        "a dry run in each review, then its one write"
    );
    t.wait_for_state(cx, "kind-beta", is_disconnected).await;
}

// covers UP-103: Continue of a run from Home holds the clusters left to the connection Home drew
// them on, not only to their server: one whose connection the core replaced since (a credential
// changed and put back at the same URL) is left out with why, and nothing reaches it.
#[gpui_kit::test]
async fn continue_from_home_refuses_a_cluster_whose_connection_was_replaced(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let home = home_with_problem(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &home.t;
    offer_home_restart(cx, t).await;
    home.hold_alpha.store(true, Ordering::SeqCst);
    t.click(cx, "ok");
    let alpha = home.alpha_writes.clone();
    cx.wait_for(t.window, WAIT, move |_, _| {
        alpha.load(Ordering::SeqCst) == 2
    })
    .await;
    close_fleet_results(cx, t).await;
    t.dispatch(cx, "cluster_sets::StopFleetRun", Value::Null)
        .unwrap();
    home.hold_alpha.store(false, Ordering::SeqCst);
    wait_for_strip(cx, t, "Stopped: ").await;
    // Beta's slot is replaced at the same server, as a credential change and back replaces it.
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.generation += 1;
        cx.notify();
    });
    t.dispatch(cx, "cluster_sets::ContinueFleetRun", Value::Null)
        .unwrap();
    let plan = wait_for_plan(cx, t).await;
    assert!(
        plan.title.starts_with("Nothing to restart"),
        "{}",
        plan.title
    );
    assert!(
        plan.text.contains("kind-beta changed since Home showed it"),
        "{}",
        plan.text
    );
    t.click(cx, "ok");
    cx.run_until_parked();
    assert_eq!(
        home.beta_writes.load(Ordering::SeqCst),
        1,
        "its first dry run only"
    );
}

// covers UP-103: a cluster acted on from Home is held to its own checks, not to what an open
// cluster set says of its row: a set row discarded as changed does not refuse it, while the
// cluster's own pause still does.
#[gpui_kit::test]
async fn a_home_cluster_is_held_to_its_own_checks_not_a_set_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t.workspace.update(cx, |ws, cx| {
        ws.discard_member("kind-beta", "kind-beta changed".into(), cx);
    });
    let (set_row, own) = t.workspace.read_with(cx, |ws, cx| {
        let beta = ws.sets.member("kind-beta").cloned().unwrap();
        (
            ws.sessions_blocked("kind-beta", cx),
            ws.home_member_blocked(&beta, cx),
        )
    });
    assert!(set_row.is_some_and(|why| why.contains("changed")));
    assert_eq!(own, None, "the set's row is not the cluster's own check");

    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.paused = true;
        cx.notify();
    });
    let own = t.workspace.read_with(cx, |ws, cx| {
        let beta = ws.sets.member("kind-beta").cloned().unwrap();
        ws.home_member_blocked(&beta, cx)
    });
    assert!(own.is_some(), "its own pause still refuses it");
}

#[gpui_kit::test]
async fn growing_an_open_set_to_six_members_replaces_the_combined_list_with_home(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, names) = open_prod_set(cx, dir.path(), 5).await;
    t.wait_for_element(cx, "edit-cluster-set").await;
    t.dispatch(cx, "cluster_sets::EditClusterSet", json!({"name":"prod"}))
        .unwrap();
    t.wait_for_element(cx, "editing-set").await;
    pick(cx, &t, &names[5]);
    t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .large_home_set(cx)
            .is_some_and(|set| set.members.len() == 6)
    })
    .await;
    t.workspace
        .read_with(cx, |ws, _| assert!(ws.sets.running.is_none()));
}

/// Opens the dashboard of the large set on Home, and waits for its `count` cards.
async fn open_large_dashboard(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    count: usize,
) -> Entity<SetDashboardView> {
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    wait_for_cards(cx, t, count).await;
    t.wait_for_element(cx, "back-to-set-filter").await;
    t.workspace
        .read_with(cx, |ws, _| ws.set_dashboard().unwrap())
}

async fn wait_for_cards(cx: &mut TestAppContext, t: &TestWorkspace, count: usize) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .set_dashboard()
            .is_some_and(|view| view.read(cx).model.cards.len() == count)
    })
    .await;
}

/// Edits the members of the saved set `prod` by toggling `names`, and waits until it is saved.
async fn edit_prod(cx: &mut TestAppContext, t: &TestWorkspace, names: &[String]) {
    let before = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.saved[0].members.clone());
    t.dispatch(cx, "cluster_sets::EditClusterSet", json!({"name":"prod"}))
        .unwrap();
    t.wait_for_element(cx, "editing-set").await;
    for name in names {
        pick(cx, t, name);
    }
    t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.sets.saved[0].members != before && ws.sets.editing.is_none()
    })
    .await;
}

/// Opens the last two of `names` as an unsaved set.
async fn open_unsaved_pair(cx: &mut TestAppContext, t: &TestWorkspace, names: &[String]) {
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for name in &names[names.len() - 2..] {
        pick(cx, t, name);
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
}

// covers UP-83: a large set cut to five opens combined, from Home and from its dashboard.
#[gpui_kit::test]
async fn shrinking_an_open_large_set_to_five_opens_its_combined_list(cx: &mut TestAppContext) {
    for from_dashboard in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (t, names) = open_prod_set(cx, dir.path(), 6).await;
        if from_dashboard {
            open_large_dashboard(cx, &t, 6).await;
        }
        edit_prod(cx, &t, &names[5..6]).await;
        t.wait_for_element(cx, "cluster-set-view").await;
        t.workspace.read_with(cx, |ws, cx| {
            let run = ws.sets.running.as_ref().expect("opened combined");
            assert_eq!(run.members.len(), 5, "from the dashboard: {from_dashboard}");
            assert!(ws.home.dashboard.is_none() && !ws.home_shown(cx));
            assert!(!ws.sets.picking && ws.sets.opening.is_none());
        });
    }
}

// Opening the cut set asks what leaving the view asks, and keeping that view leaves Home usable.
#[gpui_kit::test]
async fn shrinking_a_large_set_over_an_unsaved_one_asks_before_leaving_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, names) = open_prod_set(cx, dir.path(), 6).await;
    open_unsaved_pair(cx, &t, &names).await;
    t.dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name":"prod"}))
        .unwrap();
    open_large_dashboard(cx, &t, 6).await;
    edit_prod(cx, &t, &names[5..6]).await;
    asked_about_unsaved_set(cx, &t).await;
    t.click(cx, "cancel");
    t.wait_for_no_confirmation(cx).await;
    cx.run_until_parked();
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.sets.is_unsaved(), "the open set stays");
        assert!(ws.home_shown(cx) && ws.home.dashboard.is_none());
        assert!(ws.sets.opening.is_none() && ws.sets.editing.is_none());
    });
}

// Members changed within the large sizes: the same dashboard shows them, with its focus.
#[gpui_kit::test]
async fn editing_a_large_set_keeps_its_dashboard_open_on_the_new_members(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, names) = open_prod_set(cx, dir.path(), 6).await;
    let view = open_large_dashboard(cx, &t, 6).await;
    // One more, then one for another.
    for (toggled, expected) in [(6..7, 0..7), (6..8, 0..8)] {
        edit_prod(cx, &t, &names[toggled]).await;
        let mut expected = names[expected].to_vec();
        if expected.len() == 8 {
            expected.remove(6);
        }
        let workspace = t.workspace.clone();
        let wanted = expected.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).set_dashboard().is_some_and(|view| {
                let mut shown: Vec<_> = view
                    .read(cx)
                    .model
                    .cards
                    .iter()
                    .map(|card| card.cluster.clone())
                    .collect();
                shown.sort();
                shown == wanted
            })
        })
        .await;
        t.workspace.read_with(cx, |ws, _| {
            assert!(
                ws.set_dashboard().as_ref() == Some(&view),
                "the same dashboard"
            );
            assert!(ws.sets.running.is_none());
            let admitted = &ws.home.dashboard.as_ref().unwrap().pins.members;
            let mut admitted: Vec<_> = admitted.iter().map(|m| m.context().to_owned()).collect();
            admitted.sort();
            assert_eq!(admitted, expected);
        });
        assert!(t.find(cx, "set-dashboard-focus-ring").is_some(), "focused");
    }
    assert!(!t.server_was_contacted());
}

#[gpui_kit::test]
async fn deleting_a_large_set_closes_its_dashboard_and_drops_its_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = open_prod_set(cx, dir.path(), 6).await;
    open_large_dashboard(cx, &t, 6).await;
    t.dispatch(cx, "cluster_sets::DeleteClusterSet", json!({"name":"prod"}))
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    t.click(cx, "ok");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.sets.saved.is_empty() && ws.home.dashboard.is_none()
    })
    .await;
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| {
        let ws = t.workspace.read(cx);
        assert!(ws.home_shown(cx) && ws.home.filter.set.is_none());
        assert!(ws.home_focus.contains_focused(window, cx));
    })
    .unwrap();
}

// With no set running, the dashboard still follows the model at once, not on its timer.
#[gpui_kit::test]
async fn a_large_sets_dashboard_follows_a_model_change(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, names) = open_prod_set(cx, dir.path(), 6).await;
    let view = open_large_dashboard(cx, &t, 6).await;
    cx.run_until_parked();
    let shown = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            view.model.card(&names[0]).unwrap().shown.clone()
        })
    };
    assert_eq!(shown(cx), names[0]);
    t.model.update(cx, |model, cx| {
        let settings = Arc::make_mut(&mut model.settings);
        settings
            .cluster_names
            .insert(names[0].clone(), "Payments".into());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(t.workspace.read_with(cx, |ws, _| ws.sets.running.is_none()));
    assert!(shown(cx).contains("Payments"), "{}", shown(cx));
}

/// Shows `cluster`'s card on the dashboard as if a feed read it, and no build replaces it.
fn show_live_card(cx: &mut TestAppContext, view: &Entity<SetDashboardView>, cluster: &str) {
    use crate::ui::dashboard::FeedId;
    use crate::ui::dashboard::cluster_card::CardState;
    use crate::ui::dashboard::set::{TestFeeds, assemble};

    view.update(cx, |view, cx| {
        let feed = FeedId::for_test(cluster);
        let mut feeds = TestFeeds::default();
        feeds.feeds.insert(cluster.to_owned(), feed.clone());
        view.test_feeds = Some(feeds);
        let mut cards = view.model.cards.clone();
        let card = cards.iter_mut().find(|c| c.cluster == cluster).unwrap();
        card.state = CardState::Live;
        card.feed = Some(feed);
        view.set_model(assemble(cards), cx);
    });
}

// A card opens the member it was drawn for: behind a question, its context may have moved.
#[gpui_kit::test]
async fn a_large_dashboards_card_opens_only_the_endpoint_it_was_drawn_for(cx: &mut TestAppContext) {
    for moved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (t, names) = open_prod_set(cx, dir.path(), 6).await;
        open_unsaved_pair(cx, &t, &names).await;
        t.dispatch(cx, "cluster_sets::OpenClusterSet", json!({"name":"prod"}))
            .unwrap();
        let view = open_large_dashboard(cx, &t, 6).await;
        cx.run_until_parked();
        show_live_card(cx, &view, &names[0]);
        cx.run_until_parked();
        let before = t.workspace.read_with(cx, |ws, _| ws.cluster.clone());
        assert_ne!(before.as_ref(), Some(&names[0]));
        t.click(
            cx,
            gpui_kit::ElementId::Name(format!("set-card-open-{}", names[0]).into()),
        );
        asked_about_unsaved_set(cx, &t).await;
        if moved {
            let path = dir.path().join("kubeconfig");
            let silent = t.workspace.read_with(cx, |ws, cx| {
                let summary = ws.cluster_summary(&names[0], cx).unwrap();
                summary.info.server.clone().unwrap()
            });
            let contexts: Vec<_> = names
                .iter()
                .map(|name| match *name == names[0] {
                    true => (name.as_str(), "https://moved.invalid"),
                    false => (name.as_str(), silent.as_str()),
                })
                .collect();
            std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
            let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
            core.reload_kubeconfig().await.unwrap();
            cx.run_until_parked();
        }
        t.click(cx, "alternative");
        t.wait_for_no_confirmation(cx).await;
        if moved {
            cx.run_until_parked();
            t.workspace.read_with(cx, |ws, _| {
                assert_eq!(ws.cluster, before, "nothing was selected");
                assert!(ws.sets.is_unsaved(), "the open set stays");
                let why = ws.action_error.clone().expect("says why");
                assert!(why.contains(&names[0]), "{why}");
            });
            assert_eq!(t.connection_attempts(&names[0]), 0);
        } else {
            let (workspace, name) = (t.workspace.clone(), names[0].clone());
            cx.wait_for(t.window, WAIT, move |_, cx| {
                let ws = workspace.read(cx);
                ws.cluster.as_ref() == Some(&name) && !ws.home_shown(cx)
            })
            .await;
            t.workspace.read_with(cx, |ws, _| {
                assert!(!ws.sets.is_open(), "Discard closed the unsaved set");
                assert!(!ws.home.only_selects());
            });
        }
        let pinned_only = t.model.read_with(cx, |model, _| {
            !model.sent.iter().any(|command| {
                matches!(command, flint_core::Command::Activate(name) if *name == names[0])
            })
        });
        assert!(pinned_only, "selected by name alone");
    }
}

// covers UP-83: a saved set's members are changed by choosing them again, within the limits, and
// the open view opens again on what was saved.
#[gpui_kit::test]
async fn editing_a_saved_sets_members_saves_them_and_opens_it_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_set(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &saved.t;
    saved.open(cx);
    t.wait_for_element(cx, "edit-cluster-set").await;

    t.dispatch(
        cx,
        "cluster_sets::EditClusterSet",
        json!({ "name": "saved" }),
    )
    .unwrap();
    t.wait_for_element(cx, "editing-set").await;
    assert!(
        t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
            .is_err(),
        "nothing changed yet"
    );
    assert!(
        t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
            .is_err(),
        "the choice edits the set"
    );
    pick(cx, t, "kind-beta");
    assert!(
        t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
            .is_err(),
        "one is not a set"
    );
    pick(cx, t, "kind-beta");
    pick(cx, t, "kind-gamma");
    assert_eq!(t.settings_toml(), saved.settings, "choosing writes nothing");
    t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.sets
            .running
            .as_ref()
            .is_some_and(|run| run.members.len() == 3)
    })
    .await;
    assert_eq!(saved.members(cx), THREE);
    let (picking, editing, members) = t.workspace.read_with(cx, |ws, _| {
        let members: Vec<String> = ws.sets.saved[0]
            .members
            .iter()
            .map(|pin| pin.context.clone())
            .collect();
        (ws.sets.picking, ws.sets.editing.is_some(), members)
    });
    assert!(!picking && !editing);
    assert_eq!(members, THREE);
    assert!(t.label(cx, "set-members-stale").is_none());
}

// Cancel leaves the saved set as it was, and a member gone from kubeconfig can still be removed.
#[gpui_kit::test]
async fn a_member_gone_from_kubeconfig_can_be_removed_and_cancel_writes_nothing(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_set(cx, dir.path(), &THREE).await;
    let t = &saved.t;
    let edit = json!({ "name": "saved" });
    t.dispatch(cx, "cluster_sets::EditClusterSet", edit.clone())
        .unwrap();
    pick(cx, t, "kind-gamma");
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    assert_eq!(t.settings_toml(), saved.settings, "cancelled");

    std::fs::write(&saved.last, kubeconfig_yaml(&[("kind-other", SPARE.1)])).unwrap();
    saved.reload(cx).await;
    t.dispatch(cx, "cluster_sets::EditClusterSet", edit)
        .unwrap();
    t.wait_for_element(cx, "edit-member-kind-gamma").await;
    assert_eq!(
        t.label(cx, "edit-member-kind-gamma").as_deref(),
        Some("kind-gamma (unavailable)")
    );
    pick(cx, t, "kind-gamma");
    t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.saved[0].members.len() == 2
    })
    .await;
    assert!(!t.workspace.read_with(cx, |ws, _| ws.sets.is_open()));
}

// Deleting the set being edited ends the choice.
#[gpui_kit::test]
async fn deleting_the_set_being_edited_ends_the_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_set(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &saved.t;
    let name = json!({ "name": "saved" });
    t.dispatch(cx, "cluster_sets::EditClusterSet", name.clone())
        .unwrap();
    t.dispatch(cx, "cluster_sets::DeleteClusterSet", name)
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| window.find_all("ok").len() == 1)
        .await;
    t.click(cx, "ok");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.sets.saved.is_empty() && !ws.sets.picking && ws.sets.editing.is_none()
    })
    .await;
}

// Edit Members is refused while clusters are being chosen, and a refused write reads the saved
// sets again and ends the choice.
#[gpui_kit::test]
async fn a_refused_member_edit_reads_the_saved_sets_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_set(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &saved.t;
    let edit = json!({ "name": "saved" });
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    assert!(
        t.dispatch(cx, "cluster_sets::EditClusterSet", edit.clone())
            .is_err(),
        "a choice in progress is not replaced"
    );
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();

    t.dispatch(cx, "cluster_sets::EditClusterSet", edit.clone())
        .unwrap();
    pick(cx, t, "kind-gamma");
    // The set changes on disk meanwhile.
    flint_core::cluster_sets::delete_cluster_set(
        dir.path(),
        &t.workspace
            .read_with(cx, |ws, _| ws.sets.saved[0].id.clone()),
    )
    .unwrap();
    t.dispatch(cx, "cluster_sets::UpdateClusterSet", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        ws.sets.error.is_some() && ws.sets.saved.is_empty() && ws.sets.editing.is_none()
    })
    .await;
    assert!(!t.workspace.read_with(cx, |ws, _| ws.sets.picking));
}

// Home lists the saved sets; opening Home connects nothing.
#[gpui_kit::test]
async fn home_lists_the_saved_sets(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_set(cx, dir.path(), &["kind-alpha", "kind-beta"]).await;
    let t = &saved.t;
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    t.wait_for_label(
        cx,
        "home-set-saved",
        "saved: 2 clusters · not watched: open it, or keep its clusters watching",
    )
    .await;
}

/// The column names of the compare tab shown.
fn compare_columns(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    cx.run_until_parked();
    t.workspace.read_with(cx, |ws, cx| {
        let view = ws.dock.read(cx).active_compare().expect("the compare tab");
        let headers = &view.read(cx).model().headers;
        headers.iter().map(|h| h.name.clone()).collect()
    })
}

// Inside a cluster set, Compare offers only its current members, never a connected cluster
// outside the set, and names the set when no other member is connected.
#[gpui_kit::test]
async fn compare_in_a_set_offers_only_its_current_members(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
            ("kind-gamma", servers.silent.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    // Every state here is fed: the core's own events, which arrive when its threads get to
    // them, would replace a fed `Connected`.
    t.stop_core_events(cx);
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    connect(cx, &t, "kind-gamma");
    // A comparison of the same object from before the set, which reaches the outside cluster.
    let web = json!({
        "cluster": "kind-beta",
        "kind": "pods",
        "namespace": "default",
        "name": "web",
    });
    t.dispatch(cx, "compare::CompareObject", web.clone())
        .unwrap();
    assert_eq!(
        compare_columns(cx, &t),
        ["kind-beta", "kind-alpha", "kind-gamma"]
    );
    open_both(cx, &t).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    select_row(cx, &t, "kind-beta");

    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.compare_check(cx), Ok(()));
        assert_eq!(
            ws.compare_candidates("kind-beta", cx).columns("kind-beta"),
            ["kind-beta", "kind-alpha"]
        );
        let entry = crate::ui::row_menu::row_actions(ws, cx)
            .expect("the row menu")
            .compare
            .expect("Compare is offered");
        assert_eq!(entry.can, Ok(()));
    });

    t.dispatch(cx, "compare::OpenCompare", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(compare_columns(cx, &t), ["kind-beta", "kind-alpha"]);
    let tabs = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_count());
    assert_eq!(tabs, 1, "the earlier tab was reused");

    // Once the other member leaves, the connected cluster outside the set is still not offered.
    t.workspace.update(cx, |ws, cx| {
        ws.discard_member("kind-alpha", "kind-alpha changed".into(), cx);
    });
    cx.run_until_parked();
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(
            ws.compare_check(cx).unwrap_err(),
            crate::ui::compare::NO_OTHER_SET_MEMBER
        );
        assert_eq!(
            crate::ui::row_menu::row_actions(ws, cx)
                .expect("the row menu")
                .compare,
            None
        );
        // The member that left is not compared at all.
        assert_eq!(
            ws.compare_candidates("kind-alpha", cx)
                .can_compare("kind-alpha")
                .unwrap_err(),
            crate::ui::compare::LEFT_SET
        );
        // A cluster outside the set keeps its unfiltered candidates.
        assert_eq!(
            ws.compare_candidates("kind-gamma", cx)
                .columns("kind-gamma"),
            ["kind-gamma", "kind-alpha", "kind-beta"]
        );
    });
    assert!(t.dispatch(cx, "compare::OpenCompare", Value::Null).is_err());
    let refused = t.dispatch(cx, "compare::CompareObject", web).unwrap_err();
    assert!(
        format!("{refused:?}").contains(crate::ui::compare::NO_OTHER_SET_MEMBER),
        "{refused:?}"
    );
}

// covers #1213: the bottom-left sidebar controls (Saved Sets, New Cluster Set and Settings)
// render as labelled buttons, toggle-cluster-picking still opens ToggleClusterPicking, and
// keyboard focus reaches them in order and activates them with Enter.
#[gpui_kit::test]
async fn bottom_sidebar_controls_are_labelled_and_reached_in_focus_order(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    let pins = vec![
        ClusterPin::new("kind-alpha".to_owned(), "https://alpha.invalid".to_owned()),
        ClusterPin::new("kind-beta".to_owned(), "https://beta.invalid".to_owned()),
    ];
    t.workspace.update(cx, |ws, cx| {
        ws.sets.saved = vec![
            ClusterSet::new("prod", pins.clone()).unwrap(),
            ClusterSet::new("staging", pins).unwrap(),
        ];
        cx.notify();
    });

    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("saved-sets-heading").label(),
            Some("Saved Sets")
        );
        for id in [
            "open-set-prod",
            "open-set-staging",
            "toggle-cluster-picking",
            "open-settings",
        ] {
            assert_eq!(window.find(id).role(), Some(gpui_kit::Role::Button), "{id}");
        }
        assert_eq!(
            window.find("toggle-cluster-picking").label(),
            Some("New Cluster Set")
        );
        assert_eq!(window.find("open-settings").label(), Some("Settings"));
    })
    .unwrap();

    // Clicking "New Cluster Set" opens the same ToggleClusterPicking flow and flips to "Cancel".
    t.click(cx, "toggle-cluster-picking");
    assert!(t.workspace.read_with(cx, |ws, _| ws.sets.picking()));
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("toggle-cluster-picking").label(),
            Some("Cancel")
        );
    })
    .unwrap();
    t.click(cx, "toggle-cluster-picking");
    assert!(!t.workspace.read_with(cx, |ws, _| ws.sets.picking()));

    // Keyboard focus reaches the bottom-left controls in order: saved sets, New Cluster Set,
    // Settings.
    let targets = [
        "open-set-prod",
        "open-set-staging",
        "toggle-cluster-picking",
        "open-settings",
    ];
    let mut reached = Vec::new();
    t.focus_workspace(cx);
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        for _ in 0..40 {
            window.focus_next(cx);
            window.render_frame(cx);
            if let Some(&id) = targets
                .iter()
                .find(|id| window.find(**id).focused() == Some(true))
                && reached.last() != Some(&id)
            {
                reached.push(id);
                if reached.len() == targets.len() {
                    break;
                }
            }
        }
    })
    .unwrap();
    assert_eq!(reached, targets);

    // Focus is now on open-settings: Enter activates Settings instead of connecting to a cluster.
    t.press(cx, "enter");
    assert!(t.workspace.read_with(cx, |ws, _| ws.settings_page.open));
    t.press(cx, "escape");
    assert!(!t.workspace.read_with(cx, |ws, _| ws.settings_page.open));

    // Focus toggle-cluster-picking and press Enter: enters picking without connecting to a cluster.
    t.focus_workspace(cx);
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        for _ in 0..40 {
            window.focus_next(cx);
            window.render_frame(cx);
            if window.find("toggle-cluster-picking").focused() == Some(true) {
                break;
            }
        }
        assert_eq!(window.find("toggle-cluster-picking").focused(), Some(true));
    })
    .unwrap();
    let epoch_before = t.model.read_with(cx, |model, _| model.navigation_epoch);
    t.press(cx, "enter");
    assert!(t.workspace.read_with(cx, |ws, _| ws.sets.picking()));
    assert_eq!(
        t.model.read_with(cx, |model, _| model.navigation_epoch),
        epoch_before,
        "Enter on New Cluster Set did not connect to a cluster"
    );
}

// covers #1395: a set's header names its members and never offers the active cluster's choices.
#[gpui_kit::test]
async fn a_sets_alerts_menu_offers_its_members_by_name(cx: &mut TestAppContext) {
    use crate::ui::alert_center::menu::tests::{configure, in_menu};

    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| {
        crate::ui::alert_center::install_with(
            &t.model,
            Arc::new(crate::ui::alert_center::menu::tests::Answering),
            cx,
        );
    });
    open_both(cx, &t).await;
    configure(
        cx,
        &t,
        true,
        &[("kind-beta", false)],
        &["kind-alpha", "kind-beta"],
    );
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts on for 1 of 2 members")
    );
    t.click(cx, "alerts-menu");
    for item in ["kind-alpha: alerts on", "kind-beta: alerts off"] {
        assert!(in_menu(cx, &t, item), "{item}");
    }
    for item in ["This cluster", "Alerts on", "Alerts off"] {
        assert!(!in_menu(cx, &t, item), "{item}");
    }
}

// covers UP-164: a member whose context now names another server is one that does not alert, and
// the menu says why.
#[gpui_kit::test]
async fn a_sets_alerts_count_a_member_that_changed(cx: &mut TestAppContext) {
    use crate::ui::alert_center::menu::tests::{configure, in_menu};

    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    cx.update(|cx| {
        crate::ui::alert_center::install_with(
            &t.model,
            Arc::new(crate::ui::alert_center::menu::tests::Answering),
            cx,
        );
    });
    open_both(cx, &t).await;
    configure(cx, &t, true, &[], &["kind-alpha", "kind-beta"]);
    assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some("Alerts: on"));
    let discard = |cx: &mut TestAppContext, member: &str| {
        t.workspace.update(cx, |ws, cx| {
            ws.discard_member(member, format!("{member} changed"), cx);
            cx.notify();
        });
        cx.run_until_parked();
    };
    discard(cx, "kind-beta");
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts on for 1 of 2 members")
    );
    t.click(cx, "alerts-menu");
    let changed = format!("kind-beta: {}", crate::ui::set_watch::MEMBER_CHANGED);
    assert!(in_menu(cx, &t, &changed));
    t.press(cx, "escape");
    discard(cx, "kind-alpha");
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts on for 0 of 2 members")
    );
}

// covers UP-42: with a set open the shell's toolbar compares with the selected row's cluster, and
// with none selected, with the set's members.
#[gpui_kit::test]
async fn a_shell_beside_a_set_says_where_it_stands(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    for cluster in ["kind-alpha", "kind-beta"] {
        connect(cx, &t, cluster);
    }
    open_both(cx, &t).await;
    let (_, _fake) = crate::ui::support_tests::open_fake_shell(cx, &t);
    let says = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        t.label(cx, "terminal-elsewhere")
    };
    assert_eq!(says(cx), None, "its cluster is a member");
    select_row(cx, &t, "kind-beta");
    assert_eq!(
        says(cx).as_deref(),
        Some("Not the selected object's cluster")
    );
    select_row(cx, &t, "kind-alpha");
    assert_eq!(says(cx), None);
    t.dispatch(cx, "resource_list::CloseDetail", Value::Null)
        .unwrap();
    t.workspace.update(cx, |ws, cx| {
        let run = ws.sets.running.as_mut().unwrap();
        run.members
            .retain(|member| member.context() != "kind-alpha");
        cx.notify();
    });
    assert_eq!(says(cx).as_deref(), Some("Not in the open set"));
}

// covers UP-70: a set that does not open after its question about forwards ended none, so a
// forward that fails right after is announced.
#[gpui_kit::test]
async fn a_set_that_does_not_open_hides_no_forwards_failure(cx: &mut TestAppContext) {
    use flint_core::port_forward::{
        FakeForward, ForwardFailure, ForwardFailureKind, ForwardRequest, ForwardState,
        ForwardTarget,
    };
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    let (forward, fake) = FakeForward::new(ForwardRequest {
        cluster: "kind-alpha".into(),
        namespace: "demo".into(),
        target: ForwardTarget::Pod("web".into()),
        remote_port: 8080,
        local_port: None,
        server: None,
        uid: None,
        on: None,
    });
    fake.listen(18090);
    t.dispatch(cx, "port_forward::ShowPortForwards", Value::Null)
        .unwrap();
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let view = ws.dock.read(cx).forwards().unwrap().clone();
            view.update(cx, |view, cx| view.adopt_for_tests(forward, window, cx));
            let mut mv = ws.open_set_move(Vec::new());
            mv.ends = Some("kind-alpha".to_owned());
            ws.expect_forward_ends(&mv, cx);
            ws.sets.opening = Some(PendingOpen {
                token: 7,
                pins: Vec::new(),
                set_id: None,
            });
            ws.finish_open(7, None, Err("a member is gone".into()), window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    fake.end(ForwardState::Failed(ForwardFailure {
        kind: ForwardFailureKind::TargetGone,
        message: "pod/web is gone".into(),
    }));
    cx.run_until_parked();
    assert!(t.find(cx, "forward-failures").is_some());
}

#[path = "workspace_watch_words_tests.rs"]
mod watch_words_tests;

#[path = "workspace_question_tests.rs"]
mod question_tests;

#[path = "workspace_set_related_tests.rs"]
mod related_tests;
