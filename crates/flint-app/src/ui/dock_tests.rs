//! Leak tests for the bottom dock and its tabs (docs/TESTING.md, "Memory leaks"): opening a tab
//! and closing it must free every entity it made, its view included, so a closed session ends
//! and nothing it drew keeps running. A callback that captured the view strongly (a timer, a
//! task, a frame callback) fails these tests.
//!
//! GPUI tracks entity handles only when built with `GPUI_LEAK_DETECTION=1` (as CI builds this
//! crate's tests); without it the checks pass trivially.

use flint_core::exec::fake::FakeExec;
use flint_core::terminal::TerminalSize;
use flint_core::{
    CoreConfig, CoreHandle, ExecState, LogSubject, LogTarget, PodSet, Settings, WorkloadKind,
    WorkloadTarget,
};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::InputState;
use gpui_kit::test::{TestAppContextExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WeakEntity,
    WindowBounds, WindowOptions, px, size,
};
use serde_json::json;

use super::confirm::{self, DialogText};
use super::dock::{Dock, DockTab, TabKey};
use super::dock_model::TabCluster;
use super::log_view::{LogRequest, LogView};
use super::registry;
use super::terminal_model::ShellRequest;
use super::terminal_view::TerminalView;

/// A dock alone in a window, shown and drawn.
fn open_dock(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Dock>) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::text_size::use_default_for_test(cx);
        registry::init(cx);
    });
    let (window, dock) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(900.), px(400.)),
                })),
                ..Default::default()
            },
            cx,
            |_, cx| cx.new(Dock::new),
        )
        .unwrap()
    });
    draw(cx, window);
    (window, dock)
}

