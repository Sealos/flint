//! View tests of the Open Shell with Command dialog (UP-41, UP-47), over the whole window. The
//! shells they open run nothing: the test servers never answer, so the tests read what each tab
//! asked for.

use std::sync::Arc;

use flint_core::terminal::TerminalSize;
use flint_core::{
    ExecState, Freshness, KindId, KindSnapshot, NavEntry, ObjectDetail, SlotBinding, WorkloadPod,
};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::row_actions_tests::{
    FakePods, click_entry, click_submenu, deployments, deployments_entry, feed, let_pods_list,
    open_list, right_click, select_row, show_loading, submenu, workload_pod,
};
use crate::ui::dock_model::TabStatus;
use crate::ui::registry::{self, ActionError};
use crate::ui::shell_command::ShellCommand;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, alpha_and_beta, open_fake_shell_for, open_workspace, open_workspace_with,
    pods,
};
use crate::ui::terminal_model::{BoundPod, ShellRequest};
use crate::ui::view_state::Focus;

const DIALOG: &str = "workspace::OpenShellWithCommand";
const RUN: &str = "detail::RunShellCommand";

/// The connection `kind-alpha` is on now.
fn slot(cx: &mut TestAppContext, t: &TestWorkspace) -> SlotBinding {
    t.model.read_with(cx, |model, _| {
        let mut clusters = model.clusters.iter();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha");
        alpha.expect("kind-alpha").slot_binding()
    })
}

/// `kind-alpha` is given another user at the same server: a new slot.
fn change_user(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.model.update(cx, |model, cx| {
        let mut clusters = model.clusters.iter_mut();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha");
        alpha.expect("kind-alpha").generation += 1;
        cx.notify();
    });
    draw(cx, t);
}

/// What the dialog's Open performs for `sh` in pod `web` with uid `uid-web`.
fn run_in_web(cx: &mut TestAppContext, t: &TestWorkspace) -> registry::RunShellCommand {
    registry::RunShellCommand {
        on: Some(slot(cx, t)),
        container: Some("app".into()),
        pod: BoundPod::new("web", Some("uid-web")),
        command: ShellCommand::program("sh"),
    }
}

fn perform(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    action: &dyn gpui_kit::Action,
) -> Result<(), ActionError> {
    let done = cx
        .update_window(t.window, |_, window, cx| {
            registry::perform(action, window, cx)
        })
        .unwrap();
    draw(cx, t);
    done
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

/// Pod `web` with the given containers, the first one `running` says.
fn pod(uid: &str, containers: &[(&str, bool)]) -> ObjectDetail {
    let names: Vec<Value> = containers.iter().map(|c| json!({"name": c.0})).collect();
    let statuses: Vec<Value> = containers
        .iter()
        .map(|(name, running)| {
            let state = if *running { "running" } else { "waiting" };
            json!({"name": name, "restartCount": 0, "state": {state: {}}})
        })
        .collect();
    ObjectDetail {
        object: json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": uid},
            "spec": {"containers": names},
            "status": {"phase": "Running", "containerStatuses": statuses}
        }),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }
}

fn show(cx: &mut TestAppContext, t: &TestWorkspace, object: ObjectDetail) {
    let detail = t.detail(cx).expect("the detail pane is open");
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| d.show_fetched(object, window, cx))
    })
    .unwrap();
    draw(cx, t);
}

/// Selects pod `web` on `kind-alpha` and shows it with those containers.
async fn show_web(cx: &mut TestAppContext, t: &TestWorkspace, containers: &[(&str, bool)]) {
    t.activate(cx, "kind-alpha").await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    show(cx, t, pod("uid-web", containers));
}

async fn open_dialog(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, DIALOG, json!({})).unwrap();
    t.wait_for_element(cx, "shell-command-input").await;
    draw(cx, t);
}

/// Waits until the dialog is closed and its exit animation has ended: drawn until then, it would
/// stand beside the next one.
async fn wait_for_no_dialog(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| {
        window.render_frame(cx);
        !window.has_active_dialog(cx) && window.try_find("shell-command-input").is_none()
    })
    .await;
    draw(cx, t);
}

