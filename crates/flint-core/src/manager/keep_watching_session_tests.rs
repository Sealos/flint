//! Keep watching for the running session only (#962): a choice held in memory over the saved
//! one, which wins while set, is never written, counts toward the cap, needs the same consent for
//! a sign-in command under the same grant, and does not follow a context pointed elsewhere.

use std::path::Path;

use super::settings_tests::{off, on, save as save_settings};
use super::tests::{allow, land_kept, open_set, set_manager, sync};
use crate::ServerVersion;
use crate::auth_plugin::tests::FakePlugin;
use crate::connection::member::{Member, MemberState, ServerIdentity};
use crate::credential::{CredentialSource, WriteCredential};
use crate::handle::ConnectionState;
use crate::keep_watching::{
    ApprovalOrigin, KeepWatching, KeepWatchingOn, MAX_WATCHED_CLUSTERS, PluginApproval,
    SessionKeepWatching, WatchedCluster, too_many_watched,
};
use crate::manager::ClusterManager;
use crate::port_forward::ForwardState;
use crate::settings::{Settings, SettingsWrite};

/// Turns `id` on for the session, over the definition and route it has now.
fn session_on(manager: &mut ClusterManager, id: &str) {
    let choice = on_choice(manager, id);
    manager.set_session_keep_watching(id.to_owned(), choice);
    sync(manager);
}

/// On for the session, as `id`'s view shows it now.
fn on_choice(manager: &ClusterManager, id: &str) -> SessionKeepWatching {
    let view = &manager.keep_watching_views()[id];
    SessionKeepWatching::On {
        definition: view.definition.expect("a definition"),
        route: view.grant_route.clone().expect("a route"),
    }
}

/// Off for the session, as `id`'s view shows it now.
fn off_choice(manager: &ClusterManager, id: &str) -> SessionKeepWatching {
    SessionKeepWatching::Off {
        route: manager.keep_watching_views()[id].grant_route.clone(),
    }
}

/// Turns `id` off for the session, on the route it has now.
fn session_off(manager: &mut ClusterManager, id: &str) {
    let choice = off_choice(manager, id);
    session(manager, id, choice);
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

/// What the next launch reads: the settings file.
fn on_disk(dir: &Path) -> Settings {
    crate::settings::load_settings(dir).expect("readable settings")
}

// covers UP-139: on for the session wins over a saved off, runs a feed, and is never written.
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
        "the next launch sees only the saved choice"
    );

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"));
    assert_eq!(manager.keep_watching_views()["other"].session, None);
}

// covers UP-139: off for the session wins over a saved on; the saved choice comes back with Use
// saved setting.
#[tokio::test]
async fn off_for_the_session_wins_until_the_saved_choice_is_used_again() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    save(&mut manager, "other", true).await;
    land_kept(&mut manager, "other").await;

    session_off(&mut manager, "other");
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

// covers UP-139: changing the saved choice, from the button or Settings, leaves the session's.
#[tokio::test]
async fn saving_does_not_clear_the_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");

    session_off(&mut manager, "other");
    save(&mut manager, "other", true).await;
    assert!(manager.settings.watched_cluster("other").is_some());
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    let view = &manager.keep_watching_views()["other"];
    assert_eq!((view.session, view.saved), (Some(false), true));

    session_on(&mut manager, "other");
    save(&mut manager, "other", false).await;
    save_settings(&mut manager, vec![off("other")])
        .await
        .unwrap();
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
                sign_in: None,
            }),
        })
        .collect::<Vec<_>>();
    SettingsWrite::write_all(dir, &full).unwrap();
    manager.reload_settings().await;
    assert_eq!(manager.settings.watched_clusters.len(), count);
}

// covers UP-139: clusters on for the session count toward the cap of 32, for the session's own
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
    let writes = vec![on(&manager, "dev")];
    assert_eq!(
        save_settings(&mut manager, writes).await,
        Err(too_many_watched())
    );
}

// covers UP-139: on for the session, a cluster whose sign-in runs a command runs nothing until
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

    approve_dev(&mut manager).await;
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

    session_off(&mut manager, "dev");
    assert!(!manager.keep.consents.contains_key("dev"));
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

// covers UP-139: a context pointed at another route drops the session's choice, which does not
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

