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

fn resize(cx: &mut TestAppContext, t: &TestWorkspace, width: f32) {
    use gpui_kit::{VisualTestContext, px, size};
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(width), px(600.)));
    draw(cx, t);
    draw(cx, t);
}

/// Whether the list and the detail pane are in the frame, and what the rule says of them.
fn drawn_and_ruled(cx: &mut TestAppContext, t: &TestWorkspace) -> ((bool, bool), (bool, bool)) {
    draw(cx, t);
    let drawn = (
        t.find(cx, "list-filter").is_some(),
        t.find(cx, "detail").is_some(),
    );
    let ruled = t.workspace.read_with(cx, |ws, cx| {
        (ws.drawn_list(cx).is_some(), ws.drawn_panes(cx).detail)
    });
    (drawn, ruled)
}

fn fail_alpha(cx: &mut TestAppContext, t: &TestWorkspace) {
    let why = flint_core::SafeErrorText::reduced("no route");
    t.stop_core_events(cx);
    t.model.update(cx, |model, cx| {
        model.set_presence_for_test(
            "kind-alpha",
            flint_core::cluster_status::Presence::Failed(why),
        );
        cx.notify();
    });
    draw(cx, t);
}

fn pause_alpha(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.stop_core_events(cx);
    t.model.update(cx, |model, cx| {
        let paused = flint_core::cluster_status::Presence::Paused { connected: false };
        model.set_presence_for_test("kind-alpha", paused);
        cx.notify();
    });
    draw(cx, t);
}

// The rule and the frame agree in every layout, so a layout that draws neither pane leaves no
// action a target.
#[gpui_kit::test]
async fn the_rule_follows_what_is_drawn(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    let split = drawn_and_ruled(cx, &t);
    assert_eq!(split, ((true, true), (true, true)));
    for with in [Cover::Home, Cover::Alerts, Cover::MaximizedDock] {
        cover(cx, &t, with);
        assert_eq!(
            drawn_and_ruled(cx, &t),
            ((false, false), (false, false)),
            "{with:?}"
        );
        uncover(cx, &t, with);
    }
    resize(cx, &t, 760.);
    let (drawn, ruled) = drawn_and_ruled(cx, &t);
    assert_eq!(drawn, ruled, "narrow");
    assert_ne!(drawn.0, drawn.1, "one of the two in a narrow window");
    t.workspace.update(cx, |ws, cx| {
        ws.list_in_front = !ws.list_in_front;
        cx.notify();
    });
    let (drawn, ruled) = drawn_and_ruled(cx, &t);
    assert_eq!(drawn, ruled, "narrow, the other one in front");
    assert_ne!(drawn.0, drawn.1);
    fail_alpha(cx, &t);
    assert_eq!(
        drawn_and_ruled(cx, &t),
        ((false, false), (false, false)),
        "connection failed"
    );
}

// covers UP-155: in a narrow window on the list, an object whose row a filter hides is nowhere on
// screen, so no key reaches it; the list does not say its details are shown.
#[gpui_kit::test]
async fn nothing_acts_on_a_filtered_out_row_with_only_the_list_in_front(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    resize(cx, &t, 760.);
    t.workspace.update(cx, |ws, cx| {
        ws.list_in_front = true;
        cx.notify();
    });
    draw(cx, &t);
    focus_list(cx, &t);
    assert!(
        enabled(cx, &POD_ACTIONS).contains(&"detail::OpenShell"),
        "its row is on screen"
    );
    t.click(cx, "list-filter");
    t.type_text(cx, "api");
    let list = t.list(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        list.read(cx).filtered_out_text().is_some()
    })
    .await;
    draw(cx, &t);
    assert!(t.find(cx, "row-uid-web").is_none() && t.find(cx, "detail").is_none());
    let list = t.list(cx).unwrap();
    let text = list.read_with(cx, |l, _| l.filtered_out_text()).unwrap();
    assert!(text.ends_with("so its row is hidden."), "{text}");
    focus_list(cx, &t);
    draw(cx, &t);
    assert_eq!(enabled(cx, &POD_ACTIONS), [""; 0]);
    let tabs = dock_tabs(cx, &t).0;
    for key in OBJECT_KEYS {
        t.press(cx, key);
    }
    draw(cx, &t);
    assert_eq!(dock_tabs(cx, &t).0, tabs);
    assert!(!t.has_confirmation(cx));
    assert!(t.find(cx, "detail").is_none(), "no key brought it forward");
}

