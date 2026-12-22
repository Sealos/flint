//! Fleet actions: one change to the same object on several clusters of a set (#82, ADR-0015).
//!
//! A [`FleetPlan`] names the action, the object (by kind, namespace and name) and an explicit
//! list of admitted members. [`CoreHandle::preview_fleet`] reviews and server-dry-runs it on each
//! member, several members at once, and returns a [`FleetPreview`] in the plan's order, from which
//! a caller can drop clusters.
//! [`CoreHandle::run_fleet`] then runs it one cluster at a time and stops at the first failure.
//!
//! This module holds no client and decides nothing about access. Each request goes through
//! [`CoreHandle::review_write`], `CoreHandle::dry_run_write` or [`CoreHandle::run_write`] on a
//! handle bound to the member, so the write gate is asked immediately before it. A preview
//! grants nothing: a member that is locked, changed or provisional at its turn is refused there
//! and stops the run.
//!
//! Apply YAML sends one manifest to every member: each member's review is a server dry run of
//! replacing its object, or of creating it where it does not exist. Delete is reviewed and
//! dry-run per member, bound to that member's uid and `resourceVersion`: a member whose object
//! changed or went away since stops the run at its turn.
//!
//! A preview whose refused members are not all dropped does not run at all
//! ([`FleetPreview::is_ready`]).
//!
//! After a member's write to a kind with rollouts (Deployments, StatefulSets, DaemonSets), the
//! run waits for that rollout ([`crate::rollout_follow`]) before the next member. The wait
//! is tied to the generation the cluster showed for the write, so a spec changed again at any
//! point after the write, before the first read too, is superseded; a write whose generation the
//! cluster did not show, or whose change the cluster altered, does not pass. A rollout that fails
//! or does not finish within the plan's timeout fails the member and stops the run. The wait only
//! reads, each time through the gate the write went through: the same member, pin and credential
//! identity, and refused after a disconnect. A delete waits for nothing, and says only that the
//! deletion was requested ([`FleetStatus::DeletionRequested`]).
//!
//! A caller can put one member first ([`FleetPreview::run_first`]) and have the run end after it
//! ([`FleetPreview::pause_after_first`]): the others are then not tried
//! ([`FleetSkip::Paused`]). A paused run is over. Going on takes a new preview, with its own
//! reviews, so nothing reviewed before the pause is written after it.
//!
//! To add an action: a [`FleetAction`] variant and its [`WriteProposal`]. The run loop does not
//! change.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::ClusterId;
use crate::action_log::FleetMember;
use crate::api_path::validate_names;
use crate::blast_radius::BlastRadius;
use crate::cluster_sets::MAX_OPEN_TOGETHER_MEMBERS;
use crate::fleet_connect::FleetHold;
use crate::handle::{AdmittedMember, ConnectionIdentity, CoreHandle};
use crate::read::KindId;
pub use crate::rollout_follow::{
    ROLLOUT_TIMEOUT, RolloutFailure, WaitCancel as FleetCancel, wait_text,
};
use crate::rollout_follow::{RolloutEnd, RolloutFollow};
use crate::write::{
    ResourceChange, ReviewedEdit, Stored, WriteAction, WriteError, WriteIntent, WriteProposal,
    WriteTarget, WriteWarning,
};

/// What a fleet action does to the object on each cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FleetAction {
    RolloutRestart,
    Scale {
        to: u32,
    },
    /// Replace the object with this manifest on each cluster, or create it where it is missing.
    ApplyYaml {
        manifest: FleetManifest,
    },
    Delete,
}

impl FleetAction {
    fn proposal(&self) -> WriteProposal {
        match self {
            FleetAction::RolloutRestart => WriteProposal::RolloutRestart,
            FleetAction::Scale { to } => WriteProposal::Scale { to: *to },
            FleetAction::ApplyYaml { manifest } => WriteProposal::ApplyManifest {
                yaml: manifest.0.to_string(),
            },
            FleetAction::Delete => WriteProposal::Delete,
        }
    }
}

