//! View tests for what stopped being watched without anyone choosing it: an invalid
//! `settings.toml`, a watched cluster that left kubeconfig, and kubeconfig files not read.

use std::path::PathBuf;
use std::sync::Arc;

use flint_core::cluster_status::Presence;
use flint_core::handle::ClusterSummary;
use flint_core::keep_watching::{KeepWatching, MAX_WATCHED_CLUSTERS, WatchedCluster};
use flint_core::settings::Settings;
use flint_core::{ClustersSnapshot, Command, Event};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::super::alert_center::menu::tests::{Answering, read};
use super::super::background_tests::views;
use super::super::support_tests::{
    TestWorkspace, kubeconfig_yaml, open_workspace, open_workspace_with,
};
use super::super::view_state::{AppState, HomeCardState, Main};
use super::super::workspace::{Revealed, SettingsDir};
use super::*;

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

fn home(cx: &mut TestAppContext, t: &TestWorkspace) -> (String, Vec<HomeCardState>) {
    match state(cx, t).main {
        Main::Home {
            coverage, watched, ..
        } => (coverage, watched),
        other => panic!("not the home screen: {other:?}"),
    }
}

fn label(cx: &mut TestAppContext, t: &TestWorkspace, id: &'static str) -> Option<String> {
    t.find(cx, id)
        .map(|found| found.label().unwrap_or_default().to_owned())
}

/// The core's settings event: `watched` saved, readable unless `error` says why not.
fn settings(cx: &mut TestAppContext, t: &TestWorkspace, watched: &[&str], error: Option<&str>) {
    let entries = (watched.iter())
        .map(|context| WatchedCluster::new(*context, t.server.clone()))
        .collect();
    report(cx, t, entries, error, false);
}

fn report(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    watched_clusters: Vec<WatchedCluster>,
    error: Option<&str>,
    restart_needed: bool,
) {
    let settings = Settings {
        watched_clusters,
        ..Settings::default()
    };
    t.feed(
        cx,
        Event::SettingsChanged {
            settings: Arc::new(settings),
            error: error.map(str::to_owned),
            restart_needed,
            trust_settled: 0,
        },
    );
}

fn clusters(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<ClusterSummary> {
    t.model.read_with(cx, |model, _| model.clusters.clone())
}

fn list(cx: &mut TestAppContext, t: &TestWorkspace, snapshot: ClustersSnapshot) {
    t.feed(cx, Event::ClustersChanged(Arc::new(snapshot)));
}

/// The core's list without `gone`.
fn without(cx: &mut TestAppContext, t: &TestWorkspace, gone: &str) {
    let mut clusters = clusters(cx, t);
    clusters.retain(|c| c.info.name != gone);
    list(
        cx,
        t,
        ClustersSnapshot {
            clusters,
            ..Default::default()
        },
    );
}

/// A workspace that only the test tells anything.
async fn fed(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    t.model.update(cx, |model, _| model.stop_core_events());
    t
}

const BROKEN: &str = "invalid TOML at line 3, column 7 in /config/settings.toml";

// covers UP-12: a file that breaks while a cluster is kept watching says so on Home, in the
// sidebar and in the header, never that nothing is kept watching.
#[gpui_kit::test]
async fn a_settings_file_that_breaks_says_watching_is_paused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let sender = Arc::new(Answering);
    cx.update(|cx| super::super::alert_center::install_with(&t.model, sender, cx));
    settings(cx, &t, &["kind-alpha"], None);
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(views(&[("kind-alpha", KeepWatching::Watching)]));
        read(model, "kind-alpha");
        cx.notify();
    });
    assert_eq!(label(cx, &t, "home-settings-paused"), None);
    assert_eq!(label(cx, &t, "alerts-menu").unwrap(), "Alerts: on");

    // What the core reports then: no saved watch in force.
    settings(cx, &t, &[], Some(BROKEN));
    let mut off = views(&[("kind-alpha", KeepWatching::Off)]);
    off.get_mut("kind-alpha").unwrap().saved = false;
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(off);
        model.set_presence_for_test("kind-alpha", Presence::NotWatched);
        cx.notify();
    });
    assert_eq!(
        label(cx, &t, "home-settings-paused").unwrap(),
        "Saved watches and alerts are paused: settings.toml is invalid"
    );
    assert!(t.find(cx, "home-no-watched").is_none());
    assert_eq!(label(cx, &t, "alerts-menu").unwrap(), "Alerts: paused");
    let card = t.find(cx, "settings-error").unwrap();
    assert!(
        card.label()
            .unwrap()
            .contains("saved watches and alerts are paused")
    );
    t.model.read_with(cx, |model, _| {
        assert_eq!(model.blocked_watches(), 1, "Flint runs on for it");
        assert_eq!(model.stopped_by_settings(), Some(1));
        assert!(model.settings.watched_clusters.is_empty(), "none in force");
    });

    settings(cx, &t, &["kind-alpha"], None);
    assert!(t.find(cx, "home-settings-paused").is_none());
    assert_eq!(t.model.read_with(cx, |m, _| m.blocked_watches()), 0);
}

