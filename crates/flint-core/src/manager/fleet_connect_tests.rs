//! The slots of a fleet run's clusters, connected without being selected: what is asked before
//! one starts, and what is left once the connection is let go. flint-e2e's fleet_connect.rs has
//! the same against the fake API.

use std::time::Duration;

use tokio::sync::oneshot;

use super::super::keep_watching::tests::{land, land_kept, land_kept_through, manager_on, sync};
use super::super::{ClusterManager, Internal};
use crate::auth_plugin::tests::FakePlugin;
use crate::cluster_sets::MAX_OPEN_TOGETHER_MEMBERS;
use crate::fleet_connect::{FleetConnectTarget, FleetOpened, FleetSignIn, FleetSlotState};
use crate::handle::ConnectionState;
use crate::keep_watching::{KeepWatching, SignInTarget};
use crate::sign_in_click::SignInClick;

const SERVER: &str = "http://127.0.0.1:1";

/// `other` selected; `dev`, which signs in with a plugin that never answers, and `plain`, which
/// runs nothing, only kept watching, their feeds up.
async fn watched(plugin: &FakePlugin, config: &tempfile::TempDir) -> ClusterManager {
    let context = |name: &str| format!("- name: {name}\n  context:\n    cluster: c\n    user: s\n");
    let more = [context("other"), context("plain")].concat();
    let (mut manager, _) = manager_on(plugin, config.path().to_owned(), &more);
    manager.active = Some("other".to_owned());
    manager.sync_roles();
    for id in ["dev", "plain"] {
        let definition = manager.keep_watching_views()[id].definition;
        manager.set_keep_watching(id.to_owned(), definition).await;
        sync(&mut manager);
    }
    land_kept(&mut manager, "plain").await;
    let view = manager.keep_watching_views()["dev"].clone();
    let revoked = manager.kept_grants().revocations("dev");
    let shown = view.shown_sign_in;
    let now = SignInClick::now();
    manager
        .sign_in_watched("dev", SERVER, view.definition, shown, revoked, now)
        .unwrap();
    plugin.wait_started().await;
    land_kept_through(&mut manager, "dev", "other").await;
    sync(&mut manager);
    for id in ["dev", "plain"] {
        assert_eq!(manager.keep_status(id), KeepWatching::Watching);
    }
    manager
}

fn open(manager: &mut ClusterManager, ids: &[&str]) -> Result<FleetOpened, String> {
    let targets = ids
        .iter()
        .map(|id| {
            let target = FleetConnectTarget {
                cluster: (*id).to_owned(),
                connection: manager.connection_of(id).expect("a connection identity"),
            };
            (target, manager.disconnects.count.of(id))
        })
        .collect();
    let opened = manager.connect_fleet(targets);
    sync(manager);
    opened.map_err(|refused| refused.why)
}

fn state(opened: &FleetOpened, id: &str) -> FleetSlotState {
    let slots = opened.slots.borrow();
    let slot = slots.iter().find(|slot| slot.cluster == id);
    slot.expect("a cluster of the connection").state.clone()
}

fn sign_in(opened: &FleetOpened) -> FleetSignIn {
    match state(opened, "dev") {
        FleetSlotState::NeedsSignIn(sign_in) => sign_in,
        other => panic!("dev waits for no sign-in: {other:?}"),
    }
}

fn slot_state(manager: &ClusterManager, id: &str) -> ConnectionState {
    manager.cluster(id).unwrap().state.clone()
}

#[tokio::test]
async fn letting_go_puts_the_slot_back_and_leaves_the_watch() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let feed = manager.kept_attempt("plain");
    let opened = open(&mut manager, &["plain"]).unwrap();
    land(&mut manager, "plain").await;
    sync(&mut manager);
    assert!(manager.can_read_slot("plain"));
    assert!(manager.cluster("plain").unwrap().telemetry.is_none());

    drop(opened);
    sync(&mut manager);
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Disconnected);
    let slot = manager.cluster("plain").unwrap();
    assert!(slot.client.is_none() && slot.write_credential.is_none());
    assert_eq!(manager.kept_attempt("plain"), feed, "the same feed");
    assert_eq!(manager.active.as_deref(), Some("other"));
}

// A cluster disconnected earlier connects for the run, and stays disconnected after it.
#[tokio::test]
async fn a_cluster_disconnected_before_is_so_again_after() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    manager.disconnects.mark("plain");
    let opened = open(&mut manager, &["plain"]).unwrap();
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Connecting);

    drop(opened);
    sync(&mut manager);
    assert!(manager.disconnects.holds("plain"));
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Disconnected);
}

