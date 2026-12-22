//! The port-forward actions in the workspace: Forward Port opens the panel on the selected pod,
//! is refused as a shell is, and a change of cluster stops what runs.

use std::collections::BTreeMap;

use flint_core::access::Access;
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::port_forward::{
    DeclaredPort, FakeForward, ForwardFailure, ForwardFailureKind, ForwardRequest, ForwardState,
    ForwardTarget, PortForward,
};
use flint_core::{Command, ObjectDetail};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, ElementId, Entity, SharedString, TestAppContext};
use serde_json::{Value, json};

use crate::ui::closing::Quits;
use crate::ui::detail::access::Gated;
use crate::ui::dock::DockItem as _;
use crate::ui::port_forward_view::PortForwardsView;
use crate::ui::registry::ActionError;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, alpha_and_beta, open_workspace, open_workspace_with,
};
use crate::ui::view_state::DialogState;
use crate::ui::view_state::Focus;
use crate::ui::workspace::forwards::Confirmed;

async fn show_web(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    let detail = t.detail(cx).expect("the detail pane is open");
    let pod = ObjectDetail {
        object: json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {"containers": [{"name": "app", "ports": [
                {"name": "http", "containerPort": 8080}
            ]}]},
            "status": {"phase": "Running"}
        }),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| d.show_fetched(pod, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

/// Saves Keep Watching on for kind-alpha, so leaving it ends no forward and asks nothing.
fn keep_alpha_watched(cx: &mut TestAppContext, t: &TestWorkspace) {
    let view = watched_view(KeepWatching::Watching);
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(BTreeMap::from([("kind-alpha".to_owned(), view)]));
        cx.notify();
    });
}

/// A cluster saved on, in `status`.
fn watched_view(status: KeepWatching) -> KeepWatchView {
    KeepWatchView {
        status,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn panel(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<Entity<PortForwardsView>> {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).forwards().cloned())
}

fn request() -> ForwardRequest {
    request_on("kind-alpha")
}

fn request_on(cluster: &str) -> ForwardRequest {
    ForwardRequest {
        cluster: cluster.into(),
        namespace: "demo".into(),
        target: ForwardTarget::Pod("web".into()),
        remote_port: 8080,
        local_port: None,
        server: None,
        uid: None,
        on: None,
    }
}

fn adopt_forward(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<PortForwardsView>,
    forward: PortForward,
) -> u64 {
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| v.adopt_for_tests(forward, window, cx))
    })
    .unwrap()
}

fn click_menu_item(cx: &mut TestAppContext, t: &TestWorkspace, ix: usize) {
    cx.update_window(t.window, |_, window, cx| {
        window.within("popup-menu").click(ix, cx)
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn keys_select_a_forward_and_open_its_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (first, first_fake) = FakeForward::new(request());
    let (second, second_fake) = FakeForward::new(request());
    first_fake.listen(18081);
    second_fake.listen(18082);
    let first = adopt_forward(cx, &t, &view, first);
    let second = adopt_forward(cx, &t, &view, second);

    let panel_focus = view.read_with(cx, |v, _| v.tab_focus());
    cx.update_window(t.window, |_, window, cx| {
        window.focus(&panel_focus, cx);
        window.render_frame(cx);
    })
    .unwrap();
    let action = "resource_list::ShowRowMenu";
    assert!(!t.available(cx).contains(&action));
    for key in ["shift-f10", "menu"] {
        t.press(cx, key);
        assert!(t.find(cx, "popup-menu").is_none());
    }

    for (key, selected) in [
        ("down", first),
        ("end", second),
        ("home", first),
        ("down", second),
        ("up", first),
        ("down", second),
    ] {
        t.press(cx, key);
        let row = t.find(cx, ("forward-row", selected)).unwrap();
        assert_eq!(row.selected(), Some(true), "{key} selects {selected}");
        assert_eq!(row.focused(), Some(true));
    }
    assert_eq!(
        t.find(cx, ("forward-row", first)).unwrap().selected(),
        Some(false)
    );
    assert!(t.available(cx).contains(&action));

    let menu_id = ElementId::from(SharedString::from(format!("forward-row-menu-{second}")));
    for key in ["shift-f10", "menu"] {
        t.press(cx, key);
        let popup = t.find(cx, "popup-menu").expect("the row's menu is drawn");
        assert!(popup.path().contains(&menu_id), "{key}: {popup:?}");
        t.press(cx, "escape");
        assert!(t.find(cx, "popup-menu").is_none());
        assert_eq!(
            t.find(cx, ("forward-row", second)).unwrap().focused(),
            Some(true),
            "Escape goes back to the row"
        );
    }

    for field in ["forward-remote", "forward-local"] {
        t.click(cx, field);
        assert!(!t.available(cx).contains(&action));
        for key in ["shift-f10", "menu"] {
            t.press(cx, key);
            assert!(t.find(cx, "popup-menu").is_none(), "{field} keeps focus");
        }
    }

    t.click(cx, ("forward-row", first));
    assert_eq!(
        t.find(cx, ("forward-row", first)).unwrap().selected(),
        Some(true)
    );
    t.press(cx, "end");
    t.dispatch(cx, action, Value::Null).unwrap();
    assert!(t.find(cx, "popup-menu").unwrap().path().contains(&menu_id));
    click_menu_item(cx, &t, 0);
    assert_eq!(cx.opened_url().as_deref(), Some("http://127.0.0.1:18082"));

    t.press(cx, "menu");
    t.find(cx, "popup-menu").expect("the row's menu reopened");
    click_menu_item(cx, &t, 2);
    assert!(!first_fake.is_stopped());
    assert!(second_fake.is_stopped());
    second_fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    assert!(t.find(cx, ("forward-row", second)).is_some(), "it stays");
    after_a_double_click(cx);
    t.press(cx, "menu");
    click_menu_item(cx, &t, 0);
    assert!(t.find(cx, ("forward-row", second)).is_none(), "dismissed");
}

#[gpui_kit::test]
async fn right_click_selects_the_forward_and_only_offers_live_urls(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    let id = adopt_forward(cx, &t, &view, forward);
    t.wait_for_element(cx, ("forward-row", id)).await;
    assert!(t.find(cx, ("forward-open", id)).is_none());
    cx.update_window(t.window, |_, window, cx| {
        window.right_click(("forward-row", id), cx)
    })
    .unwrap();
    assert_eq!(
        t.find(cx, ("forward-row", id)).unwrap().selected(),
        Some(true)
    );
    cx.update_window(t.window, |_, window, _| {
        let menu = window.within("popup-menu");
        assert_eq!(menu.find(0usize).label(), Some("Stop"));
        assert!(menu.try_find(1usize).is_none());
    })
    .unwrap();
    click_menu_item(cx, &t, 0);
    assert!(fake.is_stopped());
    assert!(t.find(cx, ("forward-row", id)).is_some(), "it stays");
}

// covers UP-70: from the palette's action, the panel opens with the pod and its port.
#[gpui_kit::test]
async fn forward_port_opens_the_panel_on_the_selected_pod(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).expect("the panel opened");
    let (target, remote) = view.read_with(cx, |v, cx| (v.form_target(), v.remote_text(cx)));
    assert_eq!(target.as_deref(), Some("demo/pod/web"));
    assert_eq!(remote, "8080", "its declared port");
}

// covers UP-54: on a protected cluster nothing opens, and the action says why.
#[gpui_kit::test]
async fn forward_port_is_refused_on_a_protected_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let refused = t.dispatch(cx, "detail::ForwardPort", Value::Null);
    assert!(
        matches!(refused, Err(ActionError::NotAvailable(_))),
        "{refused:?}"
    );
    assert!(panel(cx, &t).is_none());
}

// RBAC's clear refusal disables it, as for a shell.
#[gpui_kit::test]
async fn forward_port_is_refused_when_rbac_forbids_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let detail = t.detail(cx).unwrap();
    detail.update(cx, |d, cx| {
        d.set_access_for_tests(Gated::PortForward, Access::Forbidden, cx)
    });
    cx.run_until_parked();
    let why = detail.read_with(cx, |d, _| d.forbidden(Gated::PortForward));
    assert_eq!(
        why.as_deref(),
        Some("your access does not allow get on pods/portforward named web in demo")
    );
    assert!(t.dispatch(cx, "detail::ForwardPort", Value::Null).is_err());
    assert!(panel(cx, &t).is_none());
}

// The core decides which forwards a switch ends (`port_forward_keep` in flint-e2e): the window
// stops none itself, so one on a cluster kept watching goes on, and its row and address stay.
#[gpui_kit::test]
async fn changing_cluster_leaves_the_decision_to_the_core(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_alpha_watched(cx, &t);
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18080);
    let id = adopt_forward(cx, &t, &view, forward);
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, _| v.url(id)).as_deref(),
        Some("http://127.0.0.1:18080")
    );
    assert!(!fake.is_stopped());

    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    )
    .unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).active.as_deref() == Some("kind-beta")
    })
    .await;
    cx.run_until_parked();
    assert!(!fake.is_stopped(), "not stopped by the window");
    assert!(view.read_with(cx, |v, _| v.has_row(id)), "the row stays");
    assert_eq!(
        view.read_with(cx, |v, _| v.url(id)).as_deref(),
        Some("http://127.0.0.1:18080")
    );

    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    assert!(fake.is_stopped());
}

// A target selected outside a set does not start through the set's admitted connection.
#[gpui_kit::test]
async fn a_form_from_before_a_set_is_not_started_in_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    assert!(view.read_with(cx, |v, _| v.form_target().is_some()));

    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    let shown = t
        .workspace
        .read_with(cx, |ws, _| ws.sets.member("kind-alpha").is_some());
    assert!(shown, "kind-alpha is a member now");
    let member = t
        .workspace
        .read_with(cx, |ws, cx| ws.session_member("kind-alpha", cx));
    assert!(matches!(member, Ok(Some(_))), "{member:?}");

    let window = t.window;
    let workspace = t.workspace.clone();
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.start_port_forward(&crate::ui::registry::StartPortForward, window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    let (rows, form) = view.read_with(cx, |v, _| (v.row_labels(), v.form_target()));
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(form, None, "it has to be selected again");
}

// covers UP-70 (#1459): stopping one forward from its row leaves the others, and its own row, with
// Restart on the same target and local port, until it is dismissed.
#[gpui_kit::test]
async fn stop_ends_one_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (first, first_fake) = FakeForward::new(request());
    let (second, second_fake) = FakeForward::new(request());
    first_fake.listen(18081);
    second_fake.listen(18082);
    let id = adopt_bound(cx, &t, &view, first);
    adopt_forward(cx, &t, &view, second);
    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    assert!(first_fake.is_stopped());
    assert!(!second_fake.is_stopped());
    first_fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(rows[0].ends_with(": Stopped"), "{rows:?}");
    assert!(t.find(cx, ("forward-restart", id)).is_some());

    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    let again = row_ids(cx, &view)[0];
    assert_ne!(again, id);
    let port = view.read_with(cx, |v, _| v.asked_local_port(again));
    assert_eq!(port, Some(18081), "the port it had");

    let (third, third_fake) = FakeForward::new(request());
    let id = adopt_forward(cx, &t, &view, third);
    third_fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    assert!(!view.read_with(cx, |v, _| v.has_row(id)), "dismissed");
}

