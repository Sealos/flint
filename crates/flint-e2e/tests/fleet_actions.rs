//! Fleet actions against fake API servers: each context is its own server, so what reached a
//! cluster is what that server recorded. No cluster needed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_core::autoscaler_hold::{HoldState, ReplicaRange};
use flint_core::blast_radius::{AutoscalerKind, BlastRadius, Count, Gap};
use flint_core::fleet::{
    FleetAction, FleetCancel, FleetManifest, FleetObject, FleetPlan, FleetPreview, FleetReport,
    FleetResult, FleetSkip, FleetStatus, RolloutFailure,
};
use flint_core::handle::{AdmittedMember, Command, MemberStatus};
use flint_core::settings::ClusterPin;
use flint_core::write::{ResourceChange, WriteError, WriteWarning};
use flint_core::{KindId, Settings, WriteRefusal};
use flint_e2e::fake_api::fixtures::{FIXTURES_DIR, copy_with_keda, scaled_objects};
use flint_e2e::fake_api::{
    FakeApiServer, Fault, Gvr, Options, RequestHold, Rollouts, Verb, write_kubeconfigs,
};
use serde_json::{Value, json};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

const NAME: &str = "web";
const NAMES: [&str; 3] = ["a", "b", "c"];
const FLUX_LABEL: &str = "kustomize.toolkit.fluxcd.io/name";

fn deployments() -> Gvr {
    Gvr::new("apps", "v1", "deployments")
}

fn deployment(uid: &str, replicas: u32) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": NAME, "namespace": "demo", "uid": uid, "resourceVersion": "100",
            "generation": 1,
        },
        "spec": {"replicas": replicas, "template": {"metadata": {}}},
    })
}

fn object() -> FleetObject {
    FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: NAME.to_owned(),
    }
}

fn live(server: &FakeApiServer) -> Value {
    server
        .object(&deployments(), Some("demo"), NAME)
        .expect("the object exists")
}

fn replicas(server: &FakeApiServer) -> u64 {
    live(server)["spec"]["replicas"].as_u64().unwrap()
}

/// The writes that were stored, not dry runs.
fn real_writes(server: &FakeApiServer) -> usize {
    server.writes().iter().filter(|w| !w.is_dry_run()).count()
}

fn all_writes(server: &FakeApiServer) -> usize {
    server.writes().len()
}

/// The writes the server accepted and stored.
fn stored_writes(server: &FakeApiServer) -> usize {
    server
        .writes()
        .iter()
        .filter(|w| !w.is_dry_run() && w.status.is_some_and(|code| code < 300))
        .count()
}

/// Holds the next PATCH that `action` sends to `server`, after its recheck has read the object.
fn hold_patch(server: &FakeApiServer, action: &FleetAction) -> RequestHold {
    let (fault, hold) = Fault::hold();
    let fault = fault.on(&deployments()).verb(Verb::Other).times(1);
    server.inject(match action {
        FleetAction::Scale { .. } => fault.subresource("scale"),
        _ => fault,
    });
    hold
}

/// A controller's change to the image, which leaves the uid and the replica count alone.
fn change_image(server: &FakeApiServer) -> Value {
    let mut changed = live(server);
    changed["metadata"]["resourceVersion"] = json!("101");
    changed["spec"]["template"]["spec"] = json!({"containers": [{"name": "app", "image": "next"}]});
    server.set_object(&deployments(), changed);
    live(server)
}

const ACTIONS: [FleetAction; 2] = [FleetAction::RolloutRestart, FleetAction::Scale { to: 5 }];

fn write_config(path: &Path, servers: &[&FakeApiServer]) {
    let entries: Vec<_> = servers
        .iter()
        .zip(NAMES)
        .map(|(server, name)| (*server, name, None))
        .collect();
    write_kubeconfigs(path, &entries).unwrap();
}

struct Fleet {
    core: Core,
    path: PathBuf,
    servers: [FakeApiServer; 3],
    members: Vec<AdmittedMember>,
}

impl Fleet {
    /// Three connected members, each with the object, unlocked except for `locked`. Each
    /// rollout a write starts finishes at once.
    async fn start(locked: &[&str]) -> Fleet {
        Self::start_with(locked, finished()).await
    }

    /// [`Self::start`], on servers that also create objects.
    async fn start_creating(locked: &[&str]) -> Fleet {
        let options = Options {
            accept_creates: true,
            ..finished()
        };
        Self::start_with(locked, options).await
    }

    /// [`Self::start`], with every member unlocked, on servers where a rollout a write starts
    /// goes on until the test ends it.
    async fn start_rolling() -> Fleet {
        let options = Options {
            rollouts: Rollouts::Started,
            ..Options::default()
        };
        Self::start_with(&[], options).await
    }

    async fn start_with(locked: &[&str], options: Options) -> Fleet {
        let servers = [
            FakeApiServer::start_with(options.clone()).await.unwrap(),
            FakeApiServer::start_with(options.clone()).await.unwrap(),
            FakeApiServer::start_with(options).await.unwrap(),
        ];
        for (index, server) in servers.iter().enumerate() {
            server.set_object(&deployments(), deployment(&format!("uid-{index}"), 2));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubeconfig");
        write_config(&path, &[&servers[0], &servers[1], &servers[2]]);
        let core = Core::start_on_context(dir, vec![path.clone()], Settings::default(), "a").await;
        let pins = NAMES
            .iter()
            .zip(&servers)
            .map(|(name, server)| ClusterPin::new(*name, server.url()))
            .collect();
        let members = core.handle.admit_running_set(pins).await.unwrap();
        for (name, server) in NAMES.iter().zip(&servers) {
            if !locked.contains(name) {
                core.handle.unlock(name, &server.url());
            }
        }
        let fleet = Fleet {
            core,
            path,
            servers,
            members,
        };
        fleet.until_connected().await;
        fleet
    }

    /// Waits until every background member has connected and its discovery is in: a member is
    /// live as soon as it connects, before its discovery answers, and a review needs the kinds.
    async fn until_connected(&self) {
        tokio::time::timeout(WAIT, async {
            loop {
                let reports = self.core.handle.running_set().await;
                let live = NAMES.iter().all(|name| {
                    reports
                        .iter()
                        .any(|r| r.cluster == *name && r.status == MemberStatus::Live)
                });
                if live && self.every_discovery_is_in().await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every member connects");
    }

    async fn every_discovery_is_in(&self) -> bool {
        for name in NAMES {
            if self.core.handle.discovery(name).await.is_none() {
                return false;
            }
        }
        true
    }

    async fn preview(&self, action: FleetAction) -> FleetPreview {
        self.preview_waiting(action, WAIT).await
    }

    /// [`Self::preview`], waiting up to `timeout` for each rollout.
    async fn preview_waiting(&self, action: FleetAction, timeout: Duration) -> FleetPreview {
        let plan = FleetPlan::new(action, object(), self.members.clone())
            .unwrap()
            .with_rollout_timeout(timeout);
        self.core.handle.preview_fleet(plan).await
    }

    /// Starts running `preview`, and returns the run and what it heard as it went.
    fn start_run(
        &self,
        preview: FleetPreview,
        cancel: FleetCancel,
    ) -> (
        tokio::task::JoinHandle<FleetReport>,
        tokio::sync::mpsc::UnboundedReceiver<FleetResult>,
    ) {
        let (sender, heard) = tokio::sync::mpsc::unbounded_channel();
        let run = self.core.handle.run_fleet(preview, cancel, move |result| {
            let _ = sender.send(result.clone());
        });
        (tokio::spawn(run), heard)
    }

    async fn run(&self, preview: FleetPreview) -> FleetReport {
        self.core
            .handle
            .run_fleet(preview, FleetCancel::new(), |_| {})
            .await
    }

    fn server(&self, name: &str) -> &FakeApiServer {
        let index = NAMES.iter().position(|n| *n == name).unwrap();
        &self.servers[index]
    }

    /// Points context `b` at `server` and connects it there, unlocked, so a write that ignored
    /// its admission would have a working client to the new server.
    async fn repoint_b(&self, server: &FakeApiServer) {
        write_config(&self.path, &[&self.servers[0], server, &self.servers[2]]);
        let handle = &self.core.handle;
        // A write check's own read of the files can overtake a reload: ask again until one
        // applies.
        tokio::time::timeout(WAIT, async {
            while handle.reload_kubeconfig().await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the kubeconfig reloads");
        handle.unlock("b", &server.url());
        let before = server.arrivals().len();
        handle.send(Command::Activate("a".to_owned()));
        handle.send(Command::Activate("b".to_owned()));
        tokio::time::timeout(WAIT, async {
            while server.arrivals().len() == before || handle.discovery("b").await.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("b connects to the new server");
    }
}

/// Whether the run was refused for the member's connection, not for some other reason.
fn is_connection_refusal(status: &FleetStatus) -> bool {
    matches!(
        status,
        FleetStatus::Failed(
            WriteError::ConnectionChanged
                | WriteError::Refused(WriteRefusal::Moved { .. } | WriteRefusal::Stale { .. })
        )
    )
}

/// Each member's status, a finished rollout and an accepted delete counted as done: these tests
/// judge the writes, and the rollout tests the waits.
fn statuses(report: &FleetReport) -> Vec<FleetStatus> {
    report
        .results
        .iter()
        .map(|r| match &r.status {
            FleetStatus::RolledOut | FleetStatus::DeletionRequested => FleetStatus::Done,
            status => status.clone(),
        })
        .collect()
}

fn finished() -> Options {
    Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    }
}

const AFTER_FAILURE: FleetStatus = FleetStatus::Skipped(FleetSkip::AfterFailure);
const NOT_STARTED: FleetStatus = FleetStatus::Skipped(FleetSkip::NotStarted);

// covers UP-100: the dry run stores nothing on any cluster, and the run changes each in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scale_is_dry_run_on_every_cluster_then_applied_on_each() {
    let fleet = Fleet::start(&[]).await;

    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    for entry in preview.entries() {
        assert_eq!(entry.refusal(), None, "{}", entry.cluster());
        let server = fleet.server(entry.cluster());
        assert_eq!(replicas(server), 2, "a dry run stores nothing");
        assert_eq!(real_writes(server), 0);
        assert!(server.writes().iter().any(|w| w.is_dry_run()));
    }

    let report = fleet.run(preview).await;
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    for server in &fleet.servers {
        assert_eq!(replicas(server), 5);
        assert_eq!(real_writes(server), 1, "sent once");
    }
}

// covers UP-100: a rollout restart reaches each cluster's pod template.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_restart_runs_on_every_cluster() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    for server in &fleet.servers {
        assert!(
            live(server)["spec"]["template"]["metadata"]["annotations"].is_null(),
            "a dry run stores nothing"
        );
    }
    let report = fleet.run(preview).await;
    assert!(statuses(&report).iter().all(|s| *s == FleetStatus::Done));
    for server in &fleet.servers {
        assert!(
            live(server)["spec"]["template"]["metadata"]["annotations"]
                ["kubectl.kubernetes.io/restartedAt"]
                .is_string()
        );
    }
}

// covers UP-100: the first failure stops the run, and no request reaches a later cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_failure_stops_the_run_and_nothing_reaches_a_skipped_cluster() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    let (b, c) = (fleet.server("b"), fleet.server("c"));
    b.inject(
        Fault::status(500)
            .on(&deployments())
            .verb(Verb::Other)
            .subresource("scale")
            .times(1),
    );
    let arrivals_at_c = c.arrivals().len();
    let writes_at_b = all_writes(b);

    let report = fleet.run(preview).await;

    let results = statuses(&report);
    assert_eq!(results[0], FleetStatus::Done);
    assert!(matches!(results[1], FleetStatus::Unclear(_)), "{results:?}");
    assert_eq!(results[2], AFTER_FAILURE);
    assert_eq!(replicas(fleet.server("a")), 5);
    assert_eq!(replicas(b), 2);
    assert_eq!(replicas(c), 2);
    assert_eq!(
        all_writes(b),
        writes_at_b + 1,
        "a failed write is not retried"
    );
    let to_object = c.arrivals()[arrivals_at_c..]
        .iter()
        .filter(|r| r.path.contains(NAME))
        .count();
    assert_eq!(
        to_object, 0,
        "no request for the object reached the skipped cluster"
    );
    assert_eq!(real_writes(c), 0);
}

// covers #1465: a write the cluster refused is known not to have been made; one that ended in a
// server error is not, and the run says so. Neither is sent again, and both stop the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_write_is_told_from_one_that_may_have_been_made() {
    for (status, refused) in [(403, true), (500, false)] {
        let fleet = Fleet::start(&[]).await;
        let preview = fleet.preview(FleetAction::RolloutRestart).await;
        let a = fleet.server("a");
        a.inject(
            Fault::status(status)
                .on(&deployments())
                .verb(Verb::Other)
                .times(1),
        );
        let before = all_writes(a);
        let results = statuses(&fleet.run(preview).await);
        let told = match results[0] {
            FleetStatus::Failed(_) => refused,
            FleetStatus::Unclear(_) => !refused,
            _ => false,
        };
        assert!(told, "{status}: {results:?}");
        assert_eq!(results[1..], [AFTER_FAILURE, AFTER_FAILURE]);
        assert_eq!(all_writes(a), before + 1, "sent once");
    }
}

/// Every member skipped because `b`'s connection is not the one reviewed: the run stopped
/// before any member's work.
fn stopped_for_b(results: &[FleetStatus]) {
    let changed = FleetStatus::Skipped(FleetSkip::ConnectionChanged("b".to_owned()));
    assert_eq!(results, [changed.clone(), changed.clone(), changed]);
}

// covers UP-100, UP-102: a member re-pointed after its preview stops the run before the first
// turn: the run checks every acting member's connection, so no member is written and nothing
// reaches either server for the re-pointed one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_repointed_before_the_run_stops_it_before_any_write() {
    let fleet = Fleet::start(&[]).await;
    let elsewhere = FakeApiServer::start().await.unwrap();
    elsewhere.set_object(&deployments(), deployment("uid-elsewhere", 2));
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;

    fleet.repoint_b(&elsewhere).await;

    let report = fleet.run(preview).await;
    stopped_for_b(&statuses(&report));
    assert_eq!(all_writes(&elsewhere), 0, "nothing reached the new server");
    assert_eq!(replicas(&elsewhere), 2);
    for server in &fleet.servers {
        assert_eq!(real_writes(server), 0);
        assert_eq!(replicas(server), 2);
    }
}

// covers UP-100, UP-102: a member re-pointed while an earlier member is written stops the run
// before its own turn; the earlier write, already past its gate, stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_repointed_mid_run_stops_the_run_before_its_turn() {
    let fleet = Fleet::start(&[]).await;
    let elsewhere = FakeApiServer::start().await.unwrap();
    elsewhere.set_object(&deployments(), deployment("uid-elsewhere", 2));
    let action = FleetAction::Scale { to: 5 };
    let preview = fleet.preview(action.clone()).await;
    let hold = hold_patch(fleet.server("a"), &action);
    let run = tokio::spawn(
        fleet
            .core
            .handle
            .run_fleet(preview, FleetCancel::new(), |_| {}),
    );
    tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
    fleet.repoint_b(&elsewhere).await;
    hold.release();

