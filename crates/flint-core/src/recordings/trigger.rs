//! Automatic recording on trouble (ADR-0018, #110): which workloads to start and stop recording,
//! from each pass of a cluster's problems.
//!
//! [`AutoRecorder`] decides and does nothing else: no clock, no I/O. The manager passes each
//! cluster's problems with the time now and carries out the [`Decision`]s it returns.
//!
//! - Only a cluster that opted in and is kept watching records ([`Eligibility::Recording`]). One
//!   that opted out, stopped being kept watching or needs confirming again ends every automatic
//!   recording of its own ([`Eligibility::Off`]). One paused or waiting for a sign-in holds:
//!   nothing starts or stops, and the time it holds counts for nothing toward the healthy wait.
//! - A CrashLoopBackOff, OOMKilled or failed Job starts a recording of its workload: the
//!   Deployment, StatefulSet, DaemonSet, ReplicaSet or Job that controls the pod, or the pod
//!   alone when it has no controller Flint can follow. A pod whose controller is not known yet
//!   waits for it, so a recording never follows a guessed owner. Each recording follows at most
//!   [`MAX_AUTO_PODS`] pods, those with a restarted container first, and also reads the logs
//!   of the instance that failed ([`Decision::Start`]'s culprits).
//! - At most [`MAX_AUTO_RECORDINGS`] run at once, so recordings started by hand keep room, and
//!   at most [`MAX_AUTO_JOBS`] of them are of failed Jobs. Other trouble starts first.
//! - A workload stays recorded until it has been healthy, in passes that could tell, for
//!   [`HEALTHY_FOR`]. Any problem of the workload counts against it, not only those that start
//!   recordings, and so does a pass that could not tell: a namespace where a problem's
//!   workload is not known yet, or a kind of pod problem not fully checked. Trouble coming back
//!   restarts the wait. Workloads short of replicas not fully checked (a kind the cluster does
//!   not let Flint read) leave health to the pods. Whatever the passes tell, an automatic
//!   recording stops after [`MAX_AUTO_FOR`].
//! - A failed Job can't run again but stays failed until it is deleted: its recording stops
//!   [`JOB_WINDOW`] after it was first seen failed, and the Job is not recorded again while it
//!   stays failed. A Job whose pods crash while it still retries records like any workload.
//!   One that failed longer than [`JOB_WINDOW`] ago starts nothing.
//! - A recording started on one connection definition ends when the cluster shows another one.
//! - A recording that ended some other way (stopped by hand, or its connection changed) is not
//!   started again until its workload has been healthy for the wait. One that could not start
//!   is tried again after [`RETRY_AFTER`].
//! - A workload that was recorded already, by hand, is left alone: stopping is not ours to do.
//! - What fails now and is not recorded because of a limit or a start that failed is told, with
//!   why ([`AutoRecorder::recordings`]): the evidence may be gone before anyone looks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use k8s_openapi::jiff::{self, Timestamp};

use crate::cluster::ClusterId;
use crate::problems::{Problem, ProblemKind, ProblemSubject};

use super::{RecordingId, RecordingTarget};

/// Most pods one automatic recording follows.
pub const MAX_AUTO_PODS: usize = 10;
/// How long a workload stays healthy before its automatic recording stops.
pub(crate) const HEALTHY_FOR: Duration = Duration::from_secs(30 * 60);
/// Most automatic recordings running, or starting, at once.
pub const MAX_AUTO_RECORDINGS: usize = 4;
/// Most of [`MAX_AUTO_RECORDINGS`] that may be of failed Jobs.
pub const MAX_AUTO_JOBS: usize = 2;
/// Longest an automatic recording runs, even when no pass can tell its workload healthy.
pub const MAX_AUTO_FOR: Duration = Duration::from_secs(4 * 60 * 60);
/// How long a failed Job is recorded: it runs no more, so what follows is only its pods'
/// leftovers.
pub(crate) const JOB_WINDOW: Duration = Duration::from_secs(30 * 60);
/// How far back an automatic recording reads logs that are still kept: what led up to the
/// trouble, a failed Job's last run included.
pub(crate) const BACKFILL: Duration = Duration::from_secs(15 * 60);
/// How long a start that failed waits before it is tried again.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// Why a workload that fails now is not recorded by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRecorded {
    /// [`MAX_AUTO_RECORDINGS`] were running.
    AllInUse,
    /// [`MAX_AUTO_JOBS`] of failed Jobs were running.
    JobsInUse,
    /// The start failed, for this reason. It is tried again later.
    StartFailed(String),
    /// It was recorded for [`MAX_AUTO_FOR`], the longest.
    LongestReached,
}

/// A workload that fails now on a cluster that records trouble, and is not recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrecorded {
    pub cluster: ClusterId,
    /// The whole connection definition it was found failing on.
    pub definition: u64,
    pub namespace: String,
    pub target: RecordingTarget,
    pub why: NotRecorded,
}

/// How automatic recording stands, over every cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoRecordings {
    /// Automatic recordings running or starting, of [`MAX_AUTO_RECORDINGS`].
    pub in_use: usize,
    /// What fails now and is not recorded, by cluster. A workload recorded by hand since may
    /// still be listed until the next pass.
    pub unrecorded: Vec<Unrecorded>,
}

/// What an automatic recording follows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Followed {
    /// A controller, by the kind name the log reader knows (`Deployment`, `Job`, ...).
    Workload { kind: String, name: String },
    /// A pod with no controller Flint can follow.
    Pod { name: String },
}

/// A container whose crash or OOM kill started a recording: the instance that failed has
/// usually restarted already, so its logs are read from the previous instance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Culprit {
    pub pod: String,
    /// The pod's uid when the problem had it: a pod replaced under the same name is not read.
    pub pod_uid: Option<String>,
    pub container: String,
}

/// A workload in trouble, in its namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Trouble {
    pub namespace: String,
    pub followed: Followed,
}

impl Trouble {
    fn is_job(&self) -> bool {
        matches!(&self.followed, Followed::Workload { kind, .. } if kind == "Job")
    }

