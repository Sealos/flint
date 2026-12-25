//! The bodies of the resource actions (UP-53): delete, scale, rollout restart, cordon, uncordon,
//! drain, an autoscaler's pause, hold and resume, a node's protection from Karpenter
//! disruption, an `ExternalSecret`'s refresh, a CronJob's suspension, and a CronJob's trigger,
//! which creates a Job from its template.
//!
//! Every request first asks the write gate ([`ActionGate::client`]) and never keeps the client,
//! so a drain stops at its next request once its cluster is locked. Each action names the object
//! the user reviewed by its uid (a `resourceVersion` would conflict with every status update of
//! a live workload or node): a conflict comes back as [`ActionError::Conflict`], for the review
//! to open again. Before an action runs, the live object is read again: another uid or GitOps
//! manager than the review saw is a conflict too. A fleet action also holds its write to the
//! `resourceVersion` of that read ([`Held`]), which a single-cluster action does not, for the
//! reason above, except a delete, an autoscaler's pause, a node's protection, a refresh and a
//! CronJob's suspension. A delete cannot be got back, so it removes only the version reviewed:
//! any change since, a status update too, is a conflict and a new review. A merge patch of
//! annotations (or of a CronJob's `spec.suspend`) has no test of its own, so it is bound to that
//! version, and even a status update between the read and the write is a conflict. A trigger
//! changes no object it read: it creates one Job, bound to the CronJob's template as reviewed
//! ([`cronjob_trigger::binding`]), and a name taken by then is a conflict. A Deployment's rollout
//! undo is bound to its pod template, revision and pause as reviewed
//! ([`rollout_undo::binding`]) and to the version of the run's own read. Nothing here retries.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::Pod;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, EvictParams, ListParams, PostParams,
    Preconditions,
};
use kube::client::Body;
use kube::core::Status;
use kube::{Client, Resource, ResourceExt as _};
use serde_json::{Value, json};

use crate::action_kinds::{self, ScalePaths};
use crate::action_log;
use crate::api_path::{self, PathError};
use crate::autoscaler_hold::{self, HoldChange, HoldState};
use crate::cluster::ClusterError;
use crate::cronjob_suspend::{self, SuspendChange};
use crate::cronjob_trigger::{self, JobManifest};
use crate::external_secrets::refresh;
use crate::gitops::{self, Identity, ManagedBy};
use crate::karpenter_protect::{self, ProtectChange};
use crate::protection::WriteRefusal;
use crate::read::{KindId, KindInfo};
use crate::redact;
use crate::rollout_undo::{self, UndoPlan};
use crate::write::{
    RequestGate, ResourceChange, Stored, WriteError, WriteOutcome, WriteProposal, WriteTarget,
    read_live,
};

/// How long one request of an action may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Who changed the object, as the API server records it.
const FIELD_MANAGER: &str = "flint";

/// The annotation `kubectl rollout restart` sets on a workload's pod template.
const RESTARTED_AT: &str = "kubectl.kubernetes.io/restartedAt";

/// The annotation the kubelet puts on a static pod's mirror, which the API cannot evict.
const MIRROR_POD: &str = "kubernetes.io/config.mirror";

/// The write gate, asked before each request of one action.
pub(crate) trait ActionGate: Send {
    /// A client for the next request, if the gate allows it now. Never keep it.
    fn client(&mut self) -> impl Future<Output = Result<Client, ActionError>> + Send;
}

impl ActionGate for RequestGate {
    async fn client(&mut self) -> Result<Client, ActionError> {
        RequestGate::client(self)
            .await
            .map_err(|error| match error {
                WriteError::Refused(refusal) => ActionError::Refused(refusal),
                WriteError::ConnectionChanged => ActionError::ConnectionChanged,
                WriteError::KubeconfigUnreadable => ActionError::KubeconfigUnreadable,
                refused @ (WriteError::CredentialChanged
                | WriteError::CredentialUnreadable
                | WriteError::IdentityUnverified
                | WriteError::IdentityUnavailable) => ActionError::Credential(refused),
                other => ActionError::Failed(other.to_string()),
            })
    }
}

/// `request`, bounded by [`REQUEST_TIMEOUT`].
async fn timed<T>(request: impl Future<Output = Result<T, kube::Error>>) -> Result<T, ActionError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
        Ok(result) => result.map_err(ActionError::of),
        Err(_) => Err(ActionError::Failed(timed_out())),
    }
}

fn timed_out() -> String {
    format!(
        "the API server did not answer within {} s; the change may or may not have applied",
        REQUEST_TIMEOUT.as_secs()
    )
}

fn is_restartable(kind: &ApiResource) -> bool {
    action_kinds::restarts(&KindId::new(&kind.group, &kind.plural))
}

fn is_node(kind: &ApiResource) -> bool {
    kind.group.is_empty() && kind.plural == "nodes"
}

/// What `proposal` does to the live object, if its kind has that action. A scale reads its count
/// at `scale`, the paths [`current_scale_paths`] read for it; an undo reads its previous
/// revision from `replica_sets`, those [`replica_sets_of`] read.
pub(crate) fn review(
    kind: &KindInfo,
    live: &Value,
    proposal: WriteProposal,
    scale: Option<&ScalePaths>,
    replica_sets: Option<&[Value]>,
) -> Result<ResourceChange, WriteError> {
    let resource = &kind.resource;
    let refuse = |action: &str| {
        Err(WriteError::Rejected(format!(
            "{} cannot be {action}",
            resource.plural
        )))
    };
    match proposal {
        WriteProposal::Delete => Ok(ResourceChange::Delete),
        WriteProposal::Scale { to } => {
            let Some(paths) = scale.filter(|_| kind.scale_paths().is_some()) else {
                return refuse("scaled");
            };
            // The API's count is an `int32`: a larger one would be stored as another.
            if i32::try_from(to).is_err() {
                return Err(WriteError::Rejected(format!(
                    "{to} replicas is more than Kubernetes can keep"
                )));
            }
            // Where its `scale` subresource reads it: what the write tests.
            let from = paths
                .replicas(live)
                .ok_or_else(|| WriteError::Failed("the object has no replica count".to_owned()))?;
            Ok(ResourceChange::Scale { from, to })
        }
        WriteProposal::RolloutRestart if !is_restartable(resource) => refuse("restarted"),
        // It would be accepted, and no pod would restart.
        WriteProposal::RolloutRestart
            if live.pointer("/spec/paused").and_then(Value::as_bool) == Some(true) =>
        {
            Err(WriteError::Rejected(
                "this Deployment is paused: resume it before restarting it".to_owned(),
            ))
        }
        // Accepted too, and its pods keep the old template until each is deleted.
        WriteProposal::RolloutRestart if updates_on_delete(live) => {
            Err(WriteError::Rejected(format!(
                "this {} updates OnDelete: its pods change only when deleted",
                resource.kind
            )))
        }
        WriteProposal::RolloutRestart => Ok(ResourceChange::RolloutRestart),
        WriteProposal::Cordon | WriteProposal::Uncordon | WriteProposal::Drain { .. }
            if !is_node(resource) =>
        {
            refuse("cordoned or drained")
        }
        WriteProposal::Cordon => Ok(ResourceChange::Cordon),
        WriteProposal::Uncordon => Ok(ResourceChange::Uncordon),
        WriteProposal::Drain {
            delete_emptydir_data,
            force,
        } => Ok(ResourceChange::Drain {
            delete_emptydir_data,
            force,
        }),
        WriteProposal::Autoscaler(change) => {
            let Some(from) = autoscaler_hold::state(&kind.id(), live) else {
                return refuse("paused or held");
            };
            let workload = autoscaler_hold::workload(&kind.id(), live);
            if let Some(why) = autoscaler_hold::paused_by_status(change.action(), from, &workload) {
                return Err(WriteError::Rejected(format!(
                    "Nothing to change: it {why}."
                )));
            }
            if let Some(why) = autoscaler_hold::no_change(change, from) {
                return Err(WriteError::Rejected(format!("Nothing to change: {why}.")));
            }
            // A count past an `int32` or below the kind's least, a pause over an annotation whose
            // effect is not known, or an HPA whose saved hold can't be read or that KEDA runs.
            if let Some(why) = autoscaler_hold::invalid(&kind.id(), change, from) {
                return Err(WriteError::Rejected(why));
            }
            Ok(ResourceChange::Autoscaler {
                change,
                from,
                workload,
            })
        }
        WriteProposal::Disruption(_) if !is_node(resource) => refuse("protected from disruption"),
        WriteProposal::Disruption(change) => {
            let from = karpenter_protect::state(live);
            // A node Karpenter does not manage, or a change that does nothing.
            if let Some(why) = karpenter_protect::invalid(change, from) {
                return Err(WriteError::Rejected(why));
            }
            // Karpenter already replacing the node is said, not refused: the annotation is still
            // set, and the review and the outcome say it may not stop that.
            Ok(ResourceChange::Disruption {
                change,
                from,
                disrupting: karpenter_protect::is_disrupting(live),
            })
        }
        WriteProposal::RefreshExternalSecret { .. } if !refresh::is_external_secret(resource) => {
            refuse("refreshed")
        }
        WriteProposal::RefreshExternalSecret { store: Some(store) }
            if !refresh::reads_from(live, &store) =>
        {
            Err(WriteError::Rejected(format!(
                "it no longer reads from {} {}",
                store.kind().kind(),
                store.name
            )))
        }
        WriteProposal::RefreshExternalSecret { store } => {
            Ok(ResourceChange::RefreshExternalSecret {
                from: refresh::current(live),
                store,
            })
        }
        WriteProposal::Suspend(_) if !cronjob_suspend::is_cron_jobs(&kind.id()) => {
            refuse("suspended or resumed")
        }
        WriteProposal::Suspend(change) => {
            if let Some(why) = cronjob_suspend::invalid(change, live) {
                return Err(WriteError::Rejected(why));
            }
            Ok(ResourceChange::Suspend {
                change,
                starting_deadline: cronjob_suspend::starting_deadline(live),
                active_jobs: cronjob_suspend::active_jobs(live),
            })
        }
        WriteProposal::TriggerNow if !cronjob_suspend::is_cron_jobs(&kind.id()) => {
            refuse("triggered")
        }
        WriteProposal::TriggerNow => {
            let suffix = cronjob_trigger::suffix();
            let job = cronjob_trigger::job(&kind.resource.api_version, live, &suffix)
                .map_err(WriteError::Rejected)?;
            Ok(ResourceChange::TriggerNow {
                job,
                suspended: cronjob_suspend::suspended(live) == Some(true),
                active_jobs: cronjob_suspend::active_jobs(live),
                concurrency_policy: cronjob_trigger::concurrency_policy(live),
            })
        }
        WriteProposal::UndoRollout if !rollout_undo::is_deployments(&kind.id()) => {
            refuse("rolled back")
        }
        WriteProposal::UndoRollout => {
            let replica_sets = replica_sets
                .ok_or_else(|| WriteError::Failed("its ReplicaSets were not read".to_owned()))?;
            let plan = rollout_undo::plan(live, replica_sets).map_err(WriteError::Rejected)?;
            Ok(ResourceChange::UndoRollout { plan })
        }
        _ => refuse("changed this way"),
    }
}

/// Whether a StatefulSet or DaemonSet replaces its pods only when they are deleted.
fn updates_on_delete(live: &Value) -> bool {
    live.pointer("/spec/updateStrategy/type")
        .and_then(Value::as_str)
        == Some("OnDelete")
}

/// What a review saw, which the live objects must still say when the action runs. Its `Debug`
/// leaves out what it binds ([`Self::bound`]): a CronJob's template can hold environment values.
#[derive(Clone, Default)]
pub(crate) struct Reviewed {
    pub(crate) managed: Option<ManagedBy>,
    /// For a drain: the pods it would evict that a GitOps controller manages.
    pub(crate) pods: Vec<ManagedPod>,
    /// The object's `spec` as reviewed.
    pub(crate) spec: ReviewedSpec,
    /// Whether another `spec` than [`Self::spec`] makes this review stale.
    pub(crate) hold_spec: bool,
    /// For a scale: where the count was read, which its definition must still say.
    pub(crate) scale: Option<ScalePaths>,
    /// For a restart: the pod template's `restartedAt` as reviewed (`Some(None)`: none). Another
    /// one means a restart ran since, and this one would be a second.
    pub(crate) restarted_at: Option<Option<String>>,
    /// For an autoscaler's pause, hold or resume, a node's protection, a refresh, or a CronJob's
    /// suspension or trigger: the fields it binds to, exactly as reviewed
    /// ([`autoscaler_hold::binding`], [`karpenter_protect::binding`], [`refresh::binding`],
    /// [`cronjob_suspend::binding`], [`cronjob_trigger::binding`]). Any other value of them by the
    /// run is a conflict.
    pub(crate) bound: Option<Value>,
}

// By hand: `bound` can hold a CronJob's raw template, environment values and all.
impl std::fmt::Debug for Reviewed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reviewed")
            .field("managed", &self.managed)
            .field("pods", &self.pods)
            .field("spec", &self.spec)
            .field("hold_spec", &self.hold_spec)
            .field("scale", &self.scale)
            .field("restarted_at", &self.restarted_at)
            .field("bound", &self.bound.as_ref().map(|_| ".."))
            .finish()
    }
}

/// The `restartedAt` annotation of a workload's pod template.
pub(crate) fn restarted_at(live: &Value) -> Option<String> {
    live.pointer("/spec/template/metadata/annotations")
        .and_then(|a| a.get(RESTARTED_AT))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The replica paths a scale of `kind` uses now, if discovery gave it Scale: a built-in kind's,
/// and for a custom resource what its definition says when read again, whatever discovery read
/// before. A definition that cannot be read refuses the scale.
pub(crate) async fn current_scale_paths(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
) -> Result<ScalePaths, WriteError> {
    let refuse = || WriteError::Rejected(format!("{} cannot be scaled", kind.plural()));
    let known = kind.scale_paths().ok_or_else(refuse)?;
    if action_kinds::scales_built_in(&kind.id()) {
        return Ok(known);
    }
    let client = gate.client().await?;
    match action_kinds::definition_scale_paths(&client, &kind.resource, REQUEST_TIMEOUT).await {
        Ok(Some(read)) => Ok(read),
        Ok(None) => Err(refuse()),
        Err(_) => Err(WriteError::Failed(format!(
            "the definition of {} could not be read to confirm where it keeps its replica count",
            kind.plural()
        ))),
    }
}

/// Where an apply's review reads the replica count of `kind`, to tell whether it stops the
/// workload: a built-in kind's paths; for a custom resource whose discovery lists a `scale`
/// subresource, the paths its definition names now (as Scale reads them). `None` when that
/// definition could not be read, or names paths Flint can't read: the count is not known.
pub(crate) async fn apply_scale_paths(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
) -> Result<Option<ScalePaths>, WriteError> {
    if action_kinds::scales_built_in(&kind.id())
        || kind.scale == action_kinds::ScaleSubresource::Absent
    {
        return Ok(Some(ScalePaths::built_in()));
    }
    let client = gate.client().await?;
    // A definition that could not be read is no paths: the count is not known.
    let read = action_kinds::definition_scale_paths(&client, &kind.resource, REQUEST_TIMEOUT).await;
    Ok(read.unwrap_or_default())
}

/// The `apps/v1` ReplicaSets resource, which a Deployment's revisions are kept in.
fn replica_sets_resource() -> ApiResource {
    ApiResource {
        group: "apps".to_owned(),
        version: "v1".to_owned(),
        api_version: "apps/v1".to_owned(),
        kind: "ReplicaSet".to_owned(),
        plural: "replicasets".to_owned(),
    }
}

/// The ReplicaSets of the Deployment `live`'s namespace, narrowed by its `matchLabels`
/// ([`rollout_undo::selector`]), read through the gate for an undo's review. [`rollout_undo::plan`]
/// keeps only those it controls.
pub(crate) async fn replica_sets_of(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    target: &WriteTarget,
    live: &Value,
) -> Result<Vec<Value>, WriteError> {
    if !rollout_undo::is_deployments(&kind.id()) {
        return Err(WriteError::Rejected(format!(
            "{} cannot be rolled back",
            kind.plural()
        )));
    }
    let namespace = target
        .namespace
        .as_deref()
        .ok_or_else(|| WriteError::Failed("the Deployment has no namespace".to_owned()))?;
    let mut params = ListParams::default();
    if let Some(selector) = rollout_undo::selector(live) {
        params = params.labels(&selector);
    }
    let client = gate.client().await?;
    let api = Api::<DynamicObject>::namespaced_with(client, namespace, &replica_sets_resource());
    let listed = timed(api.list(&params)).await?;
    listed
        .items
        .iter()
        .map(|replica_set| {
            serde_json::to_value(replica_set)
                .map_err(|e| WriteError::Failed(format!("cannot read a ReplicaSet: {e}")))
        })
        .collect()
}

/// A live object's `spec`. Never printed: it can hold environment values.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct ReviewedSpec(Option<Value>);

impl ReviewedSpec {
    fn of(live: &Value) -> Self {
        Self(live.get("spec").cloned())
    }
}

impl std::fmt::Debug for ReviewedSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReviewedSpec(..)")
    }
}

/// What the review of `change` to the live object `live` must remember. A scale keeps `scale`,
/// the paths its count was read at, which its write uses.
pub(crate) async fn reviewed(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    name: &str,
    live: &Value,
    change: &ResourceChange,
    scale: Option<ScalePaths>,
) -> Result<Reviewed, WriteError> {
    let pods = match drain_options(change) {
        Some(options) => managed_pods(gate, name, &options).await?,
        None => Vec::new(),
    };
    let scale = scale.filter(|_| matches!(change, ResourceChange::Scale { .. }));
    Ok(Reviewed {
        managed: gitops::managed_by_live_object(live),
        pods,
        spec: ReviewedSpec::of(live),
        hold_spec: false,
        scale,
        restarted_at: (*change == ResourceChange::RolloutRestart).then(|| restarted_at(live)),
        bound: match change {
            ResourceChange::Autoscaler { .. } => autoscaler_hold::binding(&kind.id(), live),
            ResourceChange::Disruption { .. } => Some(karpenter_protect::binding(live)),
            ResourceChange::RefreshExternalSecret { .. } => Some(refresh::binding(live)),
            ResourceChange::Suspend { .. } => Some(cronjob_suspend::binding(live)),
            ResourceChange::TriggerNow { .. } => Some(cronjob_trigger::binding(live)),
            ResourceChange::UndoRollout { .. } => Some(rollout_undo::binding(live)),
            _ => None,
        },
    })
}

/// The options of a drain, if `change` is one.
fn drain_options(change: &ResourceChange) -> Option<DrainOptions> {
    match change {
        ResourceChange::Drain {
            delete_emptydir_data,
            force,
        } => Some(DrainOptions {
            delete_emptydir_data: *delete_emptydir_data,
            force: *force,
            ..Default::default()
        }),
        _ => None,
    }
}

/// What a held write must still find: the version of the last read.
struct Held {
    resource_version: String,
}

impl Held {
    fn of(live: &Value) -> Result<Self, WriteError> {
        let resource_version = live
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str)
            .ok_or(WriteError::Conflict)?
            .to_owned();
        Ok(Self { resource_version })
    }

    fn test(&self) -> Value {
        json!({
            "op": "test",
            "path": "/metadata/resourceVersion",
            "value": self.resource_version,
        })
    }
}

/// How one action's PATCH is sent.
#[derive(Clone, Copy, Default)]
struct PatchMode<'a> {
    dry_run: bool,
    held: Option<&'a Held>,
}

