//! Tests for the failed connection's words, its screen and its copied error.

use flint_core::api_error::{ProxyFailure, Transport};
use flint_core::cluster::ClusterError;
use flint_core::kubeconfig::ContextInfo;
use flint_core::{ConnectionState, Event, FailureKind, ProxySource};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext, px};
use serde_json::{Value, json};

use super::super::settings_view::Section;
use super::super::support_tests::{Program, TestWorkspace, open_workspace};
use super::{copied_error, label, settings_section, title, word};

fn info(proxy_source: Option<ProxySource>) -> ContextInfo {
    ContextInfo {
        name: "prod\nEU".into(),
        cluster: None,
        user: None,
        namespace: None,
        server: Some("https://jane:hunter2@prod.example:6443/path".into()),
        proxy_url: proxy_source.map(|_| "http://proxy.example:3128#00ff".into()),
        proxy_source,
        source: "/kubeconfig".into(),
    }
}

fn missing_program() -> ClusterError {
    ClusterError::ExecPluginNotFound {
        command: Some("flint-no-such-plugin".into()),
        by_path: false,
    }
}

/// kind-beta selected and failed with `error`, as the core would say it, whatever its own
/// connection does.
async fn failed_with(cx: &mut TestAppContext, t: &TestWorkspace, error: &ClusterError) {
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.stop_core_events(cx);
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Failed(error.summary()),
        },
    );
}

fn shown_section(cx: &mut TestAppContext, t: &TestWorkspace) -> Section {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx).settings.section)
    })
    .unwrap()
}

// covers UP-04: a local sign-in problem never reads as a cluster that can't be reached.
#[test]
fn every_kind_has_its_own_words() {
    for kind in [FailureKind::SignInProgramMissing, FailureKind::SignIn] {
        assert_eq!(title(kind), "Sign-in failed");
        assert_eq!(word(kind), "sign-in failed");
    }
    assert_eq!(title(FailureKind::Unreachable), "Can't reach the cluster");
    assert_eq!(word(FailureKind::Unreachable), "can't reach");
    assert_eq!(title(FailureKind::Other), "Connection failed");
    for kind in [
        FailureKind::SignIn,
        FailureKind::Unreachable,
        FailureKind::Proxy,
        FailureKind::Tls,
        FailureKind::WaitsForConnect,
        FailureKind::Other,
    ] {
        assert_eq!(label(kind).to_lowercase(), word(kind).to_lowercase());
    }
}

// covers UP-04: Settings is offered only where it can help. The kubeconfig's own proxy-url wins
// over the proxy setting, so changing that setting would change nothing.
#[test]
fn settings_are_offered_only_where_they_can_help() {
    let section = |kind, source| settings_section(kind, &info(source));
    assert_eq!(
        section(FailureKind::SignInProgramMissing, None),
        Some(Section::Paths)
    );
    for source in [ProxySource::Settings, ProxySource::Environment] {
        assert_eq!(
            section(FailureKind::Proxy, Some(source)),
            Some(Section::Network)
        );
    }
    // A change of the setting is refused while settings.toml can't be read.
    for source in [ProxySource::Kubeconfig, ProxySource::UnreadableSettings] {
        assert_eq!(
            section(FailureKind::Proxy, Some(source)),
            None,
            "{source:?}"
        );
    }
    for kind in [
        FailureKind::SignIn,
        FailureKind::Unreachable,
        FailureKind::Tls,
        FailureKind::Other,
    ] {
        assert_eq!(section(kind, Some(ProxySource::Settings)), None);
    }
}

// covers UP-04: a copied error says for which context, on which server and how it was reached, and
// holds no credential of the server's URL or of the error's text.
#[test]
fn a_copied_error_holds_no_credentials() {
    let refused = ClusterError::Transport {
        problem: Transport::Proxy(ProxyFailure::AuthRequired),
        server: Some("https://prod.example:6443".into()),
    };
    let copied = copied_error(&info(Some(ProxySource::Settings)), &refused.summary());
    let lines: Vec<&str> = copied.lines().collect();
    assert_eq!(lines.len(), 4, "{copied}");
    assert_eq!(
        lines[0], "Can't connect through the proxy: prod\\u{a}EU",
        "{copied}"
    );
    assert_eq!(lines[1], "Server: https://prod.example:6443");
    assert_eq!(
        lines[2],
        "Via http://proxy.example:3128 (from Flint's settings)"
    );
    assert!(lines[3].starts_with("the proxy for https://prod.example:6443 asks"));

    // A line break in the context's name adds no line, in the error's own text either.
    let config = ClusterError::Config {
        context: "prod\nEU".into(),
        message: "bad".into(),
    };
    let copied = copied_error(&info(None), &config.summary());
    assert_eq!(copied.lines().count(), 4, "{copied}");

    let leaky =
        flint_core::SafeErrorText::reduced("denied, Authorization: Bearer abcdef0123456789");
    let copied = copied_error(&info(None), &leaky);
    for secret in ["jane", "hunter2", "abcdef0123456789"] {
        assert!(!copied.contains(secret), "{copied}");
    }
}

