//! View tests for what the workspace draws around the list: the cluster sidebar's rows, the
//! header's controls, and the main area's empty states.

use flint_core::{ConnectionState, SafeErrorText, ServerVersion};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Bounds, Pixels, TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use crate::ui::registry;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, kubeconfig_yaml, open_empty_workspace, open_workspace, open_workspace_with,
};
use crate::ui::view_state::{AppState, Main};

use super::actions::resource_actions_tests::LocalApi;

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

fn render(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn shown(cx: &mut TestAppContext, t: &TestWorkspace, id: &'static str) -> bool {
    cx.update_window(t.window, |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

fn presence(state: &AppState, name: &str) -> &'static str {
    state
        .clusters
        .iter()
        .find(|c| c.name == name)
        .unwrap()
        .presence
}

#[gpui_kit::test]
async fn collapsed_cluster_dots_show_and_name_problems(cx: &mut TestAppContext) {
    use super::{Coverage, ProblemBadge, SidebarStatus, cluster_dot_problem};
    use gpui_kit::accesskit::{Node, Role};
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::{Element as _, IntoElement as _, Styled as _};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.workspace.read_with(cx, |ws, cx| {
        let theme = cx.theme();
        let warning = ProblemBadge {
            warning: 1,
            ..Default::default()
        };
        let both = ProblemBadge {
            critical: 1,
            ..warning
        };
        for (problems, color, label) in [
            (
                Some(both),
                Some(theme.danger),
                "demo, 2 problems, 1 critical",
            ),
            (
                Some(warning),
                Some(theme.warning),
                "demo, 1 problem, 0 critical",
            ),
            (None, None, "demo"),
        ] {
            let status = SidebarStatus {
                phase: crate::ui::dashboard::cluster_card::ReadPhase::Current,
                coverage: Coverage::OffThisSession,
                problems,
                pinned: false,
                muted: false,
                details: String::new(),
            };
            let dot = ws
                .render_cluster_dot("demo", "demo".into(), status, (false, false), None, theme)
                .into_element();
            let mut node = Node::new(dot.a11y_role().unwrap_or(Role::GenericContainer));
            dot.write_a11y_info(&mut node);
            assert_eq!(node.label(), Some(label));

            let (_, corner) = cluster_dot_problem("demo".into(), problems, theme);
            assert_eq!(
                corner.map(|mut mark| mark.style().background.clone()),
                color.map(|color| gpui_kit::div().bg(color).style().background.clone()),
            );
        }
        // #1410: nothing found and not everything checked is a hollow dot, not a filled one.
        let partial = ProblemBadge {
            incomplete: true,
            ..Default::default()
        };
        let (label, corner) = cluster_dot_problem("demo".into(), Some(partial), theme);
        assert_eq!(
            label,
            format!("demo, {}", crate::ui::clusters::PARTLY_CHECKED)
        );
        let mut corner = corner.expect("a mark");
        assert_eq!(corner.style().background, None);
        assert_eq!(corner.style().border_color, Some(theme.muted_foreground));
    });
}

// covers UP-24: switching away stops watching a cluster whose background choice is off.
#[gpui_kit::test]
async fn an_inactive_connected_cluster_with_background_watching_off_is_idle(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let connect = |cx: &mut TestAppContext, active: Option<&str>| {
        let active = active.map(str::to_owned);
        t.model.update(cx, |model, cx| {
            for cluster in &mut model.clusters {
                cluster.state = ConnectionState::Connected(ServerVersion {
                    git_version: "v1.31.0".into(),
                    platform: "linux/arm64".into(),
                });
            }
            model.active = active;
            model.fed_for_test = true;
            cx.notify();
        });
    };
    connect(cx, Some("kind-alpha"));
    render(cx, &t);
    let s = state(cx, &t);
    assert_eq!(
        (presence(&s, "kind-alpha"), presence(&s, "kind-beta")),
        ("live", "idle")
    );
    // Switched to kind-beta: kind-alpha's watches stop, and so does its live dot.
    connect(cx, Some("kind-beta"));
    render(cx, &t);
    let s = state(cx, &t);
    assert_eq!(
        (presence(&s, "kind-alpha"), presence(&s, "kind-beta")),
        ("idle", "live")
    );
    assert!(
        t.description(cx, "cluster-kind-alpha")
            .unwrap()
            .contains("\nNot watched\n")
    );
    assert!(shown(cx, &t, "cluster-dot-kind-alpha"));
}

#[gpui_kit::test]
async fn the_active_cluster_shows_reconnecting_until_a_watch_recovers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&[("kind-alpha", &api.url)])).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, "kind-alpha").await;

    // The three listed kinds, and the telemetry feed's own typed watch of each kind it follows.
    const VIEW_WATCHES: usize = 3;
    // This server serves no External Secrets or GitOps types.
    let expected_watches = VIEW_WATCHES
        + flint_core::telemetry::WatchedKind::ALL
            .into_iter()
            .filter(|kind| {
                !matches!(
                    kind,
                    flint_core::telemetry::WatchedKind::ExternalSecrets
                        | flint_core::telemetry::WatchedKind::ClusterExternalSecrets
                        | flint_core::telemetry::WatchedKind::SecretStores
                        | flint_core::telemetry::WatchedKind::ClusterSecretStores
                        | flint_core::telemetry::WatchedKind::ArgoApplications
                        | flint_core::telemetry::WatchedKind::FluxKustomizations
                        | flint_core::telemetry::WatchedKind::FluxHelmReleases
                )
            })
            .count();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, |_, cx| {
        let states = model.read(cx).core().sync_states("kind-alpha");
        api.open_watches() >= expected_watches
            && states
                .iter()
                .filter(|(_, state)| state.is_current())
                .count()
                == VIEW_WATCHES
    })
    .await;
    assert_eq!(api.open_watches(), expected_watches, "no extra watch");
    assert_eq!(presence(&state(cx, &t), "kind-alpha"), "live");

    for (down, status, tooltip) in [
        (true, "reconnecting", "Reconnecting: "),
        (false, "live", "Connected, Kubernetes v1.33.1"),
    ] {
        api.set_watches_down(down);
        cx.wait_for(t.window, WAIT, |window, _| {
            window.try_find("cluster-kind-alpha").is_some_and(|row| {
                row.description()
                    .and_then(|description| description.lines().nth(2))
                    .is_some_and(|line| line.starts_with(tooltip))
            })
        })
        .await;
        assert_eq!(presence(&state(cx, &t), "kind-alpha"), status);
    }
}

