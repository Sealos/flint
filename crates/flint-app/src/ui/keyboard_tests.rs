//! View tests for the workspace's keyboard paths (UP-33): Tab and Shift-Tab between the panes,
//! the cluster sidebar's and the navigation's arrows, Enter, Left and Right, and Go Back
//! (Cmd-[).

use flint_core::KindId;
use gpui_kit::test::{TestAppContextExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use crate::ui::support_tests::{
    TestWorkspace, WAIT, objects, open_fake_shell, open_workspace, pods, standard_sections,
};
use crate::ui::view_state::{AppState, Focus, NavState};

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

fn focus(cx: &mut TestAppContext, t: &TestWorkspace) -> Focus {
    state(cx, t).focus
}

#[gpui_kit::test]
async fn show_alerts_shortcut_selects_the_first_inbox_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| crate::ui::alert_center::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();

    t.press(cx, "secondary-shift-a");
    assert_eq!(t.find(cx, "popup-menu").unwrap().focused(), Some(true));
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find_by_label("Desktop notifications").selected(),
            Some(true)
        );
    })
    .unwrap();
}

/// The cluster under the sidebar's cursor.
fn sidebar_cursor(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    state(cx, t)
        .clusters
        .into_iter()
        .find(|c| c.cursor)
        .map(|c| c.name)
}

/// The navigation row under the cursor: `section:Title` or `kind:plural`.
fn nav_cursor(nav: &NavState) -> Option<String> {
    nav.sections.iter().find_map(|s| {
        if s.cursor {
            return Some(format!("section:{}", s.title));
        }
        s.entries
            .iter()
            .find(|e| e.cursor)
            .map(|e| format!("kind:{}", e.kind))
    })
}

fn nav(cx: &mut TestAppContext, t: &TestWorkspace) -> NavState {
    state(cx, t).nav.expect("a navigation is shown")
}

/// Pods open with `web` selected, so the detail pane shows.
async fn pods_with_detail(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    assert!(t.detail(cx).is_some());
}

/// Forgets the places before now, the overview the cluster opened on among them, so a test
/// of the lists starts with nothing to go back to.
fn start_history_here(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.update(cx, |ws, _| ws.forget_places());
}

/// Presses Tab until `focus(cx, t)` reaches `wanted`.
fn tab_to(cx: &mut TestAppContext, t: &TestWorkspace, wanted: Focus) {
    for _ in 0..16 {
        t.press(cx, "tab");
        if focus(cx, t) == wanted {
            return;
        }
    }
    panic!("Tab did not reach {wanted:?}; landed on {:?}", focus(cx, t));
}

// covers UP-33 (#1259): Tab moves focus through the sidebar (rows, filter, buttons in visual
// order), navigation, list, detail and around again; Shift-Tab goes the other way. From nowhere
// in particular, Tab starts at the sidebar.
#[gpui_kit::test]
async fn tab_and_shift_tab_cycle_the_panes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    t.focus_workspace(cx);
    assert_eq!(focus(cx, &t), Focus::Workspace);
    let buttons = [
        "open-home",
        "open-recordings",
        "toggle-cluster-picking",
        "open-settings",
    ];
    for wanted in [Focus::Sidebar, Focus::ClusterFilter] {
        t.press(cx, "tab");
        assert_eq!(focus(cx, &t), wanted);
    }
    for id in buttons {
        t.press(cx, "tab");
        assert_eq!(
            t.find(cx, id).unwrap().focused(),
            Some(true),
            "Tab reaches {id}"
        );
        assert_eq!(focus(cx, &t), Focus::SidebarButton);
    }
    for wanted in [
        Focus::Navigation,
        Focus::List,
        Focus::Detail,
        Focus::Sidebar,
    ] {
        t.press(cx, "tab");
        assert_eq!(focus(cx, &t), wanted);
    }
    for wanted in [Focus::Detail, Focus::List, Focus::Navigation] {
        t.press(cx, "shift-tab");
        assert_eq!(focus(cx, &t), wanted);
    }
    for id in buttons.into_iter().rev() {
        t.press(cx, "shift-tab");
        assert_eq!(
            t.find(cx, id).unwrap().focused(),
            Some(true),
            "Shift-Tab returns to {id}"
        );
        assert_eq!(focus(cx, &t), Focus::SidebarButton);
    }
    for wanted in [Focus::ClusterFilter, Focus::Sidebar] {
        t.press(cx, "shift-tab");
        assert_eq!(focus(cx, &t), wanted);
    }
    // Panes not shown are skipped: no detail without a selection.
    t.dispatch(cx, "resource_list::CloseDetail", serde_json::Value::Null)
        .unwrap();
    assert_eq!(focus(cx, &t), Focus::List);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    t.press(cx, "shift-tab");
    assert_eq!(focus(cx, &t), Focus::List);
    // In a text field, Tab is the field's: the list's filter keeps it.
    t.dispatch(cx, "resource_list::FocusFilter", serde_json::Value::Null)
        .unwrap();
    t.press(cx, "tab");
    assert_ne!(focus(cx, &t), Focus::Sidebar);
}

// covers UP-33: from the list's filter, Enter and Down each move focus back to the rows,
// and the filter keeps its text.
#[gpui_kit::test]
async fn keys_in_the_filter_return_to_the_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "we");
    let list = t.list(cx).expect("a list is open");
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 1)
        .await;
    for key in ["enter", "down"] {
        t.press_key_of(cx, "resource_list::FocusFilter");
        assert_eq!(
            focus(cx, &t),
            Focus::ListFilter,
            "{key}: the filter has focus"
        );
        t.press(cx, key);
        assert_eq!(focus(cx, &t), Focus::List, "{key} returns to the rows");
        assert_eq!(
            list.read_with(cx, |l, _| l.shown().1),
            1,
            "{key} keeps the filter"
        );
    }
    // Back in the rows, the list's own keys work again.
    t.press(cx, "down");
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
}

