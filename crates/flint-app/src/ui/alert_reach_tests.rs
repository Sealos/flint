use std::time::Duration;

use flint_core::SafeErrorText;
use flint_core::cluster_status::FeedSource;
use flint_core::keep_watching::KeepWatching;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::{Alerting, Reach, Silence, WatchedCluster};
use crate::ui::alert_center::menu::tests::{click_in_menu, configure, in_menu, view, workspace};
use crate::ui::clusters::Coverage;
use crate::ui::dashboard::cluster_card::ReadPhase;
use crate::ui::support_tests::WAIT;
use crate::ui::view_state::Main;

const BOTH: [&str; 2] = ["kind-alpha", "kind-beta"];

fn reach(global: bool, states: &[Alerting]) -> Reach {
    let watched = (states.iter().enumerate())
        .map(|(i, state)| WatchedCluster {
            cluster: format!("c{i}"),
            shown: format!("c{i}"),
            state: *state,
        })
        .collect();
    Reach {
        global,
        blocked: None,
        watched,
    }
}

const OFF: Alerting = Alerting::Off { own: true };

#[test]
fn exceptions_are_named_only_while_alerts_are_expected() {
    let named = |reach: &Reach| {
        let names = reach.exceptions().map(|c| c.cluster.clone());
        names.collect::<Vec<_>>()
    };
    let sign_in = Alerting::But(Silence::SignIn);
    assert_eq!(
        named(&reach(true, &[Alerting::On, OFF, sign_in])),
        ["c1", "c2"]
    );
    assert_eq!(named(&reach(true, &[OFF])), ["c0"]);
    assert_eq!(named(&reach(false, &[Alerting::On, OFF])), ["c1"]);
    assert!(named(&reach(false, &[OFF, OFF])).is_empty());
    // What is every cluster's reason is said once.
    let blocked = Alerting::But(Silence::Blocked("checks are failing"));
    assert!(named(&reach(true, &[blocked])).is_empty());
    let mixed = reach(true, &[Alerting::On, OFF, sign_in]);
    assert!(mixed.is_muted("c1") && !mixed.is_muted("c2"));
}

#[test]
fn a_cluster_nothing_reads_now_is_never_said_to_alert() {
    let watching = Coverage::Watching {
        source: FeedSource::Kept,
    };
    for (coverage, phase, want) in [
        (watching.clone(), ReadPhase::Current, None),
        (
            watching.clone(),
            ReadPhase::Starting,
            Some(Silence::Starting),
        ),
        (
            Coverage::Reconnecting {
                error: "refused".into(),
            },
            ReadPhase::Current,
            Some(Silence::Unavailable),
        ),
        (watching, ReadPhase::TimedOut, Some(Silence::Unavailable)),
        (
            Coverage::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for: None,
            },
            ReadPhase::Current,
            Some(Silence::SignIn),
        ),
        (
            Coverage::Paused { connected: true },
            ReadPhase::Current,
            Some(Silence::Paused),
        ),
        (
            Coverage::Failed(SafeErrorText::reduced("x")),
            ReadPhase::Current,
            Some(Silence::Unavailable),
        ),
        (
            Coverage::WaitingTurn,
            ReadPhase::Current,
            Some(Silence::Unavailable),
        ),
        (
            Coverage::Connecting { waiting_for: None },
            ReadPhase::Current,
            Some(Silence::Starting),
        ),
    ] {
        assert_eq!(Silence::unread(&coverage, phase), want, "{coverage:?}");
    }
}

#[test]
fn the_report_and_the_header_count_the_same() {
    let unavailable = Alerting::But(Silence::Unavailable);
    let mut reach = reach(true, &[Alerting::On, OFF, unavailable, Alerting::On]);
    assert_eq!(reach.report(), "2 of 4 watched clusters will alert.");
    assert_eq!(reach.header(), "Alerts on for 2 of 4 watched");
    let silent: Vec<&str> = reach.silent().map(|c| c.state.reason()).collect();
    assert_eq!(
        silent,
        ["alerts off by its own setting", "it can't be checked now"]
    );
    reach.blocked = Some("checks are failing");
    assert_eq!(
        reach.report(),
        "0 of 4 watched clusters will alert: checks are failing."
    );
    assert_eq!(reach.header(), "Alerts: on, but checks are failing");
    let none = Reach::default();
    assert_eq!(none.report(), "No cluster is watched, so none will alert.");
    assert_eq!(none.header(), "Alerts: off");
}

#[gpui_kit::test]
async fn the_sidebar_marks_only_a_cluster_with_its_own_alerts_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    configure(cx, &t, true, &[("kind-alpha", false)], &BOTH);
    assert!(t.find(cx, "cluster-muted-kind-alpha").is_some());
    assert!(t.find(cx, "cluster-muted-kind-beta").is_none());
    let details = |cx: &mut TestAppContext, cluster: &str| {
        t.description(cx, format!("cluster-{cluster}")).unwrap()
    };
    assert!(details(cx, "kind-alpha").contains("\nAlerts off\n"));
    assert!(details(cx, "kind-beta").contains("\nAlerts on\n"));

    // Following a default that is off, or not watched at all, is no exception to mark.
    configure(cx, &t, false, &[("kind-beta", true)], &BOTH);
    assert!(t.find(cx, "cluster-muted-kind-alpha").is_none());
    configure(cx, &t, true, &[("kind-alpha", false)], &["kind-beta"]);
    assert!(t.find(cx, "cluster-muted-kind-alpha").is_none());
    assert!(!details(cx, "kind-alpha").contains("Alerts o"));
}

