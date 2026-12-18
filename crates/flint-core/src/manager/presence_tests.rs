//! Each cluster's one state, written to the cluster store (`presence.rs`), and the slot feed
//! handed to keep watching (`telemetry.rs`): the acceptance tests of #1261, on the fake plugin
//! and clients that contact nothing until used.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::ClusterManager;
use super::KeptConnectError;
use super::tests::{
    allow, land, land_dev, land_kept, open_set, select_and_land, set_manager, sync, token_plugin,
    watched_other,
};
use crate::cluster;
use crate::cluster_status::{FeedSource, Presence};
use crate::handle::ConnectionState;
use crate::keep_watching::KeepWatching;
use crate::telemetry::SideNeed;

/// Turns on keep watching for `id`, as the toggle would.
async fn keep(manager: &mut ClusterManager, id: &str) {
    let definition = manager.keep_watching_views()[id].definition;
    manager.set_keep_watching(id.to_owned(), definition).await;
    sync(manager);
    assert_eq!(manager.keep_status(id), KeepWatching::Watching);
}

/// `id`'s state as the store holds it after the loop's syncs.
fn presence(manager: &mut ClusterManager, id: &str) -> Presence {
    sync(manager);
    manager.publish_cluster_status();
    manager.statuses.get(id).expect("a slot").presence
}

const SLOT: Presence = Presence::Watching {
    source: FeedSource::Slot,
};
const KEPT: Presence = Presence::Watching {
    source: FeedSource::Kept,
};

// Defect 1: a kept cluster whose background connection failed is unreachable, with why and when
// it is tried again, everywhere: never "watching" in one place and failing in another. Its feed
// coming up makes it watching again.
#[tokio::test]
async fn a_failed_kept_connection_is_unreachable_until_its_feed_is_up() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    let attempt = manager.keep.feeds["other"].attempt;
    manager.kept_connected(
        "other",
        attempt,
        Err(KeptConnectError {
            sign_in: false,
            reason: cluster::SafeErrorText::fixed("connection refused"),
        }),
    );
    let Presence::Unreachable { reason, retry_at } = presence(&mut manager, "other") else {
        panic!("not unreachable");
    };
    assert_eq!(reason.as_str(), "connection refused");
    assert!(retry_at.is_some_and(|at| at > Instant::now()));
    assert!(!Presence::Unreachable { reason, retry_at }.watching());

    manager.keep.retry_at.remove("other");
    sync(&mut manager);
    land_kept(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), KEPT);
}

// Defect 1: one still waiting for its first turn to connect waits, and is not called watching.
#[tokio::test]
async fn a_kept_connection_waiting_its_turn_is_waiting() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    let all = u32::try_from(super::CONCURRENT_CONNECTS).unwrap();
    let _ahead = Arc::clone(&manager.keep.connects)
        .acquire_many_owned(all)
        .await
        .unwrap();
    keep(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), Presence::WaitingTurn);
    assert!(!Presence::WaitingTurn.watching());
}

// Defect 2: the selected cluster has one state whether or not it is kept: watching, read by its
// slot's feed. Left without keep watching, its connection stays for the sessions it carries, and
// it is not watched.
#[tokio::test]
async fn the_selected_cluster_is_watching_kept_or_not() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    assert_eq!(presence(&mut manager, "other"), Presence::NotWatched);
    select_and_land(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), SLOT);

    manager.activate("dev".to_owned());
    assert_eq!(presence(&mut manager, "other"), Presence::Idle);
}

