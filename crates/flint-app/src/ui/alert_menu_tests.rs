use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::cluster_status::{FeedSource, Presence};
use flint_core::discovery::ClusterDiscovery;
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::settings::ClusterAlerts;
use gpui_kit::test::{TestAppContextExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, ElementId, InputEvent as _, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, TestAppContext, VisualTestContext, px, size,
};
use serde_json::{Value, json};

use super::super::{ClusterAlertChoice, SetClusterAlerts, install_with};
use super::after_leaving;
use crate::notifications::{DeliveryError, Notification, NotificationSender};
use crate::ui::alert_reach::Reach;
use crate::ui::clusters::{ClustersModel, Discovered};
use crate::ui::shown_server::ShownServer;
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace, standard_sections};

/// Takes every notification.
pub(in crate::ui) struct Answering;

impl NotificationSender for Answering {
    fn prepare(&self) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn send(&self, _: &Notification) -> Result<(), DeliveryError> {
        Ok(())
    }
}

pub(in crate::ui) fn view(status: KeepWatching) -> KeepWatchView {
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

/// Discovers `cluster`'s whole API, or fails to with `error`.
pub(in crate::ui) fn discover(model: &mut ClustersModel, cluster: &str, error: Option<&str>) {
    let found = (model.clusters.iter()).find(|c| c.info.name == cluster);
    let found = Discovered {
        discovery: Some(Arc::new(ClusterDiscovery::new(Vec::new()))),
        error: error.map(str::to_owned),
        generation: found.expect("a listed cluster").generation,
    };
    model.discovery.insert(cluster.to_owned(), found);
}

/// Has a feed check every kind of problem of `cluster`.
pub(in crate::ui) fn read(model: &mut ClustersModel, cluster: &str) {
    let source = FeedSource::Kept;
    model.set_presence_for_test(cluster, Presence::Watching { source });
    model.publish_first_read_for_test(cluster);
    discover(model, cluster, None);
}

/// Sets the global alert setting, the clusters' own ones and which clusters are watched.
pub(in crate::ui) fn configure(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    global: bool,
    own: &[(&str, bool)],
    watched: &[&str],
) {
    t.model.update(cx, |model, cx| {
        let servers: BTreeMap<String, String> = (model.clusters.iter())
            .filter_map(|c| Some((c.info.name.clone(), c.info.server.clone()?)))
            .collect();
        let settings = Arc::make_mut(&mut model.settings);
        settings.desktop_notifications = Some(global);
        settings.cluster_alerts = own
            .iter()
            .map(|(cluster, enabled)| ClusterAlerts {
                context: (*cluster).into(),
                server: servers[*cluster].clone(),
                enabled: *enabled,
            })
            .collect();
        model.set_keep_watching_for_test(
            watched
                .iter()
                .map(|cluster| ((*cluster).to_owned(), view(KeepWatching::Watching)))
                .collect(),
        );
        // Each watched one is read, and the selected one too.
        let active = model.active.clone();
        for cluster in servers.keys() {
            if watched.contains(&cluster.as_str()) || active.as_ref() == Some(cluster) {
                read(model, cluster);
            } else {
                model.set_presence_for_test(cluster, Presence::NotWatched);
            }
        }
        cx.notify();
    });
    cx.run_until_parked();
}

pub(in crate::ui) async fn workspace(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| install_with(&t.model, Arc::new(Answering), cx));
    t
}

/// Whether the open menu holds an item or label reading `text`.
pub(in crate::ui) fn in_menu(cx: &mut TestAppContext, t: &TestWorkspace, text: &str) -> bool {
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        window.elements().into_iter().any(|element| {
            let in_popup = (element.path().iter())
                .any(|id| matches!(id, gpui_kit::ElementId::Name(name) if name == "popup-menu"));
            in_popup && element.label() == Some(text)
        })
    })
    .unwrap()
}

