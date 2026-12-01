//! view tests for flint's workload ready column.

use std::sync::Arc;

use flint_core::replicas::{ReplicaFacts, ReplicaKind, UpdateMode};
use flint_core::{Cell, Column, ColumnRole, ColumnType, KindId, KindSnapshot, Row, SyncState};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, Point, TestAppContext};

use super::tests::{WAIT, core, hover_cell, hover_tooltip, open_kind_remembered, painted_texts};
use super::{Remembered, ResourceList, SortSpec};

fn kind_parts(kind: ReplicaKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        ReplicaKind::ReplicaSet => ("apps", "replicasets", "ReplicaSet"),
        ReplicaKind::ReplicationController => {
            ("", "replicationcontrollers", "ReplicationController")
        }
        ReplicaKind::Deployment => ("apps", "deployments", "Deployment"),
        ReplicaKind::StatefulSet => ("apps", "statefulsets", "StatefulSet"),
        ReplicaKind::DaemonSet => ("apps", "daemonsets", "DaemonSet"),
    }
}

pub(super) fn snapshot(
    cluster: &str,
    kind: ReplicaKind,
    rows: &[(&str, &str, ReplicaFacts)],
) -> Arc<KindSnapshot> {
    let (group, plural, _) = kind_parts(kind);
    let mut rows: Vec<_> = rows
        .iter()
        .map(|&(namespace, name, ref facts)| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: name.into(),
                namespace: Some(namespace.into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: None,
                labels: Box::new([]),
                cells: Box::new([
                    Cell::Name,
                    Cell::Namespace,
                    Cell::Replicas(Box::new(facts.clone())),
                ]),
            })
        })
        .collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Arc::new(KindSnapshot {
        cluster: cluster.into(),
        kind: KindId::new(group, plural),
        namespaced: true,
        columns: vec![
            Column::synthetic("Name", ColumnType::String, ColumnRole::Name),
            Column::synthetic("Namespace", ColumnType::String, ColumnRole::Namespace),
            Column {
                description: "Ready replicas and rollout status".into(),
                ..Column::synthetic("Ready", ColumnType::Other, ColumnRole::Ready)
            },
        ]
        .into(),
        rows,
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    })
}