/// The YAML an apply sends to every member. Never printed: it can hold anything.
#[derive(Clone, PartialEq, Eq)]
pub struct FleetManifest(Arc<str>);

impl FleetManifest {
    pub fn new(yaml: impl Into<Arc<str>>) -> Self {
        Self(yaml.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for FleetManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FleetManifest(..)")
    }
}

/// The object a fleet action is for, matched by these three on each cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetObject {
    pub kind: KindId,
    pub namespace: Option<String>,
    pub name: String,
}

/// Why a plan cannot be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FleetPlanError {
    #[error("a fleet action needs at least one cluster")]
    NoTargets,
    #[error("a fleet action runs on at most {MAX_OPEN_TOGETHER_MEMBERS} clusters")]
    TooManyTargets,
    #[error("\"{0}\" is in the target list twice")]
    Duplicate(ClusterId),
    #[error("the object's name or namespace is not valid")]
    InvalidObject,
    #[error("\"{0}\" is not in the target list")]
    NotAMember(ClusterId),
}

/// An action, its object, and the admitted members it targets, in run order.
#[derive(Debug, Clone)]
pub struct FleetPlan {
    action: FleetAction,
    object: FleetObject,
    members: Vec<AdmittedMember>,
    /// The uid of the object as shown on members, each binding that member's review to it.
    shown: Vec<(ClusterId, String)>,
    /// The connection a member was drawn on, which its review must still be on.
    drawn: Vec<(ClusterId, ConnectionIdentity)>,
    rollout_timeout: Duration,
}

impl FleetPlan {
    pub fn new(
        action: FleetAction,
        object: FleetObject,
        members: Vec<AdmittedMember>,
    ) -> Result<Self, FleetPlanError> {
        // A fleet plan names one object for every member, so it keeps the stricter DNS-1123 rule.
        validate_names(object.namespace.as_deref(), Some(&object.name))
            .map_err(|_| FleetPlanError::InvalidObject)?;
        if !crate::api_path::is_dns1123_subdomain(&object.name) {
            return Err(FleetPlanError::InvalidObject);
        }
        if members.is_empty() {
            return Err(FleetPlanError::NoTargets);
        }
        if members.len() > MAX_OPEN_TOGETHER_MEMBERS {
            return Err(FleetPlanError::TooManyTargets);
        }
        for (index, member) in members.iter().enumerate() {
            if members[..index]
                .iter()
                .any(|earlier| earlier.context() == member.context())
            {
                return Err(FleetPlanError::Duplicate(member.context().to_owned()));
            }
        }
        Ok(Self {
            action,
            object,
            members,
            shown: Vec::new(),
            drawn: Vec::new(),
            rollout_timeout: ROLLOUT_TIMEOUT,
        })
    }

    /// How long a run waits for each member's rollout before that member fails
    /// ([`ROLLOUT_TIMEOUT`] unless set).
    pub fn with_rollout_timeout(mut self, timeout: Duration) -> Self {
        self.rollout_timeout = timeout;
        self
    }

    /// Binds `cluster`'s review to the object shown there, by its uid: another object of that
    /// name there by then is refused, and an apply does not create it again. The other members
    /// are matched by kind, namespace and name unless bound too. A later uid for the same
    /// cluster replaces the earlier one.
    pub fn with_shown_uid(mut self, cluster: &str, uid: &str) -> Result<Self, FleetPlanError> {
        if uid.is_empty() {
            return Err(FleetPlanError::InvalidObject);
        }
        if !self.members.iter().any(|m| m.context() == cluster) {
            return Err(FleetPlanError::NotAMember(cluster.to_owned()));
        }
        self.shown.retain(|(c, _)| c != cluster);
        self.shown.push((cluster.to_owned(), uid.to_owned()));
        Ok(self)
    }