// A disconnect asked for between the click and here counts.
#[tokio::test]
async fn a_disconnect_since_the_click_refuses() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let target = FleetConnectTarget {
        cluster: "plain".to_owned(),
        connection: manager.connection_of("plain").unwrap(),
    };
    let asked = manager.disconnects.count.of("plain");
    let opened = manager
        .connect_fleet(vec![(target, asked + 1)])
        .expect("opens, with the cluster refused");
    assert!(matches!(
        state(&opened, "plain"),
        FleetSlotState::Refused(_)
    ));
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Disconnected);
}

#[tokio::test]
async fn more_clusters_than_a_run_takes_connect_none() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let connection = manager.connection_of("plain").unwrap();
    let targets = (0..=MAX_OPEN_TOGETHER_MEMBERS)
        .map(|at| {
            let cluster = if at == 0 {
                "plain".to_owned()
            } else {
                format!("cluster-{at}")
            };
            let connection = connection.clone();
            (
                FleetConnectTarget {
                    cluster,
                    connection,
                },
                0,
            )
        })
        .collect();
    assert!(manager.connect_fleet(targets).is_err());
    sync(&mut manager);
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Disconnected);

    let twice = open(&mut manager, &["plain", "plain"]).err().unwrap();
    assert!(twice.contains("twice"), "{twice}");
    assert!(open(&mut manager, &[]).is_err());
}

// A cluster that is not watched now, or whose feed is down, is nothing Home drew live.
#[tokio::test]
async fn a_cluster_without_a_live_feed_is_refused() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let (attempt, _) = manager.kept_attempt("plain").unwrap();
    manager.kept_failed("plain", attempt);
    let opened = open(&mut manager, &["plain"]).unwrap();
    assert!(matches!(
        state(&opened, "plain"),
        FleetSlotState::Refused(_)
    ));
}

/// `dev` waiting for its sign-in, and the click on it.
fn click(opened: &FleetOpened, manager: &ClusterManager) -> Vec<(SignInTarget, u64)> {
    let revoked = manager.kept_grants().revocations("dev");
    vec![(sign_in(opened).target, revoked)]
}

fn refused_for(opened: &FleetOpened, id: &str) -> String {
    match state(opened, id) {
        FleetSlotState::Refused(why) => why,
        other => panic!("{id} is not refused: {other:?}"),
    }
}

// The feed lost while the cluster waits for its click: it is refused with why, and a click on the
// button drawn before runs nothing.
#[tokio::test]
async fn a_feed_lost_before_the_sign_in_refuses_the_cluster() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev"]).unwrap();
    let (asked, before) = (click(&opened, &manager), plugin.starts().len());
    let (attempt, _) = manager.kept_attempt("dev").unwrap();
    manager.kept_failed("dev", attempt);
    assert!(
        manager
            .sign_in_fleet(opened.id, asked, SignInClick::now())
            .is_err()
    );
    sync(&mut manager);
    let why = refused_for(&opened, "dev");
    assert!(why.contains("not being read"), "{why}");
    assert_ne!(slot_state(&manager, "dev"), ConnectionState::Connecting);
    assert_eq!(plugin.starts().len(), before);
}

// The same while its command waits to start, and while a slot that needs none connects.
#[tokio::test]
async fn a_feed_lost_while_connecting_refuses_the_cluster() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev", "plain"]).unwrap();
    let asked = click(&opened, &manager);
    manager
        .sign_in_fleet(opened.id, asked, SignInClick::now())
        .unwrap();
    sync(&mut manager);
    let access = manager.cluster("dev").unwrap().access.clone();
    for id in ["dev", "plain"] {
        assert_eq!(slot_state(&manager, id), ConnectionState::Connecting);
        let (attempt, _) = manager.kept_attempt(id).unwrap();
        manager.kept_failed(id, attempt);
    }
    sync(&mut manager);
    for id in ["dev", "plain"] {
        assert!(refused_for(&opened, id).contains("not being read"));
        assert_eq!(slot_state(&manager, id), ConnectionState::Disconnected);
    }
    assert!(!runs(&access));
}

// One no longer kept watching says so, not that it needs a sign-in.
#[tokio::test]
async fn a_cluster_no_longer_watched_is_refused() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev"]).unwrap();
    sign_in(&opened);
    manager.set_keep_watching("dev".to_owned(), None).await;
    sync(&mut manager);
    let why = refused_for(&opened, "dev");
    assert!(why.contains("no longer watched"), "{why}");
}