// A disconnect leaves a cluster its saved choice keeps watching as it was: the entry, its
// background sign-in consent and its grant stay, and it is still watched.
#[tokio::test]
async fn a_disconnect_keeps_the_saved_choice_and_its_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    sync(&mut manager);
    manager.sync_saved_sign_ins().await;
    assert!(manager.keep.consents.contains_key("dev"));
    assert!(manager.kept_grants().kept_by_saved_choice("dev"));
    let sign_in = on_disk(config.path())
        .watched_cluster("dev")
        .unwrap()
        .sign_in
        .clone();
    assert!(sign_in.is_some(), "its background sign-in is saved");
    let revocations = manager.kept_grants().revocations("dev");

    manager.disconnect_cluster("dev".to_owned()).await;
    sync(&mut manager);
    manager.sync_saved_sign_ins().await;

    assert!(
        manager.disconnects.holds("dev"),
        "its slot waits to be selected"
    );
    let saved = on_disk(config.path());
    let entry = saved.watched_cluster("dev").expect("still saved");
    assert_eq!(
        entry.sign_in, sign_in,
        "its background sign-in is still saved"
    );
    let consent = manager.keep.consents.get("dev").expect("its consent stays");
    assert!(!consent.is_void());
    assert_eq!(manager.kept_grants().revocations("dev"), revocations);
    assert_ne!(manager.keep_status("dev"), KeepWatching::Off);
    let view = &manager.keep_watching_views()["dev"];
    assert!(view.saved);
    assert_eq!(view.refusal, None, "nothing refuses it for the disconnect");
}

// On for the session over a saved on, on its route: a disconnect ends the session's choice, and
// the saved choice goes on with its consent and saved background sign-in.
#[tokio::test]
async fn a_disconnect_ends_on_for_the_session_and_keeps_the_saved_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    sync(&mut manager);
    manager.sync_saved_sign_ins().await;
    session_on(&mut manager, "dev");
    assert!(manager.kept_grants().kept_by_saved_choice("dev"));
    let sign_in = on_disk(config.path())
        .watched_cluster("dev")
        .unwrap()
        .sign_in
        .clone();
    assert!(sign_in.is_some());

    manager.disconnect_cluster("dev".to_owned()).await;
    sync(&mut manager);
    manager.sync_saved_sign_ins().await;

    let view = &manager.keep_watching_views()["dev"];
    assert_eq!(view.session, None, "the session's choice ends");
    assert!(view.saved);
    let consent = manager.keep.consents.get("dev").expect("its consent stays");
    assert!(!consent.is_void());
    let entry = on_disk(config.path())
        .watched_cluster("dev")
        .cloned()
        .unwrap();
    assert_eq!(
        entry.sign_in, sign_in,
        "its background sign-in is still saved"
    );
}

// Off for the session over a saved on stays off after a disconnect, and the saved choice stays.
#[tokio::test]
async fn a_disconnect_keeps_off_for_the_session_and_the_saved_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    save(&mut manager, "other", true).await;
    session_off(&mut manager, "other");
    assert!(!manager.kept_grants().kept_by_saved_choice("other"));

    manager.disconnect_cluster("other".to_owned()).await;
    sync(&mut manager);

    let view = &manager.keep_watching_views()["other"];
    assert_eq!(view.session, Some(false));
    assert!(view.saved);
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

// covers UP-139: a forward survives a switch away from a cluster kept watching for the session,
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
    session_off(&mut manager, "other");

    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_some());
}

// covers UP-139: saving off leaves a cluster on for the session watched, but ends its consent as
// every Off does: its sign-in command runs again only once its background sign-in is turned on.
#[tokio::test]
async fn saving_off_keeps_a_session_choice_but_ends_its_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    session_on(&mut manager, "dev");
    assert!(
        !manager.kept_grants().kept_for_session_only("dev"),
        "saved on too"
    );

    save(&mut manager, "dev", false).await;
    assert!(manager.settings.watched_cluster("dev").is_none());
    assert!(manager.kept_grants().kept_for_session_only("dev"));
    assert!(
        !manager.keep.consents.contains_key("dev"),
        "its consent ends"
    );
    assert!(!manager.keep.feeds.contains_key("dev"), "nothing runs");
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(manager.keep_watching_views()["dev"].session, Some(true));

    approve_dev(&mut manager).await;
    assert!(manager.keep.consents.contains_key("dev"), "turned on again");
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert!(!manager.kept_grants().kept_for_session_only("dev"));
    assert!(!manager.keep.consents.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
}

/// `dev`'s background sign-in toggle clicked for `origin`, over the definition its view shows
/// now: the approval, its offer asked for with the grant's revocations counted then, as the
/// handle asks.
fn dev_approval_for(manager: &mut ClusterManager, origin: ApprovalOrigin) -> PluginApproval {
    let shown = manager.keep_watching_views()["dev"]
        .shown_sign_in
        .expect("a plugin definition");
    let revocations = manager.kept_grants().revocations("dev");
    manager
        .offer_keep_watching_at("dev", shown, (origin, None), revocations)
        .unwrap()
        .approve()
}

/// [`dev_approval_for`] the session's choice.
fn dev_approval(manager: &mut ClusterManager) -> PluginApproval {
    dev_approval_for(manager, ApprovalOrigin::Session)
}

async fn approve_dev(manager: &mut ClusterManager) {
    let approval = dev_approval(manager);
    manager.approve_keep_watching(approval).await;
    sync(manager);
}