fn draw(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

fn shell_request() -> ShellRequest {
    shell_request_in("web-1")
}

fn shell_request_in(pod: &str) -> ShellRequest {
    shell_request_on("test", pod)
}

fn shell_request_on(context: &str, pod: &str) -> ShellRequest {
    ShellRequest {
        cluster: context.into(),
        namespace: "demo".into(),
        pod: pod.into(),
        container: Some("app".into()),
        command: Default::default(),
        uid: None,
        on: None,
    }
}

fn log_request() -> LogRequest {
    LogRequest {
        cluster: "test".into(),
        subject: LogSubject::Pod(LogTarget {
            namespace: "demo".into(),
            pod: "web-1".into(),
            container: Some("app".into()),
        }),
        previous: false,
    }
}

/// A core with no clusters: log sessions on it end at once.
fn core() -> (CoreHandle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    (core, dir)
}

/// Opens a shell tab over a fake session that prints a prompt (so the grid, its cursor and
/// the text input are drawn) and rings the bell (so a timer runs). Returns the tab's id.
fn open_shell(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
) -> (u64, FakeExec) {
    open_shell_in(cx, window, dock, "web-1")
}

/// [`open_shell`] in pod `pod`.
fn open_shell_in(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    pod: &str,
) -> (u64, FakeExec) {
    open_shell_on(cx, window, dock, "test", pod)
}

/// [`open_shell`] in pod `pod` of context `context`.
fn open_shell_on(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    context: &str,
    pod: &str,
) -> (u64, FakeExec) {
    open_shell_for(cx, window, dock, shell_request_on(context, pod))
}

fn open_shell_for(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    request: ShellRequest,
) -> (u64, FakeExec) {
    let (session, mut fake) = FakeExec::open(request.exec_request(TerminalSize::default()));
    let id = cx
        .update_window(window, |_, window, cx| {
            dock.update(cx, |dock, cx| {
                let key = TabKey::Shell(request.clone());
                dock.open(
                    key,
                    TabCluster::new(&request.cluster, Some("https://10.0.0.1:6443")),
                    |window, cx| {
                        DockTab::Shell(cx.new(|cx| TerminalView::new(session, request, window, cx)))
                    },
                    window,
                    cx,
                )
            })
        })
        .unwrap();
    fake.set_state(ExecState::Running {
        command: vec!["bash".into()],
    });
    fake.print(b"root@web-1:/# \x07");
    draw(cx, window);
    fake.pump();
    draw(cx, window);
    (id, fake)
}

fn open_logs(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    core: &CoreHandle,
) -> u64 {
    open_logs_for(cx, window, dock, core, log_request())
}

fn open_logs_for(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    core: &CoreHandle,
    request: LogRequest,
) -> u64 {
    let core = core.clone();
    let id = cx
        .update_window(window, |_, window, cx| {
            dock.update(cx, |dock, cx| {
                dock.open(
                    TabKey::Logs(request.clone()),
                    TabCluster::new(&request.cluster, None),
                    |window, cx| {
                        DockTab::Logs(cx.new(|cx| LogView::new(core, request, window, cx)))
                    },
                    window,
                    cx,
                )
            })
        })
        .unwrap();
    draw(cx, window);
    id
}

/// Closes tab `id` as its close button does, confirming the question a running shell asks
/// first, and draws the dock without it, as the app does next: what only its frame held (the
/// tab list's menu state, say) is dropped then.
fn close(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) {
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("dock::CloseTab", json!({ "tab": id }), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
    if has_dialog(cx, window) {
        cx.update_window(window, |_, window, cx| {
            registry::dispatch("ui::Confirm", json!(null), window, cx)
        })
        .unwrap()
        .unwrap();
        draw(cx, window);
    }
}

/// Whether a dialog is open over the dock.
fn has_dialog(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, cx| window.has_active_dialog(cx))
        .unwrap()
}

/// The question open over the dock, if any.
fn shown_dialog(cx: &mut TestAppContext, window: AnyWindowHandle) -> Option<DialogText> {
    cx.update_window(window, |_, window, cx| confirm::shown(window, cx))
        .unwrap()
}

// covers UP-42: closing a running shell's tab (its button, Close Tab, Cmd-W) asks first, naming
// the pod, namespace and cluster; Enter and Escape keep it. A shell that ended closes at once.
#[gpui_kit::test]
async fn closing_a_running_shell_asks_first(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (id, mut fake) = open_shell(cx, window, &dock);
    let ask = |cx: &mut TestAppContext, action: &str, tab: u64| {
        cx.update_window(window, |_, window, cx| {
            let args = match action {
                "dock::CloseTab" => json!({ "tab": tab }),
                _ => json!(null),
            };
            registry::dispatch(action, args, window, cx)
        })
        .unwrap()
        .unwrap();
        draw(cx, window);
    };
    for (action, key) in [
        ("dock::CloseTab", "enter"),
        ("dock::CloseActiveTab", "escape"),
    ] {
        ask(cx, action, id);
        let dialog = shown_dialog(cx, window).expect("a question");
        assert_eq!(dialog.title, "Close the shell?");
        assert_eq!(
            dialog.text,
            "Closing this tab ends Flint's connection to the shell in pod web-1, container app, in \
             namespace demo on test. A command still running in it may go on in the pod. What \
             this tab shows is not kept."
        );
        assert_eq!(
            (dialog.ok.as_str(), dialog.default_cancel),
            ("Close Shell", true)
        );
        cx.update_window(window, |_, window, cx| window.press(key, cx))
            .unwrap();
        draw(cx, window);
        assert!(!has_dialog(cx, window), "{key} answers it");
        assert_eq!(
            dock.read_with(cx, |d, _| d.tab_ids()),
            [id],
            "{key} keeps it"
        );
        assert!(!fake.is_closed(), "the shell runs on");
    }
    // Its OK closes the tab, ending the shell.
    ask(cx, "dock::CloseTab", id);
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("ui::Confirm", json!(null), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
    assert_eq!(dock.read_with(cx, |d, _| d.tab_count()), 0);
    assert!(fake.is_closed(), "closing the tab ends the session");

    // A shell that ended closes unasked.
    let (ended, mut fake) = open_shell(cx, window, &dock);
    fake.set_state(ExecState::Exited { code: Some(0) });
    fake.pump();
    draw(cx, window);
    assert!(dock.read_with(cx, |d, cx| matches!(
        d.tab(ended),
        Some(DockTab::Shell(view)) if !view.read(cx).is_live()
    )));
    ask(cx, "dock::CloseTab", ended);
    assert!(!has_dialog(cx, window));
    assert!(dock.read_with(cx, |d, _| d.tab(ended).is_none()));
}

// covers UP-42: closing a shell tab frees its view and ends its session.
#[gpui_kit::test]
async fn closing_a_shell_tab_leaks_nothing(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let (id, mut fake) = open_shell(cx, window, &dock);
    // Typing and a resize schedule work on the view too.
    cx.update_window(window, |_, window, cx| window.input("ls", cx))
        .unwrap();
    cx.simulate_window_resize(window, size(px(700.), px(300.)));
    draw(cx, window);
    close(cx, window, id);
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
    assert_eq!(dock.read_with(cx, |d, _| d.tab_count()), 0);
    assert!(fake.is_closed(), "closing the tab ends the session");
}

// covers UP-42: closing a log tab frees its view (its search field and list included).
#[gpui_kit::test]
async fn closing_a_log_tab_leaks_nothing(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let id = open_logs(cx, window, &dock, &core);
    close(cx, window, id);
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

// covers UP-42: a log tab closed while its search field has focus frees that field too. The
// window keeps the focused text input registered (gpui-component's `WindowState`, a strong
// handle) and lets it go only once asked after focus moved on.
#[gpui_kit::test]
async fn closing_a_log_tab_while_searching_leaks_nothing(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let id = open_logs(cx, window, &dock, &core);
    focus_search(cx, window);
    close(cx, window, id);
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
}

// covers UP-42: a log tab whose search had focus when another tab was shown is freed when it
// closes later.
#[gpui_kit::test]
async fn closing_a_log_tab_searched_before_another_tab_leaks_nothing(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let logs = open_logs(cx, window, &dock, &core);
    let view = match dock.read_with(cx, |d, _| d.tab(logs).unwrap().clone()) {
        DockTab::Logs(view) => view.downgrade(),
        _ => panic!("a log tab"),
    };
    let search = focus_search(cx, window);
    let (shell, _fake) = open_shell(cx, window, &dock);
    close(cx, window, logs);
    view.assert_released();
    search.assert_released();
    close(cx, window, shell);
}

/// Moves focus to the active log tab's search field, as ⌘F does, and draws it focused. Returns
/// the field.
fn focus_search(cx: &mut TestAppContext, window: AnyWindowHandle) -> WeakEntity<InputState> {
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("logs::FocusSearch", json!(null), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
    cx.update_window(window, |_, window, cx| {
        let focused = window
            .focused_input(cx)
            .expect("the search field has focus");
        focused.as_input().expect("a text field").downgrade()
    })
    .unwrap()
}

// covers UP-42: a dock that showed tabs of both kinds, switched between them and closed them
// all holds on to nothing, and hides.
#[gpui_kit::test]
async fn the_dock_leaks_nothing_once_its_tabs_close(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let snapshot = cx.update(|cx| cx.leak_detector_snapshot());
    let logs = open_logs(cx, window, &dock, &core);
    let (shell, _fake) = open_shell(cx, window, &dock);
    let titles = dock.read_with(cx, |d, cx| {
        d.tab_ids()
            .into_iter()
            .map(|id| d.tab(id).unwrap().item(cx).tab_title().to_string())
            .collect::<Vec<_>>()
    });
    assert_eq!(titles, ["web-1 · app", "demo/web-1 · app"]);
    for action in ["dock::PrevTab", "dock::NextTab"] {
        cx.update_window(window, |_, window, cx| {
            registry::dispatch(action, json!(null), window, cx)
        })
        .unwrap()
        .unwrap();
        draw(cx, window);
    }
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("dock::ActivateTab", json!({ "tab": shell }), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
    close(cx, window, shell);
    draw(cx, window);
    close(cx, window, logs);
    cx.update(|cx| cx.assert_no_new_leaks(&snapshot));
    assert!(!dock.read_with(cx, |d, _| d.is_visible()));
}

/// Tab `id`'s accessible label, as drawn.
fn tab_label(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) -> Option<String> {
    cx.update_window(window, |_, window, _| {
        window
            .try_find(("dock-tab", id as usize))
            .and_then(|tab| tab.label().map(str::to_owned))
    })
    .unwrap()
}

fn assert_tab_title(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    dock: &Entity<Dock>,
    id: u64,
    kind: &str,
    title: &str,
) {
    let label = tab_label(cx, window, id).unwrap();
    assert!(
        label.starts_with(&format!("{kind}: {title} on test, ")),
        "{label}"
    );
    let entry = dock.read_with(cx, |dock, cx| dock.list_entry(id, cx).unwrap());
    assert!(
        entry.starts_with(&format!("{kind}: {title} — test · ")),
        "{entry}"
    );
    cx.update_window(window, |_, window, _| {
        assert!(
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|drawn| drawn.text() == title),
            "the tab draws {title:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
async fn colliding_log_tabs_show_their_namespaces_until_one_closes(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let first = open_logs(cx, window, &dock, &core);
    let mut other = log_request();
    let LogSubject::Pod(target) = &mut other.subject else {
        unreachable!()
    };
    target.namespace = "staging".into();
    let second = open_logs_for(cx, window, &dock, &core, other);
    assert_tab_title(cx, window, &dock, first, "Logs", "web-1 · app (demo)");
    assert_tab_title(cx, window, &dock, second, "Logs", "web-1 · app (staging)");
    close(cx, window, second);
    assert_tab_title(cx, window, &dock, first, "Logs", "web-1 · app");
}

// covers #269: every session tab draws the object and its qualifiers and names its kind.
#[gpui_kit::test]
async fn session_titles_use_the_same_pattern(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let workload = |pods, container: Option<&str>| LogRequest {
        subject: LogSubject::Workload(WorkloadTarget {
            namespace: "demo".into(),
            pods,
            container: container.map(str::to_owned),
        }),
        ..log_request()
    };
    for (request, title) in [
        (log_request(), "web-1 · app"),
        (
            LogRequest {
                previous: true,
                ..log_request()
            },
            "web-1 · app (previous)",
        ),
        (
            workload(
                PodSet::Workload {
                    kind: WorkloadKind::Deployment,
                    name: "web".into(),
                },
                Some("app"),
            ),
            "Deployment/web · app",
        ),
        (
            workload(PodSet::Selector("app=web".into()), None),
            "-l app=web",
        ),
    ] {
        let id = open_logs_for(cx, window, &dock, &core, request);
        assert_tab_title(cx, window, &dock, id, "Logs", title);
        close(cx, window, id);
    }
    for (container, title) in [
        (Some("app".into()), "demo/web-1 · app"),
        (None, "demo/web-1"),
    ] {
        let (id, _fake) = open_shell_for(
            cx,
            window,
            &dock,
            ShellRequest {
                container,
                ..shell_request()
            },
        );
        assert_tab_title(cx, window, &dock, id, "Shell", title);
        close(cx, window, id);
    }
}

// covers UP-41: another command for the same container is another tab, named apart; two long ones
// that read the same once cut are numbered.
#[gpui_kit::test]
async fn shells_running_other_commands_are_told_apart(cx: &mut TestAppContext) {
    use crate::ui::shell_command::ShellCommand;
    use crate::ui::terminal_model::BoundPod;

    let (window, dock) = open_dock(cx);
    let bound = |uid: &str| BoundPod::new(&shell_request().pod, Some(uid)).unwrap();
    let on = flint_core::SlotBinding {
        generation: 1,
        definition: 1,
    };
    let running = |text: &str| {
        shell_request().running(ShellCommand::parse(text).unwrap(), &bound("uid-1"), on)
    };
    let (default, _f1) = open_shell(cx, window, &dock);
    let (sh, _f2) = open_shell_for(cx, window, &dock, running("sh"));
    let (again, _f) = open_shell_for(cx, window, &dock, running("sh"));
    assert_eq!(again, sh, "the same command shows its tab");
    let long = |middle: &str| format!("python3 /opt/{middle}/run-the-tool.py");
    let (a, _f3) = open_shell_for(cx, window, &dock, running(&long("aaaaaaaaaaaaaaaaaaaa")));
    let (b, _f4) = open_shell_for(cx, window, &dock, running(&long("bbbbbbbbbbbbbbbbbbbb")));
    let labels: Vec<_> = [default, sh, a, b]
        .into_iter()
        .map(|id| tab_label(cx, window, id).unwrap())
        .collect();
    assert!(labels[1].contains("· app · sh"), "{labels:?}");
    let apart: std::collections::HashSet<_> = labels.iter().collect();
    assert_eq!(apart.len(), 4, "{labels:?}");
    assert!(labels[3].contains("#2"), "{labels:?}");

    // The same command in a pod that took the name since is another tab, numbered apart, and the
    // first pod's live one stays as it is.
    let replaced = shell_request().running(ShellCommand::parse("sh").unwrap(), &bound("uid-2"), on);
    let (new, _f5) = open_shell_for(cx, window, &dock, replaced);
    assert_ne!(new, sh);
    let label = tab_label(cx, window, new).unwrap();
    assert!(label.contains("#2"), "{label}");
    assert_eq!(tab_label(cx, window, sh).as_ref(), Some(&labels[1]));
}

// covers UP-41, UP-42: a tab names the cluster its session runs on, and so does a shell's
// toolbar, so a shell on one cluster never passes for one on another.
#[gpui_kit::test]
async fn tabs_name_their_cluster(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let logs = open_logs(cx, window, &dock, &core);
    let (shell, _fake) = open_shell(cx, window, &dock);
    let label = tab_label(cx, window, logs).unwrap();
    assert!(label.starts_with("Logs: web-1 · app on test, "), "{label}");
    assert_eq!(
        tab_label(cx, window, shell).as_deref(),
        Some("Shell: demo/web-1 · app on test, live")
    );
    cx.update_window(window, |_, window, _| {
        assert!(
            window
                .try_find(("dock-tab-cluster", shell as usize))
                .is_some()
        );
        assert!(window.try_find("terminal-cluster").is_some());
        // Beside the cluster, the toolbar names the namespace, pod and container.
        assert_eq!(
            window.find("terminal-target").label(),
            Some("Shell in demo/web-1, container app\non test")
        );
    })
    .unwrap();
}

// covers UP-42: a live shell is reused after an edit that keeps its context's definition, and
// not after the context moved and came back to the same server.
#[gpui_kit::test]
async fn a_shell_is_reused_only_for_the_same_definition(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (shell, _fake) = open_shell(cx, window, &dock);
    let key = TabKey::Shell(shell_request_on("test", "web-1"));
    let at = TabCluster::new("test", Some("https://10.0.0.1:6443"));
    let found = |cx: &mut TestAppContext, cluster: &TabCluster| {
        dock.read_with(cx, |d, cx| d.find(&key, cluster, cx))
    };
    assert_eq!(found(cx, &at), Some(shell), "a same-server edit");
    assert_eq!(found(cx, &at.clone().defined_by(7)), None, "moved and back");
}

// covers UP-41: a shell whose context is re-pointed at another API server ends, says why, and
// no longer answers for its container; a context that is gone, or unchanged, leaves it alone.
#[gpui_kit::test]
async fn a_shell_ends_when_its_context_is_re_pointed(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (shell, mut fake) = open_shell(cx, window, &dock);
    let status = |cx: &mut TestAppContext| {
        dock.read_with(cx, |d, cx| d.tab(shell).unwrap().item(cx).tab_status())
    };
    dock.update(cx, |d, cx| d.check_servers(|_| None, cx));
    dock.update(cx, |d, cx| {
        d.check_servers(|_| Some(Some("https://10.0.0.1:6443/".into())), cx)
    });
    draw(cx, window);
    assert_eq!(status(cx), super::dock::TabStatus::Live);
    assert!(!fake.is_closed());

    dock.update(cx, |d, cx| {
        d.check_servers(|_| Some(Some("https://10.0.0.9:6443".into())), cx)
    });
    draw(cx, window);
    fake.pump();
    assert!(fake.is_closed(), "the session ends");
    assert_eq!(status(cx), super::dock::TabStatus::Ended);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("terminal-ended").is_some());
    })
    .unwrap();
    let found = dock.read_with(cx, |d, cx| {
        d.find(
            &TabKey::Shell(shell_request()),
            &TabCluster::new("test", None),
            cx,
        )
    });
    assert_eq!(found, None, "Shell opens a new tab");
}

/// Whether tab `id` lies wholly within the tab strip, as drawn.
fn tab_in_view(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) -> bool {
    cx.update_window(window, |_, window, _| {
        let strip = window.find("dock-tabs").bounds();
        let tab = window.find(("dock-tab", id as usize)).bounds();
        tab.origin.x >= strip.origin.x - px(0.5)
            && tab.origin.x + tab.size.width <= strip.origin.x + strip.size.width + px(0.5)
    })
    .unwrap()
}

fn activate(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) {
    cx.update_window(window, |_, window, cx| {
        registry::dispatch("dock::ActivateTab", json!({ "tab": id }), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
    draw(cx, window);
}

// A Paste button still on screen after the dock moved to another tab pastes nowhere and leaves
// focus on the tab now shown.
#[gpui_kit::test]
async fn a_stale_paste_button_does_nothing(cx: &mut TestAppContext) {
    use gpui_kit::PlatformInput;

    let (window, dock) = open_dock(cx);
    let (first, mut first_fake) = open_shell_in(cx, window, &dock, "web-1");
    let (second, mut second_fake) = open_shell_in(cx, window, &dock, "web-2");
    activate(cx, window, second);
    first_fake.clear_written();
    second_fake.clear_written();
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("pasted".to_owned()));
    let shown = match dock.read_with(cx, |dock, _| dock.tab(first).cloned()) {
        Some(DockTab::Shell(view)) => view,
        _ => panic!("a shell tab"),
    };
    cx.update_window(window, |_, window, cx| {
        use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent};

        window.render_frame(cx);
        let position = window.find("terminal-paste").bounds().center();
        let modifiers = Modifiers::default();
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }),
            cx,
        );
        window.render_frame(cx);
        registry::dispatch("dock::ActivateTab", json!({ "tab": first }), window, cx).unwrap();
        // No frame since: the button drawn is still the second tab's.
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 1,
            }),
            cx,
        );
        assert!(shown.read(cx).holds_focus(window, cx));
    })
    .unwrap();
    draw(cx, window);
    first_fake.pump();
    second_fake.pump();
    assert_eq!(first_fake.written(), b"");
    assert_eq!(second_fake.written(), b"");
}