/// Clicks the item reading `text` in the open menu.
pub(in crate::ui) fn click_in_menu(cx: &mut TestAppContext, t: &TestWorkspace, text: &str) {
    let modifiers = Modifiers::default();
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let position = window.find_by_label(text).bounds().center();
        let moved = MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        };
        window.dispatch_event(moved.to_platform_input(), cx);
        window.render_frame(cx);
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        window.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
        };
        window.dispatch_event(up.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
}

const BOTH: [&str; 2] = ["kind-alpha", "kind-beta"];

#[gpui_kit::test]
async fn homes_header_counts_the_watched_clusters_that_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    let off = |cluster| (cluster, false);
    for (global, own, watched, want) in [
        (true, vec![], &BOTH[..], "Alerts: on"),
        (false, vec![], &BOTH[..], "Alerts: off"),
        (
            true,
            vec![off("kind-alpha")],
            &BOTH[..],
            "Alerts on for 1 of 2 watched",
        ),
        // Every watched cluster is off, whatever the global setting says.
        (
            true,
            vec![off("kind-alpha"), off("kind-beta")],
            &BOTH[..],
            "Alerts on for 0 of 2 watched",
        ),
        (
            true,
            vec![off("kind-alpha")],
            &BOTH[..1],
            "Alerts on for 0 of 1 watched",
        ),
        (
            false,
            vec![("kind-beta", true)],
            &BOTH[..],
            "Alerts on for 1 of 2 watched",
        ),
        // The setting of a cluster not watched counts for nothing.
        (false, vec![("kind-beta", true)], &BOTH[..1], "Alerts: off"),
        (
            true,
            vec![],
            &[][..],
            "Alerts: on, but no cluster is watched",
        ),
    ] {
        configure(cx, &t, global, &own, watched);
        assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some(want), "{own:?}");
    }
    t.model.update(cx, |model, cx| {
        model.settings_error = Some("Unreadable".into());
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts: paused")
    );
}

#[gpui_kit::test]
async fn a_muted_cluster_is_marked_on_home_in_both_layouts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    configure(cx, &t, true, &[("kind-alpha", false)], &BOTH);
    let status = |cx: &mut TestAppContext, cluster: &str| {
        t.label(cx, format!("home-status-{cluster}")).unwrap()
    };
    assert!(status(cx, "kind-alpha").ends_with(" · alerts off"));
    assert!(!status(cx, "kind-beta").contains("alerts"));
    t.dispatch(cx, "workspace::ToggleHomeLayout", Value::Null)
        .unwrap();
    assert!(t.find(cx, "home-alerts-off-kind-alpha").is_some());
    assert!(t.find(cx, "home-alerts-off-kind-beta").is_none());

    // With alerts off everywhere the header says it, and no row repeats it.
    configure(cx, &t, false, &[], &BOTH);
    assert!(t.find(cx, "home-alerts-off-kind-alpha").is_none());
}

#[gpui_kit::test]
async fn a_clusters_header_says_its_own_state(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    for (global, own, want) in [
        (true, ("kind-alpha", false), "Alerts: off here"),
        (false, ("kind-beta", true), "Alerts: off here"),
        (false, ("kind-alpha", true), "Alerts: on here"),
        (true, ("kind-beta", false), "Alerts: on here"),
    ] {
        configure(cx, &t, global, &[own], &["kind-beta"]);
        assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some(want), "{own:?}");
    }
    let tooltip = t.description(cx, "alerts-menu").unwrap();
    assert!(tooltip.contains("It is not kept watching"), "{tooltip}");
    configure(cx, &t, true, &[], &BOTH);
    let tooltip = t.description(cx, "alerts-menu").unwrap();
    assert!(tooltip.contains("It is kept watching"), "{tooltip}");

    t.click(cx, "alerts-menu");
    assert!(in_menu(cx, &t, "kind-alpha"), "its choices carry its name");
    assert!(in_menu(cx, &t, "Alerts off"));
    assert!(!in_menu(cx, &t, "This cluster"));
}