// covers UP-74: a port that says HTTP has the button; any listening port opens from the menu.
#[gpui_kit::test]
async fn only_http_ports_show_the_open_button(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let declared = |name: Option<&str>, app: Option<&str>| DeclaredPort {
        port: 8080,
        name: name.map(Into::into),
        app_protocol: app.map(Into::into),
    };
    let mut ids = Vec::new();
    for (i, d) in [
        declared(Some("http"), None),
        declared(Some("metrics"), Some("https")),
        declared(None, None),
        declared(Some("postgres"), None),
    ]
    .into_iter()
    .enumerate()
    {
        let (forward, fake) = FakeForward::new(request());
        fake.listen(18090 + i as u16);
        ids.push(
            cx.update_window(t.window, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.adopt_declared_for_tests(forward, d, window, cx)
                })
            })
            .unwrap(),
        );
        std::mem::forget(fake);
    }
    let shown: Vec<bool> = ids
        .iter()
        .map(|id| view.read_with(cx, |v, _| v.shows_open_button(*id)))
        .collect();
    assert_eq!(shown, [true, true, false, false]);
    // The menu's action opens an unnamed port at its own address.
    t.dispatch(cx, "port_forward::OpenForwardedPort", json!({"id": ids[2]}))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some("http://127.0.0.1:18092"));
    // The same row's menu offers it: click the item itself.
    t.wait_for_element(cx, ("forward-row", ids[3])).await;
    cx.update_window(t.window, |_, window, cx| {
        window.right_click(("forward-row", ids[3]), cx)
    })
    .unwrap();
    cx.update_window(t.window, |_, window, _| {
        assert_eq!(
            window.within("popup-menu").find(0usize).label(),
            Some("Open in Browser")
        );
    })
    .unwrap();
    click_menu_item(cx, &t, 0);
    assert_eq!(cx.opened_url().as_deref(), Some("http://127.0.0.1:18093"));
}

/// The panel open with `count` listening forwards, each with its fake.
fn adopt(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<PortForwardsView>,
    count: u16,
) -> Vec<FakeForward> {
    adopt_on(cx, t, view, "kind-alpha", count)
}

/// [`adopt`], started on `cluster` at the server it is on now.
fn adopt_on(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<PortForwardsView>,
    cluster: &str,
    count: u16,
) -> Vec<FakeForward> {
    let server = t
        .workspace
        .read_with(cx, |ws, cx| ws.shown_server(cluster, cx));
    (0..count)
        .map(|n| {
            let mut request = request_on(cluster);
            request.server = Some(server.clone());
            let (forward, fake) = FakeForward::new(request);
            fake.listen(18090 + n);
            adopt_forward(cx, t, view, forward);
            fake
        })
        .collect()
}

async fn shown_dialog(cx: &mut TestAppContext, t: &TestWorkspace) -> DialogState {
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx).dialog)
    })
    .unwrap()
    .expect("a dialog is open")
}

fn quits(cx: &mut TestAppContext) -> usize {
    cx.update(|cx| cx.try_global::<Quits>().map_or(0, |q| q.0))
}

// covers UP-42 (#701): quitting with forwards running asks once, naming how many; Cancel keeps
// them running, confirming quits.
#[gpui_kit::test]
async fn quitting_with_forwards_running_asks_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 2);

    t.press_key_of(cx, "flint::Quit");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Quit Flint?");
    assert!(
        asked.text.contains("stops 2 running port forwards"),
        "{}",
        asked.text
    );
    assert_eq!(asked.buttons, ["Quit", "Cancel"]);
    assert_eq!(quits(cx), 0);

    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(quits(cx), 0, "Cancel keeps the app");
    assert!(fakes.iter().all(|f| !f.is_stopped()), "and the forwards");

    t.press_key_of(cx, "flint::Quit");
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    assert_eq!(quits(cx), 1);
}

// covers UP-42 (#701): once every forward has stopped, quitting asks nothing.
#[gpui_kit::test]
async fn quitting_with_no_forward_running_asks_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18095);
    let id = adopt_forward(cx, &t, &view, forward);
    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    cx.run_until_parked();
    assert!(fake.is_stopped());
    t.quit_by_key(cx);
    assert_eq!(quits(cx), 1);
    assert!(!t.has_dialog(cx));
}

// covers UP-42 (#701): an unapplied edit and a running forward share one question.
#[gpui_kit::test]
async fn an_edit_and_a_forward_share_one_question(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);
    let detail = t.detail(cx).unwrap();
    super::super::unapplied_tests::type_edit(cx, &t, &detail, "demo", "web");

    t.press_key_of(cx, "flint::Quit");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Quit Flint?");
    assert!(
        asked.text.contains("stops 1 running port forward."),
        "{}",
        asked.text
    );
    assert!(
        asked.text.contains("1 unapplied YAML edit"),
        "{}",
        asked.text
    );

    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(quits(cx), 0);
    assert!(
        super::super::unapplied_tests::has_edit(cx, &detail),
        "the edit stays"
    );
    assert!(!fakes[0].is_stopped());

    t.press_key_of(cx, "flint::Quit");
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    assert_eq!(quits(cx), 1, "one answer quits");
}

// covers UP-42 (#701): Close Window asks the same, and Cancel keeps the window.
#[gpui_kit::test]
async fn closing_the_window_with_a_forward_running_asks_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    adopt(cx, &t, &view, 1);

    t.press_key_of(cx, "flint::CloseWindow");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Close the window?");
    assert!(
        asked.text.contains("stops 1 running port forward"),
        "{}",
        asked.text
    );
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(cx.update_window(t.window, |_, _, _| ()).is_ok());
}

#[gpui_kit::test]
async fn hiding_the_dock_closes_a_forward_row_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18081);
    adopt_forward(cx, &t, &view, forward);
    let panel_focus = view.read_with(cx, |v, _| v.tab_focus());
    cx.update_window(t.window, |_, window, cx| {
        window.focus(&panel_focus, cx);
        window.render_frame(cx);
    })
    .unwrap();
    t.press(cx, "down");
    t.press(cx, "menu");
    t.find(cx, "popup-menu").expect("the row's menu is open");

    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    assert!(t.find(cx, "popup-menu").is_none(), "no menu comes back");
}

fn tab_of_panel(cx: &mut TestAppContext, t: &TestWorkspace) -> u64 {
    t.workspace.read_with(cx, |ws, cx| {
        ws.dock.read(cx).active_id().expect("the forwards tab")
    })
}

fn open_tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids().len())
}

// Closing the forwards tab with a forward running asks first, naming cluster and ports; Cancel
// keeps the tab and the forward, and the question's own OK stops it.
#[gpui_kit::test]
async fn closing_the_forwards_tab_asks_while_forwards_run(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);
    let tab = tab_of_panel(cx, &t);

    t.dispatch(cx, "dock::CloseTab", json!({ "tab": tab }))
        .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Stop port forwards?");
    assert!(
        asked
            .text
            .contains("on \"kind-alpha\": demo/pod/web (127.0.0.1:18090 → 8080)"),
        "{}",
        asked.text
    );
    assert_eq!(asked.buttons, ["Stop Forwards", "Cancel"]);

    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(open_tabs(cx, &t), 1, "the tab stays");
    assert!(!fakes[0].is_stopped());

    t.dispatch(cx, "dock::CloseTab", json!({ "tab": tab }))
        .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(open_tabs(cx, &t), 0);
}

// An ended forward leaves nothing to ask about: the tab closes at once.
#[gpui_kit::test]
async fn closing_a_forwards_tab_with_nothing_running_asks_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    adopt_forward(cx, &t, &view, forward);
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    let tab = tab_of_panel(cx, &t);
    t.dispatch(cx, "dock::CloseTab", json!({ "tab": tab }))
        .unwrap();
    cx.run_until_parked();
    assert!(!t.has_dialog(cx));
    assert_eq!(open_tabs(cx, &t), 0);
}

// Stop All asks first, naming the forwards; Cancel stops none, confirming stops all.
#[gpui_kit::test]
async fn stop_all_asks_first_and_cancel_keeps_the_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 2);

    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Stop all port forwards?");
    assert!(
        asked.text.contains("stops 2 running port forwards"),
        "{}",
        asked.text
    );
    assert!(
        asked.text.contains("127.0.0.1:18090 → 8080"),
        "{}",
        asked.text
    );
    assert!(
        asked.text.contains("127.0.0.1:18091 → 8080"),
        "{}",
        asked.text
    );

    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(fakes.iter().all(|f| !f.is_stopped()));

    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(fakes.iter().all(|f| f.is_stopped()));
}

// Switching away from a cluster not kept watching asks first, naming its forwards; Cancel stays
// on the cluster, confirming switches.
#[gpui_kit::test]
async fn switching_cluster_asks_when_it_would_end_a_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);

    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    t.type_text(cx, "beta");
    t.press(cx, "enter");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Switch cluster?");
    assert!(
        asked.text.starts_with("Switching to \"kind-beta\" stops"),
        "{}",
        asked.text
    );
    assert!(
        asked
            .text
            .contains("cancel and first turn on Keep Watching for \"kind-alpha\""),
        "{}",
        asked.text
    );
    assert!(
        asked.text.contains("on \"kind-alpha\": demo/pod/web"),
        "{}",
        asked.text
    );
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    let active = t.model.read_with(cx, |m, _| m.active.clone());
    assert_eq!(active.as_deref(), Some("kind-alpha"), "Cancel stays");

    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    )
    .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).active.as_deref() == Some("kind-beta")
    })
    .await;

    // The core ends it: its row says what did.
    fakes[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with("Stopped by switching to \"kind-beta\""),
        "{rows:?}"
    );
}

/// Opens (or shows) the forwards panel, leaving focus where it is.
fn open_panel(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<PortForwardsView> {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.open_forwards(false, window, cx))
    })
    .unwrap()
    .expect("the forwards panel")
}

/// Whether a confirmation is open.
fn dialog_open(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    cx.update_window(t.window, |_, window, cx| window.has_active_dialog(cx))
        .unwrap()
}

/// Waits for the confirmation to close, as after Enter.
async fn closed(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
        .await;
    cx.run_until_parked();
}

// Disconnecting the selected cluster ends every other cluster's forwards not kept watching too:
// it asks, naming them, though the cluster disconnected has none. Enter cancels. Picking a
// cluster for the first time after it ends them as well, and asks.
#[gpui_kit::test]
async fn disconnect_and_a_first_pick_ask_for_other_clusters_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    adopt_on(cx, &t, &view, "kind-beta", 1);

    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Disconnect kind-alpha?");
    assert!(
        asked.text.contains("on \"kind-beta\": demo/pod/web"),
        "{}",
        asked.text
    );
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    let active = t.model.read_with(cx, |m, _| m.active.clone());
    assert_eq!(active.as_deref(), Some("kind-alpha"), "still connected");

    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.is_none()
    })
    .await;

    // A forward running with no cluster selected (a fresh one, as on a kept cluster): the first
    // pick ends it.
    let fresh = adopt_on(cx, &t, &view, "kind-beta", 1);
    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Switch cluster?");
    assert!(asked.text.contains("on \"kind-beta\""), "{}", asked.text);
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
    assert!(!fresh[0].is_stopped());
}

