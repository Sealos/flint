//! View tests for Logs, Previous Logs and Shell on pod and workload rows (UP-47): from a row's
//! context menu, from the keys and through the registry, over the whole window
//! (`support_tests`). The test servers never answer, so the tests hand the detail pane its
//! object and feed log tabs their lines; a workload's pods are listed through [`FakePods`],
//! which the tests answer by hand, so the pane's own list requests run.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::logs::LogBuffer;
use flint_core::{
    Cell, Column, ColumnRole, ColumnType, ConnectionState, Freshness, KindId, KindSnapshot,
    LineSource, LogLine, LogSnapshot, LogState, NavEntry, ObjectDetail, PodSet, PodSetStatus, Row,
    SafeErrorText, StreamStatus, SyncState, WorkloadPod,
};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, DismissEvent, Focusable as _, SharedString, TestAppContext};
use serde_json::{Value, json};

use crate::ui::detail::{PENDING_TIMEOUT, TestPodLister};
use crate::ui::dock::{DockTab, TabKey};
use crate::ui::list::{ListEvent, Remembered, ResourceList, Selected};
use crate::ui::registry::{self, ActionError};
use crate::ui::row_menu::{OpenRowMenu, RowMenu};
use crate::ui::support_tests::{TestWorkspace, WAIT, open_empty_workspace, open_workspace, pods};
use crate::ui::view_state::{ActionAvailability, AppState, Focus};

pub(super) async fn activate(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &'static str) {
    dispatch(
        cx,
        t,
        "workspace::SelectCluster",
        json!({ "cluster": cluster }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some(cluster)
    })
    .await;
}

pub(super) fn dispatch(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    name: &str,
    args: Value,
) -> Result<(), ActionError> {
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(name, args, window, cx)
    })
    .unwrap()
}

pub(super) fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

/// Opens a list of `entry`'s kind on the active cluster with `snapshot`, fed by hand, and waits
/// for `first`'s row.
pub(super) async fn open_list(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    entry: NavEntry,
    snapshot: Arc<KindSnapshot>,
    first: &str,
) {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_kind(&entry, window, cx);
            let list = ws.list.clone().unwrap();
            list.update(cx, |list, cx| {
                list.stop_watching();
                list.set_snapshot(snapshot, cx);
            });
        })
    })
    .unwrap();
    let row = SharedString::from(format!("row-uid-{first}"));
    cx.wait_for(t.window, WAIT, move |window, _| {
        window.try_find(row.clone()).is_some()
    })
    .await;
}

pub(super) fn pods_entry() -> NavEntry {
    NavEntry {
        id: KindId::pods(),
        label: "Pods".into(),
        kind: "Pod".into(),
        singular: String::new(),
        short_names: Vec::new(),
        api_version: "v1".into(),
        namespaced: true,
        listable: true,
        watchable: true,
    }
}

pub(super) fn deployments_entry() -> NavEntry {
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

/// A Deployments list of `names` in `demo`, synced.
pub(super) fn deployments(names: &[&str]) -> Arc<KindSnapshot> {
    let column = |name: &str, role| Column {
        name: name.into(),
        ty: ColumnType::String,
        format: "".into(),
        description: "".into(),
        priority: 0,
        role,
    };
    let rows = names
        .iter()
        .map(|name| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: (*name).into(),
                namespace: Some("demo".into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([Cell::Name, Cell::Namespace]),
            })
        })
        .collect();
    Arc::new(KindSnapshot {
        cluster: "kind-alpha".into(),
        kind: KindId::new("apps", "deployments"),
        namespaced: true,
        columns: vec![
            column("Name", ColumnRole::Name),
            column("Namespace", ColumnRole::Namespace),
        ]
        .into(),
        rows,
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    })
}

/// Pod `name` as fetched: containers `app` (restarted once, so it has previous logs) and
/// `sidecar`.
pub(super) fn pod_detail(name: &str) -> ObjectDetail {
    detail(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}")},
        "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
        "status": {"containerStatuses": [
            {"name": "app", "restartCount": 1, "lastState": {"terminated": {"exitCode": 1}}},
            {"name": "sidecar", "restartCount": 0}
        ]}
    }))
}

fn detail(object: Value) -> ObjectDetail {
    ObjectDetail {
        object,
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }
}

/// Shows `object` in the detail pane, as if its fetch had returned.
pub(super) fn show_fetched(cx: &mut TestAppContext, t: &TestWorkspace, object: ObjectDetail) {
    let detail = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| d.show_fetched(object, window, cx))
    })
    .unwrap();
    draw(cx, t);
}

/// Shows the detail pane's object as still loading, as on a slow server.
pub(super) fn show_loading(cx: &mut TestAppContext, t: &TestWorkspace) {
    let detail = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    detail.update(cx, |d, cx| d.show_loading(cx));
    draw(cx, t);
}

pub(super) type Listed = Result<Vec<WorkloadPod>, String>;

/// Pod lists the detail pane asks for, answered by hand.
#[derive(Clone, Default)]
pub(super) struct FakePods(Rc<RefCell<Vec<Asked>>>);

struct Asked {
    pods: PodSet,
    freshness: Freshness,
    /// `None` once answered.
    reply: Option<async_channel::Sender<Listed>>,
}

impl Asked {
    fn waits(&self) -> bool {
        self.reply.as_ref().is_some_and(|r| r.receiver_count() > 0)
    }
}

impl FakePods {
    /// Answers the pane's pod lists from now on.
    pub(super) fn install(cx: &mut TestAppContext) -> Self {
        let fake = FakePods::default();
        let asked = fake.0.clone();
        cx.update(|cx| {
            cx.set_global(TestPodLister(Rc::new(move |_, _, pods, freshness| {
                let (reply, answer) = async_channel::bounded(1);
                asked.borrow_mut().push(Asked {
                    pods,
                    freshness,
                    reply: Some(reply),
                });
                Box::pin(async move {
                    answer
                        .recv()
                        .await
                        .unwrap_or_else(|_| Err("not answered".into()))
                })
            })))
        });
        fake
    }

    /// The lists asked for and not answered yet, oldest first, whose asker still waits.
    pub(super) fn waiting(&self) -> Vec<Freshness> {
        self.0
            .borrow()
            .iter()
            .filter(|a| a.waits())
            .map(|a| a.freshness)
            .collect()
    }

    /// How many lists were asked for in all.
    fn asked(&self) -> usize {
        self.0.borrow().len()
    }

    /// What the last list asked for selected.
    fn last_pods(&self) -> PodSet {
        self.0.borrow().last().unwrap().pods.clone()
    }

    /// Answers the oldest list still waiting, and draws.
    pub(super) fn answer(&self, cx: &mut TestAppContext, t: &TestWorkspace, listed: Listed) {
        let ix = self
            .0
            .borrow()
            .iter()
            .position(Asked::waits)
            .expect("a list is waiting");
        let reply = self.0.borrow_mut()[ix].reply.take().unwrap();
        reply.try_send(listed).unwrap();
        draw(cx, t);
    }

    /// Answers the newest list still waiting, and draws: the one just asked for, whatever the
    /// pane asked for before it.
    fn answer_newest(&self, cx: &mut TestAppContext, t: &TestWorkspace, listed: Listed) {
        let ix = self
            .0
            .borrow()
            .iter()
            .rposition(Asked::waits)
            .expect("a list is waiting");
        let reply = self.0.borrow_mut()[ix].reply.take().unwrap();
        reply.try_send(listed).unwrap();
        draw(cx, t);
    }
}

/// Lets the delay pass after which a selected workload's pods are listed for showing.
pub(super) fn let_pods_list(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY);
    draw(cx, t);
}

/// The window's state, as the automation channel reports it.
pub(super) fn app_state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

/// The detail pane's Logs, Previous Logs and Shell, as the state reports them.
fn actions(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<ActionAvailability> {
    app_state(cx, t).detail.unwrap().actions
}

fn available(action: &'static str) -> ActionAvailability {
    ActionAvailability {
        action,
        enabled: true,
        reason: None,
    }
}

fn unavailable(action: &'static str, reason: &str) -> ActionAvailability {
    ActionAvailability {
        action,
        enabled: false,
        reason: Some(reason.into()),
    }
}

/// Why the last Logs or Shell did not open, as shown over the dock.
fn refusal(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    app_state(cx, t)
        .banners
        .into_iter()
        .find(|b| b.id == "action-error")
        .map(|b| b.text)
}

/// Whether the detail pane's Shell button is drawn disabled (`None`: not drawn).
fn shell_button_disabled(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<bool> {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        window
            .try_find("detail-shell")
            .map(|b| b.disabled() == Some(true))
    })
    .unwrap()
}

pub(super) fn workload_pod(name: &str, ready: bool, containers: &[&str]) -> WorkloadPod {
    WorkloadPod {
        name: name.into(),
        uid: Some(format!("uid-{name}")),
        ready,
        containers: containers.iter().map(|c| (*c).to_owned()).collect(),
        default_container: containers.first().map(|c| (*c).to_owned()),
    }
}

/// Right-clicks the row of `name` and waits for its menu.
pub(super) async fn right_click(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    let row = SharedString::from(format!("row-uid-{name}"));
    cx.update_window(t.window, |_, window, cx| window.right_click(row, cx))
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_some()
    })
    .await;
}

/// The open menu's rows: its entries and the labels under disabled ones that say why. (A
/// menu row does not report whether it is disabled: the tests click a disabled entry and
/// check that nothing opened and nothing was refused, and read the state's `actions`.)
pub(super) fn menu(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        let mut menu = window.within("popup-menu");
        let mut rows = Vec::new();
        for ix in 0usize.. {
            let Some(item) = menu.try_find(ix) else {
                break;
            };
            // A note that wraps carries its text as the value of the label inside the item.
            let label = item.label().map(str::to_owned).or_else(|| {
                let note = menu.within(ix).try_find(crate::ui::menu_fit::MENU_NOTE)?;
                note.value().map(str::to_owned)
            });
            rows.push(label.unwrap_or_default());
        }
        rows
    })
    .unwrap()
}

/// Opens the context menu of `name`'s row and returns its rows.
async fn open_menu(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) -> Vec<String> {
    right_click(cx, t, name).await;
    menu(cx, t)
}

/// Clicks the open menu's entry `ix`.
pub(super) fn click_entry(cx: &mut TestAppContext, t: &TestWorkspace, ix: usize) {
    cx.update_window(t.window, |_, window, cx| {
        window.within("popup-menu").click(ix, cx)
    })
    .unwrap();
    draw(cx, t);
}

/// The open submenu's entries, after its "Container" label.
pub(super) fn submenu(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        let mut sub = window.within("submenu");
        let mut rows = Vec::new();
        for ix in 1usize.. {
            let Some(item) = sub.try_find(ix) else {
                break;
            };
            // A row that wraps carries its text as the value of the label inside the item.
            let label = item.label().map(str::to_owned).or_else(|| {
                let text = sub.within(ix).try_find(crate::ui::menu_fit::MENU_NOTE)?;
                text.value().map(str::to_owned)
            });
            rows.push(label.unwrap_or_default());
        }
        rows
    })
    .unwrap()
}

/// Clicks the open submenu's entry `ix` (1 is the first container).
pub(super) fn click_submenu(cx: &mut TestAppContext, t: &TestWorkspace, ix: usize) {
    cx.update_window(t.window, |_, window, cx| {
        window.within("submenu").click(ix, cx)
    })
    .unwrap();
    draw(cx, t);
}

/// The dock: its tabs' titles, left to right, and the active one's position.
pub(super) fn dock_tabs(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> (Vec<String>, Option<usize>) {
    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        let ids = dock.tab_ids();
        let titles = ids
            .iter()
            .map(|id| dock.tab(*id).unwrap().item(cx).tab_title().to_string())
            .collect();
        let active = ids.iter().position(|id| Some(*id) == dock.active_id());
        (titles, active)
    })
}

pub(super) fn press(cx: &mut TestAppContext, t: &TestWorkspace, key: &str) {
    cx.update_window(t.window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

pub(super) fn focus_list(cx: &mut TestAppContext, t: &TestWorkspace) {
    let focus = t.workspace.read_with(cx, |ws, cx| {
        ws.list.as_ref().unwrap().read(cx).focus_handle().clone()
    });
    cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    cx.run_until_parked();
}

// covers UP-47, UP-40, UP-41: a pod row's context menu selects the row and offers Logs,
// Previous Logs and Shell; chosen before the pod has loaded, an entry waits for it; once it
// has, Shell becomes a container picker. Repeating Logs shows the open tab.
#[gpui_kit::test]
async fn a_pod_rows_menu_opens_logs_previous_logs_and_a_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;

    // No row selected: nothing to act on.
    assert_eq!(
        dispatch(cx, &t, "detail::OpenLogs", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenLogs".into()))
    );

    right_click(cx, &t, "web").await;
    let selected = t.workspace.read_with(cx, |ws, cx| {
        ws.list.as_ref().unwrap().read(cx).selected_name()
    });
    assert_eq!(selected.as_deref(), Some("web"), "a right-click selects");
    press(cx, &t, "escape");
    // The pod is still loading (on a slow server): the entries wait for it, but a forward needs
    // its uid first.
    show_loading(cx, &t);
    right_click(cx, &t, "web").await;
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Previous Logs",
            "Shell",
            "Shell with Command…",
            "Record",
            "Forward Port",
            "web is still loading",
            "",
            "Copy Name"
        ]
    );
    click_entry(cx, &t, 0);
    assert_eq!(
        dock_tabs(cx, &t).0,
        Vec::<String>::new(),
        "waits for the pod"
    );
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t), (vec!["web · app".to_owned()], Some(0)));

    // Loaded, with two containers: each entry picks one, the default marked. Previous Logs
    // lists the one that restarted.
    right_click(cx, &t, "web").await;
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Previous Logs",
            "Shell",
            "Shell with Command…",
            "Record",
            "Forward Port",
            "",
            "Copy Name"
        ]
    );
    click_entry(cx, &t, 1);
    assert_eq!(submenu(cx, &t), ["app (default)"]);
    click_submenu(cx, &t, 1);
    assert_eq!(
        dock_tabs(cx, &t),
        (
            vec!["web · app".to_owned(), "web · app (previous)".to_owned()],
            Some(1)
        )
    );
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 2);
    assert_eq!(submenu(cx, &t), ["app (default)", "sidecar"]);
    click_submenu(cx, &t, 2);
    assert_eq!(dock_tabs(cx, &t).0[2], "demo/web · sidecar");

    // Logs again from the menu shows the open tab, not a second one; so does Previous Logs
    // (Shift-Cmd-L) from the list.
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 0);
    assert_eq!(submenu(cx, &t), ["app (default)", "sidecar"]);
    click_submenu(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).1, Some(0));
    assert_eq!(dock_tabs(cx, &t).0.len(), 3);
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-l");
    let (titles, active) = dock_tabs(cx, &t);
    assert_eq!((titles.len(), active), (3, Some(1)));
}