    /// Binds `cluster`'s review to the connection it was drawn on
    /// ([`ClusterSummary::connection_identity`](crate::ClusterSummary::connection_identity)):
    /// unless the core has it on exactly that connection when the preview starts, the cluster
    /// is refused as [`WriteError::ConnectionChanged`] and not reviewed. A later connection for
    /// the same cluster replaces the earlier one.
    pub fn with_drawn_connection(
        mut self,
        cluster: &str,
        connection: ConnectionIdentity,
    ) -> Result<Self, FleetPlanError> {
        if !self.members.iter().any(|m| m.context() == cluster) {
            return Err(FleetPlanError::NotAMember(cluster.to_owned()));
        }
        self.drawn.retain(|(c, _)| c != cluster);
        self.drawn.push((cluster.to_owned(), connection));
        Ok(self)
    }

    pub fn action(&self) -> &FleetAction {
        &self.action
    }

    pub fn object(&self) -> &FleetObject {
        &self.object
    }
}

/// A member's accepted review: what its run will send.
#[derive(Debug)]
struct ReviewedMember {
    intent: WriteIntent,
    warnings: Vec<WriteWarning>,
    /// What a delete takes with it on this member, or the autoscalers that may override a scale
    /// there, read live by its review, as for one object. Only for the confirmation to say.
    blast: BlastRadius,
}

/// One cluster of a preview.
#[derive(Debug)]
pub struct FleetPreviewEntry {
    member: AdmittedMember,
    review: Result<ReviewedMember, WriteError>,
    dropped: bool,
    /// The member's connection as the core held it when the preview started, before its review:
    /// the run goes on only while every acting member still has it.
    connection: Option<ConnectionIdentity>,
}

impl FleetPreviewEntry {
    pub fn cluster(&self) -> &str {
        self.member.context()
    }

    pub fn server(&self) -> &str {
        self.member.server()
    }

    /// Why the review or the server dry run refused this cluster, if it did.
    pub fn refusal(&self) -> Option<&WriteError> {
        self.review.as_ref().err()
    }

    /// What the confirmation must say for this cluster, read from its live object.
    pub fn warnings(&self) -> &[WriteWarning] {
        self.review
            .as_ref()
            .map_or(&[], |reviewed| reviewed.warnings.as_slice())
    }

    /// What the action reaches beyond its object on this cluster, read live by its review: for
    /// a delete or a scale, what [`CoreHandle::review_write_with_blast`] reads for one object,
    /// gaps included. [`BlastRadius::None`] for any other action, or a refused review.
    pub fn blast(&self) -> &BlastRadius {
        static NONE: BlastRadius = BlastRadius::None;
        self.review
            .as_ref()
            .map_or(&NONE, |reviewed| &reviewed.blast)
    }

    /// What the action changes on this cluster, if its review was accepted.
    pub fn change(&self) -> Option<&ResourceChange> {
        match &self.review.as_ref().ok()?.intent.action {
            WriteAction::Resource(action) => Some(action.change()),
            _ => None,
        }
    }

    /// What an apply does on this cluster, if its review was accepted: whether it creates the
    /// object, and the object before and after, as its server dry run answered.
    pub fn edit(&self) -> Option<&ReviewedEdit> {
        match &self.review.as_ref().ok()?.intent.action {
            WriteAction::ApplyYaml(edit) => Some(edit),
            _ => None,
        }
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped
    }

    /// Whether a run would ask the write gate for this cluster: it is neither dropped nor
    /// refused. The gate still decides at its turn.
    pub fn will_run(&self) -> bool {
        !self.dropped && self.review.is_ok()
    }
}

/// A plan's per-cluster review and server dry run. Only [`CoreHandle::preview_fleet`] makes one,
/// and a run consumes it.
#[derive(Debug)]
pub struct FleetPreview {
    action: FleetAction,
    object: FleetObject,
    entries: Vec<FleetPreviewEntry>,
    rollout_timeout: Duration,
    /// Whether the run ends after the first cluster it acts on.
    pause_after_first: bool,
    /// What its clusters must still be connected by at each turn, if anything is asked.
    hold: Option<FleetHold>,
}