// covers UP-12: once a file broken at launch is fixed, only a restart applies it, and the card
// and the collapsed marker say that instead of calling it invalid.
#[gpui_kit::test]
async fn a_fixed_file_that_waits_for_a_restart_is_not_called_invalid(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    report(cx, &t, Vec::new(), Some("read again"), true);
    let said = |cx: &mut TestAppContext| {
        let card = t.find(cx, "settings-error").unwrap();
        assert_eq!(card.label().unwrap(), RESTART_NEEDED);
        assert_eq!(card.description().unwrap(), UNTIL_RESTART);
    };
    said(cx);
    t.dispatch(cx, "workspace::ToggleClusterSidebar", Value::Null)
        .unwrap();
    said(cx);
    assert!(
        label(cx, &t, "home-settings-paused")
            .unwrap()
            .contains("restart Flint")
    );
}

#[test]
fn watches_stopped_by_a_file_unreadable_at_launch_are_unknown() {
    let mut gaps = WatchGaps::default();
    // The first report of a run finds it broken: how many were saved is not known.
    let saved = |count: usize| {
        let entry = |i| WatchedCluster::new(format!("c{i}"), "https://prod");
        (0..count).map(entry).collect::<Vec<_>>()
    };
    gaps.settings_changed(saved(0), true, false);
    assert_eq!(gaps.watched_before, None);
    // Broken again in another way, still unknown.
    gaps.settings_changed(saved(0), false, false);
    assert_eq!(gaps.watched_before, None);

    gaps.settings_changed(saved(0), false, true);
    gaps.settings_changed(saved(4), true, false);
    assert_eq!(gaps.watched_before, Some(saved(4)));
    gaps.settings_changed(saved(0), false, false);
    assert_eq!(
        gaps.watched_before,
        Some(saved(4)),
        "kept while it is broken"
    );
    gaps.settings_changed(saved(0), false, true);
    assert_eq!(gaps.watched_before, None);
}

// covers UP-12: Settings says where the file is and why it does not read, and both buttons work by
// click and from the keyboard.
#[gpui_kit::test]
async fn the_settings_banner_locates_the_file_and_opens_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    cx.update(|cx| cx.set_global(SettingsDir(dir.path().to_owned())));
    let path = dir.path().join("settings.toml");
    let reason = format!("invalid TOML at line 3, column 7 in {}", path.display());
    settings(cx, &t, &[], Some(&reason));
    t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
    t.wait_for_element(cx, "settings-invalid").await;
    let banner = t.find(cx, "settings-invalid").unwrap();
    assert!(
        banner
            .label()
            .unwrap()
            .contains("saved watches and alerts are paused")
    );
    let detail = banner.description().unwrap();
    assert!(detail.contains("line 3, column 7"), "{detail}");
    assert!(detail.contains(&*path.display().to_string()), "{detail}");

    let revealed = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.has_global::<Revealed>()
                .then(|| cx.remove_global::<Revealed>().0)
        })
    };
    let copied = |cx: &mut TestAppContext| {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
        text.filter(|text| !text.is_empty())
    };
    t.click(cx, "settings-reveal-file");
    assert_eq!(revealed(cx), Some(path.clone()));
    t.click(cx, "settings-copy-path");
    assert_eq!(copied(cx).as_deref(), path.to_str());

    // Close, Reveal File, Copy Path.
    t.press(cx, "tab");
    t.press(cx, "tab");
    t.press(cx, "enter");
    assert_eq!(revealed(cx), Some(path.clone()));
    t.press(cx, "tab");
    t.press(cx, "enter");
    assert_eq!(copied(cx).as_deref(), path.to_str());
}

