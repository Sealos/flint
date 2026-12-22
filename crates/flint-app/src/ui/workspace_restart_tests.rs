//! View tests for Restart Shell and Reconnect Logs ([`super`]): what each is refused for, what it
//! asks, and what the new session is bound to.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::compare::SideRead;
use flint_core::{ExecRequest, ExecState, LogSubject, ObjectDetail};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::TestPodReader;
use crate::ui::confirm::{self, DialogText};
use crate::ui::log_view::LogRequest;
use crate::ui::support_tests::{TestWorkspace, open_fake_shell, open_workspace};

const RESTART: &str = "dock::RestartShell";

type Read = Result<Arc<ObjectDetail>, String>;

/// Pod `web` with `uid`, made at a known time.
pub(in crate::ui) fn web(uid: &str) -> Read {
    Ok(Arc::new(ObjectDetail {
        object: json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "web",
                "namespace": "demo",
                "uid": uid,
                "creationTimestamp": "2026-12-22T14:03:05Z"
            }
        }),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }))
}

/// Answers every pod read with `read` from now on; how many were asked for.
pub(in crate::ui) fn answer_pod_reads(cx: &mut TestAppContext, read: Read) -> Rc<RefCell<usize>> {
    let asked = Rc::new(RefCell::new(0));
    let count = asked.clone();
    cx.update(|cx| {
        cx.set_global(TestPodReader(Rc::new(move |namespace, pod| {
            assert_eq!((namespace, pod), ("demo", "web"));
            *count.borrow_mut() += 1;
            read.clone()
        })))
    });
    asked
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

/// A workspace whose dock shows a shell in pod `web`, uid `uid-web`, that exited.
async fn ended_shell(cx: &mut TestAppContext, dir: &std::path::Path) -> (TestWorkspace, u64) {
    let t = open_workspace(cx, dir).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let (id, mut fake) = open_fake_shell(cx, &t);
    fake.set_state(ExecState::Exited { code: Some(0) });
    draw(cx, &t);
    (t, id)
}

fn restart(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, RESTART, Value::Null).unwrap();
    draw(cx, t);
}

fn question(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<DialogText> {
    cx.update_window(t.window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
}

fn answer(cx: &mut TestAppContext, t: &TestWorkspace, action: &str) {
    t.dispatch(cx, action, Value::Null).unwrap();
    draw(cx, t);
    assert_eq!(question(cx, t), None);
}

fn refusal(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
}

/// What each shell tab asked the core to run, left to right.
fn execs(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<ExecRequest> {
    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        dock.terminals()
            .map(|shell| shell.read(cx).exec_request().clone())
            .collect()
    })
}

/// Gives `kind-alpha` another user, credentials or certificate authority at the same URL.
fn change_definition(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.model.update(cx, |model, cx| {
        let mut clusters = model.clusters.iter_mut();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
        alpha.fingerprint = alpha.fingerprint.map(|f| f.wrapping_add(1));
        cx.notify();
    });
    cx.run_until_parked();
}

// covers UP-41: the same pod gets another shell at once, for that pod and connection only.
#[gpui_kit::test]
async fn the_same_pod_restarts_without_a_question(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, id) = ended_shell(cx, dir.path()).await;
    let reads = answer_pod_reads(cx, web("uid-web"));
    restart(cx, &t);
    assert_eq!(question(cx, &t), None);
    assert_eq!(refusal(cx, &t), None);
    assert_eq!(*reads.borrow(), 1);
    let execs = execs(cx, &t);
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[1].uid.as_deref(), Some("uid-web"));
    assert!(execs[1].on.is_some(), "on the connection checked");
    let origins = t.workspace.read_with(cx, |ws, cx| {
        let shells = ws.dock.read(cx).terminals();
        shells
            .map(|shell| shell.read(cx).opened_on().cloned())
            .collect::<Vec<_>>()
    });
    assert_eq!(origins[0], origins[1], "the new tab remembers the same");
    assert!(origins[1].is_some());
    let shown = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).shown_tab());
    assert_ne!(shown, Some(id), "the new tab is shown");
}

// covers UP-41: a pod made anew under the same name gets a shell only after a question that says
// so; Enter cancels, and confirming starts it in that pod only.
#[gpui_kit::test]
async fn a_replaced_pod_is_asked_about(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = ended_shell(cx, dir.path()).await;
    answer_pod_reads(cx, web("uid-new"));
    restart(cx, &t);
    let asked = question(cx, &t).expect("a question");
    assert_eq!(asked.title, "Open a shell in the new pod?");
    assert!(asked.default_cancel, "Enter cancels");
    for said in [
        "Pod web was replaced",
        "created 2026-12-22T14:03:05Z",
        "in namespace demo on kind-alpha",
    ] {
        assert!(asked.text.contains(said), "{}", asked.text);
    }
    assert_eq!(execs(cx, &t).len(), 1, "nothing before the answer");
    answer(cx, &t, "ui::Cancel");
    assert_eq!(execs(cx, &t).len(), 1);

    restart(cx, &t);
    answer(cx, &t, "ui::Confirm");
    let ran = execs(cx, &t);
    assert_eq!(ran.len(), 2);
    assert_eq!(ran[1].uid.as_deref(), Some("uid-new"), "that pod only");
}

