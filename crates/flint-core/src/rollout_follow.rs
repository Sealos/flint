//! Following a write's rollout: after a scale, a rollout restart or an applied manifest on a
//! Deployment, StatefulSet or DaemonSet, reading the object until the change has rolled out,
//! failed, or not finished in time (#871, #1073).
//!
//! A fleet run waits this way for each member before the next ([`crate::fleet`]); a single
//! cluster's write is followed the same way ([`CoreHandle::rollout_follow`]). The follow is
//! stamped right before the write, so a disconnect asked for from then on ends it.
//!
//! Following only reads, each time through the gate the write went through: the same pin,
//! credential identity and member, and refused after a disconnect. It never writes, retries or
//! repeats the write. With the connection the write was confirmed on, it also stops once the
//! core holds another connection for the context. It is tied to the generation the cluster
//! showed for the write, so a spec changed again at any point after the write is superseded,
//! and a write whose generation the cluster did not show, or whose change the cluster altered,
//! does not pass. Dropping its future stops it.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::handle::{ConnectionIdentity, CoreHandle};
use crate::rollout::{RolloutWait, Written, rollout_wait_after};
use crate::write::{
    ResourceChange, SpecChange, Stored, WriteAction, WriteError, WriteIntent, WriteOutcome,
};

/// How long a rollout is followed unless the caller says otherwise: a Deployment's default
/// progress deadline, after which its controller reports the rollout failed.
pub const ROLLOUT_TIMEOUT: Duration = Duration::from_secs(600);

/// How often a follow reads the object again, at most.
const ROLLOUT_POLL: Duration = Duration::from_secs(2);

/// How often a follow looks for a cancel between reads.
const CANCEL_TICK: Duration = Duration::from_millis(100);

/// Stops a wait, and a fleet run before its next cluster. Clones share the same flag.
#[derive(Debug, Clone, Default)]
pub struct WaitCancel(Arc<AtomicBool>);

impl WaitCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Why a write that was accepted did not roll out, as far as following it could tell.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RolloutFailure {
    /// The rollout cannot finish automatically, or the controller gave up.
    #[error("the rollout failed: {0}")]
    Failed(String),
    #[error("the rollout did not finish within {}", wait_text(*.0))]
    TimedOut(Duration),
    /// The object could not be read again: refused by the gate, gone, replaced, unanswered, or
    /// its connection changed. The write itself was accepted.
    #[error("the change was made, but its rollout could not be checked: {0}")]
    Unread(WriteError),
    /// The object's spec changed again (by a controller, GitOps or someone else) before the
    /// rollout of this change finished, so this change's rollout can no longer be judged.
    #[error("the object was changed again before this change finished rolling out")]
    Superseded,
}

/// `timeout` in words: "10 minutes", or in seconds when it is no whole number of minutes.
pub fn wait_text(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    if seconds >= 60 && seconds.is_multiple_of(60) {
        let minutes = seconds / 60;
        format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
    } else {
        format!("{} s", timeout.as_secs_f32())
    }
}

/// How a followed rollout ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RolloutEnd {
    /// The object's kind reports no rollout status to follow.
    NoRollout,
    /// The change rolled out.
    RolledOut,
    /// It failed, did not finish in time, or could no longer be followed.
    Failed(RolloutFailure),
    /// The pod template changed, but the controller holds the pods back, in these words: a
    /// paused Deployment, or a StatefulSet or DaemonSet updated `OnDelete`. Not rolled out.
    Held(String),
    /// Cancelled before the rollout finished.
    Stopped,
}

/// Whether `intent` changes a workload in a way its controller rolls out, as its review found:
/// a scale to another count, a rollout restart or undo, or an applied manifest that changes the spec,
/// of a kind with rollouts. A delete, a scale to the same count and an apply that changes only
/// metadata have nothing to follow: an earlier rollout's failure is not theirs.
pub fn rolls_out(intent: &WriteIntent) -> bool {
    let changes = match &intent.action {
        WriteAction::Resource(action) => match action.change() {
            ResourceChange::Scale { from, to } => from != to,
            ResourceChange::RolloutRestart | ResourceChange::UndoRollout { .. } => true,
            _ => false,
        },
        WriteAction::ApplyYaml(edit) => edit.spec_change() != SpecChange::Nothing,
    };
    changes && crate::action_kinds::restarts(&intent.target.kind)
}

