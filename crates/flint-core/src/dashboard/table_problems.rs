//! The live Table rules for the dashboard's pod and replica-workload counts.

use std::sync::Arc;

use super::ProblemCategory;
use crate::replicas::{Rollout, short_of_desired_not_rolling_out};
use crate::{
    Cell, ColumnRole, CoreHandle, KindId, KindSnapshot, NamespaceLimit, Row, Subscription,
};

/// The namespaces a source has actually listed. A covered namespace with no entries has zero.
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
            Self::Listed(limit) => limit
                .listed
                .binary_search_by(|ns| ns.as_str().cmp(namespace))
                .ok()
                .and_then(|i| limit.revisions.get(i))
                .is_some_and(|&revision| revision != 0),
        }
    }

    pub(crate) fn complete(&self) -> bool {
        matches!(self, Self::All)
    }
}

/// Live Table inputs shared by the cluster dashboard and the Namespaces list.
pub struct ProblemTables([Subscription; 4]);

impl ProblemTables {
    pub fn open(core: &CoreHandle, cluster: &str) -> Self {
        Self(
            [
                KindId::pods(),
                KindId::new("apps", "deployments"),
                KindId::new("apps", "statefulsets"),
                KindId::new("apps", "daemonsets"),
            ]
            .map(|kind| core.subscribe(cluster, &kind)),
        )
    }

    pub async fn changed(&mut self) -> bool {
        let [pods, deployments, stateful_sets, daemon_sets] = &mut self.0;
        tokio::select! {
            changed = pods.changed() => changed,
            changed = deployments.changed() => changed,
            changed = stateful_sets.changed() => changed,
            changed = daemon_sets.changed() => changed,
        }
    }

    pub fn snapshots(&self) -> [Arc<KindSnapshot>; 4] {
        self.0.each_ref().map(Subscription::peek)
    }
}

/// The pod and replica-workload rules used by both views.
pub struct TableProblems<'a> {
    tables: &'a [Arc<KindSnapshot>; 4],
    coverage: [Coverage; 4],
    columns: [Option<usize>; 4],
}

impl<'a> TableProblems<'a> {
    pub fn of(tables: &'a [Arc<KindSnapshot>; 4]) -> Self {
        let mut columns = tables
            .each_ref()
            .map(|snapshot| snapshot.column(ColumnRole::Ready));
        columns[0] = tables[0].columns.iter().position(|column| {
            column.role == ColumnRole::Value && column.name.eq_ignore_ascii_case("status")
        });
        Self {
            tables,
            columns,
            coverage: std::array::from_fn(|i| {
                if columns[i].is_some() || tables[i].rows.is_empty() {
                    Coverage::of(&tables[i])
                } else {
                    Coverage::None
                }
            }),
        }
    }

    pub(crate) fn coverage(&self) -> [Coverage; 4] {
        self.coverage.clone()
    }

    /// Whether a dashboard count covers the whole cluster.
    pub fn complete(&self, category: ProblemCategory) -> bool {
        match category {
            ProblemCategory::FailingPods => self.coverage[0].complete(),
            ProblemCategory::ShortWorkloads => self.coverage[1..].iter().all(Coverage::complete),
            _ => false,
        }
    }

    pub fn rows(&self) -> [impl Iterator<Item = &'a Row> + '_; 4] {
        std::array::from_fn(|i| {
            self.tables[i].rows.iter().filter_map(move |row| {
                let namespace = row.namespace.as_deref()?;
                if !self.coverage[i].includes(namespace) {
                    return None;
                }
                let problem = match row.cells.get(self.columns[i]?)? {
                    Cell::Text(status) if i == 0 => failing_pod(status),
                    Cell::Replicas(facts) if i != 0 && facts.kind.needs_object() => {
                        short_of_desired_not_rolling_out(
                            facts.ready,
                            facts.desired,
                            facts.rollout() == Rollout::RollingOut,
                        )
                    }
                    _ => false,
                };
                problem.then_some(row.as_ref())
            })
        })
    }
}

/// The pod printer exposes active failures in Status, including init-container failures.
/// A historical restart count or an incomplete Ready ratio alone does not mean a pod is failing.
fn failing_pod(status: &str) -> bool {
    let status = status.strip_prefix("Init:").unwrap_or(status);
    matches!(
        status,
        "Failed"
            | "OOMKilled"
            | "Evicted"
            | "DeadlineExceeded"
            | "InvalidImageName"
            | "ErrImagePull"
            | "ErrImageNeverPull"
            | "ContainerStatusUnknown"
            | "NodeLost"
    ) || status.ends_with("Error")
        || status.ends_with("BackOff")
        || status
            .strip_prefix("Signal:")
            .or_else(|| status.strip_prefix("ExitCode:"))
            .and_then(|code| code.parse::<u32>().ok())
            .is_some_and(|code| code > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_table_status_reports_active_failures() {
        for status in [
            "Failed",
            "Error",
            "CrashLoopBackOff",
            "Init:CrashLoopBackOff",
            "ErrImagePull",
            "OOMKilled",
            "CreateContainerConfigError",
            "Init:ExitCode:1",
            "Evicted",
        ] {
            assert!(failing_pod(status), "{status}");
        }
        for status in [
            "Running",
            "Completed",
            "Succeeded",
            "Pending",
            "Terminating",
            "ContainerCreating",
            "PodInitializing",
            "Init:0/2",
            "ExitCode:0",
        ] {
            assert!(!failing_pod(status), "{status}");
        }
    }
}