// covers UP-41: the question opens by itself once the pod was read, so a key pressed before it could
// be read opens no shell, even on its button; a later press does.
#[gpui_kit::test]
async fn an_early_key_does_not_open_a_shell_in_a_new_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = ended_shell(cx, dir.path()).await;
    answer_pod_reads(cx, web("uid-new"));
    restart(cx, &t);
    let on_ok = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, _| {
            window.find("ok").focused() == Some(true)
        })
        .unwrap()
    };
    for _ in 0..4 {
        if on_ok(cx) {
            break;
        }
        t.press(cx, "tab");
        draw(cx, &t);
    }
    assert!(on_ok(cx), "Tab reaches the button");
    t.press(cx, "space");
    draw(cx, &t);
    assert!(question(cx, &t).is_some(), "too early");
    assert_eq!(execs(cx, &t).len(), 1);
    crate::ui::confirm_keys::settle(cx, t.window);
    t.press(cx, "space");
    draw(cx, &t);
    assert_eq!(question(cx, &t), None);
    assert_eq!(execs(cx, &t).len(), 2);
}

// covers UP-41: a pod that is gone or can't be read gets no shell; one that may not be read is
// asked about, as Flint can't tell whether it is the same.
#[gpui_kit::test]
async fn an_unread_pod_is_never_taken_for_the_same(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = ended_shell(cx, dir.path()).await;
    for (read, said) in [
        (
            "NotFound: pods \"…\" not found",
            "there is no pod web any more",
        ),
        ("connection refused", "pod web could not be read"),
    ] {
        answer_pod_reads(cx, Err(read.to_owned()));
        restart(cx, &t);
        assert_eq!(question(cx, &t), None);
        let why = refusal(cx, &t).expect("a refusal");
        assert!(
            why.starts_with("Can't restart the shell: ") && why.contains(said),
            "{why}"
        );
        assert_eq!(execs(cx, &t).len(), 1);
    }
    answer_pod_reads(cx, Err("Forbidden: pods is forbidden".into()));
    restart(cx, &t);
    let asked = question(cx, &t).expect("a question");
    assert!(
        asked.text.contains("You may not read pod web"),
        "{}",
        asked.text
    );
    answer(cx, &t, "ui::Confirm");
    let ran = execs(cx, &t);
    assert_eq!((ran.len(), ran[1].uid.as_deref()), (2, None));
}

// covers UP-41, UP-06: a default shell too starts again only on the whole connection it was opened
// on: with another user or certificate authority at the same URL it is refused before the pod is
// read, and so is an answer given after the change.
#[gpui_kit::test]
async fn another_connection_at_the_same_server_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, id) = ended_shell(cx, dir.path()).await;
    answer_pod_reads(cx, web("uid-new"));
    restart(cx, &t);
    assert!(question(cx, &t).is_some());
    change_definition(cx, &t);
    answer(cx, &t, "ui::Confirm");
    let changed = "the connection of the context kind-alpha changed since this shell was opened";
    let why = refusal(cx, &t).expect("a refusal");
    assert!(why.contains(changed), "{why}");
    assert_eq!(execs(cx, &t).len(), 1);

    let reads = answer_pod_reads(cx, web("uid-web"));
    restart(cx, &t);
    assert!(refusal(cx, &t).unwrap().contains(changed));
    assert_eq!(*reads.borrow(), 0);

    let shell = t.workspace.read_with(cx, |ws, cx| {
        ws.dock.read(cx).active_terminal().unwrap().clone()
    });
    shell.update(cx, |shell, _| shell.set_opened_on(None));
    restart(cx, &t);
    let why = refusal(cx, &t).unwrap();
    assert!(
        why.contains("Flint does not know which connection"),
        "{why}"
    );
    let tabs = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids());
    assert_eq!(tabs, [id]);
}

// covers UP-41: an answer that comes once another tab is shown starts and asks nothing.
#[gpui_kit::test]
async fn a_late_pod_read_does_nothing_off_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, id) = ended_shell(cx, dir.path()).await;
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    let workspace = t.workspace.clone();
    for uid in ["uid-web", "uid-new"] {
        let read = SideRead::Present(web(uid).unwrap());
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.pod_read(id, None, read, window, cx))
        })
        .unwrap();
        draw(cx, &t);
        assert_eq!(question(cx, &t), None);
        assert_eq!(execs(cx, &t).len(), 1);
        assert!(refusal(cx, &t).unwrap().contains("left the screen"));
    }
}