    let report = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    let changed = FleetStatus::Skipped(FleetSkip::ConnectionChanged("b".to_owned()));
    assert_eq!(
        statuses(&report),
        [FleetStatus::Done, changed.clone(), changed]
    );
    assert_eq!(replicas(fleet.server("a")), 5);
    assert_eq!(all_writes(&elsewhere), 0, "nothing reached the new server");
    assert_eq!(real_writes(fleet.server("b")), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

// covers UP-100, UP-102: a member moved away and back shows the same URL, but is not the
// connection reviewed: its counters only go up, so the run's check stops the run all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_repointed_and_back_is_refused() {
    let fleet = Fleet::start(&[]).await;
    let elsewhere = FakeApiServer::start().await.unwrap();
    elsewhere.set_object(&deployments(), deployment("uid-elsewhere", 2));
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;

    fleet.repoint_b(&elsewhere).await;
    let original = fleet.server("b");
    let arrivals = original.arrivals().len();
    fleet.repoint_b(original).await;
    assert!(original.arrivals().len() > arrivals, "b reconnected");

    let report = fleet.run(preview).await;
    stopped_for_b(&statuses(&report));
    assert!(fleet.servers.iter().all(|s| real_writes(s) == 0));
    assert_eq!(all_writes(&elsewhere), 0);
}

// covers UP-100: the write gate stays the last check. A member re-pointed after the run's check
// let its turn start, while its write reads the object, is refused before the write is sent,
// and the run stops: moved away, and moved away and back alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_repointed_during_its_turn_is_refused_by_the_gate() {
    for back in [false, true] {
        let fleet = Fleet::start(&[]).await;
        let elsewhere = FakeApiServer::start().await.unwrap();
        elsewhere.set_object(&deployments(), deployment("uid-elsewhere", 2));
        let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
        let original = fleet.server("b");
        let hold = hold_read(original);
        let run = tokio::spawn(
            fleet
                .core
                .handle
                .run_fleet(preview, FleetCancel::new(), |_| {}),
        );
        // b's turn started, so the run's check passed; its write reads the object first.
        tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
        fleet.repoint_b(&elsewhere).await;
        if back {
            fleet.repoint_b(original).await;
        }
        hold.release();

        let report = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
        let results = statuses(&report);
        assert_eq!(results[0], FleetStatus::Done, "back {back}");
        assert!(
            is_connection_refusal(&results[1]),
            "back {back}: {results:?}"
        );
        assert_eq!(results[2], AFTER_FAILURE, "back {back}");
        assert_eq!(real_writes(original), 0, "back {back}");
        assert_eq!(replicas(original), 2, "back {back}");
        assert_eq!(all_writes(&elsewhere), 0, "back {back}");
        assert_eq!(real_writes(fleet.server("c")), 0, "back {back}");
    }
}

// covers UP-100: with a kubeconfig that can no longer be read, the definition is provisional, so
// the first member is refused and nothing is written anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provisional_definition_is_refused_and_stops_the_run() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    std::fs::write(&fleet.path, "not: [a kubeconfig").unwrap();

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert!(
        matches!(
            &results[0],
            FleetStatus::Failed(WriteError::KubeconfigUnreadable | WriteError::ConnectionChanged)
        ),
        "{results:?}"
    );
    assert_eq!(results[1..], [AFTER_FAILURE, AFTER_FAILURE]);
    assert!(fleet.servers.iter().all(|s| real_writes(s) == 0));
}

// covers UP-100, UP-54: a locked member is refused by the dry run and gets no request; left in,
// it keeps the run from starting anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_member_gets_no_write_and_keeps_the_run_from_starting() {
    let fleet = Fleet::start(&["b"]).await;
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    assert!(matches!(
        preview.entries()[1].refusal(),
        Some(WriteError::Refused(WriteRefusal::Protected { .. }))
    ));
    assert_eq!(all_writes(fleet.server("b")), 0, "not even a dry run");
    assert!(!preview.is_ready());

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert_eq!(results[0], NOT_STARTED);
    assert!(matches!(
        &results[1],
        FleetStatus::Failed(WriteError::Refused(WriteRefusal::Protected { .. }))
    ));
    assert_eq!(results[2], NOT_STARTED);
    assert!(fleet.servers.iter().all(|s| real_writes(s) == 0));
    assert_eq!(all_writes(fleet.server("b")), 0);
}

// covers UP-100, UP-54: a cluster locked after its dry run is refused: the preview grants nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_locked_after_its_dry_run_is_refused() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    assert!(preview.entries().iter().all(|e| e.refusal().is_none()));
    fleet.core.handle.lock("b");

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert_eq!(results[0], FleetStatus::Done);
    assert!(matches!(
        &results[1],
        FleetStatus::Failed(WriteError::Refused(WriteRefusal::Protected { .. }))
    ));
    assert_eq!(results[2], AFTER_FAILURE);
    assert_eq!(real_writes(fleet.server("b")), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

// covers UP-100: a spec changed after the dry run makes the review stale, even for a restart,
// whose patch tests nothing but the uid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_review_is_refused_and_stops_the_run() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let b = fleet.server("b");
    let mut changed = live(b);
    changed["spec"]["template"]["metadata"]["labels"] = json!({"release": "next"});
    b.set_object(&deployments(), changed);

    let report = fleet.run(preview).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Failed(WriteError::Conflict),
            AFTER_FAILURE,
        ]
    );
    assert_eq!(real_writes(b), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

// covers UP-100: a status update alone does not make a review stale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_update_does_not_make_a_review_stale() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let b = fleet.server("b");
    let mut updated = live(b);
    updated["status"] = json!({"observedGeneration": 2});
    b.set_object(&deployments(), updated);

    let report = fleet.run(preview).await;
    assert!(statuses(&report).iter().all(|s| *s == FleetStatus::Done));
}

// covers UP-100, #211: warnings are read from each cluster's live object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warnings_come_from_each_live_object() {
    let fleet = Fleet::start(&[]).await;
    let b = fleet.server("b");
    let mut managed = live(b);
    managed["metadata"]["labels"] = json!({
        FLUX_LABEL: "apps",
        "kustomize.toolkit.fluxcd.io/namespace": "flux-system",
    });
    b.set_object(&deployments(), managed);

    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    assert!(preview.entries()[0].warnings().is_empty());
    assert!(matches!(
        preview.entries()[1].warnings(),
        [WriteWarning::LikelyReverted(m)] if m.name == "apps"
    ));
}

// covers UP-100: a dropped cluster gets no write, and a cancel before the run sends none at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_cluster_and_a_cancelled_run_send_nothing() {
    let fleet = Fleet::start(&[]).await;
    let mut cancelled = fleet.preview(FleetAction::Scale { to: 5 }).await;
    assert!(cancelled.set_dropped("b", true));

    let cancel = FleetCancel::new();
    cancel.cancel();
    let report = fleet.core.handle.run_fleet(cancelled, cancel, |_| {}).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Skipped(FleetSkip::Cancelled),
            FleetStatus::Skipped(FleetSkip::Dropped),
            FleetStatus::Skipped(FleetSkip::Cancelled),
        ]
    );
    assert!(fleet.servers.iter().all(|s| real_writes(s) == 0));

    let mut preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    assert!(preview.set_dropped("b", true));
    let report = fleet.run(preview).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Dropped),
            FleetStatus::Done,
        ]
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #1442: the cluster put first is written first, and with a pause nothing else is written:
// going on takes a new preview, which reviews the others as they are by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_after_the_first_cluster_writes_no_other() {
    let fleet = Fleet::start(&[]).await;
    let order = |report: &FleetReport| -> Vec<String> {
        report.results.iter().map(|r| r.cluster.clone()).collect()
    };
    let writes = |fleet: &Fleet| ["a", "b", "c"].map(|name| real_writes(fleet.server(name)));
    let mut preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    assert!(preview.run_first("c"));
    preview.pause_after_first(true);
    let report = fleet.run(preview).await;
    assert_eq!(order(&report), ["c", "a", "b"]);
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Paused),
            FleetStatus::Skipped(FleetSkip::Paused),
        ]
    );
    assert_eq!(writes(&fleet), [0, 0, 1]);

    // Without the pause the run goes through, in the order asked for.
    let mut preview = fleet.preview(FleetAction::Scale { to: 4 }).await;
    assert!(preview.run_first("b"));
    let report = fleet.run(preview).await;
    assert_eq!(order(&report), ["b", "a", "c"]);
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    assert_eq!(writes(&fleet), [1, 1, 2]);
}