/// Whether a sign-in command may still run under `access`.
fn runs(access: &crate::connection::policy::CredentialAccess) -> bool {
    access
        .grant(crate::credential::CredentialSource::Plugin)
        .allowed()
}

// A cluster left out stops its command at once, before the loop gets to it, and never connects;
// taking it back asks for another click.
#[tokio::test]
async fn a_cluster_left_out_while_signing_in_never_connects() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev", "plain"]).unwrap();
    let asked = click(&opened, &manager);
    manager
        .sign_in_fleet(opened.id, asked, SignInClick::now())
        .unwrap();
    sync(&mut manager);
    let access = manager.cluster("dev").unwrap().access.clone();
    assert!(runs(&access));

    opened.leave_out("dev");
    assert!(!runs(&access), "at once");
    sync(&mut manager);
    assert_eq!(state(&opened, "dev"), FleetSlotState::LeftOut);
    assert_eq!(slot_state(&manager, "dev"), ConnectionState::Disconnected);
    assert_eq!(slot_state(&manager, "plain"), ConnectionState::Connecting);

    manager.take_back_fleet(opened.id, "dev", opened.times_out("dev"));
    sync(&mut manager);
    sign_in(&opened);
    assert_eq!(slot_state(&manager, "dev"), ConnectionState::Disconnected);
}

// Left out between its click and its turn, with the loop not told yet: nothing starts. Nor does an
// earlier taking back undo a later leaving out.
#[tokio::test]
async fn a_cluster_left_out_before_its_turn_starts_nothing() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev"]).unwrap();
    let (asked, before) = (click(&opened, &manager), plugin.starts().len());
    opened.leave_out("dev");
    let seen = opened.times_out("dev");
    opened.leave_out("dev");
    manager
        .start_sign_in_queue(asked, SignInClick::now(), super::QueueFor::Fleet)
        .unwrap();
    assert_eq!(slot_state(&manager, "dev"), ConnectionState::Disconnected);

    manager.take_back_fleet(opened.id, "dev", seen);
    sync(&mut manager);
    assert_eq!(state(&opened, "dev"), FleetSlotState::LeftOut);
    assert_eq!(plugin.starts().len(), before);
}

// A disconnect the person asked for outlives a connection of the action that never starts.
#[tokio::test]
async fn a_disconnect_is_kept_when_no_connection_starts() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    manager.disconnects.mark("plain");
    // Up by its state, and yet with nothing to read through: no attempt starts over it.
    let version = crate::cluster::ServerVersion {
        git_version: "v1.30.0".into(),
        platform: "linux/arm64".into(),
    };
    manager.cluster_mut("plain").unwrap().state = ConnectionState::Connected(version);
    let opened = open(&mut manager, &["plain"]).unwrap();
    assert!(matches!(state(&opened, "plain"), FleetSlotState::Failed(_)));
    assert!(manager.disconnects.holds("plain"), "at once");
    drop(opened);
    sync(&mut manager);
    assert!(manager.disconnects.holds("plain"));
}

// The connection was left to a port-forward. That one ends, and the next message the waiting loop
// reads is a log tab's lookup: the disconnect holds already, so the lookup gets no client.
#[tokio::test]
async fn a_log_lookup_right_after_a_forward_ends_gets_no_client() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let route = manager.cluster("plain").unwrap().info.grant_server();
    manager.unlocks.unlock("plain", &route.unwrap());
    manager.disconnects.mark("plain");
    let opened = open(&mut manager, &["plain"]).unwrap();
    land(&mut manager, "plain").await;
    sync(&mut manager);
    let forward = manager.bound_forward_for_tests("plain", 8080);
    drop(opened);
    sync(&mut manager);
    let pin = manager.session_pin("plain");
    let internal = manager.internal_tx.clone();
    let ask = || {
        let (reply, answer) = oneshot::channel();
        let _ = internal.send(Internal::LogClient {
            cluster: "plain".to_owned(),
            pin: pin.clone(),
            read_on: None,
            reply,
        });
        async {
            let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
            answer.expect("in time").expect("an answer")
        }
    };
    let (_commands, commands) = async_channel::unbounded();
    let (_requests, requests) = async_channel::unbounded();
    let running = tokio::spawn(manager.run(commands, requests));
    assert!(ask().await.is_ok(), "left to the forward");
    // What the loop still had to read is read.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(forward.ended.borrow().is_none(), "it goes on");

    // Both at once: nothing else runs on this thread in between.
    drop(forward);
    let refused = ask().await.err();
    let refused = refused.expect("no client of the old connection");
    assert!(
        format!("{refused:?}").contains("disconnected"),
        "{refused:?}"
    );
    running.abort();
}

