//! View tests for the row menu on a cluster set's rows (#1000): opened by a right-click or the
//! keys on the row's own cluster, closed when the row leaves, and bound to the member's
//! connection.

use std::sync::atomic::Ordering;

use gpui_kit::test::ClickOptions;
use gpui_kit::{MouseButton, SharedString, TestAppContext, point, px};

use super::*;
use crate::ui::row_menu::{RowActions, shown_row_actions};
use crate::ui::view_state::MenuState;

/// Right-clicks the set's row of `cluster` and waits for its menu.
async fn right_click_set_row(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    let row = SharedString::from(row_id(cluster, "uid-web"));
    // Near the row's left edge: with usage columns the row is wider than the list shows, and
    // its centre can be under the detail.
    let near_name = ClickOptions::new()
        .with_button(MouseButton::Right)
        .with_offset(point(px(40.), px(8.)));
    cx.update_window(t.window, |_, window, cx| {
        window.click_with_options(row, near_name, cx)
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_some()
    })
    .await;
    draw(cx, t);
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

/// The open menu, as the window's state reports it.
fn menu_state(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<MenuState> {
    draw(cx, t);
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx).menu)
    })
    .unwrap()
}

/// The row the set's open menu is on, as `cluster/uid`.
fn open_menu_row(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        let list = ws.sets.running.as_ref()?.list.read(cx);
        list.open_row_menu()
            .map(|id| format!("{}/{}", id.cluster, id.uid))
    })
}

fn shown(cx: &mut TestAppContext) -> RowActions {
    cx.update(|cx| shown_row_actions(cx))
        .expect("a row menu was built")
}

// A right-click on a set's row selects that row, on its own cluster, and opens its menu there:
// the menu is named by cluster and uid, its reads are bound to the member's admitted server,
// and what a set's row cannot do stays disabled with the reason.
#[gpui_kit::test]
async fn a_right_click_opens_a_set_rows_menu_on_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    // Another row first: the right-click moves the selection, as on a single cluster's list.
    select_row(cx, t, "kind-alpha");
    assert_eq!(detail_cluster(cx, t).as_deref(), Some("kind-alpha"));

    right_click_set_row(cx, t, "kind-beta").await;
    assert_eq!(detail_cluster(cx, t).as_deref(), Some("kind-beta"));
    assert_eq!(open_menu_row(cx, t).as_deref(), Some("kind-beta/uid-web"));
    let menu = menu_state(cx, t).expect("the row's menu");
    assert_eq!(menu.owner.as_deref(), Some("row-menu-kind-beta/uid-web"));
    let entry = |label: &str| {
        menu.entries
            .iter()
            .find(|e| e.label == label)
            .unwrap_or_else(|| panic!("no {label} in {:?}", menu.entries))
            .clone()
    };
    assert!(entry("Copy Name").enabled);
    assert!(entry("Show Pods").enabled);

    // Bound to the member it was read on: its admitted server and that connection.
    let actions = shown(cx);
    let show_pods = actions.show_pods.expect("a workload's Show Pods");
    assert_eq!(show_pods.action.cluster, "kind-beta");
    assert_eq!(show_pods.action.server, row.beta_url);
    let pin = t
        .workspace
        .read_with(cx, |ws, cx| ws.row_pin("kind-beta", cx))
        .expect("the member is on its admitted server");
    assert_eq!(show_pods.action.pin(), pin);
}

// Shift-F10 on the rows opens the selected set row's menu, as a right-click does.
#[gpui_kit::test]
async fn shift_f10_opens_the_selected_set_rows_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    select_row(cx, &t, "kind-alpha");
    let focus = t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        run.list.read(cx).focus_handle().clone()
    });
    cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
        .unwrap();
    draw(cx, &t);
    assert!(t.available(cx).contains(&"resource_list::ShowRowMenu"));

    t.press(cx, "shift-f10");
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_some()
    })
    .await;
    assert_eq!(open_menu_row(cx, &t).as_deref(), Some("kind-alpha/uid-web"));
    let menu = menu_state(cx, &t).expect("the row's menu");
    assert_eq!(menu.owner.as_deref(), Some("row-menu-kind-alpha/uid-web"));
    assert!(menu.entries.iter().any(|e| e.label == "Copy Name"));

    t.press(cx, "escape");
    draw(cx, &t);
    assert_eq!(open_menu_row(cx, &t), None);
}