// covers UP-100: a change that lands after the last read refuses the write and stops the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_just_before_the_patch_stops_the_run() {
    for action in ACTIONS {
        let fleet = Fleet::start(&[]).await;
        let preview = fleet.preview(action.clone()).await;
        let (b, c) = (fleet.server("b"), fleet.server("c"));
        let hold = hold_patch(b, &action);
        let run = tokio::spawn(
            fleet
                .core
                .handle
                .run_fleet(preview, FleetCancel::new(), |_| {}),
        );
        tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
        let changed = change_image(b);
        hold.release();

        let report = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
        assert_eq!(
            statuses(&report),
            [
                FleetStatus::Done,
                FleetStatus::Failed(WriteError::Conflict),
                AFTER_FAILURE,
            ],
            "{action:?}"
        );
        assert_eq!(live(b), changed, "{action:?}");
        assert_eq!(stored_writes(b), 0, "{action:?}");
        assert_eq!(real_writes(c), 0, "{action:?}");
    }
}

// covers UP-100: the same change during a preview's dry run is that cluster's refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_just_before_the_dry_run_is_refused() {
    for action in ACTIONS {
        let fleet = Fleet::start(&[]).await;
        let b = fleet.server("b");
        let hold = hold_patch(b, &action);
        let plan = FleetPlan::new(action.clone(), object(), fleet.members.clone()).unwrap();
        let preview = tokio::spawn(fleet.core.handle.preview_fleet(plan));
        tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
        let changed = change_image(b);
        hold.release();

        let preview = tokio::time::timeout(WAIT, preview).await.unwrap().unwrap();
        assert_eq!(
            preview.entries()[1].refusal(),
            Some(&WriteError::Conflict),
            "{action:?}"
        );
        assert_eq!(live(b), changed, "{action:?}");
        assert_eq!(stored_writes(b), 0, "{action:?}");
    }
}

// covers UP-100: a name or namespace that is not one path segment is refused before any request,
// so a preview can never reach the object without its dry run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_is_not_a_path_segment_sends_nothing() {
    let fleet = Fleet::start(&[]).await;
    let object_requests = |server: &FakeApiServer| {
        server
            .arrivals()
            .iter()
            .filter(|r| r.path.contains("/deployments/"))
            .count()
    };
    let before: Vec<_> = fleet.servers.iter().map(object_requests).collect();
    let named = |namespace: &str, name: &str| FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some(namespace.to_owned()),
        name: name.to_owned(),
    };
    let mut objects: Vec<_> = ["web#x", "web?x=1", "web/scale", "web%23x", "..", "Web", ""]
        .into_iter()
        .map(|name| named("demo", name))
        .collect();
    objects.extend(
        ["demo#x", "demo?x=1", "demo/x", "demo.x"]
            .into_iter()
            .map(|namespace| named(namespace, NAME)),
    );
    for action in ACTIONS {
        for object in &objects {
            let plan = FleetPlan::new(action.clone(), object.clone(), fleet.members.clone());
            let refused = plan.is_err();
            if let Ok(plan) = plan {
                fleet.core.handle.preview_fleet(plan).await;
            }
            for server in &fleet.servers {
                assert_eq!(replicas(server), 2, "{object:?} changed the object");
                assert_eq!(real_writes(server), 0, "{object:?} lost its dry run");
            }
            assert!(refused, "{object:?}");
        }
    }
    let after: Vec<_> = fleet.servers.iter().map(object_requests).collect();
    assert_eq!(after, before, "no request for a refused name");
}

// covers UP-100: every write of a preview is a dry run, and no cluster's object changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_only_sends_dry_runs() {
    for action in ACTIONS {
        let fleet = Fleet::start(&[]).await;
        let before: Vec<_> = fleet.servers.iter().map(live).collect();
        let preview = fleet.preview(action.clone()).await;
        let refusals: Vec<_> = preview.entries().iter().map(|e| e.refusal()).collect();
        assert_eq!(refusals, [None; 3], "{action:?}");
        for (server, before) in fleet.servers.iter().zip(&before) {
            let writes = server.writes();
            assert_eq!(writes.len(), 1, "{action:?}");
            assert!(writes[0].query.contains("dryRun=All"), "{action:?}");
            assert_eq!(live(server), *before, "{action:?}");
        }
    }
}

// covers UP-100: the plan the app confirms leaves a locked member out, so it gets no request and
// the others still run, each heard as it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_member_left_out_of_the_plan_lets_the_others_run() {
    let fleet = Fleet::start(&["b"]).await;
    let mut preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    let will_run: Vec<bool> = preview.entries().iter().map(|e| e.will_run()).collect();
    assert_eq!(will_run, [true, false, true]);
    assert_eq!(preview.drop_refused(), ["b"]);

    let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let report = {
        let heard = heard.clone();
        fleet
            .core
            .handle
            .run_fleet(preview, FleetCancel::new(), move |result| {
                heard.lock().unwrap().push(result.clone())
            })
            .await
    };
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Dropped),
            FleetStatus::Done,
        ]
    );
    // Each member's end, heard after it was heard waiting for its rollout.
    let ends: Vec<_> = heard
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.status != FleetStatus::WaitingForRollout)
        .cloned()
        .collect();
    assert_eq!(ends, report.results);
    assert_eq!(all_writes(fleet.server("b")), 0, "not even a dry run");
    assert_eq!(replicas(fleet.server("b")), 2);
    assert_eq!(replicas(fleet.server("a")), 5);
    assert_eq!(replicas(fleet.server("c")), 5);
}

// covers UP-100: with a locked member left out and a failure on the next, the result says which
// member was refused, which failed and which was not tried, and nothing reaches the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_failure_after_a_refusal_reports_each_member() {
    let fleet = Fleet::start(&["a"]).await;
    let mut preview = fleet.preview(FleetAction::RolloutRestart).await;
    assert_eq!(preview.drop_refused(), ["a"]);
    let b = fleet.server("b");
    b.inject(
        Fault::status(500)
            .on(&deployments())
            .verb(Verb::Other)
            .times(1),
    );

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert_eq!(results[0], FleetStatus::Skipped(FleetSkip::Dropped));
    assert!(matches!(results[1], FleetStatus::Unclear(_)), "{results:?}");
    assert_eq!(results[2], AFTER_FAILURE);
    assert_eq!(all_writes(fleet.server("a")), 0);
    assert_eq!(stored_writes(b), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

/// A manifest for `web` with `replicas` and a label, as one cluster's copy would carry it: with
/// that cluster's uid, version and status, which the others must not get.
fn manifest(replicas: u32) -> FleetAction {
    let yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         uid: uid-elsewhere\n  resourceVersion: '999'\n  labels:\n    release: next\nspec:\n  \
         replicas: {replicas}\n  template:\n    metadata: {{}}\nstatus:\n  replicas: 7\n"
    );
    FleetAction::ApplyYaml {
        manifest: FleetManifest::new(yaml),
    }
}

// covers UP-101: one manifest is dry-run on every cluster, replacing the object where it exists
// and creating it where it does not, then applied on each in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_is_dry_run_per_cluster_then_creates_or_replaces_on_each() {
    let fleet = Fleet::start_with(
        &[],
        Options {
            accept_creates: true,
            rollouts: Rollouts::Started,
            ..Options::default()
        },
    )
    .await;
    let c = fleet.server("c");
    assert!(c.remove_object(&deployments(), Some("demo"), NAME));

    let preview = fleet.preview(manifest(4)).await;
    let creates: Vec<Option<bool>> = preview
        .entries()
        .iter()
        .map(|e| e.edit().map(|edit| edit.creates()))
        .collect();
    assert_eq!(creates, [Some(false), Some(false), Some(true)]);
    let a = &preview.entries()[0];
    assert!(a.edit().unwrap().after().contains("release: next"));
    assert!(a.edit().unwrap().before().contains("uid-0"));
    assert!(preview.is_ready());
    for server in &fleet.servers {
        assert_eq!(real_writes(server), 0, "a dry run stores nothing");
        assert_eq!(all_writes(server), 1);
    }
    assert!(c.object(&deployments(), Some("demo"), NAME).is_none());

    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    for (index, name) in NAMES.iter().enumerate() {
        until_waiting(&mut heard, name).await;
        let server = fleet.server(name);
        if index == 0 {
            // The reads of the object since the replacement.
            let reads = || {
                server
                    .arrivals()
                    .into_iter()
                    .skip_while(|r| r.method != http::Method::PUT || r.parsed_query().dry_run)
                    .filter(|r| r.verb == Verb::Get && r.path.ends_with("/deployments/web"))
                    .count()
            };
            let polled = |count: usize| async move {
                while reads() < count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            // A second read after the replacement proves the wait saw the unobserved change.
            tokio::select! {
                result = heard.recv() => panic!("the run advanced before a rolled out: {result:?}"),
                result = tokio::time::timeout(WAIT, polled(2)) => result.expect("a's rollout is polled"),
            }
            // Healthy, but for the generation before the write: not this change rolling out.
            let mut previous = live(server);
            let generation = previous["metadata"]["generation"].as_i64().unwrap();
            previous["status"] = json!({
                "observedGeneration": generation - 1,
                "replicas": 4, "updatedReplicas": 4, "availableReplicas": 4,
                "conditions": [{"type": "Progressing", "status": "True",
                    "reason": "NewReplicaSetAvailable"}],
            });
            server.set_object(&deployments(), previous);
            let after = reads();
            tokio::select! {
                result = heard.recv() => panic!("the run advanced on an earlier generation: {result:?}"),
                result = tokio::time::timeout(WAIT, polled(after + 2)) => result.expect("a's rollout is polled"),
            }
            // Observed, with most of its replicas still unavailable: not rolled out either.
            let mut observed = live(server);
            observed["status"] = json!({
                "observedGeneration": observed["metadata"]["generation"].clone(),
                "replicas": 4, "updatedReplicas": 4, "availableReplicas": 1,
            });
            server.set_object(&deployments(), observed);
            let after = reads();
            tokio::select! {
                result = heard.recv() => panic!("the run advanced on observation alone: {result:?}"),
                result = tokio::time::timeout(WAIT, polled(after + 2)) => result.expect("a's rollout is polled"),
            }
        }
        assert_eq!(stored_writes(server), 1);
        for later in &NAMES[index + 1..] {
            assert_eq!(
                real_writes(fleet.server(later)),
                0,
                "before {name} rolls out"
            );
        }
        server.finish_rollout(&deployments(), Some("demo"), NAME);
    }
    let report = run.await.unwrap();
    assert_eq!(ends(&report), [const { FleetStatus::RolledOut }; 3]);
    for (index, server) in fleet.servers.iter().enumerate() {
        let object = live(server);
        assert_eq!(object["spec"]["replicas"], 4);
        assert_eq!(object["metadata"]["labels"]["release"], "next");
        assert_ne!(object["metadata"]["uid"], "uid-elsewhere");
        if index < 2 {
            assert_eq!(
                object["metadata"]["uid"],
                format!("uid-{index}"),
                "replaced"
            );
        }
        assert_eq!(real_writes(server), 1, "sent once");
    }
}

// covers UP-101: a cluster whose dry run failed keeps the run from starting until it is left
// out; left out, it gets nothing and the others run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_apply_dry_run_blocks_the_run_until_it_is_left_out() {
    let fleet = Fleet::start_creating(&[]).await;
    let b = fleet.server("b");
    b.inject(
        Fault::status(422)
            .on(&deployments())
            .verb(Verb::Other)
            .times(1),
    );
    let preview = fleet.preview(manifest(4)).await;
    assert!(matches!(
        preview.entries()[1].refusal(),
        Some(WriteError::Rejected(_))
    ));
    assert_eq!(preview.unresolved(), ["b"]);
    assert!(!preview.is_ready());

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert_eq!(results[0], NOT_STARTED);
    assert!(matches!(results[1], FleetStatus::Failed(_)), "{results:?}");
    assert_eq!(results[2], NOT_STARTED);
    assert!(fleet.servers.iter().all(|s| real_writes(s) == 0));

    b.inject(
        Fault::status(422)
            .on(&deployments())
            .verb(Verb::Other)
            .times(1),
    );
    let mut preview = fleet.preview(manifest(4)).await;
    assert_eq!(preview.drop_refused(), ["b"]);
    let writes_at_b = all_writes(b);
    let report = fleet.run(preview).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Dropped),
            FleetStatus::Done,
        ]
    );
    assert_eq!(
        all_writes(b),
        writes_at_b,
        "nothing reached the cluster left out"
    );
    assert_eq!(replicas(b), 2);
    assert_eq!(replicas(fleet.server("c")), 4);
}

