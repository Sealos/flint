use std::sync::Arc;

use flint_core::metrics::{ContainerMetrics, MetricsError, PodMetrics, Usage};
use flint_core::namespace_summary::{NamespaceRequests, NamespaceSummary, ProblemRead};
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::telemetry::{PodKey, UsageRead};
use flint_core::{
    Cell, Column, ColumnRole, ColumnType, KindId, KindSnapshot, NamespaceLimit, Row, SyncState,
    namespace_columns,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

use super::tests::{WAIT, core, hover_cell, open_kind_remembered};
use super::{Remembered, ResourceList};

fn row(name: &str, namespace: Option<&str>, cells: Vec<Cell>) -> Arc<Row> {
    Arc::new(Row {
        uid: name.into(),
        name: name.into(),
        namespace: namespace.map(Arc::from),
        resource_version: "".into(),
        generation: None,
        created: None,
        labels: Box::new([]),
        controller_owner: None,
        cells: cells.into_boxed_slice(),
    })
}

fn usage(cpu: &str, memory: &str) -> Usage {
    Usage {
        cpu: cpu.parse().unwrap(),
        memory: memory.parse().unwrap(),
    }
}

fn metrics(namespace: &str, amount: Usage) -> (PodKey, flint_core::metrics::PodSample) {
    let metric = PodMetrics {
        namespace: namespace.into(),
        name: "pod".into(),
        timestamp: None,
        window: None,
        containers: vec![ContainerMetrics {
            name: "container".into(),
            usage: amount,
        }],
    };
    ((namespace.into(), "pod".into()), metric.sample())
}

fn summary(metrics: UsageRead<PodKey, flint_core::metrics::PodSample>) -> NamespaceSummary {
    let pods = Arc::new(KindSnapshot {
        columns: vec![Column::synthetic(
            "Status",
            ColumnType::String,
            ColumnRole::Value,
        )]
        .into(),
        rows: vec![
            row(
                "pod",
                Some("active"),
                vec![Cell::Text("CrashLoopBackOff".into())],
            ),
            row(
                "pod",
                Some("unrequested"),
                vec![Cell::Text("Running".into())],
            ),
        ],
        limited_to: Some(Arc::new(NamespaceLimit {
            listed: vec!["active".into(), "unrequested".into()],
            revisions: vec![1, 1],
            current: vec![true, true],
            ..Default::default()
        })),
        state: SyncState::Synced,
        ..Default::default()
    });
    let requests = NamespaceRequests::for_tests(
        false,
        [
            ("active", usage("500m", "128Mi")),
            ("unrequested", Usage::default()),
        ],
    );
    let crashing = Problem {
        id: ProblemId {
            cluster: Arc::from("cluster"),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "active".into(),
                pod: "pod".into(),
                pod_uid: Some("pod".into()),
                container: "app".into(),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    };
    NamespaceSummary::of(
        &pods,
        &ProblemRead::for_tests(vec![crashing], Vec::new(), Vec::new()),
        Arc::new(requests),
        &metrics,
    )
}

async fn wait_for_cell(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    list: &Entity<ResourceList>,
    name: &str,
    column: &str,
    text: &str,
) {
    cx.wait_for(window, WAIT, |window, cx| {
        window.try_find(format!("row-{name}")).is_some()
            && list.read(cx).view_state().rows.iter().any(|row| {
                row.name == name
                    && row
                        .cells_by_column
                        .get(column)
                        .is_some_and(|cell| cell == text)
            })
    })
    .await;
}

#[gpui_kit::test]
async fn namespace_cells_show_values_missing_metrics_and_coverage(cx: &mut TestAppContext) {
    let (core, _directory) = core();
    let (window, list) = open_kind_remembered(
        cx,
        core,
        ("", "namespaces", "Namespace"),
        "Namespaces",
        1100.,
        Remembered::default(),
    );
    let columns = [Column::synthetic(
        "Name",
        ColumnType::String,
        ColumnRole::Name,
    )]
    .into_iter()
    .chain(namespace_columns())
    .collect();
    let rows = ["active", "outside", "unrequested"]
        .map(|name| {
            row(
                name,
                None,
                vec![Cell::Name, Cell::Null, Cell::Null, Cell::Null, Cell::Null],
            )
        })
        .into();
    let snapshot = Arc::new(KindSnapshot {
        kind: KindId::namespaces(),
        columns,
        rows,
        version: 1,
        state: SyncState::Synced,
        ..Default::default()
    });
    list.update(cx, |list, cx| {
        list.set_snapshot(snapshot, cx);
        list.set_namespace_summary(
            summary(UsageRead::Current(Arc::new(
                [
                    metrics("active", usage("120m", "40Mi")),
                    metrics("unrequested", usage("20m", "4Mi")),
                ]
                .into(),
            ))),
            cx,
        );
    });
    wait_for_cell(cx, window, &list, "active", "CPU", "120m / 500m").await;
    cx.update(|cx| {
        let state = list.read(cx).view_state();
        assert_eq!(
            state
                .rows
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["active", "outside", "unrequested"]
        );
        assert_eq!(state.rows[0].cells_by_column["Memory"], "40Mi / 128Mi");
        assert_eq!(state.rows[0].cells_by_column["Problems"], "1");
        assert_eq!(state.rows[0].cells_by_column["Pods"], "1");
        for name in ["Problems", "Pods", "CPU", "Memory"] {
            assert_eq!(state.rows[1].cells_by_column[name], "unavailable");
        }
        assert_eq!(state.rows[2].cells_by_column["CPU"], "20m");
    });
    assert_eq!(
        hover_cell(cx, window, "active", "Problems"),
        ["failing pods and stalled workloads"]
    );
    assert_eq!(
        hover_cell(cx, window, "unrequested", "CPU"),
        ["no requests"]
    );

    cx.update_window(window, |_, window, cx| window.click("sort-CPU", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |_, cx| {
        list.read(cx)
            .view_state()
            .rows
            .iter()
            .map(|row| row.name.as_str())
            .eq(["active", "unrequested", "outside"])
    })
    .await;

    for (error, hint) in [
        (
            MetricsError::NotInstalled,
            "metrics-server is not installed",
        ),
        (
            MetricsError::Forbidden(flint_core::SafeErrorText::reduced("forbidden")),
            "metrics not allowed",
        ),
    ] {
        // Both errors blank the used part, so show a reading between them to see each one apply.
        list.update(cx, |list, cx| {
            list.set_namespace_summary(
                summary(UsageRead::Current(Arc::new(
                    [metrics("active", usage("120m", "40Mi"))].into(),
                ))),
                cx,
            )
        });
        wait_for_cell(cx, window, &list, "active", "CPU", "120m / 500m").await;
        list.update(cx, |list, cx| {
            list.set_namespace_summary(summary(UsageRead::Unavailable(error)), cx)
        });
        wait_for_cell(cx, window, &list, "active", "CPU", " / 500m").await;
        assert_eq!(hover_cell(cx, window, "active", "CPU"), [hint]);
        assert_eq!(
            hover_cell(cx, window, "unrequested", "Memory"),
            [format!("{hint}\nno requests")]
        );
    }
    cx.update_window(window, |_, window, cx| window.click("row-active", cx))
        .unwrap();
    cx.update(|cx| {
        assert!(
            list.read(cx)
                .view_state()
                .rows
                .iter()
                .any(|row| row.name == "active" && row.selected)
        );
    });
}