impl FleetPreview {
    /// Runs only while every cluster still to be written has its connection, as `hold` says when
    /// a cluster's turn comes: one without it stops the run there, the first turn included. It is
    /// not asked again after that turn's live read ([`FleetHold`]).
    pub fn on(mut self, hold: FleetHold) -> Self {
        self.hold = Some(hold);
        self
    }

    pub fn action(&self) -> &FleetAction {
        &self.action
    }

    pub fn object(&self) -> &FleetObject {
        &self.object
    }

    pub fn entries(&self) -> &[FleetPreviewEntry] {
        &self.entries
    }

    /// Takes every cluster whose review or dry run was refused out of the run, and returns them
    /// in run order. Left in, a refused cluster would fail at its turn and stop the run there;
    /// dropped, it gets no request and the others still run.
    pub fn drop_refused(&mut self) -> Vec<ClusterId> {
        self.entries
            .iter_mut()
            .filter(|entry| entry.review.is_err())
            .map(|entry| {
                entry.dropped = true;
                entry.cluster().to_owned()
            })
            .collect()
    }

    /// The clusters whose review or dry run was refused and that are still in the run, in run
    /// order. While there is one, the preview does not run.
    pub fn unresolved(&self) -> Vec<ClusterId> {
        self.entries
            .iter()
            .filter(|entry| !entry.dropped && entry.review.is_err())
            .map(|entry| entry.cluster().to_owned())
            .collect()
    }

    /// Whether a run would start: every refused cluster is dropped, and one is left to run.
    pub fn is_ready(&self) -> bool {
        self.unresolved().is_empty() && self.entries.iter().any(FleetPreviewEntry::will_run)
    }

    /// How long the run waits for each cluster's rollout before the next one, or `None` where it
    /// waits for none: a delete, or a kind without rollouts.
    pub fn rollout_wait(&self) -> Option<Duration> {
        let waits =
            self.action != FleetAction::Delete && crate::action_kinds::restarts(&self.object.kind);
        waits.then_some(self.rollout_timeout)
    }

    /// Puts `cluster` before every other in the run, which keep their order. Returns whether it
    /// did: a cluster the run would not write cannot go first.
    pub fn run_first(&mut self, cluster: &str) -> bool {
        let at = self
            .entries
            .iter()
            .position(|entry| entry.cluster() == cluster && entry.will_run());
        if let Some(at) = at {
            self.entries[..=at].rotate_right(1);
        }
        at.is_some()
    }

    /// Whether the run ends after the first cluster it acts on, leaving the others not tried
    /// ([`FleetSkip::Paused`]). That cluster still ends as without a pause: its rollout is
    /// awaited, and a failure is a failure.
    pub fn pause_after_first(&mut self, pause: bool) {
        self.pause_after_first = pause;
    }

    /// Takes `cluster` out of the run, or puts it back. Returns whether the preview has it.
    pub fn set_dropped(&mut self, cluster: &str, dropped: bool) -> bool {
        match self.entries.iter_mut().find(|e| e.cluster() == cluster) {
            Some(entry) => {
                entry.dropped = dropped;
                true
            }
            None => false,
        }
    }
}

/// Why a cluster was not tried.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FleetSkip {
    /// The caller dropped it from the preview.
    Dropped,
    /// An earlier cluster failed.
    AfterFailure,
    /// The run was cancelled before its turn.
    Cancelled,
    /// The run was asked to end after its first cluster, which did not fail
    /// ([`FleetPreview::pause_after_first`]).
    Paused,
    /// The run did not start: a cluster refused in the preview was not dropped.
    NotStarted,
    /// This acting member's connection is no longer the one the preview reviewed on, so the
    /// run stopped before this cluster's turn. Checked against the core before every turn.
    ConnectionChanged(ClusterId),
    /// This acting member, not written yet, has no connection of its run's any more
    /// ([`FleetPreview::on`]), though what it was reviewed on did not change. Checked and
    /// treated the same.
    ConnectionEnded(ClusterId),
}