// covers UP-47, UP-40, UP-41: on a pod with several containers the menu picks one, the default
// marked, while the keys open the default container at once: the one the
// `kubectl.kubernetes.io/default-container` annotation names, here the second.
#[gpui_kit::test]
async fn keys_open_the_default_container_and_the_menu_picks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Pod",
            "metadata": {
                "name": "web", "namespace": "demo", "uid": "uid-web",
                "annotations": {"kubectl.kubernetes.io/default-container": "sidecar"}
            },
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
            "status": {"containerStatuses": [
                {"name": "app", "restartCount": 2, "lastState": {"terminated": {"exitCode": 1}}},
                {"name": "sidecar", "restartCount": 0}
            ]}
        })),
    );
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-e");
    assert_eq!(dock_tabs(cx, &t).0, ["web · sidecar", "demo/web · sidecar"]);
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 0);
    assert_eq!(submenu(cx, &t), ["app", "sidecar (default)"]);
    click_submenu(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).0[2], "web · app");
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 2);
    assert_eq!(submenu(cx, &t), ["app", "sidecar (default)"]);
    click_submenu(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).0[3], "demo/web · app");
    // The default container never restarted: the key says so, while the menu offers the one
    // that did.
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-l");
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some(
            "Can't open the previous logs: container sidecar has not restarted, so it has no \
             previous logs."
        )
    );
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 1);
    assert_eq!(submenu(cx, &t), ["app"]);
    click_submenu(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).0[4], "web · app (previous)");
}

// covers UP-47, UP-40: keys and the registry act on the selected row too; an entry that does
// not apply is disabled.
#[gpui_kit::test]
async fn keys_act_on_the_selected_pod_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    let api = || {
        detail(json!({
            "kind": "Pod",
            "metadata": {"name": "api", "namespace": "demo", "uid": "uid-api"},
            "spec": {"containers": [{"name": "app"}]},
            "status": {"containerStatuses": [{"name": "app", "restartCount": 0}]}
        }))
    };
    focus_list(cx, &t);
    press(cx, &t, "down");
    show_loading(cx, &t);
    // It never restarted: Previous Logs in its menu is disabled, saying why.
    right_click(cx, &t, "api").await;
    show_fetched(cx, &t, api());
    let why = "container app has not restarted, so it has no previous logs";
    assert_eq!(
        menu(cx, &t),
        [
            "Logs".to_owned(),
            "Previous Logs".to_owned(),
            why.to_owned(),
            "Shell".to_owned(),
            "Shell with Command…".to_owned(),
            "Record".to_owned(),
            "Forward Port".to_owned(),
            String::new(),
            "Copy Name".to_owned()
        ]
    );
    assert_eq!(
        actions(cx, &t),
        [
            available("Logs"),
            unavailable("Previous Logs", why),
            available("Shell")
        ]
    );
    click_entry(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
    assert_eq!(refusal(cx, &t), None, "a disabled entry does not run");
    press(cx, &t, "escape");
    // Cmd-L before the pod has loaded opens its logs once it has.
    show_loading(cx, &t);
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
    show_fetched(cx, &t, api());
    assert_eq!(dock_tabs(cx, &t).0, ["api · app"]);
    assert_eq!(
        dispatch(cx, &t, "detail::OpenPreviousLogs", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenPreviousLogs".into()))
    );
    // Shift-Cmd-E opens a shell in the only container.
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-e");
    assert_eq!(dock_tabs(cx, &t).0, ["api · app", "demo/api · app"]);
    // Keys reach the action even when it cannot run: it says why.
    assert_eq!(refusal(cx, &t), None);
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-l");
    // The strip names what was refused, then why, as a sentence.
    assert_eq!(
        refusal(cx, &t),
        Some(format!("Can't open the previous logs: {why}."))
    );
    assert_eq!(dock_tabs(cx, &t).0.len(), 2);
}

// covers UP-45, UP-47: Logs on a Deployment row opens one tab for every pod, titled with the
// kind and name; it shows each pod's lines prefixed and counts the streams. Asking again shows
// the same tab.
#[gpui_kit::test]
async fn a_workload_rows_logs_merge_its_pods(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    // One wording for Logs, on pods and workloads alike: the menu, the pane and the palette.
    assert_eq!(
        open_menu(cx, &t, "web").await,
        [
            "Logs",
            "Shell",
            "Shell with Command…",
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ]
    );
    assert_eq!(registry::label::<registry::OpenLogs>(), "Open Logs");
    click_entry(cx, &t, 0);
    // The pane's button, drawn once the menu has closed.
    draw(cx, &t);
    let button = cx
        .update_window(t.window, |_, window, _| {
            window.find("detail-logs").label().map(str::to_owned)
        })
        .unwrap();
    assert_eq!(button.as_deref(), Some("Logs"));
    assert_eq!(
        dock_tabs(cx, &t),
        (vec!["Deployment/web".to_owned()], Some(0))
    );

    // The tab's session, fed by hand: two pods' lines, merged.
    let view = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).active_log().unwrap().clone());
    let mut buffer = LogBuffer::new(100);
    for (pod, text) in [
        ("web-1", "GET /a"),
        ("web-2", "GET /b"),
        ("web-1", "GET /c"),
    ] {
        let mut line = LogLine::parse(&format!("2024-05-01T12:00:00Z {text}"), false);
        line.source = Some(Arc::new(LineSource::new(pod, "app")));
        buffer.push(line);
    }
    let stream = |pod: &str| {
        StreamStatus::new(
            Arc::new(LineSource::new(pod, "app")),
            format!("uid-{pod}"),
            LogState::Streaming,
        )
    };
    let status = PodSetStatus {
        selector: Some("app=web".into()),
        pods: 2,
        streams: vec![stream("web-1"), stream("web-2")],
        max_streams: 32,
        ..Default::default()
    };
    view.update(cx, |v, cx| {
        v.stop_streaming();
        v.set_snapshot(
            Arc::new(LogSnapshot {
                lines: buffer.view(),
                state: LogState::Streaming,
                paused: false,
                held_back: 0,
                version: 1,
                pods: Some(Arc::new(status)),
                follow_notice: None,
                trimmed: false,
            }),
            cx,
        );
    });
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("log-streams").is_some() && window.try_find(("log-line", 2usize)).is_some()
    })
    .await;
    press(cx, &t, "secondary-a");
    press(cx, &t, "secondary-c");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert_eq!(
        copied,
        "[web-1/app] GET /a\n[web-2/app] GET /b\n[web-1/app] GET /c"
    );

    // Logs again, from the menu or Cmd-L in the list: the same tab.
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 0);
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    assert_eq!(
        dock_tabs(cx, &t),
        (vec!["Deployment/web".to_owned()], Some(0))
    );
    // A workload has no previous logs of its own.
    assert_eq!(
        dispatch(cx, &t, "detail::OpenPreviousLogs", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenPreviousLogs".into()))
    );
}

// covers UP-47, UP-41: Shell on a workload opens in the first ready pod (by name) of a list
// it asks for when chosen, never of the one shown; with no ready pod it is disabled, saying
// why, in the menu, the state and the pane. A menu opened before the pods are listed lists
// them and is rebuilt once they are, naming the pod.
#[gpui_kit::test]
async fn a_workload_rows_shell_opens_in_a_ready_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", false, &["app"])]));
    let why = "no pod of Deployment web is ready";
    assert_eq!(
        dispatch(cx, &t, "detail::OpenShell", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenShell".into())),
    );
    assert_eq!(
        actions(cx, &t),
        [available("Logs"), unavailable("Shell", why)]
    );
    assert_eq!(shell_button_disabled(cx, &t), Some(true));
    assert_eq!(
        open_menu(cx, &t, "web").await,
        [
            "Logs",
            "Shell",
            why,
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ]
    );
    assert_eq!(pods.asked(), 1, "the pods listed still hold");
    click_entry(cx, &t, 1);
    assert_eq!(refusal(cx, &t), None, "a disabled entry does not run");
    assert_eq!(pods.waiting(), Vec::<Freshness>::new());
    press(cx, &t, "escape");

    // The Deployment changed: the pods listed no longer hold, so Shell is enabled again; they
    // are listed again once its menu opens, and the menu is rebuilt when they are.
    let mut changed = (*deployments(&["web"])).clone();
    let mut row = (*changed.rows[0]).clone();
    row.resource_version = "2".into();
    changed.rows = vec![Arc::new(row)];
    feed(cx, &t, Arc::new(changed)).await;
    assert_eq!(
        pods.waiting(),
        Vec::<Freshness>::new(),
        "not on every change"
    );
    assert_eq!(
        open_menu(cx, &t, "web").await,
        [
            "Logs",
            "Shell",
            "Shell with Command…",
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ]
    );
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    pods.answer(
        cx,
        &t,
        Ok(vec![
            workload_pod("web-a", false, &["app"]),
            workload_pod("web-c", true, &["app"]),
            workload_pod("web-b", true, &["app"]),
        ]),
    );
    // Two ready pods: Shell is a pod picker, which names none.
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Shell",
            "Shell with Command…",
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ]
    );
    assert_eq!(shell_button_disabled(cx, &t), Some(false));
    press(cx, &t, "escape");

    // Asked for, Shell lists the pods once more, as they are now: web-b went meanwhile.
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    assert_eq!(pods.waiting(), [Freshness::Current]);
    assert_eq!(
        dock_tabs(cx, &t).0,
        Vec::<String>::new(),
        "waits for the list"
    );
    pods.answer(
        cx,
        &t,
        Ok(vec![workload_pod("web-c", true, &["app", "proxy"])]),
    );
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web-c · app"]);
    let request = t.workspace.read_with(cx, |ws, cx| {
        ws.dock
            .read(cx)
            .active_terminal()
            .unwrap()
            .read(cx)
            .request()
            .clone()
    });
    assert_eq!(
        (request.namespace.as_str(), request.pod.as_str()),
        ("demo", "web-c")
    );

    // A container, through the registry: it waits for the list too.
    dispatch(
        cx,
        &t,
        "detail::OpenContainerShell",
        json!({"container": "proxy"}),
    )
    .unwrap();
    assert_eq!(pods.waiting(), [Freshness::Current]);
    pods.answer(
        cx,
        &t,
        Ok(vec![workload_pod("web-c", true, &["app", "proxy"])]),
    );
    assert_eq!(
        dock_tabs(cx, &t).0,
        ["demo/web-c · app", "demo/web-c · proxy"]
    );
    // One the pod lacks is refused at once.
    assert_eq!(
        dispatch(
            cx,
            &t,
            "detail::OpenContainerShell",
            json!({"container": "nope"})
        ),
        Err(ActionError::Rejected {
            action: "detail::OpenContainerShell".into(),
            reason: "pod web-c has no app container nope".into()
        })
    );
    // One gone by the time the pods are listed again is refused then, saying why.
    dispatch(
        cx,
        &t,
        "detail::OpenContainerShell",
        json!({"container": "proxy"}),
    )
    .unwrap();
    pods.answer(cx, &t, Ok(vec![workload_pod("web-c", true, &["app"])]));
    assert_eq!(dock_tabs(cx, &t).0.len(), 2);
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't open a shell: pod web-c has no app container proxy.")
    );
}

// covers UP-47: a workload's pods are listed lazily and once at a time: not when it is
// selected in passing, not on each change, one list joining another, and a list nobody waits
// for any more is dropped (which aborts its request). The selector comes from the fetched
// workload when there is one.
#[gpui_kit::test]
async fn pod_lists_are_lazy_joined_and_dropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        deployments_entry(),
        deployments(&["api", "db", "web"]),
        "api",
    )
    .await;
    // Moving through the rows (key repeat) lists nothing for the rows passed over.
    for name in ["api", "db", "web"] {
        select_row(cx, &t, name);
    }
    assert_eq!(pods.asked(), 0);
    let_pods_list(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    assert_eq!(
        pods.last_pods(),
        PodSet::Workload {
            kind: flint_core::WorkloadKind::Deployment,
            name: "web".into()
        },
        "not fetched yet: the workload is read for its selector"
    );
    // The menu and Shell join the list running; Shell's current list starts after it.
    right_click(cx, &t, "web").await;
    press(cx, &t, "escape");
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    assert_eq!(pods.waiting(), [Freshness::Current]);
    // Another row: the list for web is dropped.
    select_row(cx, &t, "db");
    assert_eq!(pods.waiting(), Vec::<Freshness>::new());
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());

    // Fetched, the workload's own selector is used.
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Deployment",
            "metadata": {"name": "db", "namespace": "demo"},
            "spec": {"selector": {"matchLabels": {"app": "db"}}}
        })),
    );
    let_pods_list(cx, &t);
    assert_eq!(pods.last_pods(), PodSet::Selector("app=db".into()));
}

// covers UP-47, UP-41: a list that fails when Shell asks for it refuses Shell with its error;
// Shell never falls back on the pods listed before. Shell stays enabled (the next one lists
// again), and the pane's button says the list failed.
#[gpui_kit::test]
async fn a_failed_pod_list_refuses_shell_saying_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    pods.answer(cx, &t, Err("pods is forbidden".into()));
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new(), "not into web-a");
    let why = "the pods of Deployment web could not be listed: pods is forbidden";
    assert_eq!(refusal(cx, &t), Some(format!("Can't open a shell: {why}.")));
    assert_eq!(actions(cx, &t), [available("Logs"), available("Shell")]);
    assert_eq!(shell_button_disabled(cx, &t), Some(false));
}