// covers UP-139: an Off after the click, before its late approval is handled, wins: the grant
// ended since the offer was asked for, so its consent is never held.
#[tokio::test]
async fn an_off_after_the_click_refuses_its_late_approval() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    session_on(&mut manager, "dev");
    let approval = dev_approval(&mut manager);
    // What the handle does for an Off before queuing it.
    manager.kept_grants().revoke("dev");

    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(!manager.keep.consents.contains_key("dev"), "not held");
    assert!(!manager.keep.feeds.contains_key("dev"), "nothing runs");
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);

    approve_dev(&mut manager).await;
    assert!(
        manager.keep.consents.contains_key("dev"),
        "a new click after it is"
    );
}

// covers UP-139: a Settings save refused whole still applies its Offs to a cluster on for the
// session: its consent ends, and the session's choice keeps it watched without it.
#[tokio::test]
async fn a_refused_settings_save_still_applies_its_offs_under_a_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    session_on(&mut manager, "dev");
    assert!(manager.keep.consents.contains_key("dev"));

    let SettingsWrite::KeepWatching {
        context,
        on: Some(mut stale),
    } = on(&manager, "other")
    else {
        unreachable!()
    };
    stale.definition = stale.definition.wrapping_add(1);
    let writes = vec![
        off("dev"),
        SettingsWrite::KeepWatching {
            context,
            on: Some(stale),
        },
    ];
    let why = save_settings(&mut manager, writes).await.unwrap_err();
    assert!(why.contains("changed"), "{why}");
    assert!(
        manager.settings.watched_cluster("dev").is_some(),
        "not written"
    );
    assert!(
        !manager.keep.consents.contains_key("dev"),
        "its Off applied"
    );
    assert!(!manager.keep.feeds.contains_key("dev"));
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(manager.keep_watching_views()["dev"].session, Some(true));
}

// covers UP-139: a definition changed since a Settings row was turned on refuses the whole save,
// a choice for the session included: nothing is written and the session's choice stays.
#[tokio::test]
async fn a_changed_definition_refuses_the_whole_save_beside_a_session_choice() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    session_on(&mut manager, "other");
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
            context,
            on: Some(stale),
        },
    ];
    let why = save_settings(&mut manager, writes).await.unwrap_err();
    assert!(why.contains("changed"), "{why}");
    assert!(
        manager.settings.desktop_notifications.is_none(),
        "nothing is written"
    );
    assert!(on_disk(config.path()).watched_clusters.is_empty());
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert_eq!(manager.keep_watching_views()["other"].session, Some(true));
}

// covers UP-139: a watch on for the session alone ends at quit: its consent ends, an approval
// answered after the quit began holds nothing, and the next launch, reading only the settings
// file, does not watch it.
#[tokio::test]
async fn a_session_watch_ends_at_quit_and_is_never_saved() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    session_on(&mut manager, "dev");
    approve_dev(&mut manager).await;
    let consent = manager.keep.consents["dev"].clone();
    assert!(!consent.is_void());
    let late = dev_approval(&mut manager);

    manager.kept_grants().quit().await;
    assert!(consent.is_void(), "the quit ends it");
    manager.approve_keep_watching(late).await;
    assert!(
        manager
            .keep
            .consents
            .get("dev")
            .is_none_or(|held| held.is_void()),
        "an approval during the quit holds nothing"
    );
    assert!(on_disk(config.path()).watched_clusters.is_empty());

    let next = set_manager(&plugin, config.path().to_owned(), "other");
    assert_eq!(next.keep_status("dev"), KeepWatching::Off);
    assert_eq!(next.keep_watching_views()["dev"].session, None);
}

// covers UP-139: the exact interleaving of a Settings save Off with a pending overview sign-in:
// the offer is asked for, the Save turning the cluster off is sent (the handle ends the grant),
// the late approval is handled before the queued write, and nothing is held or runs.
#[tokio::test]
async fn a_settings_off_after_the_click_wins_over_its_late_approval() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    save(&mut manager, "dev", true).await;
    let approval = dev_approval_for(&mut manager, ApprovalOrigin::Saved);
    // `CoreHandle::write_settings` for a Save turning `dev` off, before it is queued.
    let forwards = manager.forward_signals();
    manager.kept_grants().saved_off(&forwards, "dev");

    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(!manager.keep.consents.contains_key("dev"), "not held");
    assert!(!manager.keep.grants.live().consents.contains_key("dev"));
    assert!(!manager.keep.feeds.contains_key("dev"), "nothing runs");
    save_settings(&mut manager, vec![off("dev")]).await.unwrap();
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
    assert!(manager.keep.consents.is_empty());
}

// covers UP-139: Use saved setting bringing back a saved on counts toward the cap of 32 over
// what is kept watching now, a cluster on for the session alone included: refused, the
// session's choice stays.
#[tokio::test]
async fn using_the_saved_choice_again_keeps_the_cap() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    fill(&mut manager, config.path(), MAX_WATCHED_CLUSTERS - 1).await;
    save(&mut manager, "dev", true).await;
    assert_eq!(
        manager.settings.watched_clusters.len(),
        MAX_WATCHED_CLUSTERS
    );
    session_off(&mut manager, "dev");
    session_on(&mut manager, "other");
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);

    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_watching_views()["dev"].session, Some(false));
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
    assert_eq!(manager.kept_clusters().len(), MAX_WATCHED_CLUSTERS);

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    assert_eq!(manager.keep_watching_views()["dev"].session, None);
    assert_ne!(manager.keep_status("dev"), KeepWatching::Off);
}

