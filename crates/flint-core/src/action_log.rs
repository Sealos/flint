//! `actions.jsonl`: what Flint changed on clusters, kept on this computer (#1311).
//!
//! Every write goes through `CoreHandle::run_write_entry`, which appends one entry once the
//! cluster has answered, or once the write was refused. A fleet run adds one entry for each
//! member it did not try, so a run's entries name every member. A followed rollout's end is a
//! second line, which a read joins to its entry. A write still under way when Flint quits gets
//! its entry then, with an unknown outcome (`ActionLog::quit`).
//!
//! - **Never in a write's way.** An entry is handed to a thread of its own: no write waits for
//!   the disk, and none fails because the log could not be written. What could not be saved is
//!   tried again with the next entry, and a read says how much is still unsaved.
//! - **No content.** An entry holds names, counts and Flint's own words: no manifest, no Secret
//!   value, and no message from a server, which may quote either (`why`).
//! - **Append-only.** Lines are added and never changed. At `MAX_FILE_BYTES` the file becomes
//!   [`OLD_FILE`], in place of the one before, so the log keeps between one and two files of it.
//! - **Local.** It is this computer's record of this user's Flint, not an audit log: the user can
//!   edit it, and changes made with other tools are not in it.
//!
//! JSON, one entry a line, since a TOML file cannot be appended to safely: a line cut short by a
//! crash spoils that line alone.

// module-tests: action_log_tests.rs

use std::collections::{HashMap, HashSet};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::autoscaler_hold::HoldChange;
use crate::cronjob_suspend::SuspendChange;
use crate::fleet::{FleetAction, FleetObject, FleetSkip};
use crate::karpenter_protect::ProtectChange;
use crate::redact;
use crate::rollout_follow::{RolloutEnd, RolloutFailure};
use crate::settings::lock_file;
use crate::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteIntent, WriteOutcome, WriteTarget,
};

pub const FILE: &str = "actions.jsonl";
/// The log before [`FILE`], once that filled up.
pub const OLD_FILE: &str = "actions.old.jsonl";
const FORMAT_VERSION: u32 = 1;
/// The size at which [`FILE`] makes way for a new one: well over ten thousand entries.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// The most lines kept to try again while the log cannot be written.
const MAX_UNSAVED: usize = 1000;

/// Names one entry in every run and process.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryId(String);