// A click whose turn comes too late runs nothing, and the cluster's line says why.
#[tokio::test]
async fn a_skipped_sign_in_says_why() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev"]).unwrap();
    let (asked, before) = (click(&opened, &manager), plugin.starts().len());
    // A changed file waits to be read: nothing starts meanwhile.
    manager.reread = true;
    let clicked = SignInClick::aged(Duration::from_millis(59_800));
    manager.sign_in_fleet(opened.id, asked, clicked).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    manager.reread = false;
    sync(&mut manager);
    let failed = sign_in(&opened).failed.expect("says why");
    assert!(failed.as_str().contains("too long ago"), "{failed}");
    assert_eq!(plugin.starts().len(), before);
}

// A second action is refused, and says whether its clusters need nothing of the first.
#[tokio::test]
async fn a_second_action_is_told_apart_by_its_clusters() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    manager.ensure_connected("other");
    land(&mut manager, "other").await;
    let first = open(&mut manager, &["plain"]).unwrap();
    land(&mut manager, "plain").await;
    sync(&mut manager);
    assert!(manager.can_read_slot("plain") && manager.can_read_slot("other"));
    let apart = |manager: &mut ClusterManager, ids: &[&str]| {
        let targets = ids
            .iter()
            .map(|id| {
                let target = FleetConnectTarget {
                    cluster: (*id).to_owned(),
                    connection: manager.connection_of(id).unwrap(),
                };
                (target, manager.disconnects.count.of(id))
            })
            .collect();
        manager
            .connect_fleet(targets)
            .err()
            .unwrap()
            .connected_apart
    };
    assert!(apart(&mut manager, &["other"]));
    assert!(!apart(&mut manager, &["plain"]));
    assert!(!apart(&mut manager, &["other", "plain"]));
    assert!(!apart(&mut manager, &["other", "dev"]), "dev is not up");
    drop(first);
}

// The click's window, its cluster's grants and the connection it names all hold, or nothing runs.
#[tokio::test]
async fn a_click_that_no_longer_holds_runs_nothing() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let before = plugin.starts().len();
    let opened = open(&mut manager, &["dev"]).unwrap();
    let target = sign_in(&opened).target;
    let revoked = manager.kept_grants().revocations("dev");
    let now = SignInClick::now();
    let late = SignInClick::aged(Duration::from_secs(61));

    let mut click = |id, target: &SignInTarget, revoked, at| {
        let clicked = manager.sign_in_fleet(id, vec![(target.clone(), revoked)], at);
        sync(&mut manager);
        clicked
    };
    assert!(click(opened.id, &target, revoked, late).is_err());
    assert!(click(opened.id, &target, revoked + 1, now).is_err());
    assert!(click(opened.id + 1, &target, revoked, now).is_err());
    let mut other = target.clone();
    other.shown = other.shown.map(|shown| shown ^ 1);
    assert!(click(opened.id, &other, revoked, now).is_err());
    assert!(
        !matches!(slot_state(&manager, "dev"), ConnectionState::Connecting),
        "nothing started"
    );
    assert_eq!(plugin.starts().len(), before);
    sign_in(&opened);
}

// Home's own sign-ins and a fleet action's share one queue: neither starts over the other.
#[tokio::test]
async fn a_fleet_sign_in_waits_for_no_other_queue() {
    let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
    let mut manager = watched(&plugin, &config).await;
    let opened = open(&mut manager, &["dev"]).unwrap();
    let target = sign_in(&opened).target;
    let revoked = manager.kept_grants().revocations("dev");
    let targets = vec![(target, revoked)];
    manager
        .sign_in_fleet(opened.id, targets.clone(), SignInClick::now())
        .unwrap();
    sync(&mut manager);
    assert_eq!(state(&opened, "dev"), FleetSlotState::Connecting);
    let access = manager.cluster("dev").unwrap().access.clone();
    assert!(access.signed_in_once_access() && access.takes_no_input());
    assert!(
        manager.start_sign_ins(targets, SignInClick::now()).is_err(),
        "one queue at a time"
    );
    assert!(manager.sign_in_queue_view().is_none(), "not Home's queue");

    drop(opened);
    sync(&mut manager);
    assert!(
        !manager
            .cluster("dev")
            .unwrap()
            .access
            .signed_in_once_access()
            || {
                let grant = crate::credential::CredentialSource::Plugin;
                !manager
                    .cluster("dev")
                    .unwrap()
                    .access
                    .grant(grant)
                    .allowed()
            }
    );
    assert_eq!(slot_state(&manager, "dev"), ConnectionState::Disconnected);
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
}