/// What each shell tab runs, left to right.
fn shells(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<ShellRequest> {
    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        dock.tab_ids()
            .iter()
            .filter_map(|id| match dock.tab(*id)?.item(cx).tab_key() {
                crate::ui::dock::TabKey::Shell(request) => Some(request),
                _ => None,
            })
            .collect()
    })
}

/// The container and the exec arguments of each shell tab, as they go to the core.
fn commands(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(String, Option<Vec<String>>)> {
    shells(cx, t)
        .into_iter()
        .map(|request| {
            let sent = request.exec_request(TerminalSize::default()).command;
            (request.container.unwrap_or_default(), sent)
        })
        .collect()
}

fn words(args: &[&str]) -> Option<Vec<String>> {
    Some(args.iter().map(|a| (*a).to_owned()).collect())
}

fn notice(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
}

// covers UP-41: the dialog opens on today's shell; a typed command is what runs, as separate
// arguments, Enter opens it, and its tab is apart from the default shell's.
#[gpui_kit::test]
async fn a_typed_command_runs_as_separate_arguments(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;

    open_dialog(cx, &t).await;
    assert_eq!(
        t.label(cx, "shell-command-input").as_deref(),
        Some("Custom command")
    );
    assert!(
        t.find(cx, "shell-container-app").is_none(),
        "one container: nothing to pick"
    );
    let says = t.label(cx, "shell-command-description").unwrap();
    assert!(says.contains("pod web, container app"), "{says}");
    assert!(says.contains("audit log"), "{says}");
    t.press(cx, "enter");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), [("app".to_owned(), None)], "the default");

    open_dialog(cx, &t).await;
    t.type_text(cx, "sh -c 'echo \"a b\"; $X'");
    t.press(cx, "enter");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(
        commands(cx, &t)[1..],
        [("app".to_owned(), words(&["sh", "-c", "echo \"a b\"; $X"]))]
    );
    let titles: Vec<String> = shells(cx, &t).iter().map(ShellRequest::title).collect();
    assert_ne!(titles[0], titles[1]);
    // The terminal has the focus, not what had it before the dialog.
    let workspace = t.workspace.clone();
    let focus = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).focus)
        })
        .unwrap();
    assert_eq!(focus, Focus::Shell);
}

/// The core has no connection to the test server, so it refuses its sessions, a moment later:
/// waits until the tab shown says so.
async fn wait_for_a_failed_tab(cx: &mut TestAppContext, t: &TestWorkspace) {
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock.clone());
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let dock = dock.read(cx);
        let tab = dock.active_id().and_then(|id| dock.tab(id));
        tab.is_some_and(|tab| tab.item(cx).tab_status() == TabStatus::Failed)
    })
    .await;
    draw(cx, t);
}

/// Opens the dialog and runs `sh` from it.
async fn run_sh(cx: &mut TestAppContext, t: &TestWorkspace) {
    open_dialog(cx, t).await;
    t.click(cx, "shell-command-sh");
    draw(cx, t);
    t.click(cx, "ok");
    wait_for_no_dialog(cx, t).await;
}

// covers UP-41: the same command in a pod that took the name since opens its own tab, and never
// shows the live one of the pod that is gone.
#[gpui_kit::test]
async fn a_replacement_pod_gets_its_own_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    // Driven by the test: the test servers connect nothing, so a session of the core fails.
    let live = ShellRequest {
        cluster: "kind-alpha".into(),
        namespace: "demo".into(),
        pod: "web".into(),
        uid: Some("uid-web".into()),
        on: Some(slot(cx, &t)),
        container: Some("app".into()),
        command: ShellCommand::program("sh"),
    };
    let (_, _fake) = open_fake_shell_for(cx, &t, live.clone());
    run_sh(cx, &t).await;
    assert_eq!(
        shells(cx, &t),
        std::slice::from_ref(&live),
        "the same pod's tab is shown"
    );

    // The open pane is about the pod that is gone and offers no shell in the other one, which is
    // listed and selected as its own row.
    show(cx, &t, pod("uid-other", &[("app", true)]));
    assert_eq!(
        t.dispatch(cx, DIALOG, json!({})),
        Err(ActionError::NotAvailable(DIALOG.into()))
    );
    let mut listed = Arc::unwrap_or_clone(pods(&[("demo", "web", 0)]));
    listed.version += 1;
    Arc::make_mut(&mut listed.rows[0]).uid = "uid-other".into();
    t.feed_list(cx, Arc::new(listed)).await;
    select_row(cx, &t, "web");
    show(cx, &t, pod("uid-other", &[("app", true)]));
    run_sh(cx, &t).await;
    let other = ShellRequest {
        uid: Some("uid-other".into()),
        ..live.clone()
    };
    assert_eq!(shells(cx, &t), [live, other]);
}