// covers UP-101, UP-54: a locked member is refused an apply and a delete before any request,
// even a dry run, and the others run once it is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_member_is_refused_an_apply_and_a_delete() {
    for action in [manifest(4), FleetAction::Delete] {
        let fleet = Fleet::start_creating(&["b"]).await;
        let b = fleet.server("b");
        let mut preview = fleet.preview(action.clone()).await;
        assert!(
            matches!(
                preview.entries()[1].refusal(),
                Some(WriteError::Refused(WriteRefusal::Protected { .. }))
            ),
            "{action:?}"
        );
        assert_eq!(all_writes(b), 0, "not even a dry run: {action:?}");
        assert_eq!(preview.drop_refused(), ["b"]);
        let report = fleet.run(preview).await;
        assert_eq!(
            statuses(&report),
            [
                FleetStatus::Done,
                FleetStatus::Skipped(FleetSkip::Dropped),
                FleetStatus::Done,
            ],
            "{action:?}"
        );
        assert_eq!(all_writes(b), 0, "{action:?}");
        assert_eq!(replicas(b), 2, "{action:?}");
        assert_eq!(live(b)["metadata"]["uid"], "uid-1", "{action:?}");
    }
}

// covers UP-101: the first failure of an apply stops the run, and the clusters after it are not
// tried and get no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_failed_apply_stops_the_run() {
    let fleet = Fleet::start_creating(&[]).await;
    let preview = fleet.preview(manifest(4)).await;
    let (b, c) = (fleet.server("b"), fleet.server("c"));
    b.inject(
        Fault::status(500)
            .on(&deployments())
            .verb(Verb::Other)
            .times(1),
    );
    let arrivals_at_c = c.arrivals().len();
    let writes_at_b = all_writes(b);

    let report = fleet.run(preview).await;
    let results = statuses(&report);
    assert_eq!(results[0], FleetStatus::Done);
    assert!(matches!(results[1], FleetStatus::Unclear(_)), "{results:?}");
    assert_eq!(results[2], AFTER_FAILURE);
    assert_eq!(replicas(fleet.server("a")), 4);
    assert_eq!(replicas(b), 2);
    assert_eq!(all_writes(b), writes_at_b + 1, "not retried");
    assert_eq!(c.arrivals().len(), arrivals_at_c, "nothing reached c");
    assert_eq!(replicas(c), 2);
}

// covers UP-101: an object created on a cluster after its review (where the apply was to create
// it) is a conflict: the create is refused and stops the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_created_after_the_review_stops_the_apply() {
    let fleet = Fleet::start_creating(&[]).await;
    let a = fleet.server("a");
    assert!(a.remove_object(&deployments(), Some("demo"), NAME));
    let preview = fleet.preview(manifest(4)).await;
    assert!(preview.entries()[0].edit().unwrap().creates());
    a.set_object(&deployments(), deployment("uid-new", 3));

    let report = fleet.run(preview).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Failed(WriteError::Conflict),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
    assert_eq!(replicas(a), 3, "the object someone else made stays");
    assert!(fleet.servers.iter().all(|s| stored_writes(s) == 0));
}

// covers UP-101: an object changed after its apply review is a conflict at its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_changed_after_the_review_stops_the_apply() {
    let fleet = Fleet::start_creating(&[]).await;
    let preview = fleet.preview(manifest(4)).await;
    let b = fleet.server("b");
    let changed = change_image(b);

    let report = fleet.run(preview).await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Failed(WriteError::Conflict),
            AFTER_FAILURE,
        ]
    );
    assert_eq!(live(b), changed);
    assert_eq!(replicas(fleet.server("c")), 2);
}

// covers UP-101: a delete is dry-run on every cluster, bound to each one's uid, then deletes
// each in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_is_dry_run_per_cluster_then_deletes_each() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::Delete).await;
    for entry in preview.entries() {
        assert_eq!(entry.refusal(), None, "{}", entry.cluster());
        assert_eq!(entry.change(), Some(&ResourceChange::Delete));
    }
    for server in &fleet.servers {
        let writes = server.writes();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].is_dry_run(), "{:?}", writes[0].query);
        assert!(server.object(&deployments(), Some("demo"), NAME).is_some());
    }

    let report = fleet.run(preview).await;
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    for server in &fleet.servers {
        assert!(server.object(&deployments(), Some("demo"), NAME).is_none());
        assert_eq!(real_writes(server), 1, "sent once");
    }
}

// covers #1153: a fleet delete says what it takes with it on each member, read live there as a
// delete of one object reads it; a count a member refuses is said as not read, for that member
// only. The preview writes nothing beyond its dry runs, and a restart reads no such counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_delete_counts_what_each_member_takes_with_it() {
    let fleet = Fleet::start(&[]).await;
    fleet.server("b").inject(
        Fault::forbidden()
            .on(&Gvr::core("configmaps"))
            .verb(Verb::List),
    );
    let namespace = FleetObject {
        kind: KindId::namespaces(),
        namespace: None,
        name: "demo".to_owned(),
    };
    let plan = FleetPlan::new(FleetAction::Delete, namespace, fleet.members.clone()).unwrap();
    let preview = fleet.core.handle.preview_fleet(plan).await;
    for entry in preview.entries() {
        assert_eq!(entry.refusal(), None, "{}", entry.cluster());
        let BlastRadius::Namespace(held) = entry.blast() else {
            panic!("{}: {:?}", entry.cluster(), entry.blast());
        };
        let count = |kind: &str| held.iter().find(|h| h.kind == kind).unwrap().count.clone();
        assert!(
            matches!(count("Pods"), Ok(Count { n, .. }) if n > 0),
            "{}: {:?}",
            entry.cluster(),
            count("Pods")
        );
        let configmaps = count("ConfigMaps");
        match entry.cluster() {
            "b" => assert_eq!(configmaps, Err(Gap::Forbidden)),
            cluster => assert!(configmaps.is_ok(), "{cluster}: {configmaps:?}"),
        }
    }
    for server in &fleet.servers {
        assert!(server.writes().iter().all(|w| w.is_dry_run()));
    }

    let restart = fleet.preview(FleetAction::RolloutRestart).await;
    for entry in restart.entries() {
        assert_eq!(entry.blast(), &BlastRadius::None, "{}", entry.cluster());
    }
}

// covers #1405: a fleet scale says, under each member alone, the HPA or KEDA ScaledObject that will
// set another count there, and that a member's autoscalers could not be read, as a scale of one
// object does. The reads fail no member, and the preview writes nothing beyond its dry runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_scale_names_each_members_autoscalers() {
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let options = Options {
        fixtures: fixtures.path().to_owned(),
        ..finished()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    fleet.server("a").set_object(
        &hpas,
        json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web-hpa", "namespace": "demo", "uid": "uid-hpa",
                         "resourceVersion": "100"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": NAME},
                "minReplicas": 2,
                "maxReplicas": 6,
            },
        }),
    );
    fleet.server("b").set_object(
        &scaled_objects(),
        json!({
            "apiVersion": "keda.sh/v1alpha1",
            "kind": "ScaledObject",
            "metadata": {"name": "web-scaler", "namespace": "demo", "uid": "uid-scaler",
                         "resourceVersion": "100"},
            "spec": {"scaleTargetRef": {"name": NAME}, "maxReplicaCount": 10},
        }),
    );
    fleet
        .server("c")
        .inject(Fault::forbidden().on(&hpas).verb(Verb::List));

    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;
    type Found = Result<Vec<(AutoscalerKind, String, HoldState)>, Gap>;
    let found = |cluster: &str| -> (Found, Found) {
        let entry = preview
            .entries()
            .iter()
            .find(|e| e.cluster() == cluster)
            .unwrap();
        assert_eq!(entry.refusal(), None, "{cluster}");
        let BlastRadius::Scale {
            to: 5,
            autoscalers,
            scaled_objects: Some(scaled),
        } = entry.blast()
        else {
            panic!("{cluster}: {:?}", entry.blast());
        };
        let named = |read: &Result<Vec<flint_core::blast_radius::Autoscaler>, Gap>| {
            read.clone().map(|found| {
                found
                    .into_iter()
                    .map(|a| (a.kind, a.name, a.state))
                    .collect()
            })
        };
        (named(autoscalers), named(scaled))
    };
    let range = HoldState::Range {
        now: ReplicaRange { min: 2, max: 6 },
        saved: None,
    };
    let hpa = (
        AutoscalerKind::HorizontalPodAutoscaler,
        "web-hpa".to_owned(),
        range,
    );
    let scaler = (
        AutoscalerKind::ScaledObject,
        "web-scaler".to_owned(),
        HoldState::Scaling,
    );
    assert_eq!(found("a"), (Ok(vec![hpa]), Ok(vec![])));
    assert_eq!(found("b"), (Ok(vec![]), Ok(vec![scaler])));
    assert_eq!(found("c"), (Err(Gap::Forbidden), Ok(vec![])));
    for server in &fleet.servers {
        assert!(server.writes().iter().all(|w| w.is_dry_run()));
    }
    let report = fleet.run(preview).await;
    assert!(statuses(&report).iter().all(|s| *s == FleetStatus::Done));
}

/// A change made to a member's object between its review and the run.
type Change = fn(&FakeApiServer);

// covers UP-101: a member whose object changed (its spec or only its status), went away, or was
// deleted and made again since the review stops the delete there, and nothing is deleted after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_stops_where_the_object_changed_or_vanished_since_the_review() {
    let changes: [(&str, Change); 4] = [
        ("spec", |server| {
            change_image(server);
        }),
        ("status", |server| {
            let mut updated = live(server);
            updated["metadata"]["resourceVersion"] = json!("102");
            updated["status"] = json!({"observedGeneration": 2});
            server.set_object(&deployments(), updated);
        }),
        ("vanished", |server| {
            assert!(server.remove_object(&deployments(), Some("demo"), NAME));
        }),
        ("replaced", |server| {
            server.set_object(&deployments(), deployment("uid-again", 2));
        }),
    ];
    for (what, change) in changes {
        let fleet = Fleet::start(&[]).await;
        let preview = fleet.preview(FleetAction::Delete).await;
        let (b, c) = (fleet.server("b"), fleet.server("c"));
        change(b);
        let report = fleet.run(preview).await;
        let results = statuses(&report);
        assert_eq!(results[0], FleetStatus::Done, "{what}");
        assert!(
            matches!(
                results[1],
                FleetStatus::Failed(WriteError::Conflict | WriteError::Gone)
            ),
            "{what}: {results:?}"
        );
        assert_eq!(results[2], AFTER_FAILURE, "{what}");
        assert_eq!(real_writes(b), 0, "{what}");
        assert_eq!(real_writes(c), 0, "{what}");
        assert!(
            c.object(&deployments(), Some("demo"), NAME).is_some(),
            "{what}"
        );
    }
}

// covers UP-101: a change that lands between a delete's last read and its request is refused by
// the server: the request names the uid and version reviewed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_just_before_the_delete_stops_the_run() {
    let fleet = Fleet::start(&[]).await;
    let preview = fleet.preview(FleetAction::Delete).await;
    let (b, c) = (fleet.server("b"), fleet.server("c"));
    let (fault, hold) = Fault::hold();
    b.inject(fault.on(&deployments()).verb(Verb::Other).times(1));
    let run = tokio::spawn(
        fleet
            .core
            .handle
            .run_fleet(preview, FleetCancel::new(), |_| {}),
    );
    tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
    let changed = change_image(b);
    hold.release();

    let report = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Failed(WriteError::Conflict),
            AFTER_FAILURE,
        ]
    );
    assert_eq!(live(b), changed);
    assert_eq!(stored_writes(b), 0);
    assert_eq!(real_writes(c), 0);
}