// covers UP-04: a failed cluster's header disables its namespace filter and watch mode (neither
// can work), and Retry shows once, in the main area.
#[gpui_kit::test]
async fn a_failed_cluster_offers_one_retry_and_no_dead_controls(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(
            "workspace::SelectCluster",
            json!({"cluster": "kind-beta"}),
            window,
            cx,
        )
    })
    .unwrap()
    .unwrap();
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Failed(_)))
    })
    .await;
    render(cx, &t);
    let s = state(cx, &t);
    assert!(matches!(s.main, Main::Failed { .. }), "{:?}", s.main);
    let header = s.header.unwrap();
    assert_eq!(header.namespace_button, None);
    assert_eq!(header.watch_mode, None);
    for id in ["namespace-filter-button", "keep-watching", "watch-mode"] {
        let off = cx
            .update_window(t.window, |_, window, _| {
                window.try_find(id).map(|b| b.disabled() == Some(true))
            })
            .unwrap();
        assert_eq!(off, Some(true), "{id} stays in place, off");
    }
    assert!(shown(cx, &t, "connection-retry"));
    assert!(!shown(cx, &t, "nav-retry"), "Retry shows twice");

    // A cluster that is still connecting keeps its controls.
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(
            "workspace::SelectCluster",
            json!({"cluster": "kind-alpha"}),
            window,
            cx,
        )
    })
    .unwrap()
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-alpha")
    })
    .await;
    render(cx, &t);
    let header = state(cx, &t).header.unwrap();
    assert_eq!(header.namespace_button.as_deref(), Some("All namespaces"));
    assert_eq!(header.watch_mode.as_deref(), Some("Live: all kinds"));
    assert!(shown(cx, &t, "watch-mode"));
}

// A long searched path with no spaces is laid out in full inside the sidebar: broken over several
// lines, not cut at the end and not spilling out.
#[gpui_kit::test]
async fn a_long_searched_path_wraps_inside_the_sidebar(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let long = dir.path().join(
        "a-very-long-directory-name-with-no-spaces/another-quite-long-directory-name/\
         and-yet-another-nested-directory/finally-the-missing-kubeconfig-file.yaml",
    );
    let base = vec![long];
    let t = open_workspace_with(cx, dir.path(), move |_, _| base).await;
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let path = window.find(("searched-path", 0usize)).bounds();
        let side = window.find("kubeconfig-empty").bounds();
        assert!(
            f32::from(path.size.height) > 24.,
            "the searched path is on one line: {path:?}"
        );
        assert!(
            path.right() <= side.right() + px(1.),
            "the searched path overflows its column: {path:?} in {side:?}"
        );
    })
    .unwrap();
}

