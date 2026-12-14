//! The background sign-in consent saved with a keep-watching entry (#1016): written once given
//! for the saved choice, read back after a restart only while its binding holds, and removed
//! once anything voids or ends it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::tests::{allow, manager_on};
use crate::auth_plugin::tests::FakePlugin;
use crate::keep_watching::{KeepWatching, SavedSignIn};
use crate::manager::ClusterManager;
use crate::settings::{Settings, load_settings};

/// `dev`'s saved consent in the settings file in `config`.
fn saved(config: &Path) -> Option<SavedSignIn> {
    load_settings(config)
        .expect("readable settings")
        .watched_cluster("dev")
        .and_then(|entry| entry.sign_in.clone())
}

/// A manager as a launch makes it: `dev` signing in with `plugin`, the settings read from
/// `config`.
fn launched(plugin: &FakePlugin, config: &Path) -> (ClusterManager, PathBuf) {
    let (mut manager, path) = manager_on(plugin, config.to_owned(), "");
    manager.settings =
        std::sync::Arc::new(load_settings(config).unwrap_or_else(|_| Settings::default()));
    (manager, path)
}

/// Runs the passes of the manager's loop until no saved consent is being read back.
async fn settle(manager: &mut ClusterManager) {
    manager.sync_keep_watching();
    manager.sync_saved_sign_ins().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !manager.keep.restoring.is_empty() {
            let internal = manager.internal_rx.as_mut().expect("a receiver");
            if let Some(message) = internal.recv().await {
                manager.handle_internal(message).await;
            }
        }
    })
    .await
    .expect("the saved consent should have been read back");
    manager.sync_keep_watching();
    manager.sync_saved_sign_ins().await;
}

/// A manager with `dev` kept watching and its background sign-in allowed for the saved choice,
/// saved in `config`.
async fn allowed(plugin: &FakePlugin, config: &Path) -> ClusterManager {
    let (mut manager, _) = launched(plugin, config);
    allow(&mut manager).await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert!(
        saved(config).is_some(),
        "the consent is saved with the entry"
    );
    manager
}

/// Edits the plugin's kubeconfig: `from` becomes `to`.
fn edit(path: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from} not in the kubeconfig");
    std::fs::write(path, text.replace(from, to)).unwrap();
}

/// Rewrites the plugin's program with other contents, as a CLI upgrade does.
fn upgrade(plugin: &FakePlugin) {
    let text = std::fs::read_to_string(plugin.path()).unwrap();
    std::fs::write(plugin.path(), format!("{text}# upgraded\n")).unwrap();
}

/// A plugin that answers nothing, so whatever runs it never connects: the tests look at the
/// consent, not the connection.
fn plugin() -> FakePlugin {
    FakePlugin::new("exit 1\n")
}

#[tokio::test]
async fn a_restart_reads_the_saved_consent_back() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let first = allowed(&plugin, config.path()).await;
    let saved_then = saved(config.path()).unwrap();
    assert_eq!(saved_then.program, plugin.path().to_str().unwrap());
    // Quitting ends the consent in memory, not the one saved.
    first.kept_grants().quit().await;
    let mut first = first;
    settle(&mut first).await;
    assert_eq!(saved(config.path()), Some(saved_then.clone()));
    drop(first);

    let (mut manager, _) = launched(&plugin, config.path());
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    settle(&mut manager).await;
    assert_eq!(
        manager.keep_status("dev"),
        KeepWatching::Watching,
        "no click"
    );
    assert!(manager.member_consent("dev").is_some());
    assert_eq!(saved(config.path()), Some(saved_then), "still saved");
}

#[tokio::test]
async fn a_changed_program_asks_again_and_undoing_it_brings_nothing_back() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);
    let original = std::fs::read(plugin.path()).unwrap();

    upgrade(&plugin);
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None, "voided for good");
    drop(manager);

    std::fs::write(plugin.path(), original).unwrap();
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(
        load_settings(config.path())
            .unwrap()
            .watched_cluster("dev")
            .is_some(),
        "keep watching itself stays on"
    );
}

#[tokio::test]
async fn a_missing_program_asks_again() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);
    let original = std::fs::read(plugin.path()).unwrap();

    std::fs::remove_file(plugin.path()).unwrap();
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
    drop(manager);
    // Put back, it brings nothing back.
    std::fs::write(plugin.path(), &original).unwrap();
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

#[tokio::test]
async fn a_definition_changed_before_the_launch_asks_again() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);

    let (mut manager, path) = launched(&plugin, config.path());
    edit(
        &path,
        "    user: u\n",
        "    user: u\n    namespace: other\n",
    );
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
}

#[tokio::test]
async fn a_definition_changed_while_running_removes_it_and_undoing_it_leaves_it_off() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;
    let path = manager.kubeconfig_paths[0].clone();

    edit(
        &path,
        "    user: u\n",
        "    user: u\n    namespace: other\n",
    );
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);

    edit(
        &path,
        "    user: u\n    namespace: other\n",
        "    user: u\n",
    );
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
    drop(manager);
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