/// Whether `intent` changes the pod template, which a paused Deployment or a workload updated
/// `OnDelete` does not roll out by itself: a restart, a rollout's undo, or an apply that changes
/// the template.
fn changes_template(intent: &WriteIntent) -> bool {
    match &intent.action {
        WriteAction::Resource(action) => {
            matches!(
                action.change(),
                ResourceChange::RolloutRestart | ResourceChange::UndoRollout { .. }
            )
        }
        WriteAction::ApplyYaml(edit) => edit.spec_change() == SpecChange::Template,
    }
}

/// The rollout of one write, stamped right before that write and followed after it.
#[derive(Clone)]
pub struct RolloutFollow {
    /// The handle the write runs on, bound to its member if it is one.
    core: CoreHandle,
    /// The write, whose gate every read goes through.
    intent: WriteIntent,
    written: Written,
    /// [`CoreHandle::disconnects_of`] the cluster before the write.
    disconnects: u64,
    /// The connection the write was confirmed on, if the caller knows it.
    connection: Option<ConnectionIdentity>,
    cancel: WaitCancel,
    timeout: Duration,
}

impl CoreHandle {
    /// Stamps the rollout of `intent`, about to run on this handle, if it has one
    /// ([`rolls_out`]): call it right before [`CoreHandle::run_write`], then
    /// [`RolloutFollow::follow`] with what the write answered. `connection` is the context's
    /// connection the write was confirmed on: once the core holds another, following stops.
    pub fn rollout_follow(
        &self,
        intent: &WriteIntent,
        connection: Option<ConnectionIdentity>,
    ) -> Option<RolloutFollow> {
        rolls_out(intent)
            .then(|| RolloutFollow::stamp(self.clone(), intent, connection, WaitCancel::new()))
    }
}

impl RolloutFollow {
    /// A follow of `intent`'s write on `core`, stamped now: before the write.
    pub(crate) fn stamp(
        core: CoreHandle,
        intent: &WriteIntent,
        connection: Option<ConnectionIdentity>,
        cancel: WaitCancel,
    ) -> Self {
        let restart = matches!(
            &intent.action,
            WriteAction::Resource(action)
                if matches!(action.change(), ResourceChange::RolloutRestart)
        );
        Self {
            disconnects: core.disconnects_of(&intent.target.cluster),
            core,
            intent: intent.clone(),
            written: Written {
                restart,
                template: restart || changes_template(intent),
                at: k8s_openapi::jiff::Timestamp::now(),
            },
            connection,
            cancel,
            timeout: ROLLOUT_TIMEOUT,
        }
    }

    /// Follows for at most `timeout` instead of [`ROLLOUT_TIMEOUT`].
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Reads the object `outcome` wrote until its rollout finishes, fails, times out, or this
    /// is cancelled. `progress` hears where it stands each time that changes. Sends nothing but
    /// reads, on the core's runtime; dropping the future stops it.
    pub fn follow<P: FnMut(&str) + Send + 'static>(
        self,
        outcome: &WriteOutcome,
        progress: P,
    ) -> impl Future<Output = RolloutEnd> + Send + 'static + use<P> {
        let wait = Wait {
            uid: outcome
                .uid
                .clone()
                .or_else(|| self.intent.target.uid.clone()),
            stored: outcome.stored.clone(),
            follow: self,
        };
        let entry = outcome.entry.clone();
        async move {
            let core = wait.follow.core.clone();
            let end = core
                .on_runtime(wait.run(progress))
                .await
                .unwrap_or(RolloutEnd::Failed(RolloutFailure::Unread(
                    crate::WriteRefusal::Stopped.into(),
                )));
            if let Some(entry) = &entry {
                core.action_log().rollout_ended(entry, &end);
            }
            end
        }
    }
}