impl EntryId {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(format!(
            "{:x}-{:x}-{:x}",
            Timestamp::now().as_microsecond(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who a write was sent as. Names only, never a credential.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// The kubeconfig `user` entry of the context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Who the cluster said the credential is. Asked only of a credential from a plugin or an
    /// auth provider, so absent for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_in_as: Option<String>,
}

/// What was done. Counts and revisions only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// `creates` is unknown for a member a fleet run refused or left before reviewing it.
    Apply {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        creates: Option<bool>,
    },
    Delete,
    Scale {
        /// Unknown for a member a fleet run never reviewed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u32>,
        to: u32,
    },
    RolloutRestart,
    Cordon,
    Uncordon,
    Drain {
        delete_emptydir_data: bool,
        force: bool,
    },
    PauseAutoscaler,
    HoldAutoscaler {
        replicas: u32,
    },
    ResumeAutoscaler,
    ProtectNode,
    UnprotectNode,
    RefreshExternalSecret,
    SuspendCronJob,
    ResumeCronJob,
    TriggerCronJob {
        /// The Job it creates.
        job: String,
    },
    UndoRollout {
        from_revision: u64,
        to_revision: u64,
    },
}

impl Action {
    fn of(action: &WriteAction) -> Self {
        let change = match action {
            WriteAction::ApplyYaml(edit) => {
                return Action::Apply {
                    creates: Some(edit.creates()),
                };
            }
            WriteAction::Resource(action) => action.change(),
        };
        match change {
            ResourceChange::Delete => Action::Delete,
            ResourceChange::Scale { from, to } => Action::Scale {
                from: Some(*from),
                to: *to,
            },
            ResourceChange::RolloutRestart => Action::RolloutRestart,
            ResourceChange::Cordon => Action::Cordon,
            ResourceChange::Uncordon => Action::Uncordon,
            ResourceChange::Drain {
                delete_emptydir_data,
                force,
            } => Action::Drain {
                delete_emptydir_data: *delete_emptydir_data,
                force: *force,
            },
            ResourceChange::Autoscaler { change, .. } => match change {
                HoldChange::Pause => Action::PauseAutoscaler,
                HoldChange::Hold { replicas } => Action::HoldAutoscaler {
                    replicas: *replicas,
                },
                HoldChange::Resume => Action::ResumeAutoscaler,
            },
            ResourceChange::Disruption { change, .. } => match change {
                ProtectChange::Protect => Action::ProtectNode,
                ProtectChange::Unprotect => Action::UnprotectNode,
            },
            ResourceChange::RefreshExternalSecret { .. } => Action::RefreshExternalSecret,
            ResourceChange::Suspend { change, .. } => match change {
                SuspendChange::Suspend => Action::SuspendCronJob,
                SuspendChange::Resume => Action::ResumeCronJob,
            },
            ResourceChange::TriggerNow { job, .. } => Action::TriggerCronJob {
                job: job.name().to_owned(),
            },
            ResourceChange::UndoRollout { plan } => Action::UndoRollout {
                from_revision: plan.from_revision(),
                to_revision: plan.to_revision(),
            },
        }
    }

    fn of_fleet(action: &FleetAction) -> Self {
        match action {
            FleetAction::RolloutRestart => Action::RolloutRestart,
            FleetAction::Scale { to } => Action::Scale {
                from: None,
                to: *to,
            },
            FleetAction::ApplyYaml { .. } => Action::Apply { creates: None },
            FleetAction::Delete => Action::Delete,
        }
    }
}

/// What the server's dry run of the change said, before it was confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DryRun {
    Accepted,
    /// The review or its dry run refused it, so it was never sent.
    Refused,
    /// This action has none.
    NotRun,
}

/// How a write ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    /// The cluster accepted it.
    Done,
    /// The cluster accepted it and stored something other than what was reviewed.
    Altered,
    /// A drain that cordoned its node and did not evict every pod it was to ([`Entry::drain`]).
    Partial {
        /// Why it stopped early, if it did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// Refused before the change was sent: nothing changed.
    NotSent { why: String },
    /// The cluster refused it, or the object was not the one reviewed.
    Failed { why: String },
    /// No clear answer: it may or may not have applied.
    Unclear { why: String },
    /// A fleet run did not try this member.
    Skipped { why: String },
}

/// How many pods a drain evicted and left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainCounts {
    pub evicted: usize,
    /// Left on the node: a disruption budget, no controller, local data.
    pub blocked: usize,
    /// Not tried, because the drain stopped first.
    pub not_tried: usize,
    /// Evicted, and not confirmed gone when the drain ended.
    pub terminating: usize,
}

/// How the rollout after a write ended, as far as Flint followed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rollout {
    RolledOut,
    /// The kind reported nothing to follow.
    NothingToFollow,
    Failed,
    TimedOut,
    /// Its object could not be read again.
    NotChecked,
    /// Changed again before it finished.
    Superseded,
    /// A paused Deployment, or a workload updated `OnDelete`.
    Held,
    /// Following it was cancelled.
    NotAwaited,
}

impl Rollout {
    fn of(end: &RolloutEnd) -> Self {
        match end {
            RolloutEnd::NoRollout => Rollout::NothingToFollow,
            RolloutEnd::RolledOut => Rollout::RolledOut,
            RolloutEnd::Failed(RolloutFailure::Failed(_)) => Rollout::Failed,
            RolloutEnd::Failed(RolloutFailure::TimedOut(_)) => Rollout::TimedOut,
            RolloutEnd::Failed(RolloutFailure::Unread(_)) => Rollout::NotChecked,
            RolloutEnd::Failed(RolloutFailure::Superseded) => Rollout::Superseded,
            RolloutEnd::Held(_) => Rollout::Held,
            RolloutEnd::Stopped => Rollout::NotAwaited,
        }
    }
}

/// Which member of which fleet run an entry is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTurn {
    /// The same for every entry of one run.
    pub run: EntryId,
    /// Its place in the run, from 1.
    pub turn: usize,
    /// How many members the run has, so one missing from the log shows (Flint quit, say).
    pub of: usize,
}

