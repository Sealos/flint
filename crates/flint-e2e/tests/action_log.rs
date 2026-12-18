//! The local action log (UP-166, #1311): each kind of write leaves one entry once the cluster has
//! answered, whatever the answer, and so does each member of a fleet run. Against the fake API
//! server. No cluster needed.

use std::time::Duration;

use flint_core::action_log::{
    Action, DrainCounts, DryRun, Entry, FILE, Identity, Outcome, Rollout,
};
use flint_core::autoscaler_hold::HoldChange;
use flint_core::cronjob_suspend::SuspendChange;
use flint_core::fleet::{
    FleetAction, FleetCancel, FleetManifest, FleetObject, FleetPlan, FleetPreview,
};
use flint_core::handle::{AdmittedMember, MemberStatus};
use flint_core::karpenter_protect::{NODE_POOL_LABEL, ProtectChange};
use flint_core::rollout_follow::RolloutEnd;
use flint_core::rollout_undo::REVISION;
use flint_core::settings::ClusterPin;
use flint_core::write::{WriteError, WriteOutcome, WriteProposal, WriteTarget};
use flint_core::{KindId, Settings};
use flint_e2e::fake_api::{
    CONTEXT, FakeApiServer, FakePod, Fault, Gvr, Options, Rollouts, Verb, fixtures,
    write_kubeconfigs,
};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;
mod eso_support;

use core_support::{Core, WAIT, deployments};

const NAMESPACE: &str = "demo";
const NAME: &str = "web";
const NODE: &str = "node-1";
/// In the object's manifest, in a Secret's data and in what the fake server answers: never in the
/// log.
const PRIVATE: &str = "aHVudGVyMg==";

fn object(
    api_version: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
    rest: Value,
) -> Value {
    let mut object = json!({
        "apiVersion": api_version,
        "kind": kind,
        "metadata": {"name": name, "uid": format!("uid-{name}"), "resourceVersion": "500",
                     "generation": 1, "annotations": {"note": PRIVATE}},
    });
    if let Some(namespace) = namespace {
        object["metadata"]["namespace"] = json!(namespace);
    }
    for (key, value) in rest.as_object().unwrap() {
        object[key] = value.clone();
    }
    object
}

fn deployment() -> Value {
    object(
        "apps/v1",
        "Deployment",
        Some(NAMESPACE),
        NAME,
        json!({"spec": {"replicas": 1, "selector": {"matchLabels": {"app": NAME}},
                        "template": {"metadata": {"labels": {"app": NAME}}}}}),
    )
}

fn target(server: &FakeApiServer, gvr: &Gvr, namespace: Option<&str>, name: &str) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new(&gvr.group, &gvr.resource),
        namespace: namespace.map(str::to_owned),
        name: name.to_owned(),
        uid: None,
        resource_version: None,
    }
}

/// A core on a server with one object, and the write that changes it.
struct Case {
    server: FakeApiServer,
    gvr: Gvr,
    core: Core,
    target: WriteTarget,
}

impl Case {
    async fn new(options: Options, gvr: Gvr, object: Value) -> Case {
        let server = FakeApiServer::start_with(options).await.unwrap();
        let namespace = object["metadata"]["namespace"].as_str().map(str::to_owned);
        let name = object["metadata"]["name"].as_str().unwrap().to_owned();
        server.set_object(&gvr, object);
        let core = Core::start_with(&server, None, Settings::default()).await;
        let target = target(&server, &gvr, namespace.as_deref(), &name);
        Case {
            server,
            gvr,
            core,
            target,
        }
    }

    /// The object as the cluster has it now, as an editor opens it.
    fn live(&self) -> Value {
        self.server
            .object(
                &self.gvr,
                self.target.namespace.as_deref(),
                &self.target.name,
            )
            .expect("the object")
    }

    async fn deployment() -> Case {
        Case::new(Options::default(), deployments(), deployment()).await
    }