    /// The recording target it is recorded as.
    pub(crate) fn target(&self) -> RecordingTarget {
        match &self.followed {
            Followed::Workload { kind, name } => RecordingTarget::Workload {
                kind: kind.clone(),
                name: name.clone(),
            },
            Followed::Pod { name } => RecordingTarget::Pod { name: name.clone() },
        }
    }
}

/// The workloads in trouble in one pass, and what the pass could not tell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Troubles {
    /// Workloads with a problem that starts a recording.
    pub troubled: BTreeSet<Trouble>,
    /// The containers that crashed or were killed out of memory, by workload.
    pub culprits: BTreeMap<Trouble, BTreeSet<Culprit>>,
    /// Jobs that failed for good, recently or not.
    pub failed_jobs: BTreeSet<Trouble>,
    /// Workloads with another problem, such as an image that can't be pulled: not healthy, but
    /// they start nothing.
    pub unhealthy: BTreeSet<Trouble>,
    /// Namespaces with a problem whose workload is not known yet: nothing there is healthy.
    pub unsure_namespaces: BTreeSet<String>,
    /// A kind of pod or workload problem was not fully checked: no pod or workload is healthy.
    pub unsure_pods: bool,
    /// Failed Jobs were not fully checked: no Job is healthy.
    pub unsure_jobs: bool,
}

impl Troubles {
    /// A pass with nothing in trouble and nothing unsure.
    #[cfg(test)]
    pub(crate) fn healthy() -> Self {
        Troubles::default()
    }

    fn sick(&self, trouble: &Trouble) -> bool {
        self.troubled.contains(trouble) || self.unhealthy.contains(trouble)
    }

    /// Whether this pass can tell `trouble` healthy when it is not listed.
    fn judges(&self, trouble: &Trouble) -> bool {
        !self.unsure_pods
            && !(trouble.is_job() && self.unsure_jobs)
            && !self.unsure_namespaces.contains(&trouble.namespace)
    }
}

/// Whether a problem kind starts a recording.
pub(crate) fn starts_recording(kind: ProblemKind) -> bool {
    matches!(
        kind,
        ProblemKind::CrashLoop | ProblemKind::OomKilled | ProblemKind::JobFailed
    )
}

/// Whether a problem kind is about a pod or workload, so its workload is not healthy.
fn about_workloads(kind: ProblemKind) -> bool {
    starts_recording(kind)
        || matches!(
            kind,
            ProblemKind::ImagePull | ProblemKind::PodPending | ProblemKind::WorkloadShort
        )
}

/// The workloads in trouble among `problems`, of a pass at `now` where `unchecked` kinds could
/// not be fully read.
///
/// A workload kind that can't be read (shortfalls not checked) leaves no workload unsure: under
/// RBAC that forbids a kind, it never will be, and health is then told by the pods.
pub(crate) fn troubles_of(
    problems: &[Problem],
    unchecked: &[ProblemKind],
    now: Timestamp,
) -> Troubles {
    let mut troubles = Troubles {
        unsure_pods: unchecked.iter().any(|kind| {
            about_workloads(*kind)
                && !matches!(kind, ProblemKind::JobFailed | ProblemKind::WorkloadShort)
        }),
        unsure_jobs: unchecked.contains(&ProblemKind::JobFailed),
        ..Troubles::default()
    };
    let window = jiff::SignedDuration::try_from(JOB_WINDOW).unwrap_or(jiff::SignedDuration::MAX);
    for problem in problems.iter().filter(|p| about_workloads(p.kind())) {
        match followed(problem) {
            Some(trouble) if problem.kind() == ProblemKind::JobFailed => {
                troubles.failed_jobs.insert(trouble.clone());
                // A Job that failed long ago, kept since, starts nothing.
                let old = problem
                    .since
                    .is_some_and(|since| now.duration_since(since) > window);
                if old {
                    troubles.unhealthy.insert(trouble);
                } else {
                    troubles.troubled.insert(trouble);
                }
            }
            Some(trouble) if starts_recording(problem.kind()) => {
                if let ProblemSubject::Container {
                    pod,
                    pod_uid,
                    container,
                    ..
                } = &problem.id.subject
                {
                    troubles
                        .culprits
                        .entry(trouble.clone())
                        .or_default()
                        .insert(Culprit {
                            pod: pod.clone(),
                            pod_uid: pod_uid.clone(),
                            container: container.clone(),
                        });
                }
                troubles.troubled.insert(trouble);
            }
            Some(trouble) => {
                troubles.unhealthy.insert(trouble);
            }
            None => {
                if let Some(namespace) = namespace_of(&problem.id.subject) {
                    troubles.unsure_namespaces.insert(namespace.to_owned());
                }
            }
        }
    }
    troubles
}

fn namespace_of(subject: &ProblemSubject) -> Option<&str> {
    match subject {
        ProblemSubject::Container { namespace, .. }
        | ProblemSubject::Pod { namespace, .. }
        | ProblemSubject::Job { namespace, .. }
        | ProblemSubject::Workload { namespace, .. } => Some(namespace),
        _ => None,
    }
}

/// The workload `problem` belongs to, if it can be told now.
fn followed(problem: &Problem) -> Option<Trouble> {
    let (namespace, pod) = match &problem.id.subject {
        ProblemSubject::Job {
            namespace, name, ..
        } => {
            return Some(Trouble {
                namespace: namespace.clone(),
                followed: Followed::Workload {
                    kind: "Job".to_owned(),
                    name: name.clone(),
                },
            });
        }
        ProblemSubject::Workload {
            kind,
            namespace,
            name,
            ..
        } => {
            let kind = match kind {
                crate::problems::WorkloadKind::Deployment => "Deployment",
                crate::problems::WorkloadKind::StatefulSet => "StatefulSet",
                crate::problems::WorkloadKind::DaemonSet => "DaemonSet",
            };
            return Some(Trouble {
                namespace: namespace.clone(),
                followed: Followed::Workload {
                    kind: kind.to_owned(),
                    name: name.clone(),
                },
            });
        }
        ProblemSubject::Container { namespace, pod, .. } => (namespace, pod),
        ProblemSubject::Pod {
            namespace, name, ..
        } => (namespace, name),
        _ => return None,
    };
    let pod_alone = || Trouble {
        namespace: namespace.clone(),
        followed: Followed::Pod { name: pod.clone() },
    };
    let Some(owner) = &problem.owner else {
        return Some(pod_alone());
    };
    if !problem.owner_known {
        return None;
    }
    let kind = match (owner.group.as_str(), owner.kind.as_str()) {
        ("apps", kind @ ("Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet"))
        | ("batch", kind @ "Job") => kind,
        // A controller the log reader can't follow: the pod is what can be recorded.
        _ => return Some(pod_alone()),
    };
    Some(Trouble {
        namespace: namespace.clone(),
        followed: Followed::Workload {
            kind: kind.to_owned(),
            name: owner.name.clone(),
        },
    })
}