/// How one cluster of a run ended, or, for [`FleetStatus::WaitingForRollout`], where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FleetStatus {
    /// Written, with no rollout to wait for (a kind without rollout status).
    Done,
    /// The cluster accepted a delete. Whether the object is gone is not known: its removal is
    /// not awaited, and a finalizer can hold it.
    DeletionRequested,
    /// Written, and the run waits for its rollout before the next cluster. Not an end: heard
    /// by `on_result` before the cluster's end, never in a [`FleetReport`].
    WaitingForRollout,
    /// Written, and its rollout finished.
    RolledOut,
    /// Not written: refused before it was sent, or by the cluster. Stops the run.
    Failed(WriteError),
    /// Sent, and it failed without a clear answer (none in time, or a server error): the change may
    /// have been made all the same. Stops the run.
    Unclear(WriteError),
    /// Written, but the cluster stored something other than what was reviewed (a mutating
    /// admission webhook, say), in these words. Stops the run, whatever the kind.
    Altered(String),
    /// Written, but its rollout failed or did not finish in time. Stops the run.
    RolloutFailed(RolloutFailure),
    /// Written, but the run was cancelled before its rollout finished.
    RolloutNotAwaited,
    Skipped(FleetSkip),
}

impl FleetStatus {
    /// Whether this cluster stops the run.
    fn stops_run(&self) -> bool {
        matches!(
            self,
            Self::Failed(_) | Self::Unclear(_) | Self::Altered(_) | Self::RolloutFailed(_)
        )
    }
}

/// One cluster's line of a [`FleetReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetResult {
    pub cluster: ClusterId,
    pub status: FleetStatus,
}

/// Every cluster of a run, in run order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetReport {
    pub results: Vec<FleetResult>,
}

