//! Namespace totals from the list watches, the pod requests watch and the pod metrics poll.

use std::collections::HashMap;
use std::sync::Arc;

use crate::dashboard::namespace_problems;
use crate::metrics::{MetricsError, PodSample, Usage};
use crate::problem_objects::ProblemObjects;
use crate::problems::ProblemKind;
use crate::telemetry::{PodKey, SideInterest, SideNeed, TelemetryUpdates, UsageRead};
use crate::{ClusterId, CoreHandle, KindId, KindSnapshot, NamespaceLimit, Subscription};
use tokio::sync::watch;

pub use crate::namespace_problem_watch::NamespaceProblemCounts;

/// A namespace's pods in the `Running` phase: each name with when the pod was created, in Unix
/// seconds, to tell its samples from an earlier pod's of the same name.
pub(crate) type RunningNames = HashMap<Box<str>, Option<i64>>;

/// The running pods of each namespace that has any.
pub(crate) type RunningPods = HashMap<Arc<str>, Arc<RunningNames>>;

/// Published requests. Each lane publishes only its total and its running pods, and the presence of a namespace
/// certifies it was listed (including empty namespaces in a limited watch).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespaceRequests {
    pub(crate) all: bool,
    pub(crate) totals: HashMap<Arc<str>, Usage>,
    /// The pods a usage sum is made of.
    pub(crate) running: RunningPods,
}