/// What a recheck read: the live object, and what a review holding it requires of the write.
struct Rechecked {
    live: Value,
    held: Option<Held>,
}

/// Reads the live object once. Another uid or GitOps manager than the review saw, a Deployment
/// paused or a workload updated `OnDelete` for a restart, or another pause state than a pause or
/// a hold reviewed, is a conflict, and a failed read refuses the action. Returns that read, and
/// what a review holding the object requires of the write that follows.
async fn recheck(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    target: &WriteTarget,
    change: &ResourceChange,
    reviewed: &Reviewed,
) -> Result<Rechecked, WriteError> {
    let client = gate.client().await?;
    let live = read_live(&client, kind, target).await?;
    let uid = live.pointer("/metadata/uid").and_then(Value::as_str);
    let version = live
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str);
    let paused = live.pointer("/spec/paused").and_then(Value::as_bool) == Some(true);
    // A delete is for the object exactly as reviewed: any change since stops it.
    let deletes = *change == ResourceChange::Delete;
    let changed_before_delete = deletes && version != target.resource_version.as_deref();
    if uid != target.uid.as_deref()
        || gitops::managed_by_live_object(&live) != reviewed.managed
        || ((paused || updates_on_delete(&live)) && *change == ResourceChange::RolloutRestart)
        || (reviewed.hold_spec && ReviewedSpec::of(&live) != reviewed.spec)
        || reviewed
            .restarted_at
            .as_ref()
            .is_some_and(|at| *at != restarted_at(&live))
        || changed_before_delete
        || (binding_moved(kind, change, reviewed, &live)
            && !(resumed_since(kind, change, &live) && same_target(reviewed, &live)))
    {
        return Err(WriteError::Conflict);
    }
    if resumed_since(kind, change, &live) {
        return Err(WriteError::Rejected(
            "Nothing to change: it was resumed since the review.".to_owned(),
        ));
    }
    if let ResourceChange::Scale { .. } = change {
        // The write tests and sets the field reviewed; a definition that moved since is a
        // conflict before it, too.
        if Some(current_scale_paths(gate, kind).await?) != reviewed.scale {
            return Err(WriteError::Conflict);
        }
    }
    // A delete sends the version too, so a change after this read is a 409, not a deletion; an
    // undo replaces the whole pod template, so it is bound to this read as well.
    let undoes = matches!(change, ResourceChange::UndoRollout { .. });
    let held = (reviewed.hold_spec || deletes || undoes)
        .then(|| Held::of(&live))
        .transpose()?;
    Ok(Rechecked { live, held })
}

/// Whether `live` no longer has what an autoscaler's change or a node's protection was reviewed
/// from ([`Reviewed::bound`]). For an autoscaler: its scale target, and the exact pause
/// annotations, saved hold and range read, or the state they read as. For a node: the exact `do-not-disrupt` annotation read
/// and Karpenter managing it. A review without that binding fails closed.
fn binding_moved(
    kind: &KindInfo,
    change: &ResourceChange,
    reviewed: &Reviewed,
    live: &Value,
) -> bool {
    match change {
        ResourceChange::Autoscaler { from, .. } => {
            let bound = autoscaler_hold::binding(&kind.id(), live);
            bound.is_none()
                || bound != reviewed.bound
                || autoscaler_hold::state(&kind.id(), live) != Some(*from)
        }
        ResourceChange::Disruption { from, .. } => {
            reviewed.bound.as_ref() != Some(&karpenter_protect::binding(live))
                || karpenter_protect::state(live) != *from
        }
        ResourceChange::RefreshExternalSecret { from, store } => {
            reviewed.bound.as_ref() != Some(&refresh::binding(live))
                || refresh::current(live) != *from
                || store
                    .as_ref()
                    .is_some_and(|store| !refresh::reads_from(live, store))
        }
        ResourceChange::Suspend { .. } => {
            reviewed.bound.as_ref() != Some(&cronjob_suspend::binding(live))
        }
        ResourceChange::TriggerNow { .. } => {
            reviewed.bound.as_ref() != Some(&cronjob_trigger::binding(live))
        }
        ResourceChange::UndoRollout { .. } => {
            reviewed.bound.as_ref() != Some(&rollout_undo::binding(live))
        }
        _ => false,
    }
}

/// Whether a KEDA resume finds `live` scaling already: resumed another way since its review, so it
/// has nothing to write, which says more than the conflict its moved binding is. An HPA never
/// reads as scaling: a resume elsewhere moves the saved hold its resume is bound to, a conflict
/// ([`binding_moved`]).
fn resumed_since(kind: &KindInfo, change: &ResourceChange, live: &Value) -> bool {
    matches!(
        change,
        ResourceChange::Autoscaler {
            change: HoldChange::Resume,
            ..
        }
    ) && autoscaler_hold::state(&kind.id(), live) == Some(HoldState::Scaling)
}

/// Whether `live` still scales the target its autoscaler review read, so a resume elsewhere is
/// all that moved there and a retarget is still a conflict.
fn same_target(reviewed: &Reviewed, live: &Value) -> bool {
    let target = live.pointer("/spec/scaleTargetRef").unwrap_or(&Value::Null);
    reviewed
        .bound
        .as_ref()
        .and_then(|bound| bound.get("scaleTargetRef"))
        == Some(target)
}

/// The object `target` names, by the uid its review read.
fn action_object(kind: &KindInfo, target: &WriteTarget) -> Result<ActionObject, WriteError> {
    Ok(ActionObject {
        resource: kind.resource.clone(),
        namespace: target.namespace.clone().filter(|_| kind.namespaced),
        name: target.name.clone(),
        uid: target
            .uid
            .clone()
            .ok_or_else(|| WriteError::Failed("the object has no uid".to_owned()))?,
    })
}

/// Asks the server to validate a reviewed action without storing it, once the live object still
/// matches its review. Only the actions with a server dry run here are accepted. An undo returns
/// the Deployment the server answered, as it would store it.
pub(crate) async fn dry_run(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    target: &WriteTarget,
    change: &ResourceChange,
    reviewed: &Reviewed,
) -> Result<Option<Value>, WriteError> {
    let object = action_object(kind, target)?;
    let checked = recheck(gate, kind, target, change, reviewed).await?;
    let mode = PatchMode {
        dry_run: true,
        held: checked.held.as_ref(),
    };
    match change {
        ResourceChange::Scale { from, to } => {
            let paths = reviewed.scale.as_ref();
            send_scale(gate, kind, &object, paths, *from, *to, mode).await?;
        }
        ResourceChange::RolloutRestart => {
            send_restart(gate, &object, &checked.live, mode).await?;
        }
        ResourceChange::Delete => send_delete(gate, &object, mode).await?,
        ResourceChange::Autoscaler { change, .. } => {
            send_hold(gate, kind, &object, *change, &checked.live, mode).await?;
        }
        ResourceChange::Disruption { change, .. } => {
            send_protect(gate, kind, &object, *change, &checked.live, mode).await?;
        }
        ResourceChange::RefreshExternalSecret { .. } => {
            send_refresh(gate, kind, &object, &checked.live, mode).await?;
        }
        ResourceChange::Suspend { change, .. } => {
            send_suspend(gate, kind, &object, *change, &checked.live, mode).await?;
        }
        ResourceChange::TriggerNow { job, .. } => {
            send_trigger(gate, kind, &object, job, true).await?;
        }
        ResourceChange::UndoRollout { plan } => {
            return Ok(Some(send_undo(gate, kind, &object, plan, mode).await?));
        }
        _ => {
            return Err(WriteError::Rejected(
                "this action has no server dry run".to_owned(),
            ));
        }
    }
    Ok(None)
}

/// Runs a reviewed action on `target`, once the live object still matches its review. A drain
/// tells its progress to `progress`, which changes nothing it does.
pub(crate) async fn run(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    target: &WriteTarget,
    change: &ResourceChange,
    reviewed: &Reviewed,
    progress: Option<async_channel::Sender<DrainProgress>>,
) -> Result<WriteOutcome, WriteError> {
    let object = action_object(kind, target)?;
    let done = |drain, stored| WriteOutcome {
        resource_version: None,
        uid: Some(object.uid.clone()),
        stored,
        drain,
        synced_before: None,
        entry: None,
    };
    let checked = recheck(gate, kind, target, change, reviewed).await?;
    let mode = PatchMode {
        dry_run: false,
        held: checked.held.as_ref(),
    };
    let mut stored = Stored::Unknown;
    match change {
        ResourceChange::Delete => send_delete(gate, &object, mode).await?,
        ResourceChange::Scale { from, to } => {
            let paths = reviewed.scale.as_ref();
            let answer = send_scale(gate, kind, &object, paths, *from, *to, mode).await?;
            stored = scale_stored(kind, paths, &answer, &checked.live, *from, *to);
        }
        ResourceChange::RolloutRestart => {
            let (answer, sent) = send_restart(gate, &object, &checked.live, mode).await?;
            stored = restart_stored(&answer, &sent);
        }
        ResourceChange::Autoscaler { change, .. } => {
            let answer = send_hold(gate, kind, &object, *change, &checked.live, mode).await?;
            stored = hold_stored(kind, *change, &checked.live, &answer);
        }
        ResourceChange::Disruption { change, .. } => {
            let answer = send_protect(gate, kind, &object, *change, &checked.live, mode).await?;
            stored = kept_stored(
                karpenter_protect::kept(*change, &answer),
                format!(
                    "the cluster did not keep the {} annotation sent",
                    karpenter_protect::DO_NOT_DISRUPT
                ),
                &answer,
            );
        }
        ResourceChange::RefreshExternalSecret { .. } => {
            let (answer, sent) = send_refresh(gate, kind, &object, &checked.live, mode).await?;
            stored = kept_stored(
                refresh::kept(&answer, &sent),
                format!(
                    "the cluster did not keep the {} annotation sent",
                    refresh::FORCE_SYNC
                ),
                &answer,
            );
            return Ok(WriteOutcome {
                synced_before: refresh::last_sync(&answer),
                ..done(None, stored)
            });
        }
        ResourceChange::Suspend { change, .. } => {
            let answer = send_suspend(gate, kind, &object, *change, &checked.live, mode).await?;
            stored = kept_stored(
                cronjob_suspend::kept(*change, &answer),
                "the cluster did not keep the spec.suspend value sent".to_owned(),
                &answer,
            );
        }
        ResourceChange::TriggerNow { job, .. } => {
            let answer = send_trigger(gate, kind, &object, job, false).await?;
            return Ok(trigger_outcome(job, &answer));
        }
        ResourceChange::UndoRollout { plan } => {
            let answer = send_undo(gate, kind, &object, plan, mode).await?;
            stored = kept_stored(
                rollout_undo::kept(plan, &answer),
                "the cluster did not keep the pod template sent".to_owned(),
                &answer,
            );
        }
        ResourceChange::Cordon => set_cordoned(gate, &object, true).await?,
        ResourceChange::Uncordon => set_cordoned(gate, &object, false).await?,
        ResourceChange::Drain {
            delete_emptydir_data,
            force,
        } => {
            let options = DrainOptions {
                delete_emptydir_data: *delete_emptydir_data,
                force: *force,
                warned: reviewed
                    .pods
                    .iter()
                    .map(|pod| (pod.uid.clone(), pod.managed.clone()))
                    .collect(),
                progress,
                ..Default::default()
            };
            let now = managed_pods(gate, &object.name, &options).await?;
            if now
                .iter()
                .any(|pod| options.warned.get(&pod.uid) != Some(&pod.managed))
            {
                return Err(WriteError::Conflict);
            }
            let mut report = drain(gate, &object, &options).await;
            if !report.cordoned
                && let Some(error) = report.stopped.take()
            {
                return Err(error);
            }
            return Ok(done(Some(report), Stored::Unknown));
        }
    }
    Ok(done(None, stored))
}

/// What a restart stamped `sent` stored, `answer` being the PATCH's answer. Its generation is
/// this restart's only if the stored pod template carries the stamp sent: a template the cluster
/// stripped it from (a mutating admission webhook, say) still has the old generation, and its
/// old pods would pass for a finished restart.
fn restart_stored(answer: &Value, sent: &str) -> Stored {
    if restarted_at(answer).as_deref() != Some(sent) {
        return Stored::Altered(format!(
            "the cluster did not keep the {RESTARTED_AT} annotation the restart sets"
        ));
    }
    generation_of(answer).map_or(Stored::Unknown, Stored::Generation)
}

/// What a pause, hold or resume of `live`, the object its patch was made from, stored, `answer`
/// being the PATCH's answer: altered when the stored object is not in the state the change
/// leaves (a webhook dropped an annotation or put a range back, say).
fn hold_stored(kind: &KindInfo, change: HoldChange, live: &Value, answer: &Value) -> Stored {
    let kept = autoscaler_hold::state(&kind.id(), live)
        .is_some_and(|from| autoscaler_hold::kept(&kind.id(), change, from, answer));
    kept_stored(
        kept,
        "the cluster did not keep the annotations or replica range sent".to_owned(),
        answer,
    )
}

/// What a write whose answer is `answer` stored: altered, saying `altered`, unless the cluster
/// `kept` what was sent.
fn kept_stored(kept: bool, altered: String, answer: &Value) -> Stored {
    if !kept {
        return Stored::Altered(altered);
    }
    generation_of(answer).map_or(Stored::Unknown, Stored::Generation)
}

fn generation_of(object: &Value) -> Option<i64> {
    object
        .pointer("/metadata/generation")
        .and_then(Value::as_i64)
}

/// What a scale to `to` stored, `answer` being the PATCH's answer and `before` the object read
/// before it. A custom resource's answer is the object itself. A built-in kind's is its `Scale`,
/// which has no generation: the object read next tells it ([`ScaleWritten::stored`]). A count
/// other than the one sent in the answer is the cluster's change to this write.
fn scale_stored(
    kind: &KindInfo,
    paths: Option<&ScalePaths>,
    answer: &Value,
    before: &Value,
    from: u32,
    to: u32,
) -> Stored {
    let built_in = action_kinds::scales_built_in(&kind.id());
    let pointer = match (built_in, paths) {
        (true, _) => "/spec/replicas",
        (false, Some(paths)) => paths.spec_pointer(),
        (false, None) => return Stored::Unknown,
    };
    if !has_count(answer, pointer, to, built_in) {
        return Stored::Altered(format!(
            "the cluster did not keep the {to} replicas asked for"
        ));
    }
    if !built_in {
        return generation_of(answer).map_or(Stored::Unknown, Stored::Generation);
    }
    Stored::Unread(ScaleWritten {
        to,
        uid: answer.pointer("/metadata/uid").cloned(),
        version: answer.pointer("/metadata/resourceVersion").cloned(),
        one_change_on: generation_of(before).map(|generation| generation + i64::from(from != to)),
    })
}

/// Whether `object` has `to` at `pointer`. A `Scale` leaves `replicas` out at zero.
fn has_count(object: &Value, pointer: &str, to: u32, built_in: bool) -> bool {
    let count = object.pointer(pointer).and_then(Value::as_u64);
    count.unwrap_or(0) == u64::from(to) && (count.is_some() || built_in)
}

/// A built-in kind's scale, stored, whose generation a read of the object after it tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaleWritten {
    to: u32,
    /// The `Scale` answer's uid and `resourceVersion`.
    uid: Option<Value>,
    version: Option<Value>,
    /// The generation read before the write, one on if the count changed: the spec this write
    /// made, if nothing else changed it in between.
    one_change_on: Option<i64>,
}

impl ScaleWritten {
    /// What `object`, read after the write, says it stored. Its generation is taken only if it
    /// still has the count sent, and it is the version the write answered with, or one change on
    /// from the version read before the write: a status update moves the version, not the
    /// generation. A count other than the one sent, which the answer did show, is a later
    /// change (an autoscaler, say), which supersedes this one.
    pub fn stored(&self, object: &Value) -> Stored {
        if object.pointer("/metadata/uid") != self.uid.as_ref() {
            return Stored::Unknown;
        }
        if !has_count(object, "/spec/replicas", self.to, true) {
            return Stored::Superseded;
        }
        let Some(generation) = generation_of(object) else {
            return Stored::Unknown;
        };
        let version = object.pointer("/metadata/resourceVersion");
        let as_answered = version.is_some() && version == self.version.as_ref();
        if as_answered || self.one_change_on == Some(generation) {
            Stored::Generation(generation)
        } else {
            Stored::Unknown
        }
    }
}

impl From<ActionError> for WriteError {
    fn from(error: ActionError) -> Self {
        match error {
            ActionError::Refused(refusal) => WriteError::Refused(refusal),
            ActionError::ConnectionChanged => WriteError::ConnectionChanged,
            ActionError::KubeconfigUnreadable => WriteError::KubeconfigUnreadable,
            ActionError::Credential(refused) => refused,
            ActionError::Conflict(_) => WriteError::Conflict,
            ActionError::NameTaken(name) => WriteError::NameTaken(name),
            ActionError::Gone(_) => WriteError::Gone,
            ActionError::Unsupported(message) => WriteError::Rejected(message),
            ActionError::Failed(message) => WriteError::Failed(message),
        }
    }
}

/// The object an action was reviewed for.
#[derive(Debug, Clone)]
pub(crate) struct ActionObject {
    pub(crate) resource: ApiResource,
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
    pub(crate) uid: String,
}

impl ActionObject {
    fn api(&self, client: Client) -> Result<Api<DynamicObject>, ActionError> {
        self.check_path_segments()?;
        Ok(match &self.namespace {
            Some(namespace) => Api::namespaced_with(client, namespace, &self.resource),
            None => Api::all_with(client, &self.resource),
        })
    }

    fn check_path_segments(&self) -> Result<(), PathError> {
        api_path::validate_resource_path(
            &self.resource,
            self.namespace.as_deref(),
            Some(&self.name),
        )
    }

    /// The URL of a PATCH of this object, or of its `subresource`.
    fn patch_url(&self, subresource: Option<&str>, dry_run: bool) -> Result<String, ActionError> {
        self.check_path_segments()?;
        if let Some(subresource) = subresource {
            api_path::validate_resource_plural(subresource)?;
        }
        let collection = DynamicObject::url_path(&self.resource, self.namespace.as_deref());
        let mut url = format!("{collection}/{}", self.name);
        if let Some(subresource) = subresource {
            url.push('/');
            url.push_str(subresource);
        }
        url.push_str("?fieldManager=");
        url.push_str(FIELD_MANAGER);
        if dry_run {
            url.push_str("&dryRun=All");
        }
        Ok(url)
    }
}

/// A PATCH body, by the content type it is sent as.
enum PatchBody {
    Merge(Value),
    Json(Value),
}

/// Sends one PATCH through the gate, with the body `body` makes once the gate has answered. Only
/// a 2xx carrying the patched object is a success. A JSON Patch's failed test is a conflict.
async fn send_patch(
    gate: &mut impl ActionGate,
    object: &ActionObject,
    subresource: Option<&str>,
    body: impl FnOnce() -> PatchBody + Send,
    dry_run: bool,
) -> Result<Value, ActionError> {
    let url = object.patch_url(subresource, dry_run)?;
    let client = gate.client().await?;
    let (content_type, body, tested) = match body() {
        PatchBody::Merge(body) => ("application/merge-patch+json", body, false),
        PatchBody::Json(body) => ("application/json-patch+json", body, true),
    };
    let request = http::Request::patch(url)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::ACCEPT, "application/json")
        .body(Body::from(body.to_string().into_bytes()))
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    let answer = async {
        let response = client.send(request).await?;
        let status = response.status();
        let bytes = response.into_body().collect_bytes().await?;
        Ok::<_, kube::Error>((status, bytes))
    };
    action_log::note_sending();
    let Ok(answer) = tokio::time::timeout(REQUEST_TIMEOUT, answer).await else {
        return Err(ActionError::Failed(timed_out()));
    };
    let (status, bytes) = answer.map_err(ActionError::of)?;
    if status.is_success()
        && let Some(patched) = patched_object(&bytes, object, subresource)
    {
        return Ok(patched);
    }
    if !status.is_client_error() && !status.is_server_error() {
        // The body is not shown: it is not the API server's.
        return Err(ActionError::Failed(format!(
            "the answer ({}) was not from the API server; the change may or may not have applied",
            status.as_u16()
        )));
    }
    let error = kube::Error::Api(api_status(status, &bytes).boxed());
    if tested && is_failed_patch_test(&error) {
        return Err(ActionError::Conflict(
            "the object changed since it was reviewed".to_owned(),
        ));
    }
    Err(ActionError::of(error))
}