/// A follow and the write it follows.
struct Wait {
    follow: RolloutFollow,
    /// The object the write changed, and the generation it changed it to, as the write
    /// answered: a read of any other is not this change rolling out.
    uid: Option<String>,
    stored: Stored,
}

impl Wait {
    async fn run(self, mut progress: impl FnMut(&str)) -> RolloutEnd {
        use tokio::time::Instant;
        let failed = RolloutEnd::Failed;
        let follow = &self.follow;
        let deadline = Instant::now() + follow.timeout;
        let poll = ROLLOUT_POLL.min(follow.timeout / 4).max(CANCEL_TICK);
        let mut told: Option<String> = None;
        // A cancel during the write's own reads wins over what they found.
        if follow.cancel.is_cancelled() {
            return RolloutEnd::Stopped;
        }
        // A scale's generation comes from the first read, which is this wait's: bounded by its
        // deadline and ended by a cancel.
        let (uid, mut known) = match (&self.stored, self.uid.as_deref()) {
            (Stored::Unread(_), Some(uid)) => (uid, None),
            (stored, uid) => match written(uid, stored) {
                Ok((uid, generation)) => (uid, Some(generation)),
                Err(failure) => return failed(failure),
            },
        };
        loop {
            if follow.cancel.is_cancelled() {
                return RolloutEnd::Stopped;
            }
            if Instant::now() >= deadline {
                return failed(RolloutFailure::TimedOut(follow.timeout));
            }
            // Still the connection the write was made on, before a read goes out.
            if let Some(end) = self.moved(deadline).await {
                return end;
            }
            let read = follow.core.read_written(&follow.intent, follow.disconnects);
            // A cancel does not wait for a slow read: the write is done, the read only checks.
            let read = tokio::select! {
                read = tokio::time::timeout_at(deadline, read) => read,
                () = self.cancelled() => return RolloutEnd::Stopped,
            };
            // A cancel while that read was answered wins over what it found, an error too.
            if follow.cancel.is_cancelled() {
                return RolloutEnd::Stopped;
            }
            let object = match read {
                Err(_) => return failed(RolloutFailure::TimedOut(follow.timeout)),
                Ok(Err(error)) => return failed(RolloutFailure::Unread(error)),
                Ok(Ok(object)) => object,
            };
            // And still after it: a read answered across a change of connection says nothing
            // about the one the write was made on.
            if let Some(end) = self.moved(deadline).await {
                return end;
            }
            // The object written, not one made since under its name.
            if object.pointer("/metadata/uid").and_then(Value::as_str) != Some(uid) {
                return failed(RolloutFailure::Unread(WriteError::Replaced));
            }
            let generation = match (known, &self.stored) {
                (Some(generation), _) => generation,
                (None, Stored::Unread(scale)) => match written(Some(uid), &scale.stored(&object)) {
                    Ok((_, generation)) => *known.insert(generation),
                    Err(failure) => return failed(failure),
                },
                (None, stored) => match written(Some(uid), stored) {
                    Ok((_, generation)) => *known.insert(generation),
                    Err(failure) => return failed(failure),
                },
            };
            // This change's spec, not one written since, from the first read on.
            let live = object
                .pointer("/metadata/generation")
                .and_then(Value::as_i64);
            if live != Some(generation) {
                return failed(RolloutFailure::Superseded);
            }
            match rollout_wait_after(&follow.intent.target.kind, &object, follow.written) {
                None => return RolloutEnd::NoRollout,
                Some(RolloutWait::Finished) => return RolloutEnd::RolledOut,
                Some(RolloutWait::Failed(why)) => return failed(RolloutFailure::Failed(why)),
                Some(RolloutWait::Held(why)) => return RolloutEnd::Held(why),
                Some(RolloutWait::Waiting(now)) => {
                    if told.as_deref() != Some(now.as_str()) {
                        progress(&now);
                        told = Some(now);
                    }
                }
            }
            let next = (Instant::now() + poll).min(deadline);
            tokio::select! {
                () = tokio::time::sleep_until(next) => {}
                () = self.cancelled() => {}
            }
        }
    }