// Defect 3: a cluster selected first and kept watching later reads through its slot's feed.
// Leaving it keeps that same feed running for keep watching: no kept connection is made, its
// values stay, and it stays watching. Coming back reads the same feed again.
#[tokio::test]
async fn leaving_a_kept_cluster_hands_its_slot_feed_to_keep_watching() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    select_and_land(&mut manager, "other").await;
    let attempt = manager.cluster("other").unwrap().attempt;
    keep(&mut manager, "other").await;
    assert!(!manager.keep.has_feed("other"), "the slot's feed serves it");

    manager.activate("dev".to_owned());
    assert_eq!(presence(&mut manager, "other"), SLOT);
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
        manager
            .telemetry
            .get("other")
            .is_some_and(|t| !t.stopped && !t.carried),
        "its values stay live"
    );

    manager.activate("other".to_owned());
    assert_eq!(presence(&mut manager, "other"), SLOT);
    let slot = manager.cluster("other").unwrap();
    assert_eq!(slot.attempt, attempt, "selecting it again connects nothing");
    assert!(matches!(slot.state, ConnectionState::Connected(_)));
}

// Defect 3: turning keep watching off stops that slot feed at once, before the settings write.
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

    assert!(manager.cluster("other").unwrap().telemetry.is_none());
    assert_eq!(presence(&mut manager, "other"), Presence::Idle);
    assert!(manager.telemetry.get("other").is_none(), "nothing carried");
}

// Defect 3: a slot whose credential runs a program is not read in the background without
// consent of its own, so leaving it stops its feed and the kept feed connects under the
// cluster's consent; the slot runs nothing. Its last values are carried, unchanged, until the
// kept feed reads: the card never blanks.
#[tokio::test]
async fn a_plugin_cluster_carries_its_values_until_the_kept_feed_reads() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    allow(&mut manager).await;
    sync(&mut manager);
    assert!(!manager.keep.has_feed("dev"), "the selected slot reads it");
    // As a feed's first pass would: something to carry.
    manager.telemetry.mark_read_for_tests("dev");
    let read = manager
        .telemetry
        .get("dev")
        .unwrap()
        .snapshot
        .availability
        .clone();

    manager.activate("other".to_owned());
    // No feed reads it until its kept connection is up: never called watching meanwhile.
    let handing = presence(&mut manager, "dev");
    assert!(
        matches!(handing, Presence::WaitingTurn | Presence::Connecting { .. }),
        "{handing:?}"
    );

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
    assert!(manager.keep.has_feed("dev"), "keep watching connects");
    let carried = manager
        .telemetry
        .get("dev")
        .expect("its values are carried");
    assert!(carried.carried && !carried.stopped);
    assert_eq!(carried.snapshot.availability, read, "the values as read");
    assert!(
        matches!(
            carried.discovery,
            crate::telemetry::FeedDiscovery::Kept(coverage)
                if coverage == crate::telemetry::KeptCoverage::NONE
        ),
        "vouching for no kind, so nothing raises or clears on them"
    );

    land_kept(&mut manager, "dev").await;
    assert_eq!(presence(&mut manager, "dev"), KEPT);
    sync(&mut manager);
    assert!(
        manager.telemetry.get("dev").unwrap().carried,
        "until the kept feed reads"
    );
    manager.telemetry.mark_read_for_tests("dev");
    assert!(!manager.telemetry.get("dev").unwrap().carried);
}

// Defect 3: carried values go once the cluster is no longer followed, or its new feed can't take
// over: readers then see it unread, and an outage alerts as it would without them.
#[tokio::test]
async fn carried_values_go_when_keep_watching_ends() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    allow(&mut manager).await;
    sync(&mut manager);
    manager.telemetry.mark_read_for_tests("dev");
    manager.activate("other".to_owned());
    presence(&mut manager, "dev");
    assert!(manager.telemetry.get("dev").is_some());

    manager.set_keep_watching("dev".to_owned(), None).await;
    presence(&mut manager, "dev");

    assert!(manager.telemetry.get("dev").is_none());
}