// covers UP-42: the log tab shown tells its session, so the shared log memory budget trims
// the others first (#254).
#[gpui_kit::test]
async fn the_shown_log_tab_tells_its_session(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (core, _dir) = core();
    let logs = open_logs(cx, window, &dock, &core);
    let log_view = match dock.read_with(cx, |dock, _| dock.tab(logs).cloned()) {
        Some(DockTab::Logs(view)) => view,
        _ => panic!("a log tab"),
    };
    let shown = |cx: &mut TestAppContext| log_view.read_with(cx, |v, _| v.is_shown());
    assert!(shown(cx), "opened and shown");
    // A shell tab in front: the log tab is not shown any more.
    let (shell, _fake) = open_shell_in(cx, window, &dock, "web-2");
    draw(cx, window);
    assert!(!shown(cx));
    activate(cx, window, logs);
    assert!(shown(cx));
    // Hiding the dock: nothing is shown, though the dock is not drawn any more.
    let toggle = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            registry::dispatch("dock::ToggleDock", serde_json::Value::Null, window, cx)
        })
        .unwrap()
        .unwrap();
    };
    toggle(cx);
    assert!(!shown(cx));
    toggle(cx);
    assert!(shown(cx));
    // Closing the shell leaves the log tab shown.
    close(cx, window, shell);
    assert!(shown(cx));
}

// covers UP-42: with more tabs than fit, the strip scrolls so a tab just opened or shown is in
// view, and the tab list names every tab (title, cluster, status) and shows the one picked.
#[gpui_kit::test]
async fn the_active_tab_stays_in_view(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=8 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        draw(cx, window);
        tabs.push(id);
        fakes.push(fake);
    }
    let last = *tabs.last().unwrap();
    assert!(tab_in_view(cx, window, last), "the tab just opened");
    assert!(!tab_in_view(cx, window, tabs[0]), "more tabs than fit");
    activate(cx, window, tabs[0]);
    assert!(tab_in_view(cx, window, tabs[0]));
    assert!(!tab_in_view(cx, window, last));
    activate(cx, window, last);
    assert!(tab_in_view(cx, window, last));

    // The tab list, from its button at the strip's end.
    cx.update_window(window, |_, window, cx| window.click("dock-tab-list", cx))
        .unwrap();
    draw(cx, window);
    let entries = cx
        .update_window(window, |_, window, _| {
            let mut menu = window.within("popup-menu");
            let mut entries = Vec::new();
            for ix in 0usize.. {
                if menu.try_find(ix).is_none() {
                    break;
                }
                // Its text names the entry: an entry with a tag's swatch has no label.
                let text = menu.within(ix).find(super::menu_fit::MENU_NOTE);
                entries.push(text.value().unwrap_or_default().to_owned());
            }
            entries
        })
        .unwrap();
    assert_eq!(entries.len(), 8, "{entries:?}");
    assert_eq!(entries[0], "Shell: demo/web-1 · app — test · live");
    cx.update_window(window, |_, window, cx| {
        window.within("popup-menu").click(0usize, cx)
    })
    .unwrap();
    draw(cx, window);
    draw(cx, window);
    assert_eq!(dock.read_with(cx, |d, _| d.active_id()), Some(tabs[0]));
    assert!(tab_in_view(cx, window, tabs[0]));
}