// covers UP-02: with no contexts at all, the main area says where Flint looked and what to do,
// not "Select a cluster".
#[gpui_kit::test]
async fn no_contexts_explains_where_flint_looked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (window, workspace, model) = open_empty_workspace(cx, dir.path()).await;
    // A fixed value, so the test does not depend on the environment it runs in.
    model.update(cx, |model, cx| {
        model.kubeconfig_env = Some("/home/me/kube/one-cluster.yaml:".repeat(4).into());
        cx.notify();
    });
    cx.run_until_parked();
    let main = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("main-no-contexts").is_some());
            assert!(window.try_find("main-kubeconfig-paths").is_some());
            assert!(window.try_find("kubeconfig-open-settings").is_some());
            let env = window.find("kubeconfig-env").bounds();
            let side = window.find("kubeconfig-empty").bounds();
            assert!(
                f32::from(env.size.height) > 24.,
                "KUBECONFIG is on one line: {env:?}"
            );
            assert!(
                env.right() <= side.right() + px(1.),
                "KUBECONFIG overflows its column: {env:?} in {side:?}"
            );
            workspace
                .update(cx, |ws, cx| ws.view_state(window, cx))
                .main
        })
        .unwrap();
    assert_eq!(main, Main::NoContexts);
}

// The automation state names each cluster's connection with fixed words the e2e tests read.
#[gpui_kit::test]
async fn the_state_names_each_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let connected = ConnectionState::Connected(ServerVersion {
        git_version: "v1.31.0".into(),
        platform: "linux/arm64".into(),
    });
    let failed = ConnectionState::Failed(SafeErrorText::reduced("connection refused"));
    for (alpha, beta, want) in [
        (
            ConnectionState::Disconnected,
            ConnectionState::Connecting,
            [("disconnected", None), ("connecting", None)],
        ),
        (
            connected,
            failed,
            [("connected", None), ("failed", Some("connection refused"))],
        ),
    ] {
        t.model.update(cx, |model, cx| {
            for cluster in &mut model.clusters {
                cluster.state = match cluster.info.name.as_str() {
                    "kind-alpha" => alpha.clone(),
                    "kind-beta" => beta.clone(),
                    _ => continue,
                };
            }
            cx.notify();
        });
        render(cx, &t);
        let s = state(cx, &t);
        let got = ["kind-alpha", "kind-beta"].map(|name| {
            let c = s.clusters.iter().find(|c| c.name == name).unwrap();
            (c.connection, c.error.clone())
        });
        assert_eq!(got, want.map(|(c, e)| (c, e.map(str::to_owned))));
    }
}

fn bounds(cx: &mut TestAppContext, t: &TestWorkspace, id: &'static str) -> Bounds<Pixels> {
    render(cx, t);
    cx.update_window(t.window, |_, window, _| window.find(id).bounds())
        .unwrap()
}

/// Asserts the list leaves room for the focus ring on every side of the row.
#[track_caller]
fn assert_ring_fits(cx: &mut TestAppContext, t: &TestWorkspace, row: &'static str) {
    // How far the toolkit paints a focus ring outside a control.
    const RING: Pixels = px(3.);
    let list = bounds(cx, t, "ns-list");
    let at = bounds(cx, t, row);
    assert!(
        at.left() - RING >= list.left()
            && at.right() + RING <= list.right()
            && at.top() - RING >= list.top()
            && at.bottom() + RING <= list.bottom(),
        "the ring of {row} at {at:?} is clipped by the list at {list:?}"
    );
}

// The namespace rows draw the whole focus ring, on the first and last rows and while scrolled.
#[gpui_kit::test]
async fn the_namespace_list_leaves_room_for_the_focus_ring(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.workspace.update(cx, |ws, cx| {
        ws.namespaces = (0..30).map(|i| format!("zz-{i:02}")).collect();
        cx.notify();
    });
    t.click(cx, "namespace-filter-button");
    t.wait_for_element(cx, "ns-all").await;

    t.press(cx, "tab");
    assert_ring_fits(cx, &t, "ns-zz-00");
    // Up from the first row, past "All namespaces" and the text field, to the last row.
    for _ in 0..3 {
        t.press(cx, "up");
    }
    assert_ring_fits(cx, &t, "ns-zz-29");
    t.press(cx, "up");
    assert_ring_fits(cx, &t, "ns-zz-28");
    // Back round to the first row, scrolling the list to its top.
    for _ in 0..4 {
        t.press(cx, "down");
    }
    assert_ring_fits(cx, &t, "ns-zz-00");
}

// At the minimum window size the detail shows alone, so the sidebar need not give way to a list
// that is not drawn: its rows keep room for a cluster's name and address.
#[gpui_kit::test]
async fn the_sidebar_keeps_its_width_beside_the_detail_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(760.), px(480.)));
    render(cx, &t);
    t.click(cx, "row-uid-web");
    render(cx, &t);
    assert!(shown(cx, &t, "detail-back"), "the detail shows alone");

    for id in ["cluster-server-kind-alpha", "cluster-server-kind-beta"] {
        let line = bounds(cx, &t, id).size.width;
        // "127.0.0.1:65535" at the row's text size.
        assert!(line >= px(90.), "{id} is {line:?} wide");
    }
    assert!(bounds(cx, &t, "detail-back").right() <= px(760.));
}
