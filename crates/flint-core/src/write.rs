//! Changes to a cluster: one preflight and one way to run them (#16, #17, #211, ADR-0015).
//!
//! A front end describes a change as a [`WriteTarget`] and a [`WriteProposal`].
//! [`CoreHandle::review_write`] reads the live object, says what the front end must warn about,
//! and returns a [`WriteReview`]. Its [`WriteIntent`] is what [`CoreHandle::run_write`] takes.
//!
//! - A confirmation authorizes nothing: the write gate is asked again before **every** request
//!   (`RequestGate`), so locking a cluster stops a multi-step action at its next request. Each
//!   time it reads the kubeconfig files, which must still show the exact definition reviewed.
//! - A review is bound to what it read: its cluster, server, kind, namespace, name, uid and
//!   `resourceVersion`. A [`ReviewedEdit`] can only be made here, and is refused for any other
//!   target.
//! - A review is bound to the credential it was made with (`credential`): any change refuses
//!   the write, and the request sends the credential that was checked.
//! - A write is never retried: a conflict goes back to a new review.
//! - A resource action rechecks the live object before it runs, and a different uid or GitOps
//!   manager is a conflict.
//!
//! - Every write logs what it did once it has ended ([`crate::action_log`]): `run_write_entry` is
//!   the one way to `execute`. The log changes nothing a write does.
//!
//! To add an action: a [`WriteProposal`] variant, a [`WriteAction`] variant, and an arm in
//! `prepare` and in `execute`. Each request goes through `RequestGate::client`. The resource
//! actions (delete, scale, restart, cordon, drain, an autoscaler's pause, a CronJob's
//! suspension or trigger, a Deployment's rollout undo) are in `write_actions`.

use std::future::Future;
use std::time::Duration;

use kube::Client;
use kube::api::{DynamicObject, Patch, PatchParams, PostParams};
use serde_json::Value;

use crate::ClusterId;
use crate::action_log::{self, EntryId, FleetTurn};
use crate::api_error::ApiError;
use crate::autoscaler_hold::{HoldChange, HoldState};
use crate::blast_radius::{self, BlastRadius};
use crate::credential::CredentialBinding;
use crate::cronjob_suspend::SuspendChange;
use crate::cronjob_trigger::JobManifest;
use crate::gitops::{self, ManagedBy};
use crate::handle::CoreHandle;
use crate::handle::{ReadPin, SlotBinding};
use crate::karpenter_protect::{ProtectChange, Protection};
use crate::protection::WriteRefusal;
use crate::read::{self, KindId, KindInfo};
use crate::recheck::ContextPin;
use crate::redact;
use crate::rollout_undo::UndoPlan;
use crate::secret_edit;
use crate::write_actions;
pub use crate::write_actions::{
    BlockedReason, DrainProgress, DrainReport, ManagedPod, PodName, ScaleWritten,
};

/// How long one request of a write may take.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The field manager Flint's writes are recorded under.
const FIELD_MANAGER: &str = "flint";

/// What a Secret's values read as in a review's diff.
pub(crate) const HIDDEN_VALUE: &str = "<hidden>";
/// A hidden value the change replaces.
pub(crate) const HIDDEN_CHANGED: &str = "<hidden, changed>";

/// The connection a read-only view drew what a write is about from: the read's pin (its
/// confirmed definition and exact server) and the slot it was taken on, whose generation moves
/// when anything of the context's connection changes, its credentials included. A write bound to
/// it ([`CoreHandle::review_write_on`]) is refused before any request once either moved. It
/// grants nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadBinding {
    pub pin: ReadPin,
    pub slot: SlotBinding,
}

/// The object a change is for, as the front end showed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub cluster: ClusterId,
    /// The API server shown: a context that points elsewhere now is refused.
    pub server: Option<String>,
    pub kind: KindId,
    pub namespace: Option<String>,
    pub name: String,
    /// The object's uid as shown, if known: another object of the same name is refused.
    pub uid: Option<String>,
    /// The version the change is based on, if known: a newer live object is a conflict.
    pub resource_version: Option<String>,
}

/// A change to review.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteProposal {
    /// Replace the object with this YAML.
    ApplyYaml {
        yaml: String,
    },
    /// Create the object from this manifest, or replace it if it exists. One manifest for
    /// several clusters: the fields a cluster's own copy carries (`uid`, `resourceVersion`,
    /// `status` and the like) are left out, and each cluster's are used.
    ApplyManifest {
        yaml: String,
    },
    Delete,
    /// Set a workload's replicas. The review reads the count it changes from.
    Scale {
        to: u32,
    },
    /// Restart a Deployment's, DaemonSet's or StatefulSet's pods.
    RolloutRestart,
    Cordon,
    Uncordon,
    /// Cordon a node and evict its pods.
    Drain {
        /// Also evict pods with `emptyDir` volumes, whose data is lost.
        delete_emptydir_data: bool,
        /// Also evict pods no controller will recreate.
        force: bool,
    },
    /// Pause, hold or resume an autoscaler ([`crate::autoscaler_hold`]).
    Autoscaler(HoldChange),
    /// Protect a node from Karpenter disruption, or remove that protection
    /// ([`crate::karpenter_protect`]).
    Disruption(ProtectChange),
    /// Have the External Secrets operator sync an `ExternalSecret` now
    /// ([`crate::external_secrets::refresh`]). With `store`, only while it reads from that store.
    RefreshExternalSecret {
        store: Option<crate::external_secrets::StoreKey>,
    },
    /// Suspend a CronJob, or resume it ([`crate::cronjob_suspend`]).
    Suspend(SuspendChange),
    /// Create a Job from a CronJob's template now ([`crate::cronjob_trigger`]).
    TriggerNow,
    /// Put back a Deployment's pod template of its previous revision ([`crate::rollout_undo`]).
    UndoRollout,
}

/// A reviewed change, ready to run.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WriteAction {
    ApplyYaml(ReviewedEdit),
    Resource(ReviewedAction),
}

impl WriteAction {
    /// The connection definition this action was reviewed on.
    fn pin(&self) -> &ContextPin {
        match self {
            WriteAction::ApplyYaml(edit) => &edit.pin,
            WriteAction::Resource(action) => &action.pin,
        }
    }

    /// The read a view drew the object from, if the review was asked on one.
    fn read(&self) -> Option<&ReadBinding> {
        match self {
            WriteAction::ApplyYaml(_) => None,
            WriteAction::Resource(action) => action.read.as_deref(),
        }
    }

    /// The credential this action was reviewed with.
    fn credential(&self) -> &CredentialBinding {
        match self {
            WriteAction::ApplyYaml(edit) => &edit.credential,
            WriteAction::Resource(action) => &action.credential,
        }
    }
}

/// A resource action as reviewed. Only a review makes one, and it holds what it was reviewed
/// against.
#[derive(Debug, Clone)]
pub struct ReviewedAction {
    bound: WriteTarget,
    /// The connection definition it was reviewed on.
    pin: ContextPin,
    /// The read a view drew the object from, when the review was asked on it
    /// ([`CoreHandle::review_write_on`]): every request of the review and of the write must be
    /// on that read's definition and server.
    read: Option<Box<ReadBinding>>,
    /// The credential it was reviewed with.
    credential: CredentialBinding,
    change: ResourceChange,
    reviewed: write_actions::Reviewed,
}

impl ReviewedAction {
    pub fn change(&self) -> &ResourceChange {
        &self.change
    }

    /// For a restart: the pod template's `restartedAt` as reviewed (`Some(None)`: none). A copy
    /// with another one shows a restart ran since the review.
    pub fn restarted_at(&self) -> Option<Option<&str>> {
        self.reviewed.restarted_at.as_ref().map(Option::as_deref)
    }

    /// For a scale: where the count reviewed was read, as the kind's definition said then. A copy
    /// is read at these paths to tell whether the count changed since the review.
    pub fn scale_paths(&self) -> Option<&crate::action_kinds::ScalePaths> {
        self.reviewed.scale.as_ref()
    }
}