/// Opens 17 shells in a 700x420 window, with the tab list open on tab `active` of them.
fn open_long_tab_list(
    cx: &mut TestAppContext,
    active: usize,
) -> (AnyWindowHandle, Entity<Dock>, Vec<FakeExec>) {
    let (window, dock) = open_dock(cx);
    // Shorter than the 17 rows at the app's 15 px text.
    cx.simulate_window_resize(window, size(px(700.), px(380.)));
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=17 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        tabs.push(id);
        fakes.push(fake);
    }
    activate(cx, window, tabs[active]);
    // By its action: a click would leave the pointer over a row, highlighting it.
    dispatch(cx, window, "dock::ShowTabList");
    draw(cx, window);
    draw(cx, window);
    (window, dock, fakes)
}

/// Whether row `ix` of the open menu lies wholly inside the menu, and the menu inside the window.
fn row_in_view(cx: &mut TestAppContext, window: AnyWindowHandle, ix: usize) -> bool {
    cx.update_window(window, |_, window, _| {
        let menu = window.find("popup-menu").bounds();
        let viewport = window.viewport_size();
        assert!(menu.top() >= px(0.), "{menu:?}");
        assert!(menu.bottom() <= viewport.height, "{menu:?}");
        let row = window.within("popup-menu").find(ix).bounds();
        row.top() >= menu.top() - px(0.5) && row.bottom() <= menu.bottom() + px(0.5)
    })
    .unwrap()
}

// covers UP-42: a tab list taller than the window is capped to it, and the highlight stays in
// view all the way down, and when it wraps back to the top (#419).
#[gpui_kit::test]
async fn the_tab_list_keeps_the_highlight_in_view(cx: &mut TestAppContext) {
    let (window, _dock, _fakes) = open_long_tab_list(cx, 0);
    assert!(row_in_view(cx, window, 0));
    assert!(!row_in_view(cx, window, 16), "more rows than fit");
    for ix in 0..17 {
        cx.simulate_keystrokes(window, "down");
        draw(cx, window);
        assert!(row_in_view(cx, window, ix), "row {ix}");
    }
    cx.simulate_keystrokes(window, "down");
    draw(cx, window);
    assert!(row_in_view(cx, window, 0), "wrapped to the first row");
}

// covers UP-42: the tab list opens with the active tab in view, even the last of many (#419).
#[gpui_kit::test]
async fn the_tab_list_opens_on_the_active_tab(cx: &mut TestAppContext) {
    let (window, _dock, _fakes) = open_long_tab_list(cx, 16);
    assert!(row_in_view(cx, window, 16));
}

// covers UP-42: the tab list's height was worked out for the window it opened in, so it closes
// when that window gets shorter (#419).
#[gpui_kit::test]
async fn the_tab_list_closes_when_the_window_shrinks(cx: &mut TestAppContext) {
    let (window, dock, _fakes) = open_long_tab_list(cx, 0);
    assert!(dock.read_with(cx, |d, _| d.tab_menu_for_tests().is_some()));
    cx.simulate_window_resize(window, size(px(700.), px(300.)));
    draw(cx, window);
    assert!(dock.read_with(cx, |d, _| d.tab_menu_for_tests().is_none()));
}

// covers UP-42: an empty dock shows no tab strip, only how to open logs or a shell.
#[gpui_kit::test]
async fn an_empty_dock_says_how_to_open_a_tab(cx: &mut TestAppContext) {
    let (window, _dock) = open_dock(cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("dock-empty").is_some());
        assert!(window.try_find("dock-tabs").is_none(), "no empty tab strip");
        assert!(
            window.try_find("dock-hide").is_some(),
            "it can still be hidden"
        );
        let texts: Vec<String> = gpui_kit::base::test_support::texts(window)
            .into_iter()
            .map(|t| t.text().to_owned())
            .collect();
        assert!(
            texts.iter().any(|t| t == "No logs or shells open."),
            "{texts:?}"
        );
    })
    .unwrap();
}

/// Records the dock's restart requests.
fn record_restarts(
    cx: &mut TestAppContext,
    dock: &Entity<Dock>,
) -> (
    std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
    gpui_kit::Subscription,
) {
    let seen: std::rc::Rc<std::cell::RefCell<Vec<u64>>> = Default::default();
    let record = seen.clone();
    let subscription = cx.update(|cx| {
        cx.subscribe(dock, move |_, event: &super::dock::DockEvent, _| {
            if let super::dock::DockEvent::Restart(id) = event {
                record.borrow_mut().push(*id);
            }
        })
    });
    (seen, subscription)
}

fn dispatch(cx: &mut TestAppContext, window: AnyWindowHandle, name: &str) {
    cx.update_window(window, |_, window, cx| {
        registry::dispatch(name, json!(null), window, cx)
    })
    .unwrap()
    .unwrap();
    draw(cx, window);
}

// covers UP-45: a workload tab whose stream failed says so on the tab and in the tab list, also
// while another tab is shown, and stops saying it once the stream is read again.
#[gpui_kit::test]
async fn a_tab_says_which_streams_it_does_not_read(cx: &mut TestAppContext) {
    use flint_core::{LineSource, LogSnapshot, LogState, PodSetStatus, StreamStatus};
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let request = LogRequest {
        subject: LogSubject::Workload(WorkloadTarget {
            namespace: "demo".into(),
            pods: PodSet::Workload {
                kind: WorkloadKind::Deployment,
                name: "web".into(),
            },
            container: None,
        }),
        ..log_request()
    };
    let id = open_logs_for(cx, window, &dock, &core, request);
    let Some(DockTab::Logs(view)) = dock.read_with(cx, |d, _| d.tab(id).cloned()) else {
        panic!("a log tab");
    };
    let failed = LogState::Ended {
        error: Some("no".into()),
        hop: Default::default(),
        pod_deleted: false,
    };
    let read = |cx: &mut TestAppContext, states: [LogState; 3]| {
        let streams = states.into_iter().enumerate().map(|(n, state)| {
            StreamStatus::new(
                std::sync::Arc::new(LineSource::new(&format!("web-{n}"), "app")),
                format!("uid-{n}"),
                state,
            )
        });
        let pods = PodSetStatus {
            pods: 3,
            streams: streams.collect(),
            ..Default::default()
        };
        view.update(cx, |v, cx| {
            v.stop_streaming();
            let snapshot = LogSnapshot {
                state: LogState::Streaming,
                pods: Some(std::sync::Arc::new(pods)),
                ..(**v.snapshot()).clone()
            };
            v.set_snapshot(std::sync::Arc::new(snapshot), cx);
        });
        draw(cx, window);
        let entry = dock.read_with(cx, |d, cx| d.list_entry(id, cx).unwrap());
        (tab_label(cx, window, id).unwrap(), entry)
    };
    open_shell(cx, window, &dock);

    let live = LogState::Streaming;
    let (label, entry) = read(cx, [live.clone(), live.clone(), failed.clone()]);
    assert!(
        label.ends_with("on test, Streaming, 1 stream failed"),
        "{label}"
    );
    assert!(entry.ends_with("Streaming, 1 stream failed"), "{entry}");
    // The count alone changes: the tab is drawn again.
    let (label, _) = read(cx, [live.clone(), failed.clone(), failed]);
    assert!(label.ends_with(", 2 streams failed"), "{label}");
    let (label, entry) = read(cx, [live.clone(), live.clone(), live]);
    assert!(label.ends_with("on test, Streaming"), "{label}");
    assert!(entry.ends_with("Streaming"), "{entry}");
}