// covers UP-06: a watched cluster that leaves kubeconfig stays on Home as not covered, until it is
// back, and nothing is asked of the core for it.
#[gpui_kit::test]
async fn a_watched_cluster_that_left_kubeconfig_stays_on_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let before = clusters(cx, &t);
    settings(cx, &t, &["kind-beta"], None);
    without(cx, &t, "kind-beta");

    let (coverage, watched) = home(cx, &t);
    assert!(coverage.contains("1 watched"), "{coverage}");
    assert!(coverage.contains("1 unavailable"), "{coverage}");
    let row = &watched[0];
    assert_eq!(
        (&*row.cluster, row.status.as_str()),
        ("kind-beta", NOT_IN_KUBECONFIG)
    );
    let note = row.note.as_deref().unwrap();
    assert!(note.starts_with("Not in kubeconfig since "), "{note}");
    assert!(row.attention && !row.sign_in);
    assert!(t.find(cx, "home-attention-kind-beta").is_some());
    assert!(
        t.find(cx, "home-open-kind-beta").is_none(),
        "nothing to open"
    );
    t.model.read_with(cx, |model, _| {
        assert!(model.any_kept_watching(), "alerts stay on for it");
        assert_eq!(model.blocked_watches(), 1);
        assert!(model.sent.is_empty());
    });

    list(
        cx,
        &t,
        ClustersSnapshot {
            clusters: before,
            ..Default::default()
        },
    );
    assert!(t.model.read_with(cx, |m, _| m.missing_watches().is_empty()));
    assert!(home(cx, &t).1.iter().all(|c| c.status != NOT_IN_KUBECONFIG));
}

// covers UP-06: with every cluster gone, Home still says which ones are not watched.
#[gpui_kit::test]
async fn the_last_cluster_leaving_kubeconfig_is_still_shown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["kind-beta"], None);
    list(cx, &t, ClustersSnapshot::default());
    assert_eq!(home(cx, &t).1.len(), 1);
    assert!(t.find(cx, "home-attention-kind-beta").is_some());

    settings(cx, &t, &[], None);
    assert!(matches!(state(cx, &t).main, Main::NoContexts));
}

// covers UP-06: Stop Watching asks the core to forget that watch alone. One listed again is not
// stopped through it.
#[gpui_kit::test]
async fn stop_watching_forgets_a_missing_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["kind-beta"], None);
    let stop = |cx: &mut TestAppContext| {
        t.dispatch(
            cx,
            "workspace::StopWatchingMissingCluster",
            json!({"cluster": "kind-beta"}),
        )
    };
    assert!(stop(cx).is_err(), "it is listed");
    without(cx, &t, "kind-beta");
    t.click(cx, "home-stop-missing-kind-beta");
    t.model.read_with(cx, |model, _| {
        assert!(
            matches!(
                &model.sent[..],
                [Command::SetKeepWatching { cluster, definition: None }] if cluster == "kind-beta"
            ),
            "{:?}",
            model.sent
        );
    });
    settings(cx, &t, &[], None);
    assert!(home(cx, &t).1.is_empty());
}

#[test]
fn a_missing_watch_says_when_it_left_and_what_was_known() {
    let missing = |since, unread: &[&str], counts| MissingWatch {
        cluster: "prod".into(),
        server: "https://prod".into(),
        since,
        unread: unread.iter().map(|file| (*file).to_owned()).collect(),
        session: false,
        last: None,
        counts,
    };
    let counts = |critical, warning, incomplete| {
        Some(SeverityCounts {
            critical,
            warning,
            incomplete,
        })
    };
    let at: Timestamp = "2026-12-22T14:02:00Z".parse().unwrap();
    let note = |watch: MissingWatch| watch.note(at, &jiff::tz::TimeZone::UTC);
    assert_eq!(
        note(missing(Some(at), &[], counts(1, 2, false))),
        "Not in kubeconfig since 14:02. Last known: 1 critical, 2 warnings."
    );
    assert_eq!(
        note(missing(Some(at), &[], counts(0, 1, true))),
        "Not in kubeconfig since 14:02. Last known: at least 1 warning."
    );
    // Gone before this run: no time is claimed.
    assert_eq!(note(missing(None, &[], None)), "Not in kubeconfig.");
    // Not known to be gone.
    let unknown = missing(None, &["broken.yaml"], None);
    assert_eq!(unknown.word(), "not listed");
    assert_eq!(
        note(unknown),
        "Not listed: it may be defined in broken.yaml, which can't be read."
    );
}