#[gpui_kit::test]
async fn escape_clears_the_filter_before_returning_to_the_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    let list = t.list(cx).unwrap();
    t.press(cx, "/");
    assert_eq!(focus(cx, &t), Focus::ListFilter);
    t.type_text(cx, "web");
    cx.wait_for(t.window, WAIT, |_, cx| {
        list.read(cx).row_count().text == "1 of 2"
    })
    .await;
    t.press(cx, "escape");
    assert_eq!(focus(cx, &t), Focus::ListFilter);
    cx.wait_for(t.window, WAIT, |_, cx| {
        list.read(cx).row_count().text == "2"
    })
    .await;
    assert!(list.read_with(cx, |l, _| l.view_state().filter.is_empty()));
    t.press(cx, "escape");
    assert_eq!(focus(cx, &t), Focus::List);
}

// covers UP-33: Enter on the rows opens the selected row and nothing else: with no selection,
// or one the filter hides, it does nothing, and in the filter it only returns to the rows.
#[gpui_kit::test]
async fn enter_opens_only_the_selected_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    let list = t.list(cx).expect("a list is open");
    let rows = list.read_with(cx, |l, _| l.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&rows, cx))
        .unwrap();
    t.press(cx, "enter");
    assert_eq!(t.selected(cx), None, "no row is selected by Enter");
    assert!(t.detail(cx).is_none());

    t.press_key_of(cx, "resource_list::FocusFilter");
    t.press(cx, "enter");
    assert_eq!(focus(cx, &t), Focus::List);
    assert_eq!(t.selected(cx), None, "Enter in the filter selects nothing");
    assert!(t.detail(cx).is_none());

    t.press(cx, "down");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    let opened = t.detail(cx).expect("Down opened the row");
    t.press(cx, "enter");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    let same = t.detail(cx).expect("the detail stays");
    assert_eq!(opened.entity_id(), same.entity_id(), "not opened again");
    assert_eq!(focus(cx, &t), Focus::List);

    // The filter hides the selected row: Enter on the rows does not pick another.
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "we");
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 1)
        .await;
    t.press(cx, "enter");
    assert_eq!(focus(cx, &t), Focus::List);
    t.press(cx, "enter");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
}

// covers UP-33: Tab reaches a shell tab in the dock, where Tab then belongs to the shell.
#[gpui_kit::test]
async fn tab_reaches_the_dock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    let (_, _fake) = open_fake_shell(cx, &t);
    assert_eq!(focus(cx, &t), Focus::Shell);
    // From outside every pane, Shift-Tab starts at the last one: the dock's tab.
    t.focus_workspace(cx);
    t.press(cx, "shift-tab");
    assert_eq!(focus(cx, &t), Focus::Shell);
    t.focus_workspace(cx);
    tab_to(cx, &t, Focus::Detail);
    assert_eq!(focus(cx, &t), Focus::Detail);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Shell);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Shell, "the shell gets Tab");
}

// covers UP-33: in the sidebar the arrows move a cursor over the clusters, stopping at the
// ends, and Enter connects to the cluster under it, keeping focus there.
#[gpui_kit::test]
async fn the_sidebar_moves_with_the_arrows_and_enter_connects(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.focus_workspace(cx);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    // No cluster is active: the cursor starts on the first.
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-alpha"));
    t.press(cx, "down");
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-beta"));
    t.press(cx, "down");
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-beta"));
    t.press(cx, "up");
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-alpha"));
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-alpha")
    })
    .await;
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    // The keys are the sidebar's only while it has focus.
    let available = t.available(cx);
    assert!(available.contains(&"sidebar::SelectNextCluster"));
    t.focus_workspace(cx);
    assert!(!t.available(cx).contains(&"sidebar::SelectNextCluster"));
    // A cluster picked another way moves the cursor too.
    t.activate(cx, "kind-beta").await;
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-beta"));
}

// covers UP-33: in the navigation the arrows move over section headers and kinds, Enter opens a
// kind (its list takes focus) or toggles a section, Left closes the section (from a kind, its
// own, moving to its header) and Right opens it.
#[gpui_kit::test]
async fn the_navigation_moves_opens_expands_and_collapses(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.focus_workspace(cx);
    tab_to(cx, &t, Focus::Navigation);
    assert_eq!(focus(cx, &t), Focus::Navigation);
    assert_eq!(
        nav_cursor(&nav(cx, &t)).as_deref(),
        Some("section:Workloads")
    );
    t.press(cx, "up");
    assert_eq!(
        nav_cursor(&nav(cx, &t)).as_deref(),
        Some("section:Workloads")
    );
    t.press(cx, "down");
    assert_eq!(nav_cursor(&nav(cx, &t)).as_deref(), Some("kind:pods"));
    t.press(cx, "enter");
    let list = t.list(cx).expect("Pods opened");
    assert_eq!(list.read_with(cx, |l, _| l.kind().clone()), KindId::pods());
    assert_eq!(focus(cx, &t), Focus::List);

    t.press(cx, "shift-tab");
    assert_eq!(focus(cx, &t), Focus::Navigation);
    assert_eq!(nav_cursor(&nav(cx, &t)).as_deref(), Some("kind:pods"));
    t.press(cx, "left");
    let shown = nav(cx, &t);
    assert_eq!(nav_cursor(&shown).as_deref(), Some("section:Workloads"));
    assert!(shown.sections[0].collapsed);
    t.press(cx, "right");
    assert!(!nav(cx, &t).sections[0].collapsed);
    // Down past Pods and Deployments to the next header; Enter opens it.
    for _ in 0..3 {
        t.press(cx, "down");
    }
    assert_eq!(nav_cursor(&nav(cx, &t)).as_deref(), Some("section:Network"));
    assert!(nav(cx, &t).sections[1].collapsed);
    t.press(cx, "enter");
    assert!(!nav(cx, &t).sections[1].collapsed);
    t.press(cx, "enter");
    assert!(nav(cx, &t).sections[1].collapsed);
    // Right on a kind does nothing; Left on a closed section keeps it closed.
    t.press(cx, "left");
    assert!(nav(cx, &t).sections[1].collapsed);
    assert_eq!(focus(cx, &t), Focus::Navigation);
}

