//! The slots of a fleet run's clusters, connected without being selected: what is asked before
//! one starts, and what is left once the connection is let go. flint-e2e's fleet_connect.rs has
//! the same against the fake API.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;

use super::super::keep_watching::tests::{land, land_kept, land_kept_through, manager_on, sync};
use super::super::{ClusterManager, Internal};
use crate::auth_plugin::tests::FakePlugin;
use crate::cluster_sets::MAX_OPEN_TOGETHER_MEMBERS;
use crate::credential::CredentialId;
use crate::discovery::ClusterDiscovery;
use crate::fleet_connect::{FleetConnectTarget, FleetOpened, FleetSignIn, FleetSlotState};
use crate::handle::{Command, ConnectionState, Request, ServerExpectation};
use crate::keep_watching::{KeepWatching, SignInTarget};
use crate::logs::LogError;
use crate::recheck::ContextPin;
use crate::settings::ClusterPin;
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

/// The running manager's queues, as the core's handle and its sessions fill them.
struct Running {
    commands: async_channel::Sender<Command>,
    requests: async_channel::Sender<Request>,
    internal: tokio::sync::mpsc::UnboundedSender<Internal>,
    pin: ContextPin,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn answer<T>(answer: oneshot::Receiver<T>) -> T {
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
    answer.expect("in time").expect("an answer")
}

impl Running {
    /// Runs `manager` until it has read everything it had to.
    async fn start(manager: ClusterManager) -> Self {
        let (commands, commands_rx) = async_channel::unbounded();
        let (requests, requests_rx) = async_channel::unbounded();
        let (internal, pin) = (manager.internal_tx.clone(), manager.session_pin("plain"));
        let task = tokio::spawn(manager.run(commands_rx, requests_rx));
        let running = Self {
            commands,
            requests,
            internal,
            pin,
            task,
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        running
    }

    async fn ask<T>(&self, request: impl FnOnce(oneshot::Sender<T>) -> Request) -> T {
        let (reply, asked) = oneshot::channel();
        self.requests.try_send(request(reply)).unwrap();
        answer(asked).await
    }

    async fn shell(&self) -> Result<(), String> {
        let client = self.ask(|reply| Request::WriteClient {
            cluster: "plain".to_owned(),
            server: ServerExpectation::Current,
            on: None,
            reply,
        });
        client.await.map(drop).map_err(|e| e.to_string())
    }

    /// The connection a reviewed write would go on.
    async fn write(&self) -> Result<CredentialId, String> {
        let client = self.ask(|reply| Request::BoundWriteClient {
            cluster: "plain".to_owned(),
            server: ServerExpectation::Current,
            on: None,
            reply,
        });
        let client = client.await.map_err(|e| e.to_string())?;
        Ok(client.2.id())
    }

    async fn forward(&self) -> Result<(), String> {
        let grant = self.ask(|reply| Request::AdmitForward {
            cluster: "plain".to_owned(),
            server: ServerExpectation::Current,
            on: None,
            target: "pod web".to_owned(),
            admitted: None,
            reply,
        });
        grant.await.map(drop).map_err(|e| e.to_string())
    }

    fn ask_logs(&self) -> oneshot::Receiver<Result<kube::Client, LogError>> {
        let (reply, asked) = oneshot::channel();
        let _ = self.internal.send(Internal::LogClient {
            cluster: "plain".to_owned(),
            pin: self.pin.clone(),
            read_on: None,
            reply,
        });
        asked
    }
}

/// `plain`, disconnected before, connected and unlocked for a fleet action.
async fn connected_for_an_action(
    plugin: &FakePlugin,
    config: &tempfile::TempDir,
) -> (ClusterManager, FleetOpened) {
    let mut manager = watched(plugin, config).await;
    let route = manager.cluster("plain").unwrap().info.grant_server();
    manager.unlocks.unlock("plain", &route.unwrap());
    manager.disconnects.mark("plain");
    let opened = open(&mut manager, &["plain"]).unwrap();
    land(&mut manager, "plain").await;
    // Its kinds are read: nothing answers at its address, which would end the slot.
    let slot = manager.cluster_mut("plain").unwrap();
    if let Some(task) = slot.discovery_task.take() {
        task.abort();
    }
    slot.discovering = false;
    slot.discovery = Some(Arc::new(ClusterDiscovery::new(Vec::new())));
    sync(&mut manager);
    (manager, opened)
}

/// How `plain` leaves the action, as the manager may see it before the message that says so.
#[derive(Debug, Clone, Copy)]
enum Leaves {
    /// The whole action is over.
    Ended,
    /// It is left out, and the action goes on.
    LeftOut,
}

impl Leaves {
    /// What this does first; its message to the manager comes after.
    fn unread(self, opened: &FleetOpened) {
        match self {
            Self::Ended => opened.end.end(),
            Self::LeftOut => opened.end.leave_out("plain"),
        }
    }
}

// The action is over or goes on without the cluster, and the manager has not read of that yet: what
// it handles before that gets nothing of the action's connection.
#[tokio::test]
async fn nothing_asked_once_the_action_ended_gets_its_connection() {
    let mut given = Vec::new();
    let ways = ["shell", "write", "forward", "logs"];
    let cases = ways.map(|asked| [(asked, Leaves::Ended), (asked, Leaves::LeftOut)]);
    for (asked, leaves) in cases.into_iter().flatten() {
        let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
        let (manager, opened) = connected_for_an_action(&plugin, &config).await;
        let running = Running::start(manager).await;
        let ask = async || match asked {
            "shell" => running.shell().await,
            "write" => running.write().await.map(drop),
            "forward" => running.forward().await,
            _ => {
                let client = answer(running.ask_logs()).await;
                client.map(drop).map_err(|e| format!("{e:?}"))
            }
        };
        assert_eq!(ask().await, Ok(()), "{asked}, while the action holds it");
        assert_eq!(running.write().await.map(drop), Ok(()), "{asked} took none");

        leaves.unread(&opened);
        match ask().await {
            Ok(()) => given.push(format!("{asked}, {leaves:?}")),
            Err(refused) => assert!(refused.contains("connected"), "{asked}: {refused}"),
        }
        drop(opened);
    }
    assert!(given.is_empty(), "given its connection: {given:?}");
}

// The same through the drop or the leaving out itself: the lookup is in the queue already, before the message.
#[tokio::test]
async fn a_log_lookup_queued_before_the_action_ends_gets_no_client() {
    for leaves in [Leaves::Ended, Leaves::LeftOut] {
        let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
        let (manager, opened) = connected_for_an_action(&plugin, &config).await;
        let running = Running::start(manager).await;
        assert!(answer(running.ask_logs()).await.is_ok());
        // Both at once: nothing else runs on this thread in between.
        let lookup = running.ask_logs();
        let mut opened = Some(opened);
        match leaves {
            Leaves::Ended => opened = None,
            Leaves::LeftOut => opened.as_ref().unwrap().leave_out("plain"),
        }
        let Err(refused) = answer(lookup).await else {
            panic!("{leaves:?}: given a client");
        };
        assert!(
            format!("{refused:?}").contains("disconnected"),
            "{leaves:?}: {refused:?}"
        );
        drop(opened);
    }
}

// The action's end, or leaving the cluster out, takes no connection from what needs it: a port-forward started meanwhile, or
// the cluster selected or opened in a set right before.
#[tokio::test]
async fn the_end_of_an_action_leaves_a_connection_that_is_needed() {
    let needs = ["forward", "selected", "selected as shown", "set"];
    let cases = needs.map(|needs| [(needs, Leaves::Ended), (needs, Leaves::LeftOut)]);
    for (needs, leaves) in cases.into_iter().flatten() {
        let (plugin, config) = (FakePlugin::hanging(), tempfile::tempdir().unwrap());
        let (mut manager, opened) = connected_for_an_action(&plugin, &config).await;
        let forward = (needs == "forward").then(|| manager.bound_forward_for_tests("plain", 8080));
        let summaries = manager.summaries();
        let shown = summaries.iter().find(|c| c.info.name == "plain").unwrap();
        let (pin, generation) = (shown.read_pin(), shown.generation);
        let asked = manager.disconnects.count.of("plain");
        let running = Running::start(manager).await;
        let Ok(before) = running.write().await else {
            panic!("{needs}: not connected");
        };

        leaves.unread(&opened);
        match needs {
            "selected" => {
                let select = Command::Activate("plain".to_owned());
                running.commands.try_send(select).unwrap();
                // The queues have no order between them: it is taken before the next request.
                while !running.commands.is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            "selected as shown" => {
                let selected = running.ask(|reply| Request::ActivatePinned {
                    cluster: "plain".to_owned(),
                    pin,
                    generation,
                    asked,
                    reply,
                });
                assert!(selected.await.is_ok());
            }
            "set" => {
                let pins = ["other", "plain"].map(|name| ClusterPin::new(name, SERVER));
                let opened = running.ask(|reply| Request::OpenRunningSet {
                    pins: pins.into(),
                    reply,
                });
                assert_eq!(opened.await.unwrap().members.len(), 2);
            }
            _ => {}
        }
        let same = async || running.write().await.map(|now| now.is(&before));
        assert_eq!(same().await, Ok(true), "{needs}, {leaves:?}");
        drop(opened);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(same().await, Ok(true), "{needs}, {leaves:?}, once told");
        assert!(forward.is_none_or(|forward| forward.ended.borrow().is_none()));
    }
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