// covers UP-06: with 30 clusters and one broken file, a notice above Home names the file, and it
// stays dismissed until the files change. The collapsed sidebar marks it either way.
#[gpui_kit::test]
async fn a_broken_kubeconfig_file_is_named_above_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let names: Vec<String> = (0..30).map(|i| format!("cluster-{i:02}")).collect();
        let contexts: Vec<_> = (names.iter())
            .map(|name| (name.as_str(), servers.silent.as_str()))
            .collect();
        let (good, broken) = (dir.join("good"), dir.join("broken.yaml"));
        std::fs::write(&good, kubeconfig_yaml(&contexts)).unwrap();
        std::fs::write(&broken, "clusters: [\n  token: hunter2\n").unwrap();
        vec![good, broken]
    })
    .await;
    assert_eq!(clusters(cx, &t).len(), 30);
    let notice = t.find(cx, "kubeconfig-notice").unwrap();
    assert_eq!(notice.label().unwrap(), "broken.yaml can't be read");
    let detail = notice.description().unwrap();
    assert!(detail.contains("not listed"), "{detail}");
    assert!(!detail.contains("hunter2"), "{detail}");
    let window = cx
        .update_window(t.window, |_, window, _| window.viewport_size())
        .unwrap();
    assert!(notice.bounds().bottom() < window.height / 2., "in sight");

    t.click(cx, "kubeconfig-notice-dismiss");
    assert!(t.find(cx, "kubeconfig-notice").is_none());
    t.dispatch(cx, "workspace::ToggleClusterSidebar", Value::Null)
        .unwrap();
    assert_eq!(
        label(cx, &t, "kubeconfig-marker").unwrap(),
        "broken.yaml can't be read"
    );

    // Another file breaks too: said again.
    let clusters = clusters(cx, &t);
    let errors = vec![
        (PathBuf::from("/k/broken.yaml"), "bad".to_owned()),
        (PathBuf::from("/k/prod.yaml"), "bad".to_owned()),
    ];
    let snapshot = ClustersSnapshot {
        clusters,
        errors,
        paths: vec![(PathBuf::from("/k/old.yaml"), false)],
        ..Default::default()
    };
    list(cx, &t, snapshot);
    assert_eq!(
        label(cx, &t, "kubeconfig-notice").unwrap(),
        "broken.yaml, prod.yaml, old.yaml can't be read or were not found"
    );
    t.click(cx, "kubeconfig-notice-settings");
    t.wait_for_element(cx, "settings-view").await;
}

// covers UP-06: the removal of the selected cluster stays said until dismissed or until the context
// is back, whatever is selected meanwhile, and in the collapsed sidebar too.
#[gpui_kit::test]
async fn the_removal_of_the_selected_cluster_stays_until_dismissed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let before = clusters(cx, &t);
    let remove = |cx: &mut TestAppContext| {
        without(cx, &t, "kind-beta");
        t.feed(cx, Event::ActiveChanged(None));
        t.feed(cx, Event::ActiveRemoved("kind-beta".into()));
    };
    remove(cx);
    let said = "\"kind-beta\" was removed from your kubeconfig files";
    assert_eq!(label(cx, &t, "cluster-removed-notice").unwrap(), said);

    // Selecting another cluster, the next command to the core, leaves it.
    t.model
        .update(cx, |model, _| model.activate("kind-alpha".into()));
    t.feed(cx, Event::ActiveChanged(Some("kind-alpha".into())));
    assert_eq!(label(cx, &t, "cluster-removed-notice").unwrap(), said);
    t.dispatch(cx, "workspace::ToggleClusterSidebar", Value::Null)
        .unwrap();
    assert_eq!(label(cx, &t, "cluster-removed-marker").unwrap(), said);

    t.click(cx, "cluster-removed-dismiss");
    assert!(t.find(cx, "cluster-removed-notice").is_none());
    assert!(t.find(cx, "cluster-removed-marker").is_none());

    remove(cx);
    assert!(t.find(cx, "cluster-removed-notice").is_some());
    let snapshot = ClustersSnapshot {
        clusters: before,
        ..Default::default()
    };
    list(cx, &t, snapshot);
    assert!(t.find(cx, "cluster-removed-notice").is_none(), "it is back");
}

