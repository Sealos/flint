//! View tests for the Keep watching column of Settings' Cluster overrides (#961): it shows the
//! saved choice, edits it in the draft, saves or reverts it, keeps the cap, and asks a cluster
//! whose sign-in runs a command for the overview's consent, leaving it off without.

use std::path::{Path, PathBuf};

use flint_core::Settings;
use flint_core::keep_watching::{BackgroundSignIn, MAX_WATCHED_CLUSTERS, too_many_watched};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use super::settings_keep_watching::DECLINED;
use super::support_tests::{
    Servers, TestWorkspace, WAIT, alpha_and_beta, kubeconfig_yaml, open_workspace_with,
};
use super::view_state::{AppState, OverrideRowState};

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

fn row(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str) -> Option<OverrideRowState> {
    state(cx, t)
        .settings
        .thresholds
        .overrides
        .into_iter()
        .find(|row| row.cluster == cluster)
}

/// Both test clusters signing in with a command that never needs to run here.
fn plugin_clusters(dir: &Path, servers: &Servers) -> Vec<PathBuf> {
    let kubeconfig = dir.join("kubeconfig");
    let yaml = kubeconfig_yaml(&[
        ("kind-alpha", &servers.silent),
        ("kind-beta", &servers.refused),
    ])
    .replace(
        "user: {token: t}",
        "user:\n    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      \
         command: /usr/bin/false\n      interactiveMode: Never",
    );
    std::fs::write(&kubeconfig, yaml).unwrap();
    vec![kubeconfig]
}

/// The workspace over `kubeconfigs` and `settings` (`settings.toml`), with the core's
/// keep-watching toggles in, and Settings open on Cluster overrides.
async fn open_overrides(
    cx: &mut TestAppContext,
    dir: &Path,
    settings: &str,
    kubeconfigs: impl FnOnce(&Path, &Servers) -> Vec<PathBuf>,
) -> TestWorkspace {
    std::fs::write(dir.join("settings.toml"), settings).unwrap();
    let t = open_workspace_with(cx, dir, kubeconfigs).await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let model = model.read(cx);
        model.keep_watching("kind-alpha").is_some() && model.keep_watching("kind-beta").is_some()
    })
    .await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);
    t.press_key_of(cx, "flint::OpenSettings");
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({ "section": "cluster_overrides" }),
    )
    .unwrap();
    t
}

/// Waits for the file as `wanted`, and the Save that wrote it answered.
async fn wait_for_file(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    wanted: impl Fn(&Settings) -> bool + 'static,
) {
    let model = t.model.clone();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        wanted(&model.read(cx).settings) && !workspace.read(cx).settings_saving()
    })
    .await;
}

/// Waits for the Save under way to be answered.
async fn wait_for_answer(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        !workspace.read(cx).settings_saving()
    })
    .await;
}

fn set(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, enabled: bool) {
    t.dispatch(
        cx,
        "settings::EditClusterKeepWatching",
        json!({ "cluster": cluster, "enabled": enabled }),
    )
    .unwrap();
}

/// `watched_clusters` naming `kind-alpha` at `server`.
fn alpha_watched(server: &str) -> String {
    format!("[[watched_clusters]]\ncontext = \"kind-alpha\"\nserver = \"{server}\"\n")
}

// covers UP-137: the column shows the saved value, an edit waits in the draft, and Save writes
// it, per context and server; turning one off saves its removal.
#[gpui_kit::test]
async fn the_keep_watching_column_shows_edits_and_saves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // Written once the servers are known, before the core reads it.
    let t = open_overrides(cx, dir.path(), "", |dir, servers| {
        std::fs::write(dir.join("settings.toml"), alpha_watched(&servers.silent)).unwrap();
        alpha_and_beta(dir, servers)
    })
    .await;

    let alpha = row(cx, &t, "kind-alpha").expect("a watched cluster has a row");
    assert!(alpha.keep_watching);
    assert_eq!(alpha.sign_in_consent, None, "nothing to consent to");
    assert!(row(cx, &t, "kind-beta").is_none(), "no global default");
    assert_eq!(
        t.label(cx, "settings-override-0-keep-watching").as_deref(),
        Some("Keep watching kind-alpha: On")
    );

    t.dispatch(
        cx,
        "settings::AddClusterOverride",
        json!({ "cluster": "kind-beta" }),
    )
    .unwrap();
    assert!(!row(cx, &t, "kind-beta").unwrap().keep_watching);
    t.click(cx, "settings-override-1-keep-watching");
    let s = state(cx, &t).settings;
    assert_eq!(s.edited, ["watched_clusters.kind-beta"]);
    assert!(row(cx, &t, "kind-beta").unwrap().keep_watching);
    assert!(
        !t.settings_toml().contains("kind-beta"),
        "nothing written before Save"
    );

    t.click(cx, "settings-save");
    wait_for_file(cx, &t, |s| s.watched_cluster("kind-beta").is_some()).await;
    let refused = t.refused_server.clone();
    let model = t.model.clone();
    let saved = model.read_with(cx, |m, _| m.settings.watched_cluster("kind-beta").cloned());
    assert_eq!(
        saved.unwrap().server,
        refused,
        "bound to the context's server"
    );
    assert!(!state(cx, &t).settings.dirty);
    assert!(
        row(cx, &t, "kind-beta").unwrap().keep_watching,
        "saved, it keeps its row"
    );

    set(cx, &t, "kind-alpha", false);
    t.click(cx, "settings-save");
    wait_for_file(cx, &t, |s| s.watched_cluster("kind-alpha").is_none()).await;
    assert!(!t.settings_toml().contains("kind-alpha"));
    assert!(t.settings_toml().contains("kind-beta"));
}