/// What a reviewed resource action does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResourceChange {
    Delete,
    /// From the count the review read: another count by then is a conflict.
    Scale {
        from: u32,
        to: u32,
    },
    RolloutRestart,
    Cordon,
    Uncordon,
    Drain {
        delete_emptydir_data: bool,
        force: bool,
    },
    /// From the state the review read: another pause, hold or range by then is a conflict, so a
    /// resume never removes a pause or hold set after its review. `workload`: what it scales,
    /// read from the same object, for the confirmation to name. Its `scaleTargetRef` is bound
    /// as reviewed, so another target by then is a conflict too.
    Autoscaler {
        change: HoldChange,
        from: HoldState,
        workload: crate::autoscaler_hold::ScaledWorkload,
    },
    /// From the protection the review read: another raw annotation by then is a conflict.
    /// `disrupting`: Karpenter had already chosen the node for disruption when the review read
    /// it ([`crate::karpenter_protect::is_disrupting`]), so protecting it may not stop that.
    Disruption {
        change: ProtectChange,
        from: Protection,
        disrupting: bool,
    },
    /// Set the operator's `force-sync` annotation to a new value, from the value the review read:
    /// another one by then (a refresh someone else asked for) is a conflict.
    RefreshExternalSecret {
        /// The annotation as the review read it, if it had one.
        from: Option<String>,
        /// The store it was reviewed as reading from, for a store's refresh: one it no longer
        /// reads from by the run is a conflict.
        store: Option<crate::external_secrets::StoreKey>,
    },
    /// Set a CronJob's `spec.suspend`, from the raw value the review read: another one by then,
    /// or another `startingDeadlineSeconds`, is a conflict. What the confirmation says, read from the same object: its
    /// `startingDeadlineSeconds`, which says whether a run missed while suspended starts once
    /// resumed, and how many Jobs it reported running, which a suspension leaves running.
    Suspend {
        change: SuspendChange,
        starting_deadline: Option<i64>,
        active_jobs: usize,
    },
    /// Create `job` from a CronJob's `jobTemplate`, as the review read it: another template by
    /// then, or another `suspend` or `concurrencyPolicy`, is a conflict. What the confirmation
    /// says, read from the same object: whether it is suspended, how many Jobs it reported
    /// running, and its `concurrencyPolicy`, which then applies to its next run.
    TriggerNow {
        job: JobManifest,
        suspended: bool,
        active_jobs: usize,
        concurrency_policy: String,
    },
    /// Put back the pod template of a Deployment's previous revision, read from its ReplicaSets
    /// at review: another pod template, revision or pause by then is a conflict, and the write
    /// tests the `resourceVersion` of the run's own read.
    UndoRollout {
        plan: UndoPlan,
    },
}

impl ResourceChange {
    /// Whether the review has the server dry-run it before it is offered: RBAC, a webhook or a
    /// quota refusing it shows at review, and nothing is stored.
    pub(crate) fn dry_run_at_review(&self) -> bool {
        matches!(
            self,
            ResourceChange::Autoscaler { .. }
                | ResourceChange::Disruption { .. }
                | ResourceChange::RefreshExternalSecret { .. }
                | ResourceChange::Suspend { .. }
                | ResourceChange::TriggerNow { .. }
                | ResourceChange::UndoRollout { .. }
        )
    }
}

/// What [`CoreHandle::run_write`] runs.
#[derive(Debug, Clone)]
pub struct WriteIntent {
    pub target: WriteTarget,
    pub action: WriteAction,
}

impl WriteIntent {
    /// This intent, refused if the object's `spec` is no longer the one reviewed.
    pub(crate) fn holding_spec(mut self) -> Self {
        if let WriteAction::Resource(action) = &mut self.action {
            action.reviewed.hold_spec = true;
        }
        self
    }
}

/// What a confirmation must say before a change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteWarning {
    /// A GitOps controller manages the object and will likely put it back on its next sync.
    LikelyReverted(ManagedBy),
    /// A drain would evict these pods, which GitOps controllers manage.
    EvictsManaged(Vec<ManagedPod>),
}

/// The result of [`CoreHandle::review_write`]: the only thing a confirmation renders.
#[derive(Debug, Clone)]
pub struct WriteReview {
    target: WriteTarget,
    action: WriteAction,
    warnings: Vec<WriteWarning>,
    blast: BlastRadius,
}

impl WriteReview {
    /// The target, with the live object's uid and `resourceVersion`.
    pub fn target(&self) -> &WriteTarget {
        &self.target
    }

    pub fn action(&self) -> &WriteAction {
        &self.action
    }

    pub fn warnings(&self) -> &[WriteWarning] {
        &self.warnings
    }

    /// What the change reaches beyond its object, read live through the review's gate
    /// ([`crate::blast_radius`]). Only for the confirmation to say: the write does not use it.
    pub fn blast(&self) -> &BlastRadius {
        &self.blast
    }

    /// What to pass to [`CoreHandle::run_write`] once confirmed.
    pub fn into_intent(self) -> WriteIntent {
        WriteIntent {
            target: self.target,
            action: self.action,
        }
    }
}

/// A YAML edit the server accepted in a dry run. Only a review makes one, and it holds what it
/// was reviewed against.
#[derive(Clone)]
pub struct ReviewedEdit {
    bound: WriteTarget,
    /// The connection definition it was reviewed on.
    pin: ContextPin,
    /// The credential it was reviewed with.
    credential: CredentialBinding,
    /// The object to `PUT`. For a Secret, the edit as typed, masks and all: the merge patch is
    /// built from it against the live object at each request ([`secret_edit`]).
    body: Value,
    /// A Secret, whose masked values are kept: written as a merge patch of what changed.
    secret: bool,
    /// Whether it creates the object, which did not exist when reviewed: run, it is refused if
    /// the object exists by then.
    creates: bool,
    /// Whether, as the server's dry run stored it, it stops every pod of a workload
    /// ([`stops_workload`]).
    stops: WorkloadStop,
    /// The `spec` the server dry run of this edit stored, admission and defaults applied (`Null`
    /// if it showed none), to which the write's must be equal: other than it, the cluster did not
    /// keep the change as reviewed. None for a kind without a `spec`, and for a Secret.
    reviewed_spec: Option<Value>,
    /// The labels and annotations the apply sets or removes, as the same dry run stored them
    /// ([`reviewed_metadata`]): the write's must be the same. Keys the apply does not touch are
    /// not compared. None for a Secret.
    reviewed_metadata: Option<Vec<KeptKey>>,
    /// What it changes of the object's `spec`, live against the dry run: what a rollout after it
    /// waits for.
    spec_change: SpecChange,
    /// The `data` values it sets of a Secret, as base64: their keys and sizes, never a value.
    secret_data: Vec<secret_edit::DataTaken>,
    before: String,
    after: String,
}

impl ReviewedEdit {
    /// Whether it creates the object rather than replacing it.
    pub fn creates(&self) -> bool {
        self.creates
    }

    /// Whether it stops every pod of a workload: the object the server's dry run stored asks for
    /// 0 replicas or holds a KEDA target at 0, where the live one reviewed did not. Read from that
    /// reviewed object, not from the YAML typed, so defaults and admission are counted.
    pub fn stops_workload(&self) -> WorkloadStop {
        self.stops
    }

    /// What it changes of the object's `spec`, as its server dry run stored it against the live
    /// object reviewed.
    pub fn spec_change(&self) -> SpecChange {
        self.spec_change
    }

    /// The `data` keys it sets of a Secret, each as the server decodes it from base64: nothing
    /// for a value kept, for one `stringData` replaces, or for another kind.
    pub fn secret_data(&self) -> &[secret_edit::DataTaken] {
        &self.secret_data
    }

    /// The live object as YAML, without `managedFields`, Secret values hidden, and with `status`
    /// only when the write changes it. Empty when it creates the object.
    pub fn before(&self) -> &str {
        &self.before
    }

    /// The object the dry run produced, shown the same way.
    pub fn after(&self) -> &str {
        &self.after
    }
}

