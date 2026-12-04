//! Keeping a cluster set's members watched as one unit (#1067): bound to what the set admitted,
//! checked as a Settings save, all written in one write or none.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::auth_plugin::tests::FakePlugin;
use crate::handle::AdmittedMember;
use crate::keep_watching::{
    KeepWatching, KeepWatchingOn, MAX_WATCHED_CLUSTERS, SetWatchOutcome, too_many_watched,
};
use crate::manager::ClusterManager;
use crate::manager::keep_watching::tests::{manager_on, sync};
use crate::settings::{ClusterPin, SettingsWrite};

/// `third` selected and the set of `dev` (signing in with `plugin`) and `other` (whose
/// credential runs nothing) open, both admitted.
fn open_set(
    plugin: &FakePlugin,
    config_dir: PathBuf,
) -> (ClusterManager, PathBuf, Vec<AdmittedMember>) {
    let more = "- name: other\n  context:\n    cluster: c\n    user: s\n\
                - name: third\n  context:\n    cluster: c\n    user: s\n";
    let (mut manager, path) = manager_on(plugin, config_dir, more);
    manager.active = Some("third".to_owned());
    manager.sync_roles();
    let members = manager
        .admit_running_set(vec![
            ClusterPin::new("dev", "http://127.0.0.1:1"),
            ClusterPin::new("other", "http://127.0.0.1:1"),
        ])
        .expect("both members are admitted");
    (manager, path, members)
}

/// Watch Set for `members`, as the handle asks for it now.
async fn watch(manager: &mut ClusterManager, members: &[AdmittedMember]) -> SetWatchOutcome {
    let revoked = members
        .iter()
        .map(|m| {
            let id = m.context().to_owned();
            let count = manager.kept_grants().revocations(&id);
            (id, count)
        })
        .collect();
    let outcome = manager.watch_set(members, &revoked).await;
    sync(manager);
    outcome
}

/// Saves `count` entries for contexts the kubeconfig no longer has.
async fn saved_elsewhere(manager: &mut ClusterManager, config: &std::path::Path, count: usize) {
    let entries = (0..count)
        .map(|i| SettingsWrite::KeepWatching {
            context: format!("gone-{i:02}"),
            on: Some(KeepWatchingOn {
                server: format!("https://gone-{i:02}.example"),
                definition: 0,
                sign_in: None,
            }),
        })
        .collect::<Vec<_>>();
    SettingsWrite::write_all(config, &entries).unwrap();
    manager.reload_settings().await;
}

fn ids(list: &[(String, String)]) -> Vec<&str> {
    list.iter().map(|(id, _)| id.as_str()).collect()
}

// covers UP-85: every member still as admitted is saved, in one write; one whose sign-in runs a
// command is saved without consent and runs nothing until its own toggle is turned on.
#[tokio::test]
async fn every_member_as_admitted_is_saved_without_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, _, members) = open_set(&plugin, config.path().to_owned());

    let outcome = watch(&mut manager, &members).await;

    assert_eq!(outcome.saved, vec!["dev".to_owned(), "other".to_owned()]);
    assert!(outcome.refused.is_empty() && outcome.not_written.is_none());
    let file = crate::settings::load_settings(config.path()).unwrap();
    assert!(file.watched_cluster("dev").is_some());
    assert!(file.watched_cluster("other").is_some());
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(
        manager.member_consent("dev").is_none(),
        "no consent is given"
    );
}

// covers UP-85: a member whose credentials were edited after the set opened, on the same server,
// is refused: it would be saved at a definition the set never admitted.
#[tokio::test]
async fn a_credential_edit_after_the_set_opened_refuses_that_member() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, path, members) = open_set(&plugin, config.path().to_owned());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("  user: {}\n"));
    std::fs::write(
        &path,
        text.replace("  user: {}\n", "  user:\n    token: other\n"),
    )
    .unwrap();
    manager.reload_kubeconfig().await;
    assert_eq!(
        manager.cluster("other").unwrap().info.server.as_deref(),
        Some("http://127.0.0.1:1"),
        "the same server"
    );

    let outcome = watch(&mut manager, &members).await;

    assert_eq!(ids(&outcome.refused), ["other"]);
    assert!(outcome.refused[0].1.contains("changed"), "{outcome:?}");
    assert_eq!(outcome.saved, vec!["dev".to_owned()]);
    assert!(manager.settings.watched_cluster("other").is_none());
}