// Stop Watching, from the session menu or the saved toggle, ends the forwards kept with the
// cluster: it asks first, naming them, and Enter cancels. Confirming goes ahead, and a row the
// core then stops says what stopped it.
#[gpui_kit::test]
async fn stop_watching_asks_when_it_would_end_a_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_alpha_watched(cx, &t);
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);

    for action in [
        "workspace::StopWatchingForSession",
        "workspace::ToggleKeepWatching",
    ] {
        t.dispatch(cx, action, json!({"cluster": "kind-alpha"}))
            .unwrap();
        let asked = shown_dialog(cx, &t).await;
        assert_eq!(asked.title, "Stop watching?", "{action}");
        assert!(
            asked.text.starts_with(
                "No longer keeping \"kind-alpha\" watched stops 1 running port forward, \
                 on \"kind-alpha\": demo/pod/web"
            ),
            "{action}: {}",
            asked.text
        );
        assert_eq!(asked.buttons, ["Stop Watching", "Cancel"]);
        t.press(cx, "enter");
        cx.run_until_parked();
        closed(cx, &t).await;
    }

    t.dispatch(
        cx,
        "workspace::StopWatchingForSession",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    fakes[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with("Stopped by no longer keeping \"kind-alpha\" watched"),
        "{rows:?}"
    );
}

// Stop Watching asks nothing while no forward runs on the cluster.
#[gpui_kit::test]
async fn stop_watching_without_forwards_asks_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_alpha_watched(cx, &t);
    show_web(cx, &t).await;
    t.dispatch(
        cx,
        "workspace::StopWatchingForSession",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(!dialog_open(cx, &t));
}

/// Opens kind-alpha and kind-beta as an unsaved set.
async fn open_alpha_beta_set(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
}

fn set_open(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace.read_with(cx, |ws, _| ws.sets.is_open())
}

// Closing a set ends the forwards of its members not selected nor kept watching: after the
// unsaved set's own question, it asks, naming them. Enter keeps the set open; confirming
// closes it.
#[gpui_kit::test]
async fn leaving_a_set_asks_when_it_would_end_a_members_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    adopt_on(cx, &t, &view, "kind-beta", 1);
    open_alpha_beta_set(cx, &t).await;

    for confirm in [false, true] {
        t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
            .unwrap();
        let asked = shown_dialog(cx, &t).await;
        assert_eq!(asked.title, "Leave this unsaved set?");
        t.dispatch(cx, "dialog::ConfirmAlternative", Value::Null)
            .unwrap();
        cx.run_until_parked();
        let asked = shown_dialog(cx, &t).await;
        assert_eq!(asked.title, "Leave the cluster set?");
        assert!(
            asked.text.starts_with(
                "Leaving the cluster set stops 1 running port forward, on \"kind-beta\""
            ),
            "{}",
            asked.text
        );
        if confirm {
            t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
            cx.run_until_parked();
            assert!(!set_open(cx, &t), "confirming closes the set");
        } else {
            t.press(cx, "enter");
            cx.run_until_parked();
            closed(cx, &t).await;
            assert!(set_open(cx, &t), "Enter keeps the set open");
        }
    }
}

// Opening an alert raised by another cluster switches to it: with forwards that would end, it
// asks first in the window. Cancel stays; confirming opens the alert's cluster.
#[gpui_kit::test]
async fn an_alert_click_asks_before_ending_forwards(cx: &mut TestAppContext) {
    use crate::notifications::FreedesktopSender;
    use crate::ui::alert_center::AlertCenter;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    adopt(cx, &t, &view, 1);
    let model = t.model.clone();
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx)));
    let tag = center.update(cx, |center, cx| {
        center.summary_alert_for_test("kind-beta", cx)
    });

    center.update(cx, |center, cx| center.open(&tag, cx));
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Switch cluster?");
    assert!(
        asked.text.starts_with(
            "Switching to \"kind-beta\" stops 1 running port forward, on \"kind-alpha\""
        ),
        "{}",
        asked.text
    );
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    let active = t.model.read_with(cx, |m, _| m.active.clone());
    assert_eq!(active.as_deref(), Some("kind-alpha"), "Cancel stays");

    center.update(cx, |center, cx| center.open(&tag, cx));
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).active.as_deref() == Some("kind-beta")
    })
    .await;
}

// Disconnect asks while a forward would end, with no shell open, and names it.
#[gpui_kit::test]
async fn disconnect_asks_when_it_would_end_a_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    adopt(cx, &t, &view, 1);

    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Disconnect kind-alpha?");
    assert!(
        asked
            .text
            .contains("These port forwards stop now, on \"kind-alpha\": demo/pod/web"),
        "{}",
        asked.text
    );
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    cx.run_until_parked();
}

// A forward the core ended says why and offers Restart, which starts it again in place of the
// row while its context still has the server and definition it started on.
#[gpui_kit::test]
async fn an_ended_forward_says_why_and_restarts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18099);
    let id = adopt_bound(cx, &t, &view, forward);
    assert!(
        t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
            .is_err(),
        "a running forward does not restart"
    );

    fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(rows[0].contains("Stopped by Flint"), "{rows:?}");
    assert!(view.read_with(cx, |v, _| v.can_restart_row(id)));

    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    cx.run_until_parked();
    assert!(!view.read_with(cx, |v, _| v.has_row(id)), "replaced");
    assert_eq!(view.read_with(cx, |v, _| v.row_labels().len()), 1);
}

/// Takes `forward` as a row started now on kind-alpha, through the connection Start binds.
fn adopt_bound(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<PortForwardsView>,
    forward: PortForward,
) -> u64 {
    let binding = t
        .workspace
        .read_with(cx, |ws, cx| ws.forward_binding("kind-alpha", None, cx));
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.adopt_bound_for_tests(forward, binding, window, cx)
        })
    })
    .unwrap()
}

fn change_alpha(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    change: impl FnOnce(&mut flint_core::ClusterSummary),
) {
    t.model.update(cx, |model, cx| {
        let alpha = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap();
        change(alpha);
        cx.notify();
    });
    cx.run_until_parked();
}

/// The ended forward's row stays as it was and nothing new started: what the panel shows after
/// a refused Restart, and the error it left.
fn refused_restart(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<PortForwardsView>,
    id: u64,
) -> String {
    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.has_row(id)), "the row stays");
    assert_eq!(
        view.read_with(cx, |v, _| v.row_labels().len()),
        1,
        "no forward started"
    );
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
        .expect("Restart says why it refused")
}

// A forward starts again only on the cluster it started on: once its context points at another
// server, Restart is refused, naming both, and nothing reaches either server.
#[gpui_kit::test]
async fn restart_refuses_a_re_pointed_context(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18098);
    let id = adopt_bound(cx, &t, &view, forward);
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();

    // The new server listens, so a connection to it would show.
    let new_server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    new_server.set_nonblocking(true).unwrap();
    let new_url = format!("https://{}", new_server.local_addr().unwrap());
    let moved = new_url.clone();
    change_alpha(cx, &t, move |c| {
        c.info.server = Some(moved);
        c.definition += 1;
    });
    let error = refused_restart(cx, &t, &view, id);
    assert_eq!(
        error,
        format!(
            "Can't forward a port: the context kind-alpha now points at {new_url}, not {}, where \
             this forward was started. Forward the port again from the pod or service to reach \
             the new server.",
            t.server.trim_end_matches('/')
        )
    );
    assert!(
        matches!(new_server.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "nothing reached the new server"
    );

    // Moved back to the old server is still another definition than the forward started on.
    let back = t.server.clone();
    change_alpha(cx, &t, move |c| c.info.server = Some(back));
    let error = refused_restart(cx, &t, &view, id);
    assert!(
        error.starts_with(
            "Can't forward a port: the context kind-alpha changed since this forward was started"
        ),
        "{error}"
    );
}

// Another user or credentials at the same server is another slot: Restart is refused too.
#[gpui_kit::test]
async fn restart_refuses_a_context_with_another_user(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18097);
    let id = adopt_bound(cx, &t, &view, forward);
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();

    // Same server and definition, new slot: the context was replaced under its name.
    change_alpha(cx, &t, |c| c.generation += 1);
    let error = refused_restart(cx, &t, &view, id);
    assert_eq!(
        error,
        format!(
            "Can't forward a port: the context kind-alpha changed since this forward was started \
             (it was re-pointed, or its user or credentials changed), even if it still shows {}. \
             Forward the port again from the pod or service to reach the new server.",
            t.server.trim_end_matches('/')
        )
    );
}

/// Installs the alert center as the app does, and records a summary alert raised by kind-beta:
/// its tag.
fn beta_alert(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    use crate::notifications::FreedesktopSender;
    use crate::ui::alert_center::{Alerts, install_with};
    use std::sync::Arc;
    let model = t.model.clone();
    cx.update(|cx| install_with(&model, Arc::new(FreedesktopSender), cx));
    let center = cx.update(|cx| cx.global::<Alerts>().0.clone());
    center.update(cx, |center, cx| {
        center.summary_alert_for_test("kind-beta", cx)
    })
}

fn active(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.model.read_with(cx, |m, _| m.active.clone())
}

// covers #1086: an alert's menu row and its Investigate dispatch their action while the click
// holds the window. The question is still asked there, and Enter cancels; confirming switches,
// and the row the core then stops says what stopped it, though a move since did not end it.
#[gpui_kit::test]
async fn alert_actions_ask_before_ending_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);
    let tag = beta_alert(cx, &t);

    for action in ["workspace::OpenAlert", "workspace::InvestigateAlert"] {
        t.dispatch(cx, action, json!({ "tag": tag })).unwrap();
        let asked = shown_dialog(cx, &t).await;
        assert_eq!(asked.title, "Switch cluster?", "{action}");
        assert!(
            asked.text.starts_with(
                "Switching to \"kind-beta\" stops 1 running port forward, on \"kind-alpha\""
            ),
            "{action}: {}",
            asked.text
        );
        t.press(cx, "enter");
        cx.run_until_parked();
        closed(cx, &t).await;
        assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"), "{action}");
        assert!(!fakes[0].is_stopped(), "{action}");
    }

    t.dispatch(cx, "workspace::OpenAlert", json!({ "tag": tag }))
        .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).active.as_deref() == Some("kind-beta")
    })
    .await;

    // A move that does not end it leaves the reason on the row.
    t.workspace.update(cx, |ws, cx| {
        let unrelated = ws.stop_watching_move("kind-beta");
        ws.expect_forward_ends(&unrelated, cx);
    });
    fakes[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with("Stopped by switching to \"kind-beta\""),
        "{rows:?}"
    );
}

// An alert click with another question open does not switch, and says why.
#[gpui_kit::test]
async fn an_alert_click_behind_another_question_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);
    let tag = beta_alert(cx, &t);
    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;

    let center = cx.update(|cx| cx.global::<crate::ui::alert_center::Alerts>().0.clone());
    center.update(cx, |center, cx| center.open(&tag, cx));
    cx.run_until_parked();
    let error = t.model.read_with(cx, |m, _| m.last_error.clone());
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("answer the open question first")),
        "{error:?}"
    );
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(
        asked.title, "Stop all port forwards?",
        "the first question stays"
    );
    assert!(!fakes[0].is_stopped());
}