// The menu acts on its row: once the row leaves the list, the menu closes.
#[gpui_kit::test]
async fn a_set_rows_menu_closes_when_its_row_leaves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    right_click_set_row(cx, &t, "kind-beta").await;
    assert_eq!(open_menu_row(cx, &t).as_deref(), Some("kind-beta/uid-web"));

    // The other member's row of the same uid stays; this one goes.
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.feed_member(pods_of("kind-beta", &[]), window, cx);
        })
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_none()
    })
    .await;
    draw(cx, &t);
    assert_eq!(open_menu_row(cx, &t), None);
    assert!(
        t.find(cx, row_id("kind-alpha", "uid-web")).is_some(),
        "the other member's row of that uid stays"
    );
}

// A member re-pointed at another server while its row's menu is open: the menu closes, the
// binding it was opened with is refused, and nothing reaches either server.
#[gpui_kit::test]
async fn a_set_rows_menu_refuses_its_binding_once_the_member_is_repointed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    right_click_set_row(cx, t, "kind-beta").await;
    let pin = shown(cx)
        .show_pods
        .expect("a workload's Show Pods")
        .action
        .pin();

    let (_url, replacement, _api) = repoint_beta(cx, dir.path(), &row).await;
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_none()
    })
    .await;
    draw(cx, t);
    assert_eq!(open_menu_row(cx, t), None, "the menu closed");
    let (now, why) = t.workspace.read_with(cx, |ws, cx| {
        (
            ws.row_pin("kind-beta", cx),
            ws.row_pin_changed("kind-beta", &pin, cx),
        )
    });
    assert_ne!(
        now.as_ref(),
        Some(&pin),
        "no longer the member's connection"
    );
    let why = why.expect("the menu's binding is refused");
    assert!(why.contains("has changed"), "{why}");
    assert_eq!(replacement.load(Ordering::SeqCst), 0, "the replacement");
    assert_eq!(row.beta_writes.load(Ordering::SeqCst), 0, "the old server");
}

// In a narrow window a row pressed for its menu (a right-click or a long press) keeps the list,
// which hosts the menu, in front of the row's detail; a plain click brings the detail forward.
// While the detail is alone in front, Show Row Menu is not offered: its menu would not show.
#[gpui_kit::test]
async fn a_narrow_set_keeps_the_list_in_front_for_a_rows_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    let (workspace, window) = (t.workspace.clone(), t.window);
    cx.simulate_window_resize(
        window,
        gpui_kit::size(gpui_kit::px(600.), gpui_kit::px(500.)),
    );
    draw(cx, &t);
    assert!(
        workspace.read_with(cx, |ws, _| ws.narrow),
        "a narrow window"
    );
    let press = |cluster: &'static str, for_menu: bool, cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                let list = ws.sets.running.as_ref().unwrap().list.clone();
                if for_menu {
                    list.update(cx, |_, cx| cx.emit(CombinedListEvent::MenuPressed));
                }
                let id = flint_core::combined::CombinedRowId {
                    cluster: cluster.into(),
                    uid: "uid-web".into(),
                };
                list.update(cx, |list, cx| list.reselect(&id, window, cx));
            })
        })
        .unwrap();
        draw(cx, &t);
        workspace.read_with(cx, |ws, _| (ws.detail.is_some(), ws.list_in_front))
    };
    assert_eq!(
        press("kind-beta", true, cx),
        (true, true),
        "a press for the menu"
    );
    assert_eq!(
        press("kind-alpha", false, cx),
        (true, false),
        "a plain selection"
    );

    let offered = |list_in_front: bool, cx: &mut TestAppContext| {
        workspace.update(cx, |ws, _| ws.list_in_front = list_in_front);
        t.available(cx).contains(&"resource_list::ShowRowMenu")
    };
    assert!(!offered(false, cx), "the detail is alone in front");
    assert!(offered(true, cx), "the list is in front");
}