/// Puts `cluster` on for this session, watching.
fn watch_for_session(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) {
    let mut on = views(&[(cluster, KeepWatching::Watching)]);
    let view = on.get_mut(cluster).unwrap();
    (view.session, view.saved) = (Some(true), false);
    t.feed(cx, Event::KeepWatchingChanged(Arc::new(on)));
}

// covers UP-12, UP-139: a watch for this session goes on while settings.toml can't be read, so what
// is said to be paused is the saved ones, and it is named.
#[gpui_kit::test]
async fn a_session_watch_is_not_said_to_be_paused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["kind-alpha"], None);
    watch_for_session(cx, &t, "kind-beta");
    settings(cx, &t, &[], Some(BROKEN));
    let home = label(cx, &t, "home-settings-paused").unwrap();
    assert!(
        home.starts_with("Saved watches and alerts are paused"),
        "{home}"
    );
    assert!(
        home.contains("Still watched for this session: kind-beta"),
        "{home}"
    );
    let card = t.find(cx, "settings-error").unwrap();
    let said = format!("{} {}", card.label().unwrap(), card.description().unwrap());
    assert!(!said.contains("background watching"), "{said}");
    assert!(
        said.contains("saved watches and alerts are paused"),
        "{said}"
    );
    assert!(said.contains("kind-beta"), "{said}");
    let tray = t.model.read_with(cx, |model, _| model.blocked_watches());
    assert_eq!(tray, 1, "only the saved one");
}

// covers UP-06: a missing cluster that an unreadable file may define names that file.
#[gpui_kit::test]
async fn a_cluster_that_may_be_in_a_broken_file_names_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["prod"], None);
    let snapshot = ClustersSnapshot {
        clusters: clusters(cx, &t),
        errors: vec![(PathBuf::from("/k/broken.yaml"), "bad".to_owned())],
        ..Default::default()
    };
    list(cx, &t, snapshot);
    let note = home(cx, &t).1[0].note.clone().unwrap();
    assert!(note.contains("broken.yaml"), "{note}");
}

// covers UP-06, UP-139: a cluster watched for this session only keeps a row too when it leaves,
// marked so. Stopping it asks the core for nothing, as nothing is saved.
#[gpui_kit::test]
async fn a_session_watch_that_left_kubeconfig_stays_on_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    watch_for_session(cx, &t, "kind-beta");
    without(cx, &t, "kind-beta");
    t.feed(cx, Event::KeepWatchingChanged(Arc::default()));
    let row = home(cx, &t).1.remove(0);
    assert_eq!(row.status, NOT_IN_KUBECONFIG);
    assert!(row.note.unwrap().contains("for this session only"));
    assert_eq!(
        label(cx, &t, "home-status-kind-beta").unwrap(),
        "not in kubeconfig · this session"
    );
    t.click(cx, "home-stop-missing-kind-beta");
    assert!(home(cx, &t).1.is_empty());
    assert!(t.model.read_with(cx, |model, _| model.sent.is_empty()));
}