fn assert_dot(cx: &mut TestAppContext, window: AnyWindowHandle, row: &'static str) {
    cx.update_window(window, |_, window, _| {
        assert!(window.within(row).try_find("ready-dot").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn ready_cells_show_workload_health_text_and_details(cx: &mut TestAppContext) {
    use ReplicaKind::*;

    let cases = [
        (
            ReplicaFacts::from_cells(ReplicaSet, 1, 2, 3),
            "1/2 · 3 current",
            "amber",
            "none",
            None,
        ),
        (
            ReplicaFacts::from_cells(ReplicationController, 4, 3, 4),
            "4/3 · 4 current",
            "green",
            "none",
            None,
        ),
        (
            ReplicaFacts {
                updated: Some(1),
                available: Some(1),
                stuck: Some("deployment exceeded its progress deadline".into()),
                ..ReplicaFacts::from_cells(Deployment, 1, 3, 3)
            },
            "1/3 stuck",
            "red",
            "stuck",
            Some("1 up-to-date\n1 available\ndeployment exceeded its progress deadline"),
        ),
        (
            ReplicaFacts {
                updated: Some(0),
                paused: true,
                ..ReplicaFacts::from_cells(Deployment, 0, 3, 3)
            },
            "0/3 paused",
            "red",
            "paused",
            Some("0 up-to-date\npaused"),
        ),
        (
            ReplicaFacts {
                update: UpdateMode::Partitioned,
                updated: Some(1),
                ..ReplicaFacts::from_cells(StatefulSet, 3, 3, 3)
            },
            "3/3",
            "green",
            "partitioned",
            Some("partitioned"),
        ),
        (
            ReplicaFacts {
                update: UpdateMode::OnDelete,
                updated: Some(1),
                ..ReplicaFacts::from_cells(DaemonSet, 2, 3, 3)
            },
            "2/3",
            "amber",
            "on delete",
            Some("on delete"),
        ),
        (
            ReplicaFacts::from_cells(ReplicaSet, 0, 0, 0),
            "0/0",
            "grey",
            "none",
            None,
        ),
    ];
    let (core, _dir) = core();
    for (facts, text, health, rollout, details) in cases {
        let kind = facts.kind;
        let (_, _, title) = kind_parts(kind);
        let (window, list) = open_kind_remembered(
            cx,
            core.clone(),
            kind_parts(kind),
            title,
            900.,
            Remembered::default(),
        );
        let data = snapshot("test", kind, &[("demo", "web", facts)]);
        list.update(cx, |list, cx| list.set_snapshot(data, cx));
        cx.wait_for(window, WAIT, |window, _| {
            window.try_find("row-uid-web").is_some()
        })
        .await;

        assert_dot(cx, window, "row-uid-web");
        assert!(painted_texts(cx, window).iter().any(|shown| shown == text));
        let shown = list.read_with(cx, |list, _| list.view_state());
        let row = &shown.rows[0];
        assert_eq!(row.cells_by_column["Ready"], text);
        assert_eq!(row.dimmed, health == "grey");
        assert_eq!(
            serde_json::to_value(row).unwrap()["ready"],
            serde_json::json!({"health": health, "rollout": rollout}),
        );
        let tips = hover_cell(cx, window, "uid-web", "Ready");
        if let Some(details) = details {
            assert!(tips.contains(&format!("{text}\n{details}")), "{tips:?}");
        } else {
            assert!(tips.is_empty(), "{tips:?}");
        }
        if health == "grey" {
            click(cx, window, "row-uid-web");
            let shown = list.read_with(cx, |list, _| list.view_state());
            assert!(shown.rows[0].selected && shown.rows[0].dimmed);
        }
    }
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, window, cx| window.click(id, cx))
        .unwrap();
}

async fn expect_sort(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    list: &Entity<ResourceList>,
    column: Option<usize>,
    names: &[&str],
) {
    cx.wait_for(window, WAIT, |_, cx| {
        let list = list.read(cx);
        list.drawn_sort_column() == column
            && list
                .view_state()
                .rows
                .iter()
                .map(|r| r.name.as_str())
                .eq(names.iter().copied())
    })
    .await;
}

#[gpui_kit::test]
async fn ready_header_sorts_by_health_share_and_identity_and_filter_matches_rollout(
    cx: &mut TestAppContext,
) {
    let kind = ReplicaKind::Deployment;
    let facts = |ready, desired| ReplicaFacts::from_cells(kind, ready, desired, desired);
    let data = snapshot(
        "test",
        kind,
        &[
            ("a", "grey", facts(0, 0)),
            ("a", "green", facts(3, 3)),
            ("a", "a-surge", facts(4, 3)),
            ("a", "z-half", facts(1, 2)),
            ("a", "zz-half", facts(2, 4)),
            ("b", "a-half", facts(1, 2)),
            ("a", "quarter", facts(1, 4)),
            ("a", "red-zero", facts(0, 3)),
            (
                "a",
                "red-stuck",
                ReplicaFacts {
                    stuck: Some("deadline".into()),
                    ..facts(1, 3)
                },
            ),
            (
                "a",
                "starting",
                ReplicaFacts {
                    updated: Some(0),
                    ..facts(0, 3)
                },
            ),
        ],
    );
    let (core, _dir) = core();
    let (window, list) = open_kind_remembered(
        cx,
        core,
        kind_parts(kind),
        "Deployments",
        900.,
        Remembered::default(),
    );
    list.update(cx, |list, cx| list.set_snapshot(data, cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-starting").is_some()
    })
    .await;
    assert_dot(cx, window, "row-uid-starting");
    assert!(
        painted_texts(cx, window)
            .iter()
            .any(|shown| shown == "0/3 ↻ rolling out")
    );

    click(cx, window, "sort-Ready");
    expect_sort(
        cx,
        window,
        &list,
        Some(2),
        &[
            "red-zero",
            "red-stuck",
            "starting",
            "quarter",
            "z-half",
            "zz-half",
            "a-half",
            "green",
            "a-surge",
            "grey",
        ],
    )
    .await;
    click(cx, window, "sort-Ready");
    expect_sort(
        cx,
        window,
        &list,
        Some(2),
        &[
            "grey",
            "a-surge",
            "green",
            "z-half",
            "zz-half",
            "a-half",
            "quarter",
            "starting",
            "red-stuck",
            "red-zero",
        ],
    )
    .await;

    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("rolling out", cx);
    })
    .unwrap();
    expect_sort(cx, window, &list, Some(2), &["starting"]).await;
}

#[gpui_kit::test]
async fn wide_ready_headers_have_distinct_ids_tooltips_and_remembered_sorts(
    cx: &mut TestAppContext,
) {
    let kind = ReplicaKind::ReplicaSet;
    let facts = |ready, desired| ReplicaFacts::from_cells(kind, ready, desired, desired);
    let mut data = snapshot(
        "test",
        kind,
        &[
            ("demo", "amber", facts(1, 2)),
            ("demo", "down", facts(0, 2)),
            ("demo", "up", facts(3, 3)),
        ],
    );
    let expanded = Arc::make_mut(&mut data);
    let mut columns = expanded.columns.to_vec();
    columns.extend(["Desired", "Current", "Ready"].map(|name| Column {
        priority: 1,
        description: format!("Server {name} replicas").into(),
        ..Column::synthetic(name, ColumnType::Integer, ColumnRole::Value)
    }));
    expanded.columns = columns.into();
    for (row, (desired, ready)) in expanded.rows.iter_mut().zip([(2, 1), (2, 0), (3, 3)]) {
        let row = Arc::make_mut(row);
        let mut cells = row.cells.to_vec();
        cells.extend([Cell::Int(desired), Cell::Int(desired), Cell::Int(ready)]);
        row.cells = cells.into_boxed_slice();
    }

    let (core, _dir) = core();
    for (column, descending, active, default_order, wide_order) in [
        (
            "flint:ready",
            false,
            2,
            ["down", "amber", "up"],
            ["down", "amber", "up"],
        ),
        (
            "server:Ready",
            true,
            5,
            ["up", "amber", "down"],
            ["up", "amber", "down"],
        ),
    ] {
        let (window, list) = open_kind_remembered(
            cx,
            core.clone(),
            kind_parts(kind),
            "ReplicaSets",
            900.,
            Remembered {
                sort: Some(SortSpec {
                    column: column.into(),
                    descending,
                }),
                ..Remembered::default()
            },
        );
        list.update(cx, |list, cx| list.set_snapshot(data.clone(), cx));
        expect_sort(cx, window, &list, Some(2), &default_order).await;
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("sort-Ready-2").is_some());
            assert!(window.try_find("sort-Ready-5").is_none());
            assert!(window.try_find("sort-Desired").is_none());
            assert!(window.try_find("sort-Current").is_none());
        })
        .unwrap();

        click(cx, window, "toggle-wide");
        expect_sort(cx, window, &list, Some(active), &wide_order).await;
        let shown = list.read_with(cx, |list, _| list.view_state());
        assert_eq!(
            shown.columns,
            ["Name", "Namespace", "Ready", "Desired", "Current", "Ready"]
        );
        let amber = shown.rows.iter().find(|r| r.name == "amber").unwrap();
        assert_eq!(amber.cells, ["amber", "demo", "1/2", "2", "2", "1"]);
        // Flint's Ready, not the server's raw count drawn after it, is the cell for the header.
        assert_eq!(amber.cells_by_column["Ready"], "1/2");

        let other = if active == 2 { 5 } else { 2 };
        let (other_id, other_order) = if other == 2 {
            ("sort-Ready-2", ["down", "amber", "up"])
        } else {
            ("sort-Ready-5", ["up", "amber", "down"])
        };
        click(cx, window, other_id);
        expect_sort(cx, window, &list, Some(other), &other_order).await;

        for (id, description) in [
            ("sort-Ready-2", "Ready replicas and rollout status"),
            ("sort-Ready-5", "Server Ready replicas"),
        ] {
            let tips = hover_tooltip(cx, window, |window| {
                let header = window.find(id);
                assert_eq!(header.label(), Some("Ready"));
                let bounds = header.bounds();
                Point::new(
                    bounds.origin.x + bounds.size.width / 2.,
                    bounds.origin.y + bounds.size.height / 2.,
                )
            });
            assert!(tips.contains(&format!("Ready\n{description}")), "{tips:?}");
        }
    }
}

#[test]
fn flint_ready_wins_its_header_over_a_server_column_in_either_order() {
    use super::state::by_header;

    let entry = |cell: &str, ready| ("Ready".to_owned(), cell.to_owned(), ready);
    for entries in [
        vec![entry("1/2", true), entry("1", false)],
        vec![entry("1", false), entry("1/2", true)],
    ] {
        assert_eq!(by_header(entries.into_iter())["Ready"], "1/2");
    }
    let plain = [entry("a", false), entry("b", false)];
    assert_eq!(by_header(plain.into_iter())["Ready"], "b");
}