// covers UP-06, UP-47: a pod list that failed is listed again when the kind's same rows are
// published again, as they are when a pause of the cluster ends, and not on a change of rows.
#[gpui_kit::test]
async fn a_failed_pod_list_is_retried_when_the_same_rows_are_published(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    let kind = deployments(&[]).kind.clone();
    let publish = |revision| {
        core.store_for_tests(flint_core::KindSnapshot {
            cluster: "kind-alpha".into(),
            kind: kind.clone(),
            state: flint_core::SyncState::Synced,
            revision,
            ..Default::default()
        })
    };
    let _first = publish(7);
    draw(cx, &t);
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo"},
            "spec": {"selector": {"matchLabels": {"app": "web"}}}
        })),
    );
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Err("\"kind-alpha\" is not connected".into()));
    assert!(pods.waiting().is_empty());

    let _changed = publish(8);
    draw(cx, &t);
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY * 10);
    draw(cx, &t);
    assert!(pods.waiting().is_empty(), "a change of rows does not retry");

    let _again = publish(8);
    draw(cx, &t);
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY * 10);
    draw(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached], "listed once more");
    pods.answer(cx, &t, Err("\"kind-alpha\" is not connected".into()));
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY * 40);
    draw(cx, &t);
    assert!(pods.waiting().is_empty(), "a failure does not loop");
}

// covers UP-06, UP-47: a namespace-limited list has no revision of its own, and its republish
// retries a failed pod list too.
#[gpui_kit::test]
async fn a_failed_pod_list_is_retried_on_a_limited_list_republish(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    let kind = deployments(&[]).kind.clone();
    let publish = |revision| {
        core.store_for_tests(flint_core::KindSnapshot {
            cluster: "kind-alpha".into(),
            kind: kind.clone(),
            state: flint_core::SyncState::Synced,
            limited_to: Some(Arc::new(flint_core::NamespaceLimit {
                listed: vec!["demo".into()],
                revisions: vec![revision],
                current: vec![true],
                ..Default::default()
            })),
            ..Default::default()
        })
    };
    let _first = publish(7);
    draw(cx, &t);
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo"},
            "spec": {"selector": {"matchLabels": {"app": "web"}}}
        })),
    );
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Err("\"kind-alpha\" is not connected".into()));

    let _changed = publish(8);
    draw(cx, &t);
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY * 10);
    draw(cx, &t);
    assert!(pods.waiting().is_empty(), "a change of rows does not retry");

    let _again = publish(8);
    draw(cx, &t);
    cx.executor()
        .advance_clock(crate::ui::detail::SHOW_PODS_DELAY * 10);
    draw(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached], "listed once more");
}

// covers UP-47, UP-41: a container shell asked for before the pod has loaded waits for it, as
// Shell does; the guard and the handler agree on a deleted pod.
#[gpui_kit::test]
async fn a_container_shell_waits_for_the_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    dispatch(
        cx,
        &t,
        "detail::OpenContainerShell",
        json!({"container": "sidecar"}),
    )
    .unwrap();
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web · sidecar"]);

    feed(cx, &t, pods(&[])).await;
    assert_eq!(
        dispatch(
            cx,
            &t,
            "detail::OpenContainerShell",
            json!({"container": "app"})
        ),
        Err(ActionError::NotAvailable(
            "detail::OpenContainerShell".into()
        ))
    );
}

// covers UP-47, UP-41: a pod that finished, or is being deleted, takes no shell: Shell is
// disabled, saying why.
#[gpui_kit::test]
async fn a_finished_pod_has_no_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "job-1", 0)]), "job-1").await;
    select_row(cx, &t, "job-1");
    let pod = |extra: Value| {
        let mut object = json!({
            "kind": "Pod",
            "metadata": {"name": "job-1", "namespace": "demo"},
            "spec": {"containers": [{"name": "app"}]},
            "status": {"containerStatuses": [{"name": "app", "restartCount": 0}]}
        });
        for (path, value) in extra.as_object().unwrap() {
            let (section, field) = path.split_once('.').unwrap();
            object[section][field] = value.clone();
        }
        detail(object)
    };
    for (extra, why) in [
        (
            json!({"status.phase": "Succeeded"}),
            "pod job-1 has finished (Succeeded)",
        ),
        (
            json!({"status.phase": "Failed"}),
            "pod job-1 has finished (Failed)",
        ),
        (
            json!({"metadata.deletionTimestamp": "2024-05-01T12:00:00Z"}),
            "pod job-1 is being deleted",
        ),
    ] {
        show_fetched(cx, &t, pod(extra));
        assert_eq!(
            dispatch(cx, &t, "detail::OpenShell", Value::Null),
            Err(ActionError::NotAvailable("detail::OpenShell".into()))
        );
        assert_eq!(actions(cx, &t)[2], unavailable("Shell", why));
        assert_eq!(shell_button_disabled(cx, &t), Some(true));
    }
    show_fetched(cx, &t, pod(json!({"status.phase": "Running"})));
    assert_eq!(actions(cx, &t)[2], available("Shell"));
}

// covers UP-47: an open menu follows what it shows: built again whenever the row's object
// changes, not only once after loading.
#[gpui_kit::test]
async fn an_open_menu_follows_its_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(
        open_menu(cx, &t, "web").await,
        [
            "Logs",
            "Previous Logs",
            "Shell",
            "Shell with Command…",
            "Record",
            "Forward Port",
            "",
            "Copy Name"
        ]
    );
    // The pod finished while the menu was open.
    let mut finished = pod_detail("web");
    finished.object["status"]["phase"] = json!("Succeeded");
    show_fetched(cx, &t, finished);
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Previous Logs",
            "Shell",
            "pod web has finished (Succeeded)",
            "Record",
            "Forward Port",
            "pod web has finished (Succeeded)",
            "",
            "Copy Name"
        ]
    );
}

// covers UP-47: right-clicking a row other than the selected one selects it, and the menu acts
// on it.
#[gpui_kit::test]
async fn right_clicking_another_row_acts_on_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    select_row(cx, &t, "api");
    show_fetched(cx, &t, pod_detail("api"));
    right_click(cx, &t, "web").await;
    let selected = t.workspace.read_with(cx, |ws, cx| {
        ws.list.as_ref().unwrap().read(cx).selected_name()
    });
    assert_eq!(selected.as_deref(), Some("web"));
    show_fetched(cx, &t, pod_detail("web"));
    click_entry(cx, &t, 0);
    click_submenu(cx, &t, 1);
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
}

// covers #496: the first right-click opens the detail pane beside the list, and the object is
// still loading. The menu stays open through those frames until it is dismissed.
#[gpui_kit::test]
async fn a_row_menu_stays_open_while_its_object_loads(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        deployments_entry(),
        deployments(&["api", "web"]),
        "web",
    )
    .await;
    draw(cx, &t);
    // Near the row's right edge, where the detail pane opens.
    cx.update_window(t.window, |_, window, cx| {
        let row = window.find("row-uid-web").bounds();
        let at = gpui_kit::point(row.size.width - gpui_kit::px(8.), row.size.height / 2.);
        window.click_with_options(
            "row-uid-web",
            gpui_kit::test::ClickOptions::new()
                .with_offset(at)
                .with_button(gpui_kit::MouseButton::Right),
            cx,
        );
    })
    .unwrap();
    show_loading(cx, &t);
    for frame in 0..4 {
        draw(cx, &t);
        let open = cx
            .update_window(t.window, |_, window, _| {
                window.try_find("popup-menu").is_some()
            })
            .unwrap();
        assert!(open, "the menu closed by frame {frame}");
    }
    press(cx, &t, "escape");
    draw(cx, &t);
    let open = cx
        .update_window(t.window, |_, window, _| {
            window.try_find("popup-menu").is_some()
        })
        .unwrap();
    assert!(!open, "escape dismisses the menu");
}

// covers #399: the arrow keys move the highlight, and a menu rebuilt by a live update keeps it on
// the same entry, so Enter still acts on it.
#[gpui_kit::test]
async fn a_rebuilt_row_menu_keeps_its_highlighted_entry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    right_click(cx, &t, "web").await;
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Previous Logs",
            "Shell",
            "Shell with Command…",
            "Record",
            "Forward Port",
            "web is still loading",
            "",
            "Copy Name"
        ]
    );
    // Logs, Previous Logs, Shell.
    for _ in 0..3 {
        press(cx, &t, "down");
    }
    let rebuilds = crate::ui::row_menu::tests::REBUILDS.with(|n| n.get());
    show_fetched(cx, &t, pod_detail("web"));
    draw(cx, &t);
    assert_ne!(
        crate::ui::row_menu::tests::REBUILDS.with(|n| n.get()),
        rebuilds,
        "the menu was rebuilt"
    );
    // Shell is a container picker now: Enter opens it.
    press(cx, &t, "enter");
    assert_eq!(
        submenu(cx, &t),
        ["app (default)", "sidecar"],
        "Enter acted on Shell"
    );
}

fn menu_open(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        window.try_find("popup-menu").is_some()
    })
    .unwrap()
}

/// A pods list of `api` and `web` with `web` loaded and the list focused.
async fn focused_pods(cx: &mut TestAppContext, t: &TestWorkspace) {
    activate(cx, t, "kind-alpha").await;
    open_list(
        cx,
        t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    select_row(cx, t, "web");
    show_fetched(cx, t, pod_detail("web"));
    focus_list(cx, t);
    draw(cx, t);
}

// covers #496: Escape closes the menu and focus returns to where it was.
#[gpui_kit::test]
async fn escape_returns_focus_from_a_row_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    assert_ne!(app_state(cx, &t).focus, Focus::List, "the menu has focus");
    press(cx, &t, "escape");
    assert!(!menu_open(cx, &t));
    assert_eq!(app_state(cx, &t).focus, Focus::List);
}

// covers #496: a click outside closes the menu.
#[gpui_kit::test]
async fn a_click_outside_closes_a_row_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    cx.update_window(t.window, |_, window, cx| window.click("row-uid-api", cx))
        .unwrap();
    assert!(!menu_open(cx, &t));
}

// covers #496: a right-click on another row replaces the menu and dismissal returns focus to
// the list.
#[gpui_kit::test]
async fn right_clicking_another_row_replaces_its_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    right_click(cx, &t, "api").await;
    draw(cx, &t);
    assert_eq!(
        app_state(cx, &t).menu.unwrap().owner.as_deref(),
        Some("row-menu-uid-api")
    );
    press(cx, &t, "escape");
    assert!(!menu_open(cx, &t));
    assert_eq!(app_state(cx, &t).focus, Focus::List);
}

#[gpui_kit::test]
async fn a_replaced_row_menu_returns_focus_to_the_original_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, workspace, model) = open_empty_workspace(cx, dir.path()).await;
    let sidebar_focus = workspace.read_with(cx, |ws, _| ws.sidebar_focus.clone());
    let core = model.read_with(cx, |model, _| model.core().clone());
    let list = cx
        .update_window(window, |_, window, cx| {
            window.focus(&sidebar_focus, cx);
            cx.new(|cx| {
                ResourceList::new(
                    core,
                    "test".into(),
                    &pods_entry(),
                    vec![],
                    Remembered::default(),
                    window,
                    cx,
                )
            })
        })
        .unwrap();

    // Open the menus directly so selecting a row does not move focus to the list first.
    let build: RowMenu = Rc::new(|menu, _, _| menu.item(PopupMenuItem::new("Logs")));
    let _replacement = cx
        .update_window(window, |_, window, cx| {
            assert!(sidebar_focus.is_focused(window));
            let replacement = list.update(cx, |_, cx| {
                let mut open = |uid: &str, replaced| {
                    let back_to = OpenRowMenu::focus_before(replaced, window, cx).unwrap();
                    let menu = OpenRowMenu::open(
                        &build,
                        uid.into(),
                        Default::default(),
                        back_to,
                        window,
                        cx,
                    );
                    assert!(menu.menu().read(cx).focus_handle(cx).is_focused(window));
                    menu
                };
                let first = open("uid-web", None);
                open("uid-api", Some(first))
            });
            replacement.menu().update(cx, |_, cx| cx.emit(DismissEvent));
            replacement
        })
        .unwrap();

    cx.update_window(window, |_, window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(sidebar_focus),
            "dismissing the replacement returns focus to the sidebar"
        );
    })
    .unwrap();
}

// covers #496: the menu closes when its row leaves the list, since it acts on that row.
#[gpui_kit::test]
async fn a_row_menu_closes_when_its_row_goes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.list.as_ref().unwrap().clone());
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", "api", 0)]), cx)
    });
    // The rows are recomputed off the main thread and the dismissal is deferred to the draw after
    // that, so wait for the menu itself to go.
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_none()
    })
    .await;
    assert!(!menu_open(cx, &t));
    assert!(!menu_open(cx, &t), "it stays closed");
    assert_eq!(app_state(cx, &t).focus, Focus::List);
}

// covers #251: a pod inserted above the right-clicked row moves the row, and its menu stays open
// on that row.
#[gpui_kit::test]
async fn a_row_menu_stays_open_when_the_list_reorders(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    let list = t
        .workspace
        .read_with(cx, |ws, _| ws.list.as_ref().unwrap().clone());
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(&[("demo", "aaa", 0), ("demo", "api", 0), ("demo", "web", 1)]),
            cx,
        )
    });
    cx.wait_for(t.window, WAIT, |window, _| {
        let tops: Vec<_> = ["aaa", "api", "web"]
            .iter()
            .filter_map(|name| window.try_find(format!("row-uid-{name}")))
            .map(|row| f32::from(row.bounds().origin.y))
            .collect();
        tops.len() == 3 && tops.is_sorted_by(|a, b| a < b)
    })
    .await;
    assert!(menu_open(cx, &t));
    assert_eq!(
        app_state(cx, &t).menu.unwrap().owner.as_deref(),
        Some("row-menu-uid-web")
    );
}