// A forward started while the question was open is not ended unasked: confirming asks again,
// naming both.
#[gpui_kit::test]
async fn a_forward_started_while_asking_is_asked_about_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    adopt(cx, &t, &view, 1);

    t.dispatch(
        cx,
        "workspace::SelectCluster",
        json!({"cluster": "kind-beta"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert!(
        asked.text.contains("stops 1 running port forward,"),
        "{}",
        asked.text
    );
    adopt(cx, &t, &view, 1);
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"), "not yet");
    let asked = shown_dialog(cx, &t).await;
    assert!(
        asked.text.contains("stops 2 running port forwards"),
        "{}",
        asked.text
    );
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model.read(cx).active.as_deref() == Some("kind-beta")
    })
    .await;
}

// The saved Keep Watching turned off ends a cluster's forwards whatever its status shows, unless
// a choice for the session keeps it watched: with the session's choice Off, it asks.
#[gpui_kit::test]
async fn the_saved_toggle_asks_while_the_session_choice_is_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = KeepWatchView {
        status: KeepWatching::Off,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        session: Some(false),
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    };
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(BTreeMap::from([("kind-alpha".to_owned(), view)]));
        cx.notify();
    });
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let forwards = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &forwards, 1);

    t.dispatch(
        cx,
        "workspace::ToggleKeepWatching",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Stop watching?");
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    assert!(!fakes[0].is_stopped());
}

// Deleting the open saved set names the forwards closing it ends, before anything is deleted:
// Enter keeps the set saved and open. Confirming deletes it and closes it, asking nothing more.
#[gpui_kit::test]
async fn deleting_the_open_set_asks_about_forwards_before_deleting(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(super::super::sets::SettingsDir(dir.path().to_owned())));
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt_on(cx, &t, &view, "kind-beta", 1);
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(
        cx,
        "cluster_sets::SaveClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).sets.has_saved()
    })
    .await;
    t.dispatch(
        cx,
        "cluster_sets::OpenClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;

    t.dispatch(
        cx,
        "cluster_sets::DeleteClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Delete both?");
    assert!(
        asked
            .text
            .contains("Closing it stops 1 running port forward, on \"kind-beta\""),
        "{}",
        asked.text
    );
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    assert!(t.settings_toml().contains("both"), "nothing is deleted");
    assert!(set_open(cx, &t));
    assert!(!fakes[0].is_stopped());

    t.dispatch(
        cx,
        "cluster_sets::DeleteClusterSet",
        json!({ "name": "both" }),
    )
    .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let ws = workspace.read(cx);
        !ws.sets.has_saved() && !ws.sets.is_open()
    })
    .await;
    assert!(!dialog_open(cx, &t), "nothing asked again");
}

/// kind-alpha kept watching through its background sign-in, on, with `session` as the choice
/// for this session.
fn alpha_signed_in(cx: &mut TestAppContext, t: &TestWorkspace, session: Option<bool>) {
    let view = KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::On,
        command: Some("kubelogin get-token".to_owned()),
        shown_sign_in: Some(1),
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        session,
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    };
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(BTreeMap::from([("kind-alpha".to_owned(), view)]));
        cx.notify();
    });
}

/// kind-alpha's overview with a forward running on it, and its background sign-in toggle
/// shown: the forward's panel and fake.
async fn forward_and_sign_in_toggle(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> (Entity<PortForwardsView>, FakeForward) {
    show_web(cx, t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, t).unwrap();
    let fake = adopt(cx, t, &view, 1).remove(0);
    t.dispatch(cx, "workspace::OpenClusterOverview", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(
        t.find(cx, "background-sign-in").is_some(),
        "the sign-in toggle shows"
    );
    (view, fake)
}

// covers UP-33 (#1075): Tab reaches the overview's background sign-in switch, and Space works
// it as a click does: turning it off asks first here, and Enter cancels.
#[gpui_kit::test]
async fn tab_reaches_the_sign_in_switch_and_space_works_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    let (_view, fake) = forward_and_sign_in_toggle(cx, &t).await;
    let focus = |cx: &mut TestAppContext| {
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.view_state(window, cx))
        })
        .unwrap()
        .focus
    };
    t.focus_workspace(cx);
    for _ in 0..12 {
        t.press(cx, "tab");
        if focus(cx) == Focus::SignInSwitch {
            break;
        }
    }
    assert_eq!(focus(cx), Focus::SignInSwitch);
    t.press(cx, "tab");
    assert_eq!(focus(cx), Focus::Overview, "the overview comes after it");
    t.press(cx, "shift-tab");
    assert_eq!(focus(cx), Focus::SignInSwitch);

    t.press(cx, "space");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Turn off background sign-in?");
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    assert!(!fake.is_stopped());
}

// covers #1099: turning a cluster's background sign-in off ends the forwards kept with it. The
// toggle asks first, naming them, and Enter cancels; confirming turns it off, and the row the
// core then stops says what stopped it.
#[gpui_kit::test]
async fn turning_off_background_sign_in_asks_when_it_would_end_a_forward(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    let (view, fake) = forward_and_sign_in_toggle(cx, &t).await;

    t.click(cx, "background-sign-in");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Turn off background sign-in?");
    assert!(
        asked.text.starts_with(
            "Turning off background sign-in for \"kind-alpha\" stops 1 running port forward, \
             on \"kind-alpha\": demo/pod/web"
        ),
        "{}",
        asked.text
    );
    assert_eq!(asked.buttons, ["Turn Off", "Cancel"]);
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    assert!(!fake.is_stopped());
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(!rows[0].contains("Stopped by"), "{rows:?}");
    assert_eq!(
        alpha_revokes(cx, &t),
        0,
        "Enter cancels: the sign-in stays on"
    );

    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    t.click(cx, "cancel");
    closed(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 0, "Cancel keeps the sign-in on");

    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    closed(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 1, "Turn Off turns it off, once");
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with("Stopped by turning off background sign-in for \"kind-alpha\""),
        "{rows:?}"
    );
    assert_eq!(alpha_revokes(cx, &t), 1);
}

/// How many times the model asked the core to turn kind-alpha's background sign-in off.
fn alpha_revokes(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.model.read_with(cx, |m, _| {
        m.sent
            .iter()
            .filter(|c| matches!(c, Command::RevokeBackgroundSignIn(c) if c == "kind-alpha"))
            .count()
    })
}

fn action_error(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
}

// covers #1099: the core ends a cluster's forwards when its background sign-in is turned off,
// even while a choice for the session keeps it watched (`end_kept_grant`; flint-e2e
// `revoking_consent_ends_a_session_kept_forward`), so the toggle asks then too.
#[gpui_kit::test]
async fn turning_off_background_sign_in_kept_for_the_session_still_asks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, Some(true));
    let (_view, fake) = forward_and_sign_in_toggle(cx, &t).await;
    t.click(cx, "background-sign-in");
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Turn off background sign-in?");
    t.press(cx, "enter");
    closed(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 0);
    assert!(!fake.is_stopped());

    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    closed(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 1);
}

// covers #1099: with no forward to end, the toggle turns the sign-in off at once.
#[gpui_kit::test]
async fn turning_off_background_sign_in_with_no_forward_asks_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    show_web(cx, &t).await;
    t.dispatch(cx, "workspace::OpenClusterOverview", Value::Null)
        .unwrap();
    cx.run_until_parked();
    t.click(cx, "background-sign-in");
    assert!(!dialog_open(cx, &t), "nothing to ask about");
    assert_eq!(alpha_revokes(cx, &t), 1);
    assert_eq!(action_error(cx, &t), None);
}

// covers #1099: another question open does not keep the sign-in on. It is turned off anyway,
// the first question stays, and a notice names the forward that ended.
#[gpui_kit::test]
async fn turning_off_background_sign_in_behind_another_question_turns_it_off(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    let (view, fake) = forward_and_sign_in_toggle(cx, &t).await;
    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;

    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let none = Confirmed::none();
            ws.turn_off_background_sign_in("kind-alpha", &none, window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(alpha_revokes(cx, &t), 1);
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(
        asked.title, "Stop all port forwards?",
        "the first question stays"
    );
    let notice = action_error(cx, &t).unwrap();
    assert!(
        notice.starts_with(
            "Background sign-in for \"kind-alpha\" was turned off: another question was open, \
             so Flint could not ask first. It stopped 1 running port forward, on \
             \"kind-alpha\": demo/pod/web"
        ),
        "{notice}"
    );
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with("Stopped by turning off background sign-in for \"kind-alpha\""),
        "{rows:?}"
    );
}

// covers #1099: a question closed some other way than Cancel or Turn Off, here from code, turns
// the sign-in off anyway and says which forward that ended.
#[gpui_kit::test]
async fn background_sign_in_question_closed_unanswered_turns_it_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    let (_view, _fake) = forward_and_sign_in_toggle(cx, &t).await;
    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 0, "not while it asks");

    cx.update_window(t.window, |_, window, cx| {
        crate::ui::confirm::close_newest(window, cx);
    })
    .unwrap();
    closed(cx, &t).await;
    // Past the dialog's exit animation, which keeps it alive until it ends.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(alpha_revokes(cx, &t), 1);
    let notice = action_error(cx, &t).unwrap();
    assert!(
        notice.starts_with(
            "Background sign-in for \"kind-alpha\" was turned off: its question closed without \
             an answer. It stopped 1 running port forward, on \"kind-alpha\": demo/pod/web"
        ),
        "{notice}"
    );
}

// covers #1099: the window closing while the question is open turns the sign-in off anyway.
#[gpui_kit::test]
async fn background_sign_in_question_open_as_its_window_closes_turns_it_off(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    alpha_signed_in(cx, &t, None);
    let (_view, _fake) = forward_and_sign_in_toggle(cx, &t).await;
    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 0, "not while it asks");

    cx.update_window(t.window, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(alpha_revokes(cx, &t), 1);
}

// covers #1099: quitting with the question open turns the sign-in off, and removes the consent
// saved with the cluster's entry (#1016) before the quit hooks return: a quit waits neither for
// the core's queue nor for any task, so the next launch must not find it.
#[gpui_kit::test]
async fn quitting_with_the_sign_in_question_open_removes_the_saved_consent(
    cx: &mut TestAppContext,
) {
    use flint_core::keep_watching::{SavedSignIn, WatchedCluster};
    use flint_core::settings::{self, WatchedSignIn};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let route = t.server.clone();
    let sign_in = SavedSignIn {
        salt: "01".repeat(16),
        seal: "02".repeat(32),
        program: "/usr/local/bin/aws".to_owned(),
        sha256: "03".repeat(32),
    };
    let entry = WatchedCluster::new("kind-alpha", route.as_str());
    settings::set_watched_cluster(dir.path(), "kind-alpha", Some(entry)).unwrap();
    let change = WatchedSignIn::Save(sign_in.clone());
    settings::set_watched_sign_in(dir.path(), "kind-alpha", &route, change).unwrap();
    let saved = |dir: &std::path::Path| {
        settings::load_settings(dir)
            .unwrap()
            .watched_cluster("kind-alpha")
            .and_then(|entry| entry.sign_in.clone())
    };
    assert_eq!(saved(dir.path()), Some(sign_in));
    alpha_signed_in(cx, &t, None);
    let (_view, _fake) = forward_and_sign_in_toggle(cx, &t).await;
    t.click(cx, "background-sign-in");
    shown_dialog(cx, &t).await;
    assert_eq!(alpha_revokes(cx, &t), 0, "not while it asks");

    cx.update(|cx| cx.shutdown());
    assert_eq!(alpha_revokes(cx, &t), 1);
    assert_eq!(saved(dir.path()), None, "the saved consent is gone");
}