/// Whether a cluster's trouble may be recorded now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eligibility {
    /// Not opted in, not kept watching, or its keep watching needs confirming: its automatic
    /// recordings end.
    Off,
    /// Kept watching, but paused or waiting for a sign-in: nothing starts or stops.
    Hold,
    /// Opted in and watched on the connection of `definition`.
    Recording { definition: u64 },
}

/// What the manager is to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Start recording `trouble`, then report with [`AutoRecorder::started`]. `culprits` are
    /// the containers whose failed instance's logs to read as well.
    Start {
        cluster: String,
        trouble: Trouble,
        token: u64,
        culprits: Vec<Culprit>,
    },
    /// Stop automatic recording `id`.
    Stop {
        cluster: String,
        trouble: Trouble,
        id: RecordingId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Asked to start; the answer is awaited for this start token.
    Starting(u64),
    /// Recording, started by this trigger at this time.
    Recording(RecordingId, Instant),
    /// Not recorded by this trigger: recorded by hand already, its recording ended some other
    /// way, or a failed Job's window is over. Nothing starts until the workload has been
    /// healthy for the wait.
    Left,
    /// The start failed at this time.
    Failed(Instant),
    /// It was recorded for [`MAX_AUTO_FOR`]. As [`State::Left`], nothing starts until it was
    /// healthy.
    LongestReached,
}

#[derive(Debug, Clone)]
struct Tracked {
    state: State,
    /// Since when every pass that could tell found it healthy.
    healthy_since: Option<Instant>,
    /// Since when it is a Job that failed for good.
    failed_since: Option<Instant>,
    /// Why the last start failed, in [`State::Failed`].
    start_error: Option<String>,
}

/// A workload the last pass found failing.
#[derive(Debug, Clone)]
struct Failing {
    /// The containers that failed, whose failed instances' logs a recording reads.
    culprits: Vec<Culprit>,
    /// Why this pass did not start a recording of it, when a limit kept it from it.
    no_room: Option<NotRecorded>,
}

#[derive(Debug, Default)]
struct ClusterState {
    definition: u64,
    tracked: BTreeMap<Trouble, Tracked>,
    /// What the last pass found failing; empty when it could not tell.
    failing: BTreeMap<Trouble, Failing>,
}

impl ClusterState {
    /// What fails now and is not recorded, with why.
    fn unrecorded(&self) -> impl Iterator<Item = (&Trouble, &Failing, NotRecorded)> {
        self.failing.iter().filter_map(|(trouble, failing)| {
            let why = match self.tracked.get(trouble) {
                None => failing.no_room.clone()?,
                Some(tracked) => match tracked.state {
                    State::Failed(_) => {
                        NotRecorded::StartFailed(tracked.start_error.clone().unwrap_or_default())
                    }
                    State::LongestReached => NotRecorded::LongestReached,
                    State::Starting(_) | State::Recording(..) | State::Left => return None,
                },
            };
            Some((trouble, failing, why))
        })
    }
}

/// Decides automatic recordings; see the [module docs](self).
#[derive(Debug, Default)]
pub(crate) struct AutoRecorder {
    clusters: HashMap<String, ClusterState>,
    next_token: u64,
}

impl AutoRecorder {
    /// Recordings this trigger runs or is starting, over every cluster.
    fn busy(&self) -> usize {
        self.clusters
            .values()
            .flat_map(|c| c.tracked.values())
            .filter(|t| matches!(t.state, State::Starting(_) | State::Recording(..)))
            .count()
    }

    /// Recordings of Jobs this trigger runs or is starting, over every cluster.
    fn busy_jobs(&self) -> usize {
        self.clusters
            .values()
            .flat_map(|c| c.tracked.iter())
            .filter(|(trouble, t)| {
                trouble.is_job() && matches!(t.state, State::Starting(_) | State::Recording(..))
            })
            .count()
    }

    /// Whether anything is tracked: with nothing tracked and no cluster opted in, no pass needs
    /// to run.
    pub(crate) fn is_idle(&self) -> bool {
        self.clusters.is_empty()
    }

    /// How automatic recording stands now.
    pub(crate) fn recordings(&self) -> AutoRecordings {
        let mut unrecorded: Vec<Unrecorded> = self
            .clusters
            .iter()
            .flat_map(|(cluster, state)| {
                state.unrecorded().map(|(trouble, _, why)| Unrecorded {
                    cluster: cluster.clone(),
                    definition: state.definition,
                    namespace: trouble.namespace.clone(),
                    target: trouble.target(),
                    why,
                })
            })
            .collect();
        // Stable: each cluster's stay in their own order.
        unrecorded.sort_by(|a, b| a.cluster.cmp(&b.cluster));
        AutoRecordings {
            in_use: self.busy(),
            unrecorded,
        }
    }

    /// The containers that failed of `target` on `cluster`, if it is still told as not recorded
    /// on that `definition`.
    pub(crate) fn culprits_of_unrecorded(
        &self,
        cluster: &str,
        definition: u64,
        namespace: &str,
        target: &RecordingTarget,
    ) -> Option<Vec<Culprit>> {
        self.clusters
            .get(cluster)
            .filter(|state| state.definition == definition)?
            .unrecorded()
            .find(|(trouble, ..)| trouble.namespace == namespace && trouble.target() == *target)
            .map(|(_, failing, _)| failing.culprits.clone())
    }

