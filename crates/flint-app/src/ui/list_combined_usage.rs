//! Usage values belong to the same member and snapshot as the rows that index them.

// module-tests: list_combined_tests.rs

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use flint_core::combined::{CombinedCell, CombinedMember, RowRef};
use flint_core::thresholds::Thresholds;
use flint_core::{ClusterId, ColumnRole};

use super::list_model::combined::CombinedSource;
use super::list_usage::{self, UsageSource, UsageValues};

pub(super) type MemberSources = BTreeMap<ClusterId, (UsageSource, Thresholds)>;

#[derive(Clone, Debug, Default)]
pub(super) struct CombinedUsage {
    values: HashMap<ClusterId, (Arc<UsageValues>, Thresholds)>,
    pub hint: Option<String>,
    widest: [usize; 2],
}

impl CombinedUsage {
    pub fn new(members: &[CombinedMember], sources: &MemberSources) -> Self {
        let mut usage = Self::default();
        let mut missing = Vec::new();
        let mut no_feed = Vec::new();
        for member in members {
            let Some((source, thresholds)) = sources.get(&member.snapshot.cluster) else {
                continue;
            };
            match source {
                UsageSource::NotInstalled => missing.push(member.display_name.as_str()),
                UsageSource::NoFeed => no_feed.push(member.display_name.as_str()),
                _ => {}
            }
            if source.shows_columns() && !member.snapshot.columns.is_empty() {
                let values = source.values(&member.snapshot.rows);
                for (i, role) in [ColumnRole::CpuUsage, ColumnRole::MemoryUsage]
                    .into_iter()
                    .enumerate()
                {
                    usage.widest[i] = usage.widest[i].max(values.chars(role));
                }
                usage.values.insert(
                    member.snapshot.cluster.clone(),
                    (Arc::new(values), *thresholds),
                );
            }
        }
        let mut hints = Vec::new();
        if !missing.is_empty() {
            missing.sort();
            hints.push(format!("No metrics-server on {}.", missing.join(", ")));
        }
        if !no_feed.is_empty() {
            no_feed.sort();
            hints.push(format!(
                "No CPU and memory readings from {}.",
                no_feed.join(", ")
            ));
        }
        usage.hint = (!hints.is_empty()).then(|| hints.join(" "));
        usage
    }

    pub fn visible(&self) -> bool {
        !self.values.is_empty()
    }

    pub fn chars(&self, role: ColumnRole) -> usize {
        self.widest[usize::from(role == ColumnRole::MemoryUsage)]
    }

    pub fn forget(&mut self, cluster: &str) {
        self.values.remove(cluster);
    }
}

impl CombinedSource {
    pub(super) fn usage_values(&self, at: RowRef) -> Option<&(Arc<UsageValues>, Thresholds)> {
        self.usage
            .values
            .get(self.list.members()[at.member()].cluster())
    }

    pub(super) fn cell(&self, at: RowRef, col: usize, now: i64) -> CombinedCell<'_> {
        let role = self.columns[col].role;
        if list_usage::is_usage(role) {
            return self
                .usage_values(at)
                .and_then(|(values, _)| values.text(role, at.row()))
                .map_or(CombinedCell::Blank, |text| CombinedCell::Value(text.into()));
        }
        self.list.cell(at, col, now)
    }
}
