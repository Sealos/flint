//! Namespace totals from the list watches, the pod requests watch and the pod metrics poll.

use std::collections::HashMap;
use std::sync::Arc;

use crate::dashboard::{Coverage, ProblemTables, TableProblems};
use crate::metrics::{MetricsError, PodSample, Usage};
use crate::telemetry::{PodKey, TelemetryUpdates, UsageRead};
use crate::{ClusterId, CoreHandle, KindSnapshot};
use tokio::sync::watch;

/// Published requests. Each lane publishes only its total, and the presence of a namespace
/// certifies it was listed (including empty namespaces in a limited watch).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespaceRequests {
    pub(crate) all: bool,
    pub(crate) totals: HashMap<Arc<str>, Usage>,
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
        }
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
    Current(Usage),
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespaceSummary {
    pods: HashMap<Arc<str>, u64>,
    problems: HashMap<Arc<str>, u64>,
    pod_coverage: Coverage,
    problem_coverage: [Coverage; 4],
    requests: Arc<NamespaceRequests>,
    usage: HashMap<Arc<str>, Usage>,
    metrics: NamespaceUsage,
}

impl NamespaceSummary {
    /// Sums pod counts, problems and usage in one pass over each source.
    pub fn of(
        tables: &[Arc<KindSnapshot>; 4],
        requests: Arc<NamespaceRequests>,
        metrics: &UsageRead<PodKey, PodSample>,
    ) -> Self {
        let mut summary = Self {
            requests,
            ..Self::default()
        };
        summary.read_tables(tables);
        summary.read_metrics(metrics);
        summary
    }

    fn read_tables(&mut self, tables: &[Arc<KindSnapshot>; 4]) {
        self.pods.clear();
        self.pod_coverage = Coverage::of(&tables[0]);
        for row in &tables[0].rows {
            if let Some(namespace) = &row.namespace
                && self.pod_coverage.includes(namespace)
            {
                *self.pods.entry(namespace.clone()).or_default() += 1;
            }
        }
        self.problems.clear();
        let problems = TableProblems::of(tables);
        self.problem_coverage = problems.coverage();
        for row in problems.rows().into_iter().flatten() {
            if let Some(namespace) = &row.namespace {
                *self.problems.entry(namespace.clone()).or_default() += 1;
            }
        }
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

    pub fn row(&self, namespace: &str) -> NamespaceRow {
        let pods = self
            .pod_coverage
            .includes(namespace)
            .then(|| self.pods.get(namespace).copied().unwrap_or_default());
        let problems = self
            .problem_coverage
            .iter()
            .all(|coverage| coverage.includes(namespace))
            .then(|| self.problems.get(namespace).copied().unwrap_or_default());
        NamespaceRow {
            pods,
            problems,
            requests: pods.and_then(|_| self.requests.get(namespace)),
            usage: match self.metrics {
                NamespaceUsage::Current(_) => self
                    .usage
                    .get(namespace)
                    .copied()
                    .or_else(|| (pods == Some(0)).then_some(Usage::default()))
                    .map_or(NamespaceUsage::Unknown, NamespaceUsage::Current),
                state => state,
            },
        }
    }
}

/// Live inputs of a Namespaces list or namespace overview. Dropping this releases its watches.
pub struct NamespaceWatch {
    core: CoreHandle,
    cluster: ClusterId,
    tables: ProblemTables,
    requests: Option<watch::Receiver<Arc<NamespaceRequests>>>,
    metrics: TelemetryUpdates,
}

impl NamespaceWatch {
    pub async fn open(core: CoreHandle, cluster: ClusterId) -> Self {
        let tables = ProblemTables::open(&core, &cluster);
        let metrics = core.telemetry_updates();
        let requests = core.open_namespace_requests(&cluster).await;
        Self {
            core,
            cluster,
            tables,
            requests,
            metrics,
        }
    }

    pub async fn changed(&mut self) -> bool {
        tokio::select! {
            changed = self.tables.changed() => changed,
            changed = self.metrics.changed() => changed,
            changed = request_changed(&mut self.requests) => {
                if !changed {
                    self.requests = None;
                }
                true
            }
        }
    }

    pub fn inputs(&self) -> NamespaceInputs {
        NamespaceInputs {
            tables: self.tables.snapshots(),
            requests: self
                .requests
                .as_ref()
                .map_or_else(Arc::default, |rx| rx.borrow().clone()),
            metrics: self
                .core
                .telemetry(&self.cluster)
                .filter(|feed| !feed.stopped)
                .map_or_else(UsageRead::default, |feed| feed.reads.pod_usage),
        }
    }
}

async fn request_changed(requests: &mut Option<watch::Receiver<Arc<NamespaceRequests>>>) -> bool {
    match requests {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// A cheap snapshot of the inputs, for summing off the UI thread.
pub struct NamespaceInputs {
    tables: [Arc<KindSnapshot>; 4],
    requests: Arc<NamespaceRequests>,
    metrics: UsageRead<PodKey, PodSample>,
}

impl NamespaceInputs {
    pub fn same_as(&self, other: &Self) -> bool {
        self.same_tables(other)
            && (Arc::ptr_eq(&self.requests, &other.requests) || self.requests == other.requests)
            && self.same_metrics(other)
    }

    fn same_tables(&self, other: &Self) -> bool {
        self.tables
            .iter()
            .zip(&other.tables)
            .all(|(a, b)| Arc::ptr_eq(a, b))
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
            return NamespaceSummary::of(&self.tables, self.requests.clone(), &self.metrics);
        };
        if !self.same_tables(inputs) {
            summary.read_tables(&self.tables);
        }
        if !self.same_metrics(inputs) {
            summary.read_metrics(&self.metrics);
        }
        summary.requests = self.requests.clone();
        summary
    }
}

#[cfg(test)]
#[path = "namespace_summary_tests.rs"]
mod tests;