// covers UP-04: a refused connection reads as unreachable on the screen and in the row's badge; the
// buttons keep their own width, and Copy Error copies what the screen says.
#[gpui_kit::test]
async fn an_unreachable_cluster_says_so_and_its_error_can_be_copied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    assert!(!t.available(cx).contains(&"workspace::CopyConnectionError"));
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.wait_for_element(cx, "connection-retry").await;
    assert_eq!(
        t.label(cx, "connection-failed").as_deref(),
        Some("Can't reach the cluster")
    );
    assert_eq!(
        t.label(cx, "cluster-state-kind-beta").as_deref(),
        Some("can't reach")
    );
    assert_eq!(
        t.label(cx, "connection-route").as_deref(),
        Some("Direct connection, no proxy")
    );
    assert!(t.find(cx, "connection-open-settings").is_none());
    let retry = t.find(cx, "connection-retry").unwrap().bounds();
    assert!(retry.size.width < px(120.), "Retry is stretched: {retry:?}");

    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    t.click(cx, "connection-copy-error");
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert!(
        copied.starts_with("Can't reach the cluster: kind-beta\nServer: "),
        "{copied}"
    );
    assert!(copied.contains(&t.refused_server), "{copied}");
    let error = t.label(cx, "connection-error").unwrap();
    assert!(copied.ends_with(&error), "{copied}");

    // The row's tooltip says the failure once, and the way to the server.
    let row = t.description(cx, "cluster-kind-beta").unwrap();
    assert_eq!(row.matches("Can't reach").count(), 1, "{row}");
    assert!(row.contains("\nDirect connection, no proxy"), "{row}");
}

// covers UP-04: after a reload the store can be ahead of the list. The new slot's error is not
// copied beside the old one's server.
#[gpui_kit::test]
async fn an_error_of_another_slot_is_not_copied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.stop_core_events(cx);
    t.model.update(cx, |model, _| {
        assert!(model.connection_error_to_copy().is_some());
        let beta = model
            .clusters
            .iter_mut()
            .find(|cluster| cluster.info.name == "kind-beta")
            .unwrap();
        beta.generation -= 1;
        assert_eq!(model.connection_error_to_copy(), None);
    });
}

// covers UP-04: a missing sign-in program reads as a failed sign-in, says a new PATH needs a restart,
// and leads to that setting in one click.
#[gpui_kit::test]
async fn a_missing_sign_in_program_leads_to_the_path_setting(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    failed_with(cx, &t, &missing_program()).await;
    assert_eq!(
        t.label(cx, "connection-failed").as_deref(),
        Some("Sign-in failed")
    );
    assert_eq!(
        t.label(cx, "cluster-state-kind-beta").as_deref(),
        Some("sign-in failed")
    );
    let error = t.label(cx, "connection-error").unwrap();
    assert!(error.contains("applies after Flint restarts"), "{error}");
    t.click(cx, "connection-open-settings");
    assert_eq!(shown_section(cx, &t), Section::Paths);
}

/// A context whose definition moved to another file of a folder, as the core says it.
fn moved() -> flint_core::SafeErrorText {
    flint_core::SafeErrorText::reduced("Its definition now comes from b.yaml. Connect to use it.")
        .of_kind(FailureKind::WaitsForConnect)
}

async fn moved_beta(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    t.stop_core_events(cx);
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Failed(moved()),
        },
    );
}