/// Pod `web` with a restarted sidecar, as fetched with `uid`.
fn web_with_sidecar(uid: &str) -> ObjectDetail {
    detail(json!({
        "kind": "Pod",
        "metadata": {"name": "web", "namespace": "demo", "uid": uid},
        "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
        "status": {"containerStatuses": [
            {"name": "app", "restartCount": 0, "state": {"running": {}}},
            {"name": "sidecar", "restartCount": 3,
             "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
        ]}
    }))
}

// A refresh can find that the pod's name now belongs to a replacement before the list drops the
// old row. Logs go by pod name, so a menu already open drops its picker and says why.
#[gpui_kit::test]
async fn a_replaced_pods_open_menu_offers_no_logs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, web_with_sidecar("uid-web"));
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 1);
    assert_eq!(submenu(cx, &t), ["sidecar"]);
    show_fetched(cx, &t, web_with_sidecar("uid-replacement"));
    assert_eq!(
        menu(cx, &t)[..4],
        [
            "Logs",
            "web was deleted",
            "Previous Logs",
            "web was deleted"
        ]
    );
    click_entry(cx, &t, 2);
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
}

// The same replaced pod from the keys, the pane's state and the registry: nothing opens, and
// the keys and the pane's state say why.
#[gpui_kit::test]
async fn a_replaced_pod_refuses_logs_from_the_keys(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, web_with_sidecar("uid-web"));
    show_fetched(cx, &t, web_with_sidecar("uid-replacement"));
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
    let logs = actions(cx, &t).remove(0);
    assert_eq!(
        (logs.enabled, logs.reason.as_deref()),
        (false, Some("web was deleted"))
    );
    // A deleted pane offers no container's logs at all: the registry finds nothing to run.
    let refused = dispatch(
        cx,
        &t,
        "detail::OpenContainerLogs",
        json!({"container": "sidecar", "previous": true}),
    )
    .unwrap_err();
    assert!(
        format!("{refused:?}").contains("NotAvailable"),
        "{refused:?}"
    );
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
}

// covers #251: a crash-looping sidecar's previous logs open from the row menu although the
// default container never restarted.
#[gpui_kit::test]
async fn previous_logs_open_for_a_restarted_sidecar(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
            "status": {"containerStatuses": [
                {"name": "app", "restartCount": 0, "state": {"running": {}}},
                {"name": "sidecar", "restartCount": 3,
                 "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
            ]}
        })),
    );
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 1);
    assert_eq!(submenu(cx, &t), ["sidecar"]);
    click_submenu(cx, &t, 1);
    let (tabs, _) = dock_tabs(cx, &t);
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    let request = t.workspace.read_with(cx, |ws, cx| {
        ws.dock
            .read(cx)
            .active_log()
            .unwrap()
            .read(cx)
            .request()
            .clone()
    });
    assert!(request.previous, "the picker opens the previous instance");
    assert_eq!(request.cluster.to_string(), "kind-alpha");
    let flint_core::LogSubject::Pod(target) = request.subject else {
        panic!("a pod's logs: {:?}", request.subject);
    };
    assert_eq!(
        (
            target.namespace.as_str(),
            target.pod.as_str(),
            target.container.as_deref()
        ),
        ("demo", "web", Some("sidecar"))
    );
}

// covers #496: a window that gets smaller dismisses the menu, whose limits were worked out for
// the old size, and focus returns.
#[gpui_kit::test]
async fn a_shrunk_window_closes_a_row_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    right_click(cx, &t, "web").await;
    let size = cx
        .update_window(t.window, |_, window, _| window.viewport_size())
        .unwrap();
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(gpui_kit::size(size.width - gpui_kit::px(40.), size.height));
    assert!(!menu_open(cx, &t));
    assert_eq!(app_state(cx, &t).focus, Focus::List);
}

// covers UP-47, UP-40: an action that waited does not take focus from where the user went
// meanwhile (its tab still opens); one whose focus stayed put takes it. It shows that it waits,
// and gives up, saying so, if its object never loads.
#[gpui_kit::test]
async fn a_late_action_keeps_focus_and_gives_up_in_time(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    let waiting = app_state(cx, &t)
        .detail
        .unwrap()
        .banners
        .into_iter()
        .find(|b| b.id == "detail-pending")
        .map(|b| b.text);
    assert_eq!(waiting.as_deref(), Some("Logs opens once web has loaded"));
    // The user moves to the filter meanwhile.
    dispatch(cx, &t, "resource_list::FocusFilter", Value::Null).unwrap();
    draw(cx, &t);
    assert_eq!(app_state(cx, &t).focus, Focus::ListFilter);
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t), (vec!["web · app".to_owned()], Some(0)));
    assert_eq!(app_state(cx, &t).focus, Focus::ListFilter, "focus stayed");

    // Focus left where it was: the tab takes it.
    show_loading(cx, &t);
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-l");
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t).1, Some(1));
    assert_ne!(app_state(cx, &t).focus, Focus::List, "the tab took focus");

    // Never loaded: it gives up, saying so.
    show_loading(cx, &t);
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-e");
    cx.executor().advance_clock(PENDING_TIMEOUT);
    draw(cx, &t);
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't open a shell: gave up waiting for web to load (30 s).")
    );
    let state = app_state(cx, &t).detail.unwrap();
    assert!(state.banners.iter().all(|b| b.id != "detail-pending"));
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t).0.len(), 2, "no shell once given up");
}

// covers UP-47: a pending action whose object fails to load says why.
#[gpui_kit::test]
async fn a_pending_action_on_a_failed_fetch_says_why(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    let detail_view = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    detail_view.update(cx, |d, cx| {
        d.show_failed("the server is unavailable".into(), cx)
    });
    draw(cx, &t);
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't open a shell: the pod could not be fetched: the server is unavailable.")
    );
}

// covers UP-47, UP-45: the selector logs action opens one tab for the pods a label selector
// matches, and refuses an empty selector.
#[gpui_kit::test]
async fn selector_logs_open_from_the_palette(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    assert_eq!(
        dispatch(
            cx,
            &t,
            "logs::OpenSelectorLogs",
            json!({"namespace": "demo", "selector": "app=web"})
        ),
        Err(ActionError::NotAvailable("logs::OpenSelectorLogs".into())),
        "no active cluster"
    );
    activate(cx, &t, "kind-alpha").await;
    assert!(matches!(
        dispatch(
            cx,
            &t,
            "logs::OpenSelectorLogs",
            json!({"namespace": "demo", "selector": " "})
        ),
        Err(ActionError::Rejected { .. })
    ));
    for _ in 0..2 {
        dispatch(
            cx,
            &t,
            "logs::OpenSelectorLogs",
            json!({"namespace": "demo", "selector": "app=web"}),
        )
        .unwrap();
        draw(cx, &t);
    }
    assert_eq!(dock_tabs(cx, &t), (vec!["-l app=web".to_owned()], Some(0)));
}

// covers UP-47: once the row's cluster is not connected, Logs and Shell are disabled and the
// workspace says why.
#[gpui_kit::test]
async fn a_cluster_that_is_not_connected_disables_the_actions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    dispatch(
        cx,
        &t,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    draw(cx, &t);
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dispatch(cx, &t, "detail::OpenShell", Value::Null), Ok(()));
    // Disconnected, the list and the pane stay: the pane's buttons are disabled, saying why
    // without hovering.
    let set_state = |cx: &mut TestAppContext, state: ConnectionState| {
        t.model.update(cx, |model, cx| {
            for cluster in &mut model.clusters {
                cluster.state = state.clone();
            }
            cx.notify();
        });
        draw(cx, &t);
    };
    set_state(cx, ConnectionState::Disconnected);
    assert_eq!(logs_button_disabled(cx, &t), Some(true));
    assert_eq!(shell_button_disabled(cx, &t), Some(true));
    assert_eq!(
        captions(cx, &t),
        ["Can't open the logs or a shell: kind-alpha is not connected."]
    );
    set_state(
        cx,
        ConnectionState::Failed(SafeErrorText::reduced("connection refused")),
    );
    let detail_view = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    assert_eq!(
        detail_view.read_with(cx, |d, _| d.action_captions()),
        ["Can't open the logs or a shell: kind-alpha is not connected: connection refused."]
    );
    for action in [
        "detail::OpenLogs",
        "detail::OpenPreviousLogs",
        "detail::OpenShell",
        "logs::OpenSelectorLogs",
    ] {
        let args = match action {
            "logs::OpenSelectorLogs" => json!({"namespace": "demo", "selector": "app=web"}),
            _ => Value::Null,
        };
        assert_eq!(
            dispatch(cx, &t, action, args),
            Err(ActionError::NotAvailable(action.into()))
        );
    }
    let reason = t
        .workspace
        .read_with(cx, |ws, cx| ws.sessions_blocked("kind-alpha", cx));
    assert_eq!(
        reason.as_deref(),
        Some("kind-alpha is not connected: connection refused")
    );
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web · app"]);
    // Every entry is unavailable, saying why.
    let why = "kind-alpha is not connected: connection refused";
    assert_eq!(
        actions(cx, &t),
        [
            unavailable("Logs", why),
            unavailable("Previous Logs", why),
            unavailable("Shell", why)
        ]
    );
    // A long error shows as core's summary of it: one line, quoted values hidden.
    let long = format!("connection refused by \"{}\"\nsecond line", "x".repeat(300));
    let summary = SafeErrorText::reduced(&long);
    t.model.update(cx, |model, cx| {
        for cluster in &mut model.clusters {
            cluster.state = ConnectionState::Failed(summary.clone());
        }
        cx.notify();
    });
    let shown = actions(cx, &t)[0].reason.clone().unwrap();
    assert_eq!(shown, format!("kind-alpha is not connected: {summary}"));
    assert!(!shown.contains('\n') && !shown.contains("xxx"), "{shown}");
    // A session asked for anyway (a pending action that loads late) is refused, saying why.
    let request = t.workspace.read_with(cx, |ws, cx| {
        ws.dock
            .read(cx)
            .active_terminal()
            .unwrap()
            .read(cx)
            .request()
            .clone()
    });
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_shell(request, true, window, cx))
    })
    .unwrap();
    let why = refusal(cx, &t).unwrap();
    assert!(
        why.starts_with("Can't open a shell: kind-alpha is not connected"),
        "{why}"
    );
}

// covers UP-42, UP-47: a log tab opened from a row's menu frees everything once the tab closes
// and the row goes: the tab's view and session, and the menu (docs/TESTING.md, "Memory leaks").
#[gpui_kit::test]
async fn a_tab_opened_from_a_row_leaks_nothing_once_closed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    dispatch(
        cx,
        &t,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    draw(cx, &t);
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 0);
    let (id, view) = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        let id = dock.active_id().unwrap();
        let DockTab::Logs(view) = dock.tab(id).unwrap() else {
            panic!("a log tab")
        };
        (id, view.downgrade())
    });
    dispatch(cx, &t, "dock::CloseTab", json!({ "tab": id })).unwrap();
    draw(cx, &t);
    assert!(view.upgrade().is_none(), "closing the tab ends its session");
    // gpui-component keeps a trigger's last menu until the trigger is no longer drawn: the
    // Deployment is deleted. The detail pane then shows it as deleted, with what that draws
    // (a disabled Shell), until it is closed too.
    feed(cx, &t, deployments(&[])).await;
    dispatch(cx, &t, "resource_list::CloseDetail", Value::Null).unwrap();
    draw(cx, &t);
    draw(cx, &t);
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

/// Feeds the open list `snapshot` and waits until it shows it: the core filters and sorts its
/// rows on its own runtime, which the test executor does not wait for.
pub(super) async fn feed(cx: &mut TestAppContext, t: &TestWorkspace, snapshot: Arc<KindSnapshot>) {
    let list = t.workspace.read_with(cx, |ws, _| ws.list.clone().unwrap());
    list.update(cx, |list, cx| list.set_snapshot(snapshot.clone(), cx));
    cx.wait_for(t.window, WAIT, move |_, cx| {
        Arc::ptr_eq(list.read(cx).shown().0, &snapshot)
    })
    .await;
    draw(cx, t);
}

/// Selects the row of `name` in `demo` and draws.
pub(super) fn select_row(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    dispatch(
        cx,
        t,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": name}),
    )
    .unwrap();
    draw(cx, t);
}

// covers UP-47: an action that comes right after moving to another row, before the window
// draws again (a quick key, an automation step), acts on the new row once it has loaded: not
// on the row left, and it is not lost.
#[gpui_kit::test]
async fn an_action_right_after_moving_rows_acts_on_the_new_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    select_row(cx, &t, "api");
    show_fetched(cx, &t, pod_detail("api"));

    // The test platform draws after every update, so select web and ask for its logs in one
    // update, as two events the app handles before its next frame. The pane left stays alive
    // meanwhile, as an entity may.
    let api = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    let workspace = t.workspace.clone();
    let list = t.workspace.read_with(cx, |ws, _| ws.list.clone().unwrap());
    cx.update_window(t.window, |_, window, cx| {
        let selected = Selected {
            uid: "uid-web".into(),
            name: "web".into(),
            namespace: Some("demo".into()),
            resource_version: "1".into(),
        };
        workspace.update(cx, |ws, cx| {
            ws.on_list_event(&list, &ListEvent::Selected(Some(selected)), window, cx);
            // Still loading, as on a slow server.
            let web = ws.detail.clone().unwrap();
            web.update(cx, |d, cx| d.show_loading(cx));
        });
        registry::dispatch("detail::OpenLogs", Value::Null, window, cx).unwrap();
    })
    .unwrap();
    drop(api);
    cx.run_until_parked();
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new(), "waits for web");
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
}

// covers UP-47, UP-41: a deleted workload or pod has no shell: Shell is disabled and says why,
// though the pods listed before still show.
#[gpui_kit::test]
async fn a_deleted_object_has_no_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods_listed = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    pods_listed.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    assert_eq!(actions(cx, &t)[1], available("Shell"));

    feed(cx, &t, deployments(&[])).await;
    assert_eq!(
        dispatch(cx, &t, "detail::OpenShell", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenShell".into()))
    );
    assert_eq!(actions(cx, &t)[1], unavailable("Shell", "web was deleted"));
    assert_eq!(shell_button_disabled(cx, &t), Some(true));

    // The same for a pod.
    open_list(cx, &t, pods_entry(), pods(&[("demo", "api", 0)]), "api").await;
    select_row(cx, &t, "api");
    show_fetched(cx, &t, pod_detail("api"));
    feed(cx, &t, pods(&[])).await;
    assert_eq!(
        dispatch(cx, &t, "detail::OpenShell", Value::Null),
        Err(ActionError::NotAvailable("detail::OpenShell".into()))
    );
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
}