    async fn node() -> Case {
        let mut node = object("v1", "Node", None, NODE, json!({"spec": {}}));
        node["metadata"]["labels"] = json!({NODE_POOL_LABEL: "general"});
        Case::new(Options::default(), Gvr::core("nodes"), node).await
    }

    async fn run(&self, proposal: WriteProposal) -> Result<WriteOutcome, WriteError> {
        let review = self
            .core
            .handle
            .review_write(self.target.clone(), proposal)
            .await
            .expect("the review");
        assert_eq!(
            entries(&self.core).await.len(),
            self.logged_before(),
            "a review changes nothing, so it logs nothing"
        );
        self.core.handle.run_write(review.into_intent()).await
    }

    /// The writes that went out so far, dry runs aside: what the log should hold, one each.
    fn logged_before(&self) -> usize {
        self.server
            .writes()
            .iter()
            .filter(|w| !w.is_dry_run())
            .count()
    }

    /// Runs `proposal` and returns the one entry it added.
    async fn logs(&self, proposal: WriteProposal) -> Entry {
        let before = entries(&self.core).await.len();
        let outcome = self.run(proposal).await.expect("the write");
        let mut after = entries(&self.core).await;
        assert_eq!(after.len(), before + 1, "one entry for one write");
        let entry = after.remove(0);
        assert_eq!(Some(&entry.id), outcome.entry.as_ref());
        self.is_of_the_target(&entry);
        entry
    }

    fn is_of_the_target(&self, entry: &Entry) {
        assert_eq!(entry.cluster, CONTEXT);
        assert_eq!(
            entry.server.as_deref().map(|s| s.trim_end_matches('/')),
            Some(self.server.url().trim_end_matches('/'))
        );
        assert_eq!(entry.kind, self.target.kind.to_string());
        assert_eq!(entry.namespace, self.target.namespace);
        assert_eq!(entry.name, self.target.name);
        assert_eq!(entry.fleet, None);
    }
}

async fn entries(core: &Core) -> Vec<Entry> {
    let read = core.handle.read_action_log().await.unwrap();
    assert_eq!((read.unreadable, read.unsaved), (0, 0));
    let file = core.dir.path().join("config").join(FILE);
    if file.exists() {
        let text = std::fs::read_to_string(file).unwrap();
        assert!(!text.contains(PRIVATE), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }
    read.entries
}

/// What an entry says was done and how it went.
fn said(entry: &Entry) -> (Action, DryRun, Outcome) {
    (entry.action.clone(), entry.dry_run, entry.outcome.clone())
}

fn cron_jobs() -> Gvr {
    Gvr::new("batch", "v1", "cronjobs")
}

async fn cron_job() -> Case {
    let options = Options {
        accept_creates: true,
        ..Options::default()
    };
    let cron_job = object(
        "batch/v1",
        "CronJob",
        Some(NAMESPACE),
        "nightly",
        json!({"spec": {"schedule": "0 3 * * *", "jobTemplate": {"spec": {"template": {"spec": {
            "restartPolicy": "OnFailure",
            "containers": [{"name": "report", "image": "busybox",
                            "env": [{"name": "TOKEN", "value": PRIVATE}]}],
        }}}}}}),
    );
    Case::new(options, cron_jobs(), cron_job).await
}

// covers UP-166: an edit, and a create from a manifest. Their review is the server's dry run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_is_logged_without_its_manifest() {
    let case = Case::deployment().await;
    let mut edited = case.live();
    edited["spec"]["replicas"] = json!(3);
    edited["metadata"]["annotations"]["other"] = json!(PRIVATE);
    let entry = case
        .logs(WriteProposal::ApplyYaml {
            yaml: edited.to_string(),
        })
        .await;
    assert_eq!(
        said(&entry),
        (
            Action::Apply {
                creates: Some(false)
            },
            DryRun::Accepted,
            Outcome::Done
        )
    );
    assert!(entry.identity.is_some());
}