// covers UP-41: a command whose session failed runs again in a new tab, beside the failed one.
#[gpui_kit::test]
async fn a_failed_commands_tab_is_not_shown_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    run_sh(cx, &t).await;
    wait_for_a_failed_tab(cx, &t).await;
    run_sh(cx, &t).await;
    assert_eq!(commands(cx, &t).len(), 2);
}

// covers UP-41, UP-06: a chosen command runs again only on the connection it was confirmed on.
// Unchanged, Restart Shell opens it again; with another user at the same server it is refused,
// saying so. An open dialog closes, saying so, with the pane it was opened from, and a shell asked
// for before the change that reaches the workspace after it is refused too.
#[gpui_kit::test]
async fn a_chosen_command_never_runs_as_another_user(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    let run = run_in_web(cx, &t);
    let request = ShellRequest {
        cluster: "kind-alpha".into(),
        namespace: "demo".into(),
        pod: "web".into(),
        uid: Some("uid-web".into()),
        on: run.on,
        container: Some("app".into()),
        command: ShellCommand::program("sh"),
    };
    let (_, mut fake) = open_fake_shell_for(cx, &t, request.clone());
    fake.set_state(ExecState::Exited { code: Some(0) });
    draw(cx, &t);
    t.dispatch(cx, "dock::RestartShell", Value::Null).unwrap();
    assert_eq!(shells(cx, &t), [request.clone(), request.clone()]);
    wait_for_a_failed_tab(cx, &t).await;

    open_dialog(cx, &t).await;
    change_user(cx, &t);
    wait_for_no_dialog(cx, &t).await;
    let why = notice(cx, &t).expect("it says why");
    assert!(why.contains("The cluster connection changed"), "{why}");
    assert!(t.detail(cx).is_none(), "the old connection's pane closed");
    assert_eq!(
        perform(cx, &t, &run),
        Err(ActionError::NotAvailable(RUN.into()))
    );
    assert_eq!(shells(cx, &t).len(), 2, "nothing opened");
    let changed = "the connection of the context kind-alpha changed since this command was chosen";
    t.dispatch(cx, "dock::RestartShell", Value::Null).unwrap();
    let why = notice(cx, &t).expect("it says why");
    assert!(why.contains(changed), "{why}");
    assert!(why.contains("Open the shell again from the pod"), "{why}");
    assert_eq!(shells(cx, &t).len(), 2, "nothing opened");

    // Confirmed before the change, and opened after it.
    t.workspace.update(cx, |ws, cx| ws.refuse("-".into(), cx));
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_shell(request, true, window, cx))
    })
    .unwrap();
    let why = notice(cx, &t).expect("it says why");
    assert!(why.contains(changed), "{why}");
    assert_eq!(shells(cx, &t).len(), 2, "nothing opened");
}

// covers UP-41: bash and sh run alone, with no other shell behind them.
#[gpui_kit::test]
async fn bash_and_sh_are_picked_without_typing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    for (id, program) in [("shell-command-bash", "bash"), ("shell-command-sh", "sh")] {
        open_dialog(cx, &t).await;
        t.click(cx, id);
        draw(cx, &t);
        t.click(cx, "ok");
        wait_for_no_dialog(cx, &t).await;
        assert_eq!(
            commands(cx, &t).pop(),
            Some(("app".to_owned(), words(&[program])))
        );
    }
}

