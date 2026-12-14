//! Leaving a kept cluster hands its slot's feed to keep watching (#1261): no second connection,
//! no second sign-in, and its values never blank.

use super::super::ClusterManager;
use super::tests::{allow, land, land_kept, select_and_land, set_manager, sync, token_plugin};
use crate::handle::ConnectionState;
use crate::keep_watching::KeepWatching;

/// Turns on keep watching for `id`, as the toggle would.
async fn keep(manager: &mut ClusterManager, id: &str) {
    let definition = manager.keep_watching_views()[id].definition;
    manager.set_keep_watching(id.to_owned(), definition).await;
    sync(manager);
    assert_eq!(manager.keep_status(id), KeepWatching::Watching);
}

// A cluster selected first and kept watching later reads through its slot's feed. Leaving it
// keeps that same feed running for keep watching: no kept connection is made, and its board
// entry stays. Coming back reads the same feed again.
#[tokio::test]
async fn leaving_a_kept_cluster_hands_its_slot_feed_to_keep_watching() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    select_and_land(&mut manager, "other").await;
    let attempt = manager.cluster("other").unwrap().attempt;
    assert!(manager.cluster("other").unwrap().telemetry.is_some());
    keep(&mut manager, "other").await;
    assert!(
        !manager.keep.has_feed("other"),
        "the selected slot's feed serves it"
    );

    manager.activate("dev".to_owned());
    sync(&mut manager);

    let slot = manager.cluster("other").unwrap();
    assert_eq!(slot.attempt, attempt, "no new connection");
    assert!(
        slot.telemetry
            .as_ref()
            .is_some_and(|feed| feed.attempt == attempt),
        "the same feed goes on"
    );
    assert!(!manager.keep.has_feed("other"), "no second connection");
    assert!(
        manager.telemetry.get("other").is_some_and(|t| !t.stopped),
        "its values stay on the board"
    );
    assert!(!manager.keep_watching_views()["other"].waiting_turn);

    manager.activate("other".to_owned());
    sync(&mut manager);
    let slot = manager.cluster("other").unwrap();
    assert_eq!(slot.attempt, attempt, "selecting it again connects nothing");
    assert!(matches!(slot.state, ConnectionState::Connected(_)));
    assert!(slot.telemetry.is_some());
}

// A cluster no longer kept watching lets its slot's feed go once it is left, as before.
#[tokio::test]
async fn a_slot_feed_serves_keep_watching_only_while_kept() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    select_and_land(&mut manager, "other").await;
    keep(&mut manager, "other").await;
    manager.activate("dev".to_owned());
    sync(&mut manager);
    assert!(manager.cluster("other").unwrap().telemetry.is_some());

    manager.set_keep_watching("other".to_owned(), None).await;
    sync(&mut manager);

    assert_ne!(manager.keep_status("other"), KeepWatching::Watching);
    assert!(manager.cluster("other").unwrap().telemetry.is_none());
    assert!(manager.telemetry.get("other").is_none());
}

// A slot whose credential runs a program is not read in the background without consent of its
// own: leaving it stops its feed and the kept feed connects under the cluster's consent. Its
// last values stay on the board meanwhile, said to be last values, until the kept feed lists
// its own; the slot runs nothing in the background.
#[tokio::test]
async fn a_plugin_cluster_keeps_its_last_values_until_the_kept_feed_lists() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    allow(&mut manager).await;
    sync(&mut manager);
    assert!(!manager.keep.has_feed("dev"), "the selected slot reads it");
    let slot_attempt = manager.cluster("dev").unwrap().attempt;
    // As a feed's first pass would: something to show as last values.
    manager.telemetry.mark_read_for_tests("dev");

    manager.activate("other".to_owned());
    sync(&mut manager);

    let slot = manager.cluster("dev").unwrap();
    assert!(
        slot.telemetry.is_none(),
        "the slot is not read in the background"
    );
    assert!(
        !slot
            .access
            .grant(crate::credential::CredentialSource::Plugin)
            .allowed(),
        "its plugin runs nothing in the background"
    );
    assert_eq!(slot.attempt, slot_attempt);
    assert!(manager.keep.has_feed("dev"), "keep watching connects");
    let held = manager.telemetry.get("dev").expect("its last values stay");
    assert!(held.stopped);
    assert!(
        matches!(
            &held.snapshot.availability,
            crate::telemetry::Availability::CannotBeChecked(Some(failure))
                if failure.detail.as_str().contains("connecting in the background")
        ),
        "{:?}",
        held.snapshot.availability
    );

    land_kept(&mut manager, "dev").await;
    sync(&mut manager);
    let live = manager.telemetry.get("dev").expect("the kept feed's entry");
    assert!(!live.stopped, "the kept feed's entry replaced the held one");
}

// The held values go once keep watching no longer waits for its own feed.
#[tokio::test]
async fn held_values_go_when_keep_watching_ends() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    allow(&mut manager).await;
    sync(&mut manager);
    manager.telemetry.mark_read_for_tests("dev");
    manager.activate("other".to_owned());
    sync(&mut manager);
    assert!(manager.telemetry.get("dev").is_some());

    manager.set_keep_watching("dev".to_owned(), None).await;
    sync(&mut manager);

    assert!(manager.telemetry.get("dev").is_none());
}

// Selecting a kept cluster whose kept feed is up says so in its view, so the front end shows it
// watched while the slot connects for writes, and not "Connecting…".
#[tokio::test]
async fn a_handed_over_feed_is_up_while_the_slot_connects() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    assert!(!manager.keep_watching_views()["other"].feed_up);
    land_kept(&mut manager, "other").await;
    assert!(manager.keep_watching_views()["other"].feed_up);

    manager.activate("other".to_owned());
    sync(&mut manager);

    assert!(matches!(
        manager.cluster("other").unwrap().state,
        ConnectionState::Connecting
    ));
    assert!(manager.kept_feed_handed_over("other"));
    assert!(manager.keep_watching_views()["other"].feed_up);
    land(&mut manager, "other").await;
    sync(&mut manager);
    assert!(manager.keep_watching_views()["other"].feed_up);
}
