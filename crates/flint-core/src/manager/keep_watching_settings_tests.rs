//! Keep watching saved from the Settings view (#961): the save is checked as the overview's
//! toggle is, the cap counts the whole save, and nothing of it lets a sign-in command run.

use std::sync::Arc;

use super::tests::{allow, set_manager, sync};
use crate::auth_plugin::tests::FakePlugin;
use crate::keep_watching::{
    KeepWatching, KeepWatchingOn, MAX_WATCHED_CLUSTERS, WatchedCluster, too_many_watched,
};
use crate::manager::{ClusterManager, Internal};
use crate::settings::{Settings, SettingsWrite};

/// Saves `writes` as the Settings view does, and returns the core's answer.
async fn save(
    manager: &mut ClusterManager,
    writes: Vec<SettingsWrite>,
) -> Result<Arc<Settings>, String> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    manager
        .handle_internal(Internal::WriteSettings { writes, reply })
        .await;
    sync(manager);
    answer.await.expect("an answer")
}

/// Turning `id` on, over the definition and server it has now.
fn on(manager: &ClusterManager, id: &str) -> SettingsWrite {
    let slot = manager.cluster(id).unwrap();
    SettingsWrite::KeepWatching {
        context: id.to_owned(),
        on: Some(KeepWatchingOn {
            server: slot.info.grant_server().unwrap(),
            definition: slot.fingerprint.unwrap(),
        }),
    }
}

fn off(id: &str) -> SettingsWrite {
    SettingsWrite::KeepWatching {
        context: id.to_owned(),
        on: None,
    }
}

// covers UP-136: a save turns watching on and off as the toggle does. A cluster whose sign-in
// runs a command is saved on but runs nothing: it waits for its background sign-in toggle.
#[tokio::test]
async fn a_settings_save_turns_keep_watching_on_and_off() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let writes = vec![on(&manager, "dev"), on(&manager, "other")];
    let saved = save(&mut manager, writes).await.unwrap();
    assert!(saved.watched_cluster("dev").is_some());
    assert!(saved.watched_cluster("other").is_some());
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(manager.keep.consents.is_empty(), "no consent is given");
    assert!(
        !manager.keep.feeds.contains_key("dev"),
        "nothing runs for dev"
    );

    let saved = save(&mut manager, vec![off("other")]).await.unwrap();
    assert!(saved.watched_cluster("other").is_none());
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"));
}

// Turning watching off from Settings ends the consent the toggle gave, as the toggle does.
#[tokio::test]
async fn turning_keep_watching_off_in_settings_ends_its_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    assert!(manager.keep.consents.contains_key("dev"));
    save(&mut manager, vec![off("dev")]).await.unwrap();
    assert!(!manager.keep.consents.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
}

// A save asked over another definition or server is refused whole, and writes nothing.
#[tokio::test]
async fn a_settings_save_over_a_changed_definition_is_refused() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let SettingsWrite::KeepWatching {
        context,
        on: Some(mut stale),
    } = on(&manager, "other")
    else {
        unreachable!()
    };
    stale.definition = stale.definition.wrapping_add(1);
    let writes = vec![
        SettingsWrite::DesktopNotifications(true),
        SettingsWrite::KeepWatching {
            context: context.clone(),
            on: Some(stale.clone()),
        },
    ];
    let why = save(&mut manager, writes).await.unwrap_err();
    assert!(why.contains("changed"), "{why}");
    assert!(
        !manager.settings.desktop_notifications,
        "nothing is written"
    );
    assert!(manager.settings.watched_cluster("other").is_none());

    let moved = SettingsWrite::KeepWatching {
        context,
        on: Some(KeepWatchingOn {
            server: "https://elsewhere.example".into(),
            definition: manager.cluster("other").unwrap().fingerprint.unwrap(),
        }),
    };
    assert!(save(&mut manager, vec![moved]).await.is_err());
    assert!(manager.settings.watched_cluster("other").is_none());
}

// covers UP-136: past the cap a save is refused with the toggle's words; turning one off in the
// same save makes room.
#[tokio::test]
async fn a_settings_save_keeps_the_cap() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let full = (0..MAX_WATCHED_CLUSTERS)
        .map(|i| SettingsWrite::KeepWatching {
            context: format!("gone-{i:02}"),
            on: Some(KeepWatchingOn {
                server: format!("https://gone-{i:02}.example"),
                definition: 0,
            }),
        })
        .collect::<Vec<_>>();
    SettingsWrite::write_all(config.path(), &full).unwrap();
    manager.reload_settings().await;
    assert_eq!(
        manager.settings.watched_clusters.len(),
        MAX_WATCHED_CLUSTERS
    );

    let turn_on = on(&manager, "other");
    let why = save(&mut manager, vec![turn_on.clone()]).await.unwrap_err();
    assert_eq!(why, too_many_watched());
    assert!(manager.settings.watched_cluster("other").is_none());

    let saved = save(&mut manager, vec![off("gone-00"), turn_on])
        .await
        .unwrap();
    assert_eq!(saved.watched_clusters.len(), MAX_WATCHED_CLUSTERS);
    assert_eq!(
        saved.watched_cluster("other"),
        Some(&WatchedCluster {
            context: "other".into(),
            server: manager
                .cluster("other")
                .unwrap()
                .info
                .grant_server()
                .unwrap(),
        })
    );
}