// covers UP-41: what cannot be split is refused in the dialog, which stays open; Escape opens
// nothing and gives focus back.
#[gpui_kit::test]
async fn a_command_that_cannot_be_split_keeps_the_dialog_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    t.focus_workspace(cx);
    let before = cx
        .update_window(t.window, |_, window, cx| window.focused(cx))
        .unwrap();
    open_dialog(cx, &t).await;
    t.click(cx, "shell-command-custom");
    t.click(cx, "ok");
    draw(cx, &t);
    assert_eq!(
        t.label(cx, "shell-command-error").as_deref(),
        Some("Type a command, such as ash or python3 -i.")
    );
    t.click(cx, "shell-command-input");
    t.type_text(cx, "sh 'x");
    draw(cx, &t);
    assert_eq!(t.label(cx, "shell-command-error"), None, "typing clears it");
    t.press(cx, "enter");
    draw(cx, &t);
    assert_eq!(
        t.label(cx, "shell-command-error").as_deref(),
        Some("A single quote (') is not closed.")
    );
    assert!(t.has_dialog(cx));
    t.press(cx, "escape");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), []);
    let after = cx
        .update_window(t.window, |_, window, cx| window.focused(cx))
        .unwrap();
    assert!(before.is_some() && before == after, "focus is given back");
}

// covers UP-47: with several containers the dialog asks for one: the default when it runs, else
// the first that does; one that is down cannot be picked.
#[gpui_kit::test]
async fn the_dialog_asks_for_a_container(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", false), ("proxy", true), ("agent", true)]).await;
    open_dialog(cx, &t).await;
    t.click(cx, "shell-container-app");
    draw(cx, &t);
    t.click(cx, "ok");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), [("proxy".to_owned(), None)]);

    open_dialog(cx, &t).await;
    t.click(cx, "shell-container-agent");
    t.click(cx, "shell-command-sh");
    draw(cx, &t);
    t.click(cx, "ok");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(
        commands(cx, &t)[1..],
        [("agent".to_owned(), words(&["sh"]))]
    );
}

// covers UP-41, UP-55: a protected cluster refuses the dialog, as it refuses Shell, and one locked
// while the dialog is open still opens nothing.
#[gpui_kit::test]
async fn a_protected_cluster_opens_no_chosen_command(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t, &[("app", true)]).await;
    assert_eq!(
        t.dispatch(cx, DIALOG, json!({})),
        Err(ActionError::NotAvailable(DIALOG.into()))
    );
    // With its pod, so that only the protection is left to refuse it.
    let run = run_in_web(cx, &t);
    assert_eq!(
        perform(cx, &t, &run),
        Err(ActionError::NotAvailable(RUN.into()))
    );
    assert!(t.find(cx, "detail-shell-command").is_none());

    t.dispatch(
        cx,
        "workspace::UnlockCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    draw(cx, &t);
    t.click(cx, "ok");
    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !detail.read(cx).shell_protected()
    })
    .await;
    wait_for_no_dialog(cx, &t).await;
    open_dialog(cx, &t).await;
    t.type_text(cx, "hunter2");
    // As another window's Lock Again would: this one's actions wait for its dialog.
    assert!(t.model.read_with(cx, |m, _| m.core().lock("kind-alpha")));
    let detail = t.detail(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        detail.read(cx).shell_protected()
    })
    .await;
    draw(cx, &t);
    if t.has_dialog(cx) {
        t.press(cx, "enter");
        draw(cx, &t);
    }
    assert_eq!(commands(cx, &t), []);
    let said = t
        .label(cx, "shell-command-error")
        .or_else(|| notice(cx, &t))
        .expect("it says why");
    assert!(!said.contains("hunter2"), "{said}");
}

// covers UP-41, UP-06: the dialog is about one object on one connection. It closes, opening
// nothing and saying why, when the pod is replaced or the context points elsewhere.
#[gpui_kit::test]
async fn the_dialog_closes_when_its_pod_or_connection_changes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    open_dialog(cx, &t).await;
    show(cx, &t, pod("uid-other", &[("app", true)]));
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), []);
    let why = notice(cx, &t).expect("it says why");
    assert!(why.contains("web was deleted, replaced"), "{why}");

    let t2 = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, t2.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    open_dialog(cx, &t).await;
    t.model.update(cx, |model, cx| {
        for cluster in &mut model.clusters {
            if cluster.info.name == "kind-alpha" {
                cluster.info.server = Some("https://moved.example:6443".into());
            }
        }
        cx.notify();
    });
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), []);
}