// covers #313: Cmd-] returns to the place Go Back left, and a new navigation clears it.
#[gpui_kit::test]
async fn go_forward_returns_to_the_place_go_back_left(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    assert!(!t.available(cx).contains(&"workspace::GoForward"));
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    assert!(!t.available(cx).contains(&"workspace::GoForward"));
    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(list.read_with(cx, |l, _| l.kind().clone()), KindId::pods());
    t.feed_list(cx, pods(&[("demo", "api", 0), ("demo", "web", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    assert!(t.available(cx).contains(&"workspace::GoForward"));
    t.press_key_of(cx, "workspace::GoForward");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(
        list.read_with(cx, |l, _| l.kind().clone()),
        KindId::new("", "services")
    );
    assert!(!t.available(cx).contains(&"workspace::GoForward"));
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    // Back again, then a new navigation: nothing is left to go forward to.
    t.press_key_of(cx, "workspace::GoBack");
    assert!(t.available(cx).contains(&"workspace::GoForward"));
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "secrets"}))
        .unwrap();
    assert!(!t.available(cx).contains(&"workspace::GoForward"));
}

// covers #313: an object opened by name that has not loaded yet is a place Go Back leaves
// and Go Forward returns to, shown once it has loaded, as Go Back does the other way.
#[gpui_kit::test]
async fn go_forward_returns_to_an_object_opened_before_it_loaded(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    // The pods are not listed yet when "api" is asked for.
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert_eq!(t.selected(cx), None);
    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(
        list.read_with(cx, |l, _| l.kind().clone()),
        KindId::new("", "services")
    );
    assert!(t.available(cx).contains(&"workspace::GoForward"));
    t.press_key_of(cx, "workspace::GoForward");
    t.feed_list(cx, pods(&[("demo", "api", 0), ("demo", "web", 0)]))
        .await;
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    // And back the same way.
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(
        list.read_with(cx, |l, _| l.kind().clone()),
        KindId::new("", "services")
    );
}

// covers #313: the cluster overview is a place: Go Back reaches it from a list opened there,
// and Go Forward returns from it.
#[gpui_kit::test]
async fn go_back_and_forward_reach_the_overview(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    t.dispatch(cx, "workspace::OpenClusterOverview", json!(null))
        .unwrap();
    let overview = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.dashboard_view().is_some())
    };
    assert!(overview(cx));
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    assert!(!overview(cx));
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.press_key_of(cx, "workspace::GoBack");
    assert!(overview(cx));
    assert!(t.list(cx).is_none());
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    assert!(t.available(cx).contains(&"workspace::GoForward"));
    t.press_key_of(cx, "workspace::GoForward");
    assert!(!overview(cx));
    let list = t.list(cx).expect("a list is open");
    assert_eq!(list.read_with(cx, |l, _| l.kind().clone()), KindId::pods());
    // Forward from the list has nowhere to go; Back reaches the overview again.
    assert!(!t.available(cx).contains(&"workspace::GoForward"));
    t.press_key_of(cx, "workspace::GoBack");
    assert!(overview(cx));
}

// covers UP-33: Cmd-[ goes back to the kind and object shown before, then has nowhere to go.
#[gpui_kit::test]
async fn go_back_returns_to_the_kind_and_object_shown_before(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    start_history_here(cx, &t);
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(list.read_with(cx, |l, _| l.kind().clone()), KindId::pods());
    t.feed_list(cx, pods(&[("demo", "api", 0), ("demo", "web", 0)]))
        .await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).detail_view().is_some()
    })
    .await;
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    assert_eq!(focus(cx, &t), Focus::List);
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    // Back to the kind already open: the object is selected again, and the list has focus.
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    assert_eq!(focus(cx, &t), Focus::List);
    // A place whose kind the cluster no longer serves is no way back.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "secrets"}))
        .unwrap();
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    let without_pods: Vec<_> = standard_sections()
        .into_iter()
        .map(|mut s| {
            s.entries.retain(|e| e.id != KindId::pods());
            s
        })
        .collect();
    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(std::sync::Arc::new(crate::ui::support_tests::discovery(
                without_pods,
            ))),
            error: None,
        },
    );
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(std::sync::Arc::new(crate::ui::support_tests::discovery(
                standard_sections(),
            ))),
            error: None,
        },
    );
    // Another cluster starts over.
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.activate(cx, "kind-beta").await;
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
}

// covers UP-33: the cursor's ring moves without moving anything: every row keeps its border,
// so a row's contents sit where they were with the ring on or off.
#[gpui_kit::test]
async fn the_cursor_ring_shifts_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let origin = |cx: &mut TestAppContext, id: &str| {
        t.find(cx, id.to_owned())
            .unwrap_or_else(|| panic!("{id} is drawn"))
            .bounds()
            .origin
    };
    let header = |cx: &mut TestAppContext| {
        t.find(cx, ("nav-section-label", 0usize))
            .expect("the Workloads header is drawn")
            .bounds()
            .origin
    };
    t.focus_workspace(cx);
    let (dot, label) = (
        origin(cx, "cluster-dot-kind-alpha"),
        origin(cx, "nav-label-pods"),
    );
    let title = header(cx);
    // The sidebar's cursor on kind-alpha, then the navigation's on the Workloads header and Pods.
    t.press(cx, "tab");
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-alpha"));
    assert_eq!(origin(cx, "cluster-dot-kind-alpha"), dot);
    tab_to(cx, &t, Focus::Navigation);
    assert_eq!(
        nav_cursor(&nav(cx, &t)).as_deref(),
        Some("section:Workloads")
    );
    assert_eq!(header(cx), title);
    t.press(cx, "down");
    assert_eq!(nav_cursor(&nav(cx, &t)).as_deref(), Some("kind:pods"));
    assert_eq!(header(cx), title);
    assert_eq!(origin(cx, "nav-label-pods"), label);
    assert_eq!(origin(cx, "cluster-dot-kind-alpha"), dot);
}

// covers #415: Go Back to another kind puts its filter back, in the field and on the rows.
#[gpui_kit::test]
async fn go_back_restores_the_list_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let rows = [
        ("demo", "api", 0),
        ("demo", "web-a", 0),
        ("demo", "web-b", 0),
    ];
    t.open_pods(cx, &rows).await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let list = t.list(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| list.read(cx).shown().1 == 2)
        .await;
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    t.focus_workspace(cx);

    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(list.read_with(cx, |l, _| l.filter_text().to_owned()), "web");
    t.feed_list(cx, pods(&rows)).await;
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    assert_eq!(t.selected(cx), None);
    assert!(t.detail(cx).is_none());
}