// A right-click that opens a row's detail for the first time keeps the detail out of the layout
// while the menu is open, so the rows do not move under it; the detail takes its room when the
// menu closes.
#[gpui_kit::test]
async fn a_set_rows_menu_does_not_reflow_the_list_under_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    draw(cx, &t);
    assert_eq!(detail_cluster(cx, &t), None, "no detail open");
    let row = SharedString::from(row_id("kind-beta", "uid-web"));
    let bounds = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, _| window.find(row.clone()).bounds())
            .unwrap()
    };
    let before = bounds(cx);

    right_click_set_row(cx, &t, "kind-beta").await;
    assert_eq!(detail_cluster(cx, &t).as_deref(), Some("kind-beta"));
    assert_eq!(bounds(cx), before, "the list stays put under the menu");

    // Closing the menu gives the detail its room.
    t.press(cx, "escape");
    draw(cx, &t);
    assert!(menu_state(cx, &t).is_none(), "the menu closed");
    let beside = bounds(cx);
    assert_ne!(beside, before, "the detail takes its room");

    // A menu the keys open keeps the detail's room: it is no right-click's.
    t.press(cx, "shift-f10");
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_some()
    })
    .await;
    draw(cx, &t);
    assert_eq!(bounds(cx), beside, "the detail stays beside the list");
}

// A kind switch reuses the combined list entity. With neither kind showing detail, its kind
// still distinguishes the new location when the earlier Show Pods read finishes.
#[gpui_kit::test]
async fn a_late_show_pods_answer_keeps_the_new_set_list(cx: &mut TestAppContext) {
    use crate::ui::detail::TestPodLister;
    use flint_core::{Freshness, WorkloadPod};

    let dir = tempfile::tempdir().unwrap();
    let row = open_beta_row(cx, dir.path()).await;
    let t = &row.t;
    right_click_set_row(cx, t, "kind-beta").await;
    let action = shown(cx).show_pods.unwrap().action;
    t.press(cx, "escape");
    let (send, receive) = async_channel::bounded(1);
    cx.update(|cx| {
        cx.set_global(TestPodLister(std::rc::Rc::new(
            move |cluster, ns, _, freshness| {
                if freshness != Freshness::Current {
                    return Box::pin(async { Ok(Vec::new()) });
                }
                assert_eq!((cluster, ns), ("kind-beta", "demo"));
                let receive = receive.clone();
                Box::pin(async move { Ok(vec![receive.recv().await.unwrap()]) })
            },
        )))
    });
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.close_set_detail(cx);
            ws.show_pods(&action, window, cx);
            let nodes = ws.set_object_entry("kind-beta", "nodes", cx).unwrap();
            assert!(ws.show_kind_in_set(&nodes, window, cx));
        })
    })
    .unwrap();
    assert_eq!(send.receiver_count(), 2, "the current read is waiting");
    send.try_send(WorkloadPod {
        name: "web-0".into(),
        uid: Some("web-uid".into()),
        ready: true,
        containers: vec!["app".into()],
        default_container: Some("app".into()),
    })
    .unwrap();
    draw(cx, t);
    t.workspace.read_with(cx, |ws, cx| {
        let run = ws.sets.running.as_ref().unwrap();
        assert_eq!(run.kind, KindId::new("", "nodes"));
        assert!(run.list.read(cx).objects_label().is_none());
    });
}

// A member that lists workloads but not pods says so on the entry, before it is chosen.
#[gpui_kit::test]
async fn show_pods_is_refused_on_a_member_that_lists_no_pods(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_quiet_workspace(cx, dir.path()).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    let blocked = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.show_pods_blocked("kind-beta", cx))
    };
    assert_eq!(blocked(cx), None);
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-beta".into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(Vec::new()))),
            error: None,
        },
    );
    cx.run_until_parked();
    assert_eq!(blocked(cx).as_deref(), Some("kind-beta does not list pods"));
}