#[gpui_kit::test]
async fn a_rows_menu_offers_its_alert_setting_without_selecting_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        window.right_click("cluster-kind-beta", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(in_menu(cx, &t, "Alerts"));
    // Its submenu opens once the cursor is on it.
    for _ in 0..10 {
        if in_menu(cx, &t, "Alerts off") {
            break;
        }
        t.press(cx, "down");
    }
    assert!(in_menu(cx, &t, "Alerts off"));
    click_in_menu(cx, &t, "Alerts off");
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !model.read(cx).settings.cluster_alerts.is_empty()
    })
    .await;
    t.model.read_with(cx, |model, _| {
        let own = &model.settings.cluster_alerts[0];
        assert_eq!((own.context.as_str(), own.enabled), ("kind-beta", false));
        assert!(model.active_cluster().is_none(), "it is not selected");
    });
}

#[gpui_kit::test]
async fn settings_names_each_watched_cluster_that_will_not_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    configure(cx, &t, true, &[("kind-alpha", false)], &BOTH);
    t.model.update(cx, |model, cx| {
        let mut views = (*model.keep_watching_views()).clone();
        views.insert("kind-beta".into(), view(KeepWatching::SignInNeeded));
        model.set_keep_watching_for_test(views);
        model.set_presence_for_test(
            "kind-beta",
            Coverage::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for: None,
            },
        );
        cx.notify();
    });
    // Home counts the same two, one of them needing a sign-in.
    let home = cx
        .update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| ws.view_state(window, cx))
        })
        .unwrap()
        .main;
    let Main::Home { coverage, .. } = home else {
        panic!("not Home");
    };
    assert!(coverage.starts_with("2 watched"), "{coverage}");
    assert!(coverage.contains("1 sign-in needed"), "{coverage}");

    let open = |cx: &mut TestAppContext| {
        t.dispatch(
            cx,
            "settings::ShowSettingsSection",
            json!({ "section": "alerts" }),
        )
        .unwrap();
        // The modal's opening motion.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    };
    open(cx);
    assert_eq!(
        t.label(cx, "settings-alerts-reach").as_deref(),
        Some("0 of 2 watched clusters will alert.")
    );
    let line = |cx: &mut TestAppContext, index: usize| {
        t.label(cx, format!("settings-alerts-silent-{index}"))
            .unwrap()
    };
    assert_eq!(line(cx, 0), "kind-alpha: alerts off by its own setting");
    assert_eq!(line(cx, 1), "kind-beta: sign-in needed");

    t.click(cx, "settings-alerts-fix-0");
    let section = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            let state = t.workspace.update(cx, |ws, cx| ws.view_state(window, cx));
            (state.settings.open, state.settings.section)
        })
        .unwrap()
    };
    use crate::ui::settings_view::Section;
    assert_eq!(section(cx), (true, Section::ClusterOverrides));
    let cursor = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            let state = t.workspace.update(cx, |ws, cx| ws.view_state(window, cx));
            state.settings.cursor
        })
        .unwrap()
        .expect("a cursor")
    };
    let at_alpha = cursor(cx);
    assert!(at_alpha.contains("alerts"), "{at_alpha}");

    // From the keyboard too, and Home has the sign-in.
    open(cx);
    t.dispatch(
        cx,
        "settings::FixClusterAlerts",
        json!({ "cluster": "kind-beta" }),
    )
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!section(cx).0, "Settings closed");
    assert!(t.find(cx, "home").is_some());
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
}

// A cluster that follows the default has no row in Cluster overrides until one is given.
#[gpui_kit::test]
async fn an_alert_off_by_default_opens_a_row_for_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = workspace(cx, dir.path()).await;
    configure(cx, &t, false, &[], &["kind-beta"]);
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({ "section": "alerts" }),
    )
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        t.label(cx, "settings-alerts-silent-0").as_deref(),
        Some("kind-beta: alerts off by default")
    );
    t.click(cx, "settings-alerts-fix-0");
    let settings = cx
        .update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| ws.view_state(window, cx))
        })
        .unwrap()
        .settings;
    let rows = serde_json::to_value(&settings.thresholds).unwrap();
    assert!(rows.to_string().contains("kind-beta"), "{rows}");
    assert!(!rows.to_string().contains("kind-alpha"), "{rows}");
    assert!(
        settings
            .cursor
            .is_some_and(|cursor| cursor.contains("alerts"))
    );
    assert!(!settings.dirty, "showing it changes nothing");
}