// By hand: the body can hold a Secret's values.
impl std::fmt::Debug for ReviewedEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewedEdit")
            .field("bound", &self.bound)
            .finish_non_exhaustive()
    }
}

/// What a write did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteOutcome {
    /// The object's `resourceVersion` after the write, if it returned one.
    pub resource_version: Option<String>,
    /// The uid of the object written, where the write knows it.
    pub uid: Option<String>,
    /// The object's `metadata.generation` as the write stored it, as the cluster showed it:
    /// what a wait for its rollout is tied to.
    pub stored: Stored,
    /// What a drain did, also when it stopped early.
    pub drain: Option<DrainReport>,
    /// For a refresh of an `ExternalSecret`: when it had last synced as the refresh was stored, so
    /// a later sync is known to have come after it. `None` for one that had never synced.
    pub synced_before: Option<jiff::Timestamp>,
    /// Its entry in the action log.
    pub entry: Option<EntryId>,
}

impl WriteOutcome {
    /// What a write answered with `written`, the object as stored.
    fn of(written: &DynamicObject) -> Self {
        Self {
            resource_version: written.metadata.resource_version.clone(),
            uid: written.metadata.uid.clone(),
            stored: written
                .metadata
                .generation
                .map_or(Stored::Unknown, Stored::Generation),
            drain: None,
            synced_before: None,
            entry: None,
        }
    }
}

/// The generation a write stored, as the cluster showed it. Never inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stored {
    /// The object as this write stored it has this `metadata.generation`.
    Generation(i64),
    /// The cluster stored something other than what was sent (a mutating admission webhook,
    /// say), in these words.
    Altered(String),
    /// The cluster stored this write, and the object was changed again (an autoscaler, say)
    /// before the write could read the generation it made.
    Superseded,
    /// The cluster stored the write without showing its generation (a built-in kind's
    /// `Scale`): a read of the object after it tells ([`ScaleWritten::stored`]).
    Unread(ScaleWritten),
    /// The cluster did not show the object as this write stored it.
    Unknown,
}

/// Why a review or a write did not go through.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WriteError {
    /// The write gate refused: protected, not connected, or the context moved.
    #[error(transparent)]
    Refused(#[from] WriteRefusal),
    #[error("this cluster does not serve {0}")]
    NotServed(KindId),
    #[error("the object no longer exists")]
    Gone,
    /// Another object now has this name.
    #[error("the object was deleted and created again; review it again")]
    Replaced,
    /// The object changed since it was read: reload, and review again.
    #[error("the object changed since it was opened; reload it and review again")]
    Conflict,
    /// The object a create was reviewed to make has a name another object has by then (a Job a
    /// CronJob's trigger names): nothing was created; a new review names a new one.
    #[error("an object named {0} exists already; nothing was created, review it again")]
    NameTaken(String),
    #[error("{0}")]
    InvalidYaml(String),
    /// The edit would change which object this is.
    #[error("the edit changes the object's {0}, which cannot be changed here")]
    IdentityChanged(&'static str),
    /// The intent's target is not what its review was made for.
    #[error("this review was made for another object; review the change again")]
    ReviewMismatch,
    /// The context's connection definition is not the reviewed one.
    #[error("this cluster's connection changed; review the change again")]
    ConnectionChanged,
    /// A kubeconfig file that could define this context can't be read.
    #[error("a kubeconfig file can't be read; fix it, then review the change again")]
    KubeconfigUnreadable,
    /// The credential is not the one the review was made with.
    #[error("this cluster's credential changed since the review; review the change again")]
    CredentialChanged,
    /// A token, certificate or key file can't be read.
    #[error(
        "a credential file for this cluster can't be read; fix it, then review the change again"
    )]
    CredentialUnreadable,
    /// The server did not say who the credential authenticates as.
    #[error(
        "Flint could not confirm who this cluster sees you as, so the next request was refused; \
         review the change again"
    )]
    IdentityUnverified,
    /// The credential comes from a plugin and the server has no `SelfSubjectReview`.
    #[error(
        "this cluster does not serve SelfSubjectReview (Kubernetes 1.28 or later), which Flint \
         needs to confirm a plugin's identity, so the next request was refused; review the \
         change again once it does"
    )]
    IdentityUnavailable,
    /// The server refused it (validation, an admission webhook, RBAC).
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Failed(String),
    /// A drain stopped between listing a node's pods and checking the node again.
    #[error("{0}; the node could not be checked again, so its listed pods were not tried")]
    NodeNotRechecked(Box<WriteError>),
}

/// The write gate, asked before each request of one action. The context must stay as it was at
/// the first request: re-pointed and back in between is another cluster to this action.
pub(crate) struct RequestGate {
    core: CoreHandle,
    cluster: ClusterId,
    server: Option<String>,
    pin: Option<ContextPin>,
    /// The read a view drew the target from: every request must be on its definition and server.
    read: Option<ReadBinding>,
    /// The credential every request of this review goes out with.
    credential: Option<CredentialBinding>,
    /// How many disconnects of the cluster were asked for when this gate was made: one asked
    /// for since stops it, even before the core runs it.
    disconnects: u64,
}

impl RequestGate {
    fn new(core: CoreHandle, target: &WriteTarget) -> Self {
        let disconnects = core.disconnects_of(&target.cluster);
        RequestGate {
            core,
            cluster: target.cluster.clone(),
            server: target.server.clone(),
            pin: None,
            read: None,
            credential: None,
            disconnects,
        }
    }

    /// Refuses once a disconnect of the cluster was asked for since this gate was made.
    fn check_disconnects(&self) -> Result<(), WriteError> {
        if self
            .core
            .disconnect_ends_write(&self.cluster, self.disconnects)
        {
            return Err(WriteRefusal::NotConnected {
                cluster: self.cluster.to_string(),
            }
            .into());
        }
        Ok(())
    }

    /// The pin every request of this review went out on.
    fn reviewed_pin(&self) -> Result<ContextPin, WriteError> {
        self.pin.clone().ok_or(WriteRefusal::Stopped.into())
    }

    /// The credential every request of this review went out with.
    fn reviewed_credential(&self) -> Result<CredentialBinding, WriteError> {
        self.credential.clone().ok_or(WriteRefusal::Stopped.into())
    }

    /// A client for the next request. Call it again for every request: never keep the client.
    pub(crate) async fn client(&mut self) -> Result<Client, WriteError> {
        self.check_disconnects()?;
        let (client, pin, credential, user) = self
            .core
            .bound_write_client(
                &self.cluster,
                crate::handle::ServerExpectation::Shown(self.server.clone()),
                self.read.as_ref().map(|read| read.slot),
            )
            .await?;
        // A set's row stays on the definition admitted, from before its credential is touched.
        self.core.check_admitted(&self.cluster, &pin)?;
        // A pin can be stale from the start: a fallback showing while a higher file is unreadable.
        self.core
            .check_write_pin(&self.cluster, pin.clone())
            .await?;
        if let Some(first) = self.pin.as_ref().filter(|first| **first != pin) {
            return Err(if first.only_definition_differs(&pin) {
                WriteError::ConnectionChanged
            } else {
                WriteRefusal::Moved {
                    cluster: self.cluster.to_string(),
                }
                .into()
            });
        }
        // Not the connection the view read the object on: what it showed may be another
        // cluster's, even where the server is the same.
        if self
            .read
            .as_ref()
            .is_some_and(|read| !pin.is_on_read(&read.pin))
        {
            return Err(WriteError::ConnectionChanged);
        }
        self.pin = Some(pin.clone());
        let presented = credential.present(client.into_client()).await?;
        if let Some(reviewed) = &self.credential {
            reviewed.holds(&presented.binding)?;
        }
        // Reading the credential can take a while: the gate has the last word.
        self.core.check_write_pin(&self.cluster, pin).await?;
        self.check_disconnects()?;
        self.credential = Some(presented.binding);
        action_log::note_identity(user, presented.username);
        Ok(presented.client)
    }
}

