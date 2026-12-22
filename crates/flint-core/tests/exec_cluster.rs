//! Exec sessions against the dev cluster, through the public `CoreHandle` API. Ignored by
//! default; run with `--include-ignored` and `FLINT_TEST_KUBECONFIG` pointing at the throwaway
//! kind cluster (`scripts/dev-cluster.sh`). They use that file alone, and create one pod in a
//! namespace prefixed `exec-test-`, which they delete again.

use std::sync::Arc;
use std::time::Duration;

use flint_core::{ExecRequest, ExecSession, ExecSnapshot, ExecState, TerminalSize};
use kube::Client;
use serde_json::json;

mod support;

use support::{
    Core, create_pod, in_namespace, init_logging, is_ready, two_context_kubeconfig, until_within,
    wait_pod,
};

/// A second context for the same cluster, to switch the active cluster away and back.
const ALIAS: &str = "exec-test-alias";

/// Creates a pod with a `bash` container (nginx, Debian) and an `sh` one
/// (podinfo, Alpine: no bash), and waits until both run.
async fn create_shell_pod(client: &Client, namespace: &str) {
    let pod = json!({
        "metadata": {"name": "shell"},
        "spec": {
            "terminationGracePeriodSeconds": 0,
            "containers": [
                {"name": "bash", "image": "nginx:1.27", "imagePullPolicy": "IfNotPresent"},
                {"name": "sh", "image": "ghcr.io/stefanprodan/podinfo:6.17.0",
                 "imagePullPolicy": "IfNotPresent"}
            ]
        }
    });
    let pods = create_pod(client, namespace, pod).await;
    wait_pod(&pods, "shell", |pod| {
        let containers = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref());
        is_ready(pod) && containers.is_some_and(|cs| cs.len() == 2)
    })
    .await;
}

async fn wait_for(
    session: &mut ExecSession,
    what: &str,
    pred: impl Fn(&ExecSnapshot) -> bool,
) -> Arc<ExecSnapshot> {
    until_within(session, Duration::from_secs(30), what, pred).await
}

/// Whether a row shows exactly `line`, but for the terminal's answer in front of it: busybox asks
/// for the cursor's place after each prompt, and typing can arrive before the answer does. The
/// answer then comes while the command runs, and the TTY echoes it, as in any terminal.
fn has_line(snap: &ExecSnapshot, line: &str) -> bool {
    (0..snap.terminal.size.rows).any(|r| after_cursor_report(&snap.terminal.row_text(r)) == line)
}

/// `row` without the cursor position report (`ESC [ row ; column R`) echoed at its start, if any.
fn after_cursor_report(row: &str) -> &str {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    row.strip_prefix("^[[")
        .and_then(|report| report.split_once('R'))
        .filter(|(at, _)| {
            at.split_once(';')
                .is_some_and(|(row, column)| number(row) && number(column))
        })
        .map_or(row, |(_, rest)| rest)
}

#[test]
fn only_a_cursor_report_is_taken_off_a_row() {
    for (row, rest) in [
        ("^[[1;5R42", "42"),
        ("^[[1;5R", ""),
        ("42", "42"),
        ("^[[15R42", "^[[15R42"),
        ("^[[1;R42", "^[[1;R42"),
        ("^[[1;5~42", "^[[1;5~42"),
        ("a^[[1;5R42", "a^[[1;5R42"),
    ] {
        assert_eq!(after_cursor_report(row), rest);
    }
}

async fn shell_sessions(core: &Core, context: &str, namespace: &str) {
    core.connect(context).await;

    // Alpine has no bash: the session falls back to /bin/sh.
    let request = ExecRequest::shell(context, namespace, "shell")
        .container("sh")
        .size(TerminalSize::new(80, 24));
    let mut sh = core.handle.exec(request);
    wait_for(&mut sh, "sh to start", |s| {
        s.state
            == ExecState::Running {
                command: vec!["/bin/sh".to_owned()],
            }
    })
    .await;
    sh.write(b"echo $((6*7))\r".to_vec()).unwrap();
    wait_for(&mut sh, "the echo", |s| has_line(s, "42")).await;

    // The TTY follows resizes.
    sh.resize(TerminalSize::new(100, 30));
    // kube sends resizes and input on separate channels, so they can overtake each other, and
    // busybox's line editor drops a line typed while it handles the resize: give it a moment.
    tokio::time::sleep(Duration::from_millis(500)).await;
    sh.write(b"stty size\r".to_vec()).unwrap();
    wait_for(&mut sh, "the new size", |s| has_line(s, "30 100")).await;

    // Switching the active cluster leaves the session running (UP-24, UP-42).
    core.connect(ALIAS).await;
    sh.write(b"echo still-$((1+1))\r".to_vec()).unwrap();
    wait_for(&mut sh, "output after the switch", |s| {
        has_line(s, "still-2")
    })
    .await;

    sh.write(b"exit 3\r".to_vec()).unwrap();
    let snap = wait_for(&mut sh, "the exit", |s| s.state.is_finished()).await;
    assert_eq!(snap.state, ExecState::Exited { code: Some(3) });

    // Debian has bash.
    let mut bash = core
        .handle
        .exec(ExecRequest::shell(context, namespace, "shell").container("bash"));
    wait_for(&mut bash, "bash to start", |s| {
        s.state
            == ExecState::Running {
                command: vec!["bash".to_owned()],
            }
    })
    .await;
    bash.write(b"echo ${BASH_VERSION%%.*}-ok\r".to_vec())
        .unwrap();
    wait_for(&mut bash, "bash output", |s| {
        (0..s.terminal.size.rows).any(|r| {
            let line = s.terminal.row_text(r);
            line.ends_with("-ok") && !line.contains("echo")
        })
    })
    .await;
    bash.write(b"exit\r".to_vec()).unwrap();
    let snap = wait_for(&mut bash, "the exit", |s| s.state.is_finished()).await;
    assert_eq!(snap.state, ExecState::Exited { code: Some(0) });

    // A pod that does not exist fails with the API server's reason.
    let mut missing = core
        .handle
        .exec(ExecRequest::shell(context, namespace, "nope"));
    let snap = wait_for(&mut missing, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(message) => assert!(message.contains("NotFound"), "{message}"),
        other => panic!("{other:?}"),
    }
}

// covers UP-41, UP-42, UP-24
#[tokio::test]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn shell_into_a_container() {
    init_logging();
    let dir = tempfile::tempdir().unwrap();
    let (path, context, _) = two_context_kubeconfig(dir.path(), Some(ALIAS));
    let core = Core::start(path, dir.path().join("config"), Default::default());
    in_namespace("exec-test", move |admin, namespace| async move {
        create_shell_pod(&admin, &namespace).await;
        shell_sessions(&core, &context, &namespace).await
    })
    .await;
}
