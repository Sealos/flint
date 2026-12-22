//! Usage values belong to the same member and snapshot as the rows that index them.

// module-tests: list_combined_tests.rs

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use flint_core::combined::{CombinedCell, CombinedMember, RowRef};
use flint_core::thresholds::Thresholds;
use flint_core::{ClusterId, ColumnRole, KindId, KindSnapshot};

use super::dashboard::NO_METRICS_SERVER;
use super::list_model::combined::CombinedSource;
use super::list_usage::{self, MetricsGap, UsageSource, UsageValues, UsageWidths};

pub(super) type MemberSources = BTreeMap<ClusterId, (UsageSource, Thresholds)>;

/// One member's values, and the rows and readings they were worked out from.
#[derive(Clone, Debug)]
struct MemberUsage {
    snapshot: Arc<KindSnapshot>,
    source: UsageSource,
    shown: (Arc<UsageValues>, Thresholds),
}

#[derive(Clone, Debug, Default)]
pub(super) struct CombinedUsage {
    values: HashMap<ClusterId, MemberUsage>,
    not_installed: HashSet<ClusterId>,
    pub hint: Option<String>,
    /// What the usage columns have to hold over every member.
    pub widths: UsageWidths,
    /// Each member's own, kept while its reads fail.
    member_widths: HashMap<ClusterId, UsageWidths>,
    kind: Option<KindId>,
}

impl CombinedUsage {
    /// Working a member's values out walks its rows, so those of `previous` are kept while
    /// its rows and readings are the same.
    pub fn new(
        members: &[CombinedMember],
        sources: &MemberSources,
        previous: Option<&Self>,
    ) -> Self {
        let kind = members.first().map(|m| m.snapshot.kind.clone());
        let widths_before = previous
            .filter(|p| p.kind == kind)
            .map(|p| &p.member_widths);
        let mut usage = Self {
            kind,
            ..Self::default()
        };
        let mut missing = Vec::new();
        let mut no_feed = Vec::new();
        // The members of each reason, which one sentence names.
        let mut unread: Vec<(&MetricsGap, Vec<&str>)> = Vec::new();
        for member in members {
            let Some((source, thresholds)) = sources.get(&member.snapshot.cluster) else {
                continue;
            };
            let before = widths_before.and_then(|all| all.get(&member.snapshot.cluster));
            if let Some(before) = before
                && *source != UsageSource::NotInstalled
            {
                let cluster = member.snapshot.cluster.clone();
                usage.member_widths.insert(cluster, *before);
            }
            match source {
                UsageSource::NotInstalled => {
                    usage.not_installed.insert(member.snapshot.cluster.clone());
                    missing.push(member.display_name.as_str());
                }
                UsageSource::NoFeed => no_feed.push(member.display_name.as_str()),
                UsageSource::Unread(gap) => {
                    let name = member.display_name.as_str();
                    match unread.iter_mut().find(|(known, _)| *known == gap) {
                        Some((_, names)) => names.push(name),
                        None => unread.push((gap, vec![name])),
                    }
                }
                _ => {}
            }
            if source.shows_columns() && !member.snapshot.columns.is_empty() {
                let values = previous
                    .and_then(|p| p.values.get(&member.snapshot.cluster))
                    .filter(|kept| {
                        Arc::ptr_eq(&kept.snapshot, &member.snapshot) && kept.source == *source
                    })
                    .map_or_else(
                        || Arc::new(source.values(&member.snapshot.rows)),
                        |kept| kept.shown.0.clone(),
                    );
                let widths = values.widths().after(before.copied().unwrap_or_default());
                usage.widths.merge(widths);
                let cluster = member.snapshot.cluster.clone();
                usage.member_widths.insert(cluster, widths);
                usage.values.insert(
                    member.snapshot.cluster.clone(),
                    MemberUsage {
                        snapshot: member.snapshot.clone(),
                        source: source.clone(),
                        shown: (values, *thresholds),
                    },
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
        let mut unread: Vec<String> = unread
            .into_iter()
            .map(|(gap, mut names)| {
                names.sort();
                gap.members_text(&names.join(", "))
            })
            .collect();
        // Not in the members' order, which changes.
        unread.sort();
        hints.extend(unread);
        usage.hint = (!hints.is_empty()).then(|| hints.join(" "));
        usage
    }

    pub fn visible(&self) -> bool {
        !self.values.is_empty()
    }

    pub fn forget(&mut self, cluster: &str) {
        self.values.remove(cluster);
        self.not_installed.remove(cluster);
    }
}

impl CombinedSource {
    pub(super) fn usage_values(&self, at: RowRef) -> Option<&(Arc<UsageValues>, Thresholds)> {
        self.usage
            .values
            .get(self.list.members()[at.member()].cluster())
            .map(|member| &member.shown)
    }

    pub(super) fn usage_hover(&self, at: RowRef, role: ColumnRole) -> Option<String> {
        let member = &self.list.members()[at.member()];
        if self.usage.not_installed.contains(member.cluster()) {
            return Some(NO_METRICS_SERVER.into());
        }
        let usage = self.usage.values.get(member.cluster())?;
        if let Some(gap) = usage.source.gap() {
            return Some(gap.text().into_owned());
        }
        usage.shown.0.hover(role, at.row(), member.snapshot())
    }

    pub(super) fn cell(&self, at: RowRef, col: usize, now: i64) -> CombinedCell<'_> {
        let role = self.columns[col].role;
        if list_usage::is_usage(role) {
            if self
                .usage
                .not_installed
                .contains(self.list.members()[at.member()].cluster())
            {
                return CombinedCell::Value(list_usage::MISSING_TEXT.into());
            }
            return self
                .usage_values(at)
                .and_then(|(values, _)| values.text(role, at.row()))
                .map_or(CombinedCell::Blank, |text| CombinedCell::Value(text.into()));
        }
        self.list.cell(at, col, now)
    }
}
