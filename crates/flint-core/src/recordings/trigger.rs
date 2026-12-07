//! Automatic recording on trouble (ADR-0018, #110): which workloads to start and stop recording,
//! from each pass of a cluster's problems.
//!
//! [`AutoRecorder`] decides and does nothing else: no clock, no I/O. The manager passes each
//! cluster's problems with the time now and carries out the [`Decision`]s it returns.
//!
//! - Only a cluster that opted in and is kept watching records ([`Eligibility::Recording`]). One
//!   that opted out, stopped being kept watching or needs confirming again ends every automatic
//!   recording of its own ([`Eligibility::Off`]). One paused or waiting for a sign-in holds:
//!   nothing starts, and no workload counts as healthy.
//! - A CrashLoopBackOff, OOMKilled or failed Job starts a recording of its workload: the
//!   Deployment, StatefulSet, DaemonSet, ReplicaSet or Job that controls the pod, or the pod
//!   alone when it has no controller Flint can follow. A pod whose controller is not known yet
//!   waits for it, so a recording never follows a guessed owner. Each recording follows at most
//!   [`MAX_AUTO_PODS`] pods.
//! - At most [`MAX_AUTO_RECORDINGS`] run at once, so recordings started by hand keep room.
//! - A workload stays recorded until it has been healthy, in passes that could tell, for
//!   [`HEALTHY_FOR`]. Trouble coming back restarts the wait.
//! - A recording started on one connection definition ends when the cluster shows another one.
//! - A recording that ended some other way (stopped by hand, or its connection changed) is not
//!   started again until its workload has been healthy for the wait. One that could not start
//!   is tried again after [`RETRY_AFTER`].
//! - A workload that was recorded already, by hand, is left alone: stopping is not ours to do.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::problems::{Problem, ProblemKind, ProblemSubject};

use super::{RecordingId, RecordingTarget};

/// Most pods one automatic recording follows.
pub(crate) const MAX_AUTO_PODS: usize = 10;
/// How long a workload stays healthy before its automatic recording stops.
pub(crate) const HEALTHY_FOR: Duration = Duration::from_secs(30 * 60);
/// Most automatic recordings running, or starting, at once.
pub(crate) const MAX_AUTO_RECORDINGS: usize = 4;
/// How long a start that failed waits before it is tried again.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// What an automatic recording follows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Followed {
    /// A controller, by the kind name the log reader knows (`Deployment`, `Job`, ...).
    Workload { kind: String, name: String },
    /// A pod with no controller Flint can follow.
    Pod { name: String },
}

/// A workload in trouble, in its namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Trouble {
    pub namespace: String,
    pub followed: Followed,
}

impl Trouble {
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

/// The workloads in trouble in one pass, and whether the pass could tell every other workload
/// healthy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Troubles {
    pub troubled: BTreeSet<Trouble>,
    /// False when a problem of a kind that starts recordings has an owner not known yet, or when
    /// one of those kinds was not fully checked: what is not listed may still be in trouble.
    pub complete: bool,
}

/// Whether a problem kind starts a recording.
pub(crate) fn starts_recording(kind: ProblemKind) -> bool {
    matches!(
        kind,
        ProblemKind::CrashLoop | ProblemKind::OomKilled | ProblemKind::JobFailed
    )
}