#[test]
fn after_leaving_says_what_each_watch_state_does() {
    let after = |status| after_leaving(Some(&view(status)));
    assert!(after_leaving(None).contains("not kept watching"));
    assert!(after(KeepWatching::Off).contains("not kept watching"));
    assert!(after(KeepWatching::Watching).contains("still found"));
    assert!(after(KeepWatching::SignInNeeded).contains("needs a sign-in"));
    assert!(after(KeepWatching::NeedsConfirming).contains("needs a sign-in"));
    assert!(after(KeepWatching::Paused).contains("paused"));
    let mut lost = view(KeepWatching::Watching);
    lost.connect_failure = Some(flint_core::SafeErrorText::reduced("refused"));
    assert!(after_leaving(Some(&lost)).contains("can't be reached"));
}

// Home and Alerts keep the cluster selected before them: nothing there may change it unnamed.
#[gpui_kit::test]
async fn home_and_alerts_never_offer_the_active_clusters_choices(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    configure(cx, &t, true, &[("kind-beta", false)], &BOTH);
    t.model
        .read_with(cx, |m, _| assert!(m.active_cluster().is_some()));
    for page in ["workspace::OpenHome", "workspace::ShowAlerts"] {
        t.dispatch(cx, page, Value::Null).unwrap();
        t.click(cx, "alerts-menu");
        assert!(in_menu(cx, &t, "Desktop notifications"), "{page}");
        assert!(in_menu(cx, &t, "kind-beta: alerts off"), "{page}");
        for item in ["This cluster", "kind-alpha", "Alerts on", "Alerts off"] {
            assert!(!in_menu(cx, &t, item), "{page}: {item}");
        }
        t.press(cx, "escape");
    }
}

#[gpui_kit::test]
async fn a_heading_in_alerts_changes_exactly_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let center = cx.update(|cx| cx.global::<super::super::Alerts>().0.clone());
    center.update(cx, |center, cx| {
        for cluster in BOTH {
            center.summary_alert_for_test(cluster, cx);
        }
        cx.notify();
    });
    t.dispatch(cx, "workspace::ShowAlerts", Value::Null)
        .unwrap();
    t.dispatch(
        cx,
        "workspace::SetAlertFilter",
        json!({ "field": "Cluster", "value": "kind-beta" }),
    )
    .unwrap();
    assert!(t.find(cx, "alerts-cluster-kind-alpha").is_none());
    t.click(cx, "alerts-cluster-kind-beta");
    // Use the default, Alerts on.
    for key in ["down", "down", "enter"] {
        t.press(cx, key);
    }
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !model.read(cx).settings.cluster_alerts.is_empty()
    })
    .await;
    t.model.read_with(cx, |model, _| {
        let own = &model.settings.cluster_alerts;
        assert_eq!(own.len(), 1);
        assert_eq!(
            (own[0].context.as_str(), own[0].enabled),
            ("kind-beta", true)
        );
    });
}

// An unreadable file can put another file's server under the context, its revision unchanged.
#[gpui_kit::test]
async fn a_choice_made_for_another_server_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    let (cluster, shown) = t.model.read_with(cx, |model, _| {
        let beta = (model.clusters.iter())
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        (beta.info.name.clone(), ShownServer::of(beta))
    });
    let send = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.dispatch_action(&SetClusterAlerts {
                cluster: cluster.clone(),
                choice: ClusterAlertChoice::Off,
                shown: Some(shown.clone()),
            });
        });
        cx.run_until_parked();
        t.model.update(cx, |model, _| model.last_error.take())
    };
    let server = t.model.update(cx, |model, _| {
        let beta = (model.clusters.iter_mut())
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.info.server.replace("https://fallback.example".into())
    });
    let refused = send(cx).expect("said");
    assert!(refused.contains("changed since the menu"), "{refused}");
    assert!(!t.settings_toml().contains("cluster_alerts"));
    t.model.update(cx, |model, _| {
        let beta = (model.clusters.iter_mut())
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.info.server = server;
    });
    assert_eq!(send(cx), None);
}