/// One write, or one member of a fleet run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: EntryId,
    /// When it ended.
    pub at: Timestamp,
    /// The kubeconfig context.
    pub cluster: String,
    /// Its API server, as [`redact::server_url`] shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Absent when it was refused before Flint had a connection to send it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// As [`crate::read::KindId`] shows it: `deployments.apps`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    pub action: Action,
    pub dry_run: DryRun,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<DrainCounts>,
    /// It starts a rollout, so [`Self::rollout`] is expected.
    #[serde(default)]
    pub rolls_out: bool,
    /// How that rollout ended; `None` until then, and for good if following it was cut short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<Rollout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet: Option<FleetTurn>,
}

/// One line of the file.
#[derive(Serialize, Deserialize)]
struct Record {
    v: u32,
    #[serde(flatten)]
    line: Line,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Entry(Box<Entry>),
    /// The end of the rollout of `entry`, written before.
    Rollout {
        entry: EntryId,
        at: Timestamp,
        end: Rollout,
    },
}

/// The log as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionLogRead {
    /// Newest first.
    pub entries: Vec<Entry>,
    /// Lines that are not entries this version of Flint reads, or were cut short: left out.
    pub unreadable: usize,
    /// Lines of this run that could not be saved yet, and are tried again with the next one.
    pub unsaved: usize,
    /// Lines of this run given up on, so never in the log.
    pub lost: usize,
    /// [`OLD_FILE`] is there and could not be read, so its entries are missing.
    pub older_unread: bool,
}

/// What a running write did so far, noted as it goes: what its error alone does not tell.
#[derive(Clone, Debug, Default)]
struct Noted {
    identity: Option<Identity>,
    /// The request that changes something went out.
    sent: bool,
    /// The HTTP status of the API server's last error.
    status: Option<u16>,
}

tokio::task_local! {
    /// The write this task runs. Unset outside one (a review, a fleet's dry run), where nothing
    /// is noted.
    static NOTED: Arc<Mutex<Noted>>;
}

fn note(change: impl FnOnce(&mut Noted)) {
    let _ =
        NOTED.try_with(|noted| change(&mut noted.lock().unwrap_or_else(PoisonError::into_inner)));
}

/// Notes who the write's next request goes out as.
pub(crate) fn note_identity(user: Option<String>, signed_in_as: Option<String>) {
    note(|noted| noted.identity = Some(Identity { user, signed_in_as }));
}

/// Notes that the request that changes something goes out now. Called right before each one: a
/// write that fails without it changed nothing.
pub(crate) fn note_sending() {
    note(|noted| {
        noted.sent = true;
        noted.status = None;
    });
}

/// Notes that the API server answered a request with the error `status`.
pub(crate) fn note_answer(status: u16) {
    note(|noted| noted.status = Some(status));
}

/// Why `error` ended a write, in Flint's words alone: a server's text, a parser's and a
/// transport's are replaced, since they may quote a value or part of a manifest.
fn why(error: &WriteError, noted: &Noted) -> String {
    match error {
        WriteError::Rejected(_) | WriteError::Failed(_) => match (noted.sent, noted.status) {
            (true, Some(status)) => format!("the cluster answered it with HTTP {status}"),
            (true, None) => "the cluster gave no clear answer".to_owned(),
            (false, Some(status)) => {
                format!("the cluster answered a check before it with HTTP {status}")
            }
            (false, None) if matches!(error, WriteError::Rejected(_)) => {
                "this change cannot be made to this object".to_owned()
            }
            (false, None) => "a check before it did not complete".to_owned(),
        },
        WriteError::InvalidYaml(_) => "the YAML was not accepted".to_owned(),
        WriteError::NodeNotRechecked(_) => "the node could not be checked again".to_owned(),
        WriteError::Refused(_)
        | WriteError::NotServed(_)
        | WriteError::Gone
        | WriteError::Replaced
        | WriteError::Conflict
        | WriteError::NameTaken(_)
        | WriteError::IdentityChanged(_)
        | WriteError::ReviewMismatch
        | WriteError::ConnectionChanged
        | WriteError::KubeconfigUnreadable
        | WriteError::CredentialChanged
        | WriteError::CredentialUnreadable
        | WriteError::IdentityUnverified
        | WriteError::IdentityUnavailable => error.to_string(),
    }
}