// covers UP-166: a create.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_is_logged_as_one() {
    let options = Options {
        accept_creates: true,
        ..Options::default()
    };
    let mut case = Case::new(options, deployments(), deployment()).await;
    case.target.name = "new".to_owned();
    let mut manifest = deployment();
    manifest["metadata"] = json!({"name": "new", "namespace": NAMESPACE,
                                  "annotations": {"note": PRIVATE}});
    let entry = case
        .logs(WriteProposal::ApplyManifest {
            yaml: manifest.to_string(),
        })
        .await;
    assert_eq!(
        said(&entry),
        (
            Action::Apply {
                creates: Some(true)
            },
            DryRun::Accepted,
            Outcome::Done
        )
    );
    let created = case
        .server
        .object(&deployments(), Some(NAMESPACE), "new")
        .unwrap();
    assert_eq!(entry.uid.as_deref(), created["metadata"]["uid"].as_str());
}

// covers UP-166: a Secret's edit, whose values are in no line of the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secrets_edit_is_logged_without_its_values() {
    let secret = object(
        "v1",
        "Secret",
        Some(NAMESPACE),
        "db",
        json!({"type": "Opaque", "data": {"password": "b2xk"}}),
    );
    let case = Case::new(Options::default(), Gvr::core("secrets"), secret).await;
    let mut edited = case.live();
    edited["data"]["password"] = json!(PRIVATE);
    let entry = case
        .logs(WriteProposal::ApplyYaml {
            yaml: edited.to_string(),
        })
        .await;
    assert_eq!(entry.outcome, Outcome::Done);
    assert_eq!(
        (entry.kind.as_str(), entry.name.as_str()),
        ("secrets", "db")
    );
    let stored = case
        .server
        .object(&Gvr::core("secrets"), Some(NAMESPACE), "db")
        .unwrap();
    assert_eq!(stored["data"]["password"], PRIVATE, "the write went out");
}

// covers UP-166: a delete has no dry run of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_is_logged() {
    let case = Case::deployment().await;
    let entry = case.logs(WriteProposal::Delete).await;
    assert_eq!(
        said(&entry),
        (Action::Delete, DryRun::NotRun, Outcome::Done)
    );
    assert_eq!(entry.uid.as_deref(), Some("uid-web"));
    assert!(!entry.rolls_out);
}

// covers UP-166: a scale, with the counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scale_is_logged_with_its_counts() {
    let case = Case::deployment().await;
    let entry = case.logs(WriteProposal::Scale { to: 4 }).await;
    let scale = Action::Scale {
        from: Some(1),
        to: 4,
    };
    assert_eq!(said(&entry), (scale, DryRun::NotRun, Outcome::Done));
}

// covers UP-166: a restart, and how its followed rollout ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_is_logged_with_how_its_rollout_ended() {
    let options = Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    };
    let case = Case::new(options, deployments(), deployment()).await;
    let handle = &case.core.handle;
    let review = handle
        .review_write(case.target.clone(), WriteProposal::RolloutRestart)
        .await
        .unwrap();
    let intent = review.into_intent();
    let follow = handle.rollout_follow(&intent, None).expect("it rolls out");
    let outcome = handle.run_write(intent).await.unwrap();

    let logged = entries(&case.core).await;
    assert_eq!(logged.len(), 1);
    assert_eq!(
        said(&logged[0]),
        (Action::RolloutRestart, DryRun::NotRun, Outcome::Done)
    );
    assert!(logged[0].rolls_out);
    assert_eq!(logged[0].rollout, None, "not ended yet");

    assert_eq!(follow.follow(&outcome, |_| {}).await, RolloutEnd::RolledOut);
    let logged = entries(&case.core).await;
    assert_eq!(logged.len(), 1, "the end is not an entry of its own");
    assert_eq!(logged[0].rollout, Some(Rollout::RolledOut));
}