    /// The clusters with something tracked.
    pub(crate) fn clusters(&self) -> Vec<String> {
        self.clusters.keys().cloned().collect()
    }

    /// One pass of `cluster`. `troubles` is `None` when the pass can't be judged at all (no
    /// feed, or one that stopped or can't read the cluster). `running` tells whether a recording
    /// still runs.
    pub(crate) fn observe(
        &mut self,
        cluster: &str,
        eligibility: Eligibility,
        troubles: Option<&Troubles>,
        running: impl Fn(RecordingId) -> bool,
        now: Instant,
    ) -> Vec<Decision> {
        let definition = match eligibility {
            Eligibility::Off => return self.forget(cluster),
            Eligibility::Hold => {
                // Time held counts for nothing, as time not seen.
                if let Some(state) = self.clusters.get_mut(cluster) {
                    for tracked in state.tracked.values_mut() {
                        tracked.healthy_since = None;
                    }
                    state.failing.clear();
                }
                return Vec::new();
            }
            Eligibility::Recording { definition } => definition,
        };
        let mut decisions = match self.clusters.get(cluster) {
            Some(state) if state.definition != definition => self.forget(cluster),
            _ => Vec::new(),
        };
        let mut room = MAX_AUTO_RECORDINGS.saturating_sub(self.busy());
        let mut job_room = MAX_AUTO_JOBS.saturating_sub(self.busy_jobs());
        let state = self
            .clusters
            .entry(cluster.to_owned())
            .or_insert_with(|| ClusterState {
                definition,
                ..ClusterState::default()
            });
        state.failing.clear();
        for (trouble, tracked) in &mut state.tracked {
            let State::Recording(id, since) = tracked.state else {
                continue;
            };
            if !running(id) {
                tracked.state = State::Left;
            } else if now.duration_since(since) >= MAX_AUTO_FOR {
                tracked.state = State::LongestReached;
                decisions.push(Decision::Stop {
                    cluster: cluster.to_owned(),
                    trouble: trouble.clone(),
                    id,
                });
            }
        }
        let Some(troubles) = troubles else {
            // Time not seen counts for nothing.
            for tracked in state.tracked.values_mut() {
                tracked.healthy_since = None;
            }
            return decisions;
        };
        for (trouble, tracked) in &mut state.tracked {
            if !troubles.failed_jobs.contains(trouble) {
                // Not failed for good, or not seen so now: a Job still retrying records on.
                tracked.failed_since = None;
                continue;
            }
            let failed = *tracked.failed_since.get_or_insert(now);
            if let State::Recording(id, _) = tracked.state
                && now.duration_since(failed) >= JOB_WINDOW
            {
                tracked.state = State::Left;
                decisions.push(Decision::Stop {
                    cluster: cluster.to_owned(),
                    trouble: trouble.clone(),
                    id,
                });
            }
        }
        // Crashes and OOM kills first: a failed Job has stopped, and many may be kept.
        let (jobs, others): (Vec<&Trouble>, Vec<&Trouble>) =
            troubles.troubled.iter().partition(|t| t.is_job());
        for trouble in others.into_iter().chain(jobs) {
            let culprits = troubles.culprits.get(trouble).into_iter().flatten();
            let culprits: Vec<Culprit> = culprits.take(MAX_AUTO_PODS).cloned().collect();
            let no_room = if room == 0 {
                Some(NotRecorded::AllInUse)
            } else if trouble.is_job() && job_room == 0 {
                Some(NotRecorded::JobsInUse)
            } else {
                None
            };
            state.failing.insert(
                trouble.clone(),
                Failing {
                    culprits: culprits.clone(),
                    no_room: no_room.clone(),
                },
            );
            let tracked = state.tracked.get_mut(trouble);
            let start = match tracked {
                Some(tracked) => {
                    tracked.healthy_since = None;
                    matches!(tracked.state, State::Failed(at) if now.duration_since(at) >= RETRY_AFTER)
                }
                None => true,
            };
            if !start || no_room.is_some() {
                continue;
            }
            room -= 1;
            if trouble.is_job() {
                job_room -= 1;
            }
            let failed_since = troubles.failed_jobs.contains(trouble).then_some(now);
            self.next_token = self.next_token.wrapping_add(1);
            let token = self.next_token;
            state.tracked.insert(
                trouble.clone(),
                Tracked {
                    state: State::Starting(token),
                    healthy_since: None,
                    failed_since,
                    start_error: None,
                },
            );
            decisions.push(Decision::Start {
                cluster: cluster.to_owned(),
                trouble: trouble.clone(),
                token,
                culprits,
            });
        }
        let mut done = Vec::new();
        for (trouble, tracked) in &mut state.tracked {
            if troubles.sick(trouble) || !troubles.judges(trouble) {
                tracked.healthy_since = None;
                continue;
            }
            let since = *tracked.healthy_since.get_or_insert(now);
            // A start still awaited is judged once it answers.
            if !matches!(tracked.state, State::Starting(_))
                && now.duration_since(since) >= HEALTHY_FOR
            {
                done.push(trouble.clone());
            }
        }
        for trouble in done {
            if let Some(Tracked {
                state: State::Recording(id, _),
                ..
            }) = state.tracked.remove(&trouble)
            {
                decisions.push(Decision::Stop {
                    cluster: cluster.to_owned(),
                    trouble,
                    id,
                });
            }
        }
        if state.tracked.is_empty() && state.failing.is_empty() {
            self.clusters.remove(cluster);
        }
        decisions
    }

    /// The answer to a [`Decision::Start`]: the recording and whether this start made it, or
    /// why it failed. A recording that ran already is not this trigger's to stop.
    pub(crate) fn started(
        &mut self,
        cluster: &str,
        trouble: &Trouble,
        token: u64,
        result: Result<(RecordingId, bool), String>,
        now: Instant,
    ) {
        let Some(tracked) = self
            .clusters
            .get_mut(cluster)
            .and_then(|state| state.tracked.get_mut(trouble))
            .filter(|tracked| tracked.state == State::Starting(token))
        else {
            return;
        };
        tracked.state = match result {
            Ok((id, true)) => State::Recording(id, now),
            Ok((_, false)) => State::Left,
            Err(why) => {
                tracked.start_error = Some(why);
                State::Failed(now)
            }
        };
    }