/// The workloads in trouble among `problems`, of a pass where `unchecked` kinds could not be
/// fully read.
pub(crate) fn troubles_of(problems: &[Problem], unchecked: &[ProblemKind]) -> Troubles {
    let mut troubles = Troubles {
        troubled: BTreeSet::new(),
        complete: !unchecked.iter().any(|kind| starts_recording(*kind)),
    };
    for problem in problems.iter().filter(|p| starts_recording(p.kind())) {
        match followed(problem) {
            Some(trouble) => {
                troubles.troubled.insert(trouble);
            }
            None => troubles.complete = false,
        }
    }
    troubles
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
    /// Start recording `trouble`, then report with [`AutoRecorder::started`].
    Start { cluster: String, trouble: Trouble },
    /// Stop automatic recording `id`.
    Stop {
        cluster: String,
        trouble: Trouble,
        id: RecordingId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Asked to start; the answer is awaited.
    Starting,
    /// Recording, started by this trigger.
    Recording(RecordingId),
    /// Not recorded by this trigger: recorded by hand already, or its recording ended some other
    /// way. Nothing starts until the workload has been healthy for the wait.
    Left,
    /// The start failed at this time.
    Failed(Instant),
}

#[derive(Debug, Clone)]
struct Tracked {
    state: State,
    /// Since when every pass that could tell found it healthy.
    healthy_since: Option<Instant>,
}

#[derive(Debug, Default)]
struct ClusterState {
    definition: u64,
    tracked: BTreeMap<Trouble, Tracked>,
}

/// Decides automatic recordings; see the [module docs](self).
#[derive(Debug, Default)]
pub(crate) struct AutoRecorder {
    clusters: HashMap<String, ClusterState>,
}

impl AutoRecorder {
    /// Recordings this trigger runs or is starting, over every cluster.
    fn busy(&self) -> usize {
        self.clusters
            .values()
            .flat_map(|c| c.tracked.values())
            .filter(|t| matches!(t.state, State::Starting | State::Recording(_)))
            .count()
    }

    /// Whether anything is tracked: with nothing tracked and no cluster opted in, no pass needs
    /// to run.
    pub(crate) fn is_idle(&self) -> bool {
        self.clusters.is_empty()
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
            Eligibility::Hold => return Vec::new(),
            Eligibility::Recording { definition } => definition,
        };
        let mut decisions = match self.clusters.get(cluster) {
            Some(state) if state.definition != definition => self.forget(cluster),
            _ => Vec::new(),
        };
        let mut room = MAX_AUTO_RECORDINGS.saturating_sub(self.busy());
        let state = self
            .clusters
            .entry(cluster.to_owned())
            .or_insert_with(|| ClusterState {
                definition,
                tracked: BTreeMap::new(),
            });
        for tracked in state.tracked.values_mut() {
            if let State::Recording(id) = tracked.state
                && !running(id)
            {
                tracked.state = State::Left;
            }
        }
        let Some(troubles) = troubles else {
            return decisions;
        };
        for trouble in &troubles.troubled {
            let tracked = state.tracked.get_mut(trouble);
            let start = match tracked {
                Some(tracked) => {
                    tracked.healthy_since = None;
                    matches!(tracked.state, State::Failed(at) if now.duration_since(at) >= RETRY_AFTER)
                }
                None => true,
            };
            if !start || room == 0 {
                continue;
            }
            room -= 1;
            state.tracked.insert(
                trouble.clone(),
                Tracked {
                    state: State::Starting,
                    healthy_since: None,
                },
            );
            decisions.push(Decision::Start {
                cluster: cluster.to_owned(),
                trouble: trouble.clone(),
            });
        }
        if troubles.complete {
            let mut done = Vec::new();
            for (trouble, tracked) in &mut state.tracked {
                if troubles.troubled.contains(trouble) {
                    continue;
                }
                let since = *tracked.healthy_since.get_or_insert(now);
                // A start still awaited is judged once it answers.
                if tracked.state != State::Starting && now.duration_since(since) >= HEALTHY_FOR {
                    done.push(trouble.clone());
                }
            }
            for trouble in done {
                if let Some(Tracked {
                    state: State::Recording(id),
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
        }
        if state.tracked.is_empty() {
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
        result: Result<(RecordingId, bool), String>,
        now: Instant,
    ) {
        let Some(tracked) = self
            .clusters
            .get_mut(cluster)
            .and_then(|state| state.tracked.get_mut(trouble))
            .filter(|tracked| tracked.state == State::Starting)
        else {
            return;
        };
        tracked.state = match result {
            Ok((id, true)) => State::Recording(id),
            Ok((_, false)) => State::Left,
            Err(_) => State::Failed(now),
        };
    }

    /// Whether `id` is an automatic recording this trigger runs on `cluster`.
    pub(crate) fn owns(&self, cluster: &str, id: RecordingId) -> bool {
        self.clusters.get(cluster).is_some_and(|state| {
            state
                .tracked
                .values()
                .any(|t| t.state == State::Recording(id))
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
                State::Recording(id) => Some(Decision::Stop {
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
            affected: 0,
            reason: None,
            since: None,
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
            complete: true,
        }
    }

    fn all_running(_: RecordingId) -> bool {
        true
    }

    fn start(cluster: &str, trouble: Trouble) -> Decision {
        Decision::Start {
            cluster: cluster.into(),
            trouble,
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
        let found = troubles_of(&problems, &[]);
        assert!(found.complete);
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
        assert!(decisions.contains(&start("prod", deployment("api"))));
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
        let found = troubles_of(&[unknown], &[]);
        assert!(found.troubled.is_empty());
        assert!(!found.complete, "what it belongs to may be healthy or not");

        let mut pull = crash_loop("shop", "web", None);
        pull.id.kind = ProblemKind::ImagePull;
        assert!(troubles_of(&[pull], &[]).troubled.is_empty());
        assert!(!troubles_of(&[], &[ProblemKind::JobFailed]).complete);
        assert!(troubles_of(&[], &[ProblemKind::ImagePull]).complete);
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
        let Decision::Start { trouble, .. } = &first[0] else {
            panic!("a start");
        };
        auto.started("prod", trouble, Err("full".into()), now);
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
        auto.observe("prod", ON, Some(&troubles(&["api"])), all_running, t0);
        auto.started("prod", &deployment("api"), Ok((RecordingId(7), true)), t0);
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
        // A pass that can't tell neither starts the wait nor ends it.
        let unsure = Troubles {
            troubled: BTreeSet::new(),
            complete: false,
        };
        let t4 = t3 + HEALTHY_FOR;
        assert!(
            auto.observe("prod", ON, Some(&unsure), all_running, t4)
                .is_empty()
        );
        assert!(auto.observe("prod", ON, None, all_running, t4).is_empty());
        assert_eq!(
            auto.observe("prod", ON, Some(&healthy), all_running, t4),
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
        auto.observe("prod", ON, Some(&found), all_running, t0);
        // Recorded by hand already: never stopped here.
        auto.started("prod", &deployment("api"), Ok((RecordingId(1), false)), t0);
        auto.started("prod", &deployment("web"), Ok((RecordingId(2), true)), t0);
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
            [start("prod", deployment("web"))]
        );
    }

    // covers UP-111: a changed connection definition, or turning it off, ends the recordings.
    #[test]
    fn a_changed_definition_or_turning_off_stops_them() {
        let mut auto = AutoRecorder::default();
        let t0 = Instant::now();
        let found = troubles(&["api"]);
        auto.observe("prod", ON, Some(&found), all_running, t0);
        auto.started("prod", &deployment("api"), Ok((RecordingId(3), true)), t0);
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
        assert_eq!(
            auto.observe("prod", changed, Some(&found), all_running, t0),
            [stop.clone(), start("prod", deployment("api"))]
        );
        auto.started("prod", &deployment("api"), Ok((RecordingId(4), true)), t0);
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
}