#[tokio::test]
async fn carried_values_go_when_the_kept_connection_fails() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    allow(&mut manager).await;
    sync(&mut manager);
    manager.telemetry.mark_read_for_tests("dev");
    manager.activate("other".to_owned());
    presence(&mut manager, "dev");
    assert!(manager.telemetry.get("dev").is_some_and(|t| t.carried));

    let attempt = manager.keep.feeds["dev"].attempt;
    manager.kept_connected(
        "dev",
        attempt,
        Err(KeptConnectError {
            sign_in: false,
            reason: cluster::SafeErrorText::fixed("connection refused"),
        }),
    );
    // Unreachable, or a sign-in needed: no feed takes over, either way.
    let failed = presence(&mut manager, "dev");
    assert!(
        matches!(
            failed,
            Presence::Unreachable { .. } | Presence::NeedsSignIn { .. }
        ),
        "{failed:?}"
    );
    assert!(manager.telemetry.get("dev").is_none());
}

// Defect 4: selecting a kept cluster whose kept feed is up is watching from that feed while the
// slot connects for writes, never "connecting".
#[tokio::test]
async fn a_handed_over_feed_is_watching_while_the_slot_connects() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    land_kept(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), KEPT);

    manager.activate("other".to_owned());
    assert!(matches!(
        manager.cluster("other").unwrap().state,
        ConnectionState::Connecting
    ));
    assert_eq!(presence(&mut manager, "other"), KEPT);
    land(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), KEPT);

    // Without a kept feed up, it is connecting.
    manager.activate("dev".to_owned());
    sync(&mut manager);
    assert!(matches!(
        presence(&mut manager, "dev"),
        Presence::Connecting { .. }
    ));
}

// Defect 5: a cluster read for keep watching has its Warning events and claims read whatever
// view shows, and only while it is.
#[tokio::test]
async fn a_watched_kept_cluster_keeps_its_counts_read() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    let wanted = |manager: &ClusterManager| {
        manager
            .telemetry
            .side_demand("other")
            .borrow()
            .wants(SideNeed::EventsAndClaims)
    };
    keep(&mut manager, "other").await;
    land_kept(&mut manager, "other").await;
    presence(&mut manager, "other");
    assert!(wanted(&manager));

    manager.set_keep_watching("other".to_owned(), None).await;
    presence(&mut manager, "other");
    assert!(!wanted(&manager));
}

// A cluster kept watching whose sign-in runs a command needs a sign-in until its background
// sign-in is allowed, and nothing reads it: never watching. Turned off for the session, it says
// so, whatever is saved.
#[tokio::test]
async fn a_kept_cluster_without_consent_needs_a_sign_in_and_one_off_for_the_session_says_so() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let definition = manager.keep_watching_views()["dev"].definition;
    manager
        .set_keep_watching("dev".to_owned(), definition)
        .await;
    sync(&mut manager);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    let needs = presence(&mut manager, "dev");
    assert!(
        matches!(
            needs,
            Presence::NeedsSignIn {
                confirming: true,
                ..
            }
        ),
        "{needs:?}"
    );
    assert!(!needs.watching());

    let route = manager.keep_watching_views()["dev"].grant_route.clone();
    manager.set_session_keep_watching(
        "dev".to_owned(),
        crate::keep_watching::SessionKeepWatching::Off { route },
    );
    assert_eq!(presence(&mut manager, "dev"), Presence::OffThisSession);
}

// A kept cluster needing confirming whose sign-in waits behind another one still needs
// confirming: the wait adds what it waits for, never "its sign-in failed".
#[tokio::test]
async fn a_queued_sign_in_keeps_the_reason_for_it() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let definition = manager.keep_watching_views()["dev"].definition;
    manager
        .set_keep_watching("dev".to_owned(), definition)
        .await;
    sync(&mut manager);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    let wait = crate::SignInWait::Behind("other".to_owned());
    manager.sign_in_waits = Arc::new([("dev".to_owned(), wait.clone())].into());
    assert_eq!(
        presence(&mut manager, "dev"),
        Presence::NeedsSignIn {
            may_need_browser: false,
            confirming: true,
            waiting_for: Some(wait),
        }
    );
}