impl CoreHandle {
    /// Reads the live object, checks it is the one `target` names, and reviews `proposal`
    /// against it (a server dry run for an edit, which is why a protected cluster refuses it).
    /// Changes nothing. Works on any executor.
    pub fn review_write(
        &self,
        target: WriteTarget,
        proposal: WriteProposal,
    ) -> impl Future<Output = Result<WriteReview, WriteError>> + Send + 'static {
        self.review_write_read(target, proposal, None, false)
    }

    /// [`Self::review_write`], also reading what the change reaches beyond its object
    /// ([`WriteReview::blast`]), for a confirmation of one object to say. Those reads go through
    /// the review's gate within [`blast_radius::BUDGET`]; one that fails is a gap in what the
    /// review says, never a failed review, and none of them feeds the write.
    pub fn review_write_with_blast(
        &self,
        target: WriteTarget,
        proposal: WriteProposal,
    ) -> impl Future<Output = Result<WriteReview, WriteError>> + Send + 'static {
        self.review_write_read(target, proposal, None, true)
    }

    /// [`Self::review_write`] for an object a view read on `read` ([`ReadBinding`]): the review,
    /// and the write it makes, are refused ([`WriteError::ConnectionChanged`]) before any request
    /// unless the context is still on that read's slot, definition and server. A read binding
    /// grants nothing: the gate is asked as for any write.
    pub fn review_write_on(
        &self,
        target: WriteTarget,
        proposal: WriteProposal,
        read: &ReadBinding,
    ) -> impl Future<Output = Result<WriteReview, WriteError>> + Send + 'static {
        self.review_write_read(target, proposal, Some(read.clone()), false)
    }

    fn review_write_read(
        &self,
        target: WriteTarget,
        proposal: WriteProposal,
        read: Option<ReadBinding>,
        reads_blast: bool,
    ) -> impl Future<Output = Result<WriteReview, WriteError>> + Send + 'static {
        let core = self.clone();
        let task = self.on_runtime(async move {
            let mut gate = RequestGate::new(core.clone(), &target);
            gate.read = read;
            let kind = kind_of(&core, &target).await?;
            let client = gate.client().await?;
            let live = match read_live(&client, &kind, &target).await {
                // Only a manifest creates, and only an object that was never shown.
                Err(WriteError::Gone) if creates_when_absent(&target, &proposal) => {
                    let action = prepare_create(&mut gate, &kind, &target, proposal).await?;
                    return Ok(WriteReview {
                        target,
                        action,
                        warnings: Vec::new(),
                        blast: BlastRadius::None,
                    });
                }
                live => live?,
            };
            let target = bound_to_live(target, &live)?;
            // A trigger leaves the CronJob as it is: nothing for its GitOps manager to put back.
            let mut warnings = match proposal {
                WriteProposal::TriggerNow => Vec::new(),
                _ => warnings_for(&live),
            };
            let action = prepare(&mut gate, &kind, &target, &live, proposal).await?;
            if let WriteAction::Resource(action) = &action
                && !action.reviewed.pods.is_empty()
            {
                warnings.push(WriteWarning::EvictsManaged(action.reviewed.pods.clone()));
            }
            let blast = match &action {
                WriteAction::Resource(reviewed) if reads_blast => {
                    let scaled_objects = match reviewed.change {
                        ResourceChange::Scale { .. } => scaled_object_kind(&core, &target).await,
                        _ => None,
                    };
                    blast_radius::read(
                        &mut gate,
                        &kind,
                        &target,
                        &live,
                        &reviewed.change,
                        scaled_objects
                            .as_ref()
                            .map(|kind| kind.as_ref().map_err(Clone::clone)),
                    )
                    .await?
                }
                WriteAction::Resource(_) | WriteAction::ApplyYaml(_) => BlastRadius::None,
            };
            Ok(WriteReview {
                target,
                action,
                warnings,
                blast,
            })
        });
        async move { task.await.unwrap_or(Err(WriteRefusal::Stopped.into())) }
    }

    /// Runs a reviewed change. The gate is asked again first, and the change is refused if the
    /// intent's target is not the one reviewed. Never retried. Works on any executor.
    pub fn run_write(
        &self,
        intent: WriteIntent,
    ) -> impl Future<Output = Result<WriteOutcome, WriteError>> + Send + 'static {
        self.run_write_telling(intent, None)
    }

    /// [`CoreHandle::run_write`], telling a drain's progress to `progress` as it runs. The
    /// progress only reports: it changes nothing the drain does. `progress` is dropped once the
    /// write has ended, so its receiver ends before the write's result is ready.
    pub fn run_write_telling(
        &self,
        intent: WriteIntent,
        progress: Option<async_channel::Sender<DrainProgress>>,
    ) -> impl Future<Output = Result<WriteOutcome, WriteError>> + Send + 'static {
        self.run_write_entry(intent, progress, None)
    }

    /// [`CoreHandle::run_write_telling`], logged as a member's `turn` of a fleet run if it is
    /// one. The entry is added once the write has ended, by a thread of the log's own
    /// ([`crate::action_log`]): it delays, changes and fails nothing here.
    pub(crate) fn run_write_entry(
        &self,
        intent: WriteIntent,
        progress: Option<async_channel::Sender<DrainProgress>>,
        turn: Option<FleetTurn>,
    ) -> impl Future<Output = Result<WriteOutcome, WriteError>> + Send + 'static {
        self.run_write_noted(intent, progress, turn).1
    }

    /// [`Self::run_write_entry`], with what the write notes as it goes: whether one that failed may
    /// have been made all the same.
    pub(crate) fn run_write_noted(
        &self,
        intent: WriteIntent,
        progress: Option<async_channel::Sender<DrainProgress>>,
        turn: Option<FleetTurn>,
    ) -> (
        action_log::WriteNotes,
        impl Future<Output = Result<WriteOutcome, WriteError>> + Send + 'static,
    ) {
        let core = self.clone();
        // Before the task starts, so a quit right now knows of the write.
        let entry = self.action_log().begin(&intent, turn);
        let notes = entry.notes();
        let task = self.on_runtime(async move {
            let write = async move {
                check_bound(&intent)?;
                let mut gate = RequestGate::new(core.clone(), &intent.target);
                gate.pin = Some(intent.action.pin().clone());
                gate.read = intent.action.read().cloned();
                gate.credential = Some(intent.action.credential().clone());
                let kind = kind_of(&core, &intent.target).await?;
                execute(&mut gate, &kind, intent, progress).await
            };
            entry.run(write).await
        });
        let write = async move { task.await.unwrap_or(Err(WriteRefusal::Stopped.into())) };
        (notes, write)
    }

    /// Asks the server to validate a reviewed change without storing it, through the same gate
    /// as the write. An edit's review already did. Works on any executor.
    pub(crate) fn dry_run_write(
        &self,
        intent: WriteIntent,
    ) -> impl Future<Output = Result<(), WriteError>> + Send + 'static {
        let core = self.clone();
        let task = self.on_runtime(async move {
            check_bound(&intent)?;
            let WriteAction::Resource(action) = &intent.action else {
                return Ok(());
            };
            let mut gate = RequestGate::new(core.clone(), &intent.target);
            gate.pin = Some(action.pin.clone());
            gate.read = action.read.as_deref().cloned();
            gate.credential = Some(action.credential.clone());
            let kind = kind_of(&core, &intent.target).await?;
            write_actions::dry_run(
                &mut gate,
                &kind,
                &intent.target,
                action.change(),
                &action.reviewed,
            )
            .await
            .map(|_| ())
        });
        async move { task.await.unwrap_or(Err(WriteRefusal::Stopped.into())) }
    }
}