/// A workspace whose dock shows the logs of pod `web` (or, with `workload`, of Deployment `web`),
/// ended.
async fn ended_logs(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    workload: bool,
) -> (TestWorkspace, u64) {
    let t = running_logs(cx, dir, workload, false).await;
    let id = end_logs(cx, &t);
    (t, id)
}

/// [`ended_logs`], still running, or with `previous` those of the previous instance.
async fn running_logs(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    workload: bool,
    previous: bool,
) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let subject = match workload {
        false => LogSubject::Pod(flint_core::LogTarget {
            namespace: "demo".into(),
            pod: "web".into(),
            container: Some("app".into()),
        }),
        true => LogSubject::Workload(flint_core::WorkloadTarget {
            namespace: "demo".into(),
            pods: flint_core::PodSet::Workload {
                kind: flint_core::WorkloadKind::Deployment,
                name: "web".into(),
            },
            container: None,
        }),
    };
    let request = LogRequest {
        cluster: "kind-alpha".into(),
        subject,
        previous,
    };
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_logs(request, true, window, cx))
    })
    .unwrap();
    draw(cx, &t);
    t
}

/// Ends the stream of the log tab shown, and returns its id.
fn end_logs(cx: &mut TestAppContext, t: &TestWorkspace) -> u64 {
    let (id, view) = t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        (
            dock.shown_tab().unwrap(),
            dock.active_log().unwrap().clone(),
        )
    });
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
    draw(cx, t);
    id
}

fn tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<u64> {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids())
}

// covers UP-40, UP-45: Reconnect goes on beside the ended tab on the connection it was opened on,
// bound to all of it, and says where it starts.
#[gpui_kit::test]
async fn logs_reconnect_on_the_same_connection(cx: &mut TestAppContext) {
    for workload in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (t, id) = ended_logs(cx, dir.path(), workload).await;
        assert!(t.find(cx, "log-open-new").is_none());
        t.dispatch(cx, "dock::ReconnectLogs", Value::Null).unwrap();
        draw(cx, &t);
        assert_eq!(refusal(cx, &t), None);
        let tabs = tabs(cx, &t);
        assert_eq!((tabs.len(), tabs[0]), (2, id));
        let (on, was, text) = t.workspace.read_with(cx, |ws, cx| {
            let dock = ws.dock.read(cx);
            let ended = dock.log_views().next().unwrap().read(cx);
            let log = dock.active_log().unwrap().read(cx);
            (
                log.session_read_on().cloned(),
                ended.opened_on().cloned(),
                log.continued_text(),
            )
        });
        assert!(on.is_some(), "the session is bound");
        assert_eq!(on, was);
        assert!(text.unwrap().starts_with("Reconnected at "));
    }
}

// covers UP-40, UP-45, UP-06: with another user, certificate authority or server Reconnect is
// refused, saying so, and Open New Logs reads the current one in a tab of its own that does not
// claim to go on.
#[gpui_kit::test]
async fn logs_never_reconnect_on_another_connection(cx: &mut TestAppContext) {
    for workload in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (t, id) = ended_logs(cx, dir.path(), workload).await;
        change_definition(cx, &t);
        draw(cx, &t);
        t.dispatch(cx, "dock::ReconnectLogs", Value::Null).unwrap();
        draw(cx, &t);
        let why = refusal(cx, &t).expect("a refusal");
        let changed = "the connection of the context kind-alpha changed since these logs were";
        assert!(why.starts_with("Can't reconnect the logs: "), "{why}");
        assert!(
            why.contains(changed) && why.contains("Open New Logs"),
            "{why}"
        );
        assert_eq!(tabs(cx, &t), [id]);

        t.model.update(cx, |model, cx| {
            let mut clusters = model.clusters.iter_mut();
            let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
            alpha.info.server = Some("https://127.0.0.1:7443".into());
            cx.notify();
        });
        draw(cx, &t);
        t.dispatch(cx, "dock::ReconnectLogs", Value::Null).unwrap();
        let why = refusal(cx, &t).expect("a refusal");
        assert!(
            why.contains("now points at https://127.0.0.1:7443, not"),
            "{why}"
        );
        assert_eq!(tabs(cx, &t), [id]);

        draw(cx, &t);
        t.click(cx, "log-open-new");
        draw(cx, &t);
        assert_eq!(tabs(cx, &t).len(), 2);
        let (goes_on, on) = t.workspace.read_with(cx, |ws, cx| {
            let log = ws.dock.read(cx).active_log().unwrap().read(cx);
            (log.continued_text(), log.opened_on().cloned())
        });
        assert_eq!(goes_on, None);
        assert_eq!(on.unwrap().server, "https://127.0.0.1:7443");
    }
}