// covers UP-06: each file is dismissed as it is. One that is repaired does not bring the others
// back, and one that breaks again is news.
#[gpui_kit::test]
async fn a_kubeconfig_notice_is_dismissed_file_by_file(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let clusters = clusters(cx, &t);
    let broken = |cx: &mut TestAppContext, files: &[(&str, &str)]| {
        let snapshot = ClustersSnapshot {
            clusters: clusters.clone(),
            errors: (files.iter())
                .map(|(path, why)| (PathBuf::from(path), (*why).to_owned()))
                .collect(),
            ..Default::default()
        };
        list(cx, &t, snapshot);
        label(cx, &t, "kubeconfig-notice")
    };
    assert_eq!(
        broken(cx, &[("/k/a", "bad"), ("/k/b", "bad")]).unwrap(),
        "a, b can't be read"
    );
    t.click(cx, "kubeconfig-notice-dismiss");
    assert_eq!(broken(cx, &[("/k/b", "bad")]), None, "a was repaired");
    assert_eq!(
        broken(cx, &[("/k/a", "bad"), ("/k/b", "bad")]).unwrap(),
        "a can't be read",
        "a broke again"
    );
    assert_eq!(
        broken(cx, &[("/k/b", "worse")]).unwrap(),
        "b can't be read",
        "for another reason"
    );
}

// covers UP-06: the default kubeconfig file that never was there is no news beside other files. One
// that was there, or that KUBECONFIG names, is.
#[gpui_kit::test]
async fn a_default_kubeconfig_that_never_existed_is_not_announced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let clusters = clusters(cx, &t);
    let default = std::env::home_dir().unwrap().join(".kube").join("config");
    let looked = |cx: &mut TestAppContext, env: Option<&str>, exists| {
        t.model
            .update(cx, |model, _| model.kubeconfig_env = env.map(Into::into));
        let snapshot = ClustersSnapshot {
            clusters: clusters.clone(),
            paths: vec![(default.clone(), exists)],
            ..Default::default()
        };
        list(cx, &t, snapshot);
        t.find(cx, "kubeconfig-notice").is_some()
    };
    assert!(!looked(cx, None, false));
    assert!(looked(cx, Some("/k/config"), false), "asked for");
    assert!(!looked(cx, None, true));
    assert!(looked(cx, None, false), "it was there");
}

// covers UP-124: with only a missing cluster watched, Settings shows the alerts that are on, as the
// header does, and a click and Enter turn them off alike.
#[gpui_kit::test]
async fn settings_and_the_header_agree_on_alerts_for_a_missing_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["kind-beta"], None);
    without(cx, &t, "kind-beta");
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({"section": "alerts"}),
    )
    .unwrap();
    let checked = |cx: &mut TestAppContext| {
        t.find(cx, "settings-desktop-notifications")
            .unwrap()
            .checked()
    };
    assert_eq!(checked(cx), Some(true));
    t.click(cx, "settings-desktop-notifications");
    assert_eq!(checked(cx), Some(false), "a click turns them off");
    t.dispatch(cx, "settings::RevertSettings", Value::Null)
        .unwrap();
    assert_eq!(checked(cx), Some(true));
    let stop = super::super::settings_view::Stop::DesktopNotifications;
    t.workspace
        .update(cx, |ws, _| ws.set_settings_cursor_for_test(stop));
    t.press(cx, "enter");
    assert_eq!(checked(cx), Some(false), "and so does Enter");
}

// covers UP-124: a watched cluster that left kubeconfig, with its alerts off, has its setting where
// its button says.
#[gpui_kit::test]
async fn a_missing_clusters_alerts_are_turned_on_in_its_overrides(cx: &mut TestAppContext) {
    use super::super::settings_view::Section;

    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    cx.update(|cx| {
        super::super::alert_center::install_with(&t.model, Arc::new(Answering), cx);
    });
    let settings = Settings {
        watched_clusters: vec![WatchedCluster::new("kind-beta", t.server.clone())],
        cluster_alerts: vec![flint_core::settings::ClusterAlerts {
            context: "kind-beta".into(),
            server: t.server.clone(),
            enabled: false,
        }],
        ..Settings::default()
    };
    t.feed(
        cx,
        Event::SettingsChanged {
            settings: Arc::new(settings),
            error: None,
            restart_needed: false,
            trust_settled: 0,
        },
    );
    without(cx, &t, "kind-beta");
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({"section": "alerts"}),
    )
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let button = t.label(cx, "settings-alerts-fix-0").unwrap();
    assert!(button.starts_with("Show Cluster Overrides"), "{button}");
    t.click(cx, "settings-alerts-fix-0");
    let settings = cx
        .update_window(t.window, |_, window, cx| {
            t.workspace.update(cx, |ws, cx| ws.view_state(window, cx))
        })
        .unwrap()
        .settings;
    assert!(settings.open);
    assert_eq!(settings.section, Section::ClusterOverrides);
    let cursor = settings.cursor.expect("on its row");
    assert!(cursor.contains("alerts"), "{cursor}");
}