/// Why a drain stopped after its cordon, in Flint's words as [`why`]. `tried`: it got to the pods,
/// and a status noted since may be a pod's.
fn drain_stop(error: &WriteError, noted: &Noted, tried: bool) -> String {
    let why = match (error, noted.status) {
        (WriteError::Rejected(_) | WriteError::Failed(_), Some(status)) if !tried => {
            format!("the cluster answered it with HTTP {status}")
        }
        (WriteError::Rejected(_) | WriteError::Failed(_), _) => {
            "a request to the cluster failed".to_owned()
        }
        _ => why(error, noted),
    };
    format!("the drain stopped early: {why}")
}

/// How a write that `error` ended went. Each write sends one request that changes something (a
/// drain answers with its report), so one that did not go out changed nothing, and one the API
/// server refused (a 4xx) did not either. A 5xx can come from a gateway in between.
fn failed(error: &WriteError, noted: &Noted) -> Outcome {
    let why = why(error, noted);
    if !noted.sent {
        return Outcome::NotSent { why };
    }
    let refused = matches!(
        error,
        WriteError::Gone | WriteError::Replaced | WriteError::Conflict | WriteError::NameTaken(_)
    ) || noted
        .status
        .is_some_and(|status| (400..500).contains(&status));
    if refused {
        Outcome::Failed { why }
    } else {
        Outcome::Unclear { why }
    }
}

/// What a write noted as it went, for its caller to ask once it has failed.
pub(crate) struct WriteNotes(Arc<Mutex<Noted>>);

impl WriteNotes {
    /// Whether the write that `error` ended may have been made all the same: it was sent, and the
    /// API server did not refuse it. As its log entry says it.
    pub(crate) fn may_have_applied(&self, error: &WriteError) -> bool {
        let noted = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(failed(error, &noted), Outcome::Unclear { .. })
    }
}

fn skipped(skip: &FleetSkip) -> Outcome {
    let why = match skip {
        FleetSkip::Dropped => "left out of the run before it started".to_owned(),
        FleetSkip::AfterFailure => "an earlier cluster failed".to_owned(),
        FleetSkip::Cancelled => "the run was stopped before it".to_owned(),
        FleetSkip::Paused => "the run paused after its first cluster".to_owned(),
        FleetSkip::NotStarted => "the run did not start".to_owned(),
        FleetSkip::ConnectionChanged(cluster) => format!("the connection of {cluster} changed"),
        FleetSkip::ConnectionEnded(cluster) => format!("the connection of {cluster} ended"),
    };
    Outcome::Skipped { why }
}

/// A write under way. Its entry is appended when it ends: by [`Self::run`], also if its task is
/// dropped first. If Flint quits before that, [`ActionLog::quit`] appends it, and the end then
/// adds nothing: a write has one entry.
pub(crate) struct Pending {
    log: ActionLog,
    id: EntryId,
    noted: Arc<Mutex<Noted>>,
}

/// The writes whose entries are still to be appended, in the order they began.
#[derive(Default)]
struct UnderWay {
    writes: Vec<Unended>,
    /// Flint is quitting: nothing waits for a write's end any more.
    quitting: bool,
}

struct Unended {
    entry: Box<Entry>,
    noted: Arc<Mutex<Noted>>,
}

impl Unended {
    /// The entry of a write that ended now, with the identity it went out as.
    fn end(self, outcome: impl FnOnce(&mut Entry, &Noted) -> Outcome) -> Line {
        let noted = self
            .noted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut entry = self.entry;
        entry.outcome = outcome(&mut entry, &noted);
        entry.at = Timestamp::now();
        entry.identity = noted.identity;
        // Nothing rolls out unless it was stored as reviewed.
        entry.rolls_out &= entry.outcome == Outcome::Done;
        Line::Entry(entry)
    }

    fn at_quit(self) -> Line {
        self.end(|_, _| Outcome::Unclear {
            why: "Flint quit before the cluster answered".to_owned(),
        })
    }
}

impl Pending {
    pub(crate) fn notes(&self) -> WriteNotes {
        WriteNotes(self.noted.clone())
    }