fn set_state(cx: &mut TestAppContext, t: &TestWorkspace, state: flint_core::ConnectionState) {
    t.model.update(cx, |model, cx| {
        let mut clusters = model.clusters.iter_mut();
        clusters
            .find(|c| c.info.name == "kind-alpha")
            .unwrap()
            .state = state;
        cx.notify();
    });
    draw(cx, t);
}

/// The range of the log tab shown, what its session asks for, and what it is bound to.
fn range(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> (String, Option<i64>, Option<flint_core::handle::ReadOn>) {
    t.workspace.read_with(cx, |ws, cx| {
        let log = ws.dock.read(cx).active_log().unwrap().read(cx);
        (
            log.range_text(),
            log.session_options().tail_lines,
            log.session_read_on().cloned(),
        )
    })
}

// covers UP-40, UP-06: another range reads the tab's logs again only on the connection the tab was
// opened on, by each action that sets one, in a running and an ended tab; refused, it keeps the
// range and offers Open New Logs.
#[gpui_kit::test]
async fn another_range_is_read_only_on_the_tabs_connection(cx: &mut TestAppContext) {
    let actions = [
        ("logs::SetLogRange", json!({"tail": 100})),
        (
            "logs::SetLogSince",
            json!({"since": "2024-05-01T12:00:00Z"}),
        ),
        ("logs::ChooseLogRange", json!({"range": "last_5_min"})),
    ];
    for ended in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let t = running_logs(cx, dir.path(), true, false).await;
        t.dispatch(cx, "logs::SetLogRange", json!({"tail": 50}))
            .unwrap();
        draw(cx, &t);
        let before = range(cx, &t);
        assert_eq!(before.1, Some(50));
        assert!(
            before.2.is_some(),
            "bound to the connection it was opened on"
        );
        if ended {
            end_logs(cx, &t);
        }
        assert!(t.find(cx, "log-moved").is_none());

        change_definition(cx, &t);
        draw(cx, &t);
        for (action, args) in &actions {
            t.dispatch(cx, action, args.clone()).unwrap();
            draw(cx, &t);
            assert_eq!(range(cx, &t), before, "{action} reads nothing");
        }
        assert!(t.find(cx, "log-moved").is_some());
        assert!(t.find(cx, "log-open-new").is_some());
        assert_eq!(tabs(cx, &t).len(), 1);
    }
}

// covers UP-40, UP-24: after a disconnect neither another range nor Reconnect reads or connects;
// connected again on the same connection, Reconnect goes on.
#[gpui_kit::test]
async fn logs_read_again_only_once_connected_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, id) = ended_logs(cx, dir.path(), false).await;
    let connected = t.model.read_with(cx, |model, _| {
        let mut clusters = model.clusters.iter();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
        alpha.state.clone()
    });
    let before = range(cx, &t);
    set_state(cx, &t, flint_core::ConnectionState::Disconnected);
    t.dispatch(cx, "logs::SetLogRange", json!({"tail": 100}))
        .unwrap();
    draw(cx, &t);
    assert_eq!(range(cx, &t), before);
    let said = t.workspace.read_with(cx, |ws, cx| {
        ws.dock.read(cx).active_log().unwrap().read(cx).note_text()
    });
    assert!(said.unwrap().contains("kind-alpha is not connected"));
    t.dispatch(cx, "dock::ReconnectLogs", Value::Null).unwrap();
    assert!(refusal(cx, &t).unwrap().contains("is not connected"));
    assert_eq!(tabs(cx, &t), [id]);

    set_state(cx, &t, connected);
    t.dispatch(cx, "dock::ReconnectLogs", Value::Null).unwrap();
    draw(cx, &t);
    assert_eq!(tabs(cx, &t).len(), 2);
}

// covers UP-40: Open New Logs reads the previous instance's logs anew too, though the ended tab
// answers for them on its own connection.
#[gpui_kit::test]
async fn new_logs_of_a_previous_instance_are_read(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = running_logs(cx, dir.path(), false, true).await;
    let id = end_logs(cx, &t);
    change_definition(cx, &t);
    draw(cx, &t);
    t.click(cx, "log-open-new");
    draw(cx, &t);
    let tabs = tabs(cx, &t);
    assert_eq!((tabs.len(), tabs[0]), (2, id));
    let (on, now) = t.workspace.read_with(cx, |ws, cx| {
        let log = ws.dock.read(cx).active_log().unwrap().read(cx);
        (log.opened_on().cloned(), ws.read_on_now("kind-alpha", cx))
    });
    assert_eq!(on, now);
}