// covers #415: while the restored filter's rows are computed, the rows of the old filter are
// gone and the old selection is cleared, so nothing can be acted on by mistake.
#[gpui_kit::test]
async fn go_back_offers_no_stale_row_while_the_filter_is_restored(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(
        cx,
        &[
            ("demo", "api", 0),
            ("demo", "web-a", 0),
            ("demo", "web-b", 0),
        ],
    )
    .await;
    let list = t.list(cx).unwrap();
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "web-a"}),
    )
    .unwrap();
    assert_eq!(t.selected(cx).as_deref(), Some("web-a"));
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "-b");
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 1)
        .await;

    let permits = list.update(cx, |list, _| list.hold_computes());
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(list.read_with(cx, |l, _| l.filter_text().to_owned()), "web");
    assert_eq!(
        list.read_with(cx, |l, _| l.shown().1),
        0,
        "old rows dropped"
    );
    assert_eq!(t.selected(cx), None);
    assert!(t.detail(cx).is_none(), "no detail is left as a target");
    assert_eq!(
        list.read_with(cx, |l, _| l.view_state().placeholder),
        Some("loading"),
        "pending, not an empty result"
    );
    assert!(t.find(cx, "list-filtering").is_some());
    t.press(cx, "down");
    assert_eq!(t.selected(cx), None, "no row to move to yet");

    for _ in 0..8 {
        permits.try_send(()).unwrap();
    }
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    assert_eq!(t.selected(cx), None, "the rows arriving select nothing");
    assert_eq!(list.read_with(cx, |l, _| l.view_state().placeholder), None);
    assert!(t.find(cx, "list-filtering").is_none());
}

// covers #415: rows computed for the text before the restore are never drawn.
#[gpui_kit::test]
async fn rows_of_the_old_text_are_dropped_after_a_restore(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let rows = [
        ("demo", "api", 0),
        ("demo", "web-a", 0),
        ("demo", "web-b", 0),
    ];
    t.open_pods(cx, &rows).await;
    let list = t.list(cx).unwrap();
    let permits = list.update(cx, |list, _| list.hold_computes());
    list.update(cx, |list, cx| list.set_snapshot(pods(&rows), cx));
    let restoring = list.clone();
    cx.update_window(t.window, |_, window, cx| {
        restoring.update(cx, |list, cx| list.restore_filter("web", window, cx));
    })
    .unwrap();

    // One permit: the old text's job ends, and the job replacing it stays gated.
    let done = list.read_with(cx, |l, _| l.computes_done());
    permits.try_send(()).unwrap();
    let finished = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        finished.read(cx).computes_done() > done
    })
    .await;
    assert_eq!(
        list.read_with(cx, |l, _| l.shown().1),
        0,
        "the job for the old text is not drawn"
    );
    for _ in 0..8 {
        permits.try_send(()).unwrap();
    }
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
}

// covers #415: the saved text typed again before its rows arrive is not yet on the rows: Go Back
// drops the rows drawn for the cleared filter, so Down cannot open a pod the filter excludes.
#[gpui_kit::test]
async fn go_back_to_retyped_text_offers_no_unfiltered_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(
        cx,
        &[
            ("demo", "api", 0),
            ("demo", "web-a", 0),
            ("demo", "web-b", 0),
        ],
    )
    .await;
    let list = t.list(cx).unwrap();
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "web-a"}),
    )
    .unwrap();
    t.press_key_of(cx, "resource_list::FocusFilter");
    for _ in 0..3 {
        t.press(cx, "backspace");
    }
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 3)
        .await;

    let permits = list.update(cx, |list, _| list.hold_computes());
    t.type_text(cx, "web");
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(
        list.read_with(cx, |l, _| l.shown().1),
        0,
        "unfiltered rows dropped"
    );
    t.press(cx, "down");
    assert_eq!(t.selected(cx), None, "no row to move to yet");

    for _ in 0..8 {
        permits.try_send(()).unwrap();
    }
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 2)
        .await;
    assert_eq!(t.selected(cx), None);
}

// covers #415: an object restored with a filter that excludes it keeps its details, and the
// list says why its row is missing once the restored rows are in.
#[gpui_kit::test]
async fn go_back_says_when_the_text_filter_hides_the_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let rows = [("demo", "api", 0), ("demo", "web", 0)];
    t.open_pods(cx, &rows).await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "api"}),
    )
    .unwrap();
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let list = t.list(cx).unwrap();
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 1)
        .await;
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    t.focus_workspace(cx);

    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    t.feed_list(cx, pods(&rows)).await;
    let banner = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let view = banner.read(cx).view_state();
        view.shown == 1 && view.banners.iter().any(|b| b.id == "list-filtered-out")
    })
    .await;
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    assert!(t.detail(cx).is_some());
    assert!(t.find(cx, "list-filtered-out").is_some());
}

// covers UP-33: Go Back to the kind already open, with nothing to select, still puts focus in
// the list.
#[gpui_kit::test]
async fn go_back_to_the_open_kind_focuses_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(t.selected(cx), None);
    assert_eq!(focus(cx, &t), Focus::List);
}

// covers UP-33: selecting a row records nothing, so the place remembered last can be the one
// shown; Go Back skips it rather than spend a press staying put.
#[gpui_kit::test]
async fn go_back_skips_the_object_already_selected_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "services"}))
        .unwrap();
    t.feed_list(
        cx,
        objects(
            KindId::new("", "services"),
            &[("demo", "front", 0)],
            flint_core::SyncState::Synced,
            1,
        ),
    )
    .await;
    // Back to pods: web, then api (remembering web), then web selected by hand.
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "web"}),
    )
    .unwrap();
    t.feed_list(cx, pods(&[("demo", "api", 0), ("demo", "web", 0)]))
        .await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    // The top of the history is pods/web, the place shown: one press goes past it.
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    let list = t.list(cx).expect("a list is open");
    assert_eq!(
        list.read_with(cx, |l, _| l.kind().clone()),
        KindId::new("", "services")
    );
}