// covers UP-137: Revert drops a Keep watching edit, and Reset leaves Keep watching as it is.
#[gpui_kit::test]
async fn revert_drops_a_keep_watching_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_overrides(cx, dir.path(), "", alpha_and_beta).await;
    set(cx, &t, "kind-alpha", true);
    assert!(row(cx, &t, "kind-alpha").unwrap().keep_watching);
    assert!(state(cx, &t).settings.dirty);
    t.click(cx, "settings-revert");
    assert!(!state(cx, &t).settings.dirty);
    assert!(row(cx, &t, "kind-alpha").is_none());
    assert!(t.settings_toml().is_empty(), "nothing written");

    set(cx, &t, "kind-alpha", true);
    t.dispatch(
        cx,
        "settings::ResetClusterOverrides",
        json!({ "cluster": "kind-alpha" }),
    )
    .unwrap();
    assert!(
        row(cx, &t, "kind-alpha").unwrap().keep_watching,
        "Reset leaves Keep watching alone"
    );
}

// covers UP-137: a Save that would pass the cap is refused whole, with the toggle's words, and
// the edit stays in the draft.
#[gpui_kit::test]
async fn a_save_past_the_cap_is_refused(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let full: String = (0..MAX_WATCHED_CLUSTERS)
        .map(|i| {
            format!(
                "[[watched_clusters]]\ncontext = \"gone-{i:02}\"\nserver = \"https://gone-{i:02}.example\"\n"
            )
        })
        .collect();
    let t = open_overrides(cx, dir.path(), &full, alpha_and_beta).await;
    let before = t.settings_toml();
    set(cx, &t, "kind-alpha", true);
    t.dispatch(
        cx,
        "settings::EditDesktopNotifications",
        json!({ "enabled": true }),
    )
    .unwrap();
    t.click(cx, "settings-save");
    wait_for_answer(cx, &t).await;
    let s = state(cx, &t).settings;
    let note = s.note.unwrap_or_default();
    assert!(note.contains(&too_many_watched()), "{note}");
    assert!(s.dirty, "the edits stay");
    assert_eq!(t.settings_toml(), before, "nothing of the save is written");
}

// covers UP-137: a cluster whose sign-in runs a command shows the background sign-in switch
// when turned on, and a Save without it leaves the cluster off and says why. Nothing runs.
#[gpui_kit::test]
async fn a_sign_in_command_without_consent_stays_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_overrides(cx, dir.path(), "", plugin_clusters).await;
    set(cx, &t, "kind-alpha", true);
    let alpha = row(cx, &t, "kind-alpha").unwrap();
    assert!(alpha.keep_watching);
    assert_eq!(alpha.sign_in_consent, Some(false));
    assert!(t.find(cx, "settings-override-0-sign-in").is_some());
    assert!(t.find(cx, "settings-override-0-sign-in-command").is_some());
    // Something else to save beside it.
    t.dispatch(
        cx,
        "settings::EditDesktopNotifications",
        json!({ "enabled": true }),
    )
    .unwrap();

    if cfg!(feature = "automation") {
        // A build with the automation channel can't take consent from a click.
        t.click(cx, "settings-override-0-sign-in");
        assert_eq!(
            row(cx, &t, "kind-alpha").unwrap().sign_in_consent,
            Some(false)
        );
    }
    t.click(cx, "settings-save");
    wait_for_file(cx, &t, |s| s.desktop_notifications).await;
    let alpha = row(cx, &t, "kind-alpha").expect("the row stays to say why");
    assert!(!alpha.keep_watching);
    assert_eq!(alpha.keep_watching_note.as_deref(), Some(DECLINED));
    assert!(!t.settings_toml().contains("watched_clusters"));
    let model = t.model.clone();
    let view = model.read_with(cx, |m, _| m.keep_watching("kind-alpha").cloned().unwrap());
    assert_eq!(view.sign_in, BackgroundSignIn::Off, "no consent is given");
    assert!(!state(cx, &t).settings.dirty);

    // Declined alone, nothing is saved and the row still says why.
    set(cx, &t, "kind-beta", true);
    t.click(cx, "settings-save");
    let beta = row(cx, &t, "kind-beta").unwrap();
    assert!(!beta.keep_watching);
    assert_eq!(beta.keep_watching_note.as_deref(), Some(DECLINED));
    assert!(!state(cx, &t).settings.dirty);
}

// covers UP-137: with its switch on, a Save keeps the cluster watched and hands the consent to
// the core as the overview's switch does. Builds with the automation channel refuse that click.
#[cfg(not(feature = "automation"))]
#[gpui_kit::test]
async fn a_sign_in_command_with_consent_is_watched(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_overrides(cx, dir.path(), "", plugin_clusters).await;
    set(cx, &t, "kind-alpha", true);
    t.click(cx, "settings-override-0-sign-in");
    assert_eq!(
        row(cx, &t, "kind-alpha").unwrap().sign_in_consent,
        Some(true)
    );
    t.click(cx, "settings-save");
    wait_for_file(cx, &t, |s| s.watched_cluster("kind-alpha").is_some()).await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .keep_watching("kind-alpha")
            .is_some_and(|view| view.sign_in == BackgroundSignIn::On)
    })
    .await;
    assert_eq!(row(cx, &t, "kind-alpha").unwrap().keep_watching_note, None);
}