/// Sends nothing.
struct Silent;

impl crate::notifications::NotificationSender for Silent {
    fn prepare(&self) -> Result<(), crate::notifications::DeliveryError> {
        Ok(())
    }

    fn send(
        &self,
        _: &crate::notifications::Notification,
    ) -> Result<(), crate::notifications::DeliveryError> {
        Ok(())
    }
}

/// A window with no workspace in it.
struct Blank;

impl gpui_kit::Render for Blank {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::Empty
    }
}

/// A click on the OS notification tagged `tag`.
fn click_notification(cx: &mut TestAppContext, tag: &str) {
    cx.simulate_system_notification_response(gpui_kit::SystemNotificationResponse {
        tag: tag.to_owned().into(),
        action_id: None,
    });
    cx.run_until_parked();
}

// covers UP-111: a click on a "Recording started" notification opens that recording.
#[gpui_kit::test]
async fn a_recording_notification_click_opens_the_recording(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_recording_notification(cx, &t, false).await;
}

// covers UP-111: the same with Settings open in front, where no Recordings action is bound.
#[gpui_kit::test]
async fn a_recording_notification_click_opens_it_behind_settings(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_recording_notification(cx, &t, true).await;
}

async fn click_recording_notification(cx: &mut TestAppContext, t: &TestWorkspace, settings: bool) {
    let model = t.model.clone();
    cx.update(|cx| {
        crate::ui::alert_center::install_with(&model, std::sync::Arc::new(Silent), cx);
    });
    if settings {
        t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
        cx.run_until_parked();
    }
    click_notification(
        cx,
        &format!("{}42", crate::notifications::RECORDING_TAG_PREFIX),
    );
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).recordings_view().is_some()
    })
    .await;
}

// covers #1099: a click on an alert's notification goes through the same question as a click in
// the window: it asks there before ending a forward, and Enter cancels.
#[gpui_kit::test]
async fn a_notification_click_asks_before_ending_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let fakes = adopt(cx, &t, &view, 1);
    let tag = beta_alert(cx, &t);

    click_notification(cx, &tag);
    let asked = shown_dialog(cx, &t).await;
    assert_eq!(asked.title, "Switch cluster?");
    assert!(
        asked.text.starts_with(
            "Switching to \"kind-beta\" stops 1 running port forward, on \"kind-alpha\""
        ),
        "{}",
        asked.text
    );
    t.press(cx, "enter");
    cx.run_until_parked();
    closed(cx, &t).await;
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
    assert!(!fakes[0].is_stopped());
}

// covers #1099: a notification clicked while Flint runs with no window opens one first. When no
// window that could ask comes up, the alert is not opened and nothing switches.
#[gpui_kit::test]
async fn a_notification_click_with_no_window_to_ask_in_is_refused(cx: &mut TestAppContext) {
    use crate::ui::background;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    keep_alpha_watched(cx, &t);
    let tag = beta_alert(cx, &t);
    let model = t.model.clone();
    cx.update(|cx| {
        background::install(
            model,
            Arc::new(Silent),
            |cx| {
                cx.open_window(gpui_kit::WindowOptions::default(), |_, cx| {
                    cx.new(|_| Blank)
                })
                .unwrap();
            },
            true,
            cx,
        );
    });
    for window in cx.windows() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
    let before = active(cx, &t);

    click_notification(cx, &tag);
    assert_eq!(cx.windows().len(), 1, "a window opens first");
    assert_eq!(active(cx, &t), before, "nothing switches");
    let error = t.model.read_with(cx, |m, _| m.last_error.clone());
    assert_eq!(
        error.as_deref(),
        Some(crate::ui::workspace::forwards::NO_WINDOW)
    );
}

// covers UP-111: a "Recording started" notification clicked with no window that holds a
// workspace, or naming no recording, says why it opened nothing.
#[gpui_kit::test]
async fn a_recording_notification_that_cant_open_says_why(cx: &mut TestAppContext) {
    use crate::ui::alert_center::{RECORDING_NO_WINDOW, RECORDING_NOT_NAMED, install_with};
    use crate::ui::background;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let model = t.model.clone();
    cx.update(|cx| install_with(&model, Arc::new(Silent), cx));
    let error = |cx: &mut TestAppContext| t.model.read_with(cx, |m, _| m.last_error.clone());

    click_notification(
        cx,
        &format!("{}x", crate::notifications::RECORDING_TAG_PREFIX),
    );
    assert_eq!(error(cx).as_deref(), Some(RECORDING_NOT_NAMED));

    // Kept watching, so closing the last window leaves Flint running rather than quitting.
    keep_alpha_watched(cx, &t);
    let model = t.model.clone();
    cx.update(|cx| {
        background::install(
            model,
            Arc::new(Silent),
            |cx| {
                cx.open_window(gpui_kit::WindowOptions::default(), |_, cx| {
                    cx.new(|_| Blank)
                })
                .unwrap();
            },
            true,
            cx,
        );
    });
    for window in cx.windows() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
    click_notification(
        cx,
        &format!("{}42", crate::notifications::RECORDING_TAG_PREFIX),
    );
    assert_eq!(cx.windows().len(), 1, "a window opens first");
    assert_eq!(error(cx).as_deref(), Some(RECORDING_NO_WINDOW));
}

/// The marks the open question shows, in order.
async fn asked_marks(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.wait_for_element(cx, ("confirm-cluster-mark", 0usize))
        .await;
    (0usize..)
        .map_while(|ix| t.label(cx, ("confirm-cluster-mark", ix)))
        .collect()
}

/// Gives `cluster` the colour `tag` on the server it is on now.
async fn tag(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &'static str, tag: &str) {
    t.dispatch(
        cx,
        "workspace::SetClusterTag",
        json!({"cluster": cluster, "tag": tag}),
    )
    .unwrap();
    let (model, wanted) = (t.model.clone(), tag.to_owned());
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let model = model.read(cx);
        let mut clusters = model.clusters.iter();
        let summary = clusters.find(|c| c.info.name == cluster).unwrap();
        model
            .cluster_tag(summary)
            .is_some_and(|tag| tag.label().to_lowercase() == wanted)
    })
    .await;
}

// covers UP-42: Stop All is about forwards, so a log left open on the server a context has left
// adds no mark beside the forward's own server.
#[gpui_kit::test]
async fn stop_all_marks_only_the_servers_of_its_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-alpha", "red").await;
    t.dispatch(cx, "detail::OpenLogs", Value::Null).unwrap();
    t.model.update(cx, |model, cx| {
        let mut clusters = model.clusters.iter_mut();
        let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
        alpha.info.server = Some("https://127.0.0.1:7443".into());
        cx.notify();
    });
    cx.run_until_parked();
    tag(cx, &t, "kind-alpha", "blue").await;
    let view = open_panel(cx, &t);
    adopt(cx, &t, &view, 1);

    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;
    assert_eq!(
        asked_marks(cx, &t).await,
        ["kind-alpha: colour tag Blue"],
        "the log on the red server is not part of it"
    );
}

// covers UP-42: disconnecting leads with the cluster it disconnects, though only another one's
// forward ends, then marks that one.
#[gpui_kit::test]
async fn disconnect_leads_with_the_cluster_it_disconnects(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-alpha", "red").await;
    let view = open_panel(cx, &t);
    adopt_on(cx, &t, &view, "kind-beta", 1);
    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    shown_dialog(cx, &t).await;
    assert_eq!(
        asked_marks(cx, &t).await,
        ["kind-alpha: colour tag Red", "kind-beta: no colour tag"]
    );
}

// covers UP-42: with a set open and only a merged log on the selected cluster, disconnecting it
// marks it first, and once, then the member whose forward ends.
#[gpui_kit::test]
async fn disconnect_marks_a_cluster_with_only_a_merged_log(cx: &mut TestAppContext) {
    use crate::ui::dock::{DockTab, TabKey};
    use crate::ui::dock_model::TabCluster;
    use crate::ui::set_log_view::{MemberLogs, SetLogRequest, SetLogView};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-alpha", "red").await;
    let view = open_panel(cx, &t);
    adopt_on(cx, &t, &view, "kind-beta", 1);
    open_alpha_beta_set(cx, &t).await;
    let request = SetLogRequest {
        origin: "kind-beta".into(),
        subject: flint_core::LogSubject::Pod(flint_core::LogTarget {
            namespace: "demo".into(),
            pod: "web".into(),
            container: None,
        }),
        clusters: vec!["kind-beta".into(), "kind-alpha".into()],
    };
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    let members: Vec<_> = request
        .clusters
        .iter()
        .map(|cluster| MemberLogs {
            cluster: cluster.clone(),
            shown: cluster.to_string(),
            source: Ok(core.open_logs(cluster, request.subject.clone(), SetLogRequest::options(2))),
        })
        .collect();
    cx.update_window(t.window, |_, window, cx| {
        let dock = t.workspace.read(cx).dock_view();
        dock.update(cx, |dock, cx| {
            let key = TabKey::SetLogs(request.clone());
            let origin = TabCluster::new("kind-beta", None);
            let build = |_: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<_>| {
                DockTab::SetLogs(cx.new(|cx| SetLogView::new(request, members, cx)))
            };
            dock.open(key, origin, build, window, cx)
        })
    })
    .unwrap();
    t.dispatch(
        cx,
        "workspace::DisconnectCluster",
        json!({"cluster": "kind-alpha"}),
    )
    .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert!(asked.text.contains("1 log stream"), "{}", asked.text);
    assert_eq!(
        asked_marks(cx, &t).await,
        ["kind-alpha: colour tag Red", "kind-beta: no colour tag"]
    );
}

/// Whether the elements with these ids are drawn from the top in this order.
fn drawn_in_order(cx: &mut TestAppContext, t: &TestWorkspace, ids: &[ElementId]) -> bool {
    let tops: Vec<_> = ids
        .iter()
        .map(|id| t.find(cx, id.clone()).expect("drawn").bounds().top())
        .collect();
    tops.windows(2).all(|pair| pair[0] < pair[1])
}

/// The forwards' ids, as listed.
fn row_ids(cx: &mut TestAppContext, view: &Entity<PortForwardsView>) -> Vec<u64> {
    view.read_with(cx, |v, _| v.row_ids())
}

/// Lets the time pass in which Dismiss ignores the second press of a double click on Stop.
fn after_a_double_click(cx: &mut TestAppContext) {
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(600));
}

fn gone(message: &str) -> ForwardState {
    ForwardState::Failed(ForwardFailure {
        kind: ForwardFailureKind::TargetGone,
        message: message.into(),
    })
}

