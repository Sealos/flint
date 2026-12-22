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
use super::list_model::Tone;
use super::list_usage::{cpu_text, memory_text};

const UNAVAILABLE: &str = "unavailable";
const REQUESTS_UNREAD: &str =
    "pod requests are loading or could not be read\nusage may not cover every running pod";
/// Before a sum that leaves running pods out.
const AT_LEAST: &str = "≥ ";

/// How an aggregate cell is coloured: a count of problems stands out, and a value that is not
/// known recedes.
pub(super) fn tone(role: ColumnRole, text: &str) -> Option<Tone> {
    if !role.is_namespace_aggregate() {
        None
    } else if text == UNAVAILABLE {
        Some(Tone::Muted)
    } else if role == ColumnRole::NamespaceProblems && text != "0" {
        Some(Tone::Warning)
    } else {
        None
    }
}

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
    pub hover: Option<String>,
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
        let (used, metrics_hint) = match row.usage {
            NamespaceUsage::Current(used) => (Some(display(used)), None),
            NamespaceUsage::Partial {
                used,
                sampled,
                running,
            } => (
                Some(format!("{AT_LEAST}{}", display(used))),
                Some(format!("usage from {sampled} of {running} running pods")),
            ),
            NamespaceUsage::NotInstalled => {
                (None, Some("metrics-server is not installed".to_owned()))
            }
            NamespaceUsage::Forbidden => (None, Some("metrics not allowed".to_owned())),
            NamespaceUsage::Unknown => (None, Some("metrics unavailable".to_owned())),
        };
        let Some(requests) = row.requests else {
            return match used {
                Some(used) => Self {
                    text: format!("{used} / {UNAVAILABLE}"),
                    hover: Some(REQUESTS_UNREAD.to_owned()),
                },
                None => Self {
                    text: UNAVAILABLE.to_owned(),
                    hover: None,
                },
            };
        };
        let used = used.unwrap_or_default();
        if amount(requests) > 0 {
            return Self {
                text: format!("{used} / {}", display(requests)),
                hover: metrics_hint,
            };
        }
        let hover = match metrics_hint {
            Some(hint) => format!("{hint}\nno requests"),
            None => "no requests".to_owned(),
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
    // Measured namespaces are ordered by usage, with requests breaking ties. Those without usage
    // follow, by requests: all of them while the cluster's metrics cannot be read. Unavailable
    // cells stay at the end.
    let measured = summary.metrics_current();
    let key = |i: u32| {
        let row = summary.row(&all[i as usize].name);
        match role {
            ColumnRole::NamespaceProblems => row.problems.map(|count| (0, count, 0)),
            ColumnRole::NamespacePods => row.pods.map(|count| (0, count, 0)),
            ColumnRole::NamespaceCpu => resource_key(row, measured, |u| u.cpu.nanos()),
            ColumnRole::NamespaceMemory => resource_key(row, measured, |u| u.memory.bytes()),
            _ => None,
        }
    };
    let mut sorted = rows.to_vec();
    sorted.sort_by_cached_key(|&i| {
        let value = key(i);
        (
            value.is_none(),
            value.map(|(group, first, second)| {
                if descending {
                    (group, u64::MAX - first, u64::MAX - second)
                } else {
                    (group, first, second)
                }
            }),
        )
    });
    sorted.into()
}

/// The group a namespace sorts in, then what it sorts by within it.
fn resource_key(
    row: NamespaceRow,
    measured: bool,
    amount: impl Fn(Usage) -> u64,
) -> Option<(u8, u64, u64)> {
    let requested = row.requests.map(&amount);
    match row.usage {
        NamespaceUsage::Current(used) | NamespaceUsage::Partial { used, .. } => {
            Some((0, amount(used), requested.unwrap_or_default()))
        }
        _ => requested.map(|requested| (u8::from(measured), requested, requested)),
    }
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