impl CoreHandle {
    /// Reads the object `intent` wrote, after the write, through the same gate as that write:
    /// on the pin and with the credential it was reviewed with, and on this handle's member if
    /// it is bound to one. A context that changed, a credential that authenticates as someone
    /// else, or a disconnect asked for since `disconnects` ([`Self::disconnects_of`], stamped
    /// before the write) refuses the read before it is sent. Sends one `GET` and nothing else.
    /// Works on any executor.
    pub(crate) fn read_written(
        &self,
        intent: &WriteIntent,
        disconnects: u64,
    ) -> impl Future<Output = Result<Value, WriteError>> + Send + 'static {
        let core = self.clone();
        let bound = check_bound(intent);
        let target = intent.target.clone();
        let pin = intent.action.pin().clone();
        let read = intent.action.read().cloned();
        let credential = intent.action.credential().clone();
        let task = self.on_runtime(async move {
            bound?;
            let mut gate = RequestGate::new(core.clone(), &target);
            gate.disconnects = disconnects;
            gate.pin = Some(pin);
            gate.read = read;
            gate.credential = Some(credential);
            let kind = kind_of(&core, &target).await?;
            let client = gate.client().await?;
            read_live(&client, &kind, &target).await
        });
        async move { task.await.unwrap_or(Err(WriteRefusal::Stopped.into())) }
    }
}

/// The KEDA ScaledObject kind, if `target`'s cluster serves it. Its absence from a discovery that
/// could not vouch for KEDA's group proves nothing, and is a gap.
async fn scaled_object_kind(
    core: &CoreHandle,
    target: &WriteTarget,
) -> Option<blast_radius::Reading<KindInfo>> {
    scaled_objects_in(core.discovery(&target.cluster).await.as_deref())
}

fn scaled_objects_in(
    discovery: Option<&crate::discovery::ClusterDiscovery>,
) -> Option<blast_radius::Reading<KindInfo>> {
    let unknown = || blast_radius::Gap::failed("whether the cluster serves KEDA is not known");
    let Some(discovery) = discovery else {
        return Some(Err(unknown()));
    };
    match discovery.kind(&KindId::new("keda.sh", "scaledobjects")) {
        Some(kind) => Some(Ok(kind.clone())),
        None => discovery
            .incomplete_groups
            .iter()
            .any(|group| group == "keda.sh")
            .then(|| Err(unknown())),
    }
}

async fn kind_of(core: &CoreHandle, target: &WriteTarget) -> Result<KindInfo, WriteError> {
    let discovery = core.discovery(&target.cluster).await;
    if let Some(kind) = discovery.as_ref().and_then(|d| d.kind(&target.kind)) {
        return Ok(kind.clone());
    }
    // A set's row: the replacement server's kinds say nothing about the server it was shown on.
    if core.is_bound()
        && let Err(moved @ WriteRefusal::Moved { .. }) = core
            .write_client(&target.cluster, Some(target.server.clone()), None)
            .await
    {
        return Err(moved.into());
    }
    // Refused either way: a paused context has no discovery, so this only picks the words.
    let refusal = match core
        .bound_write_client(
            &target.cluster,
            crate::handle::ServerExpectation::Current,
            None,
        )
        .await
    {
        Err(unreadable @ WriteError::KubeconfigUnreadable) => unreadable,
        Err(protected @ WriteError::Refused(WriteRefusal::Protected { .. }))
            if discovery.is_none() =>
        {
            protected
        }
        _ => return Err(WriteError::NotServed(target.kind.clone())),
    };
    // A target on a server the context no longer shows has moved, whatever else holds.
    match core
        .write_client(&target.cluster, Some(target.server.clone()), None)
        .await
    {
        Err(moved @ WriteRefusal::Moved { .. }) => Err(moved.into()),
        _ => Err(refusal),
    }
}

pub(crate) async fn read_live(
    client: &Client,
    kind: &KindInfo,
    target: &WriteTarget,
) -> Result<Value, WriteError> {
    let namespace = target.namespace.as_deref();
    let api = read::dynamic_api(client, kind, namespace, Some(&target.name))
        .map_err(write_actions::ActionError::from)?;
    let object = tokio::time::timeout(WRITE_TIMEOUT, api.get(&target.name))
        .await
        .map_err(|_| read_timed_out())?
        .map_err(write_error)?;
    let mut value = serde_json::to_value(&object)
        .map_err(|e| WriteError::Failed(format!("cannot read the object: {e}")))?;
    if value.get("apiVersion").is_none() {
        value["apiVersion"] = kind.api_version().into();
        value["kind"] = kind.kind().into();
    }
    Ok(value)
}

/// A read that went unanswered: it changed nothing, so it says nothing about a change applying.
fn read_timed_out() -> WriteError {
    WriteError::Failed(format!(
        "the API server did not answer within {} s",
        WRITE_TIMEOUT.as_secs()
    ))
}

fn timed_out() -> WriteError {
    WriteError::Failed(format!(
        "the API server did not answer within {} s; the change may or may not have applied",
        WRITE_TIMEOUT.as_secs()
    ))
}

fn write_error(error: kube::Error) -> WriteError {
    if let Some(status) = ApiError::from_kube(&error) {
        action_log::note_answer(status.code);
        return match status.code {
            404 => WriteError::Gone,
            409 => WriteError::Conflict,
            code => WriteError::Rejected(redact::safe_server_error(
                &status
                    .explanation()
                    .unwrap_or_else(|| crate::api_error::status_meaning(code, None)),
            )),
        };
    }
    WriteError::Failed(redact::safe_server_error(&error.to_string()))
}

fn text_at<'a>(object: &'a Value, pointer: &str) -> Option<&'a str> {
    object.pointer(pointer).and_then(Value::as_str)
}

/// `target` with the live object's uid and version, if it is the object `target` was shown as.
fn bound_to_live(mut target: WriteTarget, live: &Value) -> Result<WriteTarget, WriteError> {
    let uid = text_at(live, "/metadata/uid").map(str::to_owned);
    let version = text_at(live, "/metadata/resourceVersion").map(str::to_owned);
    if target.uid.is_some() && target.uid != uid {
        return Err(WriteError::Replaced);
    }
    if target.resource_version.is_some() && target.resource_version != version {
        return Err(WriteError::Conflict);
    }
    target.uid = uid;
    target.resource_version = version;
    Ok(target)
}

/// From the live object only: an edit cannot remove the warning by removing the label.
fn warnings_for(live: &Value) -> Vec<WriteWarning> {
    gitops::managed_by_live_object(live)
        .map(WriteWarning::LikelyReverted)
        .into_iter()
        .collect()
}

fn check_bound(intent: &WriteIntent) -> Result<(), WriteError> {
    match &intent.action {
        WriteAction::ApplyYaml(edit) if edit.bound == intent.target => Ok(()),
        WriteAction::Resource(action) if action.bound == intent.target => Ok(()),
        WriteAction::ApplyYaml(_) | WriteAction::Resource(_) => Err(WriteError::ReviewMismatch),
    }
}

/// Whether a missing object is created rather than refused: a manifest, for a target that
/// names no uid or version, so no object it was shown as.
fn creates_when_absent(target: &WriteTarget, proposal: &WriteProposal) -> bool {
    matches!(proposal, WriteProposal::ApplyManifest { .. })
        && target.uid.is_none()
        && target.resource_version.is_none()
}

/// The review of a manifest for an object that does not exist: a server dry run of its create.
async fn prepare_create(
    gate: &mut RequestGate,
    kind: &KindInfo,
    target: &WriteTarget,
    proposal: WriteProposal,
) -> Result<WriteAction, WriteError> {
    let WriteProposal::ApplyManifest { yaml } = proposal else {
        return Err(WriteError::Gone);
    };
    let body = edit_body(&portable_manifest(&yaml)?, kind, target)?;
    let client = gate.client().await?;
    let result = create(&client, kind, target, &body, true).await?;
    let result = serde_json::to_value(&result)
        .map_err(|e| WriteError::Failed(format!("cannot read the dry run: {e}")))?;
    let result = with_type_of(result, &body);
    let secret = redact::is_secret_object(&body);
    Ok(WriteAction::ApplyYaml(ReviewedEdit {
        bound: target.clone(),
        pin: gate.reviewed_pin()?,
        credential: gate.reviewed_credential()?,
        before: String::new(),
        after: render(&shown_value(&result, false))?,
        reviewed_spec: if secret {
            None
        } else {
            reviewed_spec(&body, &result)
        },
        reviewed_metadata: (!secret).then(|| reviewed_metadata(&body, None, &result)),
        spec_change: SpecChange::Template,
        secret_data: if secret {
            secret_edit::data_taken(&body, &Value::Null)
        } else {
            Vec::new()
        },
        body,
        secret,
        creates: true,
        // Created, it stops what runs only as a KEDA hold at 0 over a running target.
        stops: stops_workload(&kind.id(), None, None, &result),
    }))
}

