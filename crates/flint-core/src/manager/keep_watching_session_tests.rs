//! Keep watching for the running session only (#962): a choice held in memory over the saved
//! one, which wins while set, is never written, counts toward the cap, needs the same consent for
//! a sign-in command, and does not follow a context pointed elsewhere.

use std::path::Path;

use super::tests::{allow, land_kept, set_manager, sync};
use crate::ServerVersion;
use crate::auth_plugin::tests::FakePlugin;
use crate::credential::{CredentialSource, WriteCredential};
use crate::handle::ConnectionState;
use crate::keep_watching::{
    KeepWatching, KeepWatchingOn, MAX_WATCHED_CLUSTERS, SessionKeepWatching, too_many_watched,
};
use crate::manager::{ClusterManager, Internal};
use crate::settings::{Settings, SettingsWrite};

/// Turns `id` on for the session, over the definition it has now.
fn session_on(manager: &mut ClusterManager, id: &str) {
    let definition = manager.keep_watching_views()[id]
        .definition
        .expect("a definition");
    manager.set_session_keep_watching(id.to_owned(), SessionKeepWatching::On { definition });
    sync(manager);
}

fn session(manager: &mut ClusterManager, id: &str, choice: SessionKeepWatching) {
    manager.set_session_keep_watching(id.to_owned(), choice);
    sync(manager);
}

/// Saves `id` on (over its current definition) or off, as the overview's button does.
async fn save(manager: &mut ClusterManager, id: &str, on: bool) {
    let definition = on
        .then(|| manager.keep_watching_views()[id].definition)
        .flatten();
    manager.set_keep_watching(id.to_owned(), definition).await;
    sync(manager);
}

/// What `flint mcp` and the next launch read: the settings file.
fn on_disk(dir: &Path) -> Settings {
    crate::settings::load_settings(dir).expect("readable settings")
}

// covers UP-137: on for the session wins over a saved off, runs a feed, and is never written.
#[tokio::test]
async fn on_for_the_session_wins_over_the_saved_choice_and_is_never_written() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");

    session_on(&mut manager, "other");

    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert!(manager.keep.feeds.contains_key("other"), "a feed runs");
    let view = &manager.keep_watching_views()["other"];
    assert_eq!((view.session, view.saved), (Some(true), false));
    assert!(manager.settings.watched_cluster("other").is_none());
    assert!(
        on_disk(config.path()).watched_clusters.is_empty(),
        "flint mcp sees only the saved choice"
    );

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"));
    assert_eq!(manager.keep_watching_views()["other"].session, None);
}

// covers UP-137: off for the session wins over a saved on; the saved choice comes back with Use
// saved setting.
#[tokio::test]
async fn off_for_the_session_wins_until_the_saved_choice_is_used_again() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    save(&mut manager, "other", true).await;
    land_kept(&mut manager, "other").await;

    session(&mut manager, "other", SessionKeepWatching::Off);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"), "its feed stops");
    assert!(
        on_disk(config.path()).watched_cluster("other").is_some(),
        "the saved choice stays"
    );

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert!(manager.keep.feeds.contains_key("other"));
}

// covers UP-137: changing the saved choice, from the button or Settings, leaves the session's.
#[tokio::test]
async fn saving_does_not_clear_the_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");

    session(&mut manager, "other", SessionKeepWatching::Off);
    save(&mut manager, "other", true).await;
    assert!(manager.settings.watched_cluster("other").is_some());
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    let view = &manager.keep_watching_views()["other"];
    assert_eq!((view.session, view.saved), (Some(false), true));

    session_on(&mut manager, "other");
    save(&mut manager, "other", false).await;
    let writes = vec![SettingsWrite::KeepWatching {
        context: "other".into(),
        on: None,
    }];
    let (reply, answer) = tokio::sync::oneshot::channel();
    manager
        .handle_internal(Internal::WriteSettings { writes, reply })
        .await;
    sync(&mut manager);
    answer.await.unwrap().unwrap();
    assert!(manager.settings.watched_cluster("other").is_none());
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert!(manager.keep.feeds.contains_key("other"), "its feed runs on");
    assert_eq!(manager.keep_watching_views()["other"].session, Some(true));
}

/// Saves `count` entries for contexts that are not loaded.
async fn fill(manager: &mut ClusterManager, dir: &Path, count: usize) {
    let full = (0..count)
        .map(|i| SettingsWrite::KeepWatching {
            context: format!("gone-{i:02}"),
            on: Some(KeepWatchingOn {
                server: format!("https://gone-{i:02}.example"),
                definition: 0,
            }),
        })
        .collect::<Vec<_>>();
    SettingsWrite::write_all(dir, &full).unwrap();
    manager.reload_settings().await;
    assert_eq!(manager.settings.watched_clusters.len(), count);
}