// covers UP-139: with the cap filled, a cluster off for the session can still be saved on, by
// the keep-watching button as by a Settings save: the session's Off masks it, so what is kept
// watching stays at 32. Turning it on for the session counts, and is refused.
#[tokio::test]
async fn a_saved_on_masked_by_a_session_off_does_not_count_toward_the_cap() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    fill(&mut manager, config.path(), MAX_WATCHED_CLUSTERS - 1).await;
    session_on(&mut manager, "other");
    session_off(&mut manager, "dev");
    assert_eq!(manager.kept_clusters().len(), MAX_WATCHED_CLUSTERS);
    assert_eq!(manager.keep_watching_views()["dev"].refusal, None);

    save(&mut manager, "dev", true).await;
    assert!(
        on_disk(config.path()).watched_cluster("dev").is_some(),
        "the button saves it"
    );
    assert_eq!(
        manager.keep_status("dev"),
        KeepWatching::Off,
        "the session's Off wins"
    );
    assert_eq!(manager.kept_clusters().len(), MAX_WATCHED_CLUSTERS);

    save(&mut manager, "dev", false).await;
    assert!(on_disk(config.path()).watched_cluster("dev").is_none());
    let writes = vec![on(&manager, "dev")];
    assert!(
        save_settings(&mut manager, writes).await.is_ok(),
        "Settings agrees"
    );
    assert!(on_disk(config.path()).watched_cluster("dev").is_some());

    session_on(&mut manager, "dev");
    assert_eq!(
        manager.keep_watching_views()["dev"].session,
        Some(false),
        "refused"
    );
    assert_eq!(manager.keep_status("dev"), KeepWatching::Off);
}

// covers UP-139: an approval for the saved choice, while a choice for the session is set, is
// saved with the cluster's entry; one for the session writes nothing.
#[tokio::test]
async fn a_saved_approval_under_a_session_choice_is_saved() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    session_on(&mut manager, "dev");
    let approval = dev_approval_for(&mut manager, ApprovalOrigin::Saved);
    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(manager.keep.consents.contains_key("dev"));
    assert!(
        on_disk(config.path()).watched_cluster("dev").is_some(),
        "saved, not held for the session alone"
    );
    assert!(manager.keep_watching_views()["dev"].saved);

    // For the session it is refused once the session's choice is gone.
    session_off(&mut manager, "dev");
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);
    let approval = dev_approval_for(&mut manager, ApprovalOrigin::Session);
    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(!manager.keep.consents.contains_key("dev"));
}

// covers UP-139: turning the saved choice off while the session keeps a cluster on ends its
// sign-in at once but not its port-forwards, which go on as for a cluster kept watching;
// without a choice for the session they end.
#[tokio::test]
async fn a_saved_off_under_a_session_on_keeps_its_forwards() {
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
    save(&mut manager, "other", true).await;
    session_on(&mut manager, "other");
    let grant = manager.bound_forward_for_tests("other", 8080);
    let revocations = manager.kept_grants().revocations("other");

    let forwards = manager.forward_signals();
    manager.kept_grants().saved_off(&forwards, "other");
    assert_eq!(manager.kept_grants().revocations("other"), revocations + 1);
    save(&mut manager, "other", false).await;
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept for the session");

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    manager.active = Some("other".to_owned());
    manager.sync_roles();
    let grant = manager.bound_forward_for_tests("other", 8081);
    manager.kept_grants().saved_off(&forwards, "other");
    assert!(grant.ended.borrow().is_some(), "no choice for the session");
}

// covers UP-139: a consent is never held for a cluster the session turned off, even for a
// saved on written with it.
#[tokio::test]
async fn no_consent_is_held_for_a_cluster_off_for_the_session() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    session_off(&mut manager, "dev");
    let shown = manager.keep_watching_views()["dev"]
        .shown_sign_in
        .expect("a plugin definition");
    let consent = manager.seal_shown_plugin("dev", shown).unwrap();
    let server = manager.cluster("dev").unwrap().info.grant_server().unwrap();
    let entry = WatchedCluster::new("dev", server);
    let revocations = manager.kept_grants().revocations("dev");
    manager
        .save_watched("dev".into(), entry, Some((consent, revocations)))
        .await;
    sync(&mut manager);
    assert!(manager.settings.watched_cluster("dev").is_some(), "saved");
    assert!(!manager.keep.consents.contains_key("dev"));
    assert!(manager.keep.grants.live().consents.is_empty());
}