/// Bumps the selected Deployment `web`'s resourceVersion, as a change of it does.
async fn change_web(cx: &mut TestAppContext, t: &TestWorkspace, version: &str) {
    let mut changed = (*deployments(&["web"])).clone();
    let mut row = (*changed.rows[0]).clone();
    row.resource_version = version.into();
    changed.rows = vec![Arc::new(row)];
    feed(cx, t, Arc::new(changed)).await;
}

// covers UP-47, UP-41: what the shown pods say does not outlive a change of the workload or a
// failed list: Shell is then enabled (it lists the pods itself when chosen), the keys and the
// button agree, and the pods are listed again soon (once, however often the workload changes).
// A failed list is not retried on a timer.
#[gpui_kit::test]
async fn a_stale_or_failed_pod_list_does_not_disable_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", false, &["app"])]));
    assert_eq!(shell_button_disabled(cx, &t), Some(true), "none ready");

    // Its pods became ready: the Deployment changes, more than once.
    change_web(cx, &t, "2").await;
    change_web(cx, &t, "3").await;
    assert_eq!(shell_button_disabled(cx, &t), Some(false));
    assert_eq!(actions(cx, &t)[1], available("Shell"));
    assert_eq!(pods.asked(), 1);
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached], "listed again, once");
    // It changes again while that list runs: the next relist uses twice the initial delay.
    change_web(cx, &t, "4").await;
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    cx.executor()
        .advance_clock(crate::ui::detail::RELIST_DELAY * 2);
    draw(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    assert_eq!(
        open_menu(cx, &t, "web").await,
        [
            "Logs",
            "Shell in web-a",
            "Shell with Command…",
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ]
    );
    press(cx, &t, "escape");

    // A failed list: Shell stays enabled, and the keys run it.
    // (The relists so far came from the timer, so the delay is still backed off: 8 s.)
    change_web(cx, &t, "5").await;
    cx.executor()
        .advance_clock(crate::ui::detail::RELIST_DELAY * 4);
    draw(cx, &t);
    pods.answer(cx, &t, Err("the server is busy".into()));
    assert_eq!(shell_button_disabled(cx, &t), Some(false));
    assert_eq!(dispatch(cx, &t, "detail::OpenShell", Value::Null), Ok(()));
    assert_eq!(pods.waiting(), [Freshness::Current]);
    pods.answer(cx, &t, Err("the server is busy".into()));
    // Not retried on a timer.
    let asked = pods.asked();
    cx.executor()
        .advance_clock(crate::ui::detail::RELIST_DELAY * 10);
    draw(cx, &t);
    assert_eq!(pods.asked(), asked);
}

// covers UP-47: a workload that keeps changing has its pods relisted at a growing delay, but
// one quiet for 30 s goes back to the first delay.
#[gpui_kit::test]
async fn a_quiet_workload_relists_soon_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    let ready = || Ok(vec![workload_pod("web-a", true, &["app"])]);
    pods.answer(cx, &t, ready());
    change_web(cx, &t, "2").await;
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, &t);
    // It changes while that list runs: the next relist waits twice as long.
    change_web(cx, &t, "3").await;
    pods.answer(cx, &t, ready());
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, &t);
    assert!(pods.waiting().is_empty(), "backed off");
    // Quiet for 30 s: the relist that was due ran, and the delay starts over.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    draw(cx, &t);
    pods.answer(cx, &t, ready());
    change_web(cx, &t, "4").await;
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, &t);
    assert_eq!(pods.waiting(), [Freshness::Cached], "the first delay again");
}

// covers UP-47: a Shell that gave up waiting drops its list: the next Shell lists again
// instead of joining one that hangs.
#[gpui_kit::test]
async fn a_shell_that_gave_up_drops_its_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    assert_eq!(pods.waiting(), [Freshness::Current]);
    cx.executor().advance_clock(PENDING_TIMEOUT);
    draw(cx, &t);
    assert_eq!(pods.waiting(), Vec::<Freshness>::new(), "dropped");
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    assert_eq!(pods.waiting(), [Freshness::Current], "a list of its own");
    pods.answer(cx, &t, Ok(vec![workload_pod("web-a", true, &["app"])]));
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web-a · app"]);
}

// covers UP-47, UP-40: the reason an action did not open goes once it no longer applies: when
// the selection clears, another list opens, or after a while.
#[gpui_kit::test]
async fn a_refusal_goes_when_it_no_longer_applies(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    let refuse = |cx: &mut TestAppContext| {
        let workspace = t.workspace.clone();
        workspace.update(cx, |ws, cx| ws.refuse("Shell: no".into(), cx));
        draw(cx, &t);
    };
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    refuse(cx);
    assert_eq!(refusal(cx, &t).as_deref(), Some("Shell: no"));
    cx.executor()
        .advance_clock(crate::ui::workspace::ACTION_ERROR_SHOWN);
    draw(cx, &t);
    assert_eq!(refusal(cx, &t), None, "after a while");

    refuse(cx);
    dispatch(cx, &t, "resource_list::CloseDetail", Value::Null).unwrap();
    draw(cx, &t);
    assert_eq!(refusal(cx, &t), None, "the selection cleared");

    refuse(cx);
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    assert_eq!(refusal(cx, &t), None, "another list");
}

/// Whether the detail pane's Logs button is drawn disabled (`None`: not drawn).
fn logs_button_disabled(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<bool> {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        window
            .try_find("detail-logs")
            .map(|b| b.disabled() == Some(true))
    })
    .unwrap()
}

/// The captions under the detail pane's buttons, as drawn.
fn captions(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        gpui_kit::base::test_support::texts(window)
            .into_iter()
            .map(|t| t.text().to_owned())
            .filter(|t| t.starts_with("Can't"))
            .collect()
    })
    .unwrap()
}

// covers UP-47: the pane says why Logs or Shell cannot open in a caption under its buttons, not
// only in their tooltips; Logs stays, disabled, when the pod could not be fetched.
#[gpui_kit::test]
async fn the_pane_says_why_under_its_buttons(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let lister = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    // Loading: both wait, so both are enabled and nothing is said.
    show_loading(cx, &t);
    assert_eq!(logs_button_disabled(cx, &t), Some(false));
    assert_eq!(captions(cx, &t), Vec::<String>::new());
    // The fetch failed: both are disabled, the reason said once.
    let detail_view = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    detail_view.update(cx, |d, cx| d.show_failed("Forbidden: no".into(), cx));
    assert_eq!(logs_button_disabled(cx, &t), Some(true));
    assert_eq!(shell_button_disabled(cx, &t), Some(true));
    // The body says what the server said; the caption does not repeat it.
    assert_eq!(
        captions(cx, &t),
        ["Can't open the logs or a shell until the pod is fetched."]
    );
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(logs_button_disabled(cx, &t), Some(false));
    assert_eq!(captions(cx, &t), Vec::<String>::new());

    // A Deployment with no ready pod: Shell alone.
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    lister.answer(cx, &t, Ok(vec![workload_pod("web-a", false, &["app"])]));
    assert_eq!(shell_button_disabled(cx, &t), Some(true));
    assert_eq!(
        captions(cx, &t),
        ["Can't open a shell: no pod of Deployment web is ready."]
    );
}

// covers UP-47: a deleted pod's Shell is disabled, but the caption leaves the "deleted" to the
// pane's notice instead of saying it again.
#[gpui_kit::test]
async fn a_deleted_pod_gets_no_caption(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    let detail_view = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    detail_view.update(cx, |d, cx| d.mark_gone(cx));
    assert_eq!(shell_button_disabled(cx, &t), Some(true));
    assert_eq!(captions(cx, &t), Vec::<String>::new());
}

// covers UP-47, UP-40, UP-41: on a multi-container pod each picker shows the key of the action
// on its default container's entry, so the keys stay visible; the pane's picker marks the
// default and its tooltip names what the key opens. A container that is not running is listed
// disabled in the Shell picker, and a native sidecar is an app container.
#[gpui_kit::test]
async fn pickers_show_the_keys_and_which_containers_run(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {
                "initContainers": [{"name": "mesh", "restartPolicy": "Always"}],
                "containers": [{"name": "app"}, {"name": "worker"}]
            },
            "status": {
                "initContainerStatuses": [{"name": "mesh", "state": {"running": {}}}],
                "containerStatuses": [
                    {"name": "app", "state": {"running": {}}},
                    {"name": "worker", "restartCount": 4,
                     "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
                ]
            }
        })),
    );
    // The pane's Logs picker: the default marked, the tooltip naming what Cmd-L opens.
    let tooltip = t.description(cx, "detail-logs");
    let keys = registry::key_hint("secondary-l");
    assert_eq!(
        tooltip.as_deref(),
        Some(format!("Choose a container ({keys} opens app, the default)").as_str())
    );
    cx.update_window(t.window, |_, window, cx| window.click("detail-logs", cx))
        .unwrap();
    let entries: Vec<String> = menu(cx, &t).into_iter().filter(|e| !e.is_empty()).collect();
    assert_eq!(
        entries,
        [
            "Container",
            "mesh",
            "app (default)",
            "worker",
            "Previous instance",
            "worker"
        ]
    );
    press(cx, &t, "escape");

    // The row's Shell picker: the sidecar is offered, the crash-looping one disabled; the
    // default's entry shows Shift-Cmd-E.
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 2);
    assert_eq!(
        submenu(cx, &t),
        ["mesh", "app (default)", "worker (not running)"]
    );
    let shown_keys = cx
        .update_window(t.window, |_, window, _| {
            gpui_kit::base::test_support::texts(window)
                .into_iter()
                .map(|t| t.text().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap();
    let shell_keys = gpui_kit::component::kbd::Kbd::format(
        &gpui_kit::Keystroke::parse(if cfg!(target_os = "macos") {
            "cmd-shift-e"
        } else {
            "ctrl-shift-e"
        })
        .unwrap(),
    );
    assert!(
        shown_keys.contains(&shell_keys),
        "{shell_keys} in {shown_keys:?}"
    );
    // The disabled one does nothing.
    click_submenu(cx, &t, 3);
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new());
}

// covers UP-41, UP-47: when the default container is not running, Shift-Cmd-E refuses with the
// reason its "(default, not running)" entry shows, while the picker still offers the others.
#[gpui_kit::test]
async fn the_key_refuses_a_default_container_that_is_not_running(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(
        cx,
        &t,
        detail(json!({
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
            "status": {"containerStatuses": [
                {"name": "app", "state": {"waiting": {"reason": "CrashLoopBackOff"}}},
                {"name": "sidecar", "state": {"running": {}}}
            ]}
        })),
    );
    focus_list(cx, &t);
    press(cx, &t, "secondary-shift-e");
    assert_eq!(dock_tabs(cx, &t).0, Vec::<String>::new(), "no doomed shell");
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't open a shell: container app is not running.")
    );
    // The pane's Shell is still a picker, and says nothing against it.
    assert_eq!(shell_button_disabled(cx, &t), Some(false));
    assert_eq!(captions(cx, &t), Vec::<String>::new());
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 3); // After Logs, Previous Logs and its reason.
    assert_eq!(submenu(cx, &t), ["app (default, not running)", "sidecar"]);
    click_submenu(cx, &t, 2);
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web · sidecar"]);
}

// covers UP-47: the strip that says why takes a row of its own under the list and the pane,
// above the dock, so it covers none of them, and stays one line high however long the reason
// is (the whole sentence is in its tooltip).
#[gpui_kit::test]
async fn the_refusal_strip_covers_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    // A dock tab, so the dock shows below the strip.
    dispatch(cx, &t, "detail::OpenLogs", Value::Null).unwrap();
    draw(cx, &t);
    let strip = |cx: &mut TestAppContext, why: String| {
        let workspace = t.workspace.clone();
        workspace.update(cx, |ws, cx| ws.refuse(why, cx));
        draw(cx, &t);
        cx.update_window(t.window, |_, window, _| {
            let bounds = |id: &'static str| window.find(id).bounds();
            (
                bounds("action-error"),
                bounds("detail"),
                bounds("row-uid-web"),
                bounds("dock-pane"),
            )
        })
        .unwrap()
    };
    let (short, detail, row, dock) = strip(cx, "Can't open a shell: no.".into());
    assert!(short.top() >= detail.bottom(), "{short:?} under {detail:?}");
    assert!(short.top() >= row.bottom(), "{short:?} under {row:?}");
    assert!(short.bottom() <= dock.top(), "{short:?} over {dock:?}");
    let long = format!("Can't open a shell: {}.", "a long reason ".repeat(60));
    let (long, ..) = strip(cx, long);
    assert_eq!(long.size.height, short.size.height, "one line");
}

// covers UP-47, UP-41: a tab that opens late while the user types in a dock tab opens behind
// it: the tab in use stays shown and keeps focus, so keys are not lost to a hidden tab.
#[gpui_kit::test]
async fn a_late_tab_opens_behind_the_dock_tab_in_use(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    select_row(cx, &t, "api");
    show_fetched(cx, &t, pod_detail("api"));
    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    draw(cx, &t);
    let shell = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).active_id().unwrap());

    // Logs of web, asked for from the list before web has loaded.
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    focus_list(cx, &t);
    press(cx, &t, "secondary-l");
    // The user goes back to the shell and types there.
    let terminal = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        crate::ui::dock::DockItem::tab_focus(dock.active_terminal().unwrap().read(cx))
    });
    cx.update_window(t.window, |_, window, cx| window.focus(&terminal, cx))
        .unwrap();
    draw(cx, &t);
    show_fetched(cx, &t, pod_detail("web"));
    let (titles, _) = dock_tabs(cx, &t);
    assert_eq!(titles, ["demo/api · app", "web · app"], "opened");
    let active = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).active_id());
    assert_eq!(active, Some(shell), "the shell stays shown");
    let focused = cx
        .update_window(t.window, |_, window, _| terminal.is_focused(window))
        .unwrap();
    assert!(focused, "and keeps focus");
}