    /// Runs `write`, appends its entry once it has ended, and returns what it answered, with the
    /// entry's id.
    pub(crate) async fn run(
        self,
        write: impl Future<Output = Result<WriteOutcome, WriteError>>,
    ) -> Result<WriteOutcome, WriteError> {
        let mut result = NOTED.scope(self.noted.clone(), write).await;
        self.log.end(&self.id, |entry, noted| {
            let outcome = match &mut result {
                Err(error) => return failed(error, noted),
                Ok(outcome) => outcome,
            };
            outcome.entry = Some(entry.id.clone());
            // A created object has its uid only now. (A trigger's is its Job's.)
            if matches!(entry.action, Action::Apply { .. }) && entry.uid.is_none() {
                entry.uid.clone_from(&outcome.uid);
            }
            if let Some(report) = &outcome.drain {
                let drain = DrainCounts {
                    evicted: report.evicted.len(),
                    blocked: report.blocked.len(),
                    not_tried: report.remaining.len(),
                    terminating: report.terminating.len(),
                };
                entry.drain = Some(drain);
                let left = drain.blocked + drain.not_tried + drain.terminating;
                let tried = drain != DrainCounts::default();
                let why = (report.stopped.as_ref()).map(|error| drain_stop(error, noted, tried));
                if left > 0 || why.is_some() {
                    Outcome::Partial { why }
                } else {
                    Outcome::Done
                }
            } else if matches!(outcome.stored, Stored::Altered(_)) {
                Outcome::Altered
            } else {
                Outcome::Done
            }
        });
        result
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // If it has not ended, its task was aborted: the caller let go of it.
        self.log.end(&self.id, |_, noted| {
            if noted.sent {
                Outcome::Unclear {
                    why: "Flint stopped waiting before the cluster answered".to_owned(),
                }
            } else {
                Outcome::NotSent {
                    why: "it was stopped".to_owned(),
                }
            }
        });
    }
}

/// A fleet run's part of the log: the members it did not try. Those it tried log their own
/// write, with [`Self::turn`].
pub(crate) struct FleetLog {
    log: ActionLog,
    run: EntryId,
    action: Action,
    object: FleetObject,
    members: Vec<FleetMember>,
}

/// One member of a run, in its order.
pub(crate) struct FleetMember {
    pub(crate) cluster: String,
    pub(crate) server: String,
    /// Its review or dry run refused it, so it has no write to log.
    pub(crate) refused: bool,
}

impl FleetLog {
    pub(crate) fn turn(&self, index: usize) -> FleetTurn {
        FleetTurn {
            run: self.run.clone(),
            turn: index + 1,
            of: self.members.len(),
        }
    }

    pub(crate) fn skipped(&self, cluster: &str, skip: &FleetSkip) {
        self.append(cluster, skipped(skip));
    }

    /// `cluster` failed at its turn with `error`: logged here only if its review had refused it,
    /// since otherwise its write was.
    pub(crate) fn failed(&self, cluster: &str, error: &WriteError) {
        if self
            .members
            .iter()
            .any(|m| m.cluster == cluster && m.refused)
        {
            let why = why(error, &Noted::default());
            self.append(cluster, Outcome::NotSent { why });
        }
    }

    fn append(&self, cluster: &str, outcome: Outcome) {
        let Some(index) = self.members.iter().position(|m| m.cluster == cluster) else {
            return;
        };
        let member = &self.members[index];
        self.log.append(Line::Entry(Box::new(Entry {
            id: EntryId::new(),
            at: Timestamp::now(),
            cluster: member.cluster.clone(),
            server: Some(redact::server_url(&member.server)),
            identity: None,
            kind: self.object.kind.to_string(),
            namespace: self.object.namespace.clone(),
            name: self.object.name.clone(),
            uid: None,
            action: self.action.clone(),
            dry_run: if member.refused {
                DryRun::Refused
            } else {
                DryRun::Accepted
            },
            outcome,
            drain: None,
            rolls_out: false,
            rollout: None,
            fleet: Some(self.turn(index)),
        })));
    }
}

/// The log of one config directory. Clones share its thread, which starts with the first use and
/// ends with the last clone, once it has written what it was given.
#[derive(Clone)]
pub(crate) struct ActionLog(Arc<Shared>);