// covers UP-139: a consent is used only on the route it was given on: a saved entry written
// again for another route, before a sync voids it, does not carry it over.
#[tokio::test]
async fn a_consent_is_bound_to_the_route_it_was_given_on() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    assert!(manager.member_consent("dev").is_some());
    let at = manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == "dev")
        .unwrap();
    manager.clusters[at].info.proxy_url = Some("http://proxy.example:3128".to_owned());
    let definition = manager.cluster("dev").unwrap().fingerprint;
    manager
        .set_keep_watching("dev".to_owned(), definition)
        .await;
    assert!(manager.keep.consents.contains_key("dev"), "not voided yet");
    assert!(manager.member_consent("dev").is_none(), "another route");
}

/// `dev`'s route with `proxy` set, as `grant_server` gives it.
fn dev_route_with(manager: &mut ClusterManager, proxy: Option<&str>) -> String {
    let at = manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == "dev")
        .unwrap();
    let before = manager.clusters[at].info.proxy_url.clone();
    manager.clusters[at].info.proxy_url = proxy.map(str::to_owned);
    let route = manager.clusters[at].info.grant_server().unwrap();
    manager.clusters[at].info.proxy_url = before;
    route
}

// covers UP-139: a consent given for the session on one route is not used on another: once a
// proxy change points the context at the route its saved entry names, the session's choice drops
// and the saved entry decides, but nothing runs on the session's consent.
#[tokio::test]
async fn a_session_consent_does_not_follow_a_proxy_change_to_the_saved_route() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    session_on(&mut manager, "dev");
    approve_dev(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    let proxy = "http://proxy.example:3128";
    let proxied = dev_route_with(&mut manager, Some(proxy));
    let definition = manager.cluster("dev").unwrap().fingerprint.unwrap();
    let saved = SettingsWrite::KeepWatching {
        context: "dev".into(),
        on: Some(KeepWatchingOn {
            server: proxied,
            definition,
            sign_in: None,
        }),
    };
    SettingsWrite::write_all(config.path(), &[saved]).unwrap();
    manager.reload_settings().await;

    let at = manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == "dev")
        .unwrap();
    manager.clusters[at].info.proxy_url = Some(proxy.to_owned());
    sync(&mut manager);
    assert_eq!(manager.keep_watching_views()["dev"].session, None);
    assert_ne!(manager.keep_status("dev"), KeepWatching::Watching);
    assert!(!manager.keep.feeds.contains_key("dev"), "nothing runs");
    assert!(manager.member_consent("dev").is_none());
}

// covers UP-139: an approval for the saved choice asked from a view that still showed it saved
// on, after the saved Off was handled, writes nothing back.
#[tokio::test]
async fn a_saved_approval_from_a_stale_view_writes_nothing_back() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    save(&mut manager, "dev", true).await;
    session_on(&mut manager, "dev");
    save(&mut manager, "dev", false).await;
    assert!(on_disk(config.path()).watched_cluster("dev").is_none());

    let shown = manager.keep_watching_views()["dev"]
        .shown_sign_in
        .expect("a plugin definition");
    let revocations = manager.kept_grants().revocations("dev");
    let approval = manager
        .offer_keep_watching_at(
            "dev",
            shown,
            (ApprovalOrigin::Saved, Some(true)),
            revocations,
        )
        .unwrap()
        .approve();
    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(
        on_disk(config.path()).watched_cluster("dev").is_none(),
        "the deleted entry is not written back"
    );
    assert!(!manager.keep.consents.contains_key("dev"));
}

/// A saved entry for `gone-extra-{i}`, a context that is not loaded, on (`on`) or removed.
fn extra(i: usize, on: bool) -> SettingsWrite {
    SettingsWrite::KeepWatching {
        context: format!("gone-extra-{i}"),
        on: on.then(|| KeepWatchingOn {
            server: format!("https://gone-extra-{i}.example"),
            definition: 0,
            sign_in: None,
        }),
    }
}

// covers UP-139: the cap of 32 holds for clusters already on too: a reload that saves more
// entries while clusters on for the session alone fill the cap stops those past it. Their
// status is off, a port-forward no longer survives a switch, and no background sign-in consent
// is used, a member's included; the session's choice stays, so they resume once slots free.
#[tokio::test]
async fn the_cap_stops_a_running_feed_past_it_after_a_reload() {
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
    fill(&mut manager, config.path(), MAX_WATCHED_CLUSTERS - 2).await;
    session_on(&mut manager, "dev");
    session_on(&mut manager, "other");
    approve_dev(&mut manager).await;
    assert!(manager.keep.feeds.contains_key("dev"), "31st, it runs");
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert!(manager.member_consent("dev").is_some());

    SettingsWrite::write_all(config.path(), &[extra(0, true), extra(1, true)]).unwrap();
    manager.reload_settings().await;
    sync(&mut manager);
    assert_eq!(
        manager.settings.watched_clusters.len(),
        MAX_WATCHED_CLUSTERS
    );
    assert!(
        !manager.keep.feeds.contains_key("dev"),
        "past the cap, it stops"
    );
    for id in ["dev", "other"] {
        assert_eq!(manager.keep_status(id), KeepWatching::Off, "{id}");
        assert!(!manager.kept_by_choice(id), "{id}");
        assert_eq!(
            manager.keep_watching_views()[id].session,
            Some(true),
            "{id}"
        );
    }
    assert!(
        manager.member_consent("dev").is_none(),
        "no background consent past the cap"
    );
    let forwards = manager.forward_signals();
    manager.kept_grants().saved_off(&forwards, "other");
    assert!(
        grant.ended.borrow().is_some(),
        "past the cap a saved off ends its forward"
    );
    let grant = manager.bound_forward_for_tests("other", 8081);
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(
        grant.ended.borrow().is_some(),
        "past the cap a forward ends on a switch"
    );

    SettingsWrite::write_all(config.path(), &[extra(0, false), extra(1, false)]).unwrap();
    manager.reload_settings().await;
    sync(&mut manager);
    assert_eq!(
        manager.keep_status("dev"),
        KeepWatching::Watching,
        "resumes"
    );
    assert!(manager.member_consent("dev").is_some());
    assert!(manager.kept_by_choice("other"));
}

