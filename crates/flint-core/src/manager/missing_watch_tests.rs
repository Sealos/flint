//! A watched cluster whose context leaves kubeconfig (#1397): its saved watch stays, nothing reads
//! or connects it, and it goes on once it is back.

use std::path::{Path, PathBuf};

use super::tests::{allow, manager_on, sync, watched_other};
use super::*;
use crate::auth_plugin::tests::FakePlugin;

const OTHER: &str = "- name: other\n  context:\n    cluster: c\n    user: s\n";

/// `dev`, signing in with `plugin`, and `other`, which runs nothing: both watched and neither
/// selected. Returns their kubeconfig file too.
async fn both_watched(plugin: &FakePlugin, config: &Path) -> (ClusterManager, PathBuf) {
    let (mut manager, path) = manager_on(plugin, config.to_owned(), OTHER);
    allow(&mut manager).await;
    watched_other(&mut manager).await;
    (manager, path)
}

async fn rewrite(manager: &mut ClusterManager, path: &Path, yaml: &str) {
    std::fs::write(path, yaml).unwrap();
    manager.reload_kubeconfig().await;
    sync(manager);
}

const NONE: &str = "apiVersion: v1\nkind: Config\nclusters: []\nusers: []\ncontexts: []\n";

// covers UP-06, UP-123
#[tokio::test]
async fn a_watched_context_that_leaves_and_returns() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, path) = both_watched(&plugin, config.path()).await;
    let yaml = std::fs::read_to_string(&path).unwrap();

    rewrite(&mut manager, &path, NONE).await;
    for id in ["dev", "other"] {
        assert!(
            manager.settings.watched_cluster(id).is_some(),
            "still saved"
        );
        assert!(manager.cluster(id).is_none());
        assert!(!manager.keep_watching(id), "nothing may read it");
        assert!(!manager.keep.feeds.contains_key(id));
        assert!(manager.telemetry.get(id).is_none());
    }
    let starts = plugin.starts().len();

    rewrite(&mut manager, &path, &yaml).await;
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    // The consent ended with the context: its sign-in command waits to be allowed again.
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(!manager.keep.feeds.contains_key("dev"));
    assert_eq!(plugin.starts().len(), starts, "no sign-in ran");
}

// covers UP-06, UP-123: Stop Watching on a cluster that is not listed forgets its saved watch, so
// it does not start when the context returns.
#[tokio::test]
async fn stopping_a_missing_watch_forgets_it() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, path) = both_watched(&plugin, config.path()).await;
    let yaml = std::fs::read_to_string(&path).unwrap();
    rewrite(&mut manager, &path, NONE).await;

    manager.set_keep_watching("other".to_owned(), None).await;
    sync(&mut manager);
    assert!(manager.settings.watched_cluster("other").is_none());
    assert!(manager.settings.watched_cluster("dev").is_some());

    rewrite(&mut manager, &path, &yaml).await;
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"));
}

// covers UP-06: the selected cluster leaving is told as that, not as an error the next command
// clears.
#[tokio::test]
async fn the_selected_cluster_leaving_is_its_own_event() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, path) = manager_on(&plugin, config.path().to_owned(), OTHER);
    manager.active = Some("other".to_owned());
    let (events, seen) = crate::events::channel();
    manager.events = events;
    rewrite(&mut manager, &path, NONE).await;
    drop(manager);
    let mut removed = Vec::new();
    while let Ok(event) = seen.recv().await {
        match event {
            Event::ActiveRemoved(cluster) => removed.push(cluster),
            Event::Error(why) => panic!("{why}"),
            _ => {}
        }
    }
    assert_eq!(removed, ["other"]);
}