// #1395: what the header says of a cluster is what Settings says of it.
#[gpui_kit::test]
async fn alerts_that_do_not_work_never_read_as_plain_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    let center = cx.update(|cx| cx.global::<super::super::Alerts>().0.clone());
    configure(cx, &t, true, &[], &BOTH);
    let header = |cx: &mut TestAppContext| t.label(cx, "alerts-menu").unwrap();
    let report = |cx: &mut TestAppContext| cx.update(|cx| Reach::from_app(cx).unwrap().report());
    assert_eq!(header(cx), "Alerts: on");
    assert_eq!(report(cx), "2 of 2 watched clusters will alert.");

    // One cluster needs a sign-in.
    t.model.update(cx, |model, cx| {
        let presence = Presence::NeedsSignIn {
            may_need_browser: false,
            confirming: false,
            waiting_for: None,
        };
        model.set_presence_for_test("kind-beta", presence);
        cx.notify();
    });
    assert_eq!(header(cx), "Alerts on for 1 of 2 watched");
    assert_eq!(report(cx), "1 of 2 watched clusters will alert.");
    t.click(cx, "alerts-menu");
    assert!(in_menu(cx, &t, "kind-beta: alerts on, but sign-in needed"));
    t.press(cx, "escape");
    let details = t.description(cx, "cluster-kind-beta").unwrap();
    assert!(
        details.contains("Alerts on, but sign-in needed"),
        "{details}"
    );

    // The system refuses a test: nothing is shown for any cluster, until a later answer.
    let answer = |cx: &mut TestAppContext, answer: Result<(), DeliveryError>| {
        center.update(cx, |center, cx| {
            center.os_answered(&answer);
            cx.notify();
        });
        cx.run_until_parked();
    };
    answer(cx, Err(DeliveryError::NotPermitted));
    let refused = "the system does not allow notifications";
    assert_eq!(header(cx), format!("Alerts: on, but {refused}"));
    assert_eq!(
        report(cx),
        format!("0 of 2 watched clusters will alert: {refused}.")
    );
    let details = t.description(cx, "cluster-kind-alpha").unwrap();
    assert!(
        details.contains(&format!("Alerts on, but {refused}")),
        "{details}"
    );
    answer(cx, Err(DeliveryError::Unanswered));
    assert!(header(cx).contains(refused), "no answer says nothing");
    answer(cx, Ok(()));
    assert_eq!(header(cx), "Alerts on for 1 of 2 watched");
}

// The reason is left to the tooltip where the header also names what is open: beside a detail it
// would push the cluster's name out of the header.
#[gpui_kit::test]
async fn a_long_reason_leaves_the_header_to_the_clusters_name(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    let center = cx.update(|cx| cx.global::<super::super::Alerts>().0.clone());
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    configure(cx, &t, true, &[], &BOTH);
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1280.), px(800.)));
    let cluster = |cx: &mut TestAppContext| {
        let crumb = t.find(cx, ElementId::from(("crumb", 0usize))).unwrap();
        crumb.bounds().size.width
    };
    let whole = cluster(cx);
    center.update(cx, |center, cx| {
        center.os_answered(&Err(DeliveryError::NotPermitted));
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts: on, but not now")
    );
    let tooltip = t.description(cx, "alerts-menu").unwrap();
    assert!(
        tooltip.contains("the system does not allow notifications"),
        "{tooltip}"
    );
    assert_eq!(cluster(cx), whole, "the name stays whole");
    t.click(cx, "alerts-menu");
    let state = "Alerts on, but the system does not allow notifications";
    assert!(in_menu(cx, &t, state), "for the keyboard too");
    t.press(cx, "escape");
    let keep = t.find(cx, "keep-watching").unwrap().bounds();
    assert!(keep.right() <= px(1280.), "{keep:?}");
}

// With discovery failing, a pass checks no kind of problem, so no alert can come.
#[gpui_kit::test]
async fn a_failed_rediscovery_never_reads_as_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    configure(cx, &t, true, &[], &BOTH);
    t.model.update(cx, |model, cx| {
        discover(model, "kind-beta", Some("timed out"));
        cx.notify();
    });
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts on for 1 of 2 watched")
    );
    let details = t.description(cx, "cluster-kind-beta").unwrap();
    assert!(
        details.contains("Alerts on, but it can't be checked now"),
        "{details}"
    );
}