/// Fields of one cluster's copy of an object, which mean nothing on another. Owner references
/// name owners by uid: kept, they would have another cluster's collector delete the object.
const CLUSTER_OWNED_METADATA: [&str; 7] = [
    "uid",
    "ownerReferences",
    "resourceVersion",
    "creationTimestamp",
    "generation",
    "managedFields",
    "selfLink",
];

/// `yaml` without the fields one cluster's copy carries, as YAML again: what a manifest for
/// several clusters keeps. Not YAML, or not an object, is left for the review to refuse.
pub fn portable_manifest(yaml: &str) -> Result<String, WriteError> {
    let options = serde_saphyr::options! { with_snippet: false };
    let Ok(mut body) = serde_saphyr::from_str_with_options::<Value>(yaml, options) else {
        return Ok(yaml.to_owned());
    };
    let Some(fields) = body.as_object_mut() else {
        return Ok(yaml.to_owned());
    };
    fields.remove("status");
    if let Some(metadata) = fields.get_mut("metadata").and_then(Value::as_object_mut) {
        for field in CLUSTER_OWNED_METADATA {
            metadata.remove(field);
        }
    }
    if is_service(&body)
        && let Some(spec) = body.get_mut("spec").and_then(Value::as_object_mut)
        // A headless Service's "None" is chosen, not allocated: every cluster keeps it.
        && spec.get("clusterIP").and_then(Value::as_str) != Some(HEADLESS)
    {
        for field in SERVICE_ALLOCATED {
            spec.remove(field);
        }
    }
    render(&body)
}

/// The `clusterIP` of a headless Service.
const HEADLESS: &str = "None";

/// What a cluster allocates a Service: another cluster's would not be free, or would be another
/// Service's.
const SERVICE_ALLOCATED: [&str; 2] = ["clusterIP", "clusterIPs"];

fn is_service(object: &Value) -> bool {
    text_at(object, "/apiVersion") == Some("v1") && text_at(object, "/kind") == Some("Service")
}

/// A manifest replacing `live` keeps what this cluster gave the object, which the manifest left
/// out ([`portable_manifest`]): its owners, and a Service's allocated addresses. Without them an
/// unchanged apply would orphan a controller's object, or ask for new addresses.
fn keep_destination_owned(body: &mut Value, live: &Value) {
    if let (Some(owners), Some(metadata)) = (
        live.pointer("/metadata/ownerReferences"),
        body.get_mut("metadata").and_then(Value::as_object_mut),
    ) && !metadata.contains_key("ownerReferences")
    {
        metadata.insert("ownerReferences".to_owned(), owners.clone());
    }
    if !is_service(body) {
        return;
    }
    let Some(spec) = body.get_mut("spec").and_then(Value::as_object_mut) else {
        return;
    };
    for field in SERVICE_ALLOCATED {
        if let Some(value) = live.pointer(&format!("/spec/{field}"))
            && !spec.contains_key(field)
        {
            spec.insert(field.to_owned(), value.clone());
        }
    }
}

async fn prepare(
    gate: &mut RequestGate,
    kind: &KindInfo,
    target: &WriteTarget,
    live: &Value,
    proposal: WriteProposal,
) -> Result<WriteAction, WriteError> {
    let (yaml, manifest) = match proposal {
        WriteProposal::ApplyYaml { yaml } => (yaml, false),
        WriteProposal::ApplyManifest { yaml } => (portable_manifest(&yaml)?, true),
        proposal => {
            // A scale reads its count where the definition says now, not where discovery said.
            let scale = match proposal {
                WriteProposal::Scale { .. } => {
                    Some(write_actions::current_scale_paths(gate, kind).await?)
                }
                _ => None,
            };
            // An undo reads the Deployment's ReplicaSets for its previous revision.
            let replica_sets = match proposal {
                WriteProposal::UndoRollout => {
                    Some(write_actions::replica_sets_of(gate, kind, target, live).await?)
                }
                _ => None,
            };
            let mut change = write_actions::review(
                kind,
                live,
                proposal,
                scale.as_ref(),
                replica_sets.as_deref(),
            )?;
            let reviewed =
                write_actions::reviewed(gate, kind, &target.name, live, &change, scale).await?;
            if change.dry_run_at_review() {
                let answer = write_actions::dry_run(gate, kind, target, &change, &reviewed).await?;
                // An undo is held to the template the server stored in its dry run, admission
                // and defaults applied: the write must store that one.
                if let ResourceChange::UndoRollout { plan } = &mut change {
                    plan.dry_run_stored(answer.as_ref());
                }
            }
            return Ok(WriteAction::Resource(ReviewedAction {
                bound: target.clone(),
                pin: gate.reviewed_pin()?,
                read: gate.read.clone().map(Box::new),
                credential: gate.reviewed_credential()?,
                change,
                reviewed,
            }));
        }
    };
    let mut body = edit_body(&yaml, kind, target)?;
    if manifest {
        keep_destination_owned(&mut body, live);
    }
    let secret = redact::is_secret_object(live);
    let result = if secret {
        let patch = secret_edit::patch(&body, live, target)?;
        let client = gate.client().await?;
        patch_object(&client, kind, target, &patch, true).await?
    } else {
        keep_live_status(&mut body, live);
        let client = gate.client().await?;
        replace(&client, kind, target, &body, true).await?
    };
    let result = serde_json::to_value(&result)
        .map_err(|e| WriteError::Failed(format!("cannot read the dry run: {e}")))?;
    let result = with_type_of(result, &body);
    let status = status_shown(&body, live, &result)?;
    let paths = write_actions::apply_scale_paths(gate, kind).await?;
    Ok(WriteAction::ApplyYaml(ReviewedEdit {
        stops: stops_workload(&kind.id(), paths.as_ref(), Some(live), &result),
        bound: target.clone(),
        pin: gate.reviewed_pin()?,
        credential: gate.reviewed_credential()?,
        before: render(&shown_value(live, status))?,
        after: shown_after(live, &result, status)?,
        reviewed_spec: if secret {
            None
        } else {
            reviewed_spec(&body, &result)
        },
        reviewed_metadata: (!secret).then(|| reviewed_metadata(&body, Some(live), &result)),
        spec_change: spec_change(live, &result),
        secret_data: if secret {
            secret_edit::data_taken(&body, live)
        } else {
            Vec::new()
        },
        body,
        secret,
        creates: false,
    }))
}

/// What an apply changes of an object's `spec`, as its review found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecChange {
    /// Nothing: only metadata, or nothing at all.
    Nothing,
    /// Something outside the pod template, such as the replica count.
    Counts,
    /// The pod template, or a whole new object.
    Template,
}

/// What `reviewed`, an apply's dry run, changes of `live`'s `spec`.
pub(crate) fn spec_change(live: &Value, reviewed: &Value) -> SpecChange {
    let (before, after) = (live.get("spec"), reviewed.get("spec"));
    if before == after {
        SpecChange::Nothing
    } else if before.and_then(|s| s.get("template")) != after.and_then(|s| s.get("template")) {
        SpecChange::Template
    } else {
        SpecChange::Counts
    }
}

/// Whether an apply stops every pod of a workload, as its review found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadStop {
    /// It does not: no count goes to 0.
    No,
    /// It does: a replica count goes to 0, or a KEDA target is held at 0.
    Yes,
    /// It changes the `spec` of a kind whose replica count could not be located: it may.
    Unverified,
}