/// A PATCH's answer, if it is the object it was sent for, or that object's `subresource`.
fn patched_object(bytes: &[u8], object: &ActionObject, subresource: Option<&str>) -> Option<Value> {
    let answer = serde_json::from_slice::<Value>(bytes).ok()?;
    let kind = match subresource {
        Some("scale") => "Scale",
        _ => object.resource.kind.as_str(),
    };
    let is_it = answer.get("kind").and_then(Value::as_str) == Some(kind)
        && answer.pointer("/metadata/uid").and_then(Value::as_str) == Some(object.uid.as_str());
    is_it.then_some(answer)
}

/// An error answer as a `Status`, which a proxy's page is not.
fn api_status(code: http::StatusCode, bytes: &[u8]) -> Status {
    serde_json::from_slice(bytes).unwrap_or_else(|_| {
        let text = String::from_utf8_lossy(bytes);
        Status::failure(text.trim(), "Failed to parse error data").with_code(code.as_u16())
    })
}

/// Why an action did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActionError {
    /// The write gate refused it.
    Refused(WriteRefusal),
    /// The connection definition is not the reviewed one.
    ConnectionChanged,
    /// A kubeconfig file that could define the context can't be read.
    KubeconfigUnreadable,
    /// The credential is not the reviewed one, or could not be confirmed.
    Credential(WriteError),
    /// The object changed since it was reviewed: review it again.
    Conflict(String),
    /// The object to create has a name another object has by then: review it again for a new
    /// one.
    NameTaken(String),
    /// The object is gone.
    Gone(String),
    /// This kind has no such action.
    Unsupported(String),
    Failed(String),
}

impl ActionError {
    fn of(error: kube::Error) -> Self {
        let code = api_code(&error);
        if let Some(code) = code {
            action_log::note_answer(code);
        }
        let replaced = names_another_uid(&error);
        let message = error_text(error);
        match code {
            Some(409) => Self::Conflict(message),
            Some(422) if replaced => Self::Conflict(message),
            Some(404) => Self::Gone(message),
            _ => Self::Failed(message),
        }
    }
}

impl From<PathError> for ActionError {
    fn from(error: PathError) -> Self {
        Self::Unsupported(error.to_string())
    }
}

/// What may be shown of `error`: text from the server goes through
/// [`redact::safe_server_error`] whole, before anything shortens it.
fn error_text(error: kube::Error) -> String {
    match ClusterError::kube(error) {
        ClusterError::Api(text) | ClusterError::Kube(text) | ClusterError::SignIn(text) => {
            redact::safe_server_error(&text)
        }
        other => other.summary().to_string(),
    }
}

fn api_code(error: &kube::Error) -> Option<u16> {
    match error {
        kube::Error::Api(status) => Some(status.code),
        _ => None,
    }
}

/// Whether a patch was refused for naming another uid than the object's: the API server answers
/// a patch's `metadata.uid` that way on most resources, and with a conflict on `scale`.
fn names_another_uid(error: &kube::Error) -> bool {
    let kube::Error::Api(status) = error else {
        return false;
    };
    status
        .details
        .as_ref()
        .is_some_and(|d| d.causes.iter().any(|c| c.field == "metadata.uid"))
}

fn uid_precondition(uid: &str) -> Preconditions {
    Preconditions {
        uid: Some(uid.to_owned()),
        resource_version: None,
    }
}

/// Deletes `object`, if it is still the one with its uid.
#[cfg(test)]
pub(crate) async fn delete(
    gate: &mut impl ActionGate,
    object: &ActionObject,
) -> Result<(), ActionError> {
    send_delete(gate, object, PatchMode::default()).await
}

/// Deletes `object`, if it is still the one with its uid, and still at the version its recheck
/// read (the version reviewed) when `mode` holds one.
async fn send_delete(
    gate: &mut impl ActionGate,
    object: &ActionObject,
    mode: PatchMode<'_>,
) -> Result<(), ActionError> {
    // Refuse an unsafe name before the gate runs any credential check.
    object.check_path_segments()?;
    let client = gate.client().await?;
    let mut preconditions = uid_precondition(&object.uid);
    preconditions.resource_version = mode.held.map(|held| held.resource_version.clone());
    let params = DeleteParams {
        preconditions: Some(preconditions),
        dry_run: mode.dry_run,
        ..Default::default()
    };
    let api = object.api(client)?;
    action_log::note_sending();
    timed(api.delete(&object.name, &params)).await.map(drop)
}

/// Changes a workload's replicas from `from`, the count reviewed, to `to`. A JSON Patch tests the
/// uid and the count, so another change to either is a conflict and a status update is not. A
/// held scale tests the version too.
///
/// A built-in kind goes through the `scale` subresource, which is what a scale-only role may
/// patch. That subresource omits `replicas` at zero, so a count of zero is tested as an empty
/// `spec`. A custom resource is patched itself, at `paths`, the field its review read: the
/// `scale` subresource writes wherever the definition points when the request arrives, which
/// may have moved since.
async fn send_scale(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    paths: Option<&ScalePaths>,
    from: u32,
    to: u32,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    let unsupported =
        || ActionError::Unsupported(format!("{} cannot be scaled", object.resource.plural));
    if kind.scale_paths().is_none() || kind.resource != object.resource {
        return Err(unsupported());
    }
    let mut operations =
        vec![json!({ "op": "test", "path": "/metadata/uid", "value": object.uid })];
    operations.extend(mode.held.map(Held::test));
    if !action_kinds::scales_built_in(&kind.id()) {
        let field = paths.ok_or_else(unsupported)?.spec_pointer().to_owned();
        operations.push(json!({ "op": "test", "path": field, "value": from }));
        operations.push(json!({ "op": "replace", "path": field, "value": to }));
        let body = move || PatchBody::Json(Value::Array(operations));
        return send_patch(gate, object, None, body, mode.dry_run).await;
    }
    if from == 0 {
        operations.push(json!({ "op": "test", "path": "/spec", "value": {} }));
        operations.push(json!({ "op": "add", "path": "/spec/replicas", "value": to }));
    } else {
        operations.push(json!({ "op": "test", "path": "/spec/replicas", "value": from }));
        operations.push(json!({ "op": "replace", "path": "/spec/replicas", "value": to }));
    }
    let body = move || PatchBody::Json(Value::Array(operations));
    send_patch(gate, object, Some("scale"), body, mode.dry_run).await
}

/// The message of the API server's generic 422, which a failed JSON Patch test gets.
const GENERIC_INVALID: &str = "the server rejected our request due to an error in our request";

/// Whether a JSON Patch failed one of its tests: the API server answers that as Invalid with no
/// field named, where a real validation error names its field.
fn is_failed_patch_test(error: &kube::Error) -> bool {
    let kube::Error::Api(status) = error else {
        return false;
    };
    status.code == 422
        && status.message == GENERIC_INVALID
        && status.details.as_ref().is_none_or(|d| d.causes.is_empty())
}

/// Restarts a Deployment's, DaemonSet's or StatefulSet's pods, as `kubectl rollout restart`. A
/// JSON Patch that tests the pod template's annotations are still the ones of `live`, the read
/// that found its `restartedAt` as reviewed, so a restart that ran since is a conflict. A held
/// restart tests the version too.
async fn send_restart(
    gate: &mut impl ActionGate,
    object: &ActionObject,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<(Value, String), ActionError> {
    let resource = &object.resource;
    if !is_restartable(resource) {
        return Err(ActionError::Unsupported(format!(
            "{} cannot be restarted",
            resource.plural
        )));
    }
    // Every workload with Rollout Restart has template metadata: its labels match its selector.
    let Some(metadata) = live.pointer("/spec/template/metadata").cloned() else {
        return Err(ActionError::Unsupported(
            "the pod template has no metadata to restart it by".to_owned(),
        ));
    };
    // Stamped once the gate has answered, not before a slow check.
    let mut sent = String::new();
    let body = || {
        sent = jiff::Timestamp::now().to_string();
        PatchBody::Json(restart_patch(&object.uid, mode.held, &metadata, &sent))
    };
    let answer = send_patch(gate, object, None, body, mode.dry_run).await?;
    Ok((answer, sent))
}

/// The JSON Patch of a restart of a pod template whose metadata is `metadata`. It tests the
/// annotations it read, or their absence by the metadata they would be in, and writes them back
/// with `restartedAt` at `now`.
fn restart_patch(uid: &str, held: Option<&Held>, metadata: &Value, now: &str) -> Value {
    let mut operations = vec![json!({ "op": "test", "path": "/metadata/uid", "value": uid })];
    operations.extend(held.map(Held::test));
    match metadata.get("annotations").and_then(Value::as_object) {
        Some(read) => {
            let mut annotations = read.clone();
            annotations.insert(RESTARTED_AT.to_owned(), now.into());
            let path = "/spec/template/metadata/annotations";
            operations.push(json!({ "op": "test", "path": path, "value": read }));
            operations.push(json!({ "op": "add", "path": path, "value": annotations }));
        }
        None => {
            let path = "/spec/template/metadata";
            operations.push(json!({ "op": "test", "path": path, "value": metadata }));
            operations.push(json!({
                "op": "add",
                "path": format!("{path}/annotations"),
                "value": { RESTARTED_AT: now },
            }));
        }
    }
    Value::Array(operations)
}

/// Pauses, holds or resumes an autoscaler: a JSON Merge Patch of its pause annotations alone
/// (and of an HPA's replica range), so nothing else changed since is written back, made from
/// `live`'s state ([`autoscaler_hold::patch`]) and bound to its uid and to the `resourceVersion`
/// of `live`, the recheck's read: an object changed after that read (another pause, say) is a
/// conflict and a new review, never overwritten.
async fn send_hold(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    change: HoldChange,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    let unsupported = || {
        ActionError::Unsupported(format!(
            "{} cannot be paused or held",
            object.resource.plural
        ))
    };
    if kind.resource != object.resource {
        return Err(unsupported());
    }
    let patch =
        autoscaler_hold::patch(&kind.id(), &object.uid, change, live).ok_or_else(unsupported)?;
    send_bound_merge(gate, object, patch, live, mode).await
}

/// Protects a node from Karpenter disruption, or removes that protection: a JSON Merge Patch of
/// the `do-not-disrupt` annotation alone ([`karpenter_protect::patch`]), bound to the node's uid
/// and to the `resourceVersion` of `live`, the recheck's read, as an autoscaler's pause is.
async fn send_protect(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    change: ProtectChange,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    if kind.resource != object.resource || !is_node(&object.resource) {
        return Err(ActionError::Unsupported(format!(
            "{} cannot be protected from disruption",
            object.resource.plural
        )));
    }
    let patch = karpenter_protect::patch(&object.uid, change);
    send_bound_merge(gate, object, patch, live, mode).await
}

/// Refreshes an `ExternalSecret`: a JSON Merge Patch of the operator's `force-sync` annotation
/// alone, set to a value it has not had ([`refresh::stamp`]), bound to its uid and to the
/// `resourceVersion` of `live`, the recheck's read, as a node's protection is. Returns the answer
/// and the value sent.
async fn send_refresh(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<(Value, String), ActionError> {
    if kind.resource != object.resource || !refresh::is_external_secret(&object.resource) {
        return Err(ActionError::Unsupported(format!(
            "{} cannot be refreshed",
            object.resource.plural
        )));
    }
    let sent = refresh::stamp(live, jiff::Timestamp::now());
    let patch = refresh::patch(&object.uid, &sent);
    let answer = send_bound_merge(gate, object, patch, live, mode).await?;
    Ok((answer, sent))
}

/// Suspends or resumes a CronJob: a JSON Merge Patch of `spec.suspend` alone
/// ([`cronjob_suspend::patch`]), bound to its uid and to the `resourceVersion` of `live`, the
/// recheck's read, as a node's protection is.
async fn send_suspend(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    change: SuspendChange,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    if kind.resource != object.resource || !cronjob_suspend::is_cron_jobs(&kind.id()) {
        return Err(ActionError::Unsupported(format!(
            "{} cannot be suspended or resumed",
            object.resource.plural
        )));
    }
    let patch = cronjob_suspend::patch(&object.uid, change);
    send_bound_merge(gate, object, patch, live, mode).await
}

/// Creates the Job a CronJob's trigger was reviewed to create ([`cronjob_trigger::job`]), in the
/// CronJob's namespace, or with `dry_run` has the server check it without storing it. One
/// `POST`, through the gate: a Job of that name by then is a 409, [`ActionError::NameTaken`],
/// never another name.
/// Only an answer naming that Job is a success.
async fn send_trigger(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    job: &JobManifest,
    dry_run: bool,
) -> Result<Value, ActionError> {
    let unsupported =
        || ActionError::Unsupported(format!("{} cannot be triggered", object.resource.plural));
    if kind.resource != object.resource || !cronjob_suspend::is_cron_jobs(&kind.id()) {
        return Err(unsupported());
    }
    let namespace = object.namespace.as_deref().ok_or_else(unsupported)?;
    // The Job is the one reviewed for this CronJob, the one the recheck found by its uid.
    if job.owner_uid() != Some(object.uid.as_str()) {
        return Err(ActionError::Conflict(
            "the Job reviewed is not owned by this CronJob".to_owned(),
        ));
    }
    let jobs = cronjob_trigger::jobs_resource();
    api_path::validate_resource_path(&jobs, Some(namespace), Some(job.name()))?;
    let body: DynamicObject = serde_json::from_value(job.body().clone())
        .map_err(|e| ActionError::Failed(format!("cannot send the Job: {e}")))?;
    let params = PostParams {
        dry_run,
        field_manager: Some(FIELD_MANAGER.to_owned()),
    };
    let client = gate.client().await?;
    let api: Api<DynamicObject> = Api::namespaced_with(client, namespace, &jobs);
    action_log::note_sending();
    // A create's only conflict is a Job of that name there already.
    let created = match timed(api.create(&params, &body)).await {
        Err(ActionError::Conflict(_)) => {
            return Err(ActionError::NameTaken(job.name().to_owned()));
        }
        created => created?,
    };
    let answer = serde_json::to_value(&created).unwrap_or(Value::Null);
    let is_it = answer.get("kind").and_then(Value::as_str) == Some("Job")
        && answer.pointer("/metadata/name").and_then(Value::as_str) == Some(job.name());
    if !is_it {
        return Err(ActionError::Failed(
            "the answer was not the Job sent; it may or may not have been created".to_owned(),
        ));
    }
    Ok(answer)
}

/// What a trigger whose `POST` answered `answer` did: the Job created, its uid and version, and
/// whether the cluster kept it as sent ([`cronjob_trigger::altered`]).
fn trigger_outcome(job: &JobManifest, answer: &Value) -> WriteOutcome {
    let altered = cronjob_trigger::altered(job.body(), answer);
    let text = |pointer| {
        answer
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    WriteOutcome {
        resource_version: text("/metadata/resourceVersion"),
        uid: text("/metadata/uid"),
        stored: kept_stored(
            altered.is_empty(),
            format!(
                "the cluster altered {} of Job {} (an admission webhook?)",
                altered.join(", "),
                job.name()
            ),
            answer,
        ),
        drain: None,
        synced_before: None,
        entry: None,
    }
}

/// Puts back the pod template an undo was reviewed to ([`rollout_undo::patch`]): one JSON Patch
/// that tests the Deployment's uid and the `resourceVersion` of the recheck's read, then replaces
/// `spec.template` whole. A change after that read fails the test: a conflict, never overwritten.
async fn send_undo(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    object: &ActionObject,
    plan: &UndoPlan,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    if kind.resource != object.resource || !rollout_undo::is_deployments(&kind.id()) {
        return Err(ActionError::Unsupported(format!(
            "{} cannot be rolled back",
            object.resource.plural
        )));
    }
    let Some(held) = mode.held else {
        return Err(ActionError::Conflict(
            "the object read has no resourceVersion to bind the change to".to_owned(),
        ));
    };
    let patch = rollout_undo::patch(&object.uid, &held.resource_version, plan);
    send_patch(
        gate,
        object,
        None,
        move || PatchBody::Json(patch),
        mode.dry_run,
    )
    .await
}

/// Sends `patch`, a JSON Merge Patch already bound to the object's uid, bound also to the
/// `resourceVersion` of `live`, the recheck's read: an object changed after that read is a 409,
/// a conflict and a new review, never overwritten. `live` without a version is a conflict.
async fn send_bound_merge(
    gate: &mut impl ActionGate,
    object: &ActionObject,
    mut patch: Value,
    live: &Value,
    mode: PatchMode<'_>,
) -> Result<Value, ActionError> {
    let Some(version) = live
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
    else {
        return Err(ActionError::Conflict(
            "the object read has no resourceVersion to bind the change to".to_owned(),
        ));
    };
    patch["metadata"]["resourceVersion"] = version.into();
    send_patch(
        gate,
        object,
        None,
        move || PatchBody::Merge(patch),
        mode.dry_run,
    )
    .await
}

/// Marks a node unschedulable, or schedulable again.
pub(crate) async fn set_cordoned(
    gate: &mut impl ActionGate,
    node: &ActionObject,
    cordoned: bool,
) -> Result<(), ActionError> {
    let body = || {
        PatchBody::Merge(json!({
            "metadata": { "uid": node.uid },
            "spec": { "unschedulable": cordoned },
        }))
    };
    send_patch(gate, node, None, body, false).await.map(drop)
}

/// What a drain may evict beyond what `kubectl drain` does by default, and how long it waits.
#[derive(Debug, Clone)]
pub(crate) struct DrainOptions {
    /// Evict pods with `emptyDir` volumes, whose data is lost.
    pub(crate) delete_emptydir_data: bool,
    /// Evict pods no controller will recreate.
    pub(crate) force: bool,
    /// The GitOps managers the review warned about, by pod uid.
    pub(crate) warned: BTreeMap<String, ManagedBy>,
    /// How long to wait for evicted pods to terminate.
    pub(crate) wait: Duration,
    pub(crate) poll: Duration,
    /// Where the drain's progress goes, as it runs. Only told: it decides nothing.
    pub(crate) progress: Option<async_channel::Sender<DrainProgress>>,
}

impl Default for DrainOptions {
    fn default() -> Self {
        Self {
            delete_emptydir_data: false,
            force: false,
            warned: BTreeMap::new(),
            wait: Duration::from_secs(60),
            poll: Duration::from_secs(1),
            progress: None,
        }
    }
}

/// A pod, by namespace and name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PodName {
    pub namespace: String,
    pub name: String,
}

/// A pod a drain would evict, and the GitOps controller that manages it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManagedPod {
    pub pod: PodName,
    pub managed: ManagedBy,
    pub(crate) uid: String,
}

/// Why a drain left a pod on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockedReason {
    /// A PodDisruptionBudget does not allow it now: the budget's name, when the server gives it.
    /// The budget is in the pod's namespace.
    DisruptionBudget(Option<String>),
    /// No controller would recreate it.
    Unmanaged,
    /// It has `emptyDir` data that would be lost.
    LocalStorage,
    /// It was replaced since it was listed.
    Changed,
    /// A GitOps controller's marker on it is not the one reviewed.
    ManagedSinceReview,
    /// The API server is limiting requests.
    Throttled,
    Failed(String),
}