#[tokio::test]
async fn a_program_changed_while_running_removes_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;

    upgrade(&plugin);
    // What a start asks before it runs the program.
    let definition = manager.sign_in("dev");
    let consent = manager.keep.consents["dev"].clone();
    let crate::keep_watching::SignIn::Plugin(definition) = &*definition else {
        panic!("a plugin");
    };
    assert!(!consent.verify(definition));
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
}

#[tokio::test]
async fn turning_the_toggle_off_removes_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;

    manager.kept_grants().revoke("dev");
    manager.revoke_background_sign_in("dev");
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);
    assert!(
        load_settings(config.path())
            .unwrap()
            .watched_cluster("dev")
            .is_some(),
        "keep watching stays on"
    );
    drop(manager);
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

#[tokio::test]
async fn turning_keep_watching_off_removes_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;

    manager.kept_grants().revoke("dev");
    manager.set_keep_watching("dev".to_owned(), None).await;
    settle(&mut manager).await;
    assert!(
        load_settings(config.path())
            .unwrap()
            .watched_clusters
            .is_empty()
    );
    // Turned on again, it asks again.
    let definition = manager.keep_watching_views()["dev"].definition;
    manager
        .set_keep_watching("dev".to_owned(), definition)
        .await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
}

#[tokio::test]
async fn turning_it_off_for_the_session_removes_it() {
    use crate::keep_watching::SessionKeepWatching;
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;

    let route = manager.keep_watching_views()["dev"].grant_route.clone();
    manager.kept_grants().revoke("dev");
    manager.set_session_keep_watching("dev".to_owned(), SessionKeepWatching::Off { route });
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);
    assert!(
        load_settings(config.path())
            .unwrap()
            .watched_cluster("dev")
            .is_some(),
        "the saved choice stays"
    );
}

#[tokio::test]
async fn a_context_gone_at_launch_removes_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);

    let (mut manager, path) = launched(&plugin, config.path());
    edit(&path, "- name: dev\n", "- name: renamed\n");
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);
}

#[tokio::test]
async fn unreadable_settings_read_nothing_back_and_remove_nothing() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);
    let before = saved(config.path());

    let (mut manager, _) = launched(&plugin, config.path());
    manager.settings = std::sync::Arc::new(Settings::default());
    manager.settings_error = Some("unreadable".to_owned());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
    assert!(manager.keep.consents.is_empty(), "nothing runs");
    assert_eq!(saved(config.path()), before);
}

#[tokio::test]
async fn a_removal_that_could_not_be_written_is_tried_again() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);
    let kept = saved(config.path()).unwrap();

    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    // Turned off while the settings could not be written: the saved one stays in the file, and
    // is not read back again in this run.
    manager.settings_error = Some("cannot be written".to_owned());
    manager.kept_grants().revoke("dev");
    manager.revoke_background_sign_in("dev");
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), Some(kept));
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    // Writable again, it is removed.
    manager.settings_error = None;
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);
    assert!(manager.keep.consents.is_empty());
}

#[tokio::test]
async fn a_context_missing_at_a_cold_start_removes_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);

    let (mut manager, path) = launched(&plugin, config.path());
    edit(&path, "- name: dev\n", "- name: renamed\n");
    // As a launch whose first read never had it.
    manager.contexts = Default::default();
    manager.reload_kubeconfig().await;
    assert!(manager.cluster("dev").is_none());
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);

    // Back in the files, it asks again.
    edit(&path, "- name: renamed\n", "- name: dev\n");
    drop(manager);
    let (mut manager, _) = launched(&plugin, config.path());
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

#[tokio::test]
async fn an_off_sent_just_before_a_quit_is_still_written() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = allowed(&plugin, config.path()).await;

    // The handle ends the grant at once; the quit comes before the manager handles the Off.
    manager.kept_grants().revoke("dev");
    manager.kept_grants().quit().await;
    settle(&mut manager).await;
    assert_eq!(saved(config.path()), None);
}

#[tokio::test]
async fn a_definition_changed_while_it_is_read_back_asks_again() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);

    let (mut manager, path) = launched(&plugin, config.path());
    manager.sync_keep_watching();
    manager.sync_saved_sign_ins().await;
    assert!(manager.keep.restoring.contains("dev"));
    // A change lands before the answer, and is undone: the slot read back is gone.
    edit(
        &path,
        "    user: u\n",
        "    user: u\n    namespace: other\n",
    );
    manager.reload_kubeconfig().await;
    edit(
        &path,
        "    user: u\n    namespace: other\n",
        "    user: u\n",
    );
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(saved(config.path()), None);
}

// The file watcher reads the files once more as it starts, at every launch: a read that changes
// nothing of the context keeps the consent being read back, and the one saved.
#[tokio::test]
async fn a_read_that_changes_nothing_while_it_is_read_back_keeps_it() {
    let plugin = plugin();
    let config = tempfile::tempdir().unwrap();
    drop(allowed(&plugin, config.path()).await);
    let saved_then = saved(config.path()).unwrap();

    let (mut manager, _) = launched(&plugin, config.path());
    manager.sync_keep_watching();
    manager.sync_saved_sign_ins().await;
    assert!(manager.keep.restoring.contains("dev"));
    manager.reload_kubeconfig().await;
    settle(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert_eq!(saved(config.path()), Some(saved_then));
}