// covers UP-42, UP-45: a failed log tab no longer answers for its request (opening the logs
// again opens a fresh tab), offers Reconnect, and Reconnect starts the stream again in a new
// tab beside it, which is shown; the failed tab keeps its lines until it is closed.
#[gpui_kit::test]
async fn a_failed_log_tab_reconnects_beside_itself(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let (restarts, _subscription) = record_restarts(cx, &dock);
    let id = open_logs(cx, window, &dock, &core);
    let status = |cx: &mut TestAppContext| {
        dock.read_with(cx, |d, cx| d.tab(id).unwrap().item(cx).tab_status())
    };
    cx.wait_for(window, super::support_tests::WAIT, |_, cx| {
        dock.read(cx).tab(id).unwrap().item(cx).tab_status() == super::dock::TabStatus::Failed
    })
    .await;
    draw(cx, window);
    let found = dock.read_with(cx, |d, cx| {
        d.find(
            &TabKey::Logs(log_request()),
            &TabCluster::new("test", None),
            cx,
        )
    });
    assert_eq!(found, None, "Logs opens a fresh tab");
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("log-reconnect").is_some());
    })
    .unwrap();

    dispatch(cx, window, "dock::ReconnectLogs");
    assert_eq!(*restarts.borrow(), [id]);
    let old = match dock.read_with(cx, |d, _| d.tab(id).cloned()).unwrap() {
        DockTab::Logs(view) => view.downgrade(),
        _ => panic!("a log tab"),
    };
    let (other, _) = open_shell_in(cx, window, &dock, "web-9");
    activate(cx, window, id);
    let core2 = core.clone();
    let new = cx
        .update_window(window, |_, window, cx| {
            dock.update(cx, |dock, cx| {
                dock.open_beside(
                    id,
                    TabCluster::new("test", None),
                    |window, cx| {
                        DockTab::Logs(cx.new(|cx| LogView::new(core2, log_request(), window, cx)))
                    },
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .unwrap();
    draw(cx, window);
    assert_eq!(
        dock.read_with(cx, |d, _| d.tab_ids()),
        [id, new, other],
        "right after the ended tab"
    );
    assert_eq!(dock.read_with(cx, |d, _| d.active_id()), Some(new));
    assert!(old.upgrade().is_some(), "the ended tab keeps its output");
    assert_eq!(status(cx), super::dock::TabStatus::Failed);
    // The copy is numbered, so the two tabs of one request can be told apart.
    let entry =
        |cx: &mut TestAppContext, id| dock.read_with(cx, |d, cx| d.list_entry(id, cx).unwrap());
    let first = entry(cx, id);
    assert!(first.starts_with("Logs: web-1 · app — "), "{first}");
    assert_tab_title(cx, window, &dock, new, "Logs", "web-1 · app #2");
}

// covers UP-45: a deleted pod's ended log tab offers no Reconnect, by key, palette or button:
// there is nothing to reconnect to.
#[gpui_kit::test]
async fn a_deleted_pods_log_tab_does_not_reconnect(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let (restarts, _subscription) = record_restarts(cx, &dock);
    let id = open_logs(cx, window, &dock, &core);
    let DockTab::Logs(view) = dock.read_with(cx, |d, _| d.tab(id).cloned()).unwrap() else {
        panic!("a log tab")
    };
    view.update(cx, |view, cx| {
        view.stop_streaming();
        let snapshot = flint_core::LogSnapshot {
            state: flint_core::LogState::Ended {
                hop: Default::default(),
                error: None,
                pod_deleted: true,
            },
            ..(**view.snapshot()).clone()
        };
        view.set_snapshot(std::sync::Arc::new(snapshot), cx);
    });
    draw(cx, window);
    assert_eq!(dock.read_with(cx, |d, cx| d.restartable(true, cx)), None);
    cx.update_window(window, |_, window, cx| {
        let _ = registry::dispatch("dock::ReconnectLogs", json!(null), window, cx);
        assert!(window.try_find("log-reconnect").is_none());
    })
    .unwrap();
    draw(cx, window);
    assert!(restarts.borrow().is_empty());
}

// covers UP-41: an exited shell offers Restart Shell, which asks for a new session in the same
// tab; a running one does not.
#[gpui_kit::test]
async fn an_exited_shell_asks_to_restart(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (restarts, _subscription) = record_restarts(cx, &dock);
    let (id, mut fake) = open_shell(cx, window, &dock);
    let restartable = |cx: &mut TestAppContext| {
        dock.read_with(cx, |d, cx| {
            (d.restartable(false, cx), d.restartable(true, cx))
        })
    };
    assert_eq!(restartable(cx), (None, None), "it runs");
    fake.set_state(ExecState::Exited { code: Some(0) });
    draw(cx, window);
    assert_eq!(restartable(cx), (Some(id), None));
    dispatch(cx, window, "dock::RestartShell");
    assert_eq!(*restarts.borrow(), [id]);
    // Its key from the tab does the same (Cmd-R; Ctrl-Shift-R on Linux, where Ctrl-R is the
    // shell's).
    cx.update_window(window, |_, window, cx| {
        window.press(registry::RESTART_SHELL[0], cx)
    })
    .unwrap();
    draw(cx, window);
    assert_eq!(*restarts.borrow(), [id, id]);

    let request = shell_request();
    let (session, _fake) = FakeExec::open(request.exec_request(TerminalSize::default()));
    let copy = cx
        .update_window(window, |_, window, cx| {
            dock.update(cx, |dock, cx| {
                dock.open_beside(
                    id,
                    TabCluster::new("test", None),
                    |window, cx| {
                        DockTab::Shell(cx.new(|cx| TerminalView::new(session, request, window, cx)))
                    },
                    window,
                    cx,
                )
            })
        })
        .unwrap();
    draw(cx, window);
    assert_tab_title(
        cx,
        window,
        &dock,
        copy.unwrap(),
        "Shell",
        "demo/web-1 · app #2",
    );
}

// covers UP-42: a shell opened again from the pod list while its ended tab stays open is
// numbered, so two ended tabs never show the same title; closing the highest copy frees its
// number for the next one.
#[gpui_kit::test]
async fn reopened_tabs_are_numbered_and_never_share_a_title(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (first, mut fake1) = open_shell_in(cx, window, &dock, "web-1");
    fake1.set_state(ExecState::Exited { code: Some(0) });
    draw(cx, window);
    let (second, mut fake2) = open_shell_in(cx, window, &dock, "web-1");
    fake2.set_state(ExecState::Exited { code: Some(0) });
    draw(cx, window);
    let (third, _fake3) = open_shell_in(cx, window, &dock, "web-1");
    assert!(
        first != second && second != third,
        "each reopening is a tab"
    );
    let titles = |cx: &mut TestAppContext| -> Vec<String> {
        dock.read_with(cx, |d, cx| {
            [first, second, third]
                .iter()
                .filter_map(|id| d.full_title(*id, cx))
                .collect()
        })
    };
    let all = titles(cx);
    assert!(all[0].starts_with("Shell: demo/web-1 · app on"), "{all:?}");
    assert!(
        all[1].starts_with("Shell: demo/web-1 · app #2 on"),
        "{all:?}"
    );
    assert!(
        all[2].starts_with("Shell: demo/web-1 · app #3 on"),
        "{all:?}"
    );
    // Closing #3 frees its number: the next copy is #3 again.
    close(cx, window, third);
    let (fourth, _fake4) = open_shell_in(cx, window, &dock, "web-1");
    let title = dock.read_with(cx, |d, cx| d.full_title(fourth, cx).unwrap());
    assert!(
        title.starts_with("Shell: demo/web-1 · app #3 on"),
        "{title}"
    );
}

const PROD: &str = "arn:aws:eks:eu-west-1:111111111111:cluster/main";
const STAGING: &str = "arn:aws:eks:eu-west-1:222222222222:cluster/main";

/// Shell tab `id`'s toolbar chip: its label, tooltip, and whether it is marked re-pointed.
fn shell_chip(dock: &Entity<Dock>, id: u64, cx: &mut TestAppContext) -> (String, String, bool) {
    dock.read_with(cx, |d, cx| match d.tab(id).unwrap() {
        DockTab::Shell(view) => {
            let chip = view.read(cx).chip();
            (chip.label.to_string(), chip.tooltip.to_string(), chip.stale)
        }
        _ => panic!("a shell"),
    })
}

// covers UP-41, UP-42: two contexts whose cluster names read alike (one EKS cluster name in
// two accounts) get different chips, on the tabs and in the shell's toolbar, whose tooltip
// names the full context and server; a re-pointed context's chips are marked alike.
#[gpui_kit::test]
async fn alike_clusters_get_different_chips(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (prod, _prod_fake) = open_shell_on(cx, window, &dock, PROD, "web-1");
    let (staging, _staging_fake) = open_shell_on(cx, window, &dock, STAGING, "web-1");
    dock.update(cx, |d, cx| {
        d.set_contexts(vec![PROD.to_owned(), STAGING.to_owned()], cx)
    });
    draw(cx, window);
    let (prod_chip, tooltip, _) = shell_chip(&dock, prod, cx);
    assert_eq!(prod_chip, "main · 111111111111");
    assert_eq!(shell_chip(&dock, staging, cx).0, "main · 222222222222");
    assert_eq!(
        tooltip,
        format!("Context {PROD}\nAPI server https://10.0.0.1:6443")
    );
    let tab_chip = |cx: &mut TestAppContext, id: u64| {
        dock.read_with(cx, |d, cx| d.list_entry(id, cx).unwrap())
    };
    assert_eq!(
        tab_chip(cx, staging),
        "Shell: demo/web-1 · app — main · 222222222222 · live"
    );

    // Re-pointing staging marks its tab and its toolbar chip alike; prod's stay as they were.
    dock.update(cx, |d, cx| {
        d.check_servers(
            |context| {
                Some(Some(
                    if context == STAGING {
                        "https://10.9.9.9"
                    } else {
                        "https://10.0.0.1:6443"
                    }
                    .to_owned(),
                ))
            },
            cx,
        )
    });
    draw(cx, window);
    assert!(shell_chip(&dock, staging, cx).2);
    assert!(dock.read_with(cx, |d, _| d.is_repointed(staging)));
    assert!(!shell_chip(&dock, prod, cx).2);
    assert!(!dock.read_with(cx, |d, _| d.is_repointed(prod)));
}

// covers UP-42: a long context and a long title stay short enough that about two and a half
// tabs fit in a dock 860 points wide (345 points on macOS; the bound leaves room for other
// fonts).
#[gpui_kit::test]
async fn a_long_context_and_title_keep_the_tab_narrow(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let context = "gke_acme-platform-production-eu_europe-west1-b_payments-core-cluster";
    let (id, _fake) = open_shell_on(
        cx,
        window,
        &dock,
        context,
        "checkout-api-7d9f8b6c5d-x2x9z-with-a-long-suffix",
    );
    draw(cx, window);
    let width = cx
        .update_window(window, |_, window, _| {
            f32::from(window.find(("dock-tab", id as usize)).bounds().size.width)
        })
        .unwrap();
    assert!(width <= 360., "a tab is {width} wide");
    assert_eq!(shell_chip(&dock, id, cx).0, "payment…-cluster");
}

// covers UP-42: the active tab stays in view when the strip narrows (the window or a pane was
// resized), and when a tab before it closes.
#[gpui_kit::test]
async fn the_active_tab_stays_in_view_through_resizes_and_closes(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=8 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        tabs.push(id);
        fakes.push(fake);
    }
    draw(cx, window);
    let last = *tabs.last().unwrap();
    assert!(tab_in_view(cx, window, last));
    // Nothing left to redraw the window (the shells' bell flashes are over).
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    // The resize draws one frame at the new size; the dock asks for the next one itself.
    cx.simulate_window_resize(window, size(px(600.), px(400.)));
    cx.run_until_parked();
    assert!(tab_in_view(cx, window, last), "after the window narrowed");

    // The second tab shown at the strip's left edge; the first one closes.
    activate(cx, window, tabs[1]);
    assert!(tab_in_view(cx, window, tabs[1]));
    close(cx, window, tabs[0]);
    draw(cx, window);
    assert!(
        tab_in_view(cx, window, tabs[1]),
        "after a tab before it closed"
    );
}

// covers UP-42: a tab whose context left kubeconfig keeps a chip unlike every context still
// there, marked as gone, while its shell runs on.
#[gpui_kit::test]
async fn a_removed_contexts_tab_keeps_its_own_chip(cx: &mut TestAppContext) {
    const GONE: &str = "gke_acme-prod_eu_core";
    const KEPT: &str = "gke_acme-dev_eu_core";
    let (window, dock) = open_dock(cx);
    dock.update(cx, |d, cx| {
        d.set_contexts(vec![GONE.into(), KEPT.into()], cx)
    });
    let (gone, gone_fake) = open_shell_on(cx, window, &dock, GONE, "web-1");
    let (kept, _kept_fake) = open_shell_on(cx, window, &dock, KEPT, "web-1");
    // The context is removed from kubeconfig; its shell keeps running.
    dock.update(cx, |d, cx| d.set_contexts(vec![KEPT.into()], cx));
    draw(cx, window);
    let (gone_label, gone_tooltip, gone_marked) = shell_chip(&dock, gone, cx);
    let (kept_label, _, kept_marked) = shell_chip(&dock, kept, cx);
    assert_ne!(gone_label, kept_label);
    assert!(gone_marked && !kept_marked);
    assert!(
        gone_tooltip.ends_with("no longer in kubeconfig."),
        "{gone_tooltip}"
    );
    assert!(
        dock.read_with(cx, |d, cx| d.list_entry(gone, cx).unwrap())
            .contains(&gone_label)
    );
    drop(gone_fake);

    // A tab opened on a context no chip covers yet is labelled with the others too.
    let (late, _late_fake) = open_shell_on(cx, window, &dock, "gke_acme-qa_eu_core", "web-1");
    draw(cx, window);
    let late_label = shell_chip(&dock, late, cx).0;
    assert_ne!(late_label, kept_label);
    assert_ne!(late_label, shell_chip(&dock, gone, cx).0);
}

// covers UP-42: chips that grow on a kubeconfig reload (a context that now reads like another)
// do not push the active tab out of view.
#[gpui_kit::test]
async fn longer_chips_keep_the_active_tab_in_view(cx: &mut TestAppContext) {
    const ONE: &str = "gke_p1_z_core";
    let (window, dock) = open_dock(cx);
    dock.update(cx, |d, cx| d.set_contexts(vec![ONE.into()], cx));
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=8 {
        let (id, fake) = open_shell_on(cx, window, &dock, ONE, &format!("web-{n}"));
        tabs.push(id);
        fakes.push(fake);
    }
    draw(cx, window);
    let last = *tabs.last().unwrap();
    assert!(tab_in_view(cx, window, last));
    dock.update(cx, |d, cx| {
        d.set_contexts(vec![ONE.into(), "gke_p2_z_core".into()], cx)
    });
    draw(cx, window);
    assert_eq!(shell_chip(&dock, last, cx).0, "core · p1");
    assert!(tab_in_view(cx, window, last));
}

// covers #782: an icon-only button has no visible label, so its name is set on it.
#[gpui_kit::test]
async fn the_dock_icon_buttons_report_their_names(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let _logs = open_logs(cx, window, &dock, &core);
    let (_shell, _fake) = open_shell(cx, window, &dock);
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        for label in ["All tabs", "Hide the dock", "Copy the selection"] {
            assert!(
                window.try_find_by_label(label).is_some(),
                "no control is named {label:?}"
            );
        }
    })
    .unwrap();
}

/// Where tab `id` lies against the strip, as drawn: wholly inside, wholly outside, or cut.
fn tab_place(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) -> &'static str {
    cx.update_window(window, |_, window, _| {
        let strip = window.find("dock-tabs").bounds();
        let tab = window.find(("dock-tab", id as usize)).bounds();
        let (left, right) = (tab.origin.x, tab.origin.x + tab.size.width);
        let (from, to) = (strip.origin.x, strip.origin.x + strip.size.width);
        let slack = px(0.5);
        if left >= from - slack && right <= to + slack {
            "in"
        } else if right <= from + slack || left >= to - slack {
            "out"
        } else {
            "cut"
        }
    })
    .unwrap()
}