// covers UP-06: a context that waits for a person has not failed. Its screen says so, names the file
// and offers Connect alone, which is the action behind Retry.
#[gpui_kit::test]
async fn a_moved_definition_offers_connect_and_no_error(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    moved_beta(cx, &t).await;
    let label = |cx: &mut TestAppContext, id: &'static str| t.label(cx, id);
    assert_eq!(
        label(cx, "connection-failed").as_deref(),
        Some("Not connected")
    );
    let why = label(cx, "connection-error").unwrap();
    assert!(why.contains("b.yaml"), "{why}");
    assert_eq!(label(cx, "connection-retry").as_deref(), Some("Connect"));
    assert_eq!(label(cx, "nav-status").as_deref(), Some("Not connected."));
    assert!(t.find(cx, "connection-copy-error").is_none());
    assert!(t.find(cx, "connection-open-settings").is_none());
    let offered = t.available(cx);
    assert!(!offered.contains(&"workspace::CopyConnectionError"));
    assert!(offered.contains(&"workspace::RetryConnection"));
}

// covers UP-06: its row does not say that the cluster is down.
#[gpui_kit::test]
async fn a_moved_definitions_row_says_not_connected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    moved_beta(cx, &t).await;
    assert_eq!(
        t.label(cx, "cluster-state-kind-beta").as_deref(),
        Some("not connected")
    );
    let row = t.description(cx, "cluster-kind-beta").unwrap();
    assert!(
        row.contains("\nNot connected. Its definition now comes from b.yaml."),
        "{row}"
    );
    for never in ["failed", "navailable"] {
        assert!(!row.contains(never), "{row}");
    }
}

/// kind-beta selected, and its kubeconfig edited so that it signs in with `program`.
async fn beta_edited_to(cx: &mut TestAppContext, t: &TestWorkspace, program: &Program) {
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    program.sign_in(cx, t, "kind-beta").await;
}

// covers UP-06: an edited definition that signs in with a program names the command, secrets
// hidden, and runs it on Connect alone, which the keyboard reaches too.
#[gpui_kit::test]
async fn an_edited_sign_in_names_its_command_and_waits_for_connect(cx: &mut TestAppContext) {
    for by_key in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let program = Program::new(dir.path(), "cloud-login");
        beta_edited_to(cx, &t, &program).await;
        t.wait_for_element(cx, "connection-command").await;
        assert_eq!(
            t.label(cx, "connection-failed").as_deref(),
            Some("Not connected")
        );
        assert_eq!(
            t.label(cx, "connection-error").as_deref(),
            Some(
                "Its definition in your kubeconfig changed. Connecting runs cloud-login to sign in."
            )
        );
        let command = format!("{} --region eu --token [hidden]", program.path().display());
        assert_eq!(t.label(cx, "connection-command"), Some(command));
        assert_eq!(
            t.label(cx, "connection-variables").as_deref(),
            Some("Sets CLOUD_PROFILE, CLOUD_REGION")
        );
        assert_eq!(t.label(cx, "connection-retry").as_deref(), Some("Connect"));
        assert!(t.find(cx, "connection-copy-error").is_none());

        // Picking the cluster where it is selected is no answer.
        let select = json!({ "cluster": "kind-beta" });
        t.dispatch(cx, "workspace::SelectCluster", select).unwrap();
        t.wait_for_element(cx, "connection-command").await;
        program.assert_did_not_run(cx);

        if by_key {
            t.focus_workspace(cx);
            t.press_key_of(cx, "workspace::RetryConnection");
        } else {
            t.click(cx, "connection-retry");
        }
        t.wait_for_state(
            cx,
            "kind-beta",
            |s| matches!(s, ConnectionState::Failed(why) if !why.waits_for_connect()),
        )
        .await;
        assert_eq!(program.runs(), 1);
    }
}

/// Presses Tab until a control of the question has focus, at most once round the window.
fn tab_to_question(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    (0..30).any(|_| {
        t.press(cx, "tab");
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.read(cx).question_has_focus(window, cx)
        })
        .unwrap()
    })
}

// covers UP-06: Tab reaches Connect, and Enter there connects.
#[gpui_kit::test]
async fn tab_and_enter_answer_the_question(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let program = Program::new(dir.path(), "cloud-login");
    beta_edited_to(cx, &t, &program).await;
    t.wait_for_element(cx, "connection-command").await;
    t.focus_workspace(cx);
    // Its only stop: the command is short enough to be read as it is.
    assert!(tab_to_question(cx, &t), "Tab reaches it");
    t.press(cx, "enter");
    t.wait_for_state(
        cx,
        "kind-beta",
        |s| matches!(s, ConnectionState::Failed(why) if !why.waits_for_connect()),
    )
    .await;
    assert_eq!(program.runs(), 1);
}