// covers UP-40: `FLINT_VIEW=…#logs` opens the pod's logs once it loads, and the tab takes
// focus: no key asked for it, so there is nothing to keep focus for.
#[gpui_kit::test]
async fn logs_asked_for_at_startup_take_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_loading(cx, &t);
    let detail_view = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    detail_view.update(cx, |d, cx| d.open_logs_when_loaded(cx));
    focus_list(cx, &t);
    show_fetched(cx, &t, pod_detail("web"));
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
    assert_ne!(app_state(cx, &t).focus, Focus::List, "the tab took focus");
}

// covers UP-47: a dismissed menu stops following its row, so it is not built again.
#[gpui_kit::test]
async fn a_dismissed_menu_is_not_built_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    right_click(cx, &t, "web").await;
    press(cx, &t, "escape");
    let rebuilds = crate::ui::row_menu::tests::REBUILDS.with(|n| n.get());
    let mut finished = pod_detail("web");
    finished.object["status"]["phase"] = json!("Succeeded");
    show_fetched(cx, &t, finished);
    assert_eq!(
        crate::ui::row_menu::tests::REBUILDS.with(|n| n.get()),
        rebuilds
    );
}

// covers UP-47: a menu entry refused as not available says why in the user's words, from the
// row's actions, never by the action's internal name.
#[gpui_kit::test]
async fn a_refused_entry_says_why_in_words(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, pods_entry(), pods(&[("demo", "web", 1)]), "web").await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    t.model.update(cx, |model, cx| {
        for cluster in &mut model.clusters {
            cluster.state = ConnectionState::Failed(SafeErrorText::reduced("connection refused"));
        }
        cx.notify();
    });
    let why = t.workspace.read_with(cx, |ws, cx| {
        crate::ui::row_menu::refusal(
            ws,
            &registry::OpenShell,
            &ActionError::NotAvailable("detail::OpenShell".into()),
            cx,
        )
    });
    assert_eq!(
        why,
        "Can't open a shell: kind-alpha is not connected: connection refused."
    );
}

// covers #251: a workload with several ready pods offers its Shell as a pod picker, by name,
// the first being what the key opens; a pod with several containers has a row per container,
// and the choice opens in that pod, not the first one.
#[gpui_kit::test]
async fn a_workload_rows_shell_picks_the_pod_then_the_container(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    let listed = || {
        Ok(vec![
            workload_pod("web-c", true, &["app", "sidecar"]),
            workload_pod("web-b", true, &["app"]),
            workload_pod("web-a", false, &["app"]),
            workload_pod("web-d", true, &["app"]),
        ])
    };
    pods.answer(cx, &t, listed());
    right_click(cx, &t, "web").await;
    assert_eq!(
        menu(cx, &t),
        [
            "Logs",
            "Shell",
            "Shell with Command…",
            "Show Pods",
            "Record",
            "",
            "Copy Name",
            "",
            "Scale…",
            "Rollout Restart…",
            "Undo Rollout…"
        ],
        "several pods: no pod is named in the entry"
    );
    click_entry(cx, &t, 1);
    assert_eq!(
        submenu(cx, &t),
        [
            "web-b (default)",
            "web-c \u{b7} app",
            "web-c \u{b7} sidecar",
            "web-d"
        ],
        "the ready pods by name, a row per container of a pod with several"
    );
    // The container of a pod with several opens in that pod, once the pods were listed again.
    click_submenu(cx, &t, 3);
    assert_eq!(pods.waiting(), [Freshness::Current]);
    pods.answer(cx, &t, listed());
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web-c \u{b7} sidecar"]);

    // A pod that is not ready is refused, saying so.
    let refused = dispatch(
        cx,
        &t,
        "detail::OpenContainerShell",
        json!({"container": "app", "pod": "web-a"}),
    );
    let said = match refused {
        Err(e) => e.to_string(),
        Ok(_) => {
            pods.answer(cx, &t, listed());
            refusal(cx, &t).unwrap_or_default()
        }
    };
    assert!(said.contains("pod web-a is not ready"), "{said}");
    assert_eq!(dock_tabs(cx, &t).0.len(), 1);

    // A pod that is gone by the time the pods are listed again is refused, saying so.
    dispatch(
        cx,
        &t,
        "detail::OpenContainerShell",
        json!({"container": "app", "pod": "web-d"}),
    )
    .unwrap();
    pods.answer(cx, &t, Ok(vec![workload_pod("web-c", true, &["app"])]));
    assert_eq!(dock_tabs(cx, &t).0.len(), 1);
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't open a shell: pod web-d is gone.")
    );
}

// covers UP-41: the detail pane's Shell offers a workload's ready pods as its row's menu does, and
// opens the one picked; the key opens the default at once. With one ready pod it opens at once too.
#[gpui_kit::test]
async fn a_workload_panes_shell_picks_the_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    select_row(cx, &t, "web");
    let_pods_list(cx, &t);
    let listed = || {
        Ok(vec![
            workload_pod("web-c", true, &["app", "sidecar"]),
            workload_pod("web-b", true, &["app"]),
            workload_pod("web-a", false, &["app"]),
        ])
    };
    pods.answer(cx, &t, listed());
    draw(cx, &t);
    t.click(cx, "detail-shell");
    draw(cx, &t);
    assert_eq!(
        menu(cx, &t)[1..],
        [
            "web-b (default)",
            "web-c \u{b7} app",
            "web-c \u{b7} sidecar"
        ]
    );
    assert_eq!(
        dock_tabs(cx, &t).0,
        Vec::<String>::new(),
        "nothing opened yet"
    );
    click_entry(cx, &t, 3);
    assert_eq!(pods.waiting(), [Freshness::Current], "listed again first");
    pods.answer(cx, &t, listed());
    assert_eq!(dock_tabs(cx, &t).0, ["demo/web-c \u{b7} sidecar"]);

    dispatch(cx, &t, "detail::OpenShell", Value::Null).unwrap();
    pods.answer(cx, &t, listed());
    assert_eq!(dock_tabs(cx, &t).0.len(), 2);
    assert!(!menu_open(cx, &t));
}

// covers #251: Shift-F10 and the Menu key open the menu of the selected row, and focus and
// Escape behave as with a right-click.
#[gpui_kit::test]
async fn keys_open_the_menu_of_the_selected_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    assert!(!menu_open(cx, &t));
    for key in ["shift-f10", "menu"] {
        press(cx, &t, key);
        assert!(menu_open(cx, &t), "{key} opens the menu");
        assert_ne!(app_state(cx, &t).focus, Focus::List, "the menu has focus");
        assert_eq!(
            menu(cx, &t).first().map(String::as_str),
            Some("Logs"),
            "on the selected row"
        );
        press(cx, &t, "escape");
        assert!(!menu_open(cx, &t));
        assert_eq!(app_state(cx, &t).focus, Focus::List);
    }
}

// covers #251: Show Row Menu from the palette acts on the selected row with focus in the detail
// pane, rather than being offered and doing nothing.
#[gpui_kit::test]
async fn show_row_menu_works_with_focus_in_the_detail_pane(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    focused_pods(cx, &t).await;
    let focus = t.workspace.read_with(cx, |ws, cx| {
        ws.detail.as_ref().unwrap().read(cx).focus_handle().clone()
    });
    cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    cx.run_until_parked();
    assert_ne!(app_state(cx, &t).focus, Focus::List);
    assert!(!menu_open(cx, &t));
    dispatch(cx, &t, "resource_list::ShowRowMenu", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(menu_open(cx, &t), "the menu opens on the selected row");
    assert_eq!(menu(cx, &t).first().map(String::as_str), Some("Logs"));
}

// covers #268: the streams list of a workload tab opens one pod's logs in a tab of its own, on
// the workload tab's cluster and namespace; it needs a workload tab shown and a pod and container.
#[gpui_kit::test]
async fn a_workload_tab_opens_one_pods_logs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pod_logs = json!({"pod": "web-1", "container": "app"});
    activate(cx, &t, "kind-alpha").await;
    assert_eq!(
        dispatch(cx, &t, "logs::OpenPodLogs", pod_logs.clone()),
        Err(ActionError::NotAvailable("logs::OpenPodLogs".into())),
        "no workload tab shown"
    );
    dispatch(
        cx,
        &t,
        "logs::OpenSelectorLogs",
        json!({"namespace": "demo", "selector": "app=web"}),
    )
    .unwrap();
    draw(cx, &t);
    assert!(matches!(
        dispatch(
            cx,
            &t,
            "logs::OpenPodLogs",
            json!({"pod": " ", "container": "app"})
        ),
        Err(ActionError::Rejected { .. })
    ));
    dispatch(cx, &t, "logs::OpenPodLogs", pod_logs.clone()).unwrap();
    draw(cx, &t);
    let shown = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        let tabs = dock.tab_ids().len();
        match dock
            .tab(dock.shown_tab().unwrap())
            .unwrap()
            .item(cx)
            .tab_key()
        {
            TabKey::Logs(request) => (tabs, Some(request)),
            _ => (tabs, None),
        }
    });
    let request = shown.1.expect("a log tab");
    assert_eq!(shown.0, 2, "the workload's tab, and the pod's");
    assert_eq!(request.cluster, "kind-alpha");
    assert_eq!(
        request.subject,
        flint_core::LogSubject::Pod(flint_core::LogTarget {
            namespace: "demo".into(),
            pod: "web-1".into(),
            container: Some("app".into()),
        })
    );
    assert_eq!(
        dispatch(cx, &t, "logs::OpenPodLogs", pod_logs),
        Err(ActionError::NotAvailable("logs::OpenPodLogs".into())),
        "a pod's own tab has no pods to open"
    );
}

/// Opens the logs of the pods matching `app=web` on `kind-alpha`, shown in the dock, reading
/// `web-1` (uid `uid-web-1`) as its snapshot says. Returns the tab's view.
async fn open_web_workload(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> gpui_kit::Entity<crate::ui::log_view::LogView> {
    activate(cx, t, "kind-alpha").await;
    dispatch(
        cx,
        t,
        "logs::OpenSelectorLogs",
        json!({"namespace": "demo", "selector": "app=web"}),
    )
    .unwrap();
    draw(cx, t);
    let view = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).active_log().cloned())
        .expect("the workload's tab");
    let pods = PodSetStatus {
        selector: Some("app=web".into()),
        pods: 1,
        streams: vec![StreamStatus::new(
            Arc::new(LineSource::new("web-1", "app")),
            "uid-web-1",
            LogState::Streaming,
        )],
        ..Default::default()
    };
    view.update(cx, |v, cx| {
        v.stop_streaming();
        v.set_snapshot(
            Arc::new(LogSnapshot {
                lines: LogBuffer::new(10).view(),
                state: LogState::Streaming,
                paused: false,
                held_back: 0,
                version: 1,
                pods: Some(Arc::new(pods)),
                follow_notice: None,
                trimmed: false,
            }),
            cx,
        )
    });
    draw(cx, t);
    view
}

fn dock_tab_count(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids().len())
}

fn refusal_shown(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
        .unwrap_or_default()
}

// covers #268: a pod opened from a workload tab's streams is read on the connection that tab
// reads: once its context points at another server, it is refused rather than read there.
#[gpui_kit::test]
async fn a_pod_from_a_workload_tab_is_refused_once_its_context_moved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let workload = open_web_workload(cx, &t).await;
    t.model.update(cx, |model, cx| {
        if let Some(c) = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
        {
            c.info.server = Some("https://moved.example:6443".into());
        }
        cx.notify();
    });
    draw(cx, &t);
    let _ = dispatch(
        cx,
        &t,
        "logs::OpenPodLogs",
        json!({"pod": "web-1", "container": "app"}),
    );
    draw(cx, &t);
    assert_eq!(dock_tab_count(cx, &t), 1, "no tab on the other server");
    let why = refusal_shown(cx, &t);
    assert!(
        why.contains("has changed since this log tab opened"),
        "{why}"
    );
    drop(workload);
}

// covers #268: opening a pod from a workload tab depends on that tab's cluster, not on the one
// navigated to: another cluster failing does not block it, and the pod's tab is pinned to the
// workload tab's server.
#[gpui_kit::test]
async fn a_pod_from_a_workload_tab_opens_while_another_cluster_fails(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let workload = open_web_workload(cx, &t).await;
    activate(cx, &t, "kind-beta").await;
    t.model.update(cx, |model, cx| {
        if let Some(c) = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
        {
            c.state = ConnectionState::Failed(SafeErrorText::reduced("connection refused"));
        }
        cx.notify();
    });
    draw(cx, &t);
    dispatch(
        cx,
        &t,
        "logs::OpenPodLogs",
        json!({"pod": "web-1", "container": "app", "uid": "uid-web-1"}),
    )
    .unwrap();
    draw(cx, &t);
    assert_eq!(
        dock_tab_count(cx, &t),
        2,
        "the workload's tab, and the pod's"
    );
    let (pod_server, request) = t.workspace.read_with(cx, |ws, cx| {
        let view = ws.dock.read(cx).active_log().unwrap().read(cx);
        (
            view.pinned_server().map(|s| s.map(str::to_owned)),
            view.request().clone(),
        )
    });
    assert_eq!(request.cluster, "kind-alpha");
    let workload_server =
        workload.read_with(cx, |v, _| v.pinned_server().map(|s| s.map(str::to_owned)));
    assert!(workload_server.is_some());
    assert_eq!(pod_server, workload_server, "on the workload tab's server");
}

// covers #268: a row listed for a pod that was since recreated under the same name (a
// StatefulSet's) does not open the new pod.
#[gpui_kit::test]
async fn a_stale_stream_row_does_not_open_the_replacement_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _workload = open_web_workload(cx, &t).await;
    let _ = dispatch(
        cx,
        &t,
        "logs::OpenPodLogs",
        json!({"pod": "web-1", "container": "app", "uid": "uid-before"}),
    );
    draw(cx, &t);
    assert_eq!(dock_tab_count(cx, &t), 1);
    let why = refusal_shown(cx, &t);
    assert!(why.contains("web-1 is no longer the pod listed"), "{why}");
}