struct Shared {
    dir: PathBuf,
    jobs: OnceLock<Option<mpsc::Sender<Job>>>,
    status: Arc<Status>,
    under_way: Mutex<UnderWay>,
}
struct Status {
    /// Moves after each line handed to the log was tried, saved or not.
    changed: watch::Sender<u64>,
    unsaved: AtomicUsize,
    lost: AtomicUsize,
}

enum Job {
    Append(String),
    Read(oneshot::Sender<io::Result<ActionLogRead>>),
    Flush(oneshot::Sender<()>),
}

impl ActionLog {
    pub(crate) fn new(dir: &Path) -> Self {
        Self(Arc::new(Shared {
            dir: dir.to_owned(),
            jobs: OnceLock::new(),
            status: Arc::new(Status {
                changed: watch::channel(0).0,
                unsaved: AtomicUsize::new(0),
                lost: AtomicUsize::new(0),
            }),
            under_way: Mutex::default(),
        }))
    }

    fn under_way(&self) -> MutexGuard<'_, UnderWay> {
        self.0
            .under_way
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes on a write about to run, to append `entry` when it ends.
    fn start(&self, entry: Box<Entry>) -> Pending {
        let pending = Pending {
            log: self.clone(),
            id: entry.id.clone(),
            noted: Arc::default(),
        };
        let write = Unended {
            entry,
            noted: pending.noted.clone(),
        };
        let mut under_way = self.under_way();
        if under_way.quitting {
            // Begun after the quit (a fleet run's next member): its end may not be seen either.
            self.append(write.at_quit());
        } else {
            under_way.writes.push(write);
        }
        pending
    }

    /// Appends the entry of the write `id`, unless that was done.
    fn end(&self, id: &EntryId, outcome: impl FnOnce(&mut Entry, &Noted) -> Outcome) {
        // Held until the line is handed over, so a quit either finds the write or its line.
        let mut under_way = self.under_way();
        if let Some(at) = under_way.writes.iter().position(|w| w.entry.id == *id) {
            let write = under_way.writes.remove(at);
            self.append(write.end(outcome));
        }
    }

    /// The entry of `intent`, about to run.
    pub(crate) fn begin(&self, intent: &WriteIntent, fleet: Option<FleetTurn>) -> Pending {
        let WriteTarget {
            cluster,
            server,
            kind,
            namespace,
            name,
            uid,
            resource_version: _,
        } = &intent.target;
        let dry_run = match &intent.action {
            // An edit's review is its dry run.
            WriteAction::ApplyYaml(_) => true,
            // A fleet preview dry-runs every member.
            WriteAction::Resource(action) => fleet.is_some() || action.change().dry_run_at_review(),
        };
        self.start(Box::new(Entry {
            id: EntryId::new(),
            at: Timestamp::now(),
            cluster: cluster.clone(),
            server: server.as_deref().map(redact::server_url),
            identity: None,
            kind: kind.to_string(),
            namespace: namespace.clone(),
            name: name.clone(),
            uid: uid.clone(),
            action: Action::of(&intent.action),
            dry_run: if dry_run {
                DryRun::Accepted
            } else {
                DryRun::NotRun
            },
            // Until it ends.
            outcome: Outcome::Done,
            drain: None,
            rolls_out: crate::rollout_follow::rolls_out(intent),
            rollout: None,
            fleet,
        }))
    }

    pub(crate) fn fleet(
        &self,
        action: &FleetAction,
        object: &FleetObject,
        members: Vec<FleetMember>,
    ) -> FleetLog {
        FleetLog {
            log: self.clone(),
            run: EntryId::new(),
            action: Action::of_fleet(action),
            object: object.clone(),
            members,
        }
    }

    /// The rollout after the write `entry` ended.
    pub(crate) fn rollout_ended(&self, entry: &EntryId, end: &RolloutEnd) {
        self.append(Line::Rollout {
            entry: entry.clone(),
            at: Timestamp::now(),
            end: Rollout::of(end),
        });
    }