// covers UP-155: a failed or a paused connection draws neither the list nor the detail.
#[gpui_kit::test]
async fn nothing_acts_on_an_object_behind_a_stopped_connection(cx: &mut TestAppContext) {
    for stop in [fail_alpha, pause_alpha] {
        let dir = tempfile::tempdir().unwrap();
        let t = web_shown(cx, dir.path()).await;
        stop(cx, &t);
        assert!(t.find(cx, "detail").is_none(), "the detail is not drawn");
        assert_eq!(enabled(cx, &POD_ACTIONS), [""; 0]);
        let tabs = dock_tabs(cx, &t).0;
        for key in ["s", "l", "e", "ctrl-d", "j", "k"] {
            t.press(cx, key);
        }
        draw(cx, &t);
        assert_eq!(dock_tabs(cx, &t).0, tabs);
        assert!(!t.has_confirmation(cx));
        assert_eq!(selected(cx, &t).as_deref(), Some("web"));
    }
}

/// The actions that move or clear a list's selection.
const MOVES: [&str; 6] = [
    "resource_list::SelectNext",
    "resource_list::SelectPrev",
    "resource_list::SelectFirst",
    "resource_list::SelectLast",
    "resource_list::CloseDetail",
    "resource_list::SelectRow",
];

// covers UP-155: Flint's own arrows and the palette leave a hidden list's selection alone, and an
// unapplied edit asks nothing over Home.
#[gpui_kit::test]
async fn a_hidden_lists_selection_stays(cx: &mut TestAppContext) {
    use super::super::unapplied_tests::type_edit;
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    assert_eq!(enabled(cx, &MOVES), MOVES);
    let detail = t.detail(cx).unwrap();
    type_edit(cx, &t, &detail, "demo", "web");
    for with in COVERS {
        cover(cx, &t, with);
        assert_eq!(enabled(cx, &MOVES), [""; 0], "{with:?}");
        if with != Cover::Settings {
            t.focus_workspace(cx);
            for key in ["up", "home", "down", "end", "escape"] {
                t.press(cx, key);
            }
            draw(cx, &t);
            assert!(!t.has_dialog(cx), "{with:?} asked about the edit");
        }
        assert_eq!(selected(cx, &t).as_deref(), Some("web"), "{with:?}");
        assert_eq!(t.detail(cx).as_ref(), Some(&detail), "{with:?}");
        uncover(cx, &t, with);
    }
}

// covers UP-155, UP-47: a Shell or Logs that waits for its object opens nothing once the object
// left the screen, and says so.
#[gpui_kit::test]
async fn a_wait_ends_when_its_object_leaves_the_screen(cx: &mut TestAppContext) {
    use super::row_actions_tests::show_loading;
    for (action, cant) in [
        ("detail::OpenShell", "Can't open a shell: "),
        ("detail::OpenLogs", "Can't open the logs: "),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let t = web_shown(cx, dir.path()).await;
        show_loading(cx, &t);
        t.dispatch(cx, action, Value::Null).unwrap();
        let waits = |cx: &mut TestAppContext| {
            t.detail(cx)
                .unwrap()
                .read_with(cx, |detail, _| detail.waiting().is_some())
        };
        assert!(waits(cx), "{action} waits for the pod to load");
        cover(cx, &t, Cover::Home);
        assert!(!waits(cx), "{action} still waits behind Home");
        let why = t
            .workspace
            .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
            .unwrap_or_default();
        assert!(
            why.starts_with(cant) && why.contains("it left the screen while waiting"),
            "{why}"
        );
        show_fetched(cx, &t, pod_detail("web"));
        assert!(dock_tabs(cx, &t).0.is_empty(), "{action} opened over Home");
    }
}

// Cancel from Settings closes Settings and brings the edit forward, where its question opens.
#[gpui_kit::test]
async fn cancel_edit_from_settings_brings_the_edit_forward(cx: &mut TestAppContext) {
    use super::super::unapplied_tests::{asked, type_edit};
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    let detail = t.detail(cx).unwrap();
    type_edit(cx, &t, &detail, "demo", "web");
    cover(cx, &t, Cover::Settings);
    cx.update_window(t.window, |_, window, cx| {
        let focus = t.workspace.read(cx).focus_handle_for_tests();
        let _ = registry::dispatch_in(&focus, &registry::CancelYamlEdit, window, cx);
    })
    .unwrap();
    asked(cx, &t).await;
    let open = t.workspace.read_with(cx, |ws, _| ws.settings_page.open);
    assert!(!open, "Settings gave way to the edit");
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws.shown_detail(cx).is_ok())
    );
}