fn badge(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> Option<String> {
    let id = ElementId::from(SharedString::from(format!("cluster-live-{cluster}")));
    t.find(cx, id.clone())?;
    t.label(cx, id)
}

fn dock_visible(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).is_visible())
}

// covers UP-70 (#1447): one tab lists the forwards of two clusters, each group under its cluster
// with its colour, a later forward joining its own; the list says it all in one status.
#[gpui_kit::test]
async fn one_panel_lists_the_forwards_of_every_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-beta", "red").await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let _alpha = adopt_on(cx, &t, &view, "kind-alpha", 1);
    let beta = adopt_on(cx, &t, &view, "kind-beta", 1);
    let _later = adopt_on(cx, &t, &view, "kind-alpha", 1);
    cx.run_until_parked();
    t.dispatch(cx, "port_forward::ShowPortForwards", Value::Null)
        .unwrap();
    assert_eq!(open_tabs(cx, &t), 1, "one tab for both");

    let rows = view.read_with(cx, |v, _| v.row_labels());
    let on: Vec<bool> = rows.iter().map(|r| r.contains("on kind-beta:")).collect();
    assert_eq!(on, [false, false, true], "{rows:?}");
    let ids = row_ids(cx, &view);
    let group = |id: u64| ElementId::from(("forward-group", id));
    let row = |id: u64| ElementId::from(("forward-row", id));
    assert_eq!(
        t.label(cx, group(ids[0])).as_deref(),
        Some("kind-alpha: 2 listening")
    );
    assert!(t.find(cx, group(ids[1])).is_none(), "one heading a cluster");
    assert_eq!(
        t.label(cx, group(ids[2])).as_deref(),
        Some("kind-beta: 1 listening, colour tag Red")
    );
    let order = [
        group(ids[0]),
        row(ids[0]),
        row(ids[1]),
        group(ids[2]),
        row(ids[2]),
    ];
    assert!(drawn_in_order(cx, &t, &order));

    beta[0].end(gone("pod/web is gone"));
    cx.run_until_parked();
    let tab = tab_of_panel(cx, &t);
    let entry = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).list_entry(tab, cx));
    assert_eq!(
        entry.as_deref(),
        Some("Port Forwards · 2 listening, 1 failed")
    );
    // Every forward ended: the same tab is shown again, not a second one.
    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    t.dispatch(cx, "port_forward::ShowPortForwards", Value::Null)
        .unwrap();
    assert_eq!(open_tabs(cx, &t), 1);
}

// covers UP-70 (#1447): with no cluster selected (Home) the panel opens, and opening it connects
// to nothing.
#[gpui_kit::test]
async fn show_port_forwards_works_with_no_cluster_selected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    assert!(t.workspace.read_with(cx, |ws, _| ws.cluster.is_none()));
    let attempts = |t: &TestWorkspace| {
        ["kind-alpha", "kind-beta"].map(|cluster| t.connection_attempts(cluster))
    };
    let before = attempts(&t);
    assert!(
        t.available(cx).contains(&"port_forward::ShowPortForwards"),
        "the palette offers it"
    );
    t.dispatch(cx, "port_forward::ShowPortForwards", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "forwards-empty").await;
    let view = panel(cx, &t).expect("the panel");
    adopt_on(cx, &t, &view, "kind-beta", 1);
    cx.run_until_parked();
    let id = row_ids(cx, &view)[0];
    assert!(t.find(cx, ("forward-row", id)).is_some());
    assert!(t.workspace.read_with(cx, |ws, _| ws.cluster.is_none()));
    assert_eq!(attempts(&t), before, "showing the list connects nothing");
}

// covers UP-70, UP-54 (#1447): Restart asks the checks of the row's own cluster, not of the one
// selected: refused on kind-beta, which is not connected, while kind-alpha is; and Stop ends the
// row's own forward.
#[gpui_kit::test]
async fn a_rows_actions_check_its_own_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let alpha = adopt_on(cx, &t, &view, "kind-alpha", 1);
    let binding = t
        .workspace
        .read_with(cx, |ws, cx| ws.forward_binding("kind-beta", None, cx));
    let (forward, beta) = FakeForward::new(request_on("kind-beta"));
    let id = cx
        .update_window(t.window, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.adopt_bound_for_tests(forward, binding, window, cx)
            })
        })
        .unwrap();
    beta.end(ForwardState::Stopped);
    cx.run_until_parked();
    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    let why = action_error(cx, &t).expect("Restart says why it refused");
    assert!(why.contains("kind-beta"), "{why}");
    assert!(!why.contains("kind-alpha"), "{why}");
    assert!(view.read_with(cx, |v, _| v.has_row(id)), "the row stays");

    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    assert!(!view.read_with(cx, |v, _| v.has_row(id)));
    assert!(!alpha[0].is_stopped(), "the other cluster's goes on");
}

// covers UP-70 (#1447): a forward that fails on a cluster that is not selected, with the dock
// hidden, is announced once with its cluster, colour, target and port, takes no focus, and is
// counted in the sidebar; Show opens its row.
#[gpui_kit::test]
async fn a_failure_behind_a_hidden_dock_is_announced_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-beta", "red").await;
    let view = open_panel(cx, &t);
    let fakes = adopt_on(cx, &t, &view, "kind-beta", 2);
    let ids = row_ids(cx, &view);
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    t.focus_workspace(cx);
    cx.run_until_parked();
    assert!(!dock_visible(cx, &t));
    let label = badge(cx, &t, "kind-beta").expect("its badge");
    assert!(label.starts_with("2 live:"), "{label}");
    assert!(t.find(cx, "forward-failures").is_none());

    let focus = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| window.focused(cx))
            .unwrap()
    };
    let before = focus(cx);
    fakes[0].end(gone("pod/web is gone"));
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, ("forward-failed", ids[0])).as_deref(),
        Some(
            "Port forward failed on kind-beta: demo/pod/web (127.0.0.1:18090 → 8080): pod/web is \
             gone, colour tag Red"
        )
    );
    assert!(t.find(cx, ("forward-failed", ids[1])).is_none());
    assert!(!dock_visible(cx, &t), "the dock stays hidden");
    assert!(focus(cx) == before, "focus stays");
    let label = badge(cx, &t, "kind-beta").expect("its badge");
    assert!(label.starts_with("1 live, 1 failed:"), "{label}");

    t.click(cx, ("forward-failed-show", ids[0]));
    cx.run_until_parked();
    assert!(dock_visible(cx, &t));
    let row = t.find(cx, ("forward-row", ids[0])).expect("its row");
    assert_eq!((row.selected(), row.focused()), (Some(true), Some(true)));
    assert!(t.find(cx, "forward-failures").is_none(), "said once");
    let selected = t.model.read_with(cx, |m, _| m.active.clone());
    assert_eq!(selected.as_deref(), Some("kind-alpha"), "no switch");

    // Another failure is announced on its own, and Dismiss takes it away; the row stays.
    fakes[1].end(gone("pod/web is gone"));
    cx.run_until_parked();
    assert!(t.find(cx, ("forward-failed", ids[1])).is_some());
    assert!(t.find(cx, ("forward-failed", ids[0])).is_none());
    t.click(cx, "forward-failed-dismiss");
    cx.run_until_parked();
    assert!(t.find(cx, "forward-failures").is_none());
    assert!(view.read_with(cx, |v, _| v.has_row(ids[1])));
}

// covers UP-70 (#1447): nothing is announced for what somebody asked for, whatever state the
// core reports for it, nor for a dropped connection, nor for a start refused in plain sight.
#[gpui_kit::test]
async fn only_a_failure_nobody_asked_for_is_announced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let quiet = |cx: &mut TestAppContext, what: &str| {
        cx.run_until_parked();
        assert!(t.find(cx, "forward-failures").is_none(), "{what}");
    };

    // Stop All.
    let stopped = adopt(cx, &t, &view, 1);
    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    shown_dialog(cx, &t).await;
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.run_until_parked();
    stopped[0].end(gone("the connection ended"));
    quiet(cx, "Stop All");

    // A passing warning.
    let warned = adopt(cx, &t, &view, 1);
    warned[0].warn("a connection to port 8080 dropped");
    quiet(cx, "a warning");
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows.iter().any(|r| r.contains("Listening, but")),
        "{rows:?}"
    );

    // Stop.
    let one = adopt(cx, &t, &view, 1);
    let id = *row_ids(cx, &view).last().unwrap();
    t.dispatch(cx, "port_forward::StopPortForward", json!({"id": id}))
        .unwrap();
    one[0].end(gone("the connection ended"));
    quiet(cx, "Stop");

    // A start refused while its row is on screen; one refused behind a hidden dock is said.
    let (refused, fake) = FakeForward::new(request());
    adopt_forward(cx, &t, &view, refused);
    fake.end(gone("port 80 is already in use"));
    quiet(cx, "a start refused on screen");

    // A switch, confirmed, then a disconnect.
    for (action, cluster) in [
        ("workspace::SelectCluster", "kind-beta"),
        ("workspace::DisconnectCluster", "kind-beta"),
    ] {
        let ended = adopt(cx, &t, &view, 1);
        t.dispatch(cx, action, json!({"cluster": cluster})).unwrap();
        shown_dialog(cx, &t).await;
        t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
        cx.run_until_parked();
        ended[0].end(gone("the connection changed"));
        quiet(cx, action);
    }

    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    let (refused, fake) = FakeForward::new(request());
    adopt_forward(cx, &t, &view, refused);
    fake.end(gone("port 80 is already in use"));
    cx.run_until_parked();
    assert!(t.find(cx, "forward-failures").is_some());
}

// covers UP-70: many failures at once name the latest three and count the rest.
#[gpui_kit::test]
async fn many_failures_share_one_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt_on(cx, &t, &view, "kind-beta", 5);
    // In an order that is neither the rows' nor its reverse.
    for ix in [2, 0, 4, 1, 3] {
        fakes[ix].end(gone("the connection changed"));
        cx.run_until_parked();
    }
    let ids = row_ids(cx, &view);
    let shown = |cx: &mut TestAppContext, id: u64| t.find(cx, ("forward-failed", id)).is_some();
    let shown: Vec<bool> = ids.iter().map(|id| shown(cx, *id)).collect();
    assert_eq!(shown, [false, true, false, true, true], "the latest three");
    let latest_first = [3, 1, 4].map(|ix: usize| ElementId::from(("forward-failed", ids[ix])));
    assert!(drawn_in_order(cx, &t, &latest_first));
    assert_eq!(
        t.label(cx, "forward-failed-more").as_deref(),
        Some("2 more failed: see Port Forwards.")
    );
}