// covers UP-12: while only a restart is needed, nothing that is refused calls the file invalid.
#[gpui_kit::test]
async fn a_refusal_before_a_restart_says_to_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    report(cx, &t, Vec::new(), Some("read again"), true);
    let why = t
        .dispatch(
            cx,
            "workspace::UntrustCluster",
            json!({"cluster": "kind-beta"}),
        )
        .unwrap_err()
        .to_string();
    assert!(!why.contains("invalid"), "{why}");
    let keep = super::super::home::keep_button(None, Some(SettingsProblem::RestartNeeded));
    assert!(keep.tip.contains("restarts"), "{}", keep.tip);
}

// covers UP-123: the core watches the first 32 saved clusters, whatever was stopped among them, so
// the 33rd is not missing when a stop for this session leaves room.
#[gpui_kit::test]
async fn a_cluster_past_the_cap_is_not_missing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let gone: Vec<String> = (0..MAX_WATCHED_CLUSTERS)
        .map(|i| format!("c{i:02}"))
        .collect();
    let saved: Vec<&str> = std::iter::once("kind-alpha")
        .chain(gone.iter().map(String::as_str))
        .collect();
    let mut stopped = views(&[("kind-alpha", KeepWatching::Off)]);
    stopped.get_mut("kind-alpha").unwrap().session = Some(false);
    t.feed(cx, Event::KeepWatchingChanged(Arc::new(stopped)));
    settings(cx, &t, &saved, None);
    let missing = t.model.read_with(cx, |model, _| model.missing_watches());
    let missing: Vec<&str> = missing.iter().map(|m| m.cluster.as_str()).collect();
    assert_eq!(missing, gone[..MAX_WATCHED_CLUSTERS - 1]);
}

// covers UP-06: a context that pointed at another server when it left was not the watched cluster:
// the row, its counts and its alerts are those of the saved server.
#[gpui_kit::test]
async fn a_moved_context_that_left_is_not_the_watched_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    let saved = |server: &str| vec![WatchedCluster::new("kind-beta", server)];
    let listed = clusters(cx, &t);
    let beta = listed.iter().find(|c| c.info.name == "kind-beta");
    let server = beta.unwrap().info.server.clone().unwrap();
    report(cx, &t, saved("https://a.example"), None, false);
    without(cx, &t, "kind-beta");
    let missing = |cx: &mut TestAppContext| {
        t.model
            .read_with(cx, |model, _| model.missing_watches().remove(0))
    };
    let moved = missing(cx);
    assert_eq!(moved.server, "https://a.example");
    assert!(moved.last.is_none() && moved.counts.is_none());
    assert!(moved.since.is_some(), "the context left all the same");

    // The saved server but for a trailing slash is the same one.
    report(cx, &t, saved(&format!("{server}/")), None, false);
    assert!(missing(cx).last.is_some());
}

// covers UP-06, UP-123: a watch the core stopped is stopped, though settings.toml could not be
// written, so its context leaving kubeconfig is no news.
#[gpui_kit::test]
async fn a_stop_that_could_not_be_saved_is_not_missing_later(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = fed(cx, dir.path()).await;
    settings(cx, &t, &["kind-beta"], None);
    let stopped = views(&[("kind-beta", KeepWatching::Off)]);
    assert!(stopped["kind-beta"].saved);
    t.feed(cx, Event::KeepWatchingChanged(Arc::new(stopped)));
    without(cx, &t, "kind-beta");
    let missing = |cx: &mut TestAppContext| {
        t.model
            .read_with(cx, |model, _| model.missing_watches().len())
    };
    assert_eq!(missing(cx), 0);
    t.feed(cx, Event::KeepWatchingChanged(Arc::default()));
    assert_eq!(missing(cx), 0, "once the core lists it no more");
    assert_eq!(t.model.read_with(cx, |m, _| m.blocked_watches()), 0);
}