// covers UP-33: clearing the selection records nothing either; with only the place shown left
// in the history, Go Back has nowhere to go.
#[gpui_kit::test]
async fn go_back_has_nowhere_to_go_from_the_place_remembered_last(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    start_history_here(cx, &t);
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.dispatch(cx, "resource_list::CloseDetail", serde_json::Value::Null)
        .unwrap();
    assert_eq!(t.selected(cx), None);
    assert!(!t.available(cx).contains(&"workspace::GoBack"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(t.selected(cx), None);
    assert_eq!(
        t.list(cx)
            .expect("a list is open")
            .read_with(cx, |l, _| l.kind().clone()),
        KindId::pods()
    );
}

// covers UP-33: an object opened before its row arrives waits for it; Go Back to the bare list
// still cancels that pick, though the list shown is that same bare list.
#[gpui_kit::test]
async fn go_back_cancels_an_object_still_waiting_for_its_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    t.feed_list(cx, pods(&[("demo", "api", 0)])).await;
    assert_eq!(t.selected(cx), None, "the pick was cancelled");
}

// covers UP-33: an object opened by name and found missing leaves a notice over the bare list;
// Go Back to the bare list still dismisses it.
#[gpui_kit::test]
async fn go_back_dismisses_an_object_found_missing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "gone"}),
    )
    .unwrap();
    t.feed_list(cx, pods(&[("demo", "api", 1)])).await;
    let list = t.list(cx).expect("a list is open");
    assert!(list.read_with(cx, |l, _| l.missing_text()).is_some());
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(list.read_with(cx, |l, _| l.missing_text()), None);
}

// covers UP-33: the Go Back key where Go Back has nowhere to go leaves the history alone, so a
// later selection can still go back.
#[gpui_kit::test]
async fn go_back_with_nowhere_to_go_keeps_the_history(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    start_history_here(cx, &t);
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "pods", "namespace": "demo", "name": "api"}),
    )
    .unwrap();
    t.dispatch(cx, "resource_list::CloseDetail", serde_json::Value::Null)
        .unwrap();
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    assert!(t.available(cx).contains(&"workspace::GoBack"));
    t.focus_workspace(cx);
    t.press_key_of(cx, "workspace::GoBack");
    assert_eq!(t.selected(cx), None, "back to the bare list");
}

// covers UP-33, UP-55: on a protected cluster the sidebar's cursor ring leaves its lock button
// where it was, and the lock stays reachable from the keyboard: from the sidebar, the palette
// unlocks the cluster, asking first.
#[gpui_kit::test]
async fn the_lock_stays_reachable_from_the_sidebar(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{alpha_and_beta, open_workspace_with};

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    let lock = |cx: &mut TestAppContext| {
        t.find(cx, "lock-kind-alpha")
            .expect("kind-alpha's lock button is drawn")
            .bounds()
    };
    t.focus_workspace(cx);
    let before = lock(cx);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-alpha"));
    assert_eq!(lock(cx), before, "the ring moved the lock button");

    t.press_key_of(cx, "palette::ToggleCommandPalette");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .palette_view()
            .is_some_and(|p| !p.read(cx).view_state().rows.is_empty())
    })
    .await;
    t.type_text(cx, "unlock cluster");
    t.press(cx, "enter");
    t.type_text(cx, "kind-alpha");
    t.press(cx, "enter");
    cx.wait_for(t.window, WAIT, move |window, cx| {
        gpui_kit::component::WindowExt::has_active_dialog(window, cx)
    })
    .await;
    assert!(t.has_dialog(cx), "Unlock asks first, naming the server");
}

// covers UP-33: Enter on the kind already open in the navigation puts focus in its list, as
// opening it did.
#[gpui_kit::test]
async fn enter_on_the_open_kind_focuses_its_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.focus_workspace(cx);
    tab_to(cx, &t, Focus::Navigation);
    assert_eq!(focus(cx, &t), Focus::Navigation);
    assert_eq!(nav_cursor(&nav(cx, &t)).as_deref(), Some("kind:pods"));
    t.press(cx, "enter");
    assert_eq!(focus(cx, &t), Focus::List);
}

// covers UP-33: the sidebar's cursor brings its cluster into view: moving past the last row
// shown scrolls the clusters.
#[gpui_kit::test]
async fn the_sidebar_cursor_scrolls_into_view(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{kubeconfig_yaml, open_workspace_with};

    let dir = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..40).map(|i| format!("ctx{i:02}")).collect();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let contexts: Vec<(&str, &str)> = names
            .iter()
            .map(|n| (n.as_str(), servers.refused.as_str()))
            .collect();
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    let shown = |cx: &mut TestAppContext, name: &str| {
        t.find(cx, format!("cluster-{name}"))
            .is_some_and(|row| row.visible())
    };
    assert!(
        !shown(cx, "ctx35"),
        "the window shows only the first clusters"
    );
    t.focus_workspace(cx);
    t.press(cx, "tab");
    for _ in 0..35 {
        t.press(cx, "down");
    }
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("ctx35"));
    assert!(
        shown(cx, "ctx35"),
        "the cursor's row was not brought into view"
    );
}

// covers UP-33: Tab to the list or the detail pane rings the pane with the focus ring, and the
// ring goes with focus; a click on a row still reaches the row under it.
#[gpui_kit::test]
async fn the_list_and_the_detail_pane_show_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    pods_with_detail(cx, &t).await;
    let rings = |cx: &mut TestAppContext| {
        (
            t.find(cx, "list-focus-ring").is_some(),
            t.find(cx, "detail-focus-ring").is_some(),
        )
    };
    t.focus_workspace(cx);
    assert_eq!(rings(cx), (false, false));
    tab_to(cx, &t, Focus::List);
    assert_eq!(focus(cx, &t), Focus::List);
    assert_eq!(rings(cx), (true, false));
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Detail);
    assert_eq!(rings(cx), (false, true));
    t.press(cx, "tab");
    assert_eq!(rings(cx), (false, false));
    // The ring is drawn over the list's edge, not over its rows' clicks.
    t.press(cx, "shift-tab");
    t.press(cx, "shift-tab");
    assert_eq!(rings(cx), (true, false));
    t.click(cx, "row-uid-api");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
}

