use std::sync::Arc;
use std::time::Duration;

use flint_core::SafeErrorText;
use flint_core::cluster_status::FeedSource;
use flint_core::keep_watching::KeepWatching;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::{Reach, Report, Silence, Silent, WatchedCluster};
use crate::notifications::FreedesktopSender;
use crate::ui::alert_center::install_with;
use crate::ui::alert_center::menu::tests::{configure, view};
use crate::ui::clusters::Coverage;
use crate::ui::dashboard::cluster_card::ReadPhase;
use crate::ui::support_tests::{TestWorkspace, open_workspace};
use crate::ui::view_state::Main;

const BOTH: [&str; 2] = ["kind-alpha", "kind-beta"];

fn reach(global: bool, on: &[bool]) -> Reach {
    let watched = (on.iter().enumerate())
        .map(|(i, on)| WatchedCluster {
            cluster: format!("c{i}"),
            shown: format!("c{i}"),
            on: *on,
        })
        .collect();
    Reach { global, watched }
}

#[test]
fn muted_clusters_are_named_only_while_alerts_are_expected() {
    let muted = |reach: &Reach| reach.muted().map(|c| c.cluster.clone()).collect::<Vec<_>>();
    assert_eq!(muted(&reach(true, &[true, false])), ["c1"]);
    assert_eq!(muted(&reach(true, &[false])), ["c0"]);
    assert_eq!(muted(&reach(false, &[true, false])), ["c1"]);
    assert!(muted(&reach(false, &[false, false])).is_empty());
    assert!(reach(true, &[true, false]).is_muted("c1"));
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
fn the_report_counts_what_will_alert() {
    let silent = |why| Silent {
        cluster: "c".into(),
        shown: "c".into(),
        why,
    };
    let mut report = Report {
        watched: 12,
        silent: vec![
            silent(Silence::SignIn),
            silent(Silence::Off { own: true }),
            silent(Silence::Unavailable),
        ],
        blocked: None,
    };
    assert_eq!(report.text(), "9 of 12 watched clusters will alert.");
    report.blocked = Some("alert checks are failing");
    assert_eq!(
        report.text(),
        "0 of 12 watched clusters will alert: alert checks are failing."
    );
    assert_eq!(
        Report::default().text(),
        "No cluster is watched, so none will alert."
    );
}

async fn workspace(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| install_with(&t.model, Arc::new(FreedesktopSender), cx));
    t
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
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Alerts").is_some());
    })
    .unwrap();
    t.model
        .read_with(cx, |model, _| assert!(model.active_cluster().is_none()));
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