// covers UP-101: an apply keeps each member's own owners where it replaces the object, and sets
// none where it creates it: another cluster's owner uid would have its collector delete it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_keeps_each_members_owners_and_sends_none_from_elsewhere() {
    let fleet = Fleet::start_creating(&[]).await;
    let a = fleet.server("a");
    let mut owned = live(a);
    owned["metadata"]["ownerReferences"] =
        json!([{"apiVersion": "v1", "kind": "ConfigMap", "name": "owner", "uid": "owner-a"}]);
    a.set_object(&deployments(), owned);
    let c = fleet.server("c");
    assert!(c.remove_object(&deployments(), Some("demo"), NAME));
    let FleetAction::ApplyYaml { manifest } = manifest(4) else {
        unreachable!()
    };
    let elsewhere = manifest.as_str().replace(
        "  labels:",
        "  ownerReferences:\n  - {apiVersion: v1, kind: ConfigMap, name: owner, uid: owner-elsewhere}\n  labels:",
    );
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new(elsewhere),
    };

    let preview = fleet.preview(action).await;
    assert!(preview.is_ready());
    let report = fleet.run(preview).await;
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    assert_eq!(live(a)["metadata"]["ownerReferences"][0]["uid"], "owner-a");
    assert!(live(fleet.server("b"))["metadata"]["ownerReferences"].is_null());
    assert!(live(c)["metadata"]["ownerReferences"].is_null());
    assert_eq!(replicas(a), 4);
}

// covers UP-101: a Service applied across the set keeps each member's own cluster IP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_apply_keeps_each_members_cluster_ip() {
    let services = Gvr::core("services");
    let fleet = Fleet::start_creating(&[]).await;
    for (index, server) in fleet.servers.iter().enumerate() {
        let ip = format!("10.0.0.{}", index + 1);
        server.set_object(
            &services,
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {"name": NAME, "namespace": "demo", "uid": format!("svc-{index}"),
                             "resourceVersion": "100"},
                "spec": {"clusterIP": ip, "clusterIPs": [ip], "ports": [{"port": 80}]},
            }),
        );
    }
    let yaml = format!(
        "apiVersion: v1\nkind: Service\nmetadata:\n  name: {NAME}\n  namespace: demo\nspec:\n  \
         clusterIP: 10.9.9.9\n  clusterIPs: [10.9.9.9]\n  ports:\n  - port: 8080\n"
    );
    let plan = FleetPlan::new(
        FleetAction::ApplyYaml {
            manifest: FleetManifest::new(yaml),
        },
        FleetObject {
            kind: KindId::new("", "services"),
            namespace: Some("demo".to_owned()),
            name: NAME.to_owned(),
        },
        fleet.members.clone(),
    )
    .unwrap();
    let preview = fleet.core.handle.preview_fleet(plan).await;
    for entry in preview.entries() {
        assert_eq!(entry.refusal(), None, "{}", entry.cluster());
    }
    let report = fleet.run(preview).await;
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    for (index, server) in fleet.servers.iter().enumerate() {
        let service = server.object(&services, Some("demo"), NAME).unwrap();
        assert_eq!(
            service["spec"]["clusterIP"],
            format!("10.0.0.{}", index + 1)
        );
        assert_eq!(service["spec"]["ports"][0]["port"], 8080);
    }
}

// covers UP-101: the selected row's member is reviewed against the object shown there, by uid:
// one deleted and made again under that name since is refused, and an apply does not create
// it again where it went away. The other members match by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_selected_member_is_bound_to_the_object_it_shows() {
    for action in [FleetAction::Delete, manifest(4)] {
        let fleet = Fleet::start_creating(&[]).await;
        let b = fleet.server("b");
        b.set_object(&deployments(), deployment("uid-again", 2));
        let plan = FleetPlan::new(action.clone(), object(), fleet.members.clone())
            .unwrap()
            .with_shown_uid("b", "uid-1")
            .unwrap();
        let preview = fleet.core.handle.preview_fleet(plan).await;
        assert_eq!(preview.entries()[0].refusal(), None, "{action:?}");
        assert_eq!(
            preview.entries()[1].refusal(),
            Some(&WriteError::Replaced),
            "{action:?}"
        );
        assert_eq!(preview.entries()[2].refusal(), None, "{action:?}");
        assert_eq!(all_writes(b), 0, "not even a dry run: {action:?}");
    }

    let fleet = Fleet::start_creating(&[]).await;
    let b = fleet.server("b");
    assert!(b.remove_object(&deployments(), Some("demo"), NAME));
    let plan = FleetPlan::new(manifest(4), object(), fleet.members.clone())
        .unwrap()
        .with_shown_uid("b", "uid-1")
        .unwrap();
    let preview = fleet.core.handle.preview_fleet(plan).await;
    assert_eq!(preview.entries()[1].refusal(), Some(&WriteError::Gone));
    assert_eq!(all_writes(b), 0, "not created again");
    assert!(matches!(
        FleetPlan::new(FleetAction::Delete, object(), fleet.members.clone())
            .unwrap()
            .with_shown_uid("elsewhere", "uid-1"),
        Err(flint_core::fleet::FleetPlanError::NotAMember(_))
    ));
}

/// Waits until the run says `cluster` is waiting for its rollout.
async fn until_waiting(
    heard: &mut tokio::sync::mpsc::UnboundedReceiver<FleetResult>,
    cluster: &str,
) {
    tokio::time::timeout(WAIT, async {
        while let Some(result) = heard.recv().await {
            if result.cluster == cluster && result.status == FleetStatus::WaitingForRollout {
                return;
            }
        }
        panic!("the run ended before {cluster} waited for its rollout");
    })
    .await
    .expect("the run waits for the rollout");
}

const STALLED: &str = "ReplicaSet \"web-7d4b9c\" has timed out progressing.";

fn ends(report: &FleetReport) -> Vec<FleetStatus> {
    report.results.iter().map(|r| r.status.clone()).collect()
}

/// A fleet of `kind` objects in place of the Deployments, on servers that finish a rollout at
/// once, with `on_delete`'s members updated `OnDelete` and the others rolling.
async fn workloads(kind: &str, plural: &str, on_delete: &[&str]) -> (Fleet, Gvr) {
    let fleet = Fleet::start_with(&[], finished()).await;
    let gvr = Gvr::new("apps", "v1", plural);
    for (index, (name, server)) in NAMES.iter().zip(&fleet.servers).enumerate() {
        assert!(server.remove_object(&deployments(), Some("demo"), NAME));
        let mut object = deployment(&format!("uid-{index}"), 2);
        object["kind"] = json!(kind);
        object["metadata"]["generation"] = json!(1);
        let strategy = if on_delete.contains(name) {
            "OnDelete"
        } else {
            "RollingUpdate"
        };
        object["spec"]["updateStrategy"] = json!({"type": strategy});
        server.set_object(&gvr, object);
    }
    (fleet, gvr)
}

fn restart_plan(fleet: &Fleet, plural: &str) -> FleetPlan {
    let object = FleetObject {
        kind: KindId::new("apps", plural),
        ..object()
    };
    FleetPlan::new(FleetAction::RolloutRestart, object, fleet.members.clone())
        .unwrap()
        .with_rollout_timeout(WAIT)
}

const WORKLOADS: [(&str, &str); 2] = [("StatefulSet", "statefulsets"), ("DaemonSet", "daemonsets")];

// covers #892: a restart would be accepted on a workload updated OnDelete and replace no pod, so
// its preview refuses that member and nothing is sent to it; left out, the others run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_on_delete_restart_is_refused_in_the_preview() {
    for (kind, plural) in WORKLOADS {
        let (fleet, _) = workloads(kind, plural, &["b"]).await;
        let mut preview = fleet
            .core
            .handle
            .preview_fleet(restart_plan(&fleet, plural))
            .await;
        assert_eq!(preview.unresolved(), ["b"], "{kind}");
        let refusal = preview.entries()[1].refusal().map(ToString::to_string);
        assert!(
            refusal
                .as_deref()
                .is_some_and(|why| why.contains("its pods change only when deleted")),
            "{kind}: {refusal:?}"
        );
        assert!(!preview.is_ready());
        assert_eq!(
            all_writes(fleet.server("b")),
            0,
            "{kind}: not even a dry run"
        );

        assert_eq!(preview.drop_refused(), ["b"]);
        let report = fleet.run(preview).await;
        assert_eq!(
            ends(&report),
            [
                FleetStatus::RolledOut,
                FleetStatus::Skipped(FleetSkip::Dropped),
                FleetStatus::RolledOut,
            ],
            "{kind}"
        );
        assert_eq!(all_writes(fleet.server("b")), 0, "{kind}");
    }
}

// covers #892: a workload switched to OnDelete after its preview is not restarted either; the run
// stops there with nothing stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workload_switched_to_on_delete_after_the_preview_is_not_restarted() {
    for (kind, plural) in WORKLOADS {
        let (fleet, gvr) = workloads(kind, plural, &[]).await;
        let preview = fleet
            .core
            .handle
            .preview_fleet(restart_plan(&fleet, plural))
            .await;
        assert!(preview.is_ready(), "{kind}");
        let a = fleet.server("a");
        let mut switched = a.object(&gvr, Some("demo"), NAME).unwrap();
        switched["spec"]["updateStrategy"] = json!({"type": "OnDelete"});
        a.set_object(&gvr, switched);

        let report = fleet.run(preview).await;
        assert_eq!(
            ends(&report),
            [
                FleetStatus::Failed(WriteError::Conflict),
                AFTER_FAILURE,
                AFTER_FAILURE,
            ],
            "{kind}"
        );
        assert_eq!(real_writes(a), 0, "{kind}");
        assert_eq!(real_writes(fleet.server("b")), 0, "{kind}");
    }
}

// covers #871: each member's rollout finishes before the next member is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_waits_for_each_rollout_before_the_next_cluster() {
    for action in [FleetAction::RolloutRestart, FleetAction::Scale { to: 5 }] {
        let fleet = Fleet::start_rolling().await;
        let preview = fleet.preview(action.clone()).await;
        let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
        for (index, name) in NAMES.iter().enumerate() {
            until_waiting(&mut heard, name).await;
            let server = fleet.server(name);
            assert_eq!(real_writes(server), 1, "{action:?} on {name}");
            for later in &NAMES[index + 1..] {
                let writes = real_writes(fleet.server(later));
                assert_eq!(writes, 0, "{action:?}: nothing before {name} rolls out");
            }
            server.finish_rollout(&deployments(), Some("demo"), NAME);
        }
        let report = run.await.unwrap();
        assert_eq!(
            ends(&report),
            [const { FleetStatus::RolledOut }; 3],
            "{action:?}"
        );
    }
}

