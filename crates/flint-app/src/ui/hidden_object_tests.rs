//! No action takes its target from an object another view covers (UP-155): behind Home, Alerts,
//! Settings and a maximized dock, the Resource menu, the palette, the app's own shortcuts and the
//! terminal-style keys leave the selected object alone, and act on it again once it is back.

use flint_core::ObjectDetail;
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::row_actions_tests::{
    app_state, dock_tabs, draw, focus_list, pod_detail, select_row, show_fetched,
};
use crate::ui::support_tests::{TestWorkspace, WAIT, objects, open_workspace, pods};
use crate::ui::{alert_center, app_menus, registry};

/// What can stand over the list and the detail pane.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cover {
    Home,
    Alerts,
    Settings,
    MaximizedDock,
}

const COVERS: [Cover; 4] = [
    Cover::Home,
    Cover::Alerts,
    Cover::Settings,
    Cover::MaximizedDock,
];

/// The actions that take their target from a selected pod.
const POD_ACTIONS: [&str; 8] = [
    "detail::OpenLogs",
    "detail::OpenPreviousLogs",
    "detail::OpenShell",
    "workspace::OpenShellWithCommand",
    "detail::ForwardPort",
    "detail::EditYaml",
    "detail::ShowYaml",
    "workspace::DeleteObject",
];

const DEPLOYMENT_ACTIONS: [&str; 5] = [
    "detail::OpenLogs",
    "detail::EditYaml",
    "workspace::ScaleObject",
    "workspace::RestartObject",
    "workspace::DeleteObject",
];

/// The terminal-style keys that act on the selected object.
const OBJECT_KEYS: [&str; 8] = ["s", "l", "p", "e", "d", "y", "m", "ctrl-d"];

async fn with_terminal_keys(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    std::fs::write(dir.join("settings.toml"), "keymap = \"terminal\"\n").unwrap();
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    super::resource_actions_tests::connect_deletable(cx, &t).await;
    t
}

/// `kind-alpha`'s pods `api` and `web`, with `web` selected, loaded and in front.
async fn web_shown(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = with_terminal_keys(cx, dir).await;
    let rows = pods(&[("demo", "api", 0), ("demo", "web", 1)]);
    t.open_kind(cx, "pods", rows).await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    focus_list(cx, &t);
    draw(cx, &t);
    t
}

fn cover(cx: &mut TestAppContext, t: &TestWorkspace, with: Cover) {
    match with {
        Cover::Home => t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap(),
        Cover::Alerts => cx.update(|cx| cx.dispatch_action(&alert_center::ShowAlerts)),
        Cover::Settings => t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap(),
        Cover::MaximizedDock => {
            if !t
                .workspace
                .read_with(cx, |ws, cx| ws.dock.read(cx).is_visible())
            {
                t.press(cx, "secondary-j");
            }
            t.dispatch(cx, "workspace::MaximizeDock", Value::Null)
                .unwrap();
        }
    }
    draw(cx, t);
    let covered = t.workspace.read_with(cx, |ws, cx| ws.selection_covered(cx));
    assert!(covered, "{with:?} covers the detail");
}

fn uncover(cx: &mut TestAppContext, t: &TestWorkspace, with: Cover) {
    match with {
        Cover::Settings => t
            .dispatch(cx, "settings::CloseSettings", Value::Null)
            .unwrap(),
        _ => t.workspace.update(cx, |ws, cx| {
            ws.leave_home();
            cx.notify();
        }),
    }
    draw(cx, t);
    focus_list(cx, t);
    draw(cx, t);
}