// covers UP-166: cordon and uncordon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cordon_and_an_uncordon_are_logged() {
    let case = Case::node().await;
    for (proposal, action) in [
        (WriteProposal::Cordon, Action::Cordon),
        (WriteProposal::Uncordon, Action::Uncordon),
    ] {
        let entry = case.logs(proposal).await;
        assert_eq!(said(&entry), (action, DryRun::NotRun, Outcome::Done));
        assert_eq!(entry.namespace, None);
    }
}

// covers UP-166: a drain, with how many pods it evicted and left. One entry, however many
// requests it sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_is_logged_once_with_its_counts() {
    let case = Case::node().await;
    for name in ["free", "guarded"] {
        case.server.add_pod(FakePod::from_json(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name, "namespace": NAMESPACE, "uid": format!("uid-{name}"),
                "resourceVersion": "5002", "creationTimestamp": "2026-01-01T00:00:00Z",
                "labels": {},
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                                     "name": "owner", "uid": "uid-owner", "controller": true}],
            },
            "spec": {"nodeName": NODE, "containers": [{"name": "c", "image": "busybox:1.37.0"}]},
            "status": {"phase": "Running", "containerStatuses": [{
                "name": "c", "ready": true, "restartCount": 0, "image": "busybox:1.37.0",
                "imageID": "", "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}},
            }]},
        })));
    }
    case.server.inject(
        Fault::disruption_budget()
            .on(&Gvr::core("pods"))
            .named("guarded")
            .subresource("eviction"),
    );
    let entry = case
        .logs(WriteProposal::Drain {
            delete_emptydir_data: true,
            force: false,
        })
        .await;
    assert_eq!(
        said(&entry),
        (
            Action::Drain {
                delete_emptydir_data: true,
                force: false
            },
            DryRun::NotRun,
            Outcome::Partial { why: None }
        )
    );
    assert_eq!(
        entry.drain,
        Some(DrainCounts {
            evicted: 1,
            blocked: 1,
            ..DrainCounts::default()
        })
    );
}

// covers UP-166: hold, pause and resume an autoscaler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_autoscalers_hold_is_logged() {
    let hpa = object(
        "autoscaling/v2",
        "HorizontalPodAutoscaler",
        Some(NAMESPACE),
        NAME,
        json!({"spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": NAME},
            "minReplicas": 2, "maxReplicas": 8,
        }}),
    );
    let gvr = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    let case = Case::new(Options::default(), gvr, hpa).await;
    for (change, action) in [
        (
            HoldChange::Hold { replicas: 3 },
            Action::HoldAutoscaler { replicas: 3 },
        ),
        (HoldChange::Resume, Action::ResumeAutoscaler),
    ] {
        let entry = case.logs(WriteProposal::Autoscaler(change)).await;
        assert_eq!(said(&entry), (action, DryRun::Accepted, Outcome::Done));
    }
}

// covers UP-166: pause an autoscaler, which KEDA alone offers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_autoscalers_pause_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    // The fixtures with KEDA's group in place of the External Secrets operator's.
    eso_support::fixtures_with_operator(dir.path());
    let path = dir.path().join("discovery/apis.json");
    let mut groups = fixtures::read_json(&path).unwrap();
    *groups["items"].as_array_mut().unwrap().last_mut().unwrap() = json!({
        "metadata": {"name": "keda.sh"},
        "versions": [{"freshness": "Current", "version": "v1alpha1", "resources": [{
            "resource": "scaledobjects",
            "responseKind": {"group": "keda.sh", "kind": "ScaledObject", "version": "v1alpha1"},
            "scope": "Namespaced",
            "singularResource": "scaledobject",
            "verbs": ["delete", "get", "list", "patch", "create", "update", "watch"],
        }]}],
    });
    fixtures::write_json(&path, &groups).unwrap();
    let options = Options {
        fixtures: dir.path().to_owned(),
        ..Options::default()
    };
    let scaler = object(
        "keda.sh/v1alpha1",
        "ScaledObject",
        Some(NAMESPACE),
        NAME,
        json!({"spec": {"scaleTargetRef": {"name": NAME}, "maxReplicaCount": 10}}),
    );
    let gvr = Gvr::new("keda.sh", "v1alpha1", "scaledobjects");
    let case = Case::new(options, gvr, scaler).await;
    let entry = case
        .logs(WriteProposal::Autoscaler(HoldChange::Pause))
        .await;
    assert_eq!(
        said(&entry),
        (Action::PauseAutoscaler, DryRun::Accepted, Outcome::Done)
    );
}