// covers #871: a rollout the controller gives up on fails its member and stops the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_rollout_stops_the_run() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    until_waiting(&mut heard, "a").await;
    fleet
        .server("a")
        .fail_rollout(&deployments(), Some("demo"), NAME, STALLED);

    let report = run.await.unwrap();
    assert_eq!(
        ends(&report),
        [
            FleetStatus::RolloutFailed(RolloutFailure::Failed(STALLED.to_owned())),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

// covers #871: a rollout that does not finish in time fails its member and stops the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_that_does_not_finish_in_time_stops_the_run() {
    let fleet = Fleet::start_rolling().await;
    let timeout = Duration::from_millis(1500);
    let preview = fleet
        .preview_waiting(FleetAction::Scale { to: 5 }, timeout)
        .await;

    let report = fleet.run(preview).await;
    assert_eq!(
        ends(&report),
        [
            FleetStatus::RolloutFailed(RolloutFailure::TimedOut(timeout)),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
    assert_eq!(replicas(fleet.server("a")), 5);
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #1465: an object read back that does not say how its rollout stands is not a finished
// rollout: the run stops, and says that this one is not confirmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_that_cannot_be_judged_stops_the_run() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    until_waiting(&mut heard, "a").await;
    let a = fleet.server("a");
    let mut unreadable = live(a);
    unreadable["status"] = serde_json::json!({"replicas": "many"});
    a.set_object(&deployments(), unreadable);
    let results = ends(&tokio::time::timeout(WAIT, run).await.unwrap().unwrap());
    assert!(
        matches!(
            &results[0],
            FleetStatus::RolloutFailed(RolloutFailure::Unread(error))
                if error.to_string().contains("does not say how the rollout stands")
        ),
        "{results:?}"
    );
    assert_eq!(results[1..], [AFTER_FAILURE, AFTER_FAILURE]);
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #871: a spec changed again while the rollout is awaited (a GitOps revert, say) is not
// taken for this change rolling out: the member fails and the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_superseded_while_waiting_stops_the_run() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    until_waiting(&mut heard, "a").await;
    let a = fleet.server("a");
    // Once the wait has read the object as written.
    let reads = || {
        a.arrivals()
            .iter()
            .filter(|r| r.method == http::Method::GET && r.path.ends_with("/deployments/web"))
            .count()
    };
    let before = reads();
    tokio::time::timeout(WAIT, async {
        while reads() == before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the wait reads the object");
    let mut reverted = live(a);
    let generation = reverted["metadata"]["generation"].as_i64().unwrap();
    reverted["metadata"]["generation"] = json!(generation + 1);
    reverted["spec"]["template"]["metadata"] = json!({});
    a.set_object(&deployments(), reverted);
    a.finish_rollout(&deployments(), Some("demo"), NAME);

    let report = run.await.unwrap();
    assert_eq!(
        ends(&report),
        [
            FleetStatus::RolloutFailed(RolloutFailure::Superseded),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
}

/// Holds the next `GET` of the object on `server`.
fn hold_read(server: &FakeApiServer) -> RequestHold {
    let (fault, hold) = Fault::hold();
    server.inject(
        fault
            .on(&deployments())
            .verb(Verb::Get)
            .named(NAME)
            .times(1),
    );
    hold
}

/// A new image, as a controller or GitOps would write.
fn new_image(object: &mut Value) {
    object["spec"]["template"]["spec"] = json!({"containers": [{"name": "app", "image": "next"}]});
}

/// Another replica count, as an autoscaler would write.
fn autoscaled(object: &mut Value) {
    object["spec"]["replicas"] = json!(3);
}

/// Runs `action` and, on `a`, lets `passed` reads of the object after the write go, then has a
/// controller `change` its spec again (rolled out at once) before the next read is answered.
async fn changed_after_the_write(
    action: FleetAction,
    passed: usize,
    change: fn(&mut Value),
) -> Vec<FleetStatus> {
    changed_after_the_write_with(action, passed, change, Cancel::No).await
}

/// Whether and when [`changed_after_the_write_with`] cancels the run.
#[derive(Clone, Copy, PartialEq)]
enum Cancel {
    No,
    /// While the read is held, then waits for the run to end before letting it go.
    WhileHeld,
    /// While the read is held, then lets it go at once.
    BeforeTheAnswer,
}

/// [`changed_after_the_write`], with the run cancelled while that read is held as `cancels`
/// says.
async fn changed_after_the_write_with(
    action: FleetAction,
    passed: usize,
    change: fn(&mut Value),
    cancels: Cancel,
) -> Vec<FleetStatus> {
    let cancel = FleetCancel::new();
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(action.clone()).await;
    let a = fleet.server("a");
    let write = hold_patch(a, &action);
    let (run, _heard) = fleet.start_run(preview, cancel.clone());
    tokio::time::timeout(WAIT, write.reached()).await.unwrap();
    // The write's own recheck has read the object: the next reads are after the write.
    let mut read = hold_read(a);
    write.release();
    for _ in 0..passed {
        tokio::time::timeout(WAIT, read.reached()).await.unwrap();
        let next = hold_read(a);
        read.release();
        read = next;
    }
    tokio::time::timeout(WAIT, read.reached()).await.unwrap();
    assert_eq!(stored_writes(a), 1, "{action:?}");
    let mut changed = live(a);
    change(&mut changed);
    let generation = changed["metadata"]["generation"].as_i64().unwrap();
    changed["metadata"]["generation"] = json!(generation + 1);
    changed["metadata"]["resourceVersion"] = json!("101");
    a.set_object(&deployments(), changed);
    a.finish_rollout(&deployments(), Some("demo"), NAME);
    if cancels == Cancel::BeforeTheAnswer {
        cancel.cancel();
        read.release();
    }
    let report = if cancels == Cancel::WhileHeld {
        // The cancel ends the run while the read is still held.
        cancel.cancel();
        let report = tokio::time::timeout(WAIT, run).await;
        read.release();
        report
            .expect("a cancel does not wait for the held read")
            .unwrap()
    } else {
        read.release();
        tokio::time::timeout(WAIT, run).await.unwrap().unwrap()
    };
    assert_eq!(real_writes(fleet.server("b")), 0, "{action:?}");
    ends(&report)
}

// covers #879: a change that lands after the fleet's write and before the wait's first read is
// not taken for the fleet's own change rolling out: the member fails and the run stops. A
// scale's `Scale` answer has no generation, so the scale reads the object once itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_before_the_first_wait_read_stops_the_run() {
    for (action, reads_by_the_write) in [
        (FleetAction::RolloutRestart, 0),
        (FleetAction::Scale { to: 5 }, 1),
    ] {
        assert_eq!(
            changed_after_the_write(action.clone(), reads_by_the_write, new_image).await,
            [
                FleetStatus::RolloutFailed(RolloutFailure::Superseded),
                AFTER_FAILURE,
                AFTER_FAILURE,
            ],
            "{action:?}"
        );
    }
}

// covers #879: a change that lands before a scale has read the generation it stored leaves that
// generation unknown: the member fails without taking the later one for its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_before_a_scale_reads_its_generation_stops_the_run() {
    let results = changed_after_the_write(FleetAction::Scale { to: 5 }, 0, new_image).await;
    assert_eq!(
        results,
        [
            FleetStatus::RolloutFailed(RolloutFailure::Unread(WriteError::Failed(
                "the cluster did not show which version of the object the change made".to_owned()
            ))),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
}

// covers #879: a scale that a mutating admission webhook puts back to the old count is neither
// taken for rolled out nor for superseded: the member fails, saying the cluster changed it, and
// the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scale_the_cluster_changes_stops_the_run() {
    let options = Options {
        rollouts: Rollouts::Finished,
        scale_webhook: Some(2),
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let a = fleet.server("a");
    let generation = live(a)["metadata"]["generation"].clone();
    let preview = fleet.preview(FleetAction::Scale { to: 5 }).await;

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    let results = ends(&report);
    assert_eq!(
        results[0],
        FleetStatus::Altered("the cluster did not keep the 5 replicas asked for".to_owned())
    );
    assert_eq!(results[1..], [AFTER_FAILURE, AFTER_FAILURE]);
    assert_eq!(stored_writes(a), 1);
    assert_eq!(replicas(a), 2);
    assert_eq!(
        live(a)["metadata"]["generation"],
        generation,
        "nothing changed"
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #879: an autoscaler that changes the count after the scale was stored, before the scale
// read the generation it made, supersedes the scale: the cluster kept the count sent, so it is
// not reported as altered, and the later count is not taken for this scale rolling out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_count_changed_after_a_scale_supersedes_it() {
    let results = changed_after_the_write(FleetAction::Scale { to: 5 }, 0, autoscaled).await;
    assert_eq!(
        results,
        [
            FleetStatus::RolloutFailed(RolloutFailure::Superseded),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
}

// covers #879: a cancel while a scale reads the generation it stored is reported as a cancel,
// not as the failure that read finds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_a_scale_reads_its_generation_is_a_cancel() {
    for cancel in [Cancel::WhileHeld, Cancel::BeforeTheAnswer] {
        let results =
            changed_after_the_write_with(FleetAction::Scale { to: 5 }, 0, autoscaled, cancel).await;
        assert_eq!(
            results,
            [
                FleetStatus::RolloutNotAwaited,
                FleetStatus::Skipped(FleetSkip::Cancelled),
                FleetStatus::Skipped(FleetSkip::Cancelled),
            ],
            "the answer comes {}",
            if cancel == Cancel::WhileHeld {
                "after the run ends"
            } else {
                "before"
            }
        );
    }
}

// covers #904: a cancel while the wait's first read is held is a cancel even when that read is
// then answered with an error, as it is when the answer finds the object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_before_a_failed_read_is_a_cancel() {
    // The wait also looks for a cancel every 100 ms while its read is out, which would end it
    // as cancelled without the read. The 404 is answered as soon as the run is cancelled, so the
    // failed read nearly always ends the wait first; several rounds leave that look no real
    // chance of deciding every one.
    for round in 0..3 {
        for action in [FleetAction::RolloutRestart, FleetAction::Scale { to: 5 }] {
            assert_eq!(
                cancelled_before_a_failed_read(&action).await,
                [
                    FleetStatus::RolloutNotAwaited,
                    FleetStatus::Skipped(FleetSkip::Cancelled),
                    FleetStatus::Skipped(FleetSkip::Cancelled),
                ],
                "round {round}: {action:?}"
            );
        }
    }
}

/// Runs `action` and holds the wait's first read on `a` until the run is cancelled, then answers
/// it with a 404. Returns how each member ended.
async fn cancelled_before_a_failed_read(action: &FleetAction) -> Vec<FleetStatus> {
    let cancel = FleetCancel::new();
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(action.clone()).await;
    let a = fleet.server("a");
    let write = hold_patch(a, action);
    let (run, _heard) = fleet.start_run(preview, cancel.clone());
    tokio::time::timeout(WAIT, write.reached()).await.unwrap();
    // The write's own recheck has read the object: the next read is the wait's.
    let read = hold_read(a);
    write.release();
    tokio::time::timeout(WAIT, read.reached()).await.unwrap();
    assert_eq!(stored_writes(a), 1, "{action:?}");
    // Gone, the held read is answered with a 404 once released.
    assert!(a.remove_object(&deployments(), Some("demo"), NAME));
    cancel.cancel();
    read.release();

    let report = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    let answered: Vec<_> = a
        .requests()
        .into_iter()
        .filter(|r| r.verb == Verb::Get && r.is_about(&deployments()))
        .filter_map(|r| r.status)
        .collect();
    assert_eq!(answered.last(), Some(&404), "{action:?}: {answered:?}");
    assert_eq!(real_writes(fleet.server("b")), 0, "{action:?}");
    ends(&report)
}

// covers #879: a scale's own read of the generation it stored is the wait's, so it ends at the
// plan's rollout timeout, while the read is still held, not at the request's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_read_after_a_scale_ends_at_the_rollout_timeout() {
    let fleet = Fleet::start_rolling().await;
    let timeout = Duration::from_millis(1500);
    let action = FleetAction::Scale { to: 5 };
    let preview = fleet.preview_waiting(action.clone(), timeout).await;
    let a = fleet.server("a");
    let write = hold_patch(a, &action);
    let (run, _heard) = fleet.start_run(preview, FleetCancel::new());
    tokio::time::timeout(WAIT, write.reached()).await.unwrap();
    let read = hold_read(a);
    write.release();
    tokio::time::timeout(WAIT, read.reached()).await.unwrap();

    let report = tokio::time::timeout(Duration::from_secs(10), run).await;
    read.release();
    let report = report.expect("the wait ends at its timeout").unwrap();
    assert_eq!(
        ends(&report),
        [
            FleetStatus::RolloutFailed(RolloutFailure::TimedOut(timeout)),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
}

// covers #879: an apply whose change a mutating admission webhook puts back leaves the old
// generation, whose pods are not this change's: the member fails, saying the cluster changed it,
// and the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_the_cluster_reverts_stops_the_run() {
    let options = Options {
        rollouts: Rollouts::Finished,
        revert_webhook: Some("/spec"),
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let a = fleet.server("a");
    let preview = fleet.preview(manifest(4)).await;

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(
        ends(&report),
        [altered("its spec"), AFTER_FAILURE, AFTER_FAILURE]
    );
    assert_eq!(stored_writes(a), 1);
    assert_eq!(replicas(a), 2, "the webhook put the count back");
    assert_eq!(real_writes(fleet.server("b")), 0);
}

/// A member whose write the cluster stored with `what` altered.
fn altered(what: &str) -> FleetStatus {
    FleetStatus::Altered(format!(
        "the cluster stored the change but altered {what} (an admission webhook?)"
    ))
}

// covers #879: an apply whose count a webhook puts back while its annotation stays still moves
// a Deployment's generation, but its spec is not the one reviewed: the member fails and the run
// stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_the_cluster_partly_reverts_stops_the_run() {
    let options = Options {
        rollouts: Rollouts::Finished,
        revert_webhook: Some("/spec/replicas"),
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let a = fleet.server("a");
    let yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         annotations:\n    note: next\nspec:\n  replicas: 5\n  template:\n    metadata: {{}}\n"
    );
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new(yaml),
    };
    let preview = fleet.preview(action).await;

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(
        ends(&report),
        [altered("its spec"), AFTER_FAILURE, AFTER_FAILURE]
    );
    assert_eq!(replicas(a), 2, "the webhook put the count back");
    assert_eq!(
        live(a)["metadata"]["generation"],
        2,
        "the annotation moved it"
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #904: an apply whose only change is an annotation, which a mutating admission webhook
// takes out on the write but not on the dry run, leaves the spec and generation alone, yet the
// cluster did not keep the change as reviewed: the member fails and the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_whose_annotation_the_cluster_strips_stops_the_run() {
    let options = Options {
        rollouts: Rollouts::Finished,
        revert_webhook: Some("/metadata/annotations"),
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    for server in &fleet.servers {
        let mut object = live(server);
        object["metadata"]["annotations"] = json!({"note": "kept"});
        server.set_object(&deployments(), object);
    }
    let a = fleet.server("a");
    let yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         annotations:\n    note: kept\n    added: next\nspec:\n  replicas: 2\n  template:\n    \
         metadata: {{}}\n"
    );
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new(yaml),
    };
    let preview = fleet.preview(action).await;
    assert!(preview.is_ready(), "{preview:?}");

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(
        ends(&report),
        [altered("annotation added"), AFTER_FAILURE, AFTER_FAILURE]
    );
    assert_eq!(stored_writes(a), 1);
    assert_eq!(
        live(a)["metadata"]["annotations"],
        json!({"note": "kept"}),
        "the webhook took the annotation out"
    );
    assert_eq!(live(a)["metadata"]["generation"], 1, "the spec is the same");
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #904: a kind without a rollout (a Service) whose annotation a mutating admission
// webhook takes out on the write fails too, saying what the cluster changed, and the run stops
// before the next cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_apply_the_cluster_alters_stops_the_run() {
    let services = Gvr::core("services");
    let options = Options {
        revert_webhook: Some("/metadata/annotations"),
        ..finished()
    };
    let fleet = Fleet::start_with(&[], options).await;
    for (index, server) in fleet.servers.iter().enumerate() {
        server.set_object(
            &services,
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {"name": NAME, "namespace": "demo", "uid": format!("svc-{index}"),
                             "resourceVersion": "100", "annotations": {"note": "kept"}},
                "spec": {"clusterIP": "10.0.0.1", "clusterIPs": ["10.0.0.1"],
                         "ports": [{"port": 80}]},
            }),
        );
    }
    let yaml = format!(
        "apiVersion: v1\nkind: Service\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         annotations:\n    note: kept\n    added: next\nspec:\n  ports:\n  - port: 80\n"
    );
    let plan = FleetPlan::new(
        FleetAction::ApplyYaml {
            manifest: FleetManifest::new(yaml),
        },
        FleetObject {
            kind: KindId::new("", "services"),
            namespace: Some("demo".to_owned()),
            name: NAME.to_owned(),
        },
        fleet.members.clone(),
    )
    .unwrap();
    let preview = fleet.core.handle.preview_fleet(plan).await;
    assert!(preview.is_ready(), "{preview:?}");

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(
        statuses(&report),
        [altered("annotation added"), AFTER_FAILURE, AFTER_FAILURE]
    );
    let a = fleet
        .server("a")
        .object(&services, Some("demo"), NAME)
        .unwrap();
    assert_eq!(a["metadata"]["annotations"], json!({"note": "kept"}));
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #904: a webhook that stamps every write with its own value, on an annotation the apply
// does not set, is not taken for the cluster altering the change: the run goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stamp_on_an_annotation_the_apply_does_not_set_rolls_out() {
    let options = Options {
        stamp_webhook: Some("stamped"),
        ..finished()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         annotations:\n    note: next\nspec:\n  replicas: 2\n  template:\n    metadata: {{}}\n"
    );
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new(yaml),
    };
    let preview = fleet.preview(action).await;
    assert!(preview.is_ready(), "{preview:?}");

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(statuses(&report), [const { FleetStatus::Done }; 3]);
    for server in &fleet.servers {
        let annotations = &live(server)["metadata"]["annotations"];
        assert_eq!(annotations["note"], "next");
        assert!(annotations["stamped"].is_string(), "{annotations}");
    }
}

// covers #879: a manifest that says what the cluster stores in other words (`1.5` cores for
// `1500m`, empty lists and maps) changes nothing, and is not taken for a change the cluster did
// not keep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_in_other_words_rolls_out() {
    let options = Options {
        rollouts: Rollouts::Finished,
        normalizes: true,
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let container = |cpu: Value| json!({"name": "app", "image": "web", "resources": {"requests": {"cpu": cpu}}});
    for server in &fleet.servers {
        let mut object = live(server);
        object["metadata"]["annotations"] = json!({"note": "kept"});
        object["spec"]["template"] = json!({"spec": {"containers": [container(json!("1500m"))]}});
        server.set_object(&deployments(), object);
    }
    let mut sent = container(json!(1.5));
    sent["args"] = json!([]);
    let yaml = format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {NAME}\n  namespace: demo\n  \
         annotations:\n    note: kept\nspec:\n  replicas: 2\n  template:\n    metadata:\n      labels: {{}}\n    spec:\n      \
         containers: [{sent}]\n"
    );
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new(yaml),
    };
    let preview = fleet.preview(action).await;
    assert!(preview.is_ready(), "{preview:?}");

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(ends(&report), [const { FleetStatus::RolledOut }; 3]);
    for server in &fleet.servers {
        assert_eq!(live(server)["metadata"]["generation"], 1, "nothing changed");
    }
}

// covers #879: a restart whose `restartedAt` a mutating admission webhook strips leaves the old
// generation, whose pods are not this restart's: the member fails, saying the cluster changed
// it, and the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_the_cluster_strips_stops_the_run() {
    let options = Options {
        rollouts: Rollouts::Finished,
        restart_webhook: true,
        ..Options::default()
    };
    let fleet = Fleet::start_with(&[], options).await;
    let a = fleet.server("a");
    let preview = fleet.preview(FleetAction::RolloutRestart).await;

    let report = tokio::time::timeout(WAIT, fleet.run(preview))
        .await
        .unwrap();
    assert_eq!(
        ends(&report),
        [
            FleetStatus::Altered(
                "the cluster did not keep the kubectl.kubernetes.io/restartedAt annotation the \
                 restart sets"
                    .to_owned()
            ),
            AFTER_FAILURE,
            AFTER_FAILURE,
        ]
    );
    assert_eq!(stored_writes(a), 1);
    assert_eq!(live(a)["metadata"]["generation"], 1, "nothing changed");
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers #871: a cancel while a rollout is awaited stops the run before the next member.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_waiting_stops_before_the_next_cluster() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let cancel = FleetCancel::new();
    let (run, mut heard) = fleet.start_run(preview, cancel.clone());
    until_waiting(&mut heard, "a").await;
    cancel.cancel();

    let report = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("a cancel ends the wait at once")
        .unwrap();
    assert_eq!(
        ends(&report),
        [
            FleetStatus::RolloutNotAwaited,
            FleetStatus::Skipped(FleetSkip::Cancelled),
            FleetStatus::Skipped(FleetSkip::Cancelled),
        ]
    );
    assert_eq!(real_writes(fleet.server("b")), 0);
    assert_eq!(real_writes(fleet.server("c")), 0);
}

// covers #871: a delete has no rollout, so the run moves on as soon as each delete is accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_does_not_wait_for_a_rollout() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::Delete).await;
    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    let report = run.await.unwrap();
    // covers #1465: only that each deletion was asked for is known.
    assert_eq!(ends(&report), [const { FleetStatus::DeletionRequested }; 3]);
    while let Ok(result) = heard.try_recv() {
        assert_ne!(result.status, FleetStatus::WaitingForRollout, "{result:?}");
    }
}