// covers UP-41: the pane's button and the palette's action open the dialog; a command given to the
// action that runs one is refused, so none can come from a key binding or a file.
#[gpui_kit::test]
async fn only_the_dialog_gives_a_command(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t, &[("app", true)]).await;
    assert_eq!(
        t.label(cx, "detail-shell-command").as_deref(),
        Some("Shell with Command…")
    );
    t.click(cx, "detail-shell-command");
    t.wait_for_element(cx, "shell-command-input").await;
    t.press(cx, "escape");
    wait_for_no_dialog(cx, &t).await;
    match t.dispatch(cx, RUN, json!({"command": ["sh"]})) {
        Err(ActionError::InvalidArgs { message, .. }) => {
            assert!(message.contains("unknown field `command`"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // Nor can one come without the pod the dialog named, though nothing else is in the way.
    assert_eq!(
        t.dispatch(cx, RUN, json!({})),
        Err(ActionError::NotAvailable(RUN.into()))
    );
    assert_eq!(commands(cx, &t), []);
    let run = run_in_web(cx, &t);
    let unconnected = registry::RunShellCommand {
        on: None,
        ..run.clone()
    };
    assert_eq!(
        perform(cx, &t, &unconnected),
        Err(ActionError::NotAvailable(RUN.into())),
        "nor without the connection it was confirmed on"
    );
    assert_eq!(perform(cx, &t, &run), Ok(()));
    assert_eq!(commands(cx, &t), [("app".to_owned(), words(&["sh"]))]);
    assert!(registry::find(DIALOG).is_some());
}

fn stateful_sets_entry() -> NavEntry {
    NavEntry {
        id: KindId::new("apps", "statefulsets"),
        label: "StatefulSets".into(),
        kind: "StatefulSet".into(),
        ..deployments_entry()
    }
}

/// A list with StatefulSet `web` at `version`.
fn stateful_set(version: &str) -> Arc<KindSnapshot> {
    let mut sets = (*deployments(&["web"])).clone();
    sets.kind = KindId::new("apps", "statefulsets");
    let mut row = (*sets.rows[0]).clone();
    row.resource_version = version.into();
    sets.rows = vec![Arc::new(row)];
    Arc::new(sets)
}

/// Pod `name`, ready, with container `app`.
fn ready(name: &str) -> WorkloadPod {
    workload_pod(name, true, &["app"])
}

/// The ready pod that took the name `name` since.
fn replacement(name: &str) -> WorkloadPod {
    WorkloadPod {
        uid: Some(format!("uid-{name}-new")),
        ..ready(name)
    }
}

/// Selects StatefulSet `web` on `kind-alpha`, its pods not listed yet.
async fn select_stateful_set(cx: &mut TestAppContext, t: &TestWorkspace) -> FakePods {
    let pods = FakePods::install(cx);
    t.activate(cx, "kind-alpha").await;
    open_list(cx, t, stateful_sets_entry(), stateful_set("1"), "web").await;
    select_row(cx, t, "web");
    pods
}

/// The StatefulSet changes, and its pods, listed again for that, are `listed`.
async fn relist(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    pods: &FakePods,
    version: &str,
    listed: Vec<WorkloadPod>,
) {
    feed(cx, t, stateful_set(version)).await;
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, t);
    assert_eq!(pods.waiting(), [Freshness::Cached]);
    pods.answer(cx, t, Ok(listed));
}

/// The dialog's button in the pane: whether it is disabled, and what it says.
fn pane_button(cx: &mut TestAppContext, t: &TestWorkspace) -> (bool, String) {
    draw(cx, t);
    cx.update_window(t.window, |_, window, _| {
        let button = window.find("detail-shell-command");
        (
            button.disabled() == Some(true),
            button.label().unwrap_or_default().to_owned(),
        )
    })
    .unwrap()
}

/// Asserts that the dialog cannot open now, and that the pane's button says `why`.
fn assert_not_offered(cx: &mut TestAppContext, t: &TestWorkspace, why: &str) {
    assert_eq!(
        t.dispatch(cx, DIALOG, json!({})),
        Err(ActionError::NotAvailable(DIALOG.into()))
    );
    draw(cx, t);
    assert!(!t.has_dialog(cx));
    assert_eq!(
        pane_button(cx, t),
        (true, format!("Shell with Command…: {why}"))
    );
}

/// How long a workload is quiet before its pods are listed on the first delay again.
const QUIET: std::time::Duration = std::time::Duration::from_secs(31);

const REPLACED: &str =
    "Can't open a shell: pod web-0 was replaced by another pod with the same name.";

// covers UP-41, UP-47: opened on a workload, the dialog names its first ready pod and is about
// that one only: it closes, opening nothing, once the pod is replaced under its name or gone, and
// stays while only other pods change.
#[gpui_kit::test]
async fn a_workloads_dialog_closes_when_its_pod_is_replaced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = select_stateful_set(cx, &t).await;
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Ok(vec![ready("web-0"), ready("web-1")]));

    open_dialog(cx, &t).await;
    let says = t.label(cx, "shell-command-description").unwrap();
    assert!(says.contains("pod web-0, container app,"), "{says}");
    assert!(
        says.contains("the first ready pod of StatefulSet web"),
        "{says}"
    );
    relist(
        cx,
        &t,
        &pods,
        "2",
        vec![ready("web-0"), replacement("web-1")],
    )
    .await;
    assert!(t.has_dialog(cx), "its own pod is the same");
    cx.executor().advance_clock(QUIET);
    draw(cx, &t);
    relist(cx, &t, &pods, "3", vec![replacement("web-0")]).await;
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(notice(cx, &t).as_deref(), Some(REPLACED));

    // Its pod goes, and another is the first ready one.
    open_dialog(cx, &t).await;
    cx.executor().advance_clock(QUIET);
    draw(cx, &t);
    relist(cx, &t, &pods, "4", vec![ready("web-1")]).await;
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(
        notice(cx, &t).as_deref(),
        Some("Can't open a shell: pod web-0 is gone.")
    );
    assert_eq!(pods.waiting(), [], "no shell was asked for");
    assert_eq!(commands(cx, &t), []);
}