// covers UP-06: Retry Connection from Home, where the question is not on screen, brings it up and
// runs nothing.
#[gpui_kit::test]
async fn a_question_not_on_screen_is_shown_before_it_is_answered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let program = Program::new(dir.path(), "cloud-login");
    beta_edited_to(cx, &t, &program).await;
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    assert!(t.find(cx, "connection-command").is_none());

    t.dispatch(cx, "workspace::RetryConnection", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "connection-command").await;
    t.model.read_with(cx, |model, _| {
        assert!(model.active_waits_for_connect());
    });
    program.assert_did_not_run(cx);
}

// covers UP-06: once the edited file can't be read, the screen says that instead, with no Connect
// that would do nothing, and the question comes back with the file.
#[gpui_kit::test]
async fn an_unreadable_file_replaces_the_question(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let program = Program::new(dir.path(), "cloud-login");
    beta_edited_to(cx, &t, &program).await;
    t.wait_for_element(cx, "connection-command").await;
    let path = dir.path().join("kubeconfig");
    let edited = std::fs::read_to_string(&path).unwrap();
    let core = t.model.read_with(cx, |model, _| model.core().clone());

    std::fs::write(&path, "clusters: [oops").unwrap();
    core.reload_kubeconfig().await.unwrap();
    t.wait_for_element(cx, "connection-waiting").await;
    for gone in ["connection-command", "connection-error", "connection-retry"] {
        assert!(t.find(cx, gone).is_none(), "{gone}");
    }
    // The screen follows the core's store, which can be a step ahead of the list.
    t.wait_for_state(cx, "kind-beta", |s| {
        *s == ConnectionState::AwaitingConfirmation
    })
    .await;
    let offered = t.available(cx);
    assert!(!offered.contains(&"workspace::RetryConnection"));
    program.assert_did_not_run(cx);

    std::fs::write(&path, edited).unwrap();
    core.reload_kubeconfig().await.unwrap();
    t.wait_for_element(cx, "connection-command").await;
    assert_eq!(t.label(cx, "connection-retry").as_deref(), Some("Connect"));
    program.assert_did_not_run(cx);
}

// covers UP-06: a command of any length can be read to its end, by the wheel and, once Tab reached
// it, by the keys, with Connect in view all the time.
#[gpui_kit::test]
async fn all_of_a_long_command_can_be_read(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let program =
        Program::new(dir.path(), "cloud-login").with_args(vec!["--scope=all".into(); 400]);
    beta_edited_to(cx, &t, &program).await;
    t.wait_for_element(cx, "connection-variables").await;
    let bounds = |cx: &mut TestAppContext, id: &'static str| t.find(cx, id).unwrap().bounds();
    let area = bounds(cx, "connection-command-area");
    assert!(area.size.height <= px(121.), "{area:?}");
    let end = |cx: &mut TestAppContext| bounds(cx, "connection-variables").bottom();
    assert!(end(cx) > area.bottom(), "cut at first");
    let connect = bounds(cx, "connection-retry");
    assert!(connect.top() >= area.bottom(), "{connect:?}");

    t.focus_workspace(cx);
    // The command comes before Connect, as it is drawn.
    assert!(tab_to_question(cx, &t), "Tab reaches it");
    t.press(cx, "end");
    assert!(end(cx) <= area.bottom(), "the keys reach its end");
    t.press(cx, "home");
    assert!(end(cx) > area.bottom());

    cx.update_window(t.window, |_, window, cx| {
        window.scroll(
            "connection-command-area",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-20000.))),
            cx,
        );
    })
    .unwrap();
    assert!(end(cx) <= area.bottom(), "the wheel does too");
    program.assert_did_not_run(cx);
}

// covers UP-04: a proxy failure leads to the proxy setting in one click.
#[gpui_kit::test]
async fn a_proxy_failure_leads_to_the_network_setting(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let error = ClusterError::Transport {
        problem: Transport::Proxy(ProxyFailure::Unreachable),
        server: None,
    };
    failed_with(cx, &t, &error).await;
    assert_eq!(
        t.label(cx, "connection-failed").as_deref(),
        Some("Can't connect through the proxy")
    );
    t.click(cx, "connection-open-settings");
    assert_eq!(shown_section(cx, &t), Section::Network);
}