// covers #1259: Tab steps through saved sets alongside the other sidebar buttons in visual order,
// Shift-Tab walks back the same way, Enter still activates the focused button, and Connect to
// Selected Cluster works from a focused sidebar button.
#[gpui_kit::test]
async fn tab_reaches_sidebar_buttons_and_activate_selected_cluster_works_there(
    cx: &mut TestAppContext,
) {
    use flint_core::cluster_sets::ClusterSet;
    use flint_core::settings::ClusterPin;
    use gpui_kit::test::TestWindowExt as _;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let pins = vec![
        ClusterPin::new("kind-alpha".to_owned(), "https://alpha.invalid".to_owned()),
        ClusterPin::new("kind-beta".to_owned(), "https://beta.invalid".to_owned()),
    ];
    t.workspace.update(cx, |ws, cx| {
        ws.sets.saved = vec![ClusterSet::new("prod", pins).unwrap()];
        cx.notify();
    });
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    t.focus_workspace(cx);

    let buttons = [
        "open-home",
        "open-recordings",
        "open-set-prod",
        "toggle-cluster-picking",
        "open-settings",
    ];
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::Sidebar);
    t.press(cx, "tab");
    assert_eq!(focus(cx, &t), Focus::ClusterFilter);
    for id in buttons {
        t.press(cx, "tab");
        assert_eq!(
            t.find(cx, id).unwrap().focused(),
            Some(true),
            "Tab reaches {id}"
        );
    }
    // Shift-Tab steps back through the same buttons in reverse.
    for id in buttons.into_iter().rev().skip(1) {
        t.press(cx, "shift-tab");
        assert_eq!(
            t.find(cx, id).unwrap().focused(),
            Some(true),
            "Shift-Tab returns to {id}"
        );
    }

    // Focus open-settings via Tab: Enter opens Settings (not a cluster), and
    // ActivateSelectedCluster connects to the selected cluster.
    for _ in 0..4 {
        t.press(cx, "tab");
    }
    assert_eq!(t.find(cx, "open-settings").unwrap().focused(), Some(true));
    t.press(cx, "enter");
    assert!(t.workspace.read_with(cx, |ws, _| ws.settings_page.open));
    assert_eq!(
        t.workspace
            .read_with(cx, |ws, _| ws.shown_cluster().map(str::to_owned)),
        None,
        "Enter on Settings did not connect to a cluster"
    );
    t.press(cx, "escape");
    assert!(!t.workspace.read_with(cx, |ws, _| ws.settings_page.open));

    // Tab back to open-settings and invoke Connect to Selected Cluster.
    t.focus_workspace(cx);
    for _ in 0..7 {
        t.press(cx, "tab");
    }
    assert_eq!(t.find(cx, "open-settings").unwrap().focused(), Some(true));
    assert_eq!(sidebar_cursor(cx, &t).as_deref(), Some("kind-alpha"));
    t.dispatch(
        cx,
        "sidebar::ActivateSelectedCluster",
        serde_json::Value::Null,
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-alpha")
    })
    .await;
}

// covers #1259: while picking clusters for a set, Tab and Shift-Tab scroll the sidebar's cluster
// list so the focused checkbox is always visible, including when wrapping around to the first or
// last checkbox.
#[gpui_kit::test]
async fn tab_scrolls_sidebar_list_to_focused_pick_checkbox(cx: &mut TestAppContext) {
    use gpui_kit::px;

    use crate::ui::support_tests::{kubeconfig_yaml, open_workspace_with};

    const CLUSTERS: usize = 25;
    let names: Vec<String> = (0..CLUSTERS).map(|i| format!("cluster-{i:02}")).collect();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), {
        let names = names.clone();
        move |dir, servers| {
            let kubeconfig = dir.join("kubeconfig");
            let entries: Vec<(&str, &str)> = names
                .iter()
                .map(|name| (name.as_str(), servers.silent.as_str()))
                .collect();
            std::fs::write(&kubeconfig, kubeconfig_yaml(&entries)).unwrap();
            vec![kubeconfig]
        }
    })
    .await;

    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", json!(null))
        .unwrap();
    let first_id = format!("pick-{}", names[0]);
    let last_id = format!("pick-{}", names[CLUSTERS - 1]);

    // Confirm the cluster list actually overflows before Tabbing.
    let list_view = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.sidebar_scroll.bounds())
    };
    let scroll_y = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.sidebar_scroll.offset().y)
    };
    let initial_last = t.find(cx, last_id.clone()).unwrap().bounds();
    let view = list_view(cx);
    assert!(
        initial_last.bottom() > view.bottom(),
        "expected {last_id} ({initial_last:?}) to start below {view:?}"
    );
    assert_eq!(scroll_y(cx), px(0.));

    let assert_visible = |cx: &mut TestAppContext, id: &str| {
        let box_el = t.find(cx, id.to_owned()).unwrap();
        assert_eq!(box_el.focused(), Some(true), "expected focus on {id}");
        let at = box_el.bounds();
        let view = list_view(cx);
        assert!(
            at.top() >= view.top() - px(1.) && at.bottom() <= view.bottom() + px(1.),
            "{id} at {at:?} is outside {view:?}"
        );
    };

    // Tab into the sidebar and through every pick checkbox down to the last one below the fold.
    t.focus_workspace(cx);
    for _ in 0..3 {
        t.press(cx, "tab");
    }
    for name in &names {
        t.press(cx, "tab");
        assert_visible(cx, &format!("pick-{name}"));
    }
    let scrolled_down = scroll_y(cx);
    assert!(
        scrolled_down < px(0.),
        "sidebar list should have scrolled down; offset is {scrolled_down:?}"
    );

    // Continue Tabbing until focus wraps around back to the first checkbox: it scrolls back up.
    let mut wrapped_to_first = false;
    for _ in 0..30 {
        t.press(cx, "tab");
        if t.find(cx, first_id.clone()).unwrap().focused() == Some(true) {
            wrapped_to_first = true;
            break;
        }
    }
    assert!(wrapped_to_first, "Tab did not wrap back to {first_id}");
    assert_visible(cx, &first_id);
    assert!(
        scroll_y(cx) > scrolled_down,
        "sidebar list should have scrolled back up; offset is {:?} (was {scrolled_down:?})",
        scroll_y(cx)
    );

    // Shift-Tab backwards until focus wraps to the last checkbox: it scrolls back down.
    let mut wrapped_to_last = false;
    for _ in 0..30 {
        t.press(cx, "shift-tab");
        if t.find(cx, last_id.clone()).unwrap().focused() == Some(true) {
            wrapped_to_last = true;
            break;
        }
    }
    assert!(wrapped_to_last, "Shift-Tab did not wrap to {last_id}");
    assert_visible(cx, &last_id);
    assert!(
        scroll_y(cx) < px(0.),
        "sidebar list should have scrolled down on Shift-Tab wrap; offset is {:?}",
        scroll_y(cx)
    );
}