impl CoreHandle {
    /// Reviews and server-dry-runs `plan` on each member, up to [`PREVIEW_CONCURRENCY`] members
    /// at a time, and keeps the entries in the plan's order. A refusal is recorded on that member
    /// and does not stop the others: nothing here changes a cluster. Each member's review goes
    /// through its own gate, on a handle bound to that member. Dropping the returned future stops
    /// every review still going.
    pub fn preview_fleet(
        &self,
        plan: FleetPlan,
    ) -> impl Future<Output = FleetPreview> + Send + 'static {
        let core = self.clone();
        async move {
            let FleetPlan {
                action,
                object,
                members,
                shown,
                drawn,
                rollout_timeout,
            } = plan;
            // Taken before any review: a connection that changes during one is not the one
            // reviewed.
            let connections = core.connection_identities().await;
            let (core, action_ref, object_ref, shown_ref) = (&core, &action, &object, &shown);
            let (connections, drawn) = (&connections, &drawn);
            // Each member's review asks its own gate on a handle bound to it: none shares a
            // client or a check with another.
            let entries = in_order(members, PREVIEW_CONCURRENCY, |member| async move {
                let uid = shown_ref
                    .iter()
                    .find(|(cluster, _)| cluster == member.context())
                    .map(|(_, uid)| uid.clone());
                let connection = connections.get(member.context()).cloned();
                // A member drawn on another connection than the core's now is not reviewed.
                let moved = drawn
                    .iter()
                    .find(|(cluster, _)| cluster == member.context())
                    .is_some_and(|(_, drawn)| connection.as_ref() != Some(drawn));
                let review = match moved {
                    true => Err(WriteError::ConnectionChanged),
                    false => review_member(core, &member, action_ref, object_ref, uid).await,
                };
                FleetPreviewEntry {
                    member,
                    review,
                    dropped: false,
                    connection,
                }
            })
            .await;
            FleetPreview {
                action,
                object,
                entries,
                rollout_timeout,
                pause_after_first: false,
                hold: None,
            }
        }
    }

    /// Runs `preview` one cluster at a time, stopping at the first failure. After a write to a
    /// kind with rollouts, the next cluster starts only once that rollout has finished; a failed
    /// or timed-out rollout is a failure, and so is a write the cluster stored other than
    /// reviewed, whatever the kind. `on_result` hears each cluster as it ends, and before
    /// that as [`FleetStatus::WaitingForRollout`] while its rollout is awaited. While a cluster
    /// refused in the preview is not dropped, nothing runs: that cluster fails with its refusal
    /// and every other is not started. Writes are never retried.
    pub fn run_fleet(
        &self,
        preview: FleetPreview,
        cancel: FleetCancel,
        mut on_result: impl FnMut(&FleetResult) + Send + 'static,
    ) -> impl Future<Output = FleetReport> + Send + 'static {
        let core = self.clone();
        let blocked = !preview.unresolved().is_empty();
        let wait = preview.rollout_wait();
        let pause = preview.pause_after_first;
        // What a write with no rollout to wait for ends as.
        let written = match preview.action {
            FleetAction::Delete => FleetStatus::DeletionRequested,
            _ => FleetStatus::Done,
        };
        // Every member the run acts on, with the connection it was reviewed on.
        let held: Vec<(ClusterId, Option<ConnectionIdentity>)> = preview
            .entries
            .iter()
            .filter(|entry| entry.will_run())
            .map(|entry| (entry.cluster().to_owned(), entry.connection.clone()))
            .collect();
        let members = preview
            .entries
            .iter()
            .map(|entry| FleetMember {
                cluster: entry.cluster().to_owned(),
                server: entry.server().to_owned(),
                refused: entry.review.is_err(),
            })
            .collect();
        let log = self
            .action_log()
            .fleet(&preview.action, &preview.object, members);
        let steps = preview
            .entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| Step {
                cluster: entry.member.context().to_owned(),
                dropped: entry.dropped,
                blocked: blocked && entry.review.is_ok(),
                work: (entry.member, entry.review, log.turn(index)),
            })
            .collect();
        // A member tried logs its own write; the others are logged here as they are heard.
        let on_result = move |result: &FleetResult| {
            match &result.status {
                FleetStatus::Skipped(skip) => log.skipped(&result.cluster, skip),
                FleetStatus::Failed(error) => log.failed(&result.cluster, error),
                _ => {}
            }
            on_result(result);
        };
        let waiting = cancel.clone();
        let check = connections_check(self.clone(), held, preview.hold);
        drive(
            steps,
            cancel,
            pause,
            check,
            on_result,
            move |(member, review, turn)| {
                let core = core.clone();
                let cancel = waiting.clone();
                let written = written.clone();
                async move {
                    let reviewed = review?;
                    let bound = core.bound_to(member);
                    let intent = reviewed.intent;
                    // Stamped before the write: a disconnect asked for from here on ends the wait.
                    // The connection is checked before each turn, so the gate's checks suffice here.
                    let follow = RolloutFollow::stamp(bound.clone(), &intent, None, cancel)
                        .with_timeout(wait.unwrap_or(ROLLOUT_TIMEOUT));
                    let (notes, write) = bound.run_write_noted(intent, None, Some(turn));
                    let outcome = match write.await {
                        Ok(outcome) => outcome,
                        Err(error) if notes.may_have_applied(&error) => {
                            return Ok(Turn::Ended(FleetStatus::Unclear(error)));
                        }
                        Err(error) => return Err(error),
                    };
                    // Whatever the kind: a change the cluster stored otherwise is not the reviewed one.
                    if let Stored::Altered(why) = &outcome.stored {
                        return Ok(Turn::Ended(FleetStatus::Altered(why.clone())));
                    }
                    if wait.is_none() {
                        return Ok(Turn::Ended(written));
                    }
                    let wait = follow.follow(&outcome, |_| {});
                    Ok(Turn::Waits(async move {
                        match wait.await {
                            // Only kinds with rollouts are waited for, so the object read back
                            // does not say how its rollout stands: never taken for finished.
                            RolloutEnd::NoRollout => {
                                FleetStatus::RolloutFailed(RolloutFailure::Unread(
                                    WriteError::Failed(NO_ROLLOUT_STATE.to_owned()),
                                ))
                            }
                            RolloutEnd::RolledOut => FleetStatus::RolledOut,
                            RolloutEnd::Failed(failure) => FleetStatus::RolloutFailed(failure),
                            // Not rolled out: as before, a failure that stops the run.
                            RolloutEnd::Held(why) => {
                                FleetStatus::RolloutFailed(RolloutFailure::Failed(why))
                            }
                            RolloutEnd::Stopped => FleetStatus::RolloutNotAwaited,
                        }
                    }))
                }
            },
        )
    }
}

