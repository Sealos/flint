//! The File, Cluster and Resource menus (#781): their items, and when each is enabled.

use std::path::Path;
use std::sync::Arc;

use flint_core::{Appearance, Event};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Action, AppContext as _, Keystroke, Menu, MenuItem, TestAppContext};
use serde_json::Value;

use super::alert_center::{self, ShowAlerts};
use super::all_menus;
use super::app_menus::{
    Given, MenuInputs, PaneMenu, Unavailable, build_with, cluster_menu, file_menu, installed,
    probe_states, resource_menu, set_probing, sets, update_for,
};
use super::palette::ArgInput;
use super::registry::{
    self, CloseActiveTab, CloseWindow, DeleteAcrossSet, DeleteObject, DrainNode,
    KeepWatchingCluster, OpenClusterOverview, OpenLogs, OpenShell, RestartObject, RetryConnection,
    SaveLogs, SaveMatchingLines, SaveSelectedLines, ScaleObject, StopWatchingCluster,
    WatchAllKinds,
};
use super::support_tests::{TestWorkspace, open_workspace};

fn inputs(cluster: Option<&str>, clusters: &[&str]) -> MenuInputs {
    MenuInputs {
        appearance: Appearance::System,
        cluster: cluster.map(str::to_owned),
        stops_watching: false,
        clusters: clusters
            .iter()
            .map(|c| ((*c).to_owned(), format!("{c} shown")))
            .collect(),
        panes: Default::default(),
    }
}

/// A menu's items as (name, enabled); a submenu's items follow it as `Submenu > item`.
fn rows(menu: &Menu) -> Vec<(String, bool)> {
    let mut rows = Vec::new();
    for item in &menu.items {
        match item {
            MenuItem::Action { name, disabled, .. } => rows.push((name.to_string(), !disabled)),
            MenuItem::Submenu(sub) => {
                rows.push((sub.name.to_string(), true));
                for (name, on) in rows_of(sub) {
                    rows.push((format!("{} > {name}", sub.name), on));
                }
            }
            _ => {}
        }
    }
    rows
}

fn rows_of(menu: &Menu) -> Vec<(String, bool)> {
    rows(menu)
}

fn names(menu: &Menu) -> Vec<String> {
    rows(menu).into_iter().map(|(name, _)| name).collect()
}

/// Enables only the actions whose registry label is in `allowed`.
fn enabled_if(allowed: &'static [&'static str]) -> impl FnMut(&dyn Action) -> bool {
    move |action| registry::spec_of(action).is_some_and(|spec| allowed.contains(&spec.label))
}

fn state(rows: &[(String, bool)], name: &str) -> bool {
    rows.iter().find(|(n, _)| n == name).expect(name).1
}

#[test]
fn file_menu_holds_save_and_close_items() {
    let menu = file_menu(&mut |_| true);
    assert_eq!(
        names(&menu),
        [
            registry::label::<SaveLogs>(),
            registry::label::<SaveMatchingLines>(),
            registry::label::<SaveSelectedLines>(),
            registry::label::<CloseActiveTab>(),
            registry::label::<CloseWindow>(),
        ]
    );
}

#[test]
fn file_menu_follows_the_enabled_state() {
    let mut only_close = enabled_if(&["Close Window"]);
    let rows = rows(&file_menu(&mut only_close));
    assert!(state(&rows, registry::label::<CloseWindow>()));
    assert!(!state(&rows, registry::label::<SaveLogs>()));
    assert!(!state(&rows, registry::label::<CloseActiveTab>()));
}

#[test]
fn cluster_menu_holds_the_cluster_items() {
    let menu = cluster_menu(&inputs(Some("prod"), &["dev", "prod"]), &mut |_| true);
    let names = names(&menu);
    for expected in [
        registry::label::<OpenClusterOverview>().to_owned(),
        registry::label::<RetryConnection>().to_owned(),
        format!("Watch Mode > {}", registry::label::<WatchAllKinds>()),
        "Colour Tag > Blue".to_owned(),
        "Colour Tag > Red".to_owned(),
        "Switch To > dev shown".to_owned(),
        "Switch To > prod shown".to_owned(),
    ] {
        assert!(names.contains(&expected), "{expected}: {names:?}");
    }
}