// The selected cluster's failed connection shows as failed, with its Retry, whatever its
// background choice: turned off for the session, it still says why it failed.
#[tokio::test]
async fn the_selected_clusters_failure_comes_before_its_background_choice() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    let route = manager.keep_watching_views()["other"].grant_route.clone();
    manager.set_session_keep_watching(
        "other".to_owned(),
        crate::keep_watching::SessionKeepWatching::Off { route },
    );
    manager.activate("other".to_owned());
    manager.cluster_mut("other").unwrap().state =
        ConnectionState::Failed(cluster::SafeErrorText::fixed("refused"));
    assert_eq!(
        presence(&mut manager, "other"),
        Presence::Failed(cluster::SafeErrorText::fixed("refused"))
    );
}

// A cluster left after its connection failed is watching once its kept feed is up: the old
// failure no longer speaks for it.
#[tokio::test]
async fn a_kept_feed_that_is_up_outranks_an_earlier_failure() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    manager.cluster_mut("other").unwrap().state =
        ConnectionState::Failed(cluster::SafeErrorText::fixed("refused"));
    assert!(matches!(
        presence(&mut manager, "other"),
        Presence::Failed(_)
    ));
    land_kept(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), KEPT);
}

// A cluster left after its connection failed, whose kept connection fails too, says why the kept
// one failed and when it tries again: the current failure, not the old one.
#[tokio::test]
async fn a_kept_failure_outranks_an_earlier_slot_failure() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    keep(&mut manager, "other").await;
    manager.cluster_mut("other").unwrap().state =
        ConnectionState::Failed(cluster::SafeErrorText::fixed("old failure"));
    let attempt = manager.keep.feeds["other"].attempt;
    manager.kept_connected(
        "other",
        attempt,
        Err(KeptConnectError {
            sign_in: false,
            reason: cluster::SafeErrorText::fixed("connection refused"),
        }),
    );
    let Presence::Unreachable { reason, .. } = presence(&mut manager, "other") else {
        panic!("not unreachable");
    };
    assert_eq!(reason.as_str(), "connection refused");
}

// A connected cluster whose kubeconfig definition is paused is paused, its connection up:
// nothing reads it, so its views keep its last values as a stopped feed's, never as live or as
// a handover's, and never "waiting for the kubeconfig".
#[tokio::test]
async fn a_connected_cluster_paused_keeps_its_values_stopped() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    select_and_land(&mut manager, "other").await;
    sync(&mut manager);
    manager.telemetry.mark_read_for_tests("other");
    manager.held.insert("other".to_owned());
    assert!(manager.paused("other"));
    manager.stop_unwanted_telemetry();
    assert!(matches!(
        manager.cluster("other").unwrap().state,
        ConnectionState::Connected(_)
    ));
    assert_eq!(
        presence(&mut manager, "other"),
        Presence::Paused { connected: true }
    );
    let kept = manager
        .telemetry
        .get("other")
        .expect("its last values stay");
    assert!(kept.stopped && !kept.carried, "{kept:?}");
    // Nothing checks it now: shown as last values, never as a check that found no problems.
    assert!(
        matches!(
            kept.snapshot.availability,
            crate::telemetry::Availability::CannotBeChecked(Some(_))
        ),
        "{:?}",
        kept.snapshot.availability
    );
    // Still so on the next publish: a pause is no handover that would end.
    presence(&mut manager, "other");
    assert!(manager.telemetry.get("other").is_some_and(|t| t.stopped));
}