    /// How the follow ends if the cluster's connection is no longer the one the write was made
    /// on: a disconnect asked for since the write, or, with the connection it was confirmed on,
    /// another connection held by the core now. Asks the core about this one context only.
    async fn moved(&self, deadline: tokio::time::Instant) -> Option<RolloutEnd> {
        let follow = &self.follow;
        let cluster = &follow.intent.target.cluster;
        let changed = || {
            Some(RolloutEnd::Failed(RolloutFailure::Unread(
                WriteError::ConnectionChanged,
            )))
        };
        if follow
            .core
            .disconnect_ends_write(cluster, follow.disconnects)
        {
            return changed();
        }
        let held = follow.connection.as_ref()?;
        let now = follow.core.connection_identity_of(cluster);
        let now = tokio::select! {
            now = tokio::time::timeout_at(deadline, now) => now,
            () = self.cancelled() => return Some(RolloutEnd::Stopped),
        };
        match now {
            Err(_) => Some(RolloutEnd::Failed(RolloutFailure::TimedOut(follow.timeout))),
            Ok(now) if now.as_ref() != Some(held) => changed(),
            Ok(_) => None,
        }
    }

    /// Ends once the follow is cancelled.
    async fn cancelled(&self) {
        while !self.follow.cancel.is_cancelled() {
            tokio::time::sleep(CANCEL_TICK).await;
        }
    }
}

/// The object a write changed and the generation it changed it to, which its follow is tied
/// to. Not knowing either fails the follow: a change made between the write and the first read
/// would pass for this one.
fn written<'a>(uid: Option<&'a str>, stored: &Stored) -> Result<(&'a str, i64), RolloutFailure> {
    let failed = |why: &str| Err(RolloutFailure::Unread(WriteError::Failed(why.to_owned())));
    match (uid, stored) {
        (_, Stored::Altered(why)) => failed(why),
        (_, Stored::Superseded) => Err(RolloutFailure::Superseded),
        (Some(uid), Stored::Generation(generation)) => Ok((uid, *generation)),
        _ => failed("the cluster did not show which version of the object the change made"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{RolloutFailure, Stored, WaitCancel, WriteError, wait_text, written};

    #[test]
    fn a_timeout_is_worded_in_minutes_when_whole() {
        assert_eq!(wait_text(Duration::from_secs(600)), "10 minutes");
        assert_eq!(wait_text(Duration::from_secs(60)), "1 minute");
        assert_eq!(wait_text(Duration::from_millis(1500)), "1.5 s");
        assert_eq!(
            RolloutFailure::TimedOut(Duration::from_secs(600)).to_string(),
            "the rollout did not finish within 10 minutes"
        );
    }

    // covers #879: a wait is tied to the object and generation its write stored; a write the cluster
    // did not show, or altered, fails the wait instead of taking the first read for its own.
    #[test]
    fn a_wait_needs_the_object_and_generation_its_write_made() {
        let known = Stored::Generation(3);
        assert_eq!(written(Some("uid-1"), &known), Ok(("uid-1", 3)));
        let altered =
            Stored::Altered("the cluster did not keep the 5 replicas asked for".to_owned());
        assert_eq!(
            written(Some("uid-1"), &altered),
            Err(RolloutFailure::Unread(WriteError::Failed(
                "the cluster did not keep the 5 replicas asked for".to_owned()
            )))
        );
        assert_eq!(
            written(Some("uid-1"), &Stored::Superseded),
            Err(RolloutFailure::Superseded)
        );
        for (case, (uid, stored)) in [(None, &known), (Some("uid-1"), &Stored::Unknown)]
            .into_iter()
            .enumerate()
        {
            assert!(
                matches!(
                    written(uid, stored),
                    Err(RolloutFailure::Unread(WriteError::Failed(_)))
                ),
                "case {case}"
            );
        }
    }

    #[test]
    fn clones_of_a_cancel_share_it() {
        let cancel = WaitCancel::new();
        let other = cancel.clone();
        assert!(!other.is_cancelled());
        cancel.cancel();
        assert!(other.is_cancelled());
    }
}