/// Which of `actions` the menus and clicks would run now.
fn enabled(cx: &mut TestAppContext, actions: &[&'static str]) -> Vec<&'static str> {
    cx.update(|cx| {
        actions
            .iter()
            .copied()
            .filter(|name| registry::find(name).expect(name).is_enabled(cx))
            .collect()
    })
}

/// The enabled items of the Resource menu that take their target from the detail pane.
fn resource_items(cx: &mut TestAppContext) -> Vec<String> {
    cx.update(|cx| {
        let menu = app_menus::resource_menu(&mut |action| {
            registry::spec_of(action).is_none_or(|spec| spec.validate(action, cx).is_ok())
        });
        menu.items
            .into_iter()
            .filter_map(|item| match item {
                gpui_kit::MenuItem::Action {
                    name,
                    disabled: false,
                    ..
                } => Some(name.to_string()),
                _ => None,
            })
            .collect()
    })
}

/// The labels the palette lists, opened from where focus is.
async fn palette_labels(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.press_key_of(cx, "palette::ToggleCommandPalette");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).palette_view().is_some()
    })
    .await;
    let palette = app_state(cx, t).palette.expect("the palette is open");
    let labels = palette.rows.iter().map(|r| r.label.clone()).collect();
    t.press(cx, "escape");
    labels
}

fn labels(actions: &[&str]) -> Vec<&'static str> {
    actions
        .iter()
        .map(|name| registry::find(name).unwrap().label)
        .collect()
}

fn selected(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        ws.list.as_ref().unwrap().read(cx).selected_name()
    })
}

// covers UP-155: a pod behind each view is out of reach of the menu, the palette and the keys, and
// in reach again once it is back on screen.
#[gpui_kit::test]
async fn nothing_acts_on_a_pod_behind_another_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    let reachable: Vec<_> = enabled(cx, &POD_ACTIONS);
    for needed in [
        "detail::OpenLogs",
        "detail::OpenShell",
        "detail::EditYaml",
        "workspace::DeleteObject",
    ] {
        assert!(reachable.contains(&needed), "{needed}: {reachable:?}");
    }
    let items = resource_items(cx);
    for with in COVERS {
        cover(cx, &t, with);
        assert_eq!(enabled(cx, &POD_ACTIONS), [""; 0], "{with:?}");
        assert_eq!(resource_items(cx), [""; 0], "{with:?}");
        // Settings takes the keyboard, so no palette opens over it.
        if with != Cover::Settings {
            let listed = palette_labels(cx, &t).await;
            assert!(listed.iter().any(|l| l == "Go Home"));
            for label in labels(&POD_ACTIONS) {
                assert!(!listed.iter().any(|l| l == label), "{with:?}: {label}");
            }
        }
        let tabs = dock_tabs(cx, &t).0;
        for key in OBJECT_KEYS.into_iter().chain(["j", "k", "g", "shift-g"]) {
            t.press(cx, key);
        }
        for action in ["detail::OpenLogs", "detail::OpenShell"] {
            t.press_key_of(cx, action);
        }
        draw(cx, &t);
        assert_eq!(dock_tabs(cx, &t).0, tabs, "{with:?} opened a tab");
        assert!(!t.has_confirmation(cx), "{with:?} asked about a delete");
        assert_eq!(selected(cx, &t).as_deref(), Some("web"), "{with:?}");
        let editing = t.workspace.read_with(cx, |ws, cx| {
            ws.detail.as_ref().unwrap().read(cx).has_open_edit()
        });
        assert!(!editing, "{with:?} started an edit");

        uncover(cx, &t, with);
        assert_eq!(enabled(cx, &POD_ACTIONS), reachable, "after {with:?}");
        assert_eq!(resource_items(cx), items, "after {with:?}");
    }
    t.press(cx, "l");
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
    focus_list(cx, &t);
    // Also from a log tab over the whole window, where the pod it shows is not the selection.
    t.dispatch(cx, "workspace::MaximizeDock", Value::Null)
        .unwrap();
    let log = t.workspace.read_with(cx, |ws, cx| {
        ws.dock.read(cx).shown_tab_focus(cx).expect("the log tab")
    });
    cx.update_window(t.window, |_, window, cx| window.focus(&log, cx))
        .unwrap();
    draw(cx, &t);
    t.press(cx, "s");
    t.press(cx, "ctrl-d");
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
    assert!(!t.has_confirmation(cx));
    uncover(cx, &t, Cover::MaximizedDock);
    t.press(cx, "s");
    assert_eq!(dock_tabs(cx, &t).0.len(), 2, "the shell opens again");
}