// covers UP-166: protect a node from Karpenter, and remove that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nodes_protection_is_logged() {
    let case = Case::node().await;
    for (change, action) in [
        (ProtectChange::Protect, Action::ProtectNode),
        (ProtectChange::Unprotect, Action::UnprotectNode),
    ] {
        let entry = case.logs(WriteProposal::Disruption(change)).await;
        assert_eq!(said(&entry), (action, DryRun::Accepted, Outcome::Done));
    }
}

// covers UP-166: an ExternalSecret's refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_secrets_refresh_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    eso_support::fixtures_with_operator(dir.path());
    let options = Options {
        fixtures: dir.path().to_owned(),
        ..Options::default()
    };
    let gvr = Gvr::new(eso_support::GROUP, "v1", "externalsecrets");
    let secret = object(
        "external-secrets.io/v1",
        "ExternalSecret",
        Some(NAMESPACE),
        "api",
        json!({"spec": {"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h",
                        "target": {"name": "api-creds"}}}),
    );
    let case = Case::new(options, gvr, secret).await;
    let entry = case
        .logs(WriteProposal::RefreshExternalSecret { store: None })
        .await;
    assert_eq!(
        said(&entry),
        (
            Action::RefreshExternalSecret,
            DryRun::Accepted,
            Outcome::Done
        )
    );
}

// covers UP-166: suspend and resume a CronJob.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cron_jobs_suspension_is_logged() {
    let case = cron_job().await;
    for (change, action) in [
        (SuspendChange::Suspend, Action::SuspendCronJob),
        (SuspendChange::Resume, Action::ResumeCronJob),
    ] {
        let entry = case.logs(WriteProposal::Suspend(change)).await;
        assert_eq!(said(&entry), (action, DryRun::Accepted, Outcome::Done));
    }
}

// covers UP-166: a CronJob's trigger, with the name of the Job it made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cron_jobs_trigger_is_logged_with_its_job() {
    let case = cron_job().await;
    let entry = case.logs(WriteProposal::TriggerNow).await;
    let Action::TriggerCronJob { job } = &entry.action else {
        panic!("a trigger: {entry:?}");
    };
    assert!(
        case.server
            .object(&Gvr::new("batch", "v1", "jobs"), Some(NAMESPACE), job)
            .is_some(),
        "{job}"
    );
    assert_eq!(
        (entry.dry_run, &entry.outcome),
        (DryRun::Accepted, &Outcome::Done)
    );
}

// covers UP-166: a rollout's undo, with its revisions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undone_rollout_is_logged_with_its_revisions() {
    let template = |image: &str| {
        json!({"metadata": {"labels": {"app": NAME}},
               "spec": {"containers": [{"name": NAME, "image": image}]}})
    };
    let mut current = deployment();
    current["metadata"]["annotations"][REVISION] = json!("3");
    current["spec"]["template"] = template("web:3");
    let case = Case::new(Options::default(), deployments(), current).await;
    for revision in [2, 3] {
        let mut kept = object(
            "apps/v1",
            "ReplicaSet",
            Some(NAMESPACE),
            &format!("web-{revision}"),
            json!({"spec": {"replicas": 0, "template": template(&format!("web:{revision}"))}}),
        );
        kept["metadata"]["labels"] = json!({"app": NAME});
        kept["metadata"]["annotations"] = json!({REVISION: revision.to_string()});
        kept["metadata"]["ownerReferences"] = json!([{
            "apiVersion": "apps/v1", "kind": "Deployment", "name": NAME, "uid": "uid-web",
            "controller": true,
        }]);
        case.server
            .set_object(&Gvr::new("apps", "v1", "replicasets"), kept);
    }
    let entry = case.logs(WriteProposal::UndoRollout).await;
    let undo = Action::UndoRollout {
        from_revision: 3,
        to_revision: 2,
    };
    assert_eq!(said(&entry), (undo, DryRun::Accepted, Outcome::Done));
    assert!(entry.rolls_out);
}