    /// Whether `id` is an automatic recording this trigger runs on `cluster`.
    pub(crate) fn owns(&self, cluster: &str, id: RecordingId) -> bool {
        self.clusters.get(cluster).is_some_and(|state| {
            state
                .tracked
                .values()
                .any(|t| matches!(t.state, State::Recording(running, _) if running == id))
        })
    }

    /// Ends what `cluster` records automatically, and forgets it.
    fn forget(&mut self, cluster: &str) -> Vec<Decision> {
        let Some(state) = self.clusters.remove(cluster) else {
            return Vec::new();
        };
        state
            .tracked
            .into_iter()
            .filter_map(|(trouble, tracked)| match tracked.state {
                State::Recording(id, _) => Some(Decision::Stop {
                    cluster: cluster.to_owned(),
                    trouble,
                    id,
                }),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::problems::{ProblemId, ProblemOwner};

    const ON: Eligibility = Eligibility::Recording { definition: 1 };

    fn crash_loop(namespace: &str, pod: &str, owner: Option<(&str, &str, &str)>) -> Problem {
        Problem {
            id: ProblemId {
                cluster: Arc::from("prod"),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Container {
                    namespace: namespace.into(),
                    pod: pod.into(),
                    pod_uid: None,
                    container: "app".into(),
                },
            },
            owner: owner.map(|(group, kind, name)| ProblemOwner {
                group: group.into(),
                kind: kind.into(),
                name: name.into(),
            }),
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: None,
            detail: None,
        }
    }

    fn deployment(name: &str) -> Trouble {
        Trouble {
            namespace: "shop".into(),
            followed: Followed::Workload {
                kind: "Deployment".into(),
                name: name.into(),
            },
        }
    }

    fn troubles(names: &[&str]) -> Troubles {
        Troubles {
            troubled: names.iter().map(|n| deployment(n)).collect(),
            ..Troubles::healthy()
        }
    }

    fn all_running(_: RecordingId) -> bool {
        true
    }

    fn start(cluster: &str, trouble: Trouble, token: u64) -> Decision {
        Decision::Start {
            cluster: cluster.into(),
            trouble,
            token,
            culprits: Vec::new(),
        }
    }

    fn token_for(decisions: &[Decision], trouble: &Trouble) -> u64 {
        decisions
            .iter()
            .find_map(|d| match d {
                Decision::Start {
                    trouble: t, token, ..
                } if t == trouble => Some(*token),
                _ => None,
            })
            .expect("expected Decision::Start for trouble")
    }

    fn job(name: &str) -> Trouble {
        Trouble {
            namespace: "shop".into(),
            followed: Followed::Workload {
                kind: "Job".into(),
                name: name.into(),
            },
        }
    }

    fn failed_jobs(names: &[&str]) -> Troubles {
        let jobs: BTreeSet<Trouble> = names.iter().map(|n| job(n)).collect();
        Troubles {
            troubled: jobs.clone(),
            failed_jobs: jobs,
            ..Troubles::healthy()
        }
    }

    fn stop(trouble: Trouble, id: i64) -> Decision {
        Decision::Stop {
            cluster: "prod".into(),
            trouble,
            id: RecordingId(id),
        }
    }

    fn job_failed(name: &str, since: Timestamp) -> Problem {
        Problem {
            id: ProblemId {
                cluster: Arc::from("prod"),
                kind: ProblemKind::JobFailed,
                subject: ProblemSubject::Job {
                    namespace: "shop".into(),
                    name: name.into(),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: Some(since),
            detail: None,
        }
    }

    // covers UP-111
    #[test]
    fn trouble_starts_a_recording_of_its_workload() {
        let problems = [
            crash_loop("shop", "api-7d-x", Some(("apps", "Deployment", "api"))),
            crash_loop("shop", "api-7d-y", Some(("apps", "Deployment", "api"))),
            crash_loop("shop", "lone", None),
            crash_loop(
                "shop",
                "db-0",
                Some(("postgresql.cnpg.io", "Cluster", "db")),
            ),
        ];
        let found = troubles_of(&problems, &[], Timestamp::now());
        assert!(found.judges(&deployment("web")));
        let pod = |name: &str| Trouble {
            namespace: "shop".into(),
            followed: Followed::Pod { name: name.into() },
        };
        assert_eq!(
            found.troubled,
            BTreeSet::from([deployment("api"), pod("lone"), pod("db-0")])
        );

        let mut auto = AutoRecorder::default();
        let now = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&found), all_running, now);
        assert_eq!(decisions.len(), 3);
        let culprit = |pod: &str| Culprit {
            pod: pod.into(),
            pod_uid: None,
            container: "app".into(),
        };
        assert!(decisions.iter().any(|d| matches!(
            d,
            Decision::Start {
                cluster,
                trouble,
                culprits,
                ..
            } if cluster == "prod"
                && *trouble == deployment("api")
                && *culprits == vec![culprit("api-7d-x"), culprit("api-7d-y")]
        )));
        // A pass with the same trouble asks for nothing more.
        assert!(
            auto.observe("prod", ON, Some(&found), all_running, now)
                .is_empty()
        );
    }

    #[test]
    fn an_owner_not_known_yet_waits_and_other_kinds_never_record() {
        let mut unknown = crash_loop("shop", "api-7d-x", Some(("apps", "ReplicaSet", "api-7d")));
        unknown.owner_known = false;
        let found = troubles_of(&[unknown], &[], Timestamp::now());
        assert!(found.troubled.is_empty());
        // What it belongs to may be healthy or not, but only in its namespace.
        assert!(!found.judges(&deployment("api")));
        let elsewhere = Trouble {
            namespace: "other".into(),
            ..deployment("api")
        };
        assert!(found.judges(&elsewhere));

        // Another problem starts nothing, but its workload is not healthy.
        let mut pull = crash_loop("shop", "web-1", Some(("apps", "Deployment", "web")));
        pull.id.kind = ProblemKind::ImagePull;
        let pulling = troubles_of(&[pull], &[], Timestamp::now());
        assert!(pulling.troubled.is_empty());
        assert!(pulling.sick(&deployment("web")));

        let job = Trouble {
            namespace: "shop".into(),
            followed: Followed::Workload {
                kind: "Job".into(),
                name: "nightly".into(),
            },
        };
        let no_jobs = troubles_of(&[], &[ProblemKind::JobFailed], Timestamp::now());
        assert!(!no_jobs.judges(&job) && no_jobs.judges(&deployment("api")));
        let no_pods = troubles_of(&[], &[ProblemKind::ImagePull], Timestamp::now());
        assert!(!no_pods.judges(&deployment("api")));
        assert!(troubles_of(&[], &[ProblemKind::NodeNotReady], Timestamp::now()).judges(&job));
    }

    // covers UP-111: off by default, so a cluster that did not opt in never records.
    #[test]
    fn nothing_records_while_off_or_held() {
        let mut auto = AutoRecorder::default();
        let now = Instant::now();
        let found = troubles(&["api"]);
        for eligibility in [Eligibility::Off, Eligibility::Hold] {
            assert!(
                auto.observe("prod", eligibility, Some(&found), all_running, now)
                    .is_empty()
            );
        }
        assert!(auto.is_idle());
    }

    #[test]
    fn at_most_a_few_record_at_once() {
        let mut auto = AutoRecorder::default();
        let now = Instant::now();
        let names: Vec<String> = (0..MAX_AUTO_RECORDINGS + 2)
            .map(|n| format!("w{n}"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let found = troubles(&names);
        let first = auto.observe("prod", ON, Some(&found), all_running, now);
        assert_eq!(first.len(), MAX_AUTO_RECORDINGS);
        // Another cluster shares the cap.
        let other = auto.observe("dev", ON, Some(&troubles(&["x"])), all_running, now);
        assert!(other.is_empty());
        // One that fails to start frees its place once it answers.
        let Decision::Start { trouble, token, .. } = &first[0] else {
            panic!("a start");
        };
        auto.started("prod", trouble, *token, Err("full".into()), now);
        let next = auto.observe("prod", ON, Some(&found), all_running, now);
        assert_eq!(next.len(), 1);
        // The failed one is tried again later, if there is room.
        let later = now + RETRY_AFTER;
        assert!(
            auto.observe("prod", ON, Some(&found), all_running, later)
                .is_empty()
        );
    }

    // covers UP-111
    #[test]
    fn it_stops_after_the_workload_is_healthy_for_the_wait() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&troubles(&["api"])), all_running, t0);
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(7), true)),
            t0,
        );
        assert!(auto.owns("prod", RecordingId(7)));