// covers UP-139: turning the saved choice off for a cluster whose sign-in runs a command, still
// on for the session, ends its background sign-in but not a port-forward on its own valid
// connection: it ends only on a switch away.
#[tokio::test]
async fn a_saved_off_keeps_a_session_clusters_foreground_forward() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    manager.sync_forwards();
    connect(&mut manager, "dev");
    let route = manager.cluster("dev").unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock("dev", &route);
    save(&mut manager, "dev", true).await;
    session_on(&mut manager, "dev");
    let approval = dev_approval_for(&mut manager, ApprovalOrigin::Saved);
    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    let grant = manager.bound_forward_for_tests("dev", 8080);
    manager.sync_forwards();

    let forwards = manager.forward_signals();
    manager.kept_grants().saved_off(&forwards, "dev");
    save(&mut manager, "dev", false).await;
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "its own connection goes on");

    manager.active = Some("other".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_some(), "a switch away ends it");
}

/// Where `id`'s slot is.
fn slot_of(manager: &ClusterManager, id: &str) -> usize {
    manager
        .clusters
        .iter()
        .position(|slot| slot.info.name == id)
        .unwrap()
}

// A choice for the session sent before a proxy change and handled after it was asked on another
// route: On and Off are both refused, and neither is set for the route seen when they run.
#[tokio::test]
async fn a_session_choice_sent_before_a_proxy_change_is_refused() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    let at = slot_of(&manager, "other");
    let proxy = "http://proxy.example:3128";

    let queued = on_choice(&manager, "other");
    manager.clusters[at].info.proxy_url = Some(proxy.to_owned());
    session(&mut manager, "other", queued);
    assert_eq!(manager.keep_watching_views()["other"].session, None);
    assert_eq!(manager.keep_status("other"), KeepWatching::Off);
    assert!(!manager.keep.feeds.contains_key("other"), "nothing runs");

    session_on(&mut manager, "other");
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
    assert_eq!(
        manager.keep_watching_views()["other"].route,
        manager.keep_watching_views()["other"].grant_route,
        "asked again, it is on for the route it has now"
    );

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    manager.clusters[at].info.proxy_url = None;
    save(&mut manager, "other", true).await;
    let queued = off_choice(&manager, "other");
    manager.clusters[at].info.proxy_url = Some(proxy.to_owned());
    session(&mut manager, "other", queued);
    assert_eq!(
        manager.keep_watching_views()["other"].session,
        None,
        "no Off is set for a route it was not asked on"
    );
    assert!(!manager.keep.consents.contains_key("other"));
    assert!(!manager.keep.offers.contains_key("other"));
}

// A saved Off sent while a choice for the session is still queued leaves the port-forwards to
// it: an On handled then keeps them as for a cluster kept watching, and one refused ends them.
#[tokio::test]
async fn a_saved_off_after_a_queued_session_on_keeps_its_forwards() {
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
    save(&mut manager, "other", true).await;
    let grant = manager.bound_forward_for_tests("other", 8080);
    let forwards = manager.forward_signals();

    // What the handle does: the session's On is sent, then the saved Off, before either is
    // handled.
    let queued = on_choice(&manager, "other");
    manager.kept_grants().session_sent("other");
    manager.kept_grants().saved_off(&forwards, "other");
    assert!(
        grant.ended.borrow().is_none(),
        "decided once the On is handled"
    );
    session(&mut manager, "other", queued);
    save(&mut manager, "other", false).await;
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept for the session");

    session(&mut manager, "other", SessionKeepWatching::UseSaved);
    manager.active = Some("other".to_owned());
    manager.sync_roles();
    save(&mut manager, "other", true).await;
    let grant = manager.bound_forward_for_tests("other", 8081);
    let SessionKeepWatching::On { definition, route } = on_choice(&manager, "other") else {
        unreachable!()
    };
    let stale = SessionKeepWatching::On {
        definition: definition.wrapping_add(1),
        route,
    };
    manager.kept_grants().session_sent("other");
    manager.kept_grants().saved_off(&forwards, "other");
    assert!(grant.ended.borrow().is_none());
    session(&mut manager, "other", stale);
    assert_eq!(manager.keep_watching_views()["other"].session, None);
    assert!(grant.ended.borrow().is_some(), "refused, it keeps nothing");
}