// covers #871: the wait reads through the gate the write went through, so a member re-pointed
// while its rollout is awaited fails its wait and stops the run, and no read of the object
// reaches the new server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_repointed_while_waiting_fails_its_wait() {
    let fleet = Fleet::start_rolling().await;
    let preview = fleet.preview(FleetAction::RolloutRestart).await;
    let (run, mut heard) = fleet.start_run(preview, FleetCancel::new());
    until_waiting(&mut heard, "a").await;
    fleet
        .server("a")
        .finish_rollout(&deployments(), Some("demo"), NAME);
    until_waiting(&mut heard, "b").await;
    let elsewhere = FakeApiServer::start().await.unwrap();
    elsewhere.set_object(&deployments(), deployment("uid-elsewhere", 2));
    fleet.repoint_b(&elsewhere).await;

    let report = run.await.unwrap();
    let results = ends(&report);
    assert_eq!(results[0], FleetStatus::RolledOut);
    assert!(
        matches!(
            &results[1],
            FleetStatus::RolloutFailed(RolloutFailure::Unread(error))
                if is_connection_refusal(&FleetStatus::Failed(error.clone()))
        ),
        "{results:?}"
    );
    assert_eq!(results[2], AFTER_FAILURE);
    let read_elsewhere = elsewhere.arrivals().iter().any(|a| {
        a.method == http::Method::GET && a.path.ends_with(&format!("/deployments/{NAME}"))
    });
    assert!(
        !read_elsewhere,
        "no read of the object reached the new server"
    );
    assert_eq!(real_writes(fleet.server("c")), 0);
}

/// Makes the next read of the object on `server` answer after `delay`.
fn delay_read(server: &FakeApiServer, delay: Duration) {
    server.inject(
        Fault::delay(delay)
            .on(&deployments())
            .verb(Verb::Get)
            .named(NAME)
            .times(1),
    );
}

/// The requests for the object that reached `server`.
fn object_requests(server: &FakeApiServer) -> usize {
    server
        .arrivals()
        .iter()
        .filter(|r| r.path.ends_with(&format!("/deployments/{NAME}")))
        .count()
}

// covers #882: members reviewed at once still come back in the set's order, though they finish
// in the reverse order: the first one is dry-run last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_keeps_the_set_order_when_members_answer_out_of_order() {
    for action in ACTIONS {
        let fleet = Fleet::start(&[]).await;
        delay_read(fleet.server("a"), Duration::from_millis(800));
        delay_read(fleet.server("b"), Duration::from_millis(400));
        let preview = fleet.preview(action.clone()).await;
        // The order the members' dry runs reached their servers.
        let mut finished = NAMES.map(|name| {
            let first = fleet.server(name).writes().first().map(|w| w.arrived);
            (first.expect("every member is dry-run"), name)
        });
        finished.sort();
        let finished = finished.map(|(_, name)| name);
        assert_eq!(
            finished,
            ["c", "b", "a"],
            "finished out of order: {action:?}"
        );
        let clusters: Vec<_> = preview.entries().iter().map(|e| e.cluster()).collect();
        assert_eq!(clusters, NAMES, "{action:?}");
        for entry in preview.entries() {
            assert_eq!(entry.refusal(), None, "{}: {action:?}", entry.cluster());
        }
        for server in &fleet.servers {
            assert_eq!(real_writes(server), 0, "{action:?}");
        }
    }
}