/// Why a rollout that should be there could not be judged.
const NO_ROLLOUT_STATE: &str = "the cluster's answer does not say how the rollout stands";

/// How many members a preview reviews at once. A preview changes nothing, so its members need
/// not wait for each other; a run still goes one member at a time.
pub const PREVIEW_CONCURRENCY: usize = 4;

/// Runs `review` on each of `items`, at most `limit` at a time, and returns the answers in the
/// order of `items`, however they finish. A slow item holds back only its own answer: the next
/// item starts as soon as any other finishes. Dropping the future drops every review still going.
async fn in_order<I, T, F>(items: Vec<I>, limit: usize, mut review: impl FnMut(I) -> F) -> Vec<T>
where
    F: Future<Output = T>,
{
    use futures::StreamExt as _;
    let mut answers: Vec<Option<T>> = std::iter::repeat_with(|| None).take(items.len()).collect();
    let started = items.into_iter().enumerate().map(|(index, item)| {
        let answer = review(item);
        async move { (index, answer.await) }
    });
    let mut finished = futures::stream::iter(started).buffer_unordered(limit.max(1));
    while let Some((index, answer)) = finished.next().await {
        answers[index] = Some(answer);
    }
    // Every item answered, each once.
    answers.into_iter().flatten().collect()
}

/// The review and server dry run of `action` on one member, on a handle bound to it.
async fn review_member(
    core: &CoreHandle,
    member: &AdmittedMember,
    action: &FleetAction,
    object: &FleetObject,
    uid: Option<String>,
) -> Result<ReviewedMember, WriteError> {
    let bound = core.bound_to(member.clone());
    let target = WriteTarget {
        cluster: member.context().to_owned(),
        server: Some(member.server().to_owned()),
        kind: object.kind.clone(),
        namespace: object.namespace.clone(),
        name: object.name.clone(),
        uid,
        resource_version: None,
    };
    // A delete says what it takes with it on each member, and a scale which autoscalers may
    // override it there, as for one object.
    let review = match action {
        FleetAction::Delete | FleetAction::Scale { .. } => {
            bound
                .review_write_with_blast(target, action.proposal())
                .await?
        }
        _ => bound.review_write(target, action.proposal()).await?,
    };
    // An edit's review was its server dry run; an action's comes next, holding its object.
    let warnings = review.warnings().to_vec();
    let blast = review.blast().clone();
    let intent = review.into_intent().holding_spec();
    bound.dry_run_write(intent.clone()).await?;
    Ok(ReviewedMember {
        intent,
        warnings,
        blast,
    })
}

/// One cluster's turn in [`drive`].
struct Step<W> {
    cluster: ClusterId,
    dropped: bool,
    /// The run does not start: another cluster's refusal was not dropped.
    blocked: bool,
    work: W,
}

/// How a step's work in [`drive`] went on from its write.
enum Turn<A> {
    /// The cluster ended with this status.
    Ended(FleetStatus),
    /// A wait (its rollout) that ends the cluster.
    Waits(A),
}