// covers UP-139: past the cap after a settings reload, an unselected set member whose sign-in
// runs a command joins signed out: its keep-watching consent is not used.
#[tokio::test]
async fn a_set_member_past_the_cap_after_a_reload_uses_no_consent() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    fill(&mut manager, config.path(), MAX_WATCHED_CLUSTERS - 1).await;
    session_on(&mut manager, "dev");
    approve_dev(&mut manager).await;
    assert!(
        manager.member_consent("dev").is_some(),
        "32nd, it has a slot"
    );

    SettingsWrite::write_all(config.path(), &[extra(0, true)]).unwrap();
    manager.reload_settings().await;
    sync(&mut manager);
    assert!(manager.member_consent("dev").is_none());

    open_set(&mut manager);
    assert!(matches!(
        manager.members["dev"].state(),
        MemberState::SignInNeeded { .. }
    ));
    let slot = manager.cluster("dev").unwrap();
    assert!(slot.connect_task.is_none(), "no connection is made");
    assert!(!slot.access.unattended(), "none under the consent");
}

// covers UP-139: on for the session, a cluster whose kubeconfig file becomes unreadable keeps
// its choice and shows paused for the session, as the sidebar badge says.
#[tokio::test]
async fn an_unreadable_file_pauses_a_session_watch() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    session_on(&mut manager, "other");
    let path = manager.kubeconfig_paths[0].clone();
    let original = std::fs::read_to_string(&path).unwrap();

    std::fs::write(&path, "not: [valid").unwrap();
    manager.reload_kubeconfig().await;
    sync(&mut manager);
    let view = &manager.keep_watching_views()["other"];
    assert_eq!(
        (view.status, view.session),
        (KeepWatching::Paused, Some(true))
    );

    std::fs::write(&path, original).unwrap();
    manager.reload_kubeconfig().await;
    sync(&mut manager);
    assert_eq!(manager.keep_watching_views()["other"].session, Some(true));
}

// A saved Off from a Settings save, on a queue of its own, may be handled before a choice for
// the session sent earlier: a kept forward waits for that choice instead of ending with the
// saved Off, and goes on when it keeps the cluster watching.
#[tokio::test]
async fn a_saved_off_handled_before_a_queued_session_on_keeps_its_forwards() {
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
    save(&mut manager, "other", true).await;
    let grant = manager.bound_forward_for_tests("other", 8080);
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept by the saved choice");

    let queued = on_choice(&manager, "other");
    let forwards = manager.forward_signals();
    manager.kept_grants().session_sent("other");
    manager.kept_grants().saved_off(&forwards, "other");
    save_settings(&mut manager, vec![off("other")])
        .await
        .unwrap();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "the queued choice decides");

    session(&mut manager, "other", queued);
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept for the session");
    assert_eq!(manager.keep_status("other"), KeepWatching::Watching);
}

// covers UP-139: a background sign-in offer ends once the route keep watching applies to
// changes. Use Saved Setting over a saved entry that a settings reload moved to another route
// refuses the late approval: no consent is held, and the saved entry is not written back.
#[tokio::test]
async fn a_late_approval_after_the_saved_route_moved_is_refused() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    save(&mut manager, "dev", true).await;
    session_on(&mut manager, "dev");
    let approval = dev_approval_for(&mut manager, ApprovalOrigin::Saved);

    let proxied = dev_route_with(&mut manager, Some("http://proxy.example:3128"));
    let definition = manager.cluster("dev").unwrap().fingerprint.unwrap();
    let moved = SettingsWrite::KeepWatching {
        context: "dev".into(),
        on: Some(KeepWatchingOn {
            server: proxied.clone(),
            definition,
            sign_in: None,
        }),
    };
    SettingsWrite::write_all(config.path(), &[moved]).unwrap();
    manager.reload_settings().await;
    sync(&mut manager);
    session(&mut manager, "dev", SessionKeepWatching::UseSaved);

    manager.approve_keep_watching(approval).await;
    sync(&mut manager);
    assert!(!manager.keep.consents.contains_key("dev"), "not held");
    assert!(manager.keep.grants.live().consents.is_empty());
    assert_eq!(
        on_disk(config.path())
            .watched_cluster("dev")
            .map(|entry| entry.server.clone()),
        Some(proxied),
        "the moved entry is not written back"
    );
}