#[test]
fn cluster_items_act_on_the_active_cluster() {
    let menu = cluster_menu(&inputs(Some("prod"), &["dev", "prod"]), &mut |_| true);
    let keep = menu.items.iter().find_map(|item| match item {
        MenuItem::Action { action, .. } => action.as_any().downcast_ref::<KeepWatchingCluster>(),
        _ => None,
    });
    assert_eq!(keep.unwrap().cluster, "prod");
    let switch = menu
        .items
        .iter()
        .find_map(|item| match item {
            MenuItem::Submenu(m) if m.name == "Switch To" => Some(m),
            _ => None,
        })
        .unwrap();
    let checked: Vec<_> = switch
        .items
        .iter()
        .filter_map(|item| match item {
            MenuItem::Action { name, checked, .. } if *checked => Some(name.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(checked, ["prod shown"]);
}

#[test]
fn cluster_items_have_an_empty_name_without_a_cluster() {
    let menu = cluster_menu(&inputs(None, &[]), &mut |_| true);
    let keep = menu.items.iter().find_map(|item| match item {
        MenuItem::Action { action, .. } => action.as_any().downcast_ref::<KeepWatchingCluster>(),
        _ => None,
    });
    assert_eq!(keep.unwrap().cluster, "");
}

#[test]
fn resource_menu_holds_the_resource_items() {
    let names = names(&resource_menu(&mut |_| true));
    for expected in [
        registry::label::<OpenLogs>(),
        registry::label::<OpenShell>(),
        registry::label::<ScaleObject>(),
        registry::label::<RestartObject>(),
        registry::label::<DeleteObject>(),
        registry::label::<DrainNode>(),
    ] {
        assert!(names.iter().any(|n| n == expected), "{expected}: {names:?}");
    }
    let set = format!(
        "Across Cluster Set > {}",
        registry::label::<DeleteAcrossSet>()
    );
    assert!(names.contains(&set), "{set}");
}

#[test]
fn resource_items_are_disabled_when_the_action_is_not_enabled() {
    let mut logs_only = enabled_if(&["Open Logs"]);
    let rows = rows(&resource_menu(&mut logs_only));
    assert!(state(&rows, registry::label::<OpenLogs>()));
    assert!(!state(&rows, registry::label::<DeleteObject>()));
    assert!(!state(&rows, registry::label::<OpenShell>()));
}

// The native menu enables an item whose action has a handler, so a disabled item holds an action
// nothing handles.
#[test]
fn disabled_items_hold_an_action_nothing_handles() {
    let menu = resource_menu(&mut |_| false);
    for item in &menu.items {
        if let MenuItem::Action {
            action, disabled, ..
        } = item
        {
            assert!(disabled);
            assert!(action.as_any().is::<super::app_menus::Unavailable>());
        }
    }
}

#[test]
fn every_item_is_a_registered_action() {
    fn check(menu: &Menu) {
        for item in &menu.items {
            match item {
                MenuItem::Action { name, action, .. } => {
                    assert!(registry::spec_of(&**action).is_some(), "{name}")
                }
                MenuItem::Submenu(sub) => check(sub),
                _ => {}
            }
        }
    }
    let all = all_menus(&inputs(Some("a"), &["a"]), &mut |_| true);
    let names: Vec<_> = all.iter().map(|m| m.name.to_string()).collect();
    assert_eq!(
        names,
        [
            "Flint", "File", "Edit", "View", "Cluster", "Resource", "Window", "Help"
        ]
    );
    all.iter().for_each(check);
}

#[test]
fn an_unchanged_menu_bar_is_not_built_again() {
    use super::app_menus::needs_rebuild;
    let a = inputs(Some("a"), &["a", "b"]);
    let states = [true, false, true];
    assert!(needs_rebuild(None, &a, &states), "the first bar is built");
    assert!(!needs_rebuild(Some((&a, &states)), &a.clone(), &states));
}

#[test]
fn a_changed_input_or_enabled_state_builds_the_menu_bar_again() {
    use super::app_menus::needs_rebuild;
    let a = inputs(Some("a"), &["a", "b"]);
    let states = [true, false, true];
    let shown = Some((&a, states.as_slice()));
    assert!(needs_rebuild(
        shown,
        &inputs(Some("b"), &["a", "b"]),
        &states
    ));
    assert!(needs_rebuild(shown, &inputs(Some("a"), &["a"]), &states));
    let mut dark = a.clone();
    dark.appearance = Appearance::Dark;
    assert!(needs_rebuild(shown, &dark, &states));
    assert!(needs_rebuild(shown, &a, &[true, true, true]));
    assert!(needs_rebuild(shown, &a, &[true, false]));
}

#[test]
fn the_standard_menu_items_are_present() {
    let menus = all_menus(&inputs(None, &[]), &mut |_| true);
    let find = |name: &str| menus.iter().find(|m| m.name == name).expect(name);
    let edit = names(find("Edit"));
    assert!(edit.contains(&"Undo".to_owned()) && edit.contains(&"Redo".to_owned()));
    let window = names(find("Window"));
    assert!(window.contains(&"Minimize".to_owned()) && window.contains(&"Zoom".to_owned()));
    assert!(!names(find("Help")).is_empty());
    assert!(
        find("Flint")
            .items
            .iter()
            .any(|i| matches!(i, MenuItem::SystemMenu(m) if m.name == "Services"))
    );
}

/// A workspace on Home with the alert center running.
async fn alerts_workspace(cx: &mut TestAppContext, dir: &Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    t
}

/// View > Show Alerts as the bar would be built now: its action and whether it is enabled.
fn show_alerts_item(cx: &mut TestAppContext) -> (Box<dyn Action>, bool) {
    cx.run_until_parked();
    let (menus, _) = cx.update(|cx| build_with(&inputs(None, &[]), cx));
    let view = menus.into_iter().find(|m| m.name == "View").unwrap();
    view.items
        .into_iter()
        .find_map(|item| match item {
            MenuItem::Action {
                name,
                action,
                disabled,
                ..
            } if name == registry::label::<ShowAlerts>() => Some((action, !disabled)),
            _ => None,
        })
        .expect("View holds Show Alerts")
}

/// The enabled states of the installed bar, checked to be what a bar built now would have.
fn installed_states(cx: &mut TestAppContext) -> Vec<bool> {
    cx.run_until_parked();
    cx.update(|cx| {
        let (inputs, states) = installed(cx).expect("a menu bar is set");
        assert_eq!(states, build_with(&inputs, cx).1, "the bar is out of date");
        states
    })
}

/// Chooses the item's action, as the menu bar does, whether or not it is enabled.
fn choose_show_alerts(cx: &mut TestAppContext) {
    cx.update(|cx| cx.dispatch_action(&ShowAlerts));
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn the_view_menu_shows_alerts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = alerts_workspace(cx, dir.path()).await;
    assert_ne!(t.find(cx, "alerts-menu").unwrap().focused(), Some(true));

    let (action, enabled) = show_alerts_item(cx);
    assert!(enabled);
    assert!(action.as_any().is::<ShowAlerts>());
    cx.update(|cx| cx.dispatch_action(&*action));
    cx.run_until_parked();
    assert_eq!(t.find(cx, "alerts-view").unwrap().focused(), Some(true));
    choose_show_alerts(cx);
    assert_eq!(t.find(cx, "alerts-view").unwrap().focused(), Some(true));
}

#[gpui_kit::test]
async fn show_alerts_stays_out_from_behind_a_dialog(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = alerts_workspace(cx, dir.path()).await;
    let before = installed_states(cx);
    t.dispatch(cx, "flint::About", Value::Null).unwrap();

    let (action, enabled) = show_alerts_item(cx);
    assert!(!enabled);
    assert!(action.as_any().is::<Unavailable>());
    assert_ne!(installed_states(cx), before);

    choose_show_alerts(cx);
    assert!(t.find(cx, "alerts-view").is_none());
    assert_ne!(t.find(cx, "alerts-menu").unwrap().focused(), Some(true));
    // The dialog still has the keys: Escape closes it.
    cx.update_window(t.window, |_, window, cx| {
        assert!(window.has_active_dialog(cx));
        window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| {
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn show_alerts_restores_the_main_area_from_a_maximized_dock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = alerts_workspace(cx, dir.path()).await;
    t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
    t.dispatch(cx, "workspace::MaximizeDock", Value::Null)
        .unwrap();
    assert!(t.find(cx, "alerts-menu").is_none());
    assert!(show_alerts_item(cx).1);
    choose_show_alerts(cx);
    assert!(t.find(cx, "alerts-view").is_some());
}

/// Draws the workspace again, with nothing changed.
fn redraw(cx: &mut TestAppContext, t: &TestWorkspace) {
    for _ in 0..3 {
        t.workspace.update(cx, |_, cx| cx.notify());
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}

/// What the Switch To submenu of the installed bar calls each cluster.
fn switch_to(cx: &mut TestAppContext) -> Vec<(String, String)> {
    cx.run_until_parked();
    cx.update(|cx| installed(cx).expect("a menu bar is set").0.clusters)
}

#[gpui_kit::test]
async fn an_unchanged_redraw_builds_no_names_and_no_menus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    redraw(cx, &t);
    let names = t.model.read_with(cx, |m, _| m.names_built());
    let menus = sets();
    assert!(names > 0 && menus > 0, "the first draw builds both");

    redraw(cx, &t);
    assert_eq!(t.model.read_with(cx, |m, _| m.names_built()), names);
    assert_eq!(sets(), menus, "the menu bar was set for nothing");
}

#[gpui_kit::test]
async fn a_renamed_added_or_removed_cluster_shows_at_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    redraw(cx, &t);
    let shown = |cx: &mut TestAppContext, context: &str| {
        switch_to(cx)
            .into_iter()
            .find(|(c, _)| c == context)
            .map(|(_, name)| name)
    };
    assert_eq!(shown(cx, "kind-alpha").as_deref(), Some("kind-alpha"));
    let (names, menus) = (t.model.read_with(cx, |m, _| m.names_built()), sets());

    // Renamed: the saved names changed, the clusters did not.
    let mut settings = t.model.read_with(cx, |m, _| (*m.settings).clone());
    settings
        .cluster_names
        .insert("kind-alpha".into(), "Alpha Prime".into());
    t.feed(
        cx,
        Event::SettingsChanged {
            settings: Arc::new(settings),
            error: None,
            restart_needed: false,
            trust_settled: 0,
        },
    );
    redraw(cx, &t);
    assert!(
        shown(cx, "kind-alpha").unwrap().contains("Alpha Prime"),
        "{:?}",
        switch_to(cx)
    );
    assert_eq!(t.model.read_with(cx, |m, _| m.names_built()), names + 1);
    assert!(sets() > menus);

    // Added.
    let snapshot = t.model.read_with(cx, |m, _| {
        let mut gamma = m.clusters[0].clone();
        gamma.info.name = "kind-gamma".into();
        flint_core::ClustersSnapshot {
            clusters: m.clusters.iter().cloned().chain([gamma]).collect(),
            ..Default::default()
        }
    });
    t.feed(cx, Event::ClustersChanged(Arc::new(snapshot)));
    redraw(cx, &t);
    assert!(shown(cx, "kind-gamma").is_some(), "{:?}", switch_to(cx));
    assert_eq!(t.model.read_with(cx, |m, _| m.names_built()), names + 2);

    // Removed.
    let snapshot = t.model.read_with(cx, |m, _| flint_core::ClustersSnapshot {
        clusters: m
            .clusters
            .iter()
            .filter(|c| c.info.name != "kind-beta")
            .cloned()
            .collect(),
        ..Default::default()
    });
    t.feed(cx, Event::ClustersChanged(Arc::new(snapshot)));
    redraw(cx, &t);
    assert!(shown(cx, "kind-beta").is_none(), "{:?}", switch_to(cx));
    assert_eq!(t.model.read_with(cx, |m, _| m.names_built()), names + 3);
}

// An item still enables and disables at the moment its guard says so, with no change to what the
// bar is made from.
#[gpui_kit::test]
async fn an_items_enabled_state_still_rebuilds_the_bar_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = alerts_workspace(cx, dir.path()).await;
    redraw(cx, &t);
    let before = installed_states(cx);
    let (names, menus) = (t.model.read_with(cx, |m, _| m.names_built()), sets());
    t.dispatch(cx, "flint::About", Value::Null).unwrap();
    redraw(cx, &t);
    assert_ne!(installed_states(cx), before, "Show Alerts stayed enabled");
    assert!(sets() > menus);
    assert_eq!(t.model.read_with(cx, |m, _| m.names_built()), names);
}

/// The installed bar's inputs.
fn installed_inputs(cx: &mut TestAppContext) -> MenuInputs {
    cx.run_until_parked();
    cx.update(|cx| installed(cx).expect("a menu bar is set").0)
}

// The inputs are one value for the app: another window or caller may write them, and the next
// draw of a window showing something else puts its own back, without a draw that changed
// nothing building anything.
#[gpui_kit::test]
async fn a_draw_writes_the_inputs_again_after_another_writer_changed_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    redraw(cx, &t);
    let mine = installed_inputs(cx);
    assert!(!mine.clusters.is_empty());

    // Another window, on another cluster and with its sidebar hidden, writes the inputs.
    let other = PaneMenu {
        clusters_collapsed: !mine.panes.clusters_collapsed,
        ..mine.panes
    };
    let given = Given::new(Some("kind-beta".into()), false, other, Default::default());
    cx.update(|cx| {
        update_for(cx, given, |inputs| {
            inputs.cluster = Some("kind-beta".into());
            inputs.clusters = vec![("kind-beta".into(), "Other".into())];
            inputs.panes = other;
        })
    });
    let theirs = installed_inputs(cx);
    assert_eq!(theirs.cluster.as_deref(), Some("kind-beta"));
    assert_ne!(theirs, mine);

    // This window draws again: the bar says what this window shows.
    redraw(cx, &t);
    assert_eq!(installed_inputs(cx), mine);
    // And a draw that changed nothing, with nobody else writing, builds nothing.
    let menus = sets();
    redraw(cx, &t);
    assert_eq!(sets(), menus);

    // Back and forth between two windows: each draw puts its own back.
    for _ in 0..2 {
        let given = Given::new(Some("kind-beta".into()), false, other, Default::default());
        cx.update(|cx| {
            update_for(cx, given, |inputs| inputs.panes = other);
        });
        assert_eq!(installed_inputs(cx).panes, other);
        redraw(cx, &t);
        assert_eq!(installed_inputs(cx), mine);
    }
}

// A probe inside a probe leaves the outer one running.
#[gpui_kit::test]
async fn a_probe_puts_the_previous_flag_back(cx: &mut TestAppContext) {
    let probe = |cx: &mut TestAppContext| {
        cx.update(|cx| probe_states(&inputs(None, &[]), cx));
    };
    assert!(!set_probing(true), "no probe was running");
    probe(cx);
    assert!(set_probing(false), "the outer probe was ended");
    probe(cx);
    assert!(!set_probing(false));
}

// #1407: the Cluster menu names what its item does, and follows the watch state.
#[test]
fn the_watch_item_reads_stop_for_a_watched_cluster() {
    let watched = MenuInputs {
        stops_watching: true,
        ..inputs(Some("prod"), &["prod"])
    };
    let menu = cluster_menu(&watched, &mut |_| true);
    let names_shown = names(&menu);
    assert!(names_shown.contains(&"Stop Watching Cluster…".to_owned()));
    assert!(!names_shown.contains(&"Keep Watching Cluster…".to_owned()));
    let stop = menu.items.iter().find_map(|item| match item {
        MenuItem::Action { action, .. } => action.as_any().downcast_ref::<StopWatchingCluster>(),
        _ => None,
    });
    assert_eq!(stop.unwrap().cluster, "prod");
}

#[gpui_kit::test]
async fn the_watch_item_and_palette_lists_follow_the_watch_state(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, super::support_tests::standard_sections())
        .await;
    let view = |status| KeepWatchView {
        status,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        session: None,
        saved: status != KeepWatching::Off,
        route: None,
        grant_route: None,
        credential: None,
    };
    let offered = |cx: &mut TestAppContext, keep: bool| {
        t.workspace.read_with(cx, |ws, cx| {
            let action: Box<dyn gpui_kit::Action> = if keep {
                Box::new(KeepWatchingCluster::default())
            } else {
                Box::new(StopWatchingCluster::default())
            };
            let spec = registry::spec_of(action.as_ref()).unwrap();
            match ws.palette_choices(spec, &spec.args[0], cx) {
                ArgInput::Choices { items, .. } => {
                    items.into_iter().map(|c| c.value).collect::<Vec<_>>()
                }
                other => panic!("{other:?}"),
            }
        })
    };
    for (alpha, item, keep, stop) in [
        (
            KeepWatching::Watching,
            "Stop Watching Cluster…",
            "kind-beta",
            "kind-alpha",
        ),
        (
            KeepWatching::Off,
            "Keep Watching Cluster…",
            "kind-alpha",
            "kind-beta",
        ),
    ] {
        let beta = if alpha == KeepWatching::Off {
            KeepWatching::Watching
        } else {
            KeepWatching::Off
        };
        t.model.update(cx, |m, cx| {
            m.set_keep_watching_for_test(std::collections::BTreeMap::from([
                ("kind-alpha".to_owned(), view(alpha)),
                ("kind-beta".to_owned(), view(beta)),
            ]));
            cx.notify();
        });
        redraw(cx, &t);
        let shown = installed_inputs(cx);
        let menu = cluster_menu(&shown, &mut |_| true);
        assert!(names(&menu).contains(&item.to_owned()), "{shown:?}");
        assert_eq!(offered(cx, true), [keep]);
        assert_eq!(offered(cx, false), [stop]);
    }
    // A choice gone stale does nothing rather than the opposite.
    let refused = t.dispatch(
        cx,
        "workspace::KeepWatchingCluster",
        serde_json::json!({"cluster": "kind-beta"}),
    );
    assert!(refused.is_err(), "{refused:?}");
    // Nor does the handler behind it, should a choice get that far: beta is watched now.
    let sent = t.model.read_with(cx, |m, _| m.sent.len());
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.set_saved_watch("kind-beta", true, None, window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    t.model.read_with(cx, |m, _| {
        assert_eq!(m.sent.len(), sent, "{:?}", m.sent);
    });
}

// A refusal says what is saved, and what a choice for this session does meanwhile.
#[gpui_kit::test]
async fn a_refused_watch_command_says_what_is_so(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    for (session, saved, status, action, words) in [
        (
            Some(true),
            false,
            KeepWatching::Watching,
            "workspace::StopWatchingCluster",
            "watched for this session only",
        ),
        (
            Some(false),
            true,
            KeepWatching::Off,
            "workspace::KeepWatchingCluster",
            "off for this session",
        ),
    ] {
        let view = KeepWatchView {
            status,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: false,
            connect_failure: None,
            retry_at: None,
            sign_in: BackgroundSignIn::NotNeeded,
            command: None,
            shown_sign_in: None,
            definition: Some(1),
            refusal: None,
            session,
            saved,
            route: None,
            grant_route: None,
            credential: None,
        };
        t.model.update(cx, |m, cx| {
            m.set_keep_watching_for_test(std::collections::BTreeMap::from([(
                "kind-alpha".to_owned(),
                view,
            )]));
            cx.notify();
        });
        let refused = t.dispatch(cx, action, serde_json::json!({"cluster": "kind-alpha"}));
        let refused = format!("{:?}", refused.expect_err(action));
        assert!(refused.contains(words), "{refused}");
    }
}