// covers #270: the tab strip never shows half a tab: each tab is wholly in view or wholly out,
// however the window is sized and wherever the strip is scrolled to.
#[gpui_kit::test]
async fn the_tab_strip_never_shows_half_a_tab(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=9 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        draw(cx, window);
        tabs.push(id);
        fakes.push(fake);
    }
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    let check = |cx: &mut TestAppContext, what: &str| {
        draw(cx, window);
        draw(cx, window);
        for &id in &tabs {
            assert_ne!(tab_place(cx, window, id), "cut", "{what}: tab {id}");
        }
    };
    check(cx, "after opening");
    for width in [900., 760., 640., 1100.] {
        cx.simulate_window_resize(window, size(px(width), px(400.)));
        check(cx, &format!("at {width} wide"));
    }
    // Scrolling the strip moves it a whole tab at a time.
    cx.simulate_window_resize(window, size(px(700.), px(400.)));
    check(cx, "narrow");
    for step in [200., -100., 1000., -2000.] {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "dock-tabs",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(-step), px(0.))),
                cx,
            )
        })
        .unwrap();
        check(cx, &format!("scrolled by {step}"));
        if step == 200. {
            assert!(dock.read_with(cx, |d, _| d.strip_fit().first) > 0, "moved");
        }
    }
    let fit = dock.read_with(cx, |d, _| d.strip_fit());
    assert_eq!(fit.first, 0, "scrolled back to the start");
}