/// `other` selected and connected, saved on, with a port-forward bound: the forward's grant.
async fn forwarded_other(manager: &mut ClusterManager) -> crate::port_forward::ForwardGrant {
    manager.sync_forwards();
    connect(manager, "other");
    let route = manager
        .cluster("other")
        .unwrap()
        .info
        .grant_server()
        .unwrap();
    manager.unlocks.unlock("other", &route);
    save(manager, "other", true).await;
    manager.bound_forward_for_tests("other", 8080)
}

// covers UP-70: a forward whose cluster Flint itself stops watching fails, saying why; one whose
// keep watching a person turned off is stopped, also when its connection goes right after.
#[tokio::test]
async fn a_forward_fails_when_flint_stops_watching_and_stops_when_a_person_does() {
    for person in [false, true] {
        let plugin = FakePlugin::new("exit 1\n");
        let config = tempfile::tempdir().unwrap();
        let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
        let grant = forwarded_other(&mut manager).await;
        manager.sync_forwards();
        assert!(grant.ended.borrow().is_none(), "watched, it goes on");
        if person {
            manager.keep.turned_off.insert("other".to_owned());
        } else {
            manager.keep.voided.insert("other".to_owned());
        }
        manager.sync_forwards();
        let ended = grant.ended.borrow().clone();
        match ended.expect("no longer watched, it ends") {
            ForwardState::Stopped => assert!(person, "Flint ended it: it says why"),
            ForwardState::Failed(why) => {
                assert!(!person, "asked for: {why}");
                assert_eq!(
                    why.to_string(),
                    "Flint stopped watching other in the background: keep watching must be \
                     confirmed again"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    // A disconnect ends it at once; the connection it takes away is not a failure of its own.
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let grant = forwarded_other(&mut manager).await;
    let slot = manager.cluster("other").unwrap();
    let connection = slot.write_credential.as_ref().unwrap().id();
    manager.forward_signals().end_cluster("other");
    // A last request of it answered 401, before the forward has heard of the disconnect.
    manager.forward_signals().end_connection(&connection);
    assert_eq!(*grant.ended.borrow(), Some(ForwardState::Stopped));
    manager.unlocks.lock("other");
    manager.sync_forwards();
    assert_eq!(*grant.ended.borrow(), Some(ForwardState::Stopped));
}

// covers UP-70: a forward started in a set and kept after it was left is a kept cluster's: once
// Flint stops watching that cluster, it fails, saying why, and is not taken for one the set's
// end stopped.
#[tokio::test]
async fn a_forward_that_outlived_its_set_fails_when_flint_stops_watching() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let _connected = forwarded_other(&mut manager).await;
    let server = manager.cluster("other").unwrap().info.server.clone();
    let (member, _) = Member::join(ServerIdentity::new(server.unwrap()), None, None);
    manager.members.insert("other".to_owned(), member);
    let grant = manager.bound_forward_for_tests("other", 8081);
    manager.sync_forwards();

    manager.members.remove("other");
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "watched, it goes on");

    manager.keep.voided.insert("other".to_owned());
    manager.sync_forwards();
    let ended = grant.ended.borrow().clone();
    assert!(
        matches!(&ended, Some(ForwardState::Failed(why)) if why.to_string().contains("stopped watching")),
        "{ended:?}"
    );
}

// A saved Off is decided by the choices for the session sent before it alone: a refused On
// sent before it ends the forward, though a valid On sent after it is still queued.
#[tokio::test]
async fn a_saved_off_is_decided_by_the_choices_sent_before_it() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let grant = forwarded_other(&mut manager).await;
    let forwards = manager.forward_signals();
    let SessionKeepWatching::On { definition, route } = on_choice(&manager, "other") else {
        unreachable!()
    };
    let stale = SessionKeepWatching::On {
        definition: definition.wrapping_add(1),
        route: route.clone(),
    };
    let valid = SessionKeepWatching::On { definition, route };

    manager.kept_grants().session_sent("other");
    manager.kept_grants().saved_off(&forwards, "other");
    manager.kept_grants().session_sent("other");
    assert!(grant.ended.borrow().is_none());
    session(&mut manager, "other", stale);
    assert!(
        grant.ended.borrow().is_some(),
        "no choice sent before the Off kept it watching"
    );
    session(&mut manager, "other", valid);
    assert_eq!(manager.keep_watching_views()["other"].session, Some(true));
}

// A forward waiting for a choice for the session queued before a saved Off is not ended by a
// switch away meanwhile, with the Off from a Settings save handled first: the choice decides.
#[tokio::test]
async fn a_switch_before_a_queued_session_on_leaves_the_forward_to_it() {
    let plugin = FakePlugin::new("exit 1\n");
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let grant = forwarded_other(&mut manager).await;
    let forwards = manager.forward_signals();
    let queued = on_choice(&manager, "other");

    manager.kept_grants().session_sent("other");
    manager.kept_grants().saved_off(&forwards, "other");
    save_settings(&mut manager, vec![off("other")])
        .await
        .unwrap();
    manager.active = Some("dev".to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "the queued choice decides");

    session(&mut manager, "other", queued);
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept for the session");
}