// covers UP-166: what did not go through is logged as that, in Flint's words: refused by the
// gate before anything was sent, refused by the cluster, and left without an answer. The write
// answers what it did before there was a log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_did_not_go_through_is_logged_as_that() {
    let case = Case::deployment().await;
    let reviewed = || async {
        case.core
            .handle
            .review_write(case.target.clone(), WriteProposal::Scale { to: 4 })
            .await
            .unwrap()
            .into_intent()
    };
    let scale = |fault: Fault| {
        fault
            .on(&deployments())
            .verb(Verb::Other)
            .subresource("scale")
            .times(1)
    };

    let intent = reviewed().await;
    case.server.inject(scale(Fault::admission_denied(
        "policy.example",
        "password hunter2 is too short",
    )));
    case.core.handle.run_write(intent).await.unwrap_err();
    let refused = entries(&case.core).await.remove(0);
    assert!(
        matches!(&refused.outcome, Outcome::Failed { why } if why.contains("HTTP 4")),
        "{refused:?}"
    );

    let intent = reviewed().await;
    case.server.inject(scale(Fault::drop_connection()));
    case.core.handle.run_write(intent).await.unwrap_err();
    let lost = entries(&case.core).await.remove(0);
    assert!(matches!(lost.outcome, Outcome::Unclear { .. }), "{lost:?}");

    let intent = reviewed().await;
    let sent = case.logged_before();
    let mut replaced = case
        .server
        .object(&deployments(), Some(NAMESPACE), NAME)
        .unwrap();
    replaced["metadata"]["uid"] = json!("uid-another");
    case.server.set_object(&deployments(), replaced);
    let error = case.core.handle.run_write(intent).await.unwrap_err();
    let stopped = entries(&case.core).await;
    assert_eq!(
        stopped[0].outcome,
        Outcome::NotSent {
            why: error.to_string()
        }
    );
    assert_eq!(case.logged_before(), sent, "nothing was sent");
    assert_eq!(stopped.len(), 3);
    assert!(stopped.iter().all(|entry| !entry.rolls_out));
}

/// Quits as the app does, and checks that this keeps within its time.
async fn quit(core: &Core) {
    let began = std::time::Instant::now();
    core.handle.quit_action_log().await;
    let took = began.elapsed();
    assert!(took < Duration::from_millis(200), "{took:?}");
}

fn unknown() -> Outcome {
    Outcome::Unclear {
        why: "Flint quit before the cluster answered".to_owned(),
    }
}

// covers UP-166: quitting during a slow write neither waits for it nor stops it. It has one
// entry, whose outcome is unknown, also once the cluster does answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_under_way_at_quit_is_logged_once_as_unknown() {
    let case = Case::deployment().await;
    case.logs(WriteProposal::Scale { to: 4 }).await;
    let review = case
        .core
        .handle
        .review_write(case.target.clone(), WriteProposal::Scale { to: 5 })
        .await
        .unwrap();
    let (held, hold) = Fault::hold();
    case.server.inject(
        held.on(&deployments())
            .verb(Verb::Other)
            .subresource("scale"),
    );
    let write = tokio::spawn(case.core.handle.run_write(review.into_intent()));
    hold.reached().await;

    quit(&case.core).await;
    let logged = entries(&case.core).await;
    assert_eq!(logged.len(), 2);
    assert_eq!(logged[0].outcome, unknown());
    assert!(logged[0].identity.is_some());
    assert_eq!(logged[1].outcome, Outcome::Done);

    hold.release();
    write.await.unwrap().expect("the write was left alone");
    assert_eq!(case.live()["spec"]["replicas"], 5);
    assert_eq!(entries(&case.core).await, logged);
}