// covers #1343: Next Problem and Previous Problem step through problems across two watched
// clusters in severity order (wrapping at either end) and open each problem's object.
#[gpui_kit::test]
async fn next_problem_moves_through_problems_on_two_watched_clusters_in_severity_order(
    cx: &mut TestAppContext,
) {
    use std::sync::Arc;

    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    use flint_core::{ConnectionState, Event, ServerVersion};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let watch_view = || KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: true,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
    };
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(
            [
                ("kind-alpha".to_owned(), watch_view()),
                ("kind-beta".to_owned(), watch_view()),
            ]
            .into(),
        );
        cx.notify();
    });

    let make_card = |cluster: &str, problem: Problem| {
        let server = t.workspace.read_with(cx, |ws, cx| {
            ws.cluster_summary(cluster, cx)
                .and_then(|s| s.info.server.clone())
                .unwrap()
        });
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        snapshot.cluster = cluster.into();
        snapshot.problems = vec![problem].into();
        snapshot.unchecked.clear();
        for (_, check) in &mut snapshot.kinds {
            *check = KindCheck::Current;
        }
        snapshot.recount_problems();
        snapshot.counts = *snapshot.objects.counts();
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
                    server,
                    thresholds: Default::default(),
                },
                status: KeepWatching::Watching,
                latest_alert: None,
            }],
            jiff::Timestamp::now(),
        )
        .remove(0);
        card.card.feed = None;
        card
    };

    // kind-alpha is first in sidebar order with a Warning; kind-beta is second with a Critical.
    // Severity order must visit kind-beta's Critical first, then kind-alpha's Warning.
    let alpha_warning = make_card(
        "kind-alpha",
        Problem {
            id: ProblemId {
                cluster: "kind-alpha".into(),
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
            affected: 0,
            reason: None,
            since: None,
        },
    );
    let beta_critical = make_card(
        "kind-beta",
        Problem {
            id: ProblemId {
                cluster: "kind-beta".into(),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Container {
                    namespace: "demo".into(),
                    pod: "crasher".into(),
                    pod_uid: None,
                    container: "app".into(),
                },
            },
            owner: None,
            owner_known: true,
            affected: 0,
            reason: None,
            since: None,
        },
    );
    t.workspace.update(cx, |ws, cx| {
        ws.show_home_cards_for_test(vec![alpha_warning, beta_critical], cx)
    });
    cx.run_until_parked();

    let show_connected = |cx: &mut TestAppContext, cluster: &str| {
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
        t.feed(
            cx,
            Event::DiscoveryChanged {
                cluster: cluster.into(),
                generation: crate::ui::support_tests::CURRENT_GENERATION,
                discovery: Some(Arc::new(crate::ui::support_tests::discovery(
                    standard_sections(),
                ))),
                error: None,
            },
        );
    };

    let step_and_expect = async |cx: &mut TestAppContext,
                                 action: &str,
                                 expected_cluster: &'static str,
                                 expected_kind: KindId,
                                 expected_name: &'static str| {
        // A key finds the actions the last drawn frame handles.
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        t.press_key_of(cx, action);
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).home.activations_out == 0
        })
        .await;
        if t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
        {
            show_connected(cx, expected_cluster);
            cx.run_until_parked();
        }
        t.workspace.read_with(cx, |ws, cx| {
            assert!(!ws.problem_waiting_for_test());
            assert_eq!(
                ws.shown_cluster(),
                Some(expected_cluster),
                "error: {:?} for {action}",
                ws.action_error
            );
            let list = ws
                .list
                .as_ref()
                .expect("opened problem's resource list")
                .read(cx);
            assert_eq!(list.kind(), &expected_kind);
            assert_eq!(
                list.pending_object(),
                Some(&(Some("demo".to_owned()), expected_name.to_owned()))
            );
        });
    };

    // 1. First Next Problem opens the Critical problem on kind-beta.
    step_and_expect(
        cx,
        "workspace::NextProblem",
        "kind-beta",
        KindId::pods(),
        "crasher",
    )
    .await;
    // 2. Second Next Problem moves to the Warning problem on kind-alpha.
    step_and_expect(
        cx,
        "workspace::NextProblem",
        "kind-alpha",
        KindId::new("apps", "deployments"),
        "web",
    )
    .await;
    // 3. Third Next Problem wraps back to the Critical problem on kind-beta.
    step_and_expect(
        cx,
        "workspace::NextProblem",
        "kind-beta",
        KindId::pods(),
        "crasher",
    )
    .await;
    // 4. Previous Problem wraps backward to the Warning problem on kind-alpha.
    step_and_expect(
        cx,
        "workspace::PreviousProblem",
        "kind-alpha",
        KindId::new("apps", "deployments"),
        "web",
    )
    .await;
}