/// What a drain did, however it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DrainReport {
    pub cordoned: bool,
    /// Evictions the API server accepted.
    pub evicted: Vec<PodName>,
    /// Pods left on the node, and why.
    pub blocked: Vec<(PodName, BlockedReason)>,
    /// DaemonSet and mirror pods, which a drain leaves.
    pub skipped: Vec<PodName>,
    /// Pods not tried, because the drain stopped first.
    pub remaining: Vec<PodName>,
    /// Evicted pods not confirmed gone when the drain ended: they may still be terminating.
    pub terminating: Vec<PodName>,
    /// Why the drain stopped early.
    pub stopped: Option<WriteError>,
}

/// Where a running drain is, told after each step: what it will try, and what it did so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DrainProgress {
    /// Pods it will try to evict, once it has listed them.
    pub to_evict: usize,
    /// Of those, the pods tried so far.
    pub tried: usize,
    /// Evictions the API server accepted so far.
    pub evicted: usize,
    /// Pods left on the node so far, for any reason.
    pub blocked: usize,
    /// The pod it is evicting now.
    pub current: Option<PodName>,
    /// Once every pod was tried: evicted pods not yet confirmed gone.
    pub terminating: Option<usize>,
}

/// Tells the drain's progress, if anyone listens. Never waits, and never fails the drain.
fn tell(options: &DrainOptions, progress: impl FnOnce() -> DrainProgress) {
    if let Some(sender) = &options.progress {
        let _ = sender.try_send(progress());
    }
}

/// The progress of a drain that has `to_evict` pods to try and has tried `tried` of them.
fn progress_of(
    report: &DrainReport,
    to_evict: usize,
    tried: usize,
    current: Option<&PodName>,
) -> DrainProgress {
    DrainProgress {
        to_evict,
        tried,
        evicted: report.evicted.len(),
        blocked: report.blocked.len(),
        current: current.cloned(),
        terminating: None,
    }
}

/// What a drain does with a pod.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PodPlan {
    Evict,
    Skip,
    Block(BlockedReason),
}

/// As `kubectl drain --ignore-daemonsets`, with its two opt-ins.
pub(crate) fn plan(pod: &Pod, options: &DrainOptions) -> PodPlan {
    if pod.annotations().contains_key(MIRROR_POD) {
        return PodPlan::Skip;
    }
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    if matches!(phase, Some("Succeeded" | "Failed")) {
        return PodPlan::Evict;
    }
    let controller = pod
        .owner_references()
        .iter()
        .find(|owner| owner.controller == Some(true));
    if controller.is_some_and(|owner| owner.kind == "DaemonSet") {
        return PodPlan::Skip;
    }
    if controller.is_none() && !options.force {
        return PodPlan::Block(BlockedReason::Unmanaged);
    }
    let has_empty_dir = pod
        .spec
        .as_ref()
        .and_then(|spec| spec.volumes.as_ref())
        .is_some_and(|volumes| volumes.iter().any(|v| v.empty_dir.is_some()));
    if has_empty_dir && !options.delete_emptydir_data {
        return PodPlan::Block(BlockedReason::LocalStorage);
    }
    PodPlan::Evict
}

/// Who manages `pod`, from its labels and annotations.
fn pod_manager(pod: &Pod) -> Option<ManagedBy> {
    let name = pod.name_any();
    let namespace = pod.namespace();
    let identity = Identity {
        group: Some(""),
        kind: "Pod",
        namespace: namespace.as_deref(),
        name: &name,
    };
    let texts = |map: &std::collections::BTreeMap<String, String>| {
        serde_json::Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
                .collect(),
        )
    };
    let metadata = serde_json::json!({
        "labels": texts(pod.labels()),
        "annotations": texts(pod.annotations()),
    });
    gitops::managed_by_live_metadata(&identity, &metadata)
}

/// Whether a GitOps controller manages `pod` in a way the review did not warn about.
fn is_unwarned(pod: &Pod, options: &DrainOptions) -> bool {
    pod_manager(pod)
        .is_some_and(|managed| options.warned.get(&pod.uid().unwrap_or_default()) != Some(&managed))
}

/// The pods on `node` a drain with `options` would evict that a GitOps controller manages.
async fn managed_pods(
    gate: &mut impl ActionGate,
    node: &str,
    options: &DrainOptions,
) -> Result<Vec<ManagedPod>, ActionError> {
    let client = gate.client().await?;
    let params = ListParams::default().fields(&format!("spec.nodeName={node}"));
    let pods = timed(Api::<Pod>::all(client).list(&params)).await?.items;
    Ok(pods
        .iter()
        .filter(|pod| plan(pod, options) == PodPlan::Evict)
        .filter_map(|pod| {
            Some(ManagedPod {
                managed: pod_manager(pod)?,
                pod: pod_name(pod),
                uid: pod.uid().unwrap_or_default(),
            })
        })
        .collect())
}

/// Reads `pod` just before its eviction: `false` if it is gone, and why to leave it if it is
/// another pod now, the drain's options no longer cover it, or it is not what the review warned
/// about.
async fn still_evictable(
    client: Client,
    pod: &Pod,
    options: &DrainOptions,
) -> Result<bool, BlockedReason> {
    match timed(read_pod(client, pod)).await {
        Ok(None) => Ok(false),
        Ok(Some(now)) if now.uid() != pod.uid() => Err(BlockedReason::Changed),
        Ok(Some(now)) => match plan(&now, options) {
            PodPlan::Evict if is_unwarned(&now, options) => Err(BlockedReason::ManagedSinceReview),
            PodPlan::Evict => Ok(true),
            PodPlan::Block(reason) => Err(reason),
            PodPlan::Skip => Err(BlockedReason::Changed),
        },
        Err(error) => Err(BlockedReason::Failed(WriteError::from(error).to_string())),
    }
}

/// Ends a drain at `name`: it and `rest` were not tried.
fn stop_at(
    report: &mut DrainReport,
    name: PodName,
    rest: impl Iterator<Item = Pod>,
    accepted: &[Pod],
    error: ActionError,
) {
    report.remaining.push(name);
    stop_before(report, rest, accepted, error);
}

/// Ends a drain with `rest` not tried.
fn stop_before(
    report: &mut DrainReport,
    rest: impl Iterator<Item = Pod>,
    accepted: &[Pod],
    error: ActionError,
) {
    report.remaining.extend(rest.map(|pod| pod_name(&pod)));
    report.terminating = sorted_names(accepted);
    report.stopped = Some(error.into());
}

/// Ends a drain whose node could not be checked after listing `pods`: none of them were tried.
fn stop_not_rechecked(report: &mut DrainReport, pods: &[Pod], error: ActionError) {
    report.remaining = pods.iter().map(pod_name).collect();
    report.stopped = Some(WriteError::NodeNotRechecked(Box::new(error.into())));
}

pub(crate) fn pod_name(pod: &Pod) -> PodName {
    PodName {
        namespace: pod.namespace().unwrap_or_default(),
        name: pod.name_any(),
    }
}

/// Cordons `node` and evicts its pods through the Eviction API, one try each. Ends with what was
/// done, also when the gate closes on the way.
pub(crate) async fn drain(
    gate: &mut impl ActionGate,
    node: &ActionObject,
    options: &DrainOptions,
) -> DrainReport {
    let mut report = DrainReport::default();
    if let Err(error) = set_cordoned(gate, node, true).await {
        report.stopped = Some(error.into());
        return report;
    }
    report.cordoned = true;

    let client = match gate.client().await {
        Ok(client) => client,
        Err(error) => {
            report.stopped = Some(error.into());
            return report;
        }
    };
    let params = ListParams::default().fields(&format!("spec.nodeName={}", node.name));
    let api = Api::<Pod>::all(client);
    let listed = timed(api.list(&params)).await;
    let pods = match listed {
        Ok(list) => list.items,
        Err(error) => {
            report.stopped = Some(error.into());
            return report;
        }
    };
    let client = match gate.client().await {
        Ok(client) => client,
        Err(error) => {
            stop_not_rechecked(&mut report, &pods, error);
            return report;
        }
    };
    // The list goes by the node's name: it is of the node reviewed only if that still has it.
    let recheck = async {
        let api = node.api(client)?;
        timed(api.get(&node.name)).await
    };
    match recheck.await {
        Ok(now) if now.metadata.uid.as_deref() == Some(node.uid.as_str()) => {}
        Ok(_) => {
            report.remaining = pods.iter().map(pod_name).collect();
            report.stopped = Some(WriteError::Replaced);
            return report;
        }
        Err(error) => {
            stop_not_rechecked(&mut report, &pods, error);
            return report;
        }
    }

    let mut to_evict = Vec::new();
    for pod in pods {
        match plan(&pod, options) {
            PodPlan::Evict if is_unwarned(&pod, options) => report
                .blocked
                .push((pod_name(&pod), BlockedReason::ManagedSinceReview)),
            PodPlan::Evict => to_evict.push(pod),
            PodPlan::Skip => report.skipped.push(pod_name(&pod)),
            PodPlan::Block(reason) => report.blocked.push((pod_name(&pod), reason)),
        }
    }

    let total = to_evict.len();
    tell(options, || progress_of(&report, total, 0, None));
    let mut accepted = Vec::new();
    let mut pods = to_evict.into_iter().enumerate();
    while let Some((tried, pod)) = pods.next() {
        let name = pod_name(&pod);
        tell(options, || progress_of(&report, total, tried, Some(&name)));
        let pods = pods.by_ref().map(|(_, pod)| pod);
        let client = match gate.client().await {
            Ok(client) => client,
            Err(error) => {
                stop_at(&mut report, name, pods, &accepted, error);
                return report;
            }
        };
        match still_evictable(client, &pod, options).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(reason) => {
                report.blocked.push((name, reason));
                continue;
            }
        }
        let client = match gate.client().await {
            Ok(client) => client,
            Err(error) => {
                stop_at(&mut report, name, pods, &accepted, error);
                return report;
            }
        };
        let evicted = tokio::time::timeout(REQUEST_TIMEOUT, evict(client, &pod)).await;
        let Ok(evicted) = evicted else {
            report
                .blocked
                .push((name, BlockedReason::Failed(timed_out())));
            continue;
        };
        match evicted {
            Ok(()) => {
                report.evicted.push(name);
                accepted.push(pod);
            }
            // Nothing left to do for it, if it is really gone: a proxy can answer 404 too.
            Err(error) if api_code(&error) == Some(404) => {
                let client = match gate.client().await {
                    Ok(client) => client,
                    Err(refused) => {
                        let why = "the eviction was sent, but its outcome could not be verified";
                        report
                            .blocked
                            .push((name, BlockedReason::Failed(why.to_owned())));
                        stop_before(&mut report, pods, &accepted, refused);
                        return report;
                    }
                };
                if !is_gone(client, &pod).await {
                    let why = error_text(error);
                    report.blocked.push((name, BlockedReason::Failed(why)));
                }
            }
            Err(error) => {
                let reason = match api_code(&error) {
                    Some(429) => match disruption_budget(&error) {
                        Some(budget) => BlockedReason::DisruptionBudget(budget),
                        None => BlockedReason::Throttled,
                    },
                    Some(409) => BlockedReason::Changed,
                    _ => BlockedReason::Failed(error_text(error)),
                };
                report.blocked.push((name, reason));
            }
        }
    }
    let waiting = DrainProgress {
        terminating: Some(accepted.len()),
        ..progress_of(&report, total, total, None)
    };
    if !accepted.is_empty() {
        tell(options, || waiting.clone());
    }
    let (terminating, stopped) = wait_until_gone(gate, accepted, options, waiting).await;
    report.terminating = terminating;
    report.stopped = stopped.map(Into::into);
    report
}

/// Whether a 429 from the Eviction API is a PodDisruptionBudget's, not a rate limit: `Some`
/// with the budget's name if the server's answer names it.
fn disruption_budget(error: &kube::Error) -> Option<Option<String>> {
    let kube::Error::Api(status) = error else {
        return None;
    };
    let causes: &[_] = status.details.as_ref().map_or(&[], |d| &d.causes[..]);
    let budget_causes = || causes.iter().filter(|c| c.reason == "DisruptionBudget");
    let is_budget = budget_causes().next().is_some()
        || status
            .message
            .to_ascii_lowercase()
            .contains("disruption budget");
    is_budget.then(|| budget_causes().find_map(|c| budget_name(&c.message)))
}

/// The budget a cause's message names, as the Eviction API words it: "The disruption budget
/// NAME needs ...", "... NAME is still being processed ..." or, when the budget failed to sync,
/// "... NAME does not allow evicting pods currently ...". Only a valid object name counts, so a
/// reworded message names none rather than a wrong one.
fn budget_name(message: &str) -> Option<String> {
    let rest = message.strip_prefix("The disruption budget ")?;
    let (name, after) = rest.split_once(' ')?;
    let valid = !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.ends_with(|c: char| c.is_ascii_alphanumeric());
    let worded = [
        "needs ",
        "is still being processed",
        "does not allow evicting pods",
    ]
    .iter()
    .any(|wording| after.starts_with(wording));
    (valid && worded).then(|| name.to_owned())
}

/// Whether `pod` is confirmed gone: no pod has its name, or another one does.
async fn is_gone(client: Client, pod: &Pod) -> bool {
    match timed(read_pod(client, pod)).await {
        Ok(Some(now)) => now.uid() != pod.uid(),
        Ok(None) => true,
        Err(_) => false,
    }
}

fn sorted_names(pods: &[Pod]) -> Vec<PodName> {
    let names: BTreeSet<PodName> = pods.iter().map(pod_name).collect();
    names.into_iter().collect()
}

fn pod_api(client: Client, pod: &Pod) -> Result<(Api<Pod>, String), kube::Error> {
    let namespace = pod.metadata.namespace.as_deref().unwrap_or_default();
    let name = pod.name_any();
    api_path::validate_names(Some(namespace), Some(&name)).map_err(|error| {
        kube::Error::BuildRequest(kube::core::request::Error::Validation(error.to_string()))
    })?;
    Ok((Api::namespaced(client, namespace), name))
}

async fn read_pod(client: Client, pod: &Pod) -> Result<Option<Pod>, kube::Error> {
    let (api, name) = pod_api(client, pod)?;
    api.get_opt(&name).await
}

async fn evict(client: Client, pod: &Pod) -> Result<(), kube::Error> {
    let (api, name) = pod_api(client, pod)?;
    let params = EvictParams {
        delete_options: Some(DeleteParams {
            preconditions: pod.uid().map(|uid| uid_precondition(&uid)),
            ..Default::default()
        }),
        ..Default::default()
    };
    api.evict(&name, &params).await.map(drop)
}