/// Before each turn: the first acting member whose connection is no longer the one it was
/// reviewed on, or the first of those still to come that `hold` finds without one, read from the
/// core then, not from what a front end has heard so far.
fn connections_check(
    core: CoreHandle,
    held: Vec<(ClusterId, Option<ConnectionIdentity>)>,
    hold: Option<FleetHold>,
) -> impl FnMut(Vec<ClusterId>) -> std::pin::Pin<Box<dyn Future<Output = Option<FleetSkip>> + Send>>
{
    let held = Arc::new(held);
    move |to_come| {
        let (now, held) = (core.connection_identities(), held.clone());
        let (core, hold) = (core.clone(), hold.clone());
        Box::pin(async move {
            let now = now.await;
            let changed = held
                .iter()
                .find(|(cluster, reviewed)| {
                    reviewed.is_none() || now.get(cluster) != reviewed.as_ref()
                })
                .map(|(cluster, _)| FleetSkip::ConnectionChanged(cluster.clone()));
            let (None, Some(hold), Some(next)) = (&changed, hold, to_come.first().cloned()) else {
                return changed;
            };
            // On the core's runtime: a front end polls a run on an executor of its own.
            let lost = core
                .on_runtime(async move { hold.lost(to_come).await })
                .await;
            lost.unwrap_or(Some(next)).map(FleetSkip::ConnectionEnded)
        })
    }
}

/// The run loop: knows nothing about what a step does. A step's work that leaves a wait
/// (its rollout) is heard as waiting, then ends when the wait does. After a failure or a cancel,
/// and with `pause` after the first step tried, no later step's work starts. Right before each step's work, `changed` gets the clusters still
/// to come, that one first, and says which acting member's connection changed or ended, if one
/// did: that step and every later one are not tried.
async fn drive<W, F, A, C>(
    steps: Vec<Step<W>>,
    cancel: FleetCancel,
    pause: bool,
    mut changed: impl FnMut(Vec<ClusterId>) -> C,
    mut on_result: impl FnMut(&FleetResult),
    mut run: impl FnMut(W) -> F,
) -> FleetReport
where
    F: Future<Output = Result<Turn<A>, WriteError>>,
    A: Future<Output = FleetStatus>,
    C: Future<Output = Option<FleetSkip>>,
{
    let mut results = Vec::with_capacity(steps.len());
    let mut failed = false;
    // Set once a step was tried, if the run is to end there.
    let mut paused = false;
    // Once a connection has changed or ended, the run is over.
    let mut moved: Option<FleetSkip> = None;
    let acting = steps.iter().filter(|step| !step.dropped && !step.blocked);
    let mut to_come: Vec<ClusterId> = acting.map(|step| step.cluster.clone()).collect();
    for step in steps {
        let over = failed || paused || cancel.is_cancelled() || moved.is_some();
        if !step.dropped && !step.blocked && !over {
            moved = changed(to_come.clone()).await;
        }
        to_come.retain(|cluster| *cluster != step.cluster);
        let status = if step.dropped {
            FleetStatus::Skipped(FleetSkip::Dropped)
        } else if step.blocked {
            FleetStatus::Skipped(FleetSkip::NotStarted)
        } else if failed {
            FleetStatus::Skipped(FleetSkip::AfterFailure)
        } else if let Some(skip) = &moved {
            FleetStatus::Skipped(skip.clone())
        } else if cancel.is_cancelled() {
            FleetStatus::Skipped(FleetSkip::Cancelled)
        } else if paused {
            FleetStatus::Skipped(FleetSkip::Paused)
        } else {
            let status = match run(step.work).await {
                Ok(Turn::Ended(status)) => status,
                Ok(Turn::Waits(wait)) => {
                    on_result(&FleetResult {
                        cluster: step.cluster.clone(),
                        status: FleetStatus::WaitingForRollout,
                    });
                    wait.await
                }
                Err(error) => FleetStatus::Failed(error),
            };
            failed = status.stops_run();
            paused = pause;
            status
        };
        let result = FleetResult {
            cluster: step.cluster,
            status,
        };
        on_result(&result);
        results.push(result);
    }
    FleetReport { results }
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