// covers #268: Retry from a workload tab's streams list needs a workload tab shown and a pod, its
// uid and a container; it reads that tab's own session again (no tab opens), and is refused for a
// pod listed no more or once the tab's context points at another server.
#[gpui_kit::test]
async fn a_streams_retry_is_checked_before_it_runs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let retry = json!({"pod": "web-1", "container": "app", "uid": "uid-web-1"});
    activate(cx, &t, "kind-alpha").await;
    assert_eq!(
        dispatch(cx, &t, "logs::RetryPodStream", retry.clone()),
        Err(ActionError::NotAvailable("logs::RetryPodStream".into())),
        "no workload tab shown"
    );
    let _workload = open_web_workload(cx, &t).await;
    assert!(matches!(
        dispatch(
            cx,
            &t,
            "logs::RetryPodStream",
            json!({"pod": "web-1", "container": " ", "uid": "uid-web-1"})
        ),
        Err(ActionError::Rejected { .. })
    ));
    dispatch(cx, &t, "logs::RetryPodStream", retry.clone()).unwrap();
    draw(cx, &t);
    assert_eq!(dock_tab_count(cx, &t), 1, "no tab opens: it is a retry");
    assert_eq!(refusal_shown(cx, &t), "");

    // A pod recreated under the listed name.
    let _ = dispatch(
        cx,
        &t,
        "logs::RetryPodStream",
        json!({"pod": "web-1", "container": "app", "uid": "uid-before"}),
    );
    let why = refusal_shown(cx, &t);
    assert!(why.contains("web-1 is no longer the pod listed"), "{why}");
}

// covers #268, UP-45: a pod's logs from the streams list are read on the whole connection the
// workload tab was opened on, a reconnected tab's too: bound to it, and refused once the context has
// another user or certificate authority at the same URL.
#[gpui_kit::test]
async fn a_streams_pod_opens_only_on_the_tabs_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let workload = open_web_workload(cx, &t).await;
    end(cx, &workload);
    draw(cx, &t);
    dispatch(cx, &t, "dock::ReconnectLogs", Value::Null).unwrap();
    draw(cx, &t);
    assert_eq!(dock_tab_count(cx, &t), 2);
    let pod_logs = json!({"pod": "web-1", "container": "app"});
    let shown = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let dock = ws.dock.read(cx);
            let on = dock
                .active_log()
                .unwrap()
                .read(cx)
                .session_read_on()
                .cloned();
            (dock.shown_tab().unwrap(), on)
        })
    };
    let (reconnected, on) = shown(cx);
    dispatch(cx, &t, "logs::OpenPodLogs", pod_logs.clone()).unwrap();
    draw(cx, &t);
    assert_eq!(refusal_shown(cx, &t), "");
    assert_eq!(dock_tab_count(cx, &t), 3);
    assert!(on.is_some());
    assert_eq!(shown(cx).1, on, "bound to the same connection");

    dispatch(cx, &t, "dock::ActivateTab", json!({ "tab": reconnected })).unwrap();
    t.model.update(cx, |model, cx| {
        let mut clusters = model.clusters.iter_mut();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
        alpha.fingerprint = alpha.fingerprint.map(|f| f.wrapping_add(1));
        cx.notify();
    });
    draw(cx, &t);
    let _ = dispatch(cx, &t, "logs::OpenPodLogs", pod_logs);
    draw(cx, &t);
    assert_eq!(dock_tab_count(cx, &t), 3, "nothing opened");
    let why = refusal_shown(cx, &t);
    assert!(
        why.contains("has changed since this log tab opened"),
        "{why}"
    );
}

/// Ends the stream of `view`, cleanly.
fn end(cx: &mut TestAppContext, view: &gpui_kit::Entity<crate::ui::log_view::LogView>) {
    view.update(cx, |view, cx| {
        view.stop_streaming();
        let snapshot = flint_core::LogSnapshot {
            state: flint_core::LogState::Ended {
                hop: Default::default(),
                error: None,
                pod_deleted: false,
            },
            ..(**view.snapshot()).clone()
        };
        view.set_snapshot(std::sync::Arc::new(snapshot), cx);
    });
}

// covers #268: Retry reads on the connection the tab opened on: once its context has another server,
// user or certificate authority, it is refused rather than read there.
#[gpui_kit::test]
async fn a_streams_retry_is_refused_once_the_context_moved(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _workload = open_web_workload(cx, &t).await;
    // Another user or certificate authority at the same URL, then another server.
    let changes: [fn(&mut flint_core::ClusterSummary); 2] = [
        |c| c.fingerprint = c.fingerprint.map(|f| f.wrapping_add(1)),
        |c| c.info.server = Some("https://moved.example:6443".into()),
    ];
    for change in changes {
        t.model.update(cx, |model, cx| {
            let mut clusters = model.clusters.iter_mut();
            change(clusters.find(|c| c.info.name == "kind-alpha").unwrap());
            cx.notify();
        });
        t.workspace.update(cx, |ws, cx| ws.refuse("-".into(), cx));
        draw(cx, &t);
        let _ = dispatch(
            cx,
            &t,
            "logs::RetryPodStream",
            json!({"pod": "web-1", "container": "app", "uid": "uid-web-1"}),
        );
        let why = refusal_shown(cx, &t);
        assert!(
            why.contains("has changed since this log tab opened"),
            "{why}"
        );
    }
}

// covers #265: automation gets a range the tab can't read refused, and a workload tab's newest
// lines are per container.
#[gpui_kit::test]
async fn a_log_range_is_checked_before_it_runs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let workload = open_web_workload(cx, &t).await;
    for (name, args) in [
        ("logs::SetLogRange", json!({"tail": 0})),
        ("logs::SetLogRange", json!({"tail": 1, "last_seconds": 1})),
        ("logs::ChooseLogRange", json!({"range": "yesterday"})),
    ] {
        assert!(
            matches!(
                dispatch(cx, &t, name, args.clone()),
                Err(ActionError::Rejected { .. })
            ),
            "{name} {args}"
        );
    }
    dispatch(
        cx,
        &t,
        "logs::ChooseLogRange",
        json!({"range": "newest_100"}),
    )
    .unwrap();
    assert_eq!(
        workload.read_with(cx, |v, _| v.range_text()),
        "Newest 100 lines per container"
    );
}

fn cronjobs_entry() -> NavEntry {
    NavEntry {
        id: KindId::new("batch", "cronjobs"),
        label: "CronJobs".into(),
        kind: "CronJob".into(),
        singular: String::new(),
        short_names: Vec::new(),
        api_version: "batch/v1".into(),
        namespaced: true,
        listable: true,
        watchable: true,
    }
}

/// A CronJobs list of `names` in `demo`, synced.
fn cronjobs(names: &[&str]) -> Arc<KindSnapshot> {
    Arc::new(KindSnapshot {
        kind: KindId::new("batch", "cronjobs"),
        ..(*deployments(names)).clone()
    })
}

/// A CronJob's latest Job `name`, with `pods` pods left.
fn latest_job(name: &str, pods: usize) -> flint_core::LatestJob {
    flint_core::LatestJob {
        name: name.into(),
        uid: format!("uid-{name}"),
        uid_label: "batch.kubernetes.io/controller-uid".into(),
        pods,
    }
}

type JobAnswer = Option<Result<Option<flint_core::LatestJob>, String>>;

/// Answers a CronJob's latest-job lookup by the CronJob's name (`None`: never answers), and
/// counts the lookups, with the UID each asked for.
fn serve_jobs(cx: &mut TestAppContext, answers: &[(&str, JobAnswer)]) -> Rc<RefCell<Vec<String>>> {
    let answers: Vec<(String, JobAnswer)> = answers
        .iter()
        .map(|(name, found)| ((*name).to_owned(), found.clone()))
        .collect();
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    cx.update(|cx| {
        cx.set_global(crate::ui::detail::TestJobLister(Rc::new(
            move |_, _, name, uid| {
                log.borrow_mut().push(uid.to_owned());
                let found = answers
                    .iter()
                    .find(|(asked, _)| asked == name)
                    .map_or(Some(Ok(None)), |(_, found)| found.clone());
                Box::pin(async move {
                    match found {
                        Some(found) => found,
                        None => std::future::pending().await,
                    }
                })
            },
        )))
    });
    asked
}

/// The open row menu's entries as the state reports them: label, enabled and why not.
fn menu_entries(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(String, bool, Option<String>)> {
    app_state(cx, t)
        .menu
        .expect("a menu is open")
        .entries
        .into_iter()
        .map(|e| (e.label, e.enabled, e.reason))
        .collect()
}

/// The open menu's entry labelled `label`.
fn menu_entry(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    label: &str,
) -> (String, bool, Option<String>) {
    menu_entries(cx, t)
        .into_iter()
        .find(|e| e.0 == label)
        .unwrap_or_else(|| panic!("no entry {label}"))
}

/// Clicks the open menu's entry labelled `label`.
fn click_labelled(cx: &mut TestAppContext, t: &TestWorkspace, label: &str) {
    let ix = menu(cx, t)
        .iter()
        .position(|row| row == label)
        .unwrap_or_else(|| panic!("no entry {label}"));
    click_entry(cx, t, ix);
}

/// The connection a row of `cluster` is read on now.
fn row_pin(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
) -> flint_core::handle::ReadPin {
    t.workspace
        .read_with(cx, |ws, cx| ws.row_pin(cluster, cx))
        .expect("the cluster's rows have a connection")
}

/// Re-points `kind-alpha` at `server`, as a kubeconfig edit does.
fn repoint_alpha(cx: &mut TestAppContext, t: &TestWorkspace, server: &str) {
    t.model.update(cx, |model, cx| {
        if let Some(c) = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
        {
            c.info.server = Some(server.into());
        }
        cx.notify();
    });
    draw(cx, t);
}

/// A server `kind-alpha` is moved to.
const MOVED: &str = "https://moved.example:6443";

/// Show Pods of workload `name` on `kind-alpha`, bound to `pin`.
fn show_pods_of(name: &str, pin: &flint_core::handle::ReadPin) -> Value {
    json!({"cluster": "kind-alpha", "server": pin.server, "definition": pin.definition,
        "kind": "deployments.apps", "namespace": "demo", "name": name})
}

/// The Logs of Job `job` on `kind-alpha`, bound to `pin`.
fn job_logs_of(job: &str, pin: &flint_core::handle::ReadPin) -> Value {
    json!({"cluster": "kind-alpha", "server": pin.server, "definition": pin.definition,
        "namespace": "demo", "job": job, "job_uid": format!("uid-{job}"),
        "uid_label": "batch.kubernetes.io/controller-uid"})
}

/// The kind the list shows, and what it is narrowed to.
fn shown_list(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> (KindId, Option<crate::ui::list::ObjectFilter>) {
    t.workspace.read_with(cx, |ws, cx| {
        let list = ws.list.as_ref().unwrap().read(cx);
        (list.kind().clone(), list.only().cloned())
    })
}

// covers #251: Copy Name puts the row's name on the clipboard and says "Copied" for a moment.
#[gpui_kit::test]
async fn a_rows_menu_copies_its_name(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    right_click(cx, &t, "web").await;
    click_labelled(cx, &t, "Copy Name");
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("web")
    );
    let copied = |cx: &mut TestAppContext| {
        app_state(cx, &t)
            .banners
            .into_iter()
            .find(|b| b.id == "copied-name")
            .map(|b| b.text)
    };
    assert_eq!(copied(cx).as_deref(), Some("Copied web"));
    cx.executor()
        .advance_clock(crate::ui::workspace::row_actions::COPIED_NAME_SHOWN);
    draw(cx, &t);
    assert_eq!(copied(cx), None, "the confirmation goes");

    dispatch(cx, &t, "row::CopyRowName", json!({"name": "node-1"})).unwrap();
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("node-1")
    );
    assert!(dispatch(cx, &t, "row::CopyRowName", json!({"name": " "})).is_err());
}

/// A ConfigMaps list of `names` in `demo`, synced.
fn config_maps(names: &[&str]) -> Arc<KindSnapshot> {
    Arc::new(KindSnapshot {
        kind: KindId::new("", "configmaps"),
        ..(*deployments(names)).clone()
    })
}

// covers #251: a row of a kind with no other action, with no other cluster to compare it with,
// still has a menu: Copy Name.
#[gpui_kit::test]
async fn a_read_only_rows_menu_copies_its_name(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    let entry = NavEntry {
        id: KindId::new("", "configmaps"),
        label: "ConfigMaps".into(),
        kind: "ConfigMap".into(),
        singular: String::new(),
        short_names: Vec::new(),
        api_version: "v1".into(),
        namespaced: true,
        listable: true,
        watchable: true,
    };
    open_list(cx, &t, entry, config_maps(&["settings"]), "settings").await;
    let rows = open_menu(cx, &t, "settings").await;
    assert!(rows.iter().any(|row| row == "Copy Name"), "{rows:?}");
    click_labelled(cx, &t, "Copy Name");
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("settings")
    );
}

// covers #251: Show Pods on a workload row reads its pods when chosen (a current read) and
// opens the Pods list narrowed to them by UID; a workload with none says so after the read, and
// the action stays on the row's cluster and on workloads.
#[gpui_kit::test]
async fn show_pods_opens_the_pods_of_a_workload(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    crate::ui::support_tests::serve_pods(cx, &t);
    open_list(
        cx,
        &t,
        deployments_entry(),
        // In name order, as the list is.
        deployments(&["empty", "web"]),
        "empty",
    )
    .await;
    let mut without_uid = workload_pod("web-c", true, &["app"]);
    without_uid.uid = None;
    let listed = move || {
        Ok(vec![
            workload_pod("web-a", true, &["app"]),
            workload_pod("web-b", false, &["app"]),
            without_uid.clone(),
        ])
    };
    // Enabled before any pod is known, and when the last list found none: it reads them.
    right_click(cx, &t, "empty").await;
    assert_eq!(
        menu_entry(cx, &t, "Show Pods"),
        ("Show Pods".into(), true, None)
    );
    pods.answer(cx, &t, Ok(Vec::new()));
    assert_eq!(
        menu_entry(cx, &t, "Show Pods"),
        ("Show Pods".into(), true, None)
    );
    click_labelled(cx, &t, "Show Pods");
    assert_eq!(pods.waiting(), [Freshness::Current]);
    pods.answer(cx, &t, Ok(Vec::new()));
    assert_eq!(
        refusal(cx, &t).as_deref(),
        Some("Can't show the pods: empty has no pods.")
    );

    right_click(cx, &t, "web").await;
    pods.answer(cx, &t, listed());
    click_labelled(cx, &t, "Show Pods");
    assert_eq!(pods.waiting(), [Freshness::Current]);
    assert_eq!(
        pods.last_pods(),
        PodSet::Workload {
            kind: flint_core::WorkloadKind::Deployment,
            name: "web".into()
        }
    );
    pods.answer(cx, &t, listed());
    let (kind, only) = shown_list(cx, &t);
    assert_eq!(kind, KindId::pods());
    let only = only.expect("the list is narrowed");
    assert_eq!(only.label, "pods");
    assert_eq!(
        only.found_by,
        crate::ui::list::FoundBy::Workload("web".into())
    );
    assert_eq!(
        only.objects.len(),
        2,
        "the pods with a UID: one without could be another of the same name"
    );

    // The row's cluster, not another; workloads only: nothing is asked.
    let pin = row_pin(cx, &t, "kind-alpha");
    let asked = pods.asked();
    let mut other = show_pods_of("web", &pin);
    other["cluster"] = json!("kind-beta");
    assert!(dispatch(cx, &t, "row::ShowPods", other).is_err());
    let mut config_map = show_pods_of("web", &pin);
    config_map["kind"] = json!("configmaps");
    assert!(dispatch(cx, &t, "row::ShowPods", config_map).is_err());
    assert_eq!(pods.asked(), asked);
}