// covers UP-155: Scale, Restart and Delete of a workload behind each view, and what a key that
// reaches the handler without the guard is told.
#[gpui_kit::test]
async fn nothing_acts_on_a_deployment_behind_another_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = with_terminal_keys(cx, dir.path()).await;
    let deployments = objects(
        flint_core::KindId::new("apps", "deployments"),
        &[("demo", "web", 0)],
        flint_core::SyncState::Synced,
        1,
    );
    t.open_kind(cx, "deployments.apps", deployments).await;
    select_row(cx, &t, "web");
    let object = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
        "spec": {"replicas": 1},
    });
    show_fetched(
        cx,
        &t,
        ObjectDetail {
            object,
            yaml: String::new(),
            managed_fields: None,
            events: Vec::new(),
            events_truncated: false,
            events_error: None,
        },
    );
    focus_list(cx, &t);
    draw(cx, &t);
    assert_eq!(enabled(cx, &DEPLOYMENT_ACTIONS), DEPLOYMENT_ACTIONS);
    for with in COVERS {
        cover(cx, &t, with);
        assert_eq!(enabled(cx, &DEPLOYMENT_ACTIONS), [""; 0], "{with:?}");
        cx.update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| {
                use crate::ui::resource_actions::{ResourceAction, request};
                request(ws, ResourceAction::Scale, window, cx)
            })
        })
        .unwrap();
        assert!(!t.has_confirmation(cx), "{with:?} opened Scale");
        let why = t
            .workspace
            .read_with(cx, |ws, _| ws.action_error().map(str::to_owned));
        assert!(
            why.as_deref()
                .is_some_and(|w| w.ends_with("another screen covers the detail pane.")),
            "{why:?}"
        );
        uncover(cx, &t, with);
        assert_eq!(enabled(cx, &DEPLOYMENT_ACTIONS), DEPLOYMENT_ACTIONS);
    }
}

// covers UP-41: a dialog already open stays on the pod it named, though Home covers it since.
#[gpui_kit::test]
async fn an_open_shell_dialog_keeps_its_pod_when_home_covers_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    t.dispatch(cx, "workspace::OpenShellWithCommand", json!({}))
        .unwrap();
    t.wait_for_element(cx, "shell-command-input").await;
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| ws.open_home(window, cx))
    })
    .unwrap();
    draw(cx, &t);
    assert!(t.workspace.read_with(cx, |ws, cx| ws.selection_covered(cx)));
    t.click(cx, "ok");
    draw(cx, &t);
    assert_eq!(dock_tabs(cx, &t).0.len(), 1, "the shell it named opens");
}

// covers UP-155: in the Helm releases and Port Forwards tabs the letters never reach the pod
// selected in the main area, which stays on screen.
#[gpui_kit::test]
async fn the_keys_in_helm_and_forwards_leave_the_selected_pod_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    for (action, args) in [
        (
            "workspace::ShowHelmReleases",
            json!({"cluster": "kind-alpha"}),
        ),
        ("port_forward::ShowPortForwards", Value::Null),
    ] {
        t.dispatch(cx, action, args).unwrap();
        let tab = t.workspace.read_with(cx, |ws, cx| {
            ws.dock.read(cx).shown_tab_focus(cx).expect("the tab")
        });
        cx.update_window(t.window, |_, window, cx| window.focus(&tab, cx))
            .unwrap();
        draw(cx, &t);
        let tabs = dock_tabs(cx, &t).0;
        let before = app_state(cx, &t).detail;
        for key in OBJECT_KEYS.into_iter().chain(["j", "k", "g", "shift-g"]) {
            t.press(cx, key);
        }
        draw(cx, &t);
        assert_eq!(dock_tabs(cx, &t).0, tabs, "{action}");
        assert!(!t.has_confirmation(cx), "{action}");
        assert_eq!(selected(cx, &t).as_deref(), Some("web"), "{action}");
        assert_eq!(app_state(cx, &t).detail, before, "{action}");
    }
    // The object is on screen, so the palette still offers its actions from there.
    assert!(!enabled(cx, &POD_ACTIONS).is_empty());
}