// covers UP-73 (#1459): a forward added below a full list is brought into view, and the form
// keeps the keyboard.
#[gpui_kit::test]
async fn a_new_forward_scrolls_into_view_and_keeps_the_form_focused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    t.dispatch(cx, "detail::ForwardPort", Value::Null).unwrap();
    let view = panel(cx, &t).unwrap();
    let _first = adopt(cx, &t, &view, 20);
    t.click(cx, "forward-remote");
    let _last = adopt(cx, &t, &view, 1);
    for _ in 0..2 {
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    let id = *row_ids(cx, &view).last().unwrap();
    let (row, list) = view.read_with(cx, |v, _| v.row_and_list_bounds(id));
    assert!(row.top() >= list.top(), "{row:?} in {list:?}");
    assert!(row.bottom() <= list.bottom(), "{row:?} in {list:?}");
    let focused = view.read_with(cx, |v, _| v.tab_focus());
    cx.update_window(t.window, |_, window, cx| {
        assert!(focused.contains_focused(window, cx));
        assert!(
            view.read(cx).form_has_focus(window, cx),
            "still in the form"
        );
    })
    .unwrap();
}

// covers UP-42 (#1447): closing the panel names the forwards of both clusters, each with its
// mark, and nothing else.
#[gpui_kit::test]
async fn closing_the_panel_marks_each_cluster_it_ends_forwards_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    tag(cx, &t, "kind-beta", "red").await;
    let view = open_panel(cx, &t);
    let _alpha = adopt_on(cx, &t, &view, "kind-alpha", 1);
    let _beta = adopt_on(cx, &t, &view, "kind-beta", 1);
    cx.run_until_parked();
    let tab = tab_of_panel(cx, &t);
    t.dispatch(cx, "dock::CloseTab", json!({ "tab": tab }))
        .unwrap();
    let asked = shown_dialog(cx, &t).await;
    for cluster in ["on \"kind-alpha\"", "on \"kind-beta\""] {
        assert!(asked.text.contains(cluster), "{}", asked.text);
    }
    assert_eq!(
        asked_marks(cx, &t).await,
        ["kind-alpha: no colour tag", "kind-beta: colour tag Red"]
    );
}

// covers UP-70: a forward on a cluster that nothing keeps running would end at the next change
// of cluster, so Restart is refused, saying what to do; kept watching, it starts.
#[gpui_kit::test]
async fn a_forward_that_would_end_at_once_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18099);
    let id = adopt_bound(cx, &t, &view, forward);
    fake.end(ForwardState::Stopped);
    // Seen as ended, so the switch asks nothing about it.
    cx.run_until_parked();
    t.activate(cx, "kind-beta").await;
    t.stop_core_events(cx);
    change_alpha(cx, &t, |c| {
        c.state = flint_core::ConnectionState::Connecting;
    });
    let why = refused_restart(cx, &t, &view, id);
    assert_eq!(
        why,
        "Can't forward a port: kind-alpha is neither selected, nor in the open set, nor kept \
         watching, so the forward would end at the next change of cluster; select kind-alpha or \
         keep watching it."
    );

    keep_alpha_watched(cx, &t);
    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    cx.run_until_parked();
    assert!(!view.read_with(cx, |v, _| v.has_row(id)), "started again");
}

// covers UP-70: the sidebar counts the forwards of the server the context is on now. The panel
// keeps the old server's in a group of their own.
#[gpui_kit::test]
async fn the_sidebar_leaves_out_a_forward_of_the_old_server(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let old = adopt(cx, &t, &view, 1);
    old[0].end(gone("the context points elsewhere"));
    cx.run_until_parked();
    let label = badge(cx, &t, "kind-alpha").expect("its badge");
    assert!(label.starts_with("1 failed:"), "{label}");

    t.stop_core_events(cx);
    change_alpha(cx, &t, |c| {
        c.info.server = Some("https://127.0.0.1:7443".into());
    });
    assert_eq!(badge(cx, &t, "kind-alpha"), None, "not the new server's");
    let _new = adopt(cx, &t, &view, 1);
    cx.run_until_parked();
    let label = badge(cx, &t, "kind-alpha").expect("its badge");
    assert!(label.starts_with("1 live:"), "{label}");
    for (id, counts) in row_ids(cx, &view)
        .into_iter()
        .zip(["1 failed", "1 listening"])
    {
        let heading = t.label(cx, ("forward-group", id)).expect("its own group");
        assert_eq!(heading, format!("kind-alpha: {counts}"));
    }
}

// covers UP-70: a move that was to end a forward and did not is over after a while, or once it
// is refused, so a real failure later is announced.
#[gpui_kit::test]
async fn a_move_that_ended_nothing_hides_no_later_failure(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 2);
    t.workspace.update(cx, |ws, cx| {
        let mv = ws.stop_watching_move("kind-alpha");
        ws.expect_forward_ends(&mv, cx);
    });
    cx.run_until_parked();
    fakes[0].end(gone("the connection changed"));
    cx.run_until_parked();
    assert!(t.find(cx, "forward-failures").is_none(), "the move's doing");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(6));
    cx.run_until_parked();
    fakes[1].end(gone("pod/web is gone"));
    cx.run_until_parked();
    let id = row_ids(cx, &view)[1];
    assert!(t.find(cx, ("forward-failed", id)).is_some());
}

// covers UP-70, UP-33: Tab reaches the notice's buttons, the palette offers its Show, and going
// to the row with the keys takes the notice away as Show does.
#[gpui_kit::test]
async fn a_failures_notice_works_by_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 3);
    let ids = row_ids(cx, &view);
    let show = "port_forward::ShowForwardFailure";
    assert!(!t.available(cx).contains(&show));
    fakes[0].end(gone("pod/web is gone"));
    cx.run_until_parked();
    assert!(t.available(cx).contains(&show));
    t.focus_workspace(cx);
    let mut reached = Vec::new();
    for _ in 0..30 {
        t.press(cx, "tab");
        for id in [
            ElementId::from(("forward-failed-show", ids[0])),
            ElementId::from("forward-failed-dismiss"),
        ] {
            if t.find(cx, id.clone()).unwrap().focused() == Some(true) && !reached.contains(&id) {
                reached.push(id);
            }
        }
    }
    assert_eq!(reached.len(), 2, "{reached:?}");

    // The panel's own keys.
    let panel_focus = view.read_with(cx, |v, _| v.tab_focus());
    cx.update_window(t.window, |_, window, cx| window.focus(&panel_focus, cx))
        .unwrap();
    t.press(cx, "down");
    assert!(t.find(cx, "forward-failures").is_none(), "its row is shown");

    // The latest of two, from the palette.
    for fake in &fakes[1..] {
        fake.end(gone("pod/web is gone"));
        cx.run_until_parked();
    }
    t.dispatch(cx, show, Value::Null).unwrap();
    cx.run_until_parked();
    let row = t.find(cx, ("forward-row", ids[2])).unwrap();
    assert_eq!(row.focused(), Some(true));
    assert!(t.find(cx, ("forward-failed", ids[2])).is_none());
    assert!(t.find(cx, ("forward-failed", ids[1])).is_some());
}

// covers UP-42, UP-70: the open tab list follows the forwards' counts.
#[gpui_kit::test]
async fn the_open_tab_list_follows_the_counts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 3);
    t.dispatch(cx, "dock::ShowTabList", Value::Null).unwrap();
    let entry = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            let mut menu = window.within("popup-menu");
            let text = menu.within(0usize).find(crate::ui::menu_fit::MENU_NOTE);
            text.value().map(str::to_owned)
        })
        .unwrap()
    };
    assert_eq!(entry(cx).as_deref(), Some("Port Forwards · 3 listening"));
    for (fake, counts) in
        fakes
            .iter()
            .zip(["2 listening, 1 failed", "1 listening, 2 failed", "3 failed"])
    {
        fake.end(gone("pod/web is gone"));
        assert_eq!(entry(cx), Some(format!("Port Forwards · {counts}")));
    }
}

fn clipboard(cx: &mut TestAppContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

// covers UP-70, UP-74 (#1459): every listening row copies its address, from its button and its
// menu; a port that says it is HTTP copies its URL too; one that does not listen offers neither.
#[gpui_kit::test]
async fn a_listening_row_copies_its_address(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let mut rows = Vec::new();
    for (name, port) in [("https", 18443), ("postgres", 15432)] {
        let (forward, fake) = FakeForward::new(request());
        let declared = DeclaredPort {
            port: 8080,
            name: Some(name.into()),
            app_protocol: None,
        };
        let id = cx
            .update_window(t.window, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.adopt_declared_for_tests(forward, declared, window, cx)
                })
            })
            .unwrap();
        rows.push((id, fake, port));
    }
    cx.run_until_parked();
    let copy = "port_forward::CopyForwardAddress";
    let copy_url = "port_forward::CopyForwardUrl";
    for (id, fake, port) in &rows {
        assert!(t.find(cx, ("forward-copy", *id)).is_none(), "starting");
        assert!(t.dispatch(cx, copy, json!({ "id": id })).is_err());
        fake.listen(*port);
        cx.run_until_parked();
        t.click(cx, ("forward-copy", *id));
        assert_eq!(clipboard(cx), Some(format!("127.0.0.1:{port}")));
    }
    let (http, postgres) = (rows[0].0, rows[1].0);
    t.dispatch(cx, copy_url, json!({ "id": http })).unwrap();
    assert_eq!(clipboard(cx).as_deref(), Some("https://127.0.0.1:18443"));
    assert!(t.dispatch(cx, copy_url, json!({ "id": postgres })).is_err());

    for (id, items) in [
        (
            http,
            vec!["Open in Browser", "Copy Address", "Copy URL", "Stop"],
        ),
        (postgres, vec!["Open in Browser", "Copy Address", "Stop"]),
    ] {
        t.click(cx, ("forward-row", id));
        t.press(cx, "menu");
        let shown: Vec<String> = cx
            .update_window(t.window, |_, window, _| {
                let menu = window.within("popup-menu");
                (0usize..)
                    .map_while(|ix| menu.try_find(ix)?.label().map(str::to_owned))
                    .collect()
            })
            .unwrap();
        assert_eq!(shown, items);
        t.press(cx, "escape");
    }

    rows[0].1.end(ForwardState::Stopped);
    cx.run_until_parked();
    assert!(t.find(cx, ("forward-copy", http)).is_none());
}

// covers UP-70 (#1459): a forward in use says so on its row and in the question that ends it.
#[gpui_kit::test]
async fn a_forward_in_use_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 2);
    fakes[0].connect(2);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(
        rows[0].ends_with(": Listening, 2 connections open"),
        "{rows:?}"
    );
    assert!(rows[1].ends_with(": Listening"), "{rows:?}");
    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert!(
        asked
            .text
            .contains("(127.0.0.1:18090 → 8080, 2 connections open), "),
        "{}",
        asked.text
    );
    assert!(asked.text.contains("(127.0.0.1:18091 → 8080)"));
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
    fakes[0].connect(0);
    cx.run_until_parked();
    let rows = view.read_with(cx, |v, _| v.row_labels());
    assert!(rows[0].ends_with(": Listening"), "{rows:?}");
}

// covers UP-70 (#1459): Clear Ended takes every ended row away and touches none that runs.
#[gpui_kit::test]
async fn clear_ended_leaves_running_forwards(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 3);
    cx.run_until_parked();
    let clear = "port_forward::ClearEndedForwards";
    assert!(!t.available(cx).contains(&clear));
    assert!(t.find(cx, "forwards-clear-ended").is_none());
    let ids = row_ids(cx, &view);
    fakes[0].end(ForwardState::Stopped);
    fakes[2].end(gone("pod/web is gone"));
    cx.run_until_parked();
    assert!(t.available(cx).contains(&clear));
    t.click(cx, "forwards-clear-ended");
    cx.run_until_parked();
    assert_eq!(row_ids(cx, &view), [ids[1]]);
    assert!(!fakes[1].is_stopped());
}