    /// Hands `line` to the log's thread. Never waits and never fails.
    fn append(&self, line: Line) {
        let record = Record {
            v: FORMAT_VERSION,
            line,
        };
        match serde_json::to_string(&record) {
            Ok(text) => {
                if self.send(Job::Append(text)).is_err() {
                    self.0.status.lost.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(error) => tracing::warn!("an action could not be logged: {error}"),
        }
    }

    fn send(&self, job: Job) -> Result<(), ()> {
        let jobs = self.0.jobs.get_or_init(|| {
            let (sender, jobs) = mpsc::channel();
            let (dir, status) = (self.0.dir.clone(), self.0.status.clone());
            std::thread::Builder::new()
                .name("flint-action-log".to_owned())
                .spawn(move || run(&dir, &jobs, &status))
                .inspect_err(|error| tracing::warn!("the action log did not start: {error}"))
                .ok()
                .map(|_| sender)
        });
        jobs.as_ref().ok_or(())?.send(job).map_err(|_| ())
    }

    /// Reads the log, everything appended before this call included. Works on any executor.
    pub(crate) fn read(
        &self,
    ) -> impl Future<Output = Result<ActionLogRead, String>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.send(Job::Read(reply));
        async move {
            let stopped = || "the action log is not running".to_owned();
            sent.map_err(|()| stopped())?;
            answer
                .await
                .map_err(|_| stopped())?
                .map_err(|error| format!("the action log could not be read: {error}"))
        }
    }

    /// For a quit, after which the process ends without waiting for writes or for this log's
    /// thread. At once, each write under way gets its entry, saying that its outcome is unknown;
    /// the write itself goes on untouched, and its end adds nothing. The future resolves when
    /// the thread has tried every entry so far; bound it, since the disk may be slow.
    pub(crate) fn quit(&self) -> impl Future<Output = ()> + Send + use<> {
        {
            let mut under_way = self.under_way();
            under_way.quitting = true;
            for write in std::mem::take(&mut under_way.writes) {
                self.append(write.at_quit());
            }
        }
        let (done, tried) = oneshot::channel();
        // Nothing to wait for if nothing was ever logged or read.
        if self.0.jobs.get().is_some() {
            let _ = self.send(Job::Flush(done));
        }
        async move {
            let _ = tried.await;
        }
    }

    pub(crate) fn is_own_file(&self, path: &Path) -> bool {
        is_log_file(&self.0.dir, path)
    }

    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.0.status.changed.subscribe()
    }
}

/// The log's thread: one job at a time, until every [`ActionLog`] is gone.
fn run(dir: &Path, jobs: &mpsc::Receiver<Job>, status: &Status) {
    let mut unsaved: Vec<String> = Vec::new();
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Append(line) => {
                if unsaved.len() == MAX_UNSAVED {
                    unsaved.remove(0);
                    status.lost.fetch_add(1, Ordering::Relaxed);
                }
                unsaved.push(line);
                match append(dir, &unsaved, MAX_FILE_BYTES) {
                    Ok(()) => unsaved.clear(),
                    Err(error) => tracing::warn!("the action log was not written: {error}"),
                }
                status.unsaved.store(unsaved.len(), Ordering::Relaxed);
                status.changed.send_modify(|n| *n += 1);
            }
            // Nobody waits for it any more.
            Job::Read(reply) if reply.is_closed() => {}
            Job::Read(reply) => {
                let read = read(dir).map(|read| ActionLogRead {
                    unsaved: status.unsaved.load(Ordering::Relaxed),
                    lost: status.lost.load(Ordering::Relaxed),
                    ..read
                });
                let _ = reply.send(read);
            }
            Job::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Appends `lines` to the log in `dir`, in one write, moving a file of `max_bytes` out of the
/// way first.
fn append(dir: &Path, lines: &[String], max_bytes: u64) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = dir.join(FILE);
    let old = dir.join(OLD_FILE);
    std::fs::create_dir_all(dir)?;
    // Another Flint may be appending, or moving the file away. Without the lock the lines are
    // still added whole, but the file stays.
    let lock = lock_file(&path)
        .inspect_err(|error| tracing::warn!("appending to the action log unlocked: {error}"))
        .ok();
    if lock.is_some()
        && std::fs::metadata(&path).is_ok_and(|file| file.len() >= max_bytes)
        && let Err(error) = std::fs::rename(&path, &old)
    {
        // It grows on: better than recording nothing more.
        tracing::warn!("the action log could not be moved away: {error}");
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        // So that something other than a regular file here cannot hang the open.
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }
    keep_private(&file);
    // Not through a link, nor waiting on anything but a file. Usually there is none.
    if let Ok(old) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&old)
        && old.metadata().is_ok_and(|old| old.is_file())
    {
        keep_private(&old);
    }
    let mut text = String::new();
    if !ends_a_line(&mut file)? {
        text.push('\n');
    }
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    file.write_all(text.as_bytes())?;
    file.sync_data()
}