// Opening a set with a watched cluster that signs in with a command, and leaving it, never shows
// it connecting: its kept feed, already up, goes on reading it, the same one throughout. The
// member's own slot still connects, under the consent, for what only it may do.
#[tokio::test]
async fn a_watched_plugin_cluster_stays_watching_through_a_set() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    sync(&mut manager);
    let kept = land_kept(&mut manager, "dev").await;
    assert_eq!(presence(&mut manager, "dev"), KEPT);

    for opened in 1..=2 {
        open_set(&mut manager);
        // Past the stagger after the attempts before it.
        manager.pump_members(Instant::now() + Duration::from_secs(60 * opened));
        assert_eq!(presence(&mut manager, "dev"), KEPT, "the slot connects");
        let slot = manager.cluster("dev").unwrap();
        assert!(matches!(slot.state, ConnectionState::Connecting));
        assert!(slot.access.unattended(), "under the consent");

        land_dev(&mut manager).await;
        assert_eq!(presence(&mut manager, "dev"), KEPT, "the slot is up");
        let slot = manager.cluster("dev").unwrap();
        assert!(slot.telemetry.is_none(), "no second feed");
        assert!(
            slot.write_credential.is_some(),
            "writes go through the slot"
        );
        assert_eq!(manager.keep.feeds["dev"].attempt, kept, "the same feed");

        manager.set_running_set(Vec::new());
        assert_eq!(presence(&mut manager, "dev"), KEPT, "left the set");
        let slot = manager.cluster("dev").unwrap();
        assert!(slot.client.is_none(), "the member's connection ended");
        assert_eq!(manager.keep.feeds["dev"].attempt, kept, "no new connection");
    }
}

// The same for a watched cluster whose credential runs nothing: the feed that reads it is not
// replaced by one that has read nothing yet, so its values are never shown as carried.
#[tokio::test]
async fn a_watched_cluster_keeps_its_feed_through_a_set() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    let kept = watched_other(&mut manager).await;
    manager.telemetry.mark_read_for_tests("other");

    open_set(&mut manager);
    assert_eq!(presence(&mut manager, "other"), KEPT);
    manager.pump_members(Instant::now() + Duration::from_secs(60));
    land(&mut manager, "other").await;
    assert_eq!(presence(&mut manager, "other"), KEPT);
    assert!(!manager.telemetry.get("other").unwrap().carried);
    assert_eq!(manager.keep.feeds["other"].attempt, kept);

    manager.set_running_set(Vec::new());
    assert_eq!(presence(&mut manager, "other"), KEPT);
    assert!(!manager.telemetry.get("other").unwrap().carried);
    assert_eq!(manager.keep.feeds["other"].attempt, kept);
}

// A member's kept feed that no longer stands for its slot is dropped, and the cluster is not
// called watching until something reads it again.
#[tokio::test]
async fn a_members_replaced_kept_feed_is_not_called_watching() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    allow(&mut manager).await;
    sync(&mut manager);
    land_kept(&mut manager, "dev").await;
    open_set(&mut manager);

    manager.cluster_mut("dev").unwrap().generation += 1;

    let shown = presence(&mut manager, "dev");
    assert!(matches!(shown, Presence::Connecting { .. }), "{shown:?}");
    assert!(!manager.keep.has_feed("dev"), "its slot serves it");
}

// A member's kept feed whose credential fails hands over to the member's slot if that can be
// read. With no such connection both wait for a sign-in; that the member's pending attempt is
// cancelled is `a_failed_kept_feed_cancels_its_members_pending_attempt`.
#[tokio::test]
async fn a_members_failed_kept_feed_falls_back_to_its_slot_or_waits() {
    for connected in [true, false] {
        let plugin = token_plugin();
        let config = tempfile::tempdir().unwrap();
        let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
        allow(&mut manager).await;
        sync(&mut manager);
        let kept = land_kept(&mut manager, "dev").await;
        open_set(&mut manager);
        if connected {
            land_dev(&mut manager).await;
        }
        sync(&mut manager);
        assert!(manager.keep.has_feed("dev"));

        manager.kept_failed("dev", kept);
        let shown = presence(&mut manager, "dev");

        assert!(!manager.keep.has_feed("dev"), "no second run");
        if connected {
            assert_eq!(shown, SLOT);
            assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
        } else {
            assert!(matches!(shown, Presence::NeedsSignIn { .. }), "{shown:?}");
        }
    }
}