// covers UP-137: clusters on for the session count toward the cap of 32, for the session's own
// toggle and for a save.
#[tokio::test]
async fn the_cap_counts_clusters_on_for_the_session() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    fill(&mut manager, config.path(), MAX_WATCHED_CLUSTERS).await;
    session_on(&mut manager, "other");
    assert_eq!(manager.keep_status("other"), KeepWatching::Off, "refused");
    assert_eq!(manager.keep_watching_views()["other"].session, None);

    let last = SettingsWrite::KeepWatching {
        context: format!("gone-{:02}", MAX_WATCHED_CLUSTERS - 1),
        on: None,
    };
    SettingsWrite::write_all(config.path(), &[last]).unwrap();
    manager.reload_settings().await;
    assert_eq!(
        manager.settings.watched_clusters.len(),
        MAX_WATCHED_CLUSTERS - 1
    );
    session_on(&mut manager, "other");
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert_eq!(
        manager.keep_watching_views()["dev"].refusal,
        Some(too_many_watched())
    );
    let slot = manager.cluster("dev").unwrap();
    let writes = [SettingsWrite::KeepWatching {
        context: "dev".into(),
        on: Some(KeepWatchingOn {
            server: slot.info.grant_server().unwrap(),
            definition: slot.fingerprint.unwrap(),
        }),
    }];
    assert_eq!(
        manager.check_keep_watching_writes(&writes),
        Err(too_many_watched())
    );
}

// covers UP-137: on for the session, a cluster whose sign-in runs a command runs nothing until
// its background sign-in toggle is turned on, and that consent ends with the session's choice.
#[tokio::test]
async fn a_sign_in_command_needs_the_same_consent_for_the_session() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");

    session_on(&mut manager, "dev");
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(manager.keep.consents.is_empty(), "no consent is given");
    assert!(!manager.keep.feeds.contains_key("dev"), "nothing runs");

    let shown = manager.keep_watching_views()["dev"]
        .shown_sign_in
        .expect("a plugin definition");
    let offer = manager.offer_keep_watching("dev", shown).unwrap();
    manager.approve_keep_watching(offer.approve()).await;
    sync(&mut manager);
    assert!(manager.keep.consents.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert!(
        on_disk(config.path()).watched_clusters.is_empty(),
        "approving writes nothing"
    );

    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert!(!manager.keep.consents.contains_key("dev"));
    assert!(!manager.keep.feeds.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
}

// Off for the session ends a saved cluster's consent at once, and Use saved setting does not
// bring it back.
#[tokio::test]
async fn off_for_the_session_ends_consent_for_good() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    assert!(manager.keep.consents.contains_key("dev"));

    session(&mut manager, "dev", SessionKeepWatching::Off);
    assert!(!manager.keep.consents.contains_key("dev"));
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

// covers UP-137: a context pointed at another route drops the session's choice, which does not
// come back when it is pointed back.
#[tokio::test]
async fn a_repointed_context_does_not_inherit_the_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    session_on(&mut manager, "other");
    let at = manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == "other")
        .unwrap();

    manager.clusters[at].info.proxy_url = Some("http://proxy.example:3128".to_owned());
    sync(&mut manager);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert_eq!(manager.keep_watching_views()["other"].session, None);
    assert!(!manager.keep.feeds.contains_key("other"));

    manager.clusters[at].info.proxy_url = None;
    sync(&mut manager);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
}

// A disconnect forgets the session's choice.
#[tokio::test]
async fn a_disconnect_forgets_the_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    session_on(&mut manager, "other");
    manager.disconnect_cluster("other".to_owned()).await;
    sync(&mut manager);
    assert_eq!(manager.keep_watching_views()["other"].session, None);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
}

fn connect(manager: &mut ClusterManager, id: &str) {
    let slot = manager.cluster_mut(id).expect("loaded");
    slot.state = ConnectionState::Connected(ServerVersion {
        git_version: "v1.30.0".into(),
        platform: "linux/arm64".into(),
    });
    slot.write_credential = Some(WriteCredential::new(
        Vec::new(),
        CredentialSource::Definition,
        None,
        None,
    ));
}

// covers UP-137: a forward survives a switch away from a cluster kept watching for the session,
// and ends once the saved choice (off) is used again.
#[tokio::test]
async fn a_forward_survives_a_switch_by_the_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    manager.sync_forwards();
    connect(&mut manager, "other");
    let route = manager
        .cluster("other")
        .unwrap()
        .info
        .grant_server()
        .unwrap();
    manager.unlocks.unlock("other", &route);
    let grant = manager.bound_forward_for_tests("other", 8080);
    session_on(&mut manager, "other");

    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(
        grant.ended.borrow().is_none(),
        "kept for the session, it goes on"
    );

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_some(), "no longer kept, it ends");
}

// Without a session choice the same switch ends it: the saved choice is off.
#[tokio::test]
async fn a_forward_ends_on_a_switch_without_keep_watching() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    manager.sync_forwards();
    connect(&mut manager, "other");
    let route = manager
        .cluster("other")
        .unwrap()
        .info
        .grant_server()
        .unwrap();
    manager.unlocks.unlock("other", &route);
    let grant = manager.bound_forward_for_tests("other", 8080);
    session(&mut manager, "other", SessionKeepWatching::Off);

    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_some());
}

// Saving off leaves a cluster on for the session running, with its consent: the handle ends no
// grant for a cluster with a choice for the session, and the manager stops nothing.
#[tokio::test]
async fn saving_off_keeps_a_session_choice_and_its_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    session_on(&mut manager, "dev");
    assert!(manager.kept_grants().has_session_choice("dev"));

    save(&mut manager, "dev", false).await;
    assert!(manager.settings.watched_cluster("dev").is_none());
    assert!(
        manager.keep.consents.contains_key("dev"),
        "its consent stays"
    );
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);

    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert!(!manager.kept_grants().has_session_choice("dev"));
    assert!(!manager.keep.consents.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
}