// covers UP-85: a member routed through a proxy since the set opened is refused, even though its
// kubeconfig definition is unchanged.
#[tokio::test]
async fn a_reroute_after_the_set_opened_refuses_that_member() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, _, members) = open_set(&plugin, config.path().to_owned());
    let at = manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == "other")
        .unwrap();
    manager.clusters[at].info.proxy_url = Some("http://proxy.example:3128".to_owned());

    let outcome = watch(&mut manager, &members).await;

    assert_eq!(ids(&outcome.refused), ["other"]);
    assert!(outcome.refused[0].1.contains("route"), "{outcome:?}");
    assert!(manager.settings.watched_cluster("other").is_none());
}

// A member turned off or disconnected after Watch Set was asked for is refused: the later
// choice wins.
#[tokio::test]
async fn a_member_turned_off_since_the_request_is_refused() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, _, members) = open_set(&plugin, config.path().to_owned());
    let mut revoked: HashMap<String, u64> = members
        .iter()
        .map(|m| (m.context().to_owned(), 0))
        .collect();
    revoked.remove("dev");
    manager.kept_grants().revoke("other");

    let outcome = manager.watch_set(&members, &revoked).await;

    assert_eq!(ids(&outcome.refused), ["dev", "other"]);
    assert!(outcome.saved.is_empty());
    assert!(manager.settings.watched_clusters.is_empty());
}

// covers UP-85: the cap counts every saved entry, contexts the kubeconfig no longer has
// included, and refuses the whole set rather than part of it.
#[tokio::test]
async fn the_cap_counts_every_saved_entry_and_refuses_the_whole_set() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, _, members) = open_set(&plugin, config.path().to_owned());
    saved_elsewhere(&mut manager, config.path(), MAX_WATCHED_CLUSTERS - 1).await;

    let outcome = watch(&mut manager, &members).await;

    assert_eq!(outcome.not_written, Some(too_many_watched()), "{outcome:?}");
    assert!(outcome.saved.is_empty(), "{outcome:?}");
    assert!(manager.settings.watched_cluster("dev").is_none());
    assert!(manager.settings.watched_cluster("other").is_none());

    // Writes edit the saved table, so forget one entry to leave room for exactly two more.
    let forget = SettingsWrite::KeepWatching {
        context: format!("gone-{:02}", MAX_WATCHED_CLUSTERS - 2),
        on: None,
    };
    SettingsWrite::write_all(config.path(), &[forget]).unwrap();
    manager.reload_settings().await;
    assert_eq!(
        manager.settings.watched_clusters.len(),
        MAX_WATCHED_CLUSTERS - 2
    );

    let outcome = watch(&mut manager, &members).await;
    assert_eq!(
        outcome.saved,
        vec!["dev".to_owned(), "other".to_owned()],
        "{outcome:?}"
    );
    assert!(
        outcome.refused.is_empty() && outcome.not_written.is_none(),
        "{outcome:?}"
    );
    assert!(manager.settings.watched_cluster("dev").is_some());
    assert!(manager.settings.watched_cluster("other").is_some());
}

// covers UP-85: with settings.toml unwritable nothing is saved, and the outcome says why.
#[tokio::test]
async fn unwritable_settings_save_nothing() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let (mut manager, _, members) = open_set(&plugin, config.path().to_owned());
    manager.settings_error = Some("bad line".to_owned());

    let outcome = watch(&mut manager, &members).await;

    let why = outcome.not_written.expect("nothing written");
    assert!(why.contains("settings.toml"), "{why}");
    assert!(outcome.saved.is_empty());
    assert!(manager.settings.watched_clusters.is_empty());
}