// covers UP-166: the log is there for a Flint started later, and goes on from there. An entry
// says which kubeconfig user it went out as.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_survives_a_restart() {
    let case = Case::deployment().await;
    case.logs(WriteProposal::Scale { to: 4 }).await;
    let first = entries(&case.core).await;
    let Case {
        server,
        gvr,
        core,
        target,
    } = case;
    let Core { handle, dir } = core;
    drop(handle);

    let kubeconfig = dir.path().join("kubeconfig");
    let text: Value =
        serde_saphyr::from_str(&std::fs::read_to_string(&kubeconfig).unwrap()).unwrap();
    let user = text["contexts"][0]["context"]["user"].as_str().unwrap();
    assert_eq!(
        first[0].identity,
        Some(Identity {
            user: Some(user.to_owned()),
            signed_in_as: None
        })
    );

    let core = Core::start_on(dir, vec![kubeconfig], Settings::default()).await;
    assert_eq!(entries(&core).await, first);
    let case = Case {
        server,
        gvr,
        core,
        target,
    };
    case.logs(WriteProposal::Scale { to: 5 }).await;
    assert_eq!(entries(&case.core).await[1..], first);
}

/// Three connected, unlocked clusters, each with the Deployment.
struct Fleet {
    core: Core,
    servers: Vec<FakeApiServer>,
    members: Vec<AdmittedMember>,
}

const MEMBERS: [&str; 3] = ["a", "b", "c"];