/// Whether `reviewed`, an apply's dry run over `live` (`None`: it creates the object), stops
/// every pod of a workload. It does when it holds a KEDA ScaledObject's target at 0, unless
/// `live` already held that same target at 0, or when it asks for 0 replicas at `paths` where
/// `live` asks for another count or says none. A created object only stops a running workload by
/// such a hold. Without `paths` (the kind's replica count could not be located) a change to
/// `spec` is [`WorkloadStop::Unverified`].
pub(crate) fn stops_workload(
    kind: &KindId,
    paths: Option<&crate::action_kinds::ScalePaths>,
    live: Option<&Value>,
    reviewed: &Value,
) -> WorkloadStop {
    let held_at_zero = |object| {
        crate::autoscaler_hold::state(kind, object)
            == Some(crate::autoscaler_hold::HoldState::Held(0))
    };
    let target = |object: &Value| object.pointer("/spec/scaleTargetRef").cloned();
    if held_at_zero(reviewed)
        && !live.is_some_and(|live| held_at_zero(live) && target(live) == target(reviewed))
    {
        return WorkloadStop::Yes;
    }
    let Some(live) = live else {
        return WorkloadStop::No;
    };
    // A Job runs as many pods as its parallelism: 0 stops them.
    let parallelism = |object: &Value| object.pointer("/spec/parallelism").and_then(Value::as_u64);
    if *kind == KindId::new("batch", "jobs")
        && parallelism(reviewed) == Some(0)
        && parallelism(live) != Some(0)
    {
        return WorkloadStop::Yes;
    }
    match paths {
        Some(paths) if paths.replicas(reviewed) == Some(0) && paths.replicas(live) != Some(0) => {
            WorkloadStop::Yes
        }
        Some(_) => WorkloadStop::No,
        None if live.get("spec") == reviewed.get("spec") => WorkloadStop::No,
        None => WorkloadStop::Unverified,
    }
}

/// The `spec` the dry run `result` of `body` stored, for [`ReviewedEdit::reviewed_spec`].
fn reviewed_spec(body: &Value, result: &Value) -> Option<Value> {
    match (body.get("spec"), result.get("spec")) {
        (None, None) => None,
        (_, spec) => Some(spec.cloned().unwrap_or(Value::Null)),
    }
}

/// The `metadata` maps an apply's write is checked against its dry run in, and what one of
/// their keys is called in a message.
const KEPT_METADATA: [(&str, &str); 2] = [("labels", "label"), ("annotations", "annotation")];

/// A label or annotation an apply sets or removes, and its value as the dry run stored it
/// (None: absent).
#[derive(Clone, Debug, PartialEq)]
struct KeptKey {
    /// `labels` or `annotations`.
    field: &'static str,
    /// What a message calls one of the field's keys.
    name: &'static str,
    key: String,
    value: Option<Value>,
}

/// One map of an object's `metadata`.
fn metadata_map<'a>(object: &'a Value, field: &str) -> Option<&'a serde_json::Map<String, Value>> {
    object.get("metadata")?.get(field)?.as_object()
}

/// The labels and annotations `body` sets, and those of `live` it leaves out (removes), as the
/// dry run `result` stored them, for [`ReviewedEdit::reviewed_metadata`]. A key it removes that
/// the dry run still showed is put back by the cluster each time (a webhook's stamp): not the
/// apply's, so not compared. Nor is any key the apply neither sets nor removes.
fn reviewed_metadata(body: &Value, live: Option<&Value>, result: &Value) -> Vec<KeptKey> {
    let mut kept = Vec::new();
    for (field, name) in KEPT_METADATA {
        let set = metadata_map(body, field);
        let stored = |key: &str| {
            metadata_map(result, field)
                .and_then(|map| map.get(key))
                .cloned()
        };
        let entry = |key: &String, value| KeptKey {
            field,
            name,
            key: key.clone(),
            value,
        };
        for key in set.into_iter().flat_map(|map| map.keys()) {
            kept.push(entry(key, stored(key)));
        }
        let removed = live
            .and_then(|live| metadata_map(live, field))
            .into_iter()
            .flat_map(|map| map.keys())
            .filter(|key| set.is_none_or(|set| !set.contains_key(*key)));
        for key in removed {
            if stored(key).is_none() {
                kept.push(entry(key, None));
            }
        }
    }
    kept
}

/// The labels and annotations of `reviewed` that `written` does not hold as reviewed, as a
/// message names them ("annotation note").
fn altered_metadata(reviewed: &[KeptKey], written: &Value) -> Vec<String> {
    reviewed
        .iter()
        .filter(|kept| {
            metadata_map(written, kept.field).and_then(|map| map.get(&kept.key))
                != kept.value.as_ref()
        })
        .map(|kept| format!("{} {}", kept.name, kept.key))
        .collect()
}

/// What an apply whose write the cluster stored other than its dry run says: what differed.
fn altered_text(altered: &[String]) -> String {
    format!(
        "the cluster stored the change but altered {} (an admission webhook?)",
        altered.join(", ")
    )
}

async fn execute(
    gate: &mut RequestGate,
    kind: &KindInfo,
    intent: WriteIntent,
    progress: Option<async_channel::Sender<DrainProgress>>,
) -> Result<WriteOutcome, WriteError> {
    match &intent.action {
        WriteAction::ApplyYaml(edit) if edit.secret && !edit.creates => {
            // The patch is built from the Secret as it is now, which must still be the one
            // reviewed: a mask keeps that object's value, not whatever is there later.
            let client = gate.client().await?;
            let live = read_live(&client, kind, &intent.target).await?;
            let bound = bound_to_live(intent.target.clone(), &live)?;
            if bound != intent.target || !redact::is_secret_object(&live) {
                return Err(WriteError::Conflict);
            }
            let patch = secret_edit::patch(&edit.body, &live, &intent.target)?;
            let client = gate.client().await?;
            let written = patch_object(&client, kind, &intent.target, &patch, false).await?;
            Ok(WriteOutcome::of(&written))
        }
        WriteAction::ApplyYaml(edit) => {
            let client = gate.client().await?;
            let written = if edit.creates {
                create(&client, kind, &intent.target, &edit.body, false).await?
            } else {
                replace(&client, kind, &intent.target, &edit.body, false).await?
            };
            let mut outcome = WriteOutcome::of(&written);
            // Both are the server's, normalised and through admission: any difference is the
            // cluster's change to this write since the review.
            let mut altered = Vec::new();
            match &edit.reviewed_spec {
                Some(Value::Null) => outcome.stored = Stored::Unknown,
                Some(reviewed) if written.data.get("spec") != Some(reviewed) => {
                    altered.push("its spec".to_owned());
                }
                _ => {}
            }
            if let Some(reviewed) = &edit.reviewed_metadata {
                // Written either way: an answer it cannot read is not taken for the one reviewed.
                match serde_json::to_value(&written.metadata) {
                    Ok(metadata) => altered.extend(altered_metadata(
                        reviewed,
                        &serde_json::json!({ "metadata": metadata }),
                    )),
                    Err(_) => altered.push("its metadata".to_owned()),
                }
            }
            if !altered.is_empty() {
                outcome.stored = Stored::Altered(altered_text(&altered));
            }
            Ok(outcome)
        }
        WriteAction::Resource(action) => {
            write_actions::run(
                gate,
                kind,
                &intent.target,
                action.change(),
                &action.reviewed,
                progress,
            )
            .await
        }
    }
}

async fn replace(
    client: &Client,
    kind: &KindInfo,
    target: &WriteTarget,
    body: &Value,
    dry_run: bool,
) -> Result<DynamicObject, WriteError> {
    let object: DynamicObject = serde_json::from_value(body.clone())
        .map_err(|e| WriteError::InvalidYaml(format!("not a Kubernetes object: {e}")))?;
    let params = PostParams {
        dry_run,
        field_manager: Some(FIELD_MANAGER.to_owned()),
    };
    let api = read::dynamic_api(
        client,
        kind,
        target.namespace.as_deref(),
        Some(&target.name),
    )
    .map_err(write_actions::ActionError::from)?;
    action_log::note_sending();
    tokio::time::timeout(WRITE_TIMEOUT, api.replace(&target.name, &params, &object))
        .await
        .map_err(|_| timed_out())?
        .map_err(write_error)
}

