//! Formatting and sorting the Namespaces list's aggregate columns.

// module-tests: list_namespace_tests.rs

use std::sync::Arc;

use flint_core::metrics::Usage;
use flint_core::namespace_summary::{
    NamespaceRow, NamespaceSummary, NamespaceUsage, NamespaceWatch,
};
use flint_core::{ClusterId, Column, ColumnRole, CoreHandle, Row};
use gpui_kit::{AppContext as _, Context, Task};

use super::list::ResourceList;
use super::list_usage::{cpu_text, memory_text};

const UNAVAILABLE: &str = "unavailable";

pub(super) fn follow(
    core: &CoreHandle,
    cluster: &ClusterId,
    cx: &Context<ResourceList>,
) -> Task<()> {
    let (core, cluster) = (core.clone(), cluster.clone());
    cx.spawn(async move |this, cx| {
        let mut watch = NamespaceWatch::open(core, cluster).await;
        let mut previous = None;
        loop {
            let inputs = watch.inputs();
            if !previous
                .as_ref()
                .is_some_and(|(last, _)| inputs.same_as(last))
            {
                let (summary, inputs) = cx
                    .background_spawn(async move {
                        let before = previous.as_ref().map(|(inputs, summary)| (inputs, summary));
                        (inputs.summarise(before), inputs)
                    })
                    .await;
                previous = Some((inputs, summary.clone()));
                if this
                    .update(cx, |list, cx| list.set_namespace_summary(summary, cx))
                    .is_err()
                {
                    break;
                }
            }
            if !watch.changed().await {
                break;
            }
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct NamespaceCell {
    pub text: String,
    pub hover: Option<&'static str>,
}

impl NamespaceCell {
    pub fn of(role: ColumnRole, row: NamespaceRow) -> Option<Self> {
        let count = |count: Option<u64>| Self {
            text: count.map_or_else(|| UNAVAILABLE.to_owned(), |count| count.to_string()),
            hover: None,
        };
        match role {
            ColumnRole::NamespaceProblems => Some(count(row.problems)),
            ColumnRole::NamespacePods => Some(count(row.pods)),
            ColumnRole::NamespaceCpu => {
                Some(Self::resource(row, |u| u.cpu.nanos(), |u| cpu_text(u.cpu)))
            }
            ColumnRole::NamespaceMemory => Some(Self::resource(
                row,
                |u| u.memory.bytes(),
                |u| memory_text(u.memory),
            )),
            _ => None,
        }
    }

    fn resource(
        row: NamespaceRow,
        amount: impl Fn(Usage) -> u64,
        display: impl Fn(Usage) -> String,
    ) -> Self {
        let Some(requests) = row.requests else {
            return Self {
                text: UNAVAILABLE.to_owned(),
                hover: None,
            };
        };
        let (used, metrics_hint) = match row.usage {
            NamespaceUsage::Current(used) => (display(used), None),
            NamespaceUsage::NotInstalled => {
                (String::new(), Some("metrics-server is not installed"))
            }
            NamespaceUsage::Forbidden => (String::new(), Some("metrics not allowed")),
            NamespaceUsage::Unknown => (String::new(), Some("metrics unavailable")),
        };
        if amount(requests) > 0 {
            return Self {
                text: format!("{used} / {}", display(requests)),
                hover: metrics_hint,
            };
        }
        let hover = match row.usage {
            NamespaceUsage::Current(_) => "no requests",
            NamespaceUsage::NotInstalled => "metrics-server is not installed\nno requests",
            NamespaceUsage::Forbidden => "metrics not allowed\nno requests",
            NamespaceUsage::Unknown => "metrics unavailable\nno requests",
        };
        Self {
            text: used,
            hover: Some(hover),
        }
    }
}

pub(super) fn sorted(
    rows: &Arc<[u32]>,
    all: &[Arc<Row>],
    summary: &NamespaceSummary,
    role: ColumnRole,
    descending: bool,
) -> Arc<[u32]> {
    // The pair of measurements is ordered by usage when reported, with requests breaking ties.
    // Without usage, requests still give a meaningful order. Unavailable cells stay at the end.
    let key = |i: u32| {
        let row = summary.row(&all[i as usize].name);
        match role {
            ColumnRole::NamespaceProblems => row.problems.map(|count| (count, 0)),
            ColumnRole::NamespacePods => row.pods.map(|count| (count, 0)),
            ColumnRole::NamespaceCpu => resource_key(row, |u| u.cpu.nanos()),
            ColumnRole::NamespaceMemory => resource_key(row, |u| u.memory.bytes()),
            _ => None,
        }
    };
    let mut sorted = rows.to_vec();
    sorted.sort_by_cached_key(|&i| {
        let value = key(i);
        (
            value.is_none(),
            value.map(|(first, second)| {
                if descending {
                    (u64::MAX - first, u64::MAX - second)
                } else {
                    (first, second)
                }
            }),
        )
    });
    sorted.into()
}

fn resource_key(row: NamespaceRow, amount: impl Fn(Usage) -> u64) -> Option<(u64, u64)> {
    let requested = amount(row.requests?);
    let primary = match row.usage {
        NamespaceUsage::Current(used) => amount(used),
        _ => requested,
    };
    Some((primary, requested))
}

pub(super) fn fit_widths(
    widths: &mut [usize],
    columns: &[Column],
    rows: &[Arc<Row>],
    summary: &NamespaceSummary,
) {
    for (column, width) in columns.iter().zip(widths) {
        if column.role.is_namespace_aggregate() {
            let widest = rows
                .iter()
                .filter_map(|row| NamespaceCell::of(column.role, summary.row(&row.name)))
                .map(|cell| cell.text.len())
                .max()
                .unwrap_or_default();
            *width = widest.max(*width);
        }
    }
}