/// Waits for `pods` to go, or for their name to be someone else's. Returns those still there,
/// and the refusal if the gate closed meanwhile.
async fn wait_until_gone(
    gate: &mut impl ActionGate,
    pods: Vec<Pod>,
    options: &DrainOptions,
    progress: DrainProgress,
) -> (Vec<PodName>, Option<ActionError>) {
    let deadline = Instant::now() + options.wait;
    let mut left: Vec<Pod> = pods;
    loop {
        if left.is_empty() {
            return (Vec::new(), None);
        }
        let mut still = Vec::new();
        let mut polling = left.into_iter();
        while let Some(pod) = polling.next() {
            // The gate and the read share what is left of the wait: neither may hold the report.
            let budget = deadline
                .saturating_duration_since(Instant::now())
                .min(REQUEST_TIMEOUT);
            if budget.is_zero() {
                still.push(pod);
                still.extend(polling);
                return (sorted_names(&still), None);
            }
            let read = tokio::time::timeout(budget, async {
                let client = gate.client().await?;
                Ok::<_, ActionError>(read_pod(client, &pod).await)
            })
            .await;
            match read {
                Ok(Err(error)) => {
                    still.push(pod);
                    still.extend(polling);
                    return (sorted_names(&still), Some(error));
                }
                Ok(Ok(Ok(Some(now)))) if now.uid() == pod.uid() => still.push(pod),
                Ok(Ok(Ok(_))) => {}
                // Not known to be gone.
                Ok(Ok(Err(_))) | Err(_) => still.push(pod),
            }
        }
        left = still;
        tell(options, || DrainProgress {
            terminating: Some(left.len()),
            ..progress.clone()
        });
        if left.is_empty() || Instant::now() >= deadline {
            return (sorted_names(&left), None);
        }
        tokio::time::sleep(options.poll).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use http::{Request, Response};
    use serde_json::Value;

    use super::*;

    async fn scale(
        gate: &mut impl ActionGate,
        object: &ActionObject,
        from: u32,
        to: u32,
    ) -> Result<(), ActionError> {
        let kind = kind_info(object.resource.clone());
        let paths = kind.scale_paths();
        send_scale(
            gate,
            &kind,
            object,
            paths.as_ref(),
            from,
            to,
            PatchMode::default(),
        )
        .await
        .map(drop)
    }

    /// A restart of a workload whose pod template has no annotations yet.
    async fn rollout_restart(
        gate: &mut impl ActionGate,
        object: &ActionObject,
    ) -> Result<(), ActionError> {
        let live = json!({"spec": {"template": {"metadata": {"labels": {"app": "web"}}}}});
        send_restart(gate, object, &live, PatchMode::default())
            .await
            .map(drop)
    }

    /// [`super::review`] with the paths discovery read for a scale.
    fn review(
        kind: &KindInfo,
        live: &Value,
        proposal: WriteProposal,
    ) -> Result<ResourceChange, WriteError> {
        super::review(kind, live, proposal, kind.scale_paths().as_ref(), None)
    }

    /// A request the fake API server saw.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        query: String,
        body: Value,
    }

    type Reply = Arc<dyn Fn(&Seen) -> (u16, Value) + Send + Sync>;

    /// A client answered by `reply`, recording what it was sent.
    fn fake(reply: Reply) -> (Client, Arc<Mutex<Vec<Seen>>>) {
        fake_slow(reply, Duration::ZERO)
    }

    /// [`fake`], taking `slow` to answer a read of one pod after its eviction.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test client answered in process, which reaches no server"
    )]
    fn fake_slow(reply: Reply, slow: Duration) -> (Client, Arc<Mutex<Vec<Seen>>>) {
        let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let seen = log.clone();
        let service = tower::service_fn(move |request: Request<Body>| {
            let (seen, reply) = (seen.clone(), reply.clone());
            async move {
                let path = request.uri().path().to_owned();
                let evicted = format!("{path}/eviction");
                if request.method() == http::Method::GET
                    && path.contains("/namespaces/demo/pods/")
                    && seen.lock().unwrap().iter().any(|s| s.path == evicted)
                {
                    tokio::time::sleep(slow).await;
                }
                let (parts, body) = request.into_parts();
                let bytes = body.collect_bytes().await.unwrap();
                let entry = Seen {
                    method: parts.method.to_string(),
                    path: parts.uri.path().to_owned(),
                    query: parts.uri.query().unwrap_or_default().to_owned(),
                    body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                };
                seen.lock().unwrap().push(entry.clone());
                let (code, value) = reply(&entry);
                // A string is sent as it is, as a proxy's page would be.
                let bytes = match &value {
                    Value::String(text) => text.clone().into_bytes(),
                    other => serde_json::to_vec(other).unwrap(),
                };
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(Body::from(bytes))
                        .unwrap(),
                )
            }
        });
        (Client::new(service, "default"), log)
    }

    /// A gate the test closes with its flag.
    struct TestGate {
        client: Client,
        closed: Arc<AtomicBool>,
    }

    impl ActionGate for TestGate {
        async fn client(&mut self) -> Result<Client, ActionError> {
            if self.closed.load(Ordering::SeqCst) {
                Err(ActionError::Refused(refusal()))
            } else {
                Ok(self.client.clone())
            }
        }
    }

    fn writes(client: Client, closed: Arc<AtomicBool>) -> TestGate {
        TestGate { client, closed }
    }

    fn refusal() -> WriteRefusal {
        WriteRefusal::Protected {
            cluster: "dev".into(),
        }
    }

    fn resource(group: &str, version: &str, kind: &str, plural: &str) -> ApiResource {
        ApiResource {
            group: group.into(),
            version: version.into(),
            api_version: if group.is_empty() {
                version.into()
            } else {
                format!("{group}/{version}")
            },
            kind: kind.into(),
            plural: plural.into(),
        }
    }

    fn deployment() -> ActionObject {
        ActionObject {
            resource: resource("apps", "v1", "Deployment", "deployments"),
            namespace: Some("demo".into()),
            name: "web".into(),
            uid: "uid-web".into(),
        }
    }

    fn node() -> ActionObject {
        ActionObject {
            resource: resource("", "v1", "Node", "nodes"),
            namespace: None,
            name: "worker".into(),
            uid: "uid-node".into(),
        }
    }

    /// What the API server answers a PATCH with: the object, or its `Scale`.
    fn patched(seen: &Seen) -> Value {
        let (kind, uid) = if seen.path.ends_with("/scale") {
            ("Scale", "uid-web")
        } else if seen.path.contains("/nodes/") {
            ("Node", "uid-node")
        } else if seen.path.contains("/widgets/") {
            ("Widget", "uid-web")
        } else {
            ("Deployment", "uid-web")
        };
        json!({"apiVersion": "v1", "kind": kind, "metadata": {"name": "x", "uid": uid}})
    }

    fn ok(seen: &Seen) -> (u16, Value) {
        if seen.method == "PATCH" {
            return (200, patched(seen));
        }
        (
            200,
            json!({"apiVersion": "v1", "kind": "Status", "status": "Success",
                     "metadata": {"name": "x"}}),
        )
    }

    fn status(code: u16, reason: &str) -> Value {
        json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "code": code, "reason": reason, "message": reason,
        })
    }

    fn open() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn kind_info(resource: ApiResource) -> KindInfo {
        KindInfo {
            resource,
            namespaced: true,
            verbs: Vec::new(),
            singular: String::new(),
            short_names: Vec::new(),
            scale: Default::default(),
        }
    }

    // covers UP-131: only an ExternalSecret is refreshed, at any version, from the `force-sync`
    // annotation it has.
    #[test]
    fn a_review_of_a_refresh_reads_the_annotation_and_checks_the_kind() {
        use crate::external_secrets::refresh::FORCE_SYNC;
        let refresh = WriteProposal::RefreshExternalSecret { store: None };
        for version in ["v1", "v1beta1"] {
            let es = kind_info(resource(
                "external-secrets.io",
                version,
                "ExternalSecret",
                "externalsecrets",
            ));
            assert_eq!(
                review(&es, &json!({"metadata": {}}), refresh.clone()),
                Ok(ResourceChange::RefreshExternalSecret {
                    from: None,
                    store: None
                })
            );
            assert_eq!(
                review(
                    &es,
                    &json!({"metadata": {"annotations": {FORCE_SYNC: "17"}}}),
                    refresh.clone()
                ),
                Ok(ResourceChange::RefreshExternalSecret {
                    from: Some("17".into()),
                    store: None
                })
            );
        }
        for other in [
            resource("apps", "v1", "Deployment", "deployments"),
            resource(
                "external-secrets.io",
                "v1",
                "ClusterExternalSecret",
                "clusterexternalsecrets",
            ),
            resource("other.io", "v1", "ExternalSecret", "externalsecrets"),
        ] {
            assert!(
                matches!(
                    review(&kind_info(other), &json!({}), refresh.clone()),
                    Err(WriteError::Rejected(why)) if why.ends_with("cannot be refreshed")
                ),
                "only the operator's ExternalSecret"
            );
        }
    }

    // covers UP-140: protection from Karpenter disruption is for a node Karpenter manages only,
    // from the protection its annotation says, and one that would change nothing is refused.
    #[test]
    fn a_review_of_a_nodes_protection_reads_it_and_checks_the_kind() {
        use crate::karpenter_protect::{DO_NOT_DISRUPT, NODE_POOL_LABEL, Protection};
        let nodes = kind_info(resource("", "v1", "Node", "nodes"));
        let deployments = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        let karpenters = |annotations: Value| {
            json!({"metadata": {"labels": {NODE_POOL_LABEL: "general"},
                                "annotations": annotations}})
        };
        let protect = WriteProposal::Disruption(ProtectChange::Protect);
        let unprotect = WriteProposal::Disruption(ProtectChange::Unprotect);
        assert_eq!(
            review(&nodes, &karpenters(json!({})), protect.clone()),
            Ok(ResourceChange::Disruption {
                change: ProtectChange::Protect,
                from: Protection::Unprotected,
                disrupting: false,
            })
        );
        assert_eq!(
            review(
                &nodes,
                &karpenters(json!({DO_NOT_DISRUPT: "true"})),
                unprotect.clone()
            ),
            Ok(ResourceChange::Disruption {
                change: ProtectChange::Unprotect,
                from: Protection::Protected,
                disrupting: false,
            })
        );
        // A node Karpenter has chosen to disrupt is still offered, and the review says so.
        let mut disrupted = karpenters(json!({}));
        disrupted["spec"] = json!({"taints": [
            {"key": crate::karpenter_protect::DISRUPTED_TAINT, "effect": "NoSchedule"}
        ]});
        assert_eq!(
            review(&nodes, &disrupted, protect.clone()),
            Ok(ResourceChange::Disruption {
                change: ProtectChange::Protect,
                from: Protection::Unprotected,
                disrupting: true,
            })
        );
        let rejected = |kind: &KindInfo, live: &Value, proposal: &WriteProposal| match review(
            kind,
            live,
            proposal.clone(),
        ) {
            Err(WriteError::Rejected(why)) => why,
            other => panic!("{other:?}"),
        };
        let why = rejected(
            &nodes,
            &karpenters(json!({DO_NOT_DISRUPT: "true"})),
            &protect,
        );
        assert!(why.starts_with("Nothing to change"), "{why}");
        let why = rejected(&nodes, &karpenters(json!({})), &unprotect);
        assert!(why.starts_with("Nothing to change"), "{why}");
        let other = json!({"metadata": {"name": "kind-worker"}});
        let why = rejected(&nodes, &other, &protect);
        assert_eq!(why, "Can't protect it: it is not managed by Karpenter.");
        let why = rejected(&deployments, &karpenters(json!({})), &protect);
        assert_eq!(why, "deployments cannot be protected from disruption");
    }

    // covers UP-160: a suspension is for a CronJob only, says what the live object says of a
    // missed run and of the Jobs running, and one that would change nothing is refused.
    #[test]
    fn a_review_of_a_cron_jobs_suspension_reads_it_and_checks_the_kind() {
        let cron_jobs = kind_info(resource("batch", "v1", "CronJob", "cronjobs"));
        let jobs = kind_info(resource("batch", "v1", "Job", "jobs"));
        let suspend = WriteProposal::Suspend(SuspendChange::Suspend);
        let resume = WriteProposal::Suspend(SuspendChange::Resume);
        let running = json!({"spec": {"schedule": "0 * * * *"},
                             "status": {"active": [{"name": "nightly-1"}]}});
        assert_eq!(
            review(&cron_jobs, &running, suspend.clone()),
            Ok(ResourceChange::Suspend {
                change: SuspendChange::Suspend,
                starting_deadline: None,
                active_jobs: 1,
            })
        );
        let suspended = json!({"spec": {"suspend": true, "startingDeadlineSeconds": 300}});
        assert_eq!(
            review(&cron_jobs, &suspended, resume.clone()),
            Ok(ResourceChange::Suspend {
                change: SuspendChange::Resume,
                starting_deadline: Some(300),
                active_jobs: 0,
            })
        );
        let rejected = |kind: &KindInfo, live: &Value, proposal: &WriteProposal| match review(
            kind,
            live,
            proposal.clone(),
        ) {
            Err(WriteError::Rejected(why)) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            rejected(&cron_jobs, &suspended, &suspend),
            "Nothing to change: it is suspended already."
        );
        assert_eq!(
            rejected(&cron_jobs, &running, &resume),
            "Nothing to change: it is not suspended."
        );
        assert_eq!(
            rejected(&jobs, &running, &suspend),
            "jobs cannot be suspended or resumed"
        );
    }

    // covers UP-161: neither what a trigger's review binds (the raw template) nor the Job it
    // reviewed is printed: a template's environment values stay out of any log.
    #[test]
    fn a_reviewed_trigger_never_prints_the_template() {
        let cron_jobs = kind_info(resource("batch", "v1", "CronJob", "cronjobs"));
        let live = json!({
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "u"},
            "spec": {"jobTemplate": {"spec": {"template": {"spec": {"containers": [{
                "name": "report", "image": "busybox",
                "env": [{"name": "TOKEN", "value": "SENTINEL-hunter2"}],
            }]}}}}},
        });
        let change = review(&cron_jobs, &live, WriteProposal::TriggerNow).unwrap();
        let reviewed = Reviewed {
            bound: Some(cronjob_trigger::binding(&live)),
            spec: ReviewedSpec::of(&live),
            ..Reviewed::default()
        };
        let printed = format!("{change:?} {reviewed:?}");
        assert!(!printed.contains("SENTINEL"), "{printed}");
        assert!(printed.contains("bound: Some(\"..\")"), "{printed}");
    }

    // covers UP-161: a trigger is for a CronJob only, builds the Job from the live template with
    // a fresh manual name, and says what the live object says of its suspension, running Jobs and
    // concurrencyPolicy; a CronJob without a template spec is refused.
    #[test]
    fn a_review_of_a_cron_jobs_trigger_builds_the_job_and_checks_the_kind() {
        let cron_jobs = kind_info(resource("batch", "v1", "CronJob", "cronjobs"));
        let jobs = kind_info(resource("batch", "v1", "Job", "jobs"));
        let live = json!({
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "u"},
            "spec": {"suspend": true, "concurrencyPolicy": "Forbid",
                     "jobTemplate": {"spec": {"template": {"spec": {"containers": []}}}}},
            "status": {"active": [{"name": "nightly-1"}]},
        });
        let Ok(ResourceChange::TriggerNow {
            job,
            suspended,
            active_jobs,
            concurrency_policy,
        }) = review(&cron_jobs, &live, WriteProposal::TriggerNow)
        else {
            panic!("a trigger");
        };
        assert!(job.name().starts_with("nightly-manual-"), "{}", job.name());
        assert_eq!(job.owner_uid(), Some("u"));
        assert_eq!(job.body()["spec"], live["spec"]["jobTemplate"]["spec"]);
        assert_eq!(
            (suspended, active_jobs, concurrency_policy.as_str()),
            (true, 1, "Forbid")
        );
        let Ok(ResourceChange::TriggerNow { job: again, .. }) =
            review(&cron_jobs, &live, WriteProposal::TriggerNow)
        else {
            panic!("a trigger");
        };
        assert_ne!(job.name(), again.name(), "each review names a new Job");
        let rejected =
            |kind: &KindInfo, live: &Value| match review(kind, live, WriteProposal::TriggerNow) {
                Err(WriteError::Rejected(why)) => why,
                other => panic!("{other:?}"),
            };
        assert_eq!(rejected(&jobs, &live), "jobs cannot be triggered");
        let mut bare = live.clone();
        bare["spec"].as_object_mut().unwrap().remove("jobTemplate");
        assert_eq!(
            rejected(&cron_jobs, &bare),
            "Can't trigger it: it has no jobTemplate.spec Flint can read."
        );
    }

    // covers UP-134: a pause, hold or resume is for a ScaledObject only, from the state its
    // annotations say, and one that would change nothing, a pause over a `paused: "false"`, or a
    // count past an int32, is refused.
    #[test]
    fn a_review_of_a_pause_reads_the_state_and_checks_the_kind() {
        use crate::autoscaler_hold::{HoldState, KEDA_PAUSED, KEDA_PAUSED_REPLICAS};
        let scaled = kind_info(resource(
            "keda.sh",
            "v1alpha1",
            "ScaledObject",
            "scaledobjects",
        ));
        let deployments = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        let scaling = json!({"metadata": {"name": "web"}});
        let held = json!({"metadata": {"annotations": {KEDA_PAUSED_REPLICAS: "2"}}});
        let paused = json!({"metadata": {"annotations": {KEDA_PAUSED: "true"}}});
        let unreadable = json!({"metadata": {"annotations": {KEDA_PAUSED: "false"}}});
        let hold = |replicas| WriteProposal::Autoscaler(HoldChange::Hold { replicas });
        assert_eq!(
            review(
                &scaled,
                &unreadable,
                WriteProposal::Autoscaler(HoldChange::Resume)
            ),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Resume,
                from: HoldState::Unreadable,
                workload: Default::default(),
            })
        );
        let mut reported = scaling.clone();
        reported["status"] = json!({"conditions": [{"type": "Paused", "status": "True"}]});
        let refused = review(
            &scaled,
            &reported,
            WriteProposal::Autoscaler(HoldChange::Resume),
        );
        assert!(
            matches!(&refused, Err(WriteError::Rejected(why))
                if why.contains("though KEDA reports it paused")),
            "{refused:?}"
        );
        assert_eq!(
            review(&scaled, &scaling, hold(3)),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Hold { replicas: 3 },
                from: HoldState::Scaling,
                workload: Default::default(),
            })
        );
        assert_eq!(
            review(&scaled, &held, WriteProposal::Autoscaler(HoldChange::Pause)),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Pause,
                from: HoldState::Held(2),
                workload: Default::default(),
            })
        );
        assert_eq!(
            review(
                &scaled,
                &held,
                WriteProposal::Autoscaler(HoldChange::Resume)
            ),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Resume,
                from: HoldState::Held(2),
                workload: Default::default(),
            })
        );
        for (live, proposal) in [
            (&held, hold(2)),
            (&paused, WriteProposal::Autoscaler(HoldChange::Pause)),
            (&unreadable, WriteProposal::Autoscaler(HoldChange::Pause)),
            (&scaling, WriteProposal::Autoscaler(HoldChange::Resume)),
            (&scaling, hold(i32::MAX as u32 + 1)),
        ] {
            assert!(
                matches!(
                    review(&scaled, live, proposal.clone()),
                    Err(WriteError::Rejected(_))
                ),
                "{proposal:?} on {live}"
            );
        }
        assert_eq!(
            review(&deployments, &scaling, hold(3)),
            Err(WriteError::Rejected(
                "deployments cannot be paused or held".to_owned()
            ))
        );
    }

    // covers UP-135: an HPA's hold or resume is reviewed from its range and saved hold; one KEDA
    // runs, one whose saved hold can't be read, a hold at 0 and a pause are refused.
    #[test]
    fn a_review_of_an_hpa_hold_reads_its_range_and_saved_hold() {
        use crate::autoscaler_hold::{HPA_HELD, HoldState, ReplicaRange, SavedHold};
        let hpas = kind_info(resource(
            "autoscaling",
            "v2",
            "HorizontalPodAutoscaler",
            "horizontalpodautoscalers",
        ));
        let hpa = |min: u32, max: u32, annotations: Value| {
            json!({"metadata": {"name": "web", "annotations": annotations},
                   "spec": {"minReplicas": min, "maxReplicas": max}})
        };
        let record = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        let scaling = hpa(2, 10, json!({}));
        let held = hpa(3, 3, json!({HPA_HELD: record}));
        let hold = |replicas| WriteProposal::Autoscaler(HoldChange::Hold { replicas });
        let resume = WriteProposal::Autoscaler(HoldChange::Resume);
        assert_eq!(
            review(&hpas, &scaling, hold(4)),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Hold { replicas: 4 },
                from: HoldState::Range {
                    now: ReplicaRange { min: 2, max: 10 },
                    saved: None,
                },
                workload: Default::default(),
            })
        );
        assert_eq!(
            review(&hpas, &held, resume.clone()),
            Ok(ResourceChange::Autoscaler {
                change: HoldChange::Resume,
                from: HoldState::Range {
                    now: ReplicaRange { min: 3, max: 3 },
                    saved: Some(SavedHold {
                        range: ReplicaRange { min: 2, max: 10 },
                        held: 3,
                    }),
                },
                workload: Default::default(),
            })
        );
        let mut keda = scaling.clone();
        keda["metadata"]["ownerReferences"] =
            json!([{"apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": "web"}]);
        let bad = hpa(3, 3, json!({HPA_HELD: "{}"}));
        for (live, proposal, why) in [
            (
                &scaling,
                resume.clone(),
                "Nothing to change: it is not held.",
            ),
            (
                &held,
                hold(3),
                "Nothing to change: it is held at 3 replicas already.",
            ),
            (
                &scaling,
                hold(0),
                "Can't hold it: it holds from 1 to 100000 replicas",
            ),
            (
                &keda,
                hold(2),
                "Can't hold it: it is run by a KEDA ScaledObject",
            ),
            (
                &bad,
                resume.clone(),
                "Can't resume it: it has a replica range or",
            ),
            (&bad, hold(2), "Can't hold it: it has a replica range or"),
            (
                &scaling,
                WriteProposal::Autoscaler(HoldChange::Pause),
                "Can't pause it: it has no pause",
            ),
        ] {
            let result = review(&hpas, live, proposal.clone());
            assert!(
                matches!(&result, Err(WriteError::Rejected(text)) if text.starts_with(why)),
                "{proposal:?} on {live}: {result:?}"
            );
        }
    }

    // covers UP-53: a review reads the count it changes from, and each action is for its kinds.
    #[test]
    fn a_review_reads_the_count_and_checks_the_kind() {
        let deployments = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        let nodes = kind_info(resource("", "v1", "Node", "nodes"));
        let live = json!({"spec": {"replicas": 2}});
        assert_eq!(
            review(&deployments, &live, WriteProposal::Scale { to: 5 }),
            Ok(ResourceChange::Scale { from: 2, to: 5 })
        );
        let too_many = i32::MAX as u32 + 1;
        assert!(matches!(
            review(&deployments, &live, WriteProposal::Scale { to: too_many }),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            review(
                &deployments,
                &json!({"spec": {}}),
                WriteProposal::Scale { to: 5 }
            ),
            Err(WriteError::Failed(_))
        ));
        assert!(matches!(
            review(&nodes, &live, WriteProposal::Scale { to: 5 }),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            review(&nodes, &live, WriteProposal::RolloutRestart),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            review(&deployments, &live, WriteProposal::Cordon),
            Err(WriteError::Rejected(_))
        ));
        let drain = WriteProposal::Drain {
            delete_emptydir_data: true,
            force: false,
        };
        assert_eq!(
            review(&nodes, &live, drain),
            Ok(ResourceChange::Drain {
                delete_emptydir_data: true,
                force: false
            })
        );
        assert_eq!(
            review(&deployments, &live, WriteProposal::Delete),
            Ok(ResourceChange::Delete)
        );
    }

    // covers UP-53: a custom resource is scaled from the count at its definition's path, and
    // only once that path is known.
    #[test]
    fn a_custom_resource_review_reads_its_own_replica_path() {
        use crate::action_kinds::{ScalePaths, ScaleSubresource};
        let unread = KindInfo {
            scale: ScaleSubresource::Unread,
            ..kind_info(resource("example.dev", "v1", "Widget", "widgets"))
        };
        let paths = ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
        let widgets = KindInfo {
            scale: ScaleSubresource::Paths(paths),
            ..unread.clone()
        };
        let live = json!({"spec": {"size": 4, "replicas": 9}});
        assert_eq!(
            review(&widgets, &live, WriteProposal::Scale { to: 1 }),
            Ok(ResourceChange::Scale { from: 4, to: 1 })
        );
        assert!(matches!(
            review(
                &widgets,
                &json!({"spec": {"replicas": 9}}),
                WriteProposal::Scale { to: 1 }
            ),
            Err(WriteError::Failed(_))
        ));
        assert!(matches!(
            review(&unread, &live, WriteProposal::Scale { to: 1 }),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            review(&widgets, &live, WriteProposal::RolloutRestart),
            Err(WriteError::Rejected(_))
        ));
    }

    // covers UP-53: delete names the reviewed object by uid.
    #[tokio::test]
    async fn delete_sends_the_uid() {
        let (client, log) = fake(Arc::new(ok));
        delete(&mut writes(client, open()), &deployment())
            .await
            .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "DELETE");
        assert_eq!(
            seen[0].path,
            "/apis/apps/v1/namespaces/demo/deployments/web"
        );
        assert_eq!(seen[0].body["preconditions"]["uid"], "uid-web");
    }

    #[tokio::test]
    async fn api_path_allows_rbac_names_in_reads_and_deletes() {
        let name = "system:controller:job-controller";
        let resource = resource(
            "rbac.authorization.k8s.io",
            "v1",
            "ClusterRole",
            "clusterroles",
        );
        let kind = KindInfo {
            namespaced: false,
            ..kind_info(resource.clone())
        };
        let object = ActionObject {
            resource,
            namespace: None,
            name: name.into(),
            uid: "uid-role".into(),
        };
        let (client, log) = fake(Arc::new(move |seen| {
            if seen.method == "GET" {
                return (
                    200,
                    json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
                           "metadata": {"name": name, "uid": "uid-role"}}),
                );
            }
            ok(seen)
        }));

        let role = crate::read::get(&client, &kind, None, name).await.unwrap();
        assert_eq!(role.name_any(), name);
        delete(&mut writes(client, open()), &object).await.unwrap();

        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].method, "GET");
        assert_eq!(seen[1].method, "DELETE");
        let path = format!("/apis/rbac.authorization.k8s.io/v1/clusterroles/{name}");
        assert_eq!(seen[0].path, path);
        assert_eq!(seen[1].path, path);
    }

    #[tokio::test]
    async fn api_path_rejects_hostile_deletes_before_sending_a_request() {
        let (client, log) = fake(Arc::new(ok));
        let mut gate = writes(client, open());
        for name in ["a/b", "..", "x?y", "x#y", "%2F"] {
            let mut object = deployment();
            object.name = name.to_owned();
            assert!(matches!(
                delete(&mut gate, &object).await,
                Err(ActionError::Unsupported(_))
            ));
        }
        let mut object = deployment();
        object.namespace = Some("demo/deployments".into());
        assert!(matches!(
            delete(&mut gate, &object).await,
            Err(ActionError::Unsupported(_))
        ));
        object.namespace = Some("demo".into());
        object.resource.plural = "Deployments".into();
        assert!(matches!(
            delete(&mut gate, &object).await,
            Err(ActionError::Unsupported(_))
        ));
        assert!(log.lock().unwrap().is_empty());
    }

    // covers UP-52, UP-53: a conflict is said once, for a new review: nothing retries.
    #[tokio::test]
    async fn a_conflict_comes_back_without_a_retry() {
        let (client, log) = fake(Arc::new(|_| (409, status(409, "Conflict"))));
        let mut gated = writes(client, open());
        for result in [
            delete(&mut gated, &deployment()).await,
            scale(&mut gated, &deployment(), 2, 3).await,
            rollout_restart(&mut gated, &deployment()).await,
            set_cordoned(&mut gated, &node(), true).await,
        ] {
            assert!(
                matches!(result, Err(ActionError::Conflict(_))),
                "{result:?}"
            );
        }
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    // covers UP-52: a patch refused for its uid means the object was replaced: review it again.
    // Any other invalid patch is a failure.
    #[tokio::test]
    async fn a_refused_uid_is_a_conflict() {
        let invalid = |field: &str| {
            json!({
                "apiVersion": "v1", "kind": "Status", "status": "Failure", "code": 422,
                "reason": "Invalid", "message": "invalid",
                "details": {"causes": [{"reason": "FieldValueInvalid", "field": field,
                                        "message": "invalid"}]},
            })
        };
        let uid = invalid("metadata.uid");
        let (client, _log) = fake(Arc::new(move |_| (422, uid.clone())));
        let mut gated = writes(client, open());
        let result = rollout_restart(&mut gated, &deployment()).await;
        assert!(
            matches!(result, Err(ActionError::Conflict(_))),
            "{result:?}"
        );
        let result = set_cordoned(&mut gated, &node(), true).await;
        assert!(
            matches!(result, Err(ActionError::Conflict(_))),
            "{result:?}"
        );

        let other = invalid("spec.replicas");
        let (client, _log) = fake(Arc::new(move |_| (422, other.clone())));
        let result = scale(&mut writes(client, open()), &deployment(), 2, 3).await;
        assert!(matches!(result, Err(ActionError::Failed(_))), "{result:?}");
    }

    // covers UP-54: with the gate closed, no action sends anything.
    #[tokio::test]
    async fn a_closed_gate_sends_nothing() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, Arc::new(AtomicBool::new(true)));
        let refused = Err(ActionError::Refused(refusal()));
        assert_eq!(delete(&mut gated, &deployment()).await, refused);
        assert_eq!(scale(&mut gated, &deployment(), 2, 1).await, refused);
        assert_eq!(rollout_restart(&mut gated, &deployment()).await, refused);
        assert_eq!(set_cordoned(&mut gated, &node(), true).await, refused);
        let report = drain(&mut gated, &node(), &DrainOptions::default()).await;
        assert!(!report.cordoned);
        assert_eq!(report.stopped, Some(WriteError::Refused(refusal())));
        assert!(log.lock().unwrap().is_empty());
    }

    // covers UP-52, UP-53: scale tests the uid and the reviewed count, in one JSON Patch.
    #[tokio::test]
    async fn scale_tests_the_reviewed_count() {
        let (client, log) = fake(Arc::new(ok));
        scale(&mut writes(client, open()), &deployment(), 2, 3)
            .await
            .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(seen[0].method, "PATCH");
        assert_eq!(
            seen[0].path,
            "/apis/apps/v1/namespaces/demo/deployments/web/scale"
        );
        assert_eq!(
            seen[0].body,
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "uid-web"},
                {"op": "test", "path": "/spec/replicas", "value": 2},
                {"op": "replace", "path": "/spec/replicas", "value": 3},
            ])
        );
    }

    // covers UP-53: a custom resource is patched itself, at the field its review read, and not
    // at all while its replica paths are not known.
    #[tokio::test]
    async fn a_custom_resource_is_scaled_at_its_reviewed_field() {
        use crate::action_kinds::{ScalePaths, ScaleSubresource};
        let (client, log) = fake(Arc::new(ok));
        let mut gate = writes(client, open());
        let widget = ActionObject {
            resource: resource("example.dev", "v1", "Widget", "widgets"),
            ..deployment()
        };
        let unread = KindInfo {
            scale: ScaleSubresource::Unread,
            ..kind_info(widget.resource.clone())
        };
        let paths = ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
        let mode = PatchMode::default();
        let result = send_scale(&mut gate, &unread, &widget, Some(&paths), 2, 3, mode).await;
        assert!(matches!(result, Err(ActionError::Unsupported(_))));
        let widgets = KindInfo {
            scale: ScaleSubresource::Paths(paths.clone()),
            ..unread
        };
        let result = send_scale(&mut gate, &widgets, &widget, None, 2, 3, mode).await;
        assert!(matches!(result, Err(ActionError::Unsupported(_))));
        assert!(log.lock().unwrap().is_empty());
        send_scale(&mut gate, &widgets, &widget, Some(&paths), 2, 3, mode)
            .await
            .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(
            seen[0].path,
            "/apis/example.dev/v1/namespaces/demo/widgets/web"
        );
        assert_eq!(
            seen[0].body,
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "uid-web"},
                {"op": "test", "path": "/spec/size", "value": 2},
                {"op": "replace", "path": "/spec/size", "value": 3},
            ])
        );
    }

    // covers UP-53: the scale subresource omits a count of zero, so that is an empty spec.
    #[tokio::test]
    async fn scale_from_zero_tests_an_empty_spec() {
        let (client, log) = fake(Arc::new(ok));
        scale(&mut writes(client, open()), &deployment(), 0, 3)
            .await
            .unwrap();
        assert_eq!(
            log.lock().unwrap()[0].body,
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "uid-web"},
                {"op": "test", "path": "/spec", "value": {}},
                {"op": "add", "path": "/spec/replicas", "value": 3},
            ])
        );
    }

    fn held_target() -> WriteTarget {
        WriteTarget {
            cluster: "dev".into(),
            server: None,
            kind: crate::read::KindId::new("apps", "deployments"),
            namespace: Some("demo".into()),
            name: "web".into(),
            uid: Some("uid-web".into()),
            resource_version: None,
        }
    }

    fn held_live() -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web",
                         "resourceVersion": "42"},
            "spec": {"replicas": 2, "template": {"metadata": {"annotations": {"keep": "me"}}}},
        })
    }

    // covers UP-53: a restart reviewed before another restart ran is a conflict, and sends no
    // patch; a status update does not change the mark.
    #[tokio::test]
    async fn a_restart_after_another_restart_is_a_conflict() {
        let mut live = held_live();
        live["spec"]["template"]["metadata"]["annotations"][RESTARTED_AT] = json!("t1");
        let reviewed = Reviewed {
            restarted_at: Some(restarted_at(&live)),
            ..Default::default()
        };
        let run_on = |live: Value| {
            let reviewed = reviewed.clone();
            async move {
                let reply: Reply = Arc::new(move |seen| {
                    if seen.method == "GET" {
                        (200, live.clone())
                    } else {
                        ok(seen)
                    }
                });
                let (client, log) = fake(reply);
                let kind = kind_info(resource("apps", "v1", "Deployment", "deployments"));
                let target = held_target();
                let change = ResourceChange::RolloutRestart;
                let result = run(
                    &mut writes(client, open()),
                    &kind,
                    &target,
                    &change,
                    &reviewed,
                    None,
                )
                .await
                .map(drop);
                let patches = log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.method == "PATCH")
                    .count();
                (result, patches)
            }
        };
        let mut status = live.clone();
        status["status"] = json!({"observedGeneration": 3});
        assert_eq!(run_on(status).await, (Ok(()), 1));
        let mut restarted = live.clone();
        restarted["spec"]["template"]["metadata"]["annotations"][RESTARTED_AT] = json!("t2");
        assert_eq!(run_on(restarted).await, (Err(WriteError::Conflict), 0));
    }

    // covers UP-53: a single delete removes only the version reviewed. It sends that version as
    // a precondition, and an object changed since the review, a status update too, is a
    // conflict that sends no delete. A 409 from the server is a conflict too.
    #[tokio::test]
    async fn a_single_delete_is_bound_to_the_reviewed_version() {
        let run_on = |live: Value, answer: u16| async move {
            let reply: Reply = Arc::new(move |seen| match seen.method.as_str() {
                "GET" => (200, live.clone()),
                _ if answer == 409 => (409, status(409, "Conflict")),
                _ => ok(seen),
            });
            let (client, log) = fake(reply);
            let kind = kind_info(resource("apps", "v1", "Deployment", "deployments"));
            let target = WriteTarget {
                resource_version: Some("42".into()),
                ..held_target()
            };
            let result = run(
                &mut writes(client, open()),
                &kind,
                &target,
                &ResourceChange::Delete,
                &Reviewed::default(),
                None,
            )
            .await
            .map(drop);
            let deletes: Vec<Value> = log
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.method == "DELETE")
                .map(|s| s.body["preconditions"].clone())
                .collect();
            (result, deletes)
        };
        let (result, deletes) = run_on(held_live(), 200).await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            deletes,
            [json!({"uid": "uid-web", "resourceVersion": "42"})]
        );
        let mut status_update = held_live();
        status_update["metadata"]["resourceVersion"] = json!("43");
        status_update["status"] = json!({"observedGeneration": 3});
        assert_eq!(
            run_on(status_update, 200).await,
            (Err(WriteError::Conflict), vec![])
        );
        let (result, deletes) = run_on(held_live(), 409).await;
        assert_eq!(result, Err(WriteError::Conflict));
        assert_eq!(deletes.len(), 1, "sent once, never again by itself");
    }

    // covers UP-53: a custom resource's scale reads its definition again before the patch: other
    // replica paths are a conflict, and a definition that cannot be read refuses it.
    #[tokio::test]
    async fn a_custom_scale_is_bound_to_the_reviewed_replica_paths() {
        use crate::action_kinds::ScaleSubresource;
        let reviewed_paths = ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
        let kind = KindInfo {
            scale: ScaleSubresource::Paths(reviewed_paths.clone()),
            ..kind_info(resource("example.dev", "v1", "Widget", "widgets"))
        };
        let reviewed = Reviewed {
            scale: Some(reviewed_paths),
            ..Default::default()
        };
        let crd = |path: &str| {
            json!({"apiVersion": "apiextensions.k8s.io/v1", "kind": "CustomResourceDefinition",
                   "metadata": {"name": "widgets.example.dev"},
                   "spec": {"group": "example.dev", "names": {"plural": "widgets"},
                            "versions": [{"name": "v1", "served": true, "subresources": {"scale":
                                {"specReplicasPath": path, "statusReplicasPath": ".status.size"}}}]}})
        };
        let run_with = |definition: Option<Value>| {
            let (kind, reviewed) = (kind.clone(), reviewed.clone());
            async move {
                let reply: Reply = Arc::new(move |seen| {
                    if seen.method != "GET" {
                        return ok(seen);
                    }
                    if seen.path.contains("customresourcedefinitions") {
                        return match &definition {
                            Some(crd) => (200, crd.clone()),
                            None => (403, status(403, "Forbidden")),
                        };
                    }
                    (
                        200,
                        json!({"apiVersion": "example.dev/v1", "kind": "Widget",
                               "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
                               "spec": {"size": 2, "other": 2}}),
                    )
                });
                let (client, log) = fake(reply);
                let change = ResourceChange::Scale { from: 2, to: 3 };
                let result = run(
                    &mut writes(client, open()),
                    &kind,
                    &held_target(),
                    &change,
                    &reviewed,
                    None,
                )
                .await
                .map(drop);
                let patches: Vec<String> = log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.method == "PATCH")
                    .map(|s| s.path.clone())
                    .collect();
                (result, patches)
            }
        };
        let (result, patches) = run_with(Some(crd(".spec.size"))).await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            patches,
            ["/apis/example.dev/v1/namespaces/demo/widgets/web"]
        );
        let (result, patches) = run_with(Some(crd(".spec.other"))).await;
        assert_eq!((result, patches.len()), (Err(WriteError::Conflict), 0));
        let (result, patches) = run_with(None).await;
        assert!(matches!(result, Err(WriteError::Failed(_))), "{result:?}");
        assert!(patches.is_empty());
    }

    // covers UP-53: a definition that moves the replica field after the recheck read it does not
    // move the write: the patch tests and sets the field reviewed, on the object itself, so the
    // server applies it there or refuses it.
    #[tokio::test]
    async fn a_custom_scale_writes_the_reviewed_field_after_the_definition_moves() {
        use crate::action_kinds::ScaleSubresource;
        let reviewed_paths = ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
        let kind = KindInfo {
            scale: ScaleSubresource::Paths(reviewed_paths.clone()),
            ..kind_info(resource("example.dev", "v1", "Widget", "widgets"))
        };
        let reviewed = Reviewed {
            scale: Some(reviewed_paths),
            ..Default::default()
        };
        let definition_reads = Arc::new(AtomicUsize::new(0));
        let reads = definition_reads.clone();
        let reply: Reply = Arc::new(move |seen| {
            if seen.method != "GET" {
                return ok(seen);
            }
            if seen.path.contains("customresourcedefinitions") {
                // The recheck's read sees the reviewed path; any later one, another.
                let path = match reads.fetch_add(1, Ordering::SeqCst) {
                    0 => ".spec.size",
                    _ => ".spec.other",
                };
                return (
                    200,
                    json!({"apiVersion": "apiextensions.k8s.io/v1",
                           "kind": "CustomResourceDefinition",
                           "metadata": {"name": "widgets.example.dev"},
                           "spec": {"group": "example.dev", "names": {"plural": "widgets"},
                                    "versions": [{"name": "v1", "served": true,
                                        "subresources": {"scale": {"specReplicasPath": path,
                                            "statusReplicasPath": ".status.size"}}}]}}),
                );
            }
            (
                200,
                json!({"apiVersion": "example.dev/v1", "kind": "Widget",
                       "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
                       "spec": {"size": 2, "other": 2}}),
            )
        });
        let (client, log) = fake(reply);
        let change = ResourceChange::Scale { from: 2, to: 3 };
        run(
            &mut writes(client, open()),
            &kind,
            &held_target(),
            &change,
            &reviewed,
            None,
        )
        .await
        .unwrap();
        assert_eq!(definition_reads.load(Ordering::SeqCst), 1);
        let seen = log.lock().unwrap();
        let patch = seen.iter().find(|s| s.method == "PATCH").unwrap();
        assert_eq!(
            patch.path,
            "/apis/example.dev/v1/namespaces/demo/widgets/web"
        );
        assert_eq!(
            patch.body,
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "uid-web"},
                {"op": "test", "path": "/spec/size", "value": 2},
                {"op": "replace", "path": "/spec/size", "value": 3},
            ])
        );
    }

    /// The PATCH a dry run of `change` sends, with the object at [`held_live`].
    async fn dry_run_patch(change: ResourceChange) -> Seen {
        let live = held_live();
        let reviewed = Reviewed {
            spec: ReviewedSpec::of(&live),
            hold_spec: true,
            scale: matches!(change, ResourceChange::Scale { .. }).then(ScalePaths::built_in),
            ..Default::default()
        };
        let reply: Reply = Arc::new(move |seen| {
            if seen.method == "GET" {
                (200, live.clone())
            } else {
                ok(seen)
            }
        });
        let (client, log) = fake(reply);
        let kind = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        dry_run(
            &mut writes(client, open()),
            &kind,
            &held_target(),
            &change,
            &reviewed,
        )
        .await
        .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 2, "one read, one patch");
        assert_eq!(seen[1].method, "PATCH");
        seen[1].clone()
    }

    // covers UP-100: a held scale tests the version the recheck read, on a dry run.
    #[tokio::test]
    async fn a_held_scale_tests_the_version_read() {
        let seen = dry_run_patch(ResourceChange::Scale { from: 2, to: 3 }).await;
        assert_eq!(
            seen.path,
            "/apis/apps/v1/namespaces/demo/deployments/web/scale"
        );
        assert_eq!(seen.query, "fieldManager=flint&dryRun=All");
        assert_eq!(
            seen.body,
            json!([
                {"op": "test", "path": "/metadata/uid", "value": "uid-web"},
                {"op": "test", "path": "/metadata/resourceVersion", "value": "42"},
                {"op": "test", "path": "/spec/replicas", "value": 2},
                {"op": "replace", "path": "/spec/replicas", "value": 3},
            ])
        );
    }

    // covers UP-100: a held restart tests the version read and keeps the other annotations.
    #[tokio::test]
    async fn a_held_restart_tests_the_version_read() {
        let seen = dry_run_patch(ResourceChange::RolloutRestart).await;
        assert_eq!(seen.path, "/apis/apps/v1/namespaces/demo/deployments/web");
        assert_eq!(seen.query, "fieldManager=flint&dryRun=All");
        let operations = seen.body.as_array().expect("a JSON Patch");
        assert_eq!(
            operations[..2],
            [
                json!({"op": "test", "path": "/metadata/uid", "value": "uid-web"}),
                json!({"op": "test", "path": "/metadata/resourceVersion", "value": "42"}),
            ]
        );
        let annotations = "/spec/template/metadata/annotations";
        assert_eq!(
            operations[2],
            json!({"op": "test", "path": annotations, "value": {"keep": "me"}})
        );
        assert_eq!(operations[3]["op"], "add");
        assert_eq!(operations[3]["path"], annotations);
        assert_eq!(operations[3]["value"]["keep"], "me");
        assert!(operations[3]["value"][RESTARTED_AT].is_string());
    }

    // covers #879: a restart's generation is its own only if the stored template carries the
    // stamp it sent; a stamp stripped or replaced by the cluster leaves the old pods' generation.
    #[test]
    fn a_restart_stores_its_generation_only_with_its_stamp() {
        let answer = |stamp: Option<&str>| {
            let annotations = stamp.map_or_else(|| json!({}), |s| json!({RESTARTED_AT: s}));
            json!({"metadata": {"generation": 4},
                   "spec": {"template": {"metadata": {"annotations": annotations}}}})
        };
        assert_eq!(
            restart_stored(&answer(Some("t2")), "t2"),
            Stored::Generation(4)
        );
        for stamp in [None, Some("t1")] {
            assert!(
                matches!(restart_stored(&answer(stamp), "t2"), Stored::Altered(_)),
                "{stamp:?}"
            );
        }
        let no_generation = json!({"spec": {"template": {"metadata": {
            "annotations": {RESTARTED_AT: "t2"}}}}});
        assert_eq!(restart_stored(&no_generation, "t2"), Stored::Unknown);
    }

    /// The `restartedAt` a restart's JSON Patch writes.
    fn restart_stamp(body: &Value) -> Option<&str> {
        let added = body.as_array()?.iter().find(|op| op["op"] == "add")?;
        added["value"]
            .get(RESTARTED_AT)
            .or_else(|| {
                added
                    .pointer("/value/annotations")
                    .and_then(|a| a.get(RESTARTED_AT))
            })?
            .as_str()
    }

    // covers UP-53: a name or namespace that is not one path segment reaches no PATCH.
    #[tokio::test]
    async fn a_patch_needs_plain_path_segments() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, open());
        let names = ["web#x", "web?dryRun=All", "web/x", "web%23", "..", ""];
        let objects = names
            .iter()
            .map(|name| ActionObject {
                name: (*name).to_owned(),
                ..deployment()
            })
            .chain(
                ["demo#x", "demo/x", "demo.x"]
                    .iter()
                    .map(|namespace| ActionObject {
                        namespace: Some((*namespace).to_owned()),
                        ..deployment()
                    }),
            );
        for object in objects {
            for result in [
                scale(&mut gated, &object, 2, 3).await,
                rollout_restart(&mut gated, &object).await,
                set_cordoned(&mut gated, &object, true).await,
            ] {
                assert!(
                    matches!(result, Err(ActionError::Unsupported(_))),
                    "{object:?}: {result:?}"
                );
            }
        }
        assert!(log.lock().unwrap().is_empty());
    }

    // covers UP-53: only a 2xx carrying the object patched is a success, on every PATCH.
    #[tokio::test]
    async fn a_patch_answer_must_be_the_object() {
        let page = || json!("<html>Sign in</html>");
        let answers: Vec<(u16, Value)> = vec![
            (302, page()),
            (302, json!("")),
            (200, page()),
            (200, json!("")),
            (
                200,
                json!({"kind": "Status", "status": "Success", "metadata": {}}),
            ),
            (
                200,
                json!({"kind": "Deployment", "metadata": {"uid": "another"}}),
            ),
            (200, json!({"kind": "Node", "metadata": {"uid": "another"}})),
            (
                200,
                json!({"kind": "Scale", "metadata": {"uid": "another"}}),
            ),
        ];
        for (code, answer) in answers {
            let sent = answer.clone();
            let (client, _log) = fake(Arc::new(move |_| (code, sent.clone())));
            let mut gated = writes(client, open());
            for result in [
                scale(&mut gated, &deployment(), 2, 3).await,
                rollout_restart(&mut gated, &deployment()).await,
                set_cordoned(&mut gated, &node(), true).await,
            ] {
                assert!(
                    matches!(result, Err(ActionError::Failed(_))),
                    "{code} {answer}: {result:?}"
                );
            }
        }
    }

    // covers UP-53: a webhook's 422 without causes keeps its reason and is no stale review.
    #[tokio::test]
    async fn a_webhook_refusal_is_not_a_failed_patch_test() {
        let refused = json!({"apiVersion": "v1", "kind": "Status", "status": "Failure",
                             "code": 422, "reason": "Invalid", "details": {},
                             "message": "admission webhook denied the request: rollout freeze"});
        let (client, _log) = fake(Arc::new(move |_| (422, refused.clone())));
        let result = scale(&mut writes(client, open()), &deployment(), 2, 3).await;
        assert!(
            matches!(&result, Err(ActionError::Failed(text)) if text.contains("rollout freeze")),
            "{result:?}"
        );
    }

    /// A gate that takes a moment and says when it answered.
    struct SlowGate {
        client: Client,
        answered: Arc<Mutex<Option<jiff::Timestamp>>>,
    }

    impl ActionGate for SlowGate {
        async fn client(&mut self) -> Result<Client, ActionError> {
            tokio::time::sleep(Duration::from_millis(5)).await;
            *self.answered.lock().unwrap() = Some(jiff::Timestamp::now());
            Ok(self.client.clone())
        }
    }

    // covers UP-53: a restart tests the `restartedAt` its recheck read, so one that ran in
    // between is a conflict at the server, not a second restart.
    #[tokio::test]
    async fn a_restart_tests_the_restart_it_read() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, open());
        let live = json!({"spec": {"template": {"metadata": {
            "annotations": {RESTARTED_AT: "t1"},
        }}}});
        send_restart(&mut gated, &deployment(), &live, PatchMode::default())
            .await
            .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(
            seen[0].body[1],
            json!({"op": "test", "path": "/spec/template/metadata/annotations",
                   "value": {RESTARTED_AT: "t1"}})
        );
        assert_ne!(restart_stamp(&seen[0].body), Some("t1"));
    }

    // covers UP-53: a restart is stamped once the gate has answered, not before a slow check.
    #[tokio::test]
    async fn a_restart_is_stamped_after_the_gate() {
        let (client, log) = fake(Arc::new(ok));
        let answered = Arc::default();
        let mut gate = SlowGate {
            client,
            answered: Arc::clone(&answered),
        };
        rollout_restart(&mut gate, &deployment()).await.unwrap();
        let answered = answered.lock().unwrap().expect("the gate was asked");
        let seen = log.lock().unwrap();
        let stamp: jiff::Timestamp = restart_stamp(&seen[0].body).unwrap().parse().unwrap();
        assert!(stamp >= answered, "{stamp} is before {answered}");
    }

    // covers UP-53: a paused Deployment would accept a restart and restart nothing.
    #[test]
    fn a_paused_deployment_is_not_restarted() {
        let deployments = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        let paused = json!({"spec": {"paused": true}});
        assert!(matches!(
            review(&deployments, &paused, WriteProposal::RolloutRestart),
            Err(WriteError::Rejected(_))
        ));
    }

    // covers #892: a workload updated OnDelete would accept a restart and restart no pod.
    #[test]
    fn an_on_delete_workload_is_not_restarted() {
        for (kind, plural) in [("StatefulSet", "statefulsets"), ("DaemonSet", "daemonsets")] {
            let info = kind_info(resource("apps", "v1", kind, plural));
            let on_delete = json!({"spec": {"updateStrategy": {"type": "OnDelete"}}});
            let Err(WriteError::Rejected(why)) =
                review(&info, &on_delete, WriteProposal::RolloutRestart)
            else {
                panic!("a {kind} updated OnDelete was reviewed for a restart");
            };
            assert!(why.contains("change only when deleted"), "{why}");
            let rolling = json!({"spec": {"updateStrategy": {"type": "RollingUpdate"}}});
            assert!(review(&info, &rolling, WriteProposal::RolloutRestart).is_ok());
        }
    }

    // covers UP-52: a failed test names no field and is a conflict; a validation error names
    // one and is not.
    #[tokio::test]
    async fn a_failed_patch_test_is_a_conflict() {
        let bare = json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "code": 422,
                          "reason": "Invalid", "message": GENERIC_INVALID, "details": {}});
        let (client, log) = fake(Arc::new(move |_| (422, bare.clone())));
        let result = scale(&mut writes(client, open()), &deployment(), 2, 3).await;
        assert!(
            matches!(result, Err(ActionError::Conflict(_))),
            "{result:?}"
        );
        assert_eq!(log.lock().unwrap().len(), 1, "not retried");
    }

    // covers UP-163: an undo whose JSON Patch test fails (the API server's 422) or that the
    // server refuses as a conflict (409) is said as the Deployment changed since the review, sent
    // once and never retried.
    #[tokio::test]
    async fn a_failed_undo_precondition_says_the_deployment_changed() {
        let template = |image: &str| {
            json!({"metadata": {"labels": {"app": "web"}},
                   "spec": {"containers": [{"name": "web", "image": image}]}})
        };
        let revision = |n: &str| json!({ rollout_undo::REVISION: n });
        let live = json!({
            "metadata": {"name": "web", "uid": "uid-web", "annotations": revision("3")},
            "spec": {"template": template("web:3")},
        });
        let replica_set = |n: &str, image: &str| {
            json!({"metadata": {"name": format!("web-{n}"), "annotations": revision(n),
                                "ownerReferences": [{"uid": "uid-web", "controller": true}]},
                   "spec": {"template": template(image)}})
        };
        let sets = [replica_set("2", "web:2"), replica_set("3", "web:3")];
        let plan = rollout_undo::plan(&live, &sets).unwrap();
        let kind = kind_info(resource("apps", "v1", "Deployment", "deployments"));
        let held = Held {
            resource_version: "42".to_owned(),
        };
        let mode = PatchMode {
            dry_run: false,
            held: Some(&held),
        };
        let bare = json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "code": 422,
                          "reason": "Invalid", "message": GENERIC_INVALID, "details": {}});
        for (code, answer) in [(422, bare), (409, status(409, "Conflict"))] {
            let (client, log) = fake(Arc::new(move |_| (code, answer.clone())));
            let mut gated = writes(client, open());
            let result = send_undo(&mut gated, &kind, &deployment(), &plan, mode).await;
            let Err(error) = result else {
                panic!("{code}: refused");
            };
            assert!(
                matches!(error, ActionError::Conflict(_)),
                "{code}: {error:?}"
            );
            let said = WriteError::from(error);
            assert_eq!(said, WriteError::Conflict, "{code}");
            assert!(said.to_string().contains("changed since"), "{said}");
            assert_eq!(log.lock().unwrap().len(), 1, "{code}: not retried");
        }
    }

    // covers UP-53: only workloads with replicas can be scaled, and nothing is sent otherwise.
    #[tokio::test]
    async fn scale_refuses_other_kinds() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, open());
        for (group, plural) in [
            ("", "pods"),
            ("apps", "daemonsets"),
            ("example.com", "widgets"),
        ] {
            let object = ActionObject {
                resource: resource(group, "v1", "Other", plural),
                ..deployment()
            };
            let result = scale(&mut gated, &object, 1, 2).await;
            assert!(
                matches!(result, Err(ActionError::Unsupported(_))),
                "{plural}"
            );
        }
        assert!(log.lock().unwrap().is_empty());
    }

    // covers UP-53
    #[tokio::test]
    async fn rollout_restart_annotates_the_pod_template() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, open());
        rollout_restart(&mut gated, &deployment()).await.unwrap();
        {
            let seen = log.lock().unwrap();
            assert_eq!(
                seen[0].path,
                "/apis/apps/v1/namespaces/demo/deployments/web"
            );
            let operations = seen[0].body.as_array().expect("a JSON Patch");
            assert_eq!(
                operations[..2],
                [
                    json!({"op": "test", "path": "/metadata/uid", "value": "uid-web"}),
                    // No annotations yet: tested by the metadata they would be in.
                    json!({"op": "test", "path": "/spec/template/metadata",
                           "value": {"labels": {"app": "web"}}}),
                ]
            );
            assert_eq!(operations[2]["path"], "/spec/template/metadata/annotations");
            assert!(restart_stamp(&seen[0].body).is_some());
        }
        let pod = ActionObject {
            resource: resource("", "v1", "Pod", "pods"),
            ..deployment()
        };
        assert!(matches!(
            rollout_restart(&mut gated, &pod).await,
            Err(ActionError::Unsupported(_))
        ));
        assert_eq!(log.lock().unwrap().len(), 1, "nothing sent for a pod");
    }

    // covers UP-53
    #[tokio::test]
    async fn cordon_and_uncordon_set_the_node_by_uid() {
        let (client, log) = fake(Arc::new(ok));
        let mut gated = writes(client, open());
        set_cordoned(&mut gated, &node(), true).await.unwrap();
        set_cordoned(&mut gated, &node(), false).await.unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(seen[0].path, "/api/v1/nodes/worker");
        assert_eq!(seen[0].body["spec"]["unschedulable"], true);
        assert_eq!(seen[1].body["spec"]["unschedulable"], false);
        assert_eq!(seen[0].body["metadata"]["uid"], "uid-node");
    }

    fn pod(name: &str, owner: Option<&str>, extra: Value) -> Value {
        let mut value = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}")},
            "spec": {"containers": [{"name": "c"}]},
            "status": {"phase": "Running"},
        });
        if let Some(kind) = owner {
            value["metadata"]["ownerReferences"] = json!([{
                "apiVersion": "apps/v1", "kind": kind, "name": "owner", "uid": "o",
                "controller": true,
            }]);
        }
        json_merge(&mut value, extra);
        value
    }

    fn json_merge(into: &mut Value, from: Value) {
        match (into, from) {
            (Value::Object(into), Value::Object(from)) => {
                for (key, value) in from {
                    json_merge(into.entry(key).or_insert(Value::Null), value);
                }
            }
            (into, from) => *into = from,
        }
    }

    fn pod_list(pods: Vec<Value>) -> Value {
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": pods})
    }

    fn named(name: &str) -> PodName {
        PodName {
            namespace: "demo".into(),
            name: name.into(),
        }
    }

    fn evicted_pod(path: &str) -> Option<&str> {
        path.strip_suffix("/eviction")?.rsplit('/').next()
    }

    fn quick() -> DrainOptions {
        DrainOptions {
            wait: Duration::from_millis(30),
            poll: Duration::from_millis(5),
            ..Default::default()
        }
    }

    /// Answers a drain: the node's patch, `pods`, evictions by `evict`, and every pod gone.
    fn drain_server(
        pods: Vec<Value>,
        evict: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static,
    ) -> Reply {
        let tried = Mutex::new(BTreeSet::new());
        Arc::new(move |seen| match seen.method.as_str() {
            "PATCH" => (200, node_object("uid-node")),
            "POST" => {
                let name = evicted_pod(&seen.path).expect("an eviction");
                tried.lock().unwrap().insert(name.to_owned());
                evict(name)
            }
            _ if seen.path == "/api/v1/pods" => (200, pod_list(pods.clone())),
            _ if seen.path == "/api/v1/nodes/worker" => (200, node_object("uid-node")),
            _ => {
                let name = seen.path.rsplit('/').next().unwrap_or_default();
                let listed = pods.iter().find(|p| p["metadata"]["name"] == name);
                match listed {
                    Some(pod) if !tried.lock().unwrap().contains(name) => (200, pod.clone()),
                    _ => (404, status(404, "NotFound")),
                }
            }
        })
    }

    fn node_object(uid: &str) -> Value {
        json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "worker", "uid": uid}})
    }

    fn accepted() -> (u16, Value) {
        (
            201,
            json!({"apiVersion": "v1", "kind": "Status", "status": "Success"}),
        )
    }

    // covers UP-53: a drain cordons first, evicts what `kubectl drain` evicts through the
    // Eviction API by uid, and says what it left and why.
    #[tokio::test]
    async fn drain_cordons_then_evicts_and_reports_the_rest() {
        let pods = vec![
            pod("web", Some("ReplicaSet"), json!({})),
            pod("agent", Some("DaemonSet"), json!({})),
            pod(
                "static",
                None,
                json!({"metadata": {"annotations": {MIRROR_POD: "x"}}}),
            ),
            pod("bare", None, json!({})),
            pod(
                "cache",
                Some("ReplicaSet"),
                json!({"spec": {"volumes": [{"name": "v", "emptyDir": {}}]}}),
            ),
            pod("done", None, json!({"status": {"phase": "Succeeded"}})),
        ];
        let (client, log) = fake(drain_server(pods, |_| accepted()));
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;

        assert!(report.cordoned);
        assert_eq!(report.evicted, [named("web"), named("done")]);
        assert_eq!(report.skipped, [named("agent"), named("static")]);
        assert_eq!(
            report.blocked,
            [
                (named("bare"), BlockedReason::Unmanaged),
                (named("cache"), BlockedReason::LocalStorage),
            ]
        );
        assert!(report.remaining.is_empty());
        assert!(report.terminating.is_empty());
        assert_eq!(report.stopped, None);

        let seen = log.lock().unwrap();
        assert_eq!(seen[0].method, "PATCH", "cordoned first");
        let evictions: Vec<&Seen> = seen.iter().filter(|s| s.method == "POST").collect();
        assert_eq!(evictions.len(), 2);
        assert_eq!(
            evictions[0].path,
            "/api/v1/namespaces/demo/pods/web/eviction"
        );
        assert_eq!(
            evictions[0].body["deleteOptions"]["preconditions"]["uid"],
            "uid-web"
        );
    }

    // covers UP-53: the opt-ins evict what a drain otherwise leaves.
    #[tokio::test]
    async fn drain_options_evict_unmanaged_and_empty_dir_pods() {
        let pods = vec![
            pod("bare", None, json!({})),
            pod(
                "cache",
                Some("ReplicaSet"),
                json!({"spec": {"volumes": [{"name": "v", "emptyDir": {}}]}}),
            ),
        ];
        let (client, _log) = fake(drain_server(pods, |_| accepted()));
        let options = DrainOptions {
            force: true,
            delete_emptydir_data: true,
            ..quick()
        };
        let report = drain(&mut writes(client, open()), &node(), &options).await;
        assert_eq!(report.evicted, [named("bare"), named("cache")]);
        assert!(report.blocked.is_empty());
    }

    // covers UP-53: a pod a PodDisruptionBudget protects is reported after one try, and the
    // drain goes on with the others.
    #[tokio::test]
    async fn a_disruption_budget_is_reported_and_not_retried() {
        let pods = vec![
            pod("guarded", Some("ReplicaSet"), json!({})),
            pod("web", Some("ReplicaSet"), json!({})),
        ];
        let (client, log) = fake(drain_server(pods, |name| {
            if name == "guarded" {
                let mut refused = status(429, "TooManyRequests");
                refused["details"] = json!({"causes": [{"reason": "DisruptionBudget"}]});
                (429, refused)
            } else {
                accepted()
            }
        }));
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(
            report.blocked,
            [(named("guarded"), BlockedReason::DisruptionBudget(None))]
        );
        assert_eq!(report.evicted, [named("web")]);
        let tries = log
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path.ends_with("/guarded/eviction"))
            .count();
        assert_eq!(tries, 1);
    }

    // covers UP-53: a budget the server's answer names is named in the report; a message worded
    // otherwise names none.
    #[tokio::test]
    async fn a_disruption_budget_the_server_names_is_named() {
        let pods = vec![
            pod("named", Some("ReplicaSet"), json!({})),
            pod("pending", Some("ReplicaSet"), json!({})),
            pod("unsynced", Some("ReplicaSet"), json!({})),
            pod("odd", Some("ReplicaSet"), json!({})),
        ];
        let (client, _log) = fake(drain_server(pods, |name| {
            let message = match name {
                "named" => "The disruption budget web-pdb needs 2 healthy pods and has 1 currently",
                "pending" => {
                    "The disruption budget db.budget is still being processed by the server."
                }
                "unsynced" => {
                    "The disruption budget cache-pdb does not allow evicting pods currently \
                     because it failed sync: no matching pods"
                }
                _ => "The disruption budget Not A Name needs more healthy pods.",
            };
            let mut refused = status(429, "TooManyRequests");
            refused["details"] =
                json!({"causes": [{"reason": "DisruptionBudget", "message": message}]});
            (429, refused)
        }));
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(
            report.blocked,
            [
                (
                    named("named"),
                    BlockedReason::DisruptionBudget(Some("web-pdb".into()))
                ),
                (
                    named("pending"),
                    BlockedReason::DisruptionBudget(Some("db.budget".into()))
                ),
                (
                    named("unsynced"),
                    BlockedReason::DisruptionBudget(Some("cache-pdb".into()))
                ),
                (named("odd"), BlockedReason::DisruptionBudget(None)),
            ]
        );
    }

    // covers UP-53: a drain tells its progress pod by pod, and telling it changes nothing it
    // sends.
    #[tokio::test]
    async fn a_drain_tells_its_progress_pod_by_pod() {
        let pods = || {
            vec![
                pod("one", Some("ReplicaSet"), json!({})),
                pod("bare", None, json!({})),
                pod("two", Some("ReplicaSet"), json!({})),
            ]
        };
        let (client, quiet_log) = fake(drain_server(pods(), |_| accepted()));
        let quiet = drain(&mut writes(client, open()), &node(), &quick()).await;

        let (client, log) = fake(drain_server(pods(), |_| accepted()));
        let (sender, receiver) = async_channel::unbounded();
        let options = DrainOptions {
            progress: Some(sender),
            ..quick()
        };
        let report = drain(&mut writes(client, open()), &node(), &options).await;
        drop(options);
        let told: Vec<DrainProgress> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();

        assert_eq!(report, quiet, "the same drain");
        let sent = |log: &Arc<Mutex<Vec<Seen>>>| -> Vec<(String, String)> {
            log.lock()
                .unwrap()
                .iter()
                .map(|s| (s.method.clone(), s.path.clone()))
                .collect()
        };
        assert_eq!(sent(&log), sent(&quiet_log), "the same requests");

        let at = |tried, evicted, current: Option<&str>| DrainProgress {
            to_evict: 2,
            tried,
            evicted,
            blocked: 1,
            current: current.map(named),
            terminating: None,
        };
        assert_eq!(
            told[..3],
            [at(0, 0, None), at(0, 0, Some("one")), at(1, 1, Some("two"))]
        );
        assert_eq!(
            told[3],
            DrainProgress {
                terminating: Some(2),
                ..at(2, 2, None)
            }
        );
        assert_eq!(told.last().unwrap().terminating, Some(0), "{told:?}");
    }

    // covers UP-54: the gate closing during a drain stops the next eviction, and the report
    // says what was done and what is left.
    #[tokio::test]
    async fn a_closed_gate_stops_the_next_eviction() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
            pod("three", Some("ReplicaSet"), json!({})),
        ];
        let closed = open();
        let closing = closed.clone();
        let (client, log) = fake(drain_server(pods, move |_| {
            closing.store(true, Ordering::SeqCst);
            accepted()
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        assert!(report.cordoned);
        assert_eq!(report.evicted, [named("one")]);
        assert_eq!(report.terminating, [named("one")]);
        assert_eq!(report.remaining, [named("two"), named("three")]);
        assert_eq!(report.stopped, Some(WriteError::Refused(refusal())));
        let evictions = log
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST")
            .count();
        assert_eq!(evictions, 1);
    }

    // covers UP-53: an identity refusal after an eviction keeps the partial report, and its text
    // speaks of the next request only.
    #[test]
    fn a_credential_refusal_does_not_deny_earlier_changes() {
        for refused in [
            WriteError::IdentityUnverified,
            WriteError::IdentityUnavailable,
        ] {
            let stopped = WriteError::from(ActionError::Credential(refused.clone()));
            assert_eq!(stopped, refused);
            let text = stopped.to_string();
            assert!(text.contains("the next request was refused"), "{text}");
            assert!(!text.contains("nothing was changed"), "{text}");
        }
    }

    // covers UP-54: the gate closing while evicted pods terminate ends the wait, saying so.
    #[tokio::test]
    async fn a_closed_gate_ends_the_wait_for_terminating_pods() {
        let pods = vec![pod("one", Some("ReplicaSet"), json!({}))];
        let closed = open();
        let closing = closed.clone();
        let (client, _log) = fake(drain_server(pods, move |_| {
            closing.store(true, Ordering::SeqCst);
            accepted()
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        assert_eq!(report.evicted, [named("one")]);
        assert_eq!(report.terminating, [named("one")]);
        assert_eq!(report.stopped, Some(WriteError::Refused(refusal())));
    }

    // covers UP-53: a node replaced under its name after the review has none of its pods evicted.
    #[tokio::test]
    async fn a_replaced_node_stops_the_drain_before_any_eviction() {
        let pods = vec![pod("one", Some("ReplicaSet"), json!({}))];
        let reply: Reply = Arc::new(move |seen| match seen.method.as_str() {
            "PATCH" => (200, node_object("uid-node")),
            "POST" => accepted(),
            _ if seen.path == "/api/v1/pods" => (200, pod_list(pods.clone())),
            _ => (200, node_object("uid-new-node")),
        });
        let (client, log) = fake(reply);
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(report.stopped, Some(WriteError::Replaced));
        assert!(report.evicted.is_empty());
        assert_eq!(report.remaining, [named("one")], "listed, not tried");
        assert!(!log.lock().unwrap().iter().any(|s| s.method == "POST"));
    }

    // covers UP-53: a 404 from the eviction is a failure while the pod is still there.
    #[tokio::test]
    async fn a_404_for_a_pod_still_there_is_reported() {
        let listed = vec![pod("stuck", Some("ReplicaSet"), json!({}))];
        let still = listed[0].clone();
        let reply: Reply = Arc::new(move |seen| match seen.method.as_str() {
            "PATCH" => (200, node_object("uid-node")),
            "POST" => (404, status(404, "NotFound")),
            _ if seen.path == "/api/v1/pods" => (200, pod_list(listed.clone())),
            _ if seen.path == "/api/v1/nodes/worker" => (200, node_object("uid-node")),
            _ => (200, still.clone()),
        });
        let (client, _log) = fake(reply);
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert!(report.evicted.is_empty());
        assert!(
            matches!(&report.blocked[..], [(pod, BlockedReason::Failed(_))] if *pod == named("stuck")),
            "{:?}",
            report.blocked
        );
    }

    // covers UP-53: a server that stalls after the evictions does not hold the report past the
    // wait, and the pods it could not confirm are named.
    #[tokio::test]
    async fn a_stalled_server_ends_the_wait_on_time() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
        ];
        let (client, _log) = fake_slow(drain_server(pods, |_| accepted()), Duration::from_secs(20));
        let started = Instant::now();
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(report.terminating, [named("one"), named("two")]);
    }

    // covers UP-53: a drain stopped early still names evicted pods it could not confirm gone.
    #[tokio::test]
    async fn a_stopped_drain_keeps_unconfirmed_pods() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
        ];
        let closed = open();
        let closing = closed.clone();
        let (client, _log) = fake(drain_server(pods, move |_| {
            closing.store(true, Ordering::SeqCst);
            accepted()
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        assert_eq!(report.evicted, [named("one")]);
        assert_eq!(report.terminating, [named("one")]);
        assert_eq!(report.remaining, [named("two")]);
    }

    // covers UP-53: the gate is asked again before the node is read after the list.
    #[tokio::test]
    async fn a_gate_closed_after_the_pod_list_stops_before_the_node_read() {
        let closed = open();
        let closing = closed.clone();
        let inner = drain_server(vec![pod("one", Some("ReplicaSet"), json!({}))], |_| {
            accepted()
        });
        let (client, log) = fake(Arc::new(move |seen| {
            if seen.path == "/api/v1/pods" {
                closing.store(true, Ordering::SeqCst);
            }
            inner(seen)
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        let stopped = report.stopped.expect("the drain stopped");
        assert_eq!(
            stopped,
            WriteError::NodeNotRechecked(Box::new(WriteError::Refused(refusal())))
        );
        assert!(stopped.to_string().contains("could not be checked again"));
        assert!(report.evicted.is_empty());
        assert_eq!(report.remaining, [named("one")]);
        let seen = log.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|s| s.path == "/api/v1/nodes/worker" && s.method == "GET")
        );
        assert!(!seen.iter().any(|s| s.method == "POST"));
    }

    // covers UP-53: the gate is asked again before a 404 from the Eviction API is checked.
    #[tokio::test]
    async fn a_gate_closed_on_an_eviction_404_stops_before_the_check() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
        ];
        let closed = open();
        let closing = closed.clone();
        let (client, log) = fake(drain_server(pods, move |_| {
            closing.store(true, Ordering::SeqCst);
            (404, status(404, "NotFound"))
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        assert_eq!(report.stopped, Some(WriteError::Refused(refusal())));
        assert_eq!(report.remaining, [named("two")]);
        assert!(
            matches!(
                &report.blocked[..],
                [(pod, BlockedReason::Failed(why))]
                    if *pod == named("one") && why.contains("could not be verified")
            ),
            "{:?}",
            report.blocked
        );
        let seen = log.lock().unwrap();
        assert_eq!(seen.iter().filter(|s| s.method == "POST").count(), 1);
        let reads_of_one = seen
            .iter()
            .filter(|s| s.method == "GET" && s.path.ends_with("/pods/one"))
            .count();
        assert_eq!(reads_of_one, 1, "only the read before the eviction");
    }

    /// A gate that never answers once `stalled` is set, counting the calls made since.
    struct StallingGate {
        client: Client,
        stalled: Arc<AtomicBool>,
        asked: Arc<AtomicUsize>,
    }

    impl ActionGate for StallingGate {
        async fn client(&mut self) -> Result<Client, ActionError> {
            if self.stalled.load(Ordering::SeqCst) {
                self.asked.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            Ok(self.client.clone())
        }
    }

    // covers UP-53: a gate that does not answer during the wait ends it on time, is not asked
    // past the deadline, and the pods it could not confirm are named.
    #[tokio::test]
    async fn a_stalled_gate_ends_the_wait_on_time() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
        ];
        let stalled = open();
        let stalling = stalled.clone();
        let evictions = AtomicUsize::new(0);
        let (client, _log) = fake(drain_server(pods, move |_| {
            if evictions.fetch_add(1, Ordering::SeqCst) == 1 {
                stalling.store(true, Ordering::SeqCst);
            }
            accepted()
        }));
        let asked = Arc::new(AtomicUsize::new(0));
        let mut gate = StallingGate {
            client,
            stalled,
            asked: asked.clone(),
        };
        let started = Instant::now();
        let report = drain(&mut gate, &node(), &quick()).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(report.evicted, [named("one"), named("two")]);
        assert_eq!(report.terminating, [named("one"), named("two")]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    // covers UP-53: a lock during a poll is in the report, with the pods not yet confirmed gone.
    #[tokio::test]
    async fn a_gate_closed_during_a_poll_appears_in_the_report() {
        let pods = vec![
            pod("one", Some("ReplicaSet"), json!({})),
            pod("two", Some("ReplicaSet"), json!({})),
        ];
        let evictions = Arc::new(AtomicUsize::new(0));
        let counted = evictions.clone();
        let inner = drain_server(pods, move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            accepted()
        });
        let closed = open();
        let closing = closed.clone();
        let (client, log) = fake(Arc::new(move |seen| {
            if seen.method == "GET" && evictions.load(Ordering::SeqCst) == 2 {
                closing.store(true, Ordering::SeqCst);
            }
            inner(seen)
        }));
        let report = drain(&mut writes(client, closed), &node(), &quick()).await;
        assert_eq!(report.evicted, [named("one"), named("two")]);
        assert_eq!(report.stopped, Some(WriteError::Refused(refusal())));
        assert_eq!(report.terminating, [named("two")]);
        let seen = log.lock().unwrap();
        let reads_of_two = seen
            .iter()
            .filter(|s| s.method == "GET" && s.path.ends_with("/pods/two"))
            .count();
        assert_eq!(reads_of_two, 1, "only the read before the eviction");
    }

    // covers UP-54: server text in an action's error is reduced like any other.
    #[tokio::test]
    async fn an_action_error_shows_reduced_server_text() {
        let message = "denied: password \"hunter2-secret\" Authorization: Bearer abcdefghijklmnop";
        let body = json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "code": 403, "reason": "Forbidden", "message": message,
        });
        let (client, _log) = fake(Arc::new(move |_| (403, body.clone())));
        let result = scale(&mut writes(client, open()), &deployment(), 2, 3).await;
        let Err(ActionError::Failed(text)) = result else {
            panic!("{result:?}");
        };
        assert!(!text.contains("hunter2-secret"), "{text}");
        assert!(!text.contains("abcdefghijklmnop"), "{text}");
    }

    // covers UP-53: a pod replaced since it was listed is reported, and one already gone is not.
    #[tokio::test]
    async fn changed_and_gone_pods_during_a_drain() {
        let pods = vec![
            pod("moved", Some("ReplicaSet"), json!({})),
            pod("gone", Some("ReplicaSet"), json!({})),
        ];
        let (client, _log) = fake(drain_server(pods, |name| match name {
            "moved" => (409, status(409, "Conflict")),
            _ => (404, status(404, "NotFound")),
        }));
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(report.blocked, [(named("moved"), BlockedReason::Changed)]);
        assert!(report.evicted.is_empty());
    }

    // covers UP-53: a 429 with no budget behind it is rate limiting, reported once, and the drain
    // goes on to the next pod.
    #[tokio::test]
    async fn a_rate_limited_eviction_is_not_a_disruption_budget() {
        let pods = vec![
            pod("limited", Some("ReplicaSet"), json!({})),
            pod("web", Some("ReplicaSet"), json!({})),
        ];
        let (client, log) = fake(drain_server(pods, |name| match name {
            "limited" => (429, status(429, "TooManyRequests")),
            _ => accepted(),
        }));
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(
            report.blocked,
            [(named("limited"), BlockedReason::Throttled)]
        );
        assert_eq!(report.evicted, [named("web")]);
        let tries = log
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path.ends_with("/limited/eviction"))
            .count();
        assert_eq!(tries, 1, "not retried");
    }

    // covers UP-51, UP-53: a pod is read just before its eviction. One whose GitOps manager was
    // not reviewed stays, and so does one that cannot be read.
    #[tokio::test]
    async fn a_pod_is_rechecked_before_its_eviction() {
        let listed = vec![
            pod("marked", Some("ReplicaSet"), json!({})),
            pod("unreadable", Some("ReplicaSet"), json!({})),
            pod("plain", Some("ReplicaSet"), json!({})),
        ];
        let plain = listed[2].clone();
        let reply: Reply = Arc::new(move |seen| match seen.method.as_str() {
            "PATCH" => (200, node_object("uid-node")),
            "POST" => accepted(),
            _ if seen.path == "/api/v1/pods" => (200, pod_list(listed.clone())),
            _ if seen.path == "/api/v1/nodes/worker" => (200, node_object("uid-node")),
            _ if seen.path.ends_with("/marked") => (
                200,
                pod(
                    "marked",
                    Some("ReplicaSet"),
                    json!({"metadata": {"labels": {"kustomize.toolkit.fluxcd.io/name": "apps"}}}),
                ),
            ),
            _ if seen.path.ends_with("/unreadable") => (500, status(500, "InternalError")),
            _ if seen.path.ends_with("/plain") => (200, plain.clone()),
            _ => (404, status(404, "NotFound")),
        });
        let (client, log) = fake(reply);
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(report.evicted, [named("plain")]);
        assert_eq!(
            report.blocked[0],
            (named("marked"), BlockedReason::ManagedSinceReview)
        );
        assert!(
            matches!(&report.blocked[1], (pod, BlockedReason::Failed(_)) if *pod == named("unreadable")),
            "{:?}",
            report.blocked
        );
        let seen = log.lock().unwrap();
        let evictions: Vec<&str> = seen
            .iter()
            .filter(|s| s.method == "POST")
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(evictions, ["/api/v1/namespaces/demo/pods/plain/eviction"]);
        let at = |method: &str, path: &str| {
            seen.iter()
                .position(|s| s.method == method && s.path == path)
                .unwrap()
        };
        assert!(
            at("GET", "/api/v1/namespaces/demo/pods/plain")
                < at("POST", "/api/v1/namespaces/demo/pods/plain/eviction")
        );
    }

    // covers UP-53: evicted pods still there when the wait ends are reported as terminating; a
    // new pod under the same name is not the one evicted.
    #[tokio::test]
    async fn the_report_names_pods_still_terminating() {
        let listed = vec![
            pod("slow", Some("ReplicaSet"), json!({})),
            pod("replaced", Some("ReplicaSet"), json!({})),
        ];
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let replaced = Arc::new(AtomicBool::new(false));
        let reply: Reply = Arc::new(move |seen| match seen.method.as_str() {
            "PATCH" => (200, node_object("uid-node")),
            "POST" => {
                if seen.path.ends_with("/replaced/eviction") {
                    replaced.store(true, Ordering::SeqCst);
                }
                accepted()
            }
            _ if seen.path == "/api/v1/pods" => (200, pod_list(listed.clone())),
            _ if seen.path == "/api/v1/nodes/worker" => (200, node_object("uid-node")),
            _ if seen.path.ends_with("/slow") => {
                counted.fetch_add(1, Ordering::SeqCst);
                (200, pod("slow", Some("ReplicaSet"), json!({})))
            }
            _ if !replaced.load(Ordering::SeqCst) => {
                (200, pod("replaced", Some("ReplicaSet"), json!({})))
            }
            _ => (
                200,
                pod(
                    "replaced",
                    Some("ReplicaSet"),
                    json!({"metadata": {"uid": "a-new-uid"}}),
                ),
            ),
        });
        let (client, _log) = fake(reply);
        let report = drain(&mut writes(client, open()), &node(), &quick()).await;
        assert_eq!(report.terminating, [named("slow")]);
        assert!(reads.load(Ordering::SeqCst) > 1, "it polled");
    }
}