// covers #251: Show Pods stays on the connection its row was read on. A context re-pointed
// between the menu opening and the click is refused before any read; one re-pointed while the
// pods are read drops what they were; and an answer that comes after the person went elsewhere
// opens nothing.
#[gpui_kit::test]
async fn show_pods_is_bound_to_the_rows_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    crate::ui::support_tests::serve_pods(cx, &t);
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    let listed = || Ok(vec![workload_pod("web-a", true, &["app"])]);
    let pin = row_pin(cx, &t, "kind-alpha");

    // Re-pointed while the menu is open: the entry says so, and the action is refused unread.
    right_click(cx, &t, "web").await;
    pods.answer(cx, &t, listed());
    assert!(menu_entry(cx, &t, "Show Pods").1);
    repoint_alpha(cx, &t, MOVED);
    let (_, enabled, why) = menu_entry(cx, &t, "Show Pods");
    assert!(!enabled);
    assert!(
        why.as_deref()
            .is_some_and(|why| why.contains("has changed since this row was read")),
        "{why:?}"
    );
    let asked = pods.asked();
    assert!(dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &pin)).is_err());
    assert_eq!(pods.asked(), asked, "nothing is read");
    press(cx, &t, "escape");

    // Re-pointed while the read runs: what it found is not shown.
    let pin = row_pin(cx, &t, "kind-alpha");
    dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &pin)).unwrap();
    repoint_alpha(cx, &t, "https://again.example:6443");
    pods.answer(cx, &t, listed());
    assert_ne!(shown_list(cx, &t).0, KindId::pods(), "the list stays");
    let why = refusal(cx, &t).unwrap_or_default();
    assert!(why.contains("has changed since this row was read"), "{why}");

    // Another cluster opened while the read runs: the answer is dropped.
    let pin = row_pin(cx, &t, "kind-alpha");
    dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &pin)).unwrap();
    activate(cx, &t, "kind-beta").await;
    pods.answer(cx, &t, listed());
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws
                .list
                .as_ref()
                .map(|l| l.read(cx).only().is_none()))
            .unwrap_or(true),
        "nothing is narrowed on the cluster now open"
    );
}

/// Shows Deployment `web` in the open pane and types an edit into its YAML.
fn edit_web(cx: &mut TestAppContext, t: &TestWorkspace) {
    select_row(cx, t, "web");
    show_fetched(
        cx,
        t,
        detail(json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web",
                "resourceVersion": "1"},
        })),
    );
    let detail = t
        .workspace
        .read_with(cx, |ws, _| ws.detail.clone().unwrap());
    if let Err(e) = dispatch(cx, t, "detail::EditYaml", Value::Null) {
        let why = detail.read_with(cx, |d, _| d.edit_blocked());
        panic!("{e:?}: {why:?}");
    }
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| {
            d.replace_in_edit("name: web", "name: web # typed", window, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
}

// covers #251: with an unapplied edit open, Show Pods asks before leaving it. A context
// re-pointed while the question is open shows nothing on Discard: the pods were read on the
// connection it was on. Asked and discarded on the same connection, the pods are shown.
#[gpui_kit::test]
async fn show_pods_after_discarding_an_edit_stays_on_the_rows_connection(cx: &mut TestAppContext) {
    use crate::ui::workspace::unapplied_tests::{answered, asked};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    crate::ui::support_tests::serve_pods(cx, &t);
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    let listed = || Ok(vec![workload_pod("web-a", true, &["app"])]);
    let narrowed = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            ws.list
                .as_ref()
                .is_some_and(|l| l.read(cx).only().is_some())
        })
    };

    // Asked and discarded on the same connection: the pods are shown.
    edit_web(cx, &t);
    let pin = row_pin(cx, &t, "kind-alpha");
    dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &pin)).unwrap();
    pods.answer_newest(cx, &t, listed());
    asked(cx, &t).await;
    t.click(cx, "ok");
    answered(cx, &t).await;
    draw(cx, &t);
    assert_eq!(shown_list(cx, &t).0, KindId::pods());
    assert!(narrowed(cx), "the list is narrowed to the workload's pods");

    // Re-pointed while the question is open: Discard opens nothing.
    open_list(cx, &t, deployments_entry(), deployments(&["web"]), "web").await;
    edit_web(cx, &t);
    let pin = row_pin(cx, &t, "kind-alpha");
    dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &pin)).unwrap();
    pods.answer_newest(cx, &t, listed());
    asked(cx, &t).await;
    repoint_alpha(cx, &t, MOVED);
    t.click(cx, "ok");
    answered(cx, &t).await;
    draw(cx, &t);
    assert_ne!(shown_list(cx, &t).0, KindId::pods(), "the list stays");
    assert!(!narrowed(cx), "nothing is narrowed");
}

// covers #251: a CronJob row's Logs open the logs of its latest Job's pods, selected by the
// Job's UID, pinned to the row's server; disabled, saying why, while it has no Job, the Jobs
// could not be listed, or the Job's pods are gone.
#[gpui_kit::test]
async fn a_cronjob_rows_logs_open_its_latest_jobs_pods(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let asked = serve_jobs(
        cx,
        &[
            ("broken", Some(Err("forbidden".into()))),
            ("done", Some(Ok(Some(latest_job("done-7", 0))))),
            ("nightly", Some(Ok(Some(latest_job("nightly-2882", 2))))),
        ],
    );
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        cronjobs_entry(),
        cronjobs(&["broken", "done", "idle", "nightly"]),
        "broken",
    )
    .await;
    let logs = |cx: &mut TestAppContext| menu_entry(cx, &t, "Logs");
    right_click(cx, &t, "idle").await;
    cx.run_until_parked();
    assert_eq!(
        logs(cx),
        (
            "Logs".into(),
            false,
            Some("it has created no job yet".into())
        )
    );
    assert_eq!(asked.borrow().last().map(String::as_str), Some("uid-idle"));
    click_entry(cx, &t, 0);
    assert_eq!(dock_tab_count(cx, &t), 0, "a disabled entry opens nothing");

    // Each menu is closed first: an open one covers the rows below it.
    press(cx, &t, "escape");
    right_click(cx, &t, "broken").await;
    cx.run_until_parked();
    assert_eq!(
        logs(cx).2.as_deref(),
        Some("its jobs could not be listed: forbidden")
    );
    press(cx, &t, "escape");
    right_click(cx, &t, "done").await;
    cx.run_until_parked();
    assert_eq!(
        logs(cx).2.as_deref(),
        Some("its latest job, done-7, has no pods left")
    );

    press(cx, &t, "escape");
    right_click(cx, &t, "nightly").await;
    cx.run_until_parked();
    assert_eq!(logs(cx), ("Logs".into(), true, None));
    click_labelled(cx, &t, "Logs");
    assert_eq!(dock_tab_count(cx, &t), 1);
    let pin = row_pin(cx, &t, "kind-alpha");
    let (request, server) = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        let id = dock.active_id().unwrap();
        let server = dock.tab_cluster(id).and_then(|(c, _)| c.server.clone());
        match dock.tab(id).unwrap().item(cx).tab_key() {
            TabKey::Logs(request) => (request, server),
            _ => panic!("not a log tab"),
        }
    });
    assert_eq!(request.cluster, "kind-alpha");
    assert_eq!(server, pin.server, "pinned to the row's server");
    assert!(!request.previous);
    let flint_core::LogSubject::Workload(target) = request.subject else {
        panic!("a workload tab");
    };
    assert_eq!(target.namespace, "demo");
    assert_eq!(
        target.pods,
        PodSet::Selector("batch.kubernetes.io/controller-uid=uid-nightly-2882".into())
    );
}

// covers #251: a CronJob's Logs stay on the connection its row was read on. Re-pointed between
// the menu opening and the click, the entry is disabled and the action refused; the Job found
// before is not offered on the new connection, which is asked again; and a lookup that never
// answers fails after its deadline and is asked again by the next menu.
#[gpui_kit::test]
async fn cronjob_logs_are_bound_to_the_rows_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let asked = serve_jobs(
        cx,
        &[
            ("nightly", Some(Ok(Some(latest_job("nightly-1", 1))))),
            ("stuck", None),
        ],
    );
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        cronjobs_entry(),
        cronjobs(&["nightly", "stuck"]),
        "nightly",
    )
    .await;
    let pin = row_pin(cx, &t, "kind-alpha");
    right_click(cx, &t, "nightly").await;
    cx.run_until_parked();
    assert!(menu_entry(cx, &t, "Logs").1);
    repoint_alpha(cx, &t, MOVED);
    let (_, enabled, why) = menu_entry(cx, &t, "Logs");
    assert!(!enabled);
    assert!(
        why.as_deref()
            .is_some_and(|why| why.contains("has changed since this row was read")),
        "{why:?}"
    );
    click_labelled(cx, &t, "Logs");
    assert_eq!(dock_tab_count(cx, &t), 0);
    dispatch(cx, &t, "row::OpenJobLogs", job_logs_of("nightly-1", &pin)).unwrap();
    assert_eq!(
        dock_tab_count(cx, &t),
        0,
        "nothing opens on the other server"
    );
    let why = refusal(cx, &t).unwrap_or_default();
    assert!(why.contains("has changed since this row was read"), "{why}");
    press(cx, &t, "escape");

    // On the new connection the Job is looked up again before it is offered.
    let lookups = asked.borrow().len();
    right_click(cx, &t, "nightly").await;
    assert_eq!(asked.borrow().len(), lookups + 1, "asked again");
    cx.run_until_parked();
    assert!(menu_entry(cx, &t, "Logs").1);
    press(cx, &t, "escape");

    // A lookup that never answers fails at its deadline; the next menu asks again.
    right_click(cx, &t, "stuck").await;
    cx.run_until_parked();
    assert_eq!(
        menu_entry(cx, &t, "Logs").2.as_deref(),
        Some("looking for its latest job")
    );
    cx.executor()
        .advance_clock(crate::ui::detail::JOB_LOOKUP_DEADLINE);
    draw(cx, &t);
    assert_eq!(
        menu_entry(cx, &t, "Logs").2.as_deref(),
        Some("its jobs could not be listed: the lookup took too long")
    );
    press(cx, &t, "escape");
    let lookups = asked.borrow().len();
    right_click(cx, &t, "stuck").await;
    assert_eq!(asked.borrow().len(), lookups + 1, "asked again");
}

// covers #251: the Job's logs take only Kubernetes names, a UID and the Job controller's UID
// labels, which go into a selector; and nothing opens on a cluster that is not connected.
#[gpui_kit::test]
async fn job_logs_stay_on_their_cluster_and_name(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    activate(cx, &t, "kind-alpha").await;
    let pin = row_pin(cx, &t, "kind-alpha");
    for job in ["", "a,b", "a=b", "A", "a b"] {
        assert!(
            dispatch(cx, &t, "row::OpenJobLogs", job_logs_of(job, &pin)).is_err(),
            "{job:?}"
        );
    }
    let mut label = job_logs_of("nightly-1", &pin);
    label["uid_label"] = json!("app");
    assert!(dispatch(cx, &t, "row::OpenJobLogs", label).is_err());
    let mut uid = job_logs_of("nightly-1", &pin);
    uid["job_uid"] = json!("a,b");
    assert!(dispatch(cx, &t, "row::OpenJobLogs", uid).is_err());
    // A cluster that is not connected: nothing opens, and the refusal says so.
    let mut beta = job_logs_of("nightly-1", &pin);
    beta["cluster"] = json!("kind-beta");
    dispatch(cx, &t, "row::OpenJobLogs", beta).unwrap();
    assert_eq!(dock_tab_count(cx, &t), 0);
    assert!(refusal(cx, &t).is_some());
}

// Both reads refuse a pin for a different server, even for an admitted set member.
#[gpui_kit::test]
async fn set_row_reads_refuse_other_servers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = FakePods::install(cx);
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    let pin = row_pin(cx, &t, "kind-alpha");
    let mut elsewhere = pin.clone();
    elsewhere.server = Some(MOVED.into());
    let asked = pods.asked();
    assert!(dispatch(cx, &t, "row::ShowPods", show_pods_of("web", &elsewhere)).is_err());
    assert_eq!(pods.asked(), asked, "nothing is read");
    dispatch(
        cx,
        &t,
        "row::OpenJobLogs",
        job_logs_of("nightly-1", &elsewhere),
    )
    .unwrap();
    assert_eq!(dock_tab_count(cx, &t), 0, "not on another server");
    assert!(refusal(cx, &t).is_some());
}

// covers #251: an open menu stays on the row it was opened on: once another row is selected
// (from the keys, say) it closes, rather than offer entries that would act on that row.
#[gpui_kit::test]
async fn an_open_menu_closes_when_another_row_is_selected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let _pods = FakePods::install(cx);
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        deployments_entry(),
        deployments(&["db", "web"]),
        "db",
    )
    .await;
    right_click(cx, &t, "web").await;
    assert!(menu_open(cx, &t));
    select_row(cx, &t, "db");
    assert!(!menu_open(cx, &t), "the menu of web is gone");
}