// In a narrow window YAML and Overview bring the detail in front, and a row's menu opens only with
// its list drawn.
#[gpui_kit::test]
async fn narrow_keys_show_what_they_act_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = web_shown(cx, dir.path()).await;
    resize(cx, &t, 760.);
    let front = |cx: &mut TestAppContext, list: bool| {
        t.workspace.update(cx, |ws, cx| {
            ws.list_in_front = list;
            cx.notify();
        });
        draw(cx, &t);
        t.focus_workspace(cx);
        draw(cx, &t);
    };
    for key in ["y", "d"] {
        front(cx, true);
        assert!(t.find(cx, "detail").is_none());
        t.press(cx, key);
        draw(cx, &t);
        assert!(t.find(cx, "detail").is_some(), "{key} shows the detail");
    }
    front(cx, false);
    let menu = "resource_list::ShowRowMenu";
    assert_eq!(enabled(cx, &[menu]), [""; 0]);
    t.press(cx, "m");
    draw(cx, &t);
    let open = |cx: &mut TestAppContext| {
        t.list(cx)
            .unwrap()
            .read_with(cx, |list, _| list.has_open_row_menu())
    };
    assert!(!open(cx), "no menu behind the detail");
    front(cx, true);
    assert_eq!(enabled(cx, &[menu]), [menu]);
    t.press(cx, "m");
    draw(cx, &t);
    assert!(open(cx));
}

// The answer a Shell or Logs waits for may land after the object was covered and before the next
// draw: it opens nothing then either.
#[gpui_kit::test]
async fn an_answer_before_the_next_draw_opens_nothing_over_home(cx: &mut TestAppContext) {
    use super::row_actions_tests::show_loading;
    for action in ["detail::OpenShell", "detail::OpenLogs"] {
        let dir = tempfile::tempdir().unwrap();
        let t = web_shown(cx, dir.path()).await;
        show_loading(cx, &t);
        t.dispatch(cx, action, Value::Null).unwrap();
        let detail = t.detail(cx).unwrap();
        // One update: nothing is drawn between Home opening and the answer.
        cx.update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| {
                ws.home.open = true;
                assert!(ws.shown_detail(cx).is_err());
                detail.update(cx, |detail, cx| {
                    assert!(detail.waiting().is_some(), "{action} still waits");
                    detail.show_fetched(pod_detail("web"), window, cx);
                    assert!(detail.waiting().is_none(), "{action} was answered");
                });
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(dock_tabs(cx, &t).0.is_empty(), "{action} opened over Home");
        let why = t
            .workspace
            .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
            .unwrap_or_default();
        assert!(
            why.contains("it left the screen before it could open"),
            "{why}"
        );
    }
}

// covers UP-155: an unapplied edit kept on screen over a stopped connection stands alone: its list
// is not drawn, so no key or action moves the selection and takes the edit's place.
#[gpui_kit::test]
async fn an_edit_alone_over_a_stopped_connection_keeps_its_place(cx: &mut TestAppContext) {
    use super::super::unapplied_tests::{has_edit, type_edit};
    for stop in [fail_alpha, pause_alpha] {
        let dir = tempfile::tempdir().unwrap();
        let t = web_shown(cx, dir.path()).await;
        let detail = t.detail(cx).unwrap();
        type_edit(cx, &t, &detail, "demo", "web");
        stop(cx, &t);
        assert!(t.find(cx, "detail").is_some(), "the edit stays on screen");
        assert!(t.find(cx, "list-filter").is_none(), "its list does not");
        assert_eq!(enabled(cx, &MOVES), [""; 0]);
        assert_eq!(enabled(cx, &["resource_list::FocusFilter"]), [""; 0]);
        t.focus_workspace(cx);
        for key in ["up", "home", "down", "end", "j", "k", "g", "shift-g", "/"] {
            t.press(cx, key);
        }
        draw(cx, &t);
        assert!(!t.has_dialog(cx), "nothing asks about the edit");
        assert_eq!(selected(cx, &t).as_deref(), Some("web"));
        assert_eq!(t.detail(cx).as_ref(), Some(&detail));
        assert!(has_edit(cx, &detail));
    }
}

// covers #1455: a pane another view covers is not on screen, so it does not read its events
// again; it is once more when that view goes.
#[gpui_kit::test]
async fn a_covered_pane_does_not_follow_its_events(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    draw(cx, &t);
    let detail = t.detail(cx).unwrap();
    let on_screen = |cx: &mut TestAppContext| detail.read_with(cx, |d, _| d.is_on_screen());
    assert!(on_screen(cx));
    for with in COVERS {
        cover(cx, &t, with);
        draw(cx, &t);
        assert!(!on_screen(cx), "{with:?}");
        uncover(cx, &t, with);
        draw(cx, &t);
        assert!(on_screen(cx), "{with:?}");
    }
}
