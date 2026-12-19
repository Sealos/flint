//! View tests of the Open Shell with Command dialog (UP-41, UP-47), over the whole window. The
//! shells they open run nothing: the test servers never answer, so the tests read what each tab
//! asked for.

use flint_core::ObjectDetail;
use flint_core::exec::TerminalSize;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use crate::ui::registry::{self, ActionError};
use crate::ui::support_tests::{
    TestWorkspace, WAIT, alpha_and_beta, open_workspace, open_workspace_with,
};
use crate::ui::terminal_model::ShellRequest;

const DIALOG: &str = "workspace::OpenShellWithCommand";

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
    t.dispatch(cx, DIALOG, Value::Null).unwrap();
    t.wait_for_element(cx, "shell-command-input").await;
    draw(cx, t);
}

async fn wait_for_no_dialog(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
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
    let focused = t.workspace.read_with(cx, |ws, cx| {
        ws.dock
            .read(cx)
            .active_terminal()
            .expect("a shell is shown")
    });
    cx.update_window(t.window, |_, window, cx| {
        use gpui_kit::Focusable as _;
        assert!(focused.focus_handle(cx).contains_focused(window, cx));
    })
    .unwrap();

    // The same command again shows its tab.
    open_dialog(cx, &t).await;
    t.type_text(cx, "sh -c 'echo \"a b\"; $X'");
    t.click(cx, "ok");
    wait_for_no_dialog(cx, &t).await;
    assert_eq!(commands(cx, &t).len(), 2);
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
    for action in [DIALOG, "detail::RunShellCommand"] {
        assert_eq!(
            t.dispatch(cx, action, json!({})),
            Err(ActionError::NotAvailable(action.into()))
        );
    }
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
    t.dispatch(
        cx,
        "workspace::LockCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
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
    assert!(
        t.dispatch(cx, "detail::RunShellCommand", json!({"command": ["sh"]}))
            .is_err()
    );
    assert_eq!(commands(cx, &t), []);
    assert!(registry::find(DIALOG).is_some());
}