// covers #1341: each chevron reveals one more tab on its side of the strip.
#[gpui_kit::test]
async fn strip_chevrons_scroll_one_tab_at_a_time(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=9 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        tabs.push(id);
        fakes.push(fake);
    }
    draw(cx, window);
    draw(cx, window);
    let fit = dock.read_with(cx, |d, _| d.strip_fit());
    assert!(fit.hidden_before() > 0);
    let previous = tabs[fit.first - 1];
    assert_eq!(tab_place(cx, window, previous), "out");

    cx.update_window(window, |_, window, cx| window.click("dock-tabs-left", cx))
        .unwrap();
    draw(cx, window);
    draw(cx, window);
    let left = dock.read_with(cx, |d, _| d.strip_fit());
    assert_eq!(left.first, fit.first - 1);
    assert_eq!(tab_place(cx, window, previous), "in");
    assert!(left.hidden_after() > 0);
    let next = tabs[left.first + left.shown];
    assert_eq!(tab_place(cx, window, next), "out");

    cx.update_window(window, |_, window, cx| window.click("dock-tabs-right", cx))
        .unwrap();
    draw(cx, window);
    draw(cx, window);
    assert_eq!(dock.read_with(cx, |d, _| d.strip_fit().first), fit.first);
    assert_eq!(tab_place(cx, window, next), "in");
}

// covers #270: tabs out of the strip are counted in a button beside it, which lists every tab;
// with every tab in view there is no count.
#[gpui_kit::test]
async fn hidden_tabs_are_counted_and_reachable(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (first, _fake) = open_shell_in(cx, window, &dock, "web-1");
    draw(cx, window);
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("dock-tabs-hidden").is_none(), "all fit");
    })
    .unwrap();
    let mut tabs = vec![first];
    let mut fakes = Vec::new();
    for n in 2..=9 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        tabs.push(id);
        fakes.push(fake);
    }
    draw(cx, window);
    draw(cx, window);
    let mut hidden = 0;
    for &id in &tabs {
        if tab_place(cx, window, id) == "out" {
            hidden += 1;
        }
    }
    assert!(hidden > 0, "more tabs than fit");
    let fit = dock.read_with(cx, |d, _| d.strip_fit());
    assert_eq!(fit.hidden(), hidden);
    let label = cx
        .update_window(window, |_, window, _| {
            window.find("dock-tabs-hidden").label().map(str::to_owned)
        })
        .unwrap();
    assert_eq!(
        label.as_deref(),
        Some(format!("{hidden} hidden tabs").as_str())
    );
    // The count opens the tab list, and a tab picked there is brought into view.
    cx.update_window(window, |_, window, cx| window.click("dock-tabs-hidden", cx))
        .unwrap();
    draw(cx, window);
    let rows = cx
        .update_window(window, |_, window, _| {
            let menu = window.within("popup-menu");
            (0usize..).map_while(|ix| menu.try_find(ix)).count()
        })
        .unwrap();
    assert_eq!(rows, tabs.len());
    cx.update_window(window, |_, window, cx| {
        window.within("popup-menu").click(0usize, cx)
    })
    .unwrap();
    draw(cx, window);
    draw(cx, window);
    assert_eq!(tab_place(cx, window, first), "in");
}

/// The clipboard holds `said` in full, under one line naming `what` failed, where and when.
fn assert_copied(cx: &mut TestAppContext, what: &str, said: &str) {
    let copied = cx.read_from_clipboard().and_then(|i| i.text()).unwrap();
    let (lead, error) = copied.split_once('\n').expect("a line above the error");
    let named = format!("{what} pod web-1, container app, in namespace demo on test, ");
    assert!(lead.starts_with(&named) && lead.ends_with(" UTC"), "{lead}");
    assert_eq!(error, said);
}

// covers UP-41: a shell that must fail the same way again is not restarted, by its key or its
// action; one whose connection broke is.
#[gpui_kit::test]
async fn a_shell_that_must_fail_again_does_not_restart(cx: &mut TestAppContext) {
    use flint_core::ExecFailureKind as Kind;
    let (window, dock) = open_dock(cx);
    let (restarts, _subscription) = record_restarts(cx, &dock);
    let (id, mut fake) = open_shell(cx, window, &dock);
    for (kind, said, restarts_again) in [
        (Kind::Server, "pods \"web-1\" is forbidden: no", false),
        (Kind::MissingShell, "no sh", false),
        (Kind::Connection, "reset", true),
    ] {
        fake.set_state(ExecState::Failed(flint_core::ExecFailure::new(kind, said)));
        draw(cx, window);
        restarts.borrow_mut().clear();
        assert_eq!(
            dock.read_with(cx, |d, cx| d.restartable(false, cx)),
            restarts_again.then_some(id),
            "{kind:?}"
        );
        dispatch(cx, window, "dock::RestartShell");
        cx.update_window(window, |_, window, cx| {
            window.press(registry::RESTART_SHELL[0], cx)
        })
        .unwrap();
        draw(cx, window);
        assert_eq!(restarts.borrow().len(), if restarts_again { 2 } else { 0 });
    }
}

// covers UP-42: a tab's accessible label and its row in the tab list say how its shell ended, and
// change with it while the dot stays the same.
#[gpui_kit::test]
async fn a_tab_says_how_its_shell_ended(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (id, mut fake) = open_shell(cx, window, &dock);
    let failed = |kind, said: &str| ExecState::Failed(flint_core::ExecFailure::new(kind, said));
    for (state, said) in [
        (ExecState::Connecting, "starting"),
        (ExecState::Exited { code: Some(3) }, "exited, code 3"),
        (
            failed(flint_core::ExecFailureKind::Connection, "reset"),
            "connection broke",
        ),
        (
            failed(flint_core::ExecFailureKind::MissingShell, "no sh"),
            "no shell in image",
        ),
    ] {
        fake.set_state(state);
        draw(cx, window);
        assert_eq!(
            tab_label(cx, window, id),
            Some(format!("Shell: demo/web-1 · app on test, {said}"))
        );
        let entry = dock.read_with(cx, |d, cx| d.list_entry(id, cx)).unwrap();
        assert!(entry.ends_with(&format!(" · {said}")), "{entry}");
    }
}

// covers #271: a failed shell offers Copy error, which copies what the core said in full.
#[gpui_kit::test]
async fn a_failed_shell_copies_its_error(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (id, mut fake) = open_shell(cx, window, &dock);
    assert_eq!(dock.read_with(cx, |d, cx| d.shown_error(cx)), None);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("terminal-copy-error").is_none(), "it runs");
    })
    .unwrap();
    let said = "Forbidden: pods \"web-1\" is forbidden: User \"viewer\" cannot create resource \
                \"pods/exec\" in the namespace \"demo\"";
    fake.set_state(ExecState::Failed(flint_core::ExecFailure::new(
        flint_core::ExecFailureKind::Server,
        said,
    )));
    draw(cx, window);
    draw(cx, window);
    assert_eq!(dock.read_with(cx, |d, _| d.active_id()), Some(id));
    assert_eq!(
        dock.read_with(cx, |d, cx| d.shown_error(cx)).as_deref(),
        Some(said)
    );
    cx.update_window(window, |_, window, cx| {
        window.click("terminal-copy-error", cx)
    })
    .unwrap();
    draw(cx, window);
    assert_copied(cx, "Shell in", said);
    // A permission refusal fails the same way again: Copy error stays, Restart shell goes.
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("terminal-restart").is_none());
    })
    .unwrap();
}