impl NamespaceRequests {
    #[cfg(feature = "test-support")]
    pub fn for_tests(all: bool, totals: impl IntoIterator<Item = (&'static str, Usage)>) -> Self {
        Self {
            all,
            totals: totals
                .into_iter()
                .map(|(ns, usage)| (Arc::from(ns), usage))
                .collect(),
            running: HashMap::new(),
        }
    }

    #[cfg(feature = "test-support")]
    pub fn with_running(mut self, namespace: &'static str, pods: &[(&str, i64)]) -> Self {
        let names = pods
            .iter()
            .map(|&(name, created)| (name.into(), Some(created)))
            .collect();
        self.running.insert(Arc::from(namespace), Arc::new(names));
        self
    }

    /// Whether `other` lists the same running pods. A namespace's pods are shared between
    /// reports until one comes or goes, so this compares no pod.
    fn same_running(&self, other: &Self) -> bool {
        self.running.len() == other.running.len()
            && self.running.iter().all(|(namespace, pods)| {
                other
                    .running
                    .get(namespace)
                    .is_some_and(|others| Arc::ptr_eq(pods, others))
            })
    }

    pub(crate) fn get(&self, namespace: &str) -> Option<Usage> {
        self.totals
            .get(namespace)
            .copied()
            .or_else(|| self.all.then_some(Usage::default()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NamespaceUsage {
    #[default]
    Unknown,
    /// The sum over every running pod.
    Current(Usage),
    /// The sum over the running pods that have a sample, while others have none.
    Partial {
        used: Usage,
        sampled: u64,
        running: u64,
    },
    /// The sum of every sample in the namespace, while which pods run is not known: it may miss
    /// running pods and include finished ones.
    Unchecked(Usage),
    /// Pods are measured, but none that runs in this namespace has been.
    Unmeasured {
        running: u64,
    },
    NotInstalled,
    Forbidden,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NamespaceRow {
    pub problems: Option<u64>,
    pub pods: Option<u64>,
    pub requests: Option<Usage>,
    pub usage: NamespaceUsage,
}

/// The namespaces a pods list has actually read. A covered namespace with no rows has zero pods.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Coverage {
    #[default]
    None,
    All,
    Listed(Arc<NamespaceLimit>),
}

impl Coverage {
    pub(crate) fn of(snapshot: &KindSnapshot) -> Self {
        if snapshot.stand_in {
            return Self::None;
        }
        if let Some(limit) = &snapshot.limited_to {
            return Self::Listed(limit.clone());
        }
        if snapshot.state.is_current() {
            Self::All
        } else {
            Self::None
        }
    }

    pub(crate) fn includes(&self, namespace: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Listed(limit) => limit.is_current(namespace),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespaceSummary {
    pods: HashMap<Arc<str>, u64>,
    pod_coverage: Coverage,
    /// `None` while the telemetry pass could not check pods or workloads.
    problems: Option<HashMap<String, u32>>,
    limited_problems: Arc<NamespaceProblemCounts>,
    requests: Arc<NamespaceRequests>,
    /// The sum of every sample in each namespace.
    usage: HashMap<Arc<str>, Usage>,
    /// How many of each namespace's running pods have a sample, and the sum of those.
    covered: HashMap<Arc<str>, (u64, Usage)>,
    metrics: NamespaceUsage,
}

impl NamespaceSummary {
    /// Sums pod counts, problems and usage in one pass over each source.
    pub fn of(
        pods: &Arc<KindSnapshot>,
        problems: &ProblemRead,
        requests: Arc<NamespaceRequests>,
        metrics: &UsageRead<PodKey, PodSample>,
    ) -> Self {
        let mut summary = Self {
            requests,
            ..Self::default()
        };
        summary.read_pods(pods);
        summary.read_problems(problems);
        summary.read_metrics(metrics);
        summary.count_running(metrics);
        summary
    }

    fn read_pods(&mut self, pods: &Arc<KindSnapshot>) {
        self.pods.clear();
        self.pod_coverage = Coverage::of(pods);
        for row in &pods.rows {
            if let Some(namespace) = &row.namespace
                && self.pod_coverage.includes(namespace)
            {
                *self.pods.entry(namespace.clone()).or_default() += 1;
            }
        }
    }

    fn read_problems(&mut self, read: &ProblemRead) {
        self.problems = namespace_problems(&read.objects, &read.unchecked);
    }

    fn read_metrics(&mut self, metrics: &UsageRead<PodKey, PodSample>) {
        self.usage.clear();
        self.metrics = match metrics {
            UsageRead::Current(samples) => {
                for ((namespace, _), sample) in samples.iter() {
                    let total = if let Some(total) = self.usage.get_mut(namespace.as_str()) {
                        total
                    } else {
                        self.usage.entry(Arc::from(namespace.as_str())).or_default()
                    };
                    *total = total.saturating_add(sample.usage);
                }
                NamespaceUsage::Current(Usage::default())
            }
            UsageRead::Unavailable(MetricsError::NotInstalled) => NamespaceUsage::NotInstalled,
            UsageRead::Unavailable(MetricsError::Forbidden(_)) => NamespaceUsage::Forbidden,
            _ => NamespaceUsage::Unknown,
        };
    }

    fn count_running(&mut self, metrics: &UsageRead<PodKey, PodSample>) {
        self.covered.clear();
        let UsageRead::Current(samples) = metrics else {
            return;
        };
        for ((namespace, pod), sample) in samples.iter() {
            let Some((namespace, running)) =
                self.requests.running.get_key_value(namespace.as_str())
            else {
                continue;
            };
            // A sample from before the pod was created is its predecessor's.
            if running
                .get(pod.as_str())
                .is_some_and(|&created| sample.follows_creation(created))
            {
                let (sampled, used) = self.covered.entry(namespace.clone()).or_default();
                *sampled += 1;
                *used = used.saturating_add(sample.usage);
            }
        }
    }

    /// Whether pod metrics are read for the cluster, so that a namespace without usage is one
    /// that has not been measured rather than one of a cluster that cannot be.
    pub fn metrics_current(&self) -> bool {
        matches!(self.metrics, NamespaceUsage::Current(_))
    }

    /// What the samples say of a namespace with `pods`, while pod metrics are read.
    fn measured(&self, namespace: &str, pods: Option<u64>) -> NamespaceUsage {
        // The pods list, the requests watch and the metrics poll are read independently, so the
        // list's count of zero is believed only when the other two know of no pod to add.
        let none = pods == Some(0);
        // The requests watch has listed the namespaces it gives requests for.
        if self.requests.get(namespace).is_none() {
            return self.usage.get(namespace).map_or_else(
                || {
                    if none {
                        NamespaceUsage::Current(Usage::default())
                    } else {
                        NamespaceUsage::Unknown
                    }
                },
                |&used| NamespaceUsage::Unchecked(used),
            );
        }
        let running = self
            .requests
            .running
            .get(namespace)
            .map_or(0, |pods| pods.len() as u64);
        match self.covered.get(namespace) {
            None if none && running == 0 => NamespaceUsage::Current(Usage::default()),
            None => NamespaceUsage::Unmeasured { running },
            Some(&(sampled, used)) if sampled < running => NamespaceUsage::Partial {
                used,
                sampled,
                running,
            },
            Some(&(_, used)) => NamespaceUsage::Current(used),
        }
    }

    pub fn row(&self, namespace: &str) -> NamespaceRow {
        let pods = self
            .pod_coverage
            .includes(namespace)
            .then(|| self.pods.get(namespace).copied().unwrap_or_default());
        let problems = pods.and_then(|_| match &self.problems {
            Some(problems) => Some(problems.get(namespace).copied().map_or(0, u64::from)),
            None => self.limited_problems.get(namespace).map(u64::from),
        });
        NamespaceRow {
            pods,
            problems,
            requests: pods.and_then(|_| self.requests.get(namespace)),
            usage: match self.metrics {
                NamespaceUsage::Current(_) => self.measured(namespace, pods),
                state => state,
            },
        }
    }
}

/// Live inputs of a Namespaces list or namespace overview. Dropping this releases its watches.
pub struct NamespaceWatch {
    core: CoreHandle,
    cluster: ClusterId,
    pods: Subscription,
    requests: Option<watch::Receiver<Arc<NamespaceRequests>>>,
    limited_problems: Option<watch::Receiver<Arc<NamespaceProblemCounts>>>,
    metrics: TelemetryUpdates,
    /// Keeps the cluster's pod usage polled while the summary is open.
    _usage: SideInterest,
}

impl NamespaceWatch {
    pub async fn open(core: CoreHandle, cluster: ClusterId) -> Self {
        let pods = core.subscribe(&cluster, &KindId::pods());
        let metrics = core.telemetry_updates_of([cluster.as_str()]);
        let usage = core.want_side_reads(&cluster, SideNeed::PodUsage);
        let (requests, limited_problems) = tokio::join!(
            core.open_namespace_requests(&cluster),
            core.open_namespace_problems(&cluster),
        );
        Self {
            core,
            cluster,
            pods,
            requests,
            limited_problems,
            metrics,
            _usage: usage,
        }
    }

    pub async fn changed(&mut self) -> bool {
        tokio::select! {
            changed = self.pods.changed() => changed,
            changed = self.metrics.changed() => changed,
            changed = receiver_changed(&mut self.requests) => {
                if !changed {
                    self.requests = None;
                }
                true
            }
            changed = receiver_changed(&mut self.limited_problems) => {
                if !changed {
                    self.limited_problems = None;
                }
                true
            }
        }
    }

    pub fn inputs(&self) -> NamespaceInputs {
        let telemetry = self
            .core
            .telemetry(&self.cluster)
            .filter(|feed| !feed.stopped);
        NamespaceInputs {
            pods: self.pods.peek(),
            problems: telemetry
                .as_ref()
                .map_or_else(ProblemRead::default, |feed| ProblemRead {
                    objects: feed.snapshot.objects.clone(),
                    unchecked: feed.snapshot.unchecked.clone(),
                }),
            requests: self
                .requests
                .as_ref()
                .map_or_else(Arc::default, |rx| rx.borrow().clone()),
            limited_problems: self
                .limited_problems
                .as_ref()
                .map_or_else(Arc::default, |rx| rx.borrow().clone()),
            metrics: telemetry.map_or_else(UsageRead::default, |feed| feed.reads.pod_usage),
        }
    }
}

async fn receiver_changed<T>(receiver: &mut Option<watch::Receiver<T>>) -> bool {
    match receiver {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// The counted problem objects of one telemetry pass. Without a feed every kind is unchecked.
#[derive(Clone, Debug, PartialEq)]
pub struct ProblemRead {
    objects: Arc<ProblemObjects>,
    unchecked: Vec<ProblemKind>,
}

impl Default for ProblemRead {
    fn default() -> Self {
        Self {
            objects: Arc::default(),
            unchecked: ProblemKind::ALL.to_vec(),
        }
    }
}

impl ProblemRead {
    #[cfg(feature = "test-support")]
    pub fn for_tests(
        problems: Vec<crate::problems::Problem>,
        settling: Vec<crate::problems::ProblemId>,
        unchecked: Vec<ProblemKind>,
    ) -> Self {
        Self {
            objects: Arc::new(ProblemObjects::from_problems(&problems, &settling)),
            unchecked,
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.objects, &other.objects) && self.unchecked == other.unchecked
    }
}

/// A cheap snapshot of the inputs, for summing off the UI thread.
pub struct NamespaceInputs {
    pods: Arc<KindSnapshot>,
    problems: ProblemRead,
    limited_problems: Arc<NamespaceProblemCounts>,
    requests: Arc<NamespaceRequests>,
    metrics: UsageRead<PodKey, PodSample>,
}

impl NamespaceInputs {
    pub fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pods, &other.pods)
            && self.problems.same_as(&other.problems)
            && self.same_limited_problems(other)
            && (Arc::ptr_eq(&self.requests, &other.requests) || self.requests == other.requests)
            && self.same_metrics(other)
    }

    fn same_limited_problems(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.limited_problems, &other.limited_problems)
            || self.limited_problems == other.limited_problems
    }

    fn same_metrics(&self, other: &Self) -> bool {
        match (&self.metrics, &other.metrics) {
            (UsageRead::Current(a), UsageRead::Current(b)) => Arc::ptr_eq(a, b),
            (a, b) => a == b,
        }
    }

    /// Reuse the counts and usage when only another input changed.
    pub fn summarise(&self, previous: Option<(&Self, &NamespaceSummary)>) -> NamespaceSummary {
        let Some((inputs, mut summary)) =
            previous.map(|(inputs, summary)| (inputs, summary.clone()))
        else {
            return NamespaceSummary {
                limited_problems: self.limited_problems.clone(),
                ..NamespaceSummary::of(
                    &self.pods,
                    &self.problems,
                    self.requests.clone(),
                    &self.metrics,
                )
            };
        };
        if !Arc::ptr_eq(&self.pods, &inputs.pods) {
            summary.read_pods(&self.pods);
        }
        if !self.problems.same_as(&inputs.problems) || !self.same_limited_problems(inputs) {
            summary.read_problems(&self.problems);
            summary.limited_problems = self.limited_problems.clone();
        }
        let new_metrics = !self.same_metrics(inputs);
        if new_metrics {
            summary.read_metrics(&self.metrics);
        }
        // Most reports of the requests watch change only its totals.
        let new_running = !summary.requests.same_running(&self.requests);
        summary.requests = self.requests.clone();
        if new_metrics || new_running {
            summary.count_running(&self.metrics);
        }
        summary
    }
}

#[cfg(test)]
#[path = "namespace_summary_tests.rs"]
mod tests;
