use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::settings::ClusterAlerts;
use gpui_kit::test::{TestAppContextExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::super::install_with;
use super::{Choices, after_leaving};
use crate::notifications::FreedesktopSender;
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace, standard_sections};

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
        cx.notify();
    });
    cx.run_until_parked();
}

async fn workspace(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| install_with(&t.model, Arc::new(FreedesktopSender), cx));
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
        (true, vec![], &[][..], "Alerts: on, no cluster watched"),
    ] {
        configure(cx, &t, global, &own, watched);
        assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some(want), "{own:?}");
    }
    t.model.update(cx, |model, cx| {
        model.settings_error = Some("Unreadable".into());
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some("Alerts: off"));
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

#[gpui_kit::test]
async fn a_choice_made_for_another_server_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    let choices = t
        .model
        .read_with(cx, |model, _| Choices::of(model, "kind-beta").unwrap());
    let set = |cx: &mut TestAppContext, endpoint: u64| {
        t.dispatch(
            cx,
            "workspace::SetClusterAlerts",
            json!({ "cluster": "kind-beta", "choice": "off", "endpoint": endpoint }),
        )
        .unwrap();
        cx.run_until_parked();
        t.model.read_with(cx, |model, _| model.last_error.clone())
    };
    let refused = set(cx, choices.endpoint + 1).expect("said");
    assert!(refused.contains("changed since the menu"), "{refused}");
    assert!(!t.settings_toml().contains("cluster_alerts"));
    t.model.update(cx, |model, _| model.last_error = None);
    assert_eq!(set(cx, choices.endpoint), None);
}