        let healthy = troubles(&[]);
        let t1 = t0 + Duration::from_secs(60);
        assert!(
            auto.observe("prod", ON, Some(&healthy), all_running, t1)
                .is_empty()
        );
        // Trouble coming back restarts the wait.
        let t2 = t1 + HEALTHY_FOR - Duration::from_secs(1);
        auto.observe("prod", ON, Some(&troubles(&["api"])), all_running, t2);
        let t3 = t2 + Duration::from_secs(1);
        auto.observe("prod", ON, Some(&healthy), all_running, t3);
        // A pass that can't tell, or none at all, restarts the wait: time not seen counts for
        // nothing.
        let unsure = Troubles {
            unsure_pods: true,
            ..Troubles::healthy()
        };
        let t4 = t3 + HEALTHY_FOR;
        assert!(
            auto.observe("prod", ON, Some(&unsure), all_running, t4)
                .is_empty()
        );
        assert!(
            auto.observe("prod", ON, Some(&healthy), all_running, t4)
                .is_empty()
        );
        let t5 = t4 + HEALTHY_FOR - Duration::from_secs(1);
        assert!(auto.observe("prod", ON, None, all_running, t5).is_empty());
        assert!(
            auto.observe("prod", ON, Some(&healthy), all_running, t5)
                .is_empty()
        );
        // Another problem of the workload keeps it recorded too.
        let pulling = Troubles {
            unhealthy: BTreeSet::from([deployment("api")]),
            ..Troubles::healthy()
        };
        assert!(
            auto.observe("prod", ON, Some(&pulling), all_running, t5)
                .is_empty()
        );
        auto.observe("prod", ON, Some(&healthy), all_running, t5);
        let t6 = t5 + HEALTHY_FOR;
        assert_eq!(
            auto.observe("prod", ON, Some(&healthy), all_running, t6),
            [Decision::Stop {
                cluster: "prod".into(),
                trouble: deployment("api"),
                id: RecordingId(7),
            }]
        );
        assert!(auto.is_idle());
    }

    #[test]
    fn a_recording_ended_otherwise_or_made_by_hand_is_left_alone() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let found = troubles(&["api", "web"]);
        let decisions = auto.observe("prod", ON, Some(&found), all_running, t0);
        // Recorded by hand already: never stopped here.
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(1), false)),
            t0,
        );
        auto.started(
            "prod",
            &deployment("web"),
            token_for(&decisions, &deployment("web")),
            Ok((RecordingId(2), true)),
            t0,
        );
        // Stopped by hand while the trouble goes on: not started again.
        let stopped = |id: RecordingId| id != RecordingId(2);
        assert!(
            auto.observe("prod", ON, Some(&found), stopped, t0)
                .is_empty()
        );
        let later = t0 + HEALTHY_FOR;
        assert!(
            auto.observe("prod", ON, Some(&troubles(&[])), stopped, t0)
                .is_empty()
        );
        assert!(
            auto.observe("prod", ON, Some(&troubles(&[])), stopped, later)
                .is_empty()
        );
        // Healthy for the wait, a new episode records again.
        assert_eq!(
            auto.observe("prod", ON, Some(&troubles(&["web"])), stopped, later),
            [start("prod", deployment("web"), 3)]
        );
    }

    // covers UP-111: a changed connection definition, or turning it off, ends the recordings.
    #[test]
    fn a_changed_definition_or_turning_off_stops_them() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let found = troubles(&["api"]);
        let decisions = auto.observe("prod", ON, Some(&found), all_running, t0);
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(3), true)),
            t0,
        );
        let stop = Decision::Stop {
            cluster: "prod".into(),
            trouble: deployment("api"),
            id: RecordingId(3),
        };
        // Held (paused, signing in): it goes on.
        assert!(
            auto.observe("prod", Eligibility::Hold, Some(&found), all_running, t0)
                .is_empty()
        );
        let changed = Eligibility::Recording { definition: 2 };
        let decisions = auto.observe("prod", changed, Some(&found), all_running, t0);
        assert_eq!(
            decisions,
            [stop.clone(), start("prod", deployment("api"), 2)]
        );
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(4), true)),
            t0,
        );
        assert_eq!(
            auto.observe("prod", Eligibility::Off, Some(&found), all_running, t0),
            [Decision::Stop {
                cluster: "prod".into(),
                trouble: deployment("api"),
                id: RecordingId(4),
            }]
        );
        assert!(auto.is_idle());
    }

    // A failed Job stays failed: its recording ends after the window and does not start again
    // while the Job is listed failed, so retained Jobs never hold every slot.
    #[test]
    fn a_failed_jobs_recording_ends_after_its_window() {
        let failed = failed_jobs(&["nightly"]);
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&failed), all_running, t0);
        auto.started(
            "prod",
            &job("nightly"),
            token_for(&decisions, &job("nightly")),
            Ok((RecordingId(9), true)),
            t0,
        );
        let t1 = t0 + JOB_WINDOW;
        assert_eq!(
            auto.observe("prod", ON, Some(&failed), all_running, t1),
            [stop(job("nightly"), 9)]
        );
        assert_eq!(auto.busy(), 0, "its slot is free again");
        let t2 = t1 + HEALTHY_FOR;
        assert!(
            auto.observe("prod", ON, Some(&failed), all_running, t2)
                .is_empty()
        );
    }

    // A Job whose pods crash while it still retries is not cut off by the failed-Job window;
    // the window starts once it fails for good.
    #[test]
    fn a_retrying_jobs_recording_outlasts_the_failed_job_window() {
        let retrying = Troubles {
            troubled: BTreeSet::from([job("import")]),
            ..Troubles::healthy()
        };
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&retrying), all_running, t0);
        auto.started(
            "prod",
            &job("import"),
            token_for(&decisions, &job("import")),
            Ok((RecordingId(5), true)),
            t0,
        );
        let t1 = t0 + JOB_WINDOW * 2;
        assert!(
            auto.observe("prod", ON, Some(&retrying), all_running, t1)
                .is_empty()
        );
        let failed = failed_jobs(&["import"]);
        assert!(
            auto.observe("prod", ON, Some(&failed), all_running, t1)
                .is_empty()
        );
        assert_eq!(
            auto.observe("prod", ON, Some(&failed), all_running, t1 + JOB_WINDOW),
            [stop(job("import"), 5)]
        );
    }

    // Retained failed Jobs never take every slot, a Job that failed long ago starts nothing, and
    // a crash starts before failed Jobs.
    #[test]
    fn old_and_many_failed_jobs_leave_room_for_crashes() {
        let now = Timestamp::now();
        let old = now - jiff::SignedDuration::from_secs(2 * 60 * 60);
        let found = troubles_of(&[job_failed("old", old), job_failed("new", now)], &[], now);
        assert_eq!(found.troubled, BTreeSet::from([job("new")]));
        assert!(found.sick(&job("old")) && found.failed_jobs.contains(&job("old")));

        let mut many = failed_jobs(&["a", "b", "c", "d", "e"]);
        many.troubled.insert(deployment("api"));
        let mut auto = AutoRecorder::default();
        let decisions = auto.observe("prod", ON, Some(&many), all_running, Instant::now());
        assert_eq!(decisions.len(), 1 + MAX_AUTO_JOBS);
        assert_eq!(decisions[0], start("prod", deployment("api"), 1));
        assert_eq!(auto.busy(), 1 + MAX_AUTO_JOBS, "a slot stays free");
    }

    // A pause or a wait for a sign-in counts for nothing toward the healthy wait.
    #[test]
    fn time_held_does_not_count_as_healthy() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&troubles(&["api"])), all_running, t0);
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(7), true)),
            t0,
        );
        let healthy = troubles(&[]);
        let t1 = t0 + Duration::from_secs(60);
        auto.observe("prod", ON, Some(&healthy), all_running, t1);
        let t2 = t1 + HEALTHY_FOR;
        assert!(
            auto.observe("prod", Eligibility::Hold, Some(&healthy), all_running, t2)
                .is_empty()
        );
        // Resumed: the wait starts over.
        let t3 = t2 + Duration::from_secs(1);
        assert!(
            auto.observe("prod", ON, Some(&healthy), all_running, t3)
                .is_empty()
        );
        assert_eq!(
            auto.observe("prod", ON, Some(&healthy), all_running, t3 + HEALTHY_FOR),
            [stop(deployment("api"), 7)]
        );
    }

    // A workload kind the cluster does not let Flint read leaves health to the pods, and no
    // automatic recording runs past its longest time, even when no pass can tell.
    #[test]
    fn partial_reads_never_keep_a_recording_open_for_good() {
        let short_unchecked = troubles_of(&[], &[ProblemKind::WorkloadShort], Timestamp::now());
        assert!(short_unchecked.judges(&deployment("api")));

        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let decisions = auto.observe("prod", ON, Some(&troubles(&["api"])), all_running, t0);
        auto.started(
            "prod",
            &deployment("api"),
            token_for(&decisions, &deployment("api")),
            Ok((RecordingId(8), true)),
            t0,
        );
        let unsure = Troubles {
            unsure_pods: true,
            ..Troubles::healthy()
        };
        let before = t0 + MAX_AUTO_FOR - Duration::from_secs(1);
        assert!(
            auto.observe("prod", ON, Some(&unsure), all_running, before)
                .is_empty()
        );
        assert_eq!(
            auto.observe("prod", ON, Some(&unsure), all_running, t0 + MAX_AUTO_FOR),
            [stop(deployment("api"), 8)]
        );
        assert_eq!(auto.busy(), 0);
    }

    fn unrecorded(auto: &AutoRecorder) -> Vec<(String, RecordingTarget, NotRecorded)> {
        let told = auto.recordings().unrecorded;
        told.into_iter()
            .map(|u| (u.cluster.to_string(), u.target, u.why))
            .collect()
    }

    // covers UP-111: a failing workload past the limit is told as not recorded, on whichever
    // cluster it is, until it is recorded or no longer seen failing.
    #[test]
    fn a_workload_past_the_limit_is_told_as_not_recorded() {
        let mut auto = AutoRecorder::default();
        let now = Instant::now();
        let four = troubles(&["a", "b", "c", "d"]);
        let started = auto.observe("prod", ON, Some(&four), all_running, now);
        assert_eq!(started.len(), MAX_AUTO_RECORDINGS);
        assert!(unrecorded(&auto).is_empty());

        let fifth = Troubles {
            culprits: BTreeMap::from([(
                deployment("e"),
                BTreeSet::from([Culprit {
                    pod: "e-1".into(),
                    pod_uid: None,
                    container: "app".into(),
                }]),
            )]),
            ..troubles(&["e"])
        };
        auto.observe("dev", ON, Some(&fifth), all_running, now);
        assert_eq!(auto.recordings().in_use, MAX_AUTO_RECORDINGS);
        let e = deployment("e").target();
        let told = [("dev".to_owned(), e.clone(), NotRecorded::AllInUse)];
        assert_eq!(unrecorded(&auto), told);
        let culprits = auto.culprits_of_unrecorded("dev", 1, "shop", &e);
        assert_eq!(culprits.map(|c| c.len()), Some(1));
        assert_eq!(
            auto.culprits_of_unrecorded("dev", 2, "shop", &e),
            None,
            "found on another definition"
        );

        // A pass that can't tell, or a pause, says nothing of it.
        auto.observe("dev", ON, None, all_running, now);
        assert!(unrecorded(&auto).is_empty());
        auto.observe("dev", ON, Some(&fifth), all_running, now);
        auto.observe("dev", Eligibility::Hold, None, all_running, now);
        assert!(unrecorded(&auto).is_empty());
        // A place that frees up records it.
        auto.observe("prod", Eligibility::Off, None, all_running, now);
        let next = auto.observe("dev", ON, Some(&fifth), all_running, now);
        assert_eq!(next.len(), 1);
        assert!(unrecorded(&auto).is_empty());
        auto.observe("dev", Eligibility::Off, None, all_running, now);
        assert!(auto.is_idle());
    }

    #[test]
    fn a_failed_job_past_its_own_limit_says_so() {
        let mut auto = AutoRecorder::default();
        let jobs = failed_jobs(&["a", "b", "c"]);
        auto.observe("prod", ON, Some(&jobs), all_running, Instant::now());
        let told = [("prod".to_owned(), job("c").target(), NotRecorded::JobsInUse)];
        assert_eq!(unrecorded(&auto), told);
    }

    // A start that failed is told with why while the workload fails, and one recorded for the
    // longest time is told as no longer recorded. One stopped by hand is not: that was asked for.
    #[test]
    fn a_failed_start_and_the_longest_recording_are_told() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let found = troubles(&["api", "web"]);
        let first = auto.observe("prod", ON, Some(&found), all_running, t0);
        let (api, web) = (deployment("api"), deployment("web"));
        let refused = Err("no room on the disk".to_owned());
        auto.started("prod", &api, token_for(&first, &api), refused, t0);
        let recording = Ok((RecordingId(2), true));
        auto.started("prod", &web, token_for(&first, &web), recording, t0);
        let why = NotRecorded::StartFailed("no room on the disk".into());
        assert_eq!(unrecorded(&auto), [("prod".to_owned(), api.target(), why)]);
        // Healthy for now: nothing to record.
        auto.observe("prod", ON, Some(&troubles(&["web"])), all_running, t0);
        assert!(unrecorded(&auto).is_empty());

        let later = t0 + MAX_AUTO_FOR;
        let only_web = troubles(&["web"]);
        let stops = auto.observe("prod", ON, Some(&only_web), all_running, later);
        assert_eq!(stops, [stop(web.clone(), 2)]);
        let longest = NotRecorded::LongestReached;
        assert_eq!(
            unrecorded(&auto),
            [("prod".to_owned(), web.target(), longest)]
        );
        assert!(
            auto.observe("prod", ON, Some(&only_web), all_running, later)
                .is_empty(),
            "not started again"
        );

        let mut auto = AutoRecorder::default();
        let first = auto.observe("prod", ON, Some(&only_web), all_running, t0);
        let recording = Ok((RecordingId(3), true));
        auto.started("prod", &web, token_for(&first, &web), recording, t0);
        auto.observe("prod", ON, Some(&only_web), |_| false, t0);
        assert!(unrecorded(&auto).is_empty(), "stopped by hand");
    }

    #[test]
    fn stale_start_completion_cannot_hijack_a_newer_start() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let found = troubles(&["api"]);
        let first = auto.observe("prod", ON, Some(&found), all_running, t0);
        let first_token = token_for(&first, &deployment("api"));

        // Definition changes while Start #1 is still in flight -> forgets cluster and emits Start #2.
        let second = auto.observe(
            "prod",
            Eligibility::Recording { definition: 2 },
            Some(&found),
            all_running,
            t0,
        );
        let second_token = token_for(&second, &deployment("api"));
        assert_ne!(first_token, second_token);

        // Stale Start #1 answers first: must be ignored.
        auto.started(
            "prod",
            &deployment("api"),
            first_token,
            Ok((RecordingId(10), true)),
            t0,
        );
        assert!(!auto.owns("prod", RecordingId(10)));

        // Current Start #2 then answers: must be accepted and owned.
        auto.started(
            "prod",
            &deployment("api"),
            second_token,
            Ok((RecordingId(11), true)),
            t0,
        );
        assert!(auto.owns("prod", RecordingId(11)));
    }
}