// covers UP-41, UP-47: the same for a pod picked in the row's menu; one replaced between the menu
// and the dialog is refused.
#[gpui_kit::test]
async fn a_picked_pods_dialog_closes_when_it_is_replaced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = select_stateful_set(cx, &t).await;
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Ok(vec![ready("web-0"), ready("web-1")]));
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 2);
    assert_eq!(submenu(cx, &t), ["web-0 (default)", "web-1"]);
    click_submenu(cx, &t, 2);
    t.wait_for_element(cx, "shell-command-input").await;
    draw(cx, &t);
    let says = t.label(cx, "shell-command-description").unwrap();
    assert!(says.contains("pod web-1, container app,"), "{says}");
    assert!(!says.contains("first ready"), "{says}");
    relist(
        cx,
        &t,
        &pods,
        "2",
        vec![ready("web-0"), replacement("web-1")],
    )
    .await;
    wait_for_no_dialog(cx, &t).await;
    let replaced = REPLACED.replace("web-0", "web-1");
    assert_eq!(notice(cx, &t), Some(replaced.clone()));

    t.workspace.update(cx, |ws, cx| ws.refuse("-".into(), cx));
    let picked = registry::OpenShellWithCommand {
        container: Some("app".into()),
        pod: Some("web-1".into()),
        uid: Some("uid-web-1".into()),
    };
    perform(cx, &t, &picked).unwrap();
    assert!(!t.has_dialog(cx));
    assert_eq!(notice(cx, &t), Some(replaced));

    // A menu that listed the pod without a uid can't tell it from a replacement, though the uid
    // is known now.
    let unknown = registry::OpenShellWithCommand {
        uid: None,
        ..picked
    };
    perform(cx, &t, &unknown).unwrap();
    assert!(!t.has_dialog(cx));
    assert_eq!(
        notice(cx, &t).as_deref(),
        Some("Can't open a shell: pod web-1 has no uid to tell it from a replacement.")
    );
    assert_eq!(commands(cx, &t), []);
}

