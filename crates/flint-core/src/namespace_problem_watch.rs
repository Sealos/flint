//! Counts pod and workload problems when cluster-wide Pods access is denied.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ListParams};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::cluster::Target;
use crate::dashboard::{ProblemCategory, ProblemSnapshot, ProblemSummariser};
use crate::namespace_request_watch::idle;
use crate::problems::{Classifier, ProblemWaits};
use crate::telemetry::{NamespaceProblemLane, RequestGate, TelemetryTiming};

const RECHECK_ACCESS: Duration = Duration::from_secs(60);

/// Only namespaces with current pods and workloads have an entry, including ones with zero problems.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespaceProblemCounts {
    counts: HashMap<String, u32>,
}

impl NamespaceProblemCounts {
    pub(crate) fn get(&self, namespace: &str) -> Option<u32> {
        self.counts.get(namespace).copied()
    }

    #[cfg(feature = "test-support")]
    pub fn for_tests(counts: impl IntoIterator<Item = (&'static str, u32)>) -> Self {
        Self {
            counts: counts
                .into_iter()
                .map(|(ns, count)| (ns.into(), count))
                .collect(),
        }
    }
}

/// The viewers and task of one cluster slot.
pub(crate) struct ProblemWatch {
    cluster: Arc<str>,
    totals: watch::Sender<Arc<NamespaceProblemCounts>>,
    waits: watch::Sender<ProblemWaits>,
    opened: Arc<Notify>,
    running: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
}

impl ProblemWatch {
    pub(crate) fn new(cluster: Arc<str>) -> Self {
        Self {
            cluster,
            totals: watch::Sender::new(Arc::default()),
            waits: watch::Sender::new(ProblemWaits::default()),
            opened: Arc::default(),
            running: None,
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<NamespaceProblemCounts>> {
        let rx = self.totals.subscribe();
        self.opened.notify_one();
        rx
    }

    pub(crate) fn needs_task(&self) -> bool {
        self.running.is_none() && self.totals.receiver_count() > 0
    }

    pub(crate) fn start(
        &mut self,
        client: kube::Client,
        target: Target,
        requests: RequestGate,
        scope: watch::Receiver<Arc<[String]>>,
        waits: ProblemWaits,
        suppressions: crate::suppressions::Feed,
    ) {
        if !self.needs_task() {
            return;
        }
        self.set_waits(waits);
        let waits = self.waits.subscribe();
        let source = Source {
            suppressions,
            cluster: self.cluster.clone(),
            client,
            target,
            requests,
            lists: Arc::new(Semaphore::new(3)),
            timing: TelemetryTiming::default(),
        };
        let totals = self.totals.clone();
        let opened = self.opened.clone();
        let current = Arc::new(AtomicBool::new(true));
        let report = Reports {
            totals: totals.clone(),
            current: current.clone(),
        };
        let task = tokio::spawn(async move {
            loop {
                while totals.receiver_count() == 0 {
                    opened.notified().await;
                }
                tokio::select! {
                    () = idle(&totals, &opened) => {}
                    () = source.run(scope.clone(), waits.clone(), &report) => break,
                }
                report.send(NamespaceProblemCounts::default());
            }
        });
        self.running = Some((task, current));
    }

    pub(crate) fn set_waits(&self, waits: ProblemWaits) {
        self.waits.send_if_modified(|old| {
            let changed = *old != waits;
            *old = waits;
            changed
        });
    }

    pub(crate) fn stop(&mut self) {
        if let Some((task, current)) = self.running.take() {
            current.store(false, Ordering::Release);
            task.abort();
            publish(&self.totals, NamespaceProblemCounts::default(), || true);
        }
    }
}

impl Drop for ProblemWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Reports {
    totals: watch::Sender<Arc<NamespaceProblemCounts>>,
    current: Arc<AtomicBool>,
}

impl Reports {
    fn send(&self, next: NamespaceProblemCounts) {
        publish(&self.totals, next, || self.current.load(Ordering::Acquire));
    }
}

fn publish(
    totals: &watch::Sender<Arc<NamespaceProblemCounts>>,
    next: NamespaceProblemCounts,
    current: impl FnOnce() -> bool,
) {
    totals.send_if_modified(|old| {
        if !current() || **old == next {
            return false;
        }
        *old = Arc::new(next);
        true
    });
}

struct Source {
    suppressions: crate::suppressions::Feed,
    cluster: Arc<str>,
    client: kube::Client,
    target: Target,
    requests: RequestGate,
    lists: Arc<Semaphore>,
    timing: TelemetryTiming,
}

#[derive(PartialEq, Eq)]
enum ClusterAccess {
    Allowed,
    Denied,
    Unknown,
}

impl Source {
    async fn cluster_access(&self) -> ClusterAccess {
        let api = Api::<Pod>::all(self.client.clone());
        let params = ListParams::default().limit(1);
        match timeout(
            self.timing.list_timeout,
            self.requests.run(api.list(&params)),
        )
        .await
        {
            Ok(Ok(_)) => ClusterAccess::Allowed,
            Ok(Err(kube::Error::Api(status))) if status.code == 403 => ClusterAccess::Denied,
            _ => ClusterAccess::Unknown,
        }
    }

    async fn run(
        &self,
        mut scope: watch::Receiver<Arc<[String]>>,
        mut waits: watch::Receiver<ProblemWaits>,
        reports: &Reports,
    ) {
        loop {
            if self.cluster_access().await == ClusterAccess::Denied {
                tokio::select! {
                    () = self.limited(&mut scope, &mut waits, reports) => return,
                    () = self.wait_for_cluster_access() => reports.send(NamespaceProblemCounts::default()),
                }
            }
            sleep(RECHECK_ACCESS).await;
        }
    }

    async fn wait_for_cluster_access(&self) {
        loop {
            sleep(RECHECK_ACCESS).await;
            if self.cluster_access().await == ClusterAccess::Allowed {
                return;
            }
        }
    }

    async fn limited(
        &self,
        scope: &mut watch::Receiver<Arc<[String]>>,
        waits: &mut watch::Receiver<ProblemWaits>,
        reports: &Reports,
    ) {
        let mut tasks = JoinSet::new();
        let changed = Arc::new(Notify::new());
        let mut lanes = HashMap::<String, (Arc<NamespaceProblemLane>, AbortHandle)>::new();
        let mut rules = self.suppressions.changes();
        let mut summariser = ProblemSummariser::default();
        let mut tick = interval(self.timing.evaluate_every);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let (wanted, _) = crate::watch::lane_scope(&scope.borrow_and_update());
            lanes.retain(|namespace, (_, task)| {
                let keep = wanted.contains(namespace);
                if !keep {
                    task.abort();
                }
                keep
            });
            for namespace in wanted {
                if crate::api_path::validate_names(Some(&namespace), None).is_err() {
                    continue;
                }
                lanes.entry(namespace.clone()).or_insert_with(|| {
                    let lane = Arc::new(NamespaceProblemLane::new(
                        self.client.clone(),
                        self.target.clone(),
                        self.requests.clone(),
                        self.lists.clone(),
                        self.timing,
                    ));
                    let run = lane.clone();
                    let changed = changed.clone();
                    let task = tasks.spawn(async move { run.run(&namespace, &changed).await });
                    (lane, task)
                });
            }

            reports.send(evaluate(
                &self.cluster,
                lanes
                    .iter()
                    .map(|(ns, (lane, _))| (ns.as_str(), lane.as_ref())),
                &mut summariser,
                Timestamp::now(),
                *waits.borrow_and_update(),
                &self.suppressions,
            ));

            sleep(self.timing.evaluate_gap).await;
            tokio::select! {
                () = changed.notified() => {}
                _ = tick.tick() => {}
                result = scope.changed() => if result.is_err() { return },
                _ = rules.changed() => {}
                result = waits.changed() => if result.is_err() { return },
                _ = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
    }
}

pub(crate) fn evaluate<'a>(
    cluster: &Arc<str>,
    lanes: impl Iterator<Item = (&'a str, &'a NamespaceProblemLane)>,
    summariser: &mut ProblemSummariser,
    now: Timestamp,
    waits: ProblemWaits,
    suppressions: &crate::suppressions::Feed,
) -> NamespaceProblemCounts {
    let classifier = Classifier::new(cluster.clone(), now).with_waits(waits);
    let mut problems = Vec::new();
    let certified: Vec<_> = lanes
        .filter_map(|(ns, lane)| lane.classify(&classifier, &mut problems).then_some(ns))
        .collect();
    let unchecked: Vec<_> = ProblemCategory::ALL
        .into_iter()
        .filter(|category| {
            !matches!(
                category,
                ProblemCategory::FailingPods | ProblemCategory::ShortWorkloads
            )
        })
        .collect();
    suppressions.filter(&mut problems, now, |_| {});
    let mut found = summariser
        .tally(
            &ProblemSnapshot {
                problems: &problems,
                unchecked: &unchecked,
                warning_events: 0,
                pending_claims: 0,
            },
            now,
        )
        .by_namespace(&[
            ProblemCategory::FailingPods,
            ProblemCategory::ShortWorkloads,
        ]);
    NamespaceProblemCounts {
        counts: certified
            .into_iter()
            .map(|ns| (ns.to_owned(), found.remove(ns).unwrap_or_default()))
            .collect(),
    }
}

#[cfg(test)]
#[path = "namespace_problem_watch_tests.rs"]
mod tests;