/// Makes `file` its owner's alone: one restored or copied here keeps the mode it came with.
fn keep_private(file: &std::fs::File) {
    use std::os::unix::fs::PermissionsExt as _;
    let private = file.metadata().and_then(|now| {
        if now.permissions().mode() & 0o777 == 0o600 {
            return Ok(());
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    });
    if let Err(error) = private {
        tracing::warn!("the action log could not be made private: {error}");
    }
}

/// Whether `path` is one of the log's own files in `dir`, also through a link or in another
/// spelling, or the place of one not there now.
fn is_log_file(dir: &Path, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|file| (file.dev(), file.ino()))
    };
    let same = |a: &Path, b: &Path| id(a).is_some_and(|a| Some(a) == id(b));
    let in_dir = path.parent().is_some_and(|parent| same(parent, dir));
    [FILE, OLD_FILE].into_iter().any(|name| {
        let named = (path.file_name()).is_some_and(|n| n.eq_ignore_ascii_case(name));
        (in_dir && named) || same(path, &dir.join(name))
    })
}

fn not_a_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "it is not a regular file")
}

/// Whether `file` is empty or ends with a whole line: a crash or a full disk can cut one short.
fn ends_a_line(file: &mut std::fs::File) -> io::Result<bool> {
    if file.seek(SeekFrom::End(0))? == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}

/// The log in `dir`, newest entry first.
fn read(dir: &Path) -> io::Result<ActionLogRead> {
    // The current file first: one moved away in between is then read twice, never missed.
    let current = read_lines(&dir.join(FILE))?;
    let old = read_lines(&dir.join(OLD_FILE))
        .inspect_err(|error| tracing::warn!("the older action log was not read: {error}"));
    let older_unread = old.is_err();
    let old = old.unwrap_or_default();
    let mut entries: Vec<Entry> = Vec::new();
    let mut seen: HashSet<EntryId> = HashSet::new();
    let mut rollouts: HashMap<EntryId, Rollout> = HashMap::new();
    let mut unreadable = 0;
    for line in old
        .split(|b| *b == b'\n')
        .chain(current.split(|b| *b == b'\n'))
    {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Record>(line) {
            Ok(Record {
                v: FORMAT_VERSION,
                line,
            }) => match line {
                Line::Entry(entry) => {
                    if seen.insert(entry.id.clone()) {
                        entries.push(*entry);
                    }
                }
                Line::Rollout { entry, end, .. } => {
                    rollouts.insert(entry, end);
                }
            },
            _ => unreadable += 1,
        }
    }
    for entry in &mut entries {
        entry.rollout = rollouts.get(&entry.id).copied();
    }
    // Entries of one instant keep the order they were written in.
    entries.reverse();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.at));
    Ok(ActionLogRead {
        entries,
        unreadable,
        unsaved: 0,
        lost: 0,
        older_unread,
    })
}

/// The file's bytes, none if there is no file. Bounded, whatever is there: of a file past the
/// bound the end, which holds the newest lines. Its first line is then cut short.
fn read_lines(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match std::fs::metadata(path) {
        Ok(file) if !file.is_file() => return Err(not_a_file()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(bytes),
        Err(error) => return Err(error),
    }
    let mut file = match std::fs::File::open(path) {
        // Moved away since.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(bytes),
        file => file?,
    };
    // A file appended to without its lock, or that cannot be moved away, passes the limit.
    let bound = 2 * MAX_FILE_BYTES;
    let past = file.metadata()?.len().saturating_sub(bound);
    file.seek(SeekFrom::Start(past))?;
    file.take(bound).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `entries` as JSON lines, as an export writes them: one entry a line, its rollout joined.
pub fn export(entries: &[Entry]) -> Result<String, serde_json::Error> {
    let mut text = String::new();
    for entry in entries {
        text.push_str(&serde_json::to_string(entry)?);
        text.push('\n');
    }
    Ok(text)
}

#[cfg(test)]
#[path = "action_log_tests.rs"]
mod tests;