// covers UP-41, UP-47: Open lists the pods again and runs in the pod the dialog named or in none:
// not in a replacement, not in one whose uid is not known, not in the first ready one instead.
#[gpui_kit::test]
async fn open_runs_in_the_pod_the_dialog_named_or_nowhere(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = select_stateful_set(cx, &t).await;
    let_pods_list(cx, &t);
    pods.answer(cx, &t, Ok(vec![ready("web-1")]));
    let unknown = WorkloadPod {
        uid: None,
        ..ready("web-1")
    };
    let cases = [
        (vec![replacement("web-1")], "was replaced by another pod"),
        (vec![unknown], "has no uid to tell it from a replacement"),
        (vec![ready("web-2")], "is gone"),
        (
            vec![workload_pod("web-1", false, &["app"]), ready("web-2")],
            "is not ready",
        ),
    ];
    let mut version = 1;
    for (listed, why) in cases {
        open_dialog(cx, &t).await;
        t.press(cx, "enter");
        wait_for_no_dialog(cx, &t).await;
        assert_eq!(pods.waiting(), [Freshness::Current]);
        assert_eq!(commands(cx, &t), [], "waits for the list");
        pods.answer(cx, &t, Ok(listed));
        assert_eq!(commands(cx, &t), [], "{why}");
        let said = notice(cx, &t).expect("it says why");
        assert!(said.contains(&format!("pod web-1 {why}")), "{said}");
        // Back to the pod as it was, on the first delay again for the next one.
        version += 1;
        relist(cx, &t, &pods, &version.to_string(), vec![ready("web-1")]).await;
        cx.executor().advance_clock(QUIET);
        draw(cx, &t);
    }

    // Another pod is the first ready one by then: the shell still opens in the one named.
    open_dialog(cx, &t).await;
    t.press(cx, "enter");
    wait_for_no_dialog(cx, &t).await;
    pods.answer(cx, &t, Ok(vec![ready("web-0"), ready("web-1")]));
    let opened: Vec<String> = shells(cx, &t).into_iter().map(|s| s.pod).collect();
    assert_eq!(opened, ["web-1"]);
}

// covers UP-41, UP-47: the dialog is not offered before its pod is known, and says why: while the
// pods are not listed, failed to list, were listed before the workload changed, or have no uid.
#[gpui_kit::test]
async fn the_dialog_waits_for_a_workloads_pods(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pods = select_stateful_set(cx, &t).await;
    let listing = "the pods of StatefulSet web are still being listed";
    assert_not_offered(cx, &t, listing);
    let_pods_list(cx, &t);
    assert_not_offered(cx, &t, listing);
    pods.answer(cx, &t, Err("the server is busy".into()));
    assert_not_offered(
        cx,
        &t,
        "the pods of StatefulSet web could not be listed: the server is busy",
    );

    // Opening the row's menu lists them again.
    right_click(cx, &t, "web").await;
    click_entry(cx, &t, 2);
    assert!(!t.has_dialog(cx), "its entry is disabled too");
    pods.answer(cx, &t, Ok(vec![ready("web-0")]));
    t.press(cx, "escape");
    draw(cx, &t);
    assert_eq!(
        pane_button(cx, &t),
        (false, "Shell with Command…".to_owned())
    );

    feed(cx, &t, stateful_set("2")).await;
    assert_not_offered(cx, &t, listing);
    cx.executor().advance_clock(crate::ui::detail::RELIST_DELAY);
    draw(cx, &t);
    let unknown = WorkloadPod {
        uid: None,
        ..ready("web-0")
    };
    pods.answer(cx, &t, Ok(vec![unknown]));
    assert_not_offered(cx, &t, "pod web-0 has no uid to tell it from a replacement");
    assert_eq!(commands(cx, &t), []);
}

// covers UP-41: not offered while the pod loads either; once it has, the dialog offers its
// containers, and a running sidecar opens although the default container is down.
#[gpui_kit::test]
async fn the_dialog_waits_for_a_pods_containers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let containers = [("app", false), ("proxy", true)];
    show_web(cx, &t, &containers).await;
    show_loading(cx, &t);
    assert_not_offered(cx, &t, "web is still loading");

    show(cx, &t, pod("uid-web", &containers));
    open_dialog(cx, &t).await;
    assert!(t.find(cx, "shell-container-proxy").is_some());
    t.press(cx, "enter");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t), [("proxy".to_owned(), None)]);

    // A pod read without a uid could not be told from its replacement.
    let mut nameless = pod("uid-web", &[("app", true)]);
    nameless.object["metadata"]["uid"] = Value::Null;
    show(cx, &t, nameless);
    assert_not_offered(cx, &t, "pod web has no uid to tell it from a replacement");
}