/// Sends a Secret's JSON Merge Patch. Its `uid` and `resourceVersion` are preconditions: a
/// different object or version is a conflict. A refusal is worded without the server's message,
/// which may quote a value ([`secret_edit::write_error`]).
async fn patch_object(
    client: &Client,
    kind: &KindInfo,
    target: &WriteTarget,
    patch: &Value,
    dry_run: bool,
) -> Result<DynamicObject, WriteError> {
    let params = PatchParams {
        dry_run,
        field_manager: Some(FIELD_MANAGER.to_owned()),
        ..PatchParams::default()
    };
    let api = read::dynamic_api(
        client,
        kind,
        target.namespace.as_deref(),
        Some(&target.name),
    )
    .map_err(write_actions::ActionError::from)?;
    action_log::note_sending();
    tokio::time::timeout(
        WRITE_TIMEOUT,
        api.patch(&target.name, &params, &Patch::Merge(patch)),
    )
    .await
    .map_err(|_| timed_out())?
    .map_err(|error| secret_edit::write_error(error, patch))
}

/// Creates the object `body` describes, which `target` names. An object of that name by then
/// is a conflict: the server refuses the create. A Secret is refused while it holds a mask or a
/// placeholder, and its refusal is worded without the server's message, which may quote a value.
async fn create(
    client: &Client,
    kind: &KindInfo,
    target: &WriteTarget,
    body: &Value,
    dry_run: bool,
) -> Result<DynamicObject, WriteError> {
    let secret = redact::is_secret_object(body);
    if secret {
        secret_edit::check_new(body)?;
    }
    let object: DynamicObject = serde_json::from_value(body.clone())
        .map_err(|e| WriteError::InvalidYaml(format!("not a Kubernetes object: {e}")))?;
    let params = PostParams {
        dry_run,
        field_manager: Some(FIELD_MANAGER.to_owned()),
    };
    let api = read::dynamic_api(
        client,
        kind,
        target.namespace.as_deref(),
        Some(&target.name),
    )
    .map_err(write_actions::ActionError::from)?;
    action_log::note_sending();
    tokio::time::timeout(WRITE_TIMEOUT, api.create(&params, &object))
        .await
        .map_err(|_| timed_out())?
        .map_err(|error| {
            if secret {
                secret_edit::write_error(error, body)
            } else {
                write_error(error)
            }
        })
}

fn is_secret_kind(kind: &KindInfo) -> bool {
    kind.api_version() == "v1" && kind.kind() == "Secret"
}

/// Why `yaml` did not parse. For a Secret only where: the parser's words can quote any of its
/// text, quoted or not (a duplicate key from a pasted value, say).
fn yaml_error(error: &serde_saphyr::Error, secret: bool) -> WriteError {
    if !secret {
        return WriteError::InvalidYaml(format!(
            "not valid YAML: {}",
            redact::redact_quoted(&error.to_string())
        ));
    }
    let at = error.location().map_or_else(String::new, |at| {
        format!(" at line {}, column {}", at.line(), at.column())
    });
    WriteError::InvalidYaml(format!(
        "not valid YAML{at}; the parser's message is not shown, because it may quote a Secret \
         value"
    ))
}

/// The body to `PUT` for `yaml`: the same object as `target`, at the version reviewed. An edit
/// cannot move it to another name, namespace or kind, or drop the version that makes a
/// concurrent change a conflict.
fn edit_body(yaml: &str, kind: &KindInfo, target: &WriteTarget) -> Result<Value, WriteError> {
    // No source snippet, and no quoted scalars: the text can be a Secret's.
    let options = serde_saphyr::options! { with_snippet: false };
    let mut body: Value = serde_saphyr::from_str_with_options(yaml, options)
        .map_err(|e| yaml_error(&e, is_secret_kind(kind)))?;
    if !body.is_object() {
        return Err(WriteError::InvalidYaml(
            "not a Kubernetes object".to_owned(),
        ));
    }
    if text_at(&body, "/apiVersion") != Some(kind.api_version()) {
        return Err(WriteError::IdentityChanged("apiVersion"));
    }
    if text_at(&body, "/kind") != Some(kind.kind()) {
        return Err(WriteError::IdentityChanged("kind"));
    }
    if text_at(&body, "/metadata/name") != Some(target.name.as_str()) {
        return Err(WriteError::IdentityChanged("name"));
    }
    let namespace = text_at(&body, "/metadata/namespace");
    if namespace.is_some() && namespace != target.namespace.as_deref() {
        return Err(WriteError::IdentityChanged("namespace"));
    }
    let uid = text_at(&body, "/metadata/uid");
    if uid.is_some() && uid != target.uid.as_deref() {
        return Err(WriteError::IdentityChanged("uid"));
    }
    let version = text_at(&body, "/metadata/resourceVersion");
    if version.is_some() && version != target.resource_version.as_deref() {
        return Err(WriteError::Conflict);
    }
    let metadata = body["metadata"].as_object_mut().expect("it has a name");
    metadata.remove("managedFields");
    if let Some(namespace) = &target.namespace {
        metadata.insert("namespace".to_owned(), namespace.as_str().into());
    }
    if let Some(uid) = &target.uid {
        metadata.insert("uid".to_owned(), uid.as_str().into());
    }
    if let Some(version) = &target.resource_version {
        metadata.insert("resourceVersion".to_owned(), version.as_str().into());
    }
    Ok(body)
}

/// A dry run's answer can leave out `apiVersion` and `kind`.
fn with_type_of(mut object: Value, body: &Value) -> Value {
    for field in ["apiVersion", "kind"] {
        if object.get(field).is_none() {
            object[field] = body[field].clone();
        }
    }
    object
}

/// The editor leaves `status` out, and a `PUT` to a kind without a status subresource would
/// erase it.
fn keep_live_status(body: &mut Value, live: &Value) {
    if body.get("status").is_none()
        && let Some(status) = live.get("status")
    {
        body["status"] = status.clone();
    }
}

/// Whether a review shows `status`: only when the write changes it, which a kind without a
/// status subresource lets a `PUT` do. An edit that sets a status the dry run did not take (the
/// kind has a status subresource, or the server set it back) is refused: the review would not
/// show what was typed, and Apply would not write it.
fn status_shown(body: &Value, live: &Value, result: &Value) -> Result<bool, WriteError> {
    let changes = result.get("status") != live.get("status");
    if !changes && body.get("status") != live.get("status") {
        return Err(WriteError::InvalidYaml(
            "this edit cannot change status: the server keeps it as it is for this object. \
             Remove status to review the rest"
                .to_owned(),
        ));
    }
    Ok(changes)
}

/// `object` as a review shows it: no `managedFields`, Secret values hidden, and `status` only
/// when `with_status`.
fn shown_value(object: &Value, with_status: bool) -> Value {
    let mut shown = object.clone();
    if let Some(fields) = shown.as_object_mut()
        && !with_status
    {
        fields.remove("status");
    }
    if let Some(metadata) = shown.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove("managedFields");
    }
    if redact::is_secret_object(&shown) {
        redact::mask_secret(&mut shown, HIDDEN_VALUE);
    }
    shown
}

/// The result of an edit as shown. A hidden value that changed says so, or the diff of a rotated
/// Secret key would be empty.
fn shown_after(live: &Value, after: &Value, with_status: bool) -> Result<String, WriteError> {
    let mut shown = shown_value(after, with_status);
    for fields in ["/data", "/metadata/annotations"] {
        let was = live.pointer(fields).and_then(Value::as_object);
        let now = after.pointer(fields).and_then(Value::as_object);
        let map = shown.pointer_mut(fields).and_then(Value::as_object_mut);
        let (Some(was), Some(now), Some(map)) = (was, now, map) else {
            continue;
        };
        for (key, value) in map {
            let hidden = value.as_str() == Some(HIDDEN_VALUE);
            if hidden && was.get(key).is_some_and(|old| Some(old) != now.get(key)) {
                *value = HIDDEN_CHANGED.into();
            }
        }
    }
    render(&shown)
}

fn render(shown: &Value) -> Result<String, WriteError> {
    serde_saphyr::to_string(shown)
        .map_err(|e| WriteError::Failed(format!("cannot render YAML: {e}")))
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