impl Fleet {
    async fn start() -> Fleet {
        let mut servers = Vec::new();
        for _ in MEMBERS {
            let server = FakeApiServer::start_with(Options {
                rollouts: Rollouts::Finished,
                ..Options::default()
            })
            .await
            .unwrap();
            server.set_object(&deployments(), deployment());
            servers.push(server);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kubeconfig");
        let contexts: Vec<_> = servers
            .iter()
            .zip(MEMBERS)
            .map(|(server, name)| (server, name, None))
            .collect();
        write_kubeconfigs(&path, &contexts).unwrap();
        let core = Core::start_on_context(dir, vec![path], Settings::default(), "a").await;
        let pins = MEMBERS
            .iter()
            .zip(&servers)
            .map(|(name, server)| ClusterPin::new(*name, server.url()))
            .collect();
        let members = core.handle.admit_running_set(pins).await.unwrap();
        for (name, server) in MEMBERS.iter().zip(&servers) {
            core.handle.unlock(name, &server.url());
        }
        let fleet = Fleet {
            core,
            servers,
            members,
        };
        tokio::time::timeout(WAIT, async {
            while !fleet.is_connected().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every member connects");
        fleet
    }

    async fn is_connected(&self) -> bool {
        let reports = self.core.handle.running_set().await;
        for name in MEMBERS {
            let live = reports
                .iter()
                .any(|r| r.cluster == name && r.status == MemberStatus::Live);
            if !live || self.core.handle.discovery(name).await.is_none() {
                return false;
            }
        }
        true
    }

    async fn preview(&self, action: FleetAction) -> FleetPreview {
        let object = FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some(NAMESPACE.to_owned()),
            name: NAME.to_owned(),
        };
        let plan = FleetPlan::new(action, object, self.members.clone())
            .unwrap()
            .with_rollout_timeout(WAIT);
        self.core.handle.preview_fleet(plan).await
    }

    /// Runs `preview` and returns what it logged, in the run's order.
    async fn logs(&self, preview: FleetPreview) -> Vec<Entry> {
        let before = entries(&self.core).await.len();
        self.core
            .handle
            .run_fleet(preview, FleetCancel::new(), |_| {})
            .await;
        let mut logged = entries(&self.core).await;
        logged.truncate(logged.len() - before);
        logged.sort_by_key(|entry| entry.fleet.as_ref().map(|fleet| fleet.turn));
        // Each member once, under one run.
        let clusters: Vec<_> = logged.iter().map(|e| e.cluster.as_str()).collect();
        assert_eq!(clusters, MEMBERS);
        for (index, entry) in logged.iter().enumerate() {
            let fleet = entry.fleet.as_ref().expect("a fleet's entry");
            assert_eq!((fleet.turn, fleet.of), (index + 1, MEMBERS.len()));
            assert_eq!(fleet.run, logged[0].fleet.as_ref().unwrap().run);
        }
        logged
    }
}

// covers UP-166: a fleet run logs every member: the ones changed, with their rollout, the one
// that failed and the ones it never reached. A preview alone logs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_run_logs_every_member() {
    let fleet = Fleet::start().await;
    let actions = [
        FleetAction::RolloutRestart,
        FleetAction::Scale { to: 5 },
        FleetAction::ApplyYaml {
            manifest: FleetManifest::new(manifest()),
        },
    ];
    for action in actions {
        let preview = fleet.preview(action.clone()).await;
        let logged = fleet.logs(preview).await;
        for entry in &logged {
            assert_eq!(entry.outcome, Outcome::Done, "{action:?}: {entry:?}");
            assert_eq!(entry.dry_run, DryRun::Accepted, "{action:?}");
            assert_eq!(entry.rollout, Some(Rollout::RolledOut), "{action:?}");
        }
    }

    let preview = fleet.preview(FleetAction::Scale { to: 7 }).await;
    fleet.servers[1].inject(
        Fault::status(403)
            .on(&deployments())
            .verb(Verb::Other)
            .subresource("scale")
            .times(1),
    );
    let logged = fleet.logs(preview).await;
    assert_eq!(logged[0].outcome, Outcome::Done);
    assert_eq!(logged[0].rollout, Some(Rollout::RolledOut));
    assert!(
        matches!(logged[1].outcome, Outcome::Failed { .. }),
        "{:?}",
        logged[1]
    );
    assert!(
        matches!(logged[2].outcome, Outcome::Skipped { .. }),
        "{:?}",
        logged[2]
    );

    let preview = fleet.preview(FleetAction::Delete).await;
    let logged = fleet.logs(preview).await;
    assert!(
        logged
            .iter()
            .all(|e| e.action == Action::Delete && e.outcome == Outcome::Done),
        "{logged:?}"
    );
}

// covers UP-166: quitting during a fleet run keeps the member done, and logs the one under way,
// and any begun before the process ends, as unknown. Each once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fleet_run_under_way_at_quit_is_logged_once_for_each_member() {
    let fleet = Fleet::start().await;
    let preview = fleet.preview(FleetAction::Scale { to: 7 }).await;
    let (held, hold) = Fault::hold();
    fleet.servers[1].inject(
        held.on(&deployments())
            .verb(Verb::Other)
            .subresource("scale"),
    );
    let run = fleet
        .core
        .handle
        .run_fleet(preview, FleetCancel::new(), |_| {});
    let run = tokio::spawn(run);
    hold.reached().await;

    quit(&fleet.core).await;
    let turns = |logged: Vec<Entry>| {
        let mut turns: Vec<_> = logged
            .into_iter()
            .map(|e| (e.fleet.unwrap().turn, e.outcome))
            .collect();
        turns.sort_by_key(|(turn, _)| *turn);
        turns
    };
    assert_eq!(
        turns(entries(&fleet.core).await),
        [(1, Outcome::Done), (2, unknown())]
    );

    hold.release();
    run.await.unwrap();
    assert_eq!(
        turns(entries(&fleet.core).await),
        [(1, Outcome::Done), (2, unknown()), (3, unknown())]
    );
}

fn manifest() -> String {
    let mut manifest = deployment();
    manifest["metadata"] = json!({"name": NAME, "namespace": NAMESPACE,
                                  "annotations": {"note": PRIVATE}});
    manifest["spec"]["replicas"] = json!(6);
    manifest.to_string()
}