// covers #882: one slow member no longer delays the others: while its read is held, every other
// member is reviewed and dry-run, and three slow members take less than one after another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_member_does_not_delay_the_others() {
    let fleet = Fleet::start(&[]).await;
    let hold = hold_read(fleet.server("a"));
    let plan = FleetPlan::new(ACTIONS[1].clone(), object(), fleet.members.clone()).unwrap();
    let preview = tokio::spawn(fleet.core.handle.preview_fleet(plan));
    tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while all_writes(fleet.server("b")) == 0 || all_writes(fleet.server("c")) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("b and c are dry-run while a is held");
    assert_eq!(all_writes(fleet.server("a")), 0, "a is still held");
    hold.release();
    let preview = tokio::time::timeout(WAIT, preview).await.unwrap().unwrap();
    let clusters: Vec<_> = preview.entries().iter().map(|e| e.cluster()).collect();
    assert_eq!(clusters, NAMES);
    assert!(preview.entries().iter().all(|e| e.refusal().is_none()));

    let slow = Duration::from_millis(1500);
    for server in &fleet.servers {
        delay_read(server, slow);
    }
    let started = tokio::time::Instant::now();
    let preview = fleet.preview(ACTIONS[1].clone()).await;
    let took = started.elapsed();
    assert!(preview.entries().iter().all(|e| e.refusal().is_none()));
    assert!(took >= slow, "each member waited for its read: {took:?}");
    // One after another would take at least three times as long; the margin keeps a slow runner
    // from failing this.
    assert!(
        took < slow * 3,
        "the members were reviewed one after another: {took:?}"
    );
}

// covers #882: dropping a preview while its members are being reviewed stops every review there:
// no dry run, no write, and no further request for the object once the held reads are answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_preview_sends_no_writes_and_stops_its_reviews() {
    for action in ACTIONS {
        let fleet = Fleet::start(&[]).await;
        let holds: Vec<_> = fleet.servers.iter().map(hold_read).collect();
        let plan = FleetPlan::new(action.clone(), object(), fleet.members.clone()).unwrap();
        let preview = tokio::spawn(fleet.core.handle.preview_fleet(plan));
        // Every member is being reviewed at once.
        for hold in &holds {
            tokio::time::timeout(WAIT, hold.reached()).await.unwrap();
        }
        preview.abort();
        assert!(preview.await.unwrap_err().is_cancelled());
        let before: Vec<_> = fleet.servers.iter().map(object_requests).collect();
        for hold in &holds {
            hold.release();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after: Vec<_> = fleet.servers.iter().map(object_requests).collect();
        assert_eq!(after, before, "no request after the drop: {action:?}");
        for server in &fleet.servers {
            assert_eq!(all_writes(server), 0, "not even a dry run: {action:?}");
            assert_eq!(replicas(server), 2, "{action:?}");
        }
    }
}

// covers UP-103: a fleet action from Home's problem list admits its clusters as a cluster set's
// members are admitted, on the servers Home showed, without opening a set or connecting
// anything: the clusters already connected are reviewed and changed, one that is not is refused
// at its review, left out and sent nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_from_home_runs_where_connected_without_a_running_set() {
    let servers = [
        FakeApiServer::start_with(finished()).await.unwrap(),
        FakeApiServer::start_with(finished()).await.unwrap(),
        FakeApiServer::start_with(finished()).await.unwrap(),
    ];
    for (index, server) in servers.iter().enumerate() {
        server.set_object(&deployments(), deployment(&format!("uid-{index}"), 2));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kubeconfig");
    write_config(&path, &[&servers[0], &servers[1], &servers[2]]);
    let core = Core::start_on_context(dir, vec![path], Settings::default(), "a").await;
    // Selected one after the other, as from the sidebar: `a` stays connected.
    core.activate("b").await;
    for (name, server) in NAMES.iter().zip(&servers) {
        core.handle.unlock(name, &server.url());
    }
    let pins: Vec<ClusterPin> = NAMES
        .iter()
        .zip(&servers)
        .map(|(name, server)| ClusterPin::new(*name, server.url()))
        .collect();

    let admitted = core.handle.preview_running_set(pins).await.unwrap();
    assert!(admitted.left_out.is_empty(), "{:?}", admitted.left_out);
    assert_eq!(admitted.members.len(), 3);
    assert!(
        core.handle.running_set().await.is_empty(),
        "admitting opened no set"
    );
    let plan = FleetPlan::new(FleetAction::RolloutRestart, object(), admitted.members).unwrap();
    let mut preview = core.handle.preview_fleet(plan).await;
    assert_eq!(preview.drop_refused(), ["c"], "c is not connected");
    let report = core
        .handle
        .run_fleet(preview, FleetCancel::new(), |_| {})
        .await;
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Dropped),
        ]
    );
    assert_eq!(real_writes(&servers[0]), 1);
    assert_eq!(real_writes(&servers[1]), 1);
    assert_eq!(all_writes(&servers[2]), 0, "nothing reached c");
}

// covers UP-103: a cluster whose context moved to another server after Home showed it is not
// admitted on the server Home showed, so a fleet action from Home leaves it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_from_home_leaves_out_a_cluster_that_moved_since_home_showed_it() {
    let fleet = Fleet::start(&[]).await;
    let elsewhere = FakeApiServer::start_with(finished()).await.unwrap();
    let shown: Vec<ClusterPin> = NAMES
        .iter()
        .map(|name| ClusterPin::new(*name, fleet.server(name).url()))
        .collect();
    fleet.repoint_b(&elsewhere).await;

    let admitted = fleet.core.handle.preview_running_set(shown).await.unwrap();
    let members: Vec<&str> = admitted.members.iter().map(|m| m.context()).collect();
    assert_eq!(members, ["a", "c"]);
    let left: Vec<&str> = admitted
        .left_out
        .iter()
        .map(|l| l.context.as_str())
        .collect();
    assert_eq!(left, ["b"]);
    let plan = FleetPlan::new(FleetAction::RolloutRestart, object(), admitted.members).unwrap();
    let mut preview = fleet.core.handle.preview_fleet(plan).await;
    assert!(preview.drop_refused().is_empty());
    let report = fleet.run(preview).await;
    assert_eq!(statuses(&report), [FleetStatus::Done, FleetStatus::Done]);
    assert_eq!(all_writes(&elsewhere), 0);
    assert_eq!(real_writes(fleet.server("b")), 0);
}

// covers UP-103: the core admits a cluster for a fleet action from Home only on the connection
// Home drew it on. A context moved away and back at the same URL after Home drew it is a cluster
// Home never showed, even before the window catches up: admitted by its server alone it would
// pass, held to what Home drew it is left out as changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_from_home_is_admitted_only_on_the_connections_home_drew() {
    use flint_core::handle::LeftOutReason;
    let fleet = Fleet::start(&[]).await;
    let drawn = fleet.core.handle.connection_identities().await;
    let pins = || -> Vec<ClusterPin> {
        NAMES
            .iter()
            .map(|name| ClusterPin::new(*name, fleet.server(name).url()))
            .collect()
    };
    let with_drawn = || {
        pins()
            .into_iter()
            .map(|pin| {
                let connection = drawn.get(&pin.context).cloned();
                (pin, connection)
            })
            .collect::<Vec<_>>()
    };
    let admitted = fleet
        .core
        .handle
        .preview_running_set_drawn(with_drawn())
        .await
        .unwrap();
    assert_eq!(admitted.members.len(), 3, "{:?}", admitted.left_out);

    let elsewhere = FakeApiServer::start_with(finished()).await.unwrap();
    fleet.repoint_b(&elsewhere).await;
    fleet.repoint_b(fleet.server("b")).await;
    let by_server = fleet.core.handle.preview_running_set(pins()).await.unwrap();
    assert!(
        by_server.members.iter().any(|m| m.context() == "b"),
        "the same URL again passes a check by server alone: {:?}",
        by_server.left_out
    );

    let admitted = fleet
        .core
        .handle
        .preview_running_set_drawn(with_drawn())
        .await
        .unwrap();
    let members: Vec<&str> = admitted.members.iter().map(|m| m.context()).collect();
    assert_eq!(members, ["a", "c"]);
    let left: Vec<_> = admitted
        .left_out
        .iter()
        .map(|l| (l.context.as_str(), l.reason))
        .collect();
    assert_eq!(left, [("b", LeftOutReason::Changed)]);

    // One drawn with no connection is never admitted: with b changed, a alone is too few.
    let mut none_for_c = with_drawn();
    none_for_c[2].1 = None;
    let admitted = fleet
        .core
        .handle
        .preview_running_set_drawn(none_for_c)
        .await
        .unwrap();
    assert!(admitted.members.is_empty(), "{:?}", admitted.left_out);
    assert_eq!(all_writes(&elsewhere), 0);
}

// covers UP-103: a fleet plan from Home binds each cluster's review to the connection Home drew
// it on, in the core: one the core has on another connection at the same URL is refused before
// its review, with no dry run. Continue's plan is held the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_bound_to_a_drawn_connection_is_refused_once_it_changed() {
    let fleet = Fleet::start(&[]).await;
    let drawn = fleet.core.handle.connection_identities().await;
    let elsewhere = FakeApiServer::start_with(finished()).await.unwrap();
    fleet.repoint_b(&elsewhere).await;
    fleet.repoint_b(fleet.server("b")).await;
    let b = fleet.server("b");
    let before = all_writes(b);

    let mut plan = FleetPlan::new(
        FleetAction::Scale { to: 5 },
        object(),
        fleet.members.clone(),
    )
    .unwrap();
    for name in NAMES {
        plan = plan
            .with_drawn_connection(name, drawn[name].clone())
            .unwrap();
    }
    let preview = fleet.core.handle.preview_fleet(plan).await;
    assert_eq!(preview.entries()[0].refusal(), None);
    assert_eq!(
        preview.entries()[1].refusal(),
        Some(&WriteError::ConnectionChanged)
    );
    assert_eq!(preview.entries()[2].refusal(), None);
    assert_eq!(all_writes(b), before, "not even a dry run");
    assert!(matches!(
        FleetPlan::new(FleetAction::Delete, object(), fleet.members.clone())
            .unwrap()
            .with_drawn_connection("elsewhere", drawn["a"].clone()),
        Err(flint_core::fleet::FleetPlanError::NotAMember(_))
    ));
}

// covers UP-103: a fleet action from Home binds every cluster whose row showed the workload's
// uid to it, not only one: the same name deleted and created again on any of them is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_cluster_is_bound_to_the_uid_its_row_showed() {
    let fleet = Fleet::start(&[]).await;
    for name in ["b", "c"] {
        fleet
            .server(name)
            .set_object(&deployments(), deployment("uid-again", 2));
    }
    let plan = FleetPlan::new(FleetAction::RolloutRestart, object(), fleet.members.clone())
        .unwrap()
        .with_shown_uid("a", "uid-0")
        .unwrap()
        .with_shown_uid("b", "uid-1")
        .unwrap()
        .with_shown_uid("c", "uid-2")
        .unwrap();
    let preview = fleet.core.handle.preview_fleet(plan).await;
    assert_eq!(preview.entries()[0].refusal(), None);
    assert_eq!(preview.entries()[1].refusal(), Some(&WriteError::Replaced));
    assert_eq!(preview.entries()[2].refusal(), Some(&WriteError::Replaced));
    assert_eq!(all_writes(fleet.server("b")), 0);
    assert_eq!(all_writes(fleet.server("c")), 0);
}
