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
use k8s_openapi::jiff::{SignedDuration, Timestamp};

use super::list_model::{CellStyle, RowFlags, Tone};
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
        timestamp: Some(Timestamp::from_second(1030).unwrap()),
        window: Some(SignedDuration::from_secs(30)),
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
    )
    .with_running("active", &[("pod", 0)])
    .with_running("unrequested", &[("pod", 0)]);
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

#[gpui_kit::test]
async fn partial_usage_is_marked_and_unmeasured_namespaces_sort_after_measured(
    cx: &mut TestAppContext,
) {
    let (core, _directory) = core();
    let (window, list) = open_kind_remembered(
        cx,
        core,
        ("", "namespaces", "Namespace"),
        "Namespaces",
        1100.,
        Remembered::default(),
    );
    let namespaces = ["measured", "partial", "unmeasured", "unread"];
    let pods = Arc::new(KindSnapshot {
        rows: namespaces.map(|ns| row("pod", Some(ns), Vec::new())).into(),
        limited_to: Some(Arc::new(NamespaceLimit {
            listed: namespaces.map(str::to_owned).into(),
            revisions: vec![1; 4],
            current: vec![true; 4],
            ..Default::default()
        })),
        state: SyncState::Synced,
        ..Default::default()
    });
    // "unread" has no requests: its pods' specs could not be listed.
    let requests = NamespaceRequests::for_tests(
        false,
        [
            ("measured", usage("500m", "128Mi")),
            ("partial", usage("500m", "128Mi")),
            ("unmeasured", usage("5", "8Gi")),
        ],
    )
    .with_running("measured", &[("pod", 0)])
    .with_running("partial", &[("pod", 0), ("silent", 0)])
    .with_running("unmeasured", &[("pod", 0)]);
    let samples = [
        metrics("measured", usage("120m", "40Mi")),
        metrics("partial", usage("20m", "4Mi")),
        metrics("unread", usage("300m", "4Mi")),
    ];
    let summary = NamespaceSummary::of(
        &pods,
        &ProblemRead::for_tests(Vec::new(), Vec::new(), Vec::new()),
        Arc::new(requests),
        &UsageRead::Current(Arc::new(samples.into())),
    );
    let columns = [Column::synthetic(
        "Name",
        ColumnType::String,
        ColumnRole::Name,
    )]
    .into_iter()
    .chain(namespace_columns())
    .collect();
    let snapshot = Arc::new(KindSnapshot {
        kind: KindId::namespaces(),
        columns,
        rows: namespaces
            .map(|name| {
                row(
                    name,
                    None,
                    vec![Cell::Name, Cell::Null, Cell::Null, Cell::Null, Cell::Null],
                )
            })
            .into(),
        version: 1,
        state: SyncState::Synced,
        ..Default::default()
    });
    list.update(cx, |list, cx| {
        // The list's own follow of the unknown cluster would replace the summary whenever the
        // core answered it.
        list._namespace_watch = gpui_kit::Task::ready(());
        list.set_snapshot(snapshot, cx);
        list.set_namespace_summary(summary, cx);
    });
    wait_for_cell(cx, window, &list, "partial", "CPU", "≥ 20m / 500m").await;
    assert_eq!(
        hover_cell(cx, window, "partial", "CPU"),
        ["usage from 1 of 2 running pods"]
    );
    wait_for_cell(cx, window, &list, "unread", "CPU", "≈ 300m / unavailable").await;
    assert_eq!(
        hover_cell(cx, window, "unread", "CPU"),
        ["may miss running pods or include finished ones\n\
          pod requests are loading or could not be read"]
    );
    wait_for_cell(cx, window, &list, "unmeasured", "CPU", " / 5000m").await;
    assert_eq!(
        hover_cell(cx, window, "unmeasured", "CPU"),
        ["the running pod is not measured yet"]
    );

    // Descending, then ascending: "unmeasured" requests the most and stays last in both.
    for order in [
        ["measured", "partial", "unread", "unmeasured"],
        ["partial", "measured", "unread", "unmeasured"],
    ] {
        cx.update_window(window, |_, window, cx| window.click("sort-CPU", cx))
            .unwrap();
        cx.wait_for(window, WAIT, |_, cx| {
            list.read(cx)
                .view_state()
                .rows
                .iter()
                .map(|row| row.name.as_str())
                .eq(order)
        })
        .await;
    }
}

#[test]
fn a_problem_count_stands_out_and_an_unknown_value_recedes() {
    let tone = |name: &str, text: &str| {
        let column = namespace_columns()
            .into_iter()
            .find(|column| &*column.name == name)
            .unwrap();
        let flags = RowFlags {
            health: true,
            ..Default::default()
        };
        CellStyle::<String>::of(&column, || text.to_owned(), 200., flags).tone
    };
    assert_eq!(tone("Problems", "5"), Tone::Warning);
    assert_eq!(tone("Problems", "0"), Tone::Normal);
    assert_eq!(tone("Problems", "unavailable"), Tone::Muted);
    assert_eq!(tone("CPU", "unavailable"), Tone::Muted);
    assert_eq!(tone("Pods", "5"), Tone::Normal);
}

// The mark before a partial sum is one character of three bytes: the column is sized by characters.
#[test]
fn a_column_is_as_wide_as_the_characters_of_its_widest_cell() {
    let requests = NamespaceRequests::for_tests(true, [("demo", usage("500m", "128Mi"))])
        .with_running("demo", &[("pod", 0), ("silent", 0)]);
    let pods = Arc::new(KindSnapshot {
        rows: vec![row("pod", Some("demo"), Vec::new())].into(),
        state: SyncState::Synced,
        ..Default::default()
    });
    let samples = [metrics("demo", usage("120m", "40Mi"))];
    let summary = NamespaceSummary::of(
        &pods,
        &ProblemRead::default(),
        Arc::new(requests),
        &UsageRead::Current(Arc::new(samples.into())),
    );
    let columns: Vec<Column> = namespace_columns()
        .into_iter()
        .filter(|column| column.name == "CPU".into())
        .collect();
    let mut widths = [0];
    let rows = [row("demo", None, Vec::new())];
    super::list_namespaces::fit_widths(&mut widths, &columns, &rows, &summary);
    assert_eq!(widths, ["≥ 120m / 500m".chars().count()]);
}