// covers #271: a shell that failed on its connection or the upgrade copies its error too, with
// credentials in the text hidden, in what is copied and in what the tab shows.
#[gpui_kit::test]
async fn a_failed_shells_copy_hides_credentials(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let (_id, mut fake) = open_shell(cx, window, &dock);
    for (kind, said) in [
        (
            flint_core::ExecFailureKind::Connection,
            "the exec connection broke: reset by https://10.0.0.1:6443/x?token=s3cr3tvalue99&a=1 \
             Authorization: Bearer abcdefghijklmnop0123",
        ),
        (
            flint_core::ExecFailureKind::Upgrade,
            "failed to switch protocol: 400 Bad Request at https://p.example/x?access_token=\
             s3cr3tvalue99 Bearer abcdefghijklmnop0123",
        ),
    ] {
        fake.set_state(ExecState::Failed(flint_core::ExecFailure::new(kind, said)));
        draw(cx, window);
        draw(cx, window);
        let shown = dock.read_with(cx, |d, cx| d.shown_error(cx)).unwrap();
        assert!(!shown.contains("s3cr3tvalue99"), "{shown}");
        assert!(!shown.contains("abcdefghijklmnop0123"), "{shown}");
        assert!(shown.contains("https://"), "{shown}");
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("terminal-ended-detail").is_none());
            window.click("terminal-toggle-details", cx);
        })
        .unwrap();
        draw(cx, window);
        cx.update_window(window, |_, window, _| {
            // Details drop the core's own lead-in the headline already says.
            let said = shown
                .strip_prefix("the exec connection broke:")
                .map_or(shown.as_str(), str::trim);
            let detail = format!("Details: {said}");
            assert!(
                gpui_kit::base::test_support::texts(window)
                    .iter()
                    .any(|t| t.text() == detail)
            );
        })
        .unwrap();
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("other".into()));
        cx.update_window(window, |_, window, cx| {
            window.click("terminal-copy-error", cx)
        })
        .unwrap();
        draw(cx, window);
        let copied = cx.read_from_clipboard().and_then(|i| i.text()).unwrap();
        assert_copied(cx, "Shell in", &shown);
        assert!(!copied.contains("s3cr3tvalue99"), "{copied}");
        assert!(!copied.contains("abcdefghijklmnop0123"), "{copied}");
        // Not a permission refusal: starting again can work.
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("terminal-restart").is_some());
        })
        .unwrap();
    }
}

// covers #271: a failed log tab offers Copy error, which copies the error as it ended with,
// in the empty tab and over lines it read; an ended tab with no error offers none.
#[gpui_kit::test]
async fn a_failed_log_tab_copies_its_error(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let id = open_logs(cx, window, &dock, &core);
    let DockTab::Logs(view) = dock.read_with(cx, |d, _| d.tab(id).cloned()).unwrap() else {
        panic!("a log tab")
    };
    let said = "Forbidden: pods \"web-1\" is forbidden: User \"viewer\" cannot get resource \
                \"pods/log\" in the namespace \"demo\"";
    let end = |error: Option<&str>, cx: &mut TestAppContext| {
        view.update(cx, |view, cx| {
            view.stop_streaming();
            let snapshot = flint_core::LogSnapshot {
                state: flint_core::LogState::Ended {
                    hop: Default::default(),
                    error: error.map(str::to_owned),
                    pod_deleted: false,
                },
                ..(**view.snapshot()).clone()
            };
            view.set_snapshot(std::sync::Arc::new(snapshot), cx);
        });
        draw(cx, window);
        draw(cx, window);
    };
    end(None, cx);
    assert_eq!(dock.read_with(cx, |d, cx| d.shown_error(cx)), None);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("log-copy-error").is_none());
    })
    .unwrap();
    end(Some(said), cx);
    cx.update_window(window, |_, window, cx| window.click("log-copy-error", cx))
        .unwrap();
    draw(cx, window);
    assert_copied(cx, "Logs of", said);
    // By its action too, as the palette runs it.
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("other".into()));
    dispatch(cx, window, "dock::CopyTabError");
    assert_copied(cx, "Logs of", said);
    // The details toggle is a palette action too, for a tab that has an error.
    let detail_shown = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            window.try_find("log-ended-detail").is_some()
        })
        .unwrap()
    };
    assert!(!detail_shown(cx));
    dispatch(cx, window, "dock::ToggleTabErrorDetails");
    assert!(detail_shown(cx));
    dispatch(cx, window, "dock::ToggleTabErrorDetails");
    assert!(!detail_shown(cx));
}

// covers #270: a Previous Logs tab still reading counts toward a cluster's badge, which a
// disconnect would cut off, though closing the window over it asks nothing.
#[gpui_kit::test]
async fn the_badge_counts_previous_logs_still_loading(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, dock) = open_dock(cx);
    let request = LogRequest {
        previous: true,
        ..log_request()
    };
    let key = request.clone();
    cx.update_window(window, |_, window, cx| {
        dock.update(cx, |dock, cx| {
            dock.open(
                TabKey::Logs(key.clone()),
                TabCluster::new("test", None),
                |window, cx| {
                    DockTab::Logs(cx.new(|cx| LogView::new(core, request.clone(), window, cx)))
                },
                window,
                cx,
            )
        })
    })
    .unwrap();
    draw(cx, window);
    let id = dock.read_with(cx, |d, _| d.active_id()).unwrap();
    let DockTab::Logs(view) = dock.read_with(cx, |d, _| d.tab(id).cloned()).unwrap() else {
        panic!("a log tab")
    };
    view.update(cx, |view, cx| {
        view.stop_streaming();
        let snapshot = flint_core::LogSnapshot {
            state: flint_core::LogState::Streaming,
            ..(**view.snapshot()).clone()
        };
        view.set_snapshot(std::sync::Arc::new(snapshot), cx);
    });
    let (closing, badge) = dock.read_with(cx, |d, cx| {
        (
            d.live_sessions_on("test", cx),
            d.open_sessions_on("test", cx),
        )
    });
    assert_eq!(closing.logs, 0, "it ends on its own");
    assert_eq!(badge.logs, 1, "a disconnect would cut it off");
}

// covers #270: when the strip moves, the frame that draws the change shows no cut tab: the
// offset changes with the strip's width, not a frame before it.
#[gpui_kit::test]
async fn the_strip_shows_no_cut_tab_on_the_frame_it_moves(cx: &mut TestAppContext) {
    let (window, dock) = open_dock(cx);
    let mut tabs = Vec::new();
    let mut fakes = Vec::new();
    for n in 1..=9 {
        let (id, fake) = open_shell_in(cx, window, &dock, &format!("web-{n}"));
        draw(cx, window);
        tabs.push(id);
        fakes.push(fake);
    }
    draw(cx, window);
    draw(cx, window);
    let one_frame = |cx: &mut TestAppContext, what: &str| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        for &id in &tabs {
            assert_ne!(tab_place(cx, window, id), "cut", "{what}: tab {id}");
        }
        cx.run_until_parked();
    };
    // Narrower and wider: the width of the strip follows the fit one frame late.
    for width in [640., 1100., 700., 900.] {
        cx.simulate_window_resize(window, size(px(width), px(400.)));
        one_frame(cx, &format!("first frame at {width} wide"));
        one_frame(cx, &format!("second frame at {width} wide"));
    }
    // A scroll step moves the first tab shown.
    for step in [200., 1000., -300., -2000.] {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "dock-tabs",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(-step), px(0.))),
                cx,
            )
        })
        .unwrap();
        one_frame(cx, &format!("first frame after scrolling {step}"));
        one_frame(cx, &format!("second frame after scrolling {step}"));
    }
}

// covers #270: a reveal request outlives a layout that measured the tabs before they changed:
// the active tab is in view once the tabs stop changing.
#[gpui_kit::test]
async fn a_reveal_waits_for_the_tabs_to_settle(cx: &mut TestAppContext) {
    const ONE: &str = "gke_p1_z_core";
    let (window, dock) = open_dock(cx);
    dock.update(cx, |d, cx| d.set_contexts(vec![ONE.into()], cx));
    let mut last = 0;
    let mut fakes = Vec::new();
    for n in 1..=10 {
        let (id, fake) = open_shell_on(cx, window, &dock, ONE, &format!("web-{n}"));
        last = id;
        fakes.push(fake);
    }
    draw(cx, window);
    draw(cx, window);
    for contexts in [
        vec![ONE.into(), "gke_p2_z_core".into()],
        vec![ONE.into()],
        vec![ONE.into(), "gke_p3_z_core".into()],
    ] {
        dock.update(cx, |d, cx| d.set_contexts(contexts, cx));
        draw(cx, window);
        draw(cx, window);
        draw(cx, window);
        assert!(tab_in_view(cx, window, last));
    }
}