// covers UP-42 (#1459): with the dock hidden, the sidebar's count shows it on that cluster's
// forwards, by its row, and selects no other cluster; Tab reaches it.
#[gpui_kit::test]
async fn the_live_count_shows_the_dock_on_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let _alpha = adopt_on(cx, &t, &view, "kind-alpha", 1);
    let _beta = adopt_on(cx, &t, &view, "kind-beta", 1);
    let (_shell, _fake) = crate::ui::support_tests::open_fake_shell(cx, &t);
    cx.run_until_parked();
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    assert!(!dock_visible(cx, &t));

    let badge_id = ElementId::from(SharedString::from("cluster-live-kind-beta"));
    t.click(cx, badge_id.clone());
    cx.run_until_parked();
    assert!(dock_visible(cx, &t));
    let row = row_ids(cx, &view)[1];
    let row = t
        .find(cx, ("forward-row", row))
        .expect("the panel is shown");
    assert_eq!(row.focused(), Some(true));
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"), "no switch");

    // On a cluster with two things open it goes from one to the other.
    let shown = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.dock.read(cx).shown_tab())
    };
    let mut seen = Vec::new();
    for _ in 0..3 {
        t.dispatch(
            cx,
            "dock::ShowClusterSessions",
            json!({"cluster": "kind-alpha"}),
        )
        .unwrap();
        cx.run_until_parked();
        seen.push(shown(cx).unwrap());
    }
    assert_ne!(seen[0], seen[1]);
    assert_eq!(seen[0], seen[2]);

    t.focus_workspace(cx);
    let reached = (0..40).any(|_| {
        t.press(cx, "tab");
        t.find(cx, badge_id.clone()).unwrap().focused() == Some(true)
    });
    assert!(reached, "Tab reaches it");
}

// covers UP-42 (#1459): the dock's own button maximizes it and restores it.
#[gpui_kit::test]
async fn a_button_maximizes_and_restores_the_dock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    open_panel(cx, &t);
    cx.run_until_parked();
    let name = |cx: &mut TestAppContext| t.label(cx, "dock-maximize");
    assert_eq!(name(cx).as_deref(), Some("Maximize the dock"));
    for (after, maximized) in [("Restore the dock", true), ("Maximize the dock", false)] {
        t.click(cx, "dock-maximize");
        cx.run_until_parked();
        assert_eq!(name(cx).as_deref(), Some(after));
        let now = t.workspace.read_with(cx, |ws, _| ws.dock_maximized);
        assert_eq!(now, maximized);
    }
}

// covers UP-42 (#1459): one action closes the tabs that ended, and leaves a running shell and the
// forwards panel.
#[gpui_kit::test]
async fn close_ended_tabs_leaves_what_runs(cx: &mut TestAppContext) {
    use crate::ui::support_tests::open_fake_shell_in;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let forwards = adopt(cx, &t, &view, 1);
    let close = "dock::CloseEndedTabs";
    let (running, _running) = open_fake_shell_in(cx, &t, "web");
    let (_ended, mut fake) = open_fake_shell_in(cx, &t, "web-2");
    cx.run_until_parked();
    assert!(!t.available(cx).contains(&close));
    fake.set_state(flint_core::ExecState::Exited { code: Some(0) });
    forwards[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    assert!(t.available(cx).contains(&close));
    t.dispatch(cx, close, Value::Null).unwrap();
    cx.run_until_parked();
    assert!(!t.has_dialog(cx), "nothing running ends");
    let left = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_ids());
    assert_eq!(left.len(), 2);
    assert!(left.contains(&running));
    assert!(panel(cx, &t).is_some());
}

// covers UP-70: a forward already ending by itself is not taken for one a move ends, so its
// failure is announced.
#[gpui_kit::test]
async fn a_move_claims_no_forward_already_ending(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 1);
    fakes[0].end(ForwardState::Stopping);
    cx.run_until_parked();
    t.workspace.update(cx, |ws, cx| {
        let mv = ws.stop_watching_move("kind-alpha");
        ws.expect_forward_ends(&mv, cx);
    });
    fakes[0].end(gone("pod/web is gone"));
    cx.run_until_parked();
    assert!(t.find(cx, "forward-failures").is_some());
}

// covers UP-42, UP-33: Enter on the sidebar's count shows the dock. It does not select the
// cluster under the sidebar's cursor, which is another one.
#[gpui_kit::test]
async fn enter_on_the_live_count_selects_no_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let _alpha = adopt(cx, &t, &view, 1);
    cx.run_until_parked();
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    let sidebar = t
        .workspace
        .read_with(cx, |ws, _| ws.sidebar_focus_for_test());
    cx.update_window(t.window, |_, window, cx| window.focus(&sidebar, cx))
        .unwrap();
    t.press(cx, "down");
    let cursor = t.workspace.read_with(cx, |ws, cx| ws.sidebar_cursor(cx));
    assert_eq!(cursor.as_deref(), Some("kind-beta"));
    let badge = ElementId::from(SharedString::from("cluster-live-kind-alpha"));
    let reached = (0..40).any(|_| {
        t.press(cx, "tab");
        t.find(cx, badge.clone()).unwrap().focused() == Some(true)
    });
    assert!(reached);
    t.press(cx, "enter");
    cx.run_until_parked();
    assert!(!t.has_dialog(cx), "no switch was asked for");
    assert_eq!(active(cx, &t).as_deref(), Some("kind-alpha"));
    assert!(dock_visible(cx, &t));
}

// covers UP-42, UP-70: Quit and Close Window say how many connections their forwards carry.
#[gpui_kit::test]
async fn quitting_says_how_many_connections_are_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 2);
    fakes[0].connect(2);
    fakes[1].connect(1);
    cx.run_until_parked();
    for ask in ["flint::CloseWindow", "flint::Quit"] {
        t.press_key_of(cx, ask);
        let asked = shown_dialog(cx, &t).await;
        assert!(
            asked
                .text
                .contains("stops 2 running port forwards (3 connections open)"),
            "{ask}: {}",
            asked.text
        );
        t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
        closed(cx, &t).await;
    }
}

// covers UP-70: Clear Ended goes with the last ended row; pressed by key it leaves the focus in
// the panel.
#[gpui_kit::test]
async fn clear_ended_keeps_the_focus_in_the_panel(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 1);
    fakes[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    let panel_focus = view.read_with(cx, |v, _| v.tab_focus());
    cx.update_window(t.window, |_, window, cx| {
        window.focus(&panel_focus, cx);
        window.render_frame(cx);
        let stops = crate::ui::focus::tab_stops_within(&panel_focus, window, cx);
        for stop in stops {
            window.focus(&stop, cx);
            window.render_frame(cx);
            if window.find("forwards-clear-ended").focused() == Some(true) {
                return;
            }
        }
        panic!("Clear Ended is no tab stop");
    })
    .unwrap();
    t.press(cx, "enter");
    cx.run_until_parked();
    assert!(row_ids(cx, &view).is_empty());
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(panel_focus.contains_focused(window, cx));
    })
    .unwrap();
}

// covers UP-70: a double click on Stop does not dismiss the row it stopped.
#[gpui_kit::test]
async fn a_double_click_on_stop_keeps_the_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 1);
    cx.run_until_parked();
    let id = row_ids(cx, &view)[0];
    t.click(cx, ("forward-stop", id));
    fakes[0].end(ForwardState::Stopped);
    cx.run_until_parked();
    t.click(cx, ("forward-stop", id));
    assert_eq!(row_ids(cx, &view), [id]);
    after_a_double_click(cx);
    t.click(cx, ("forward-stop", id));
    assert!(row_ids(cx, &view).is_empty(), "dismissed");
}

// covers UP-70: the sidebar's count goes to a forward that runs before one that ended, and a
// question names none that is ending by itself.
#[gpui_kit::test]
async fn a_running_forward_comes_before_an_ended_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let fakes = adopt(cx, &t, &view, 3);
    fakes[0].end(ForwardState::Stopped);
    fakes[2].end(ForwardState::Stopping);
    cx.run_until_parked();
    let ids = row_ids(cx, &view);
    t.click(
        cx,
        ElementId::from(SharedString::from("cluster-live-kind-alpha")),
    );
    cx.run_until_parked();
    let row = t.find(cx, ("forward-row", ids[1])).unwrap();
    assert_eq!(row.focused(), Some(true));

    t.dispatch(cx, "port_forward::StopAllPortForwards", Value::Null)
        .unwrap();
    let asked = shown_dialog(cx, &t).await;
    assert!(
        asked.text.contains("stops 1 running port forward,"),
        "{}",
        asked.text
    );
    assert!(asked.text.contains("18091"), "{}", asked.text);
}

// covers UP-74: what a port speaks is known from when its forward was first started, so a
// restarted one offers no URL to copy.
#[gpui_kit::test]
async fn a_restarted_forward_offers_no_url(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    show_web(cx, &t).await;
    let view = open_panel(cx, &t);
    let (forward, fake) = FakeForward::new(request());
    fake.listen(18099);
    let id = adopt_bound(cx, &t, &view, forward);
    let declared = DeclaredPort {
        port: 8080,
        name: Some("http".into()),
        app_protocol: None,
    };
    view.update(cx, |v, _| v.declare_for_tests(id, declared));
    assert!(view.read_with(cx, |v, _| v.may_copy_url(id)));
    fake.end(ForwardState::Stopped);
    cx.run_until_parked();
    t.dispatch(cx, "port_forward::RestartPortForward", json!({"id": id}))
        .unwrap();
    let again = row_ids(cx, &view)[0];
    assert_ne!(again, id);
    assert!(!view.read_with(cx, |v, _| v.may_copy_url(again)));
}

// covers UP-24: the question says how to keep the forwards by what Keep Watching is waiting for,
// and says nothing where that would not keep them all.
#[test]
fn the_question_says_what_keep_watching_waits_for() {
    let groups = vec![("dev".to_owned(), vec!["demo/pod/web".to_owned()])];
    let hint = |view: KeepWatchView| super::keep_hint(&groups, |_| Some(view.clone()));
    let off = KeepWatchView {
        saved: false,
        ..watched_view(KeepWatching::Off)
    };
    for (view, says) in [
        (off.clone(), "turn on Keep Watching for \"dev\""),
        (
            watched_view(KeepWatching::SignInNeeded),
            "sign in to \"dev\", which Keep Watching waits for",
        ),
        (
            watched_view(KeepWatching::NeedsConfirming),
            "confirm Keep Watching for \"dev\" again",
        ),
    ] {
        let expected = format!("To keep them running, cancel and first {says}.");
        assert_eq!(hint(view), Some(expected));
    }
    // Past the cap though on, not possible for its sign-in, or paused.
    let refused = KeepWatchView {
        refusal: Some("Flint can't read its user".into()),
        ..off
    };
    for view in [
        watched_view(KeepWatching::Off),
        watched_view(KeepWatching::Paused),
        refused,
    ] {
        assert_eq!(hint(view), None);
    }
}