// covers #1343: multiple failing containers in one standalone Pod produce separate rows for the
// same object; Next Problem and Previous Problem skip rows targeting the currently open object
// instead of getting stuck reopening it.
#[gpui_kit::test]
async fn next_problem_skips_duplicate_rows_for_the_same_pod(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    use flint_core::{ConnectionState, Event, ServerVersion};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let watch_view = KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: true,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
    };
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test([("kind-alpha".to_owned(), watch_view)].into());
        cx.notify();
    });

    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|s| s.info.server.clone())
            .unwrap()
    });
    let container_problem = |container: &str| Problem {
        id: ProblemId {
            cluster: "kind-alpha".into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "demo".into(),
                pod: "crasher".into(),
                pod_uid: None,
                container: container.into(),
            },
        },
        owner: None,
        owner_known: true,
        affected: 0,
        reason: None,
        since: None,
    };
    let deployment_problem = Problem {
        id: ProblemId {
            cluster: "kind-alpha".into(),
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
        affected: 0,
        reason: None,
        since: None,
    };
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-alpha".into();
    snapshot.problems = vec![
        container_problem("app"),
        container_problem("sidecar"),
        deployment_problem,
    ]
    .into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.counts = *snapshot.objects.counts();
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: "kind-alpha".into(),
                shown: "kind-alpha".into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server,
                thresholds: Default::default(),
            },
            status: KeepWatching::Watching,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    card.card.feed = None;
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![card], cx));
    cx.run_until_parked();

    let step_and_expect = async |cx: &mut TestAppContext,
                                 action: &str,
                                 expected_kind: KindId,
                                 expected_name: &'static str| {
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        t.press_key_of(cx, action);
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).home.activations_out == 0
        })
        .await;
        if t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
        {
            t.feed(
                cx,
                Event::ConnectionChanged {
                    cluster: "kind-alpha".into(),
                    state: ConnectionState::Connected(ServerVersion {
                        git_version: "v1.33.1".into(),
                        platform: "linux/arm64".into(),
                    }),
                },
            );
            t.feed(
                cx,
                Event::DiscoveryChanged {
                    cluster: "kind-alpha".into(),
                    generation: crate::ui::support_tests::CURRENT_GENERATION,
                    discovery: Some(Arc::new(crate::ui::support_tests::discovery(
                        standard_sections(),
                    ))),
                    error: None,
                },
            );
            cx.run_until_parked();
        }
        t.workspace.read_with(cx, |ws, cx| {
            let list = ws
                .list
                .as_ref()
                .expect("opened problem's resource list")
                .read(cx);
            assert_eq!(list.kind(), &expected_kind);
            assert_eq!(
                list.pending_object(),
                Some(&(Some("demo".to_owned()), expected_name.to_owned()))
            );
        });
    };

    step_and_expect(cx, "workspace::NextProblem", KindId::pods(), "crasher").await;
    step_and_expect(
        cx,
        "workspace::NextProblem",
        KindId::new("apps", "deployments"),
        "web",
    )
    .await;
    step_and_expect(cx, "workspace::NextProblem", KindId::pods(), "crasher").await;
    step_and_expect(
        cx,
        "workspace::PreviousProblem",
        KindId::new("apps", "deployments"),
        "web",
    )
    .await;
}

// covers #1343: stepping from a failing Pod to a failed Helm release on the same cluster leaves
// the Pod selected, yet the next step recognises the Helm release as current and advances.
#[gpui_kit::test]
async fn next_problem_advances_past_helm_release_when_pod_remains_selected(
    cx: &mut TestAppContext,
) {
    use std::sync::Arc;

    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
    use flint_core::problems::{
        HelmIssue, Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind,
    };
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    use flint_core::{ConnectionState, Event, ServerVersion};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let watch_view = || KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: true,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
    };
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(
            [
                ("kind-alpha".to_owned(), watch_view()),
                ("kind-beta".to_owned(), watch_view()),
            ]
            .into(),
        );
        cx.notify();
    });

    let make_card = |cluster: &str, problems: Vec<Problem>| {
        let server = t.workspace.read_with(cx, |ws, cx| {
            ws.cluster_summary(cluster, cx)
                .and_then(|s| s.info.server.clone())
                .unwrap()
        });
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        snapshot.cluster = cluster.into();
        snapshot.problems = problems.into();
        snapshot.unchecked.clear();
        for (_, check) in &mut snapshot.kinds {
            *check = KindCheck::Current;
        }
        snapshot.recount_problems();
        snapshot.counts = *snapshot.objects.counts();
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
                    server,
                    thresholds: Default::default(),
                },
                status: KeepWatching::Watching,
                latest_alert: None,
            }],
            jiff::Timestamp::now(),
        )
        .remove(0);
        card.card.feed = None;
        card
    };

    let alpha_card = make_card(
        "kind-alpha",
        vec![
            Problem {
                id: ProblemId {
                    cluster: "kind-alpha".into(),
                    kind: ProblemKind::CrashLoop,
                    subject: ProblemSubject::Container {
                        namespace: "demo".into(),
                        pod: "crasher".into(),
                        pod_uid: None,
                        container: "app".into(),
                    },
                },
                owner: None,
                owner_known: true,
                affected: 0,
                reason: None,
                since: None,
            },
            Problem {
                id: ProblemId {
                    cluster: "kind-alpha".into(),
                    kind: ProblemKind::HelmRelease(HelmIssue::Failed),
                    subject: ProblemSubject::HelmRelease {
                        namespace: "demo".into(),
                        name: "shop".into(),
                    },
                },
                owner: None,
                owner_known: true,
                affected: 0,
                reason: None,
                since: None,
            },
        ],
    );
    let beta_card = make_card(
        "kind-beta",
        vec![Problem {
            id: ProblemId {
                cluster: "kind-beta".into(),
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
            affected: 0,
            reason: None,
            since: None,
        }],
    );
    t.workspace.update(cx, |ws, cx| {
        ws.show_home_cards_for_test(vec![alpha_card, beta_card], cx)
    });
    cx.run_until_parked();

    let show_connected = |cx: &mut TestAppContext, cluster: &str| {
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
        t.feed(
            cx,
            Event::DiscoveryChanged {
                cluster: cluster.into(),
                generation: crate::ui::support_tests::CURRENT_GENERATION,
                discovery: Some(Arc::new(crate::ui::support_tests::discovery(
                    standard_sections(),
                ))),
                error: None,
            },
        );
    };

    let step = async |cx: &mut TestAppContext, cluster: &str| {
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        t.press_key_of(cx, "workspace::NextProblem");
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).home.activations_out == 0
        })
        .await;
        if t.workspace
            .read_with(cx, |ws, _| ws.problem_waiting_for_test())
        {
            show_connected(cx, cluster);
            cx.run_until_parked();
        }
    };

    // 1. Opens the Critical Pod on kind-alpha.
    step(cx, "kind-alpha").await;
    t.workspace.read_with(cx, |ws, cx| {
        let list = ws.list.as_ref().expect("pod list").read(cx);
        assert_eq!(list.kind(), &KindId::pods());
        assert_eq!(
            list.pending_object(),
            Some(&(Some("demo".to_owned()), "crasher".to_owned()))
        );
    });

    // 2. Opens the failed Helm release on kind-alpha while the Pod remains selected.
    step(cx, "kind-alpha").await;
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
        assert!(ws.dock_view().read(cx).active_helm().is_some());
    });

    // 3. Advances to the next problem on kind-beta instead of reopening the Helm release.
    step(cx, "kind-beta").await;
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.shown_cluster(), Some("kind-beta"));
        let list = ws.list.as_ref().expect("deployment list").read(cx);
        assert_eq!(list.kind(), &KindId::new("apps", "deployments"));
        assert_eq!(
            list.pending_object(),
            Some(&(Some("demo".to_owned()), "web".to_owned()))
        );
    });
}
