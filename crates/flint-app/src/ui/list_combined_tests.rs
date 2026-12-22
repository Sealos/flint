//! View tests for the combined list, in a headless GPUI window, from fixture snapshots.

use std::sync::Arc;

use flint_core::combined::{
    CLUSTER_COLUMN_KEY, ColumnKey, CombinedMember, CombinedObjects, CombinedQuery, CombinedRowId,
};
use flint_core::replicas::{ReplicaFacts, ReplicaKind};
use flint_core::settings::{ClusterTag, SavedColumnWidths};
use flint_core::{Cell, Column, ColumnRole, ColumnType, KindId, KindSnapshot, Row, SyncState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};

use super::super::super::list_model::combined::{CombinedSource, EmptyState};
use super::super::super::view_state::ListState;
use super::{
    CombinedListEvent, CombinedResourceList, ObjectIdentity, ShowAllCombinedRows, compute_view,
    row_id,
};

fn column(name: &str, role: ColumnRole) -> Column {
    Column {
        name: name.into(),
        ty: ColumnType::String,
        format: "".into(),
        description: "".into(),
        priority: 0,
        role,
    }
}

/// A pods snapshot of `cluster` with one Value column, `value_column`. Rows are (name, value)
/// with a uid shared across clusters, so only the cluster tells two of one name apart.
fn snapshot(
    cluster: &str,
    value_column: &str,
    rows: &[(&str, &str)],
    state: SyncState,
) -> Arc<KindSnapshot> {
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name),
        column("Namespace", ColumnRole::Namespace),
        column(value_column, ColumnRole::Value),
    ]
    .into();
    let mut rows: Vec<Arc<Row>> = rows
        .iter()
        .map(|(name, value)| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: (*name).into(),
                namespace: Some("default".into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([Cell::Name, Cell::Namespace, Cell::Text((*value).into())]),
            })
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Arc::new(KindSnapshot {
        cluster: cluster.into(),
        kind: KindId::pods(),
        namespaced: true,
        columns,
        rows,
        state,
        version: 1,
        ..Default::default()
    })
}

fn member(snapshot: Arc<KindSnapshot>, name: &str, tag: Option<ClusterTag>) -> CombinedMember {
    CombinedMember {
        snapshot,
        display_name: name.to_owned(),
        tag,
    }
}

/// `prod` has Status and `staging` has Node; both hold a pod named `api`.
fn fixture() -> CombinedSource {
    CombinedSource::new(vec![
        member(
            snapshot(
                "ctx-prod",
                "Status",
                &[("api", "Running"), ("web", "Pending")],
                SyncState::Synced,
            ),
            "prod",
            Some(ClusterTag::Red),
        ),
        member(
            snapshot(
                "ctx-staging",
                "Node",
                &[("api", "node-1"), ("db", "node-2")],
                SyncState::Reconnecting { error: None },
            ),
            "staging",
            None,
        ),
    ])
    .unwrap()
}

fn open(
    cx: &mut TestAppContext,
    source: CombinedSource,
) -> (AnyWindowHandle, Entity<CombinedResourceList>) {
    open_with(cx, source, SavedColumnWidths::new())
}

fn open_with(
    cx: &mut TestAppContext,
    source: CombinedSource,
    saved: SavedColumnWidths,
) -> (AnyWindowHandle, Entity<CombinedResourceList>) {
    open_sized(cx, source, saved, 1000.)
}

fn open_sized(
    cx: &mut TestAppContext,
    source: CombinedSource,
    saved: SavedColumnWidths,
    width: f32,
) -> (AnyWindowHandle, Entity<CombinedResourceList>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::registry::init(cx);
    });
    let opened = cx.update(|cx| {
        let bounds = Bounds {
            origin: Point::default(),
            size: size(px(width), px(600.)),
        };
        let (window, list) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    CombinedResourceList::new("Pods".into(), source, Vec::new(), saved, window, cx)
                })
            },
        )
        .unwrap();
        window
            .update(cx, |_, window, cx| {
                let focus = list.read(cx).focus_handle().clone();
                window.focus(&focus, cx);
            })
            .unwrap();
        (window, list)
    });
    cx.run_until_parked();
    opened
}

#[gpui_kit::test]
async fn empty_combined_list_toolbar_tracks_pane_width(cx: &mut TestAppContext) {
    let source = CombinedSource::new(vec![member(
        snapshot("ctx-prod", "Status", &[], SyncState::Synced),
        "prod",
        None,
    )])
    .unwrap();
    let (window, list) = open(cx, source);
    super::super::tests::check_placeholder_toolbar(cx, window, |cx| list.read(cx).laid_out_width);
}

#[gpui_kit::test]
async fn combined_filter_placeholder_fits_beside_detail(cx: &mut TestAppContext) {
    let (window, list) = open_sized(cx, fixture(), SavedColumnWidths::new(), 400.);
    let filter = list.read_with(cx, |list, _| list.filter.clone());
    super::super::tests::check_narrow_filter(
        cx,
        window,
        filter,
        super::FILTER_TOOLTIP,
        "toggle-group-by-cluster",
    );
}

fn state(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>) -> ListState {
    cx.run_until_parked();
    list.read_with(cx, |list, _| list.view_state())
}

/// The rows as (cluster cell, name), in display order.
fn order(state: &ListState) -> Vec<(String, String)> {
    state
        .rows
        .iter()
        .map(|r| (r.cells_by_column["Cluster"].clone(), r.name.clone()))
        .collect()
}

fn pair(cluster: &str, name: &str) -> (String, String) {
    (cluster.to_owned(), name.to_owned())
}

fn key(key: &str) -> ColumnKey {
    ColumnKey {
        key: key.to_owned(),
        occurrence: 0,
    }
}

#[gpui_kit::test]
async fn problems_only_closes_a_selected_row_it_hides(cx: &mut TestAppContext) {
    use super::super::problems_tests::checked_with_pod;

    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-api");
    assert!(list.read_with(cx, |list, _| list.selected.is_some()));
    list.update(cx, |list, cx| {
        list.problems.toggle();
        list.set_problems(
            std::collections::HashMap::from([(
                "ctx-prod".to_owned(),
                checked_with_pod("web", "uid-web", &["uid-api"]),
            )]),
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(list.read_with(cx, |list, _| list.selected.clone()), None);
}

#[gpui_kit::test]
async fn problems_only_reconciles_the_selection_before_new_rows_land(cx: &mut TestAppContext) {
    use super::super::problems_tests::checked_with_pod;

    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-api");
    list.update(cx, |list, cx| {
        list.problems.toggle();
        list.set_problems(
            std::collections::HashMap::from([(
                "ctx-prod".to_owned(),
                checked_with_pod("web", "uid-web", &["uid-api"]),
            )]),
            cx,
        );
        assert_eq!(list.selected, None, "cleared before the new view lands");
    });
    // The hidden row is still drawn until the view lands, and cannot be chosen again.
    window
        .update(cx, |_, window, cx| {
            list.update(cx, |list, cx| {
                let id = CombinedRowId {
                    cluster: "ctx-prod".into(),
                    uid: "uid-api".into(),
                };
                let line =
                    super::model::line_of(&list.shown.list, &list.view, &id).expect("still drawn");
                list.select_line(line, window, cx);
                assert_eq!(list.selected, None);
            });
        })
        .unwrap();
}

#[gpui_kit::test]
async fn the_problems_toggle_does_nothing_for_a_kind_it_cannot_judge(cx: &mut TestAppContext) {
    let configmaps = |cluster: &str| {
        let mut shown = (*snapshot(cluster, "Data", &[("a", "1")], SyncState::Synced)).clone();
        shown.kind = KindId::new("", "configmaps");
        Arc::new(shown)
    };
    let source = CombinedSource::new(vec![
        member(configmaps("ctx-prod"), "prod", None),
        member(configmaps("ctx-staging"), "staging", None),
    ])
    .unwrap();
    let (window, list) = open(cx, source);
    assert!(!list.read_with(cx, |list, _| list.has_problem_filter()));
    window
        .update(cx, |_, window, cx| {
            list.update(cx, |list, cx| {
                list.on_problems(&super::ToggleCombinedProblems, window, cx);
            });
        })
        .unwrap();
    assert!(!list.read_with(cx, |list, _| list.problems.is_on()));
}

#[gpui_kit::test]
async fn problems_only_hides_checked_rows_and_keeps_an_unchecked_member(cx: &mut TestAppContext) {
    use super::super::problems::ClusterProblems;
    use super::super::problems_tests::checked_with_pod;

    let (_window, list) = open(cx, fixture());
    list.update(cx, |list, cx| {
        list.problems.toggle();
        list.set_problems(
            std::collections::HashMap::from([
                (
                    "ctx-prod".to_owned(),
                    checked_with_pod("web", "uid-web", &["uid-api"]),
                ),
                ("ctx-staging".to_owned(), ClusterProblems::unchecked()),
            ]),
            cx,
        );
    });
    let shown = state(cx, &list);
    assert_eq!(
        order(&shown),
        [
            pair("staging", "api"),
            pair("staging", "db"),
            pair("prod", "web"),
        ]
    );
    let note = shown
        .banners
        .iter()
        .find(|banner| banner.id == super::super::problems::UNCHECKED_BANNER)
        .expect("the unchecked member is named");
    assert!(note.text.contains("staging") && !note.text.contains("prod"));
}

#[gpui_kit::test]
async fn columns_are_the_union_with_blanks(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    let shown = state(cx, &list);
    assert_eq!(
        shown.columns,
        ["Cluster", "Name", "Namespace", "Status", "Node"]
    );
    let cell = |cluster: &str, name: &str, column: &str| {
        shown
            .rows
            .iter()
            .find(|r| r.id == row_id(cluster, &format!("uid-{name}")))
            .unwrap()
            .cells_by_column[column]
            .clone()
    };
    assert_eq!(cell("ctx-prod", "api", "Status"), "Running");
    assert_eq!(cell("ctx-prod", "api", "Node"), "");
    assert_eq!(cell("ctx-staging", "api", "Node"), "node-1");
    assert_eq!(cell("ctx-staging", "api", "Status"), "");

    // Drawn too: the tagged cluster's dot, and each row under its own id.
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("row-ctx-prod/uid-api").is_some());
        assert!(window.try_find("row-ctx-staging/uid-api").is_some());
        let prod = window.within("row-ctx-prod/uid-api");
        assert!(prod.try_find("cluster-tag-ctx-prod").is_some());
        let note = window.within("member-ctx-prod");
        assert!(note.try_find("cluster-tag-ctx-prod").is_some());
        assert!(window.try_find("cluster-tag-ctx-staging").is_none());
        assert!(window.try_find("member-ctx-staging").is_some());
    })
    .unwrap();
}

// A row is as wide as all its columns: automation presses the part inside this viewport, so
// the viewport is observed and each row is drawn inside it.
#[gpui_kit::test]
async fn rows_are_drawn_inside_the_observed_sideways_viewport(cx: &mut TestAppContext) {
    let (window, _list) = open(cx, fixture());
    cx.update_window(window, |_, window, _| {
        let viewport = window.try_find("list-hscroll").expect("observed viewport");
        let row = window.find("row-ctx-prod/uid-api");
        assert!(row.path().starts_with(viewport.path()), "{:?}", row.path());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn sorts_by_cluster_and_keeps_blanks_last(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    let cluster = key(CLUSTER_COLUMN_KEY);
    list.update(cx, |list, cx| list.toggle_sort(&cluster, cx));
    assert_eq!(
        order(&state(cx, &list)),
        [
            pair("prod", "api"),
            pair("prod", "web"),
            pair("staging", "api"),
            pair("staging", "db"),
        ]
    );
    list.update(cx, |list, cx| list.toggle_sort(&cluster, cx));
    let shown = state(cx, &list);
    assert_eq!(shown.rows[0].cells_by_column["Cluster"], "staging");
    assert!(shown.sort.as_ref().is_some_and(|s| s.descending));

    // Descending on Status: staging lacks it, so its rows stay last.
    let status = key("server:Status");
    list.update(cx, |list, cx| {
        list.toggle_sort(&status, cx);
        list.toggle_sort(&status, cx);
    });
    let names = order(&state(cx, &list));
    assert_eq!(names[0], pair("prod", "api"));
    assert_eq!(names[1], pair("prod", "web"));
    assert!(names[2..].iter().all(|(c, _)| c == "staging"));
}

#[gpui_kit::test]
async fn ready_follows_each_members_rows_and_sorts_across_members(cx: &mut TestAppContext) {
    use super::super::ready_tests::snapshot;
    use super::super::tests::hover_cell;

    let kind = ReplicaKind::Deployment;
    let facts = |ready, desired| ReplicaFacts::from_cells(kind, ready, desired, desired);
    let prod = snapshot(
        "ctx-prod",
        kind,
        &[("demo", "api", facts(3, 3)), ("demo", "zero", facts(0, 0))],
    );
    let staging = snapshot(
        "ctx-staging",
        kind,
        &[(
            "demo",
            "api",
            ReplicaFacts {
                updated: Some(0),
                ..facts(0, 3)
            },
        )],
    );
    let mut fallback = snapshot("ctx-fallback", kind, &[("demo", "api", facts(0, 0))]);
    let fallback_snapshot = Arc::make_mut(&mut fallback);
    fallback_snapshot.columns = fallback_snapshot.columns[..2].to_vec().into();
    Arc::make_mut(&mut fallback_snapshot.rows[0]).cells = Box::new([Cell::Name, Cell::Namespace]);

    let source = CombinedSource::new(vec![
        member(prod, "prod", None),
        member(staging, "staging", None),
        member(fallback, "fallback", None),
    ])
    .unwrap();
    let (window, list) = open(cx, source);
    let shown = state(cx, &list);
    for (cluster, name, text, ready, dimmed) in [
        ("ctx-prod", "api", "3/3", Some(("green", "none")), false),
        ("ctx-prod", "zero", "0/0", Some(("grey", "none")), true),
        (
            "ctx-staging",
            "api",
            "0/3 ↻ rolling out",
            Some(("amber", "rolling out")),
            false,
        ),
        ("ctx-fallback", "api", "", None, false),
    ] {
        let id = row_id(cluster, &format!("uid-{name}"));
        let row = shown.rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.cells_by_column["Ready"], text);
        assert_eq!(row.dimmed, dimmed);
        assert_eq!(
            row.ready
                .as_ref()
                .map(|state| (state.health, state.rollout)),
            ready
        );
        cx.update_window(window, |_, window, _| {
            assert_eq!(
                window.within(id).try_find("ready-dot").is_some(),
                ready.is_some()
            );
        })
        .unwrap();
    }

    click(cx, window, "sort-flint:ready-0");
    let shown = state(cx, &list);
    assert!(
        shown
            .sort
            .is_some_and(|s| s.column == "Ready" && !s.descending)
    );
    assert_eq!(
        order(&state(cx, &list)),
        [
            pair("staging", "api"),
            pair("prod", "api"),
            pair("prod", "zero"),
            pair("fallback", "api")
        ]
    );
    let tips = hover_cell(cx, window, "ctx-staging/uid-api", "flint:ready-0");
    assert!(
        tips.iter()
            .any(|tip| tip == "0/3 ↻ rolling out\n0 up-to-date\nrolling out")
    );

    click(cx, window, "sort-flint:ready-0");
    assert_eq!(
        order(&state(cx, &list)),
        [
            pair("prod", "zero"),
            pair("prod", "api"),
            pair("staging", "api"),
            pair("fallback", "api")
        ]
    );

    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("rolling out", cx);
    })
    .unwrap();
    assert_eq!(order(&state(cx, &list)), [pair("staging", "api")]);
}

#[gpui_kit::test]
async fn header_sort_cycles_start_with_the_columns_default(cx: &mut TestAppContext) {
    let pods = super::super::super::support_tests::pods(&[
        ("default", "api", 3),
        ("default", "db", 9),
        ("default", "web", 0),
    ]);
    let source = CombinedSource::new(vec![member(pods, "prod", None)]).unwrap();
    let (window, list) = open(cx, source);

    for (id, column, steps) in [
        (
            "sort-server:Restarts-0",
            "Restarts",
            [
                (Some(true), ["db", "api", "web"]),
                (Some(false), ["web", "api", "db"]),
                (None, ["api", "db", "web"]),
            ],
        ),
        (
            "sort-flint:name-0",
            "Name",
            [
                (Some(false), ["api", "db", "web"]),
                (Some(true), ["web", "db", "api"]),
                (None, ["api", "db", "web"]),
            ],
        ),
    ] {
        for (descending, names) in steps {
            click(cx, window, id);
            assert!(
                cx.update_window(window, |_, window, cx| {
                    list.read(cx).focus_handle().is_focused(window)
                })
                .unwrap()
            );
            let shown = state(cx, &list);
            assert_eq!(
                shown
                    .sort
                    .as_ref()
                    .map(|s| (s.column.as_str(), s.descending)),
                descending.map(|descending| (column, descending)),
            );
            assert!(shown.rows.iter().map(|r| r.name.as_str()).eq(names));
        }
    }
}

#[gpui_kit::test]
async fn filters_on_cluster(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    list.update(cx, |list, cx| list.toggle_cluster_filter("ctx-staging", cx));
    let shown = state(cx, &list);
    assert_eq!(
        order(&shown),
        [pair("staging", "api"), pair("staging", "db")]
    );
    assert_eq!(shown.count, "2 of 4");
    list.update(cx, |list, cx| list.toggle_cluster_filter("ctx-staging", cx));
    assert_eq!(state(cx, &list).shown, 4);
}

#[gpui_kit::test]
async fn groups_by_cluster_and_collapses(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    list.update(cx, |list, cx| list.set_group_by_cluster(true, cx));
    assert_eq!(
        order(&state(cx, &list)),
        [
            pair("prod", "api"),
            pair("prod", "web"),
            pair("staging", "api"),
            pair("staging", "db"),
        ]
    );
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("group-ctx-prod").is_some());
        assert!(window.try_find("group-ctx-staging").is_some());
    })
    .unwrap();

    list.update(cx, |list, cx| list.toggle_group("ctx-prod", cx));
    let shown = state(cx, &list);
    assert_eq!(
        order(&shown),
        [pair("staging", "api"), pair("staging", "db")]
    );
    // A collapsed group's rows still count as matching.
    assert_eq!(shown.shown, 4);
}

#[gpui_kit::test]
async fn a_row_resolves_to_its_own_cluster(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&list, move |_, event: &CombinedListEvent, _| {
            if let CombinedListEvent::Selected(id) = event {
                seen.lock().unwrap().push(id.clone());
            }
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("row-ctx-staging/uid-api", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let expected = CombinedRowId {
        cluster: "ctx-staging".into(),
        uid: "uid-api".into(),
    };
    assert_eq!(
        list.read_with(cx, |list, _| list.selected().cloned()),
        Some(expected.clone())
    );
    assert_eq!(*events.lock().unwrap(), [Some(expected)]);
    let shown = state(cx, &list);
    let selected: Vec<_> = shown.rows.iter().filter(|r| r.selected).collect();
    assert_eq!(
        selected.len(),
        1,
        "the other cluster's api stays unselected"
    );
    assert_eq!(selected[0].id, "row-ctx-staging/uid-api");
}

#[gpui_kit::test]
async fn a_selection_ends_only_when_its_own_cluster_drops_the_row(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("row-ctx-prod/uid-api", cx);
    })
    .unwrap();
    cx.run_until_parked();

    // Staging loses its `api`: prod's row of that name stays selected.
    let without_staging_api = CombinedSource::new(vec![
        member(
            snapshot(
                "ctx-prod",
                "Status",
                &[("api", "Running")],
                SyncState::Synced,
            ),
            "prod",
            None,
        ),
        member(
            snapshot("ctx-staging", "Node", &[("db", "n")], SyncState::Synced),
            "staging",
            None,
        ),
    ])
    .unwrap();
    list.update(cx, |list, cx| list.set_source(without_staging_api, cx));
    cx.run_until_parked();
    let selected = list.read_with(cx, |list, _| list.selected().cloned());
    assert_eq!(
        selected.map(|id| id.cluster.to_string()),
        Some("ctx-prod".into())
    );

    // A reconnecting cluster's missing row proves nothing.
    let reconnecting = CombinedSource::new(vec![member(
        snapshot(
            "ctx-prod",
            "Status",
            &[],
            SyncState::Reconnecting { error: None },
        ),
        "prod",
        None,
    )])
    .unwrap();
    list.update(cx, |list, cx| list.set_source(reconnecting, cx));
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.selected().is_some()));

    // Current and without it: gone. The selection stays, so its pane stays open marked gone,
    // and the list says so once.
    let gone = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = gone.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&list, move |_, event: &CombinedListEvent, _| match event {
            CombinedListEvent::SelectedGone(id) => seen.lock().unwrap().push(Some(id.clone())),
            CombinedListEvent::Selected(None) => seen.lock().unwrap().push(None),
            _ => {}
        })
    });
    let current = || {
        CombinedSource::new(vec![member(
            snapshot("ctx-prod", "Status", &[], SyncState::Synced),
            "prod",
            None,
        )])
        .unwrap()
    };
    list.update(cx, |list, cx| list.set_source(current(), cx));
    cx.run_until_parked();
    list.update(cx, |list, cx| list.set_source(current(), cx));
    cx.run_until_parked();
    let prod_api = CombinedRowId {
        cluster: "ctx-prod".into(),
        uid: "uid-api".into(),
    };
    assert_eq!(
        list.read_with(cx, |list, _| list.selected().cloned()),
        Some(prod_api.clone())
    );
    assert_eq!(*gone.lock().unwrap(), [Some(prod_api)]);

    // Its cluster leaves the set: nothing of it is shown, so the selection ends.
    let without_prod = CombinedSource::new(vec![member(
        snapshot("ctx-staging", "Node", &[("db", "n")], SyncState::Synced),
        "staging",
        None,
    )])
    .unwrap();
    list.update(cx, |list, cx| list.set_source(without_prod, cx));
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.selected().is_none()));
    assert_eq!(gone.lock().unwrap().last(), Some(&None));
}

/// A ReplicaSets snapshot of `cluster`: rows are (name, desired and current replicas, owned by
/// a Deployment).
fn replica_sets(cluster: &str, rows: &[(&str, i64, bool)]) -> Arc<KindSnapshot> {
    use flint_core::table::ControllerOwner;
    let int = |name: &str| Column {
        ty: ColumnType::Integer,
        ..column(name, ColumnRole::Value)
    };
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name),
        column("Namespace", ColumnRole::Namespace),
        int("Desired"),
        int("Current"),
    ]
    .into();
    let rows: Vec<Arc<Row>> = rows
        .iter()
        .map(|&(name, replicas, owned)| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: name.into(),
                namespace: Some("default".into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: owned.then(|| ControllerOwner {
                    group: "apps".into(),
                    kind: "Deployment".into(),
                    uid: "uid-deploy".into(),
                }),
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([
                    Cell::Name,
                    Cell::Namespace,
                    Cell::Int(replicas),
                    Cell::Int(replicas),
                ]),
            })
        })
        .collect();
    Arc::new(KindSnapshot {
        cluster: cluster.into(),
        kind: KindId::new("apps", "replicasets"),
        namespaced: true,
        columns,
        rows,
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    })
}

#[gpui_kit::test]
async fn a_set_list_hides_old_replica_set_revisions_like_a_single_cluster(cx: &mut TestAppContext) {
    let rows = [
        ("web-new", 2, true),
        ("web-old", 0, true),
        // Scaled to zero but owned by no Deployment: not an old revision.
        ("lone", 0, false),
    ];
    let source = CombinedSource::new(vec![
        member(replica_sets("ctx-prod", &rows), "prod", None),
        member(replica_sets("ctx-staging", &rows), "staging", None),
    ])
    .unwrap();
    let (window, list) = open(cx, source);
    let names = |state: &ListState| {
        let mut names: Vec<String> = state.rows.iter().map(|r| r.name.clone()).collect();
        names.sort();
        names
    };
    let shown = state(cx, &list);
    assert_eq!(names(&shown), ["lone", "lone", "web-new", "web-new"]);
    assert_eq!(list.read_with(cx, |list, _| list.old_revisions_hidden), 2);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("old-revisions-hidden").is_some());
    })
    .unwrap();

    // Show brings them back, as a search does.
    click(cx, window, "toggle-old-revisions");
    let shown = state(cx, &list);
    assert_eq!(shown.rows.len(), 6);
    click(cx, window, "toggle-old-revisions");
    assert_eq!(state(cx, &list).rows.len(), 4);
    list.update(cx, |list, cx| {
        list.query.text = "web".to_owned();
        list.recompute(cx);
    });
    assert_eq!(
        names(&state(cx, &list)),
        ["web-new", "web-new", "web-old", "web-old"]
    );
}

#[gpui_kit::test]
async fn a_selected_revision_that_becomes_old_is_hidden_and_deselected(cx: &mut TestAppContext) {
    let source = |replicas| {
        CombinedSource::new(vec![member(
            replica_sets("ctx-prod", &[("web-a", replicas, true), ("web-b", 1, true)]),
            "prod",
            None,
        )])
        .unwrap()
    };
    let (window, list) = open(cx, source(1));
    state(cx, &list);
    click(cx, window, "row-ctx-prod/uid-web-a");

    list.update(cx, |list, cx| list.set_source(source(0), cx));
    assert_eq!(state(cx, &list).rows.len(), 1);
    assert!(list.read_with(cx, |list, _| list.selected().is_none()));
    assert_eq!(list.read_with(cx, |list, _| list.old_revisions_hidden), 1);
}

#[gpui_kit::test]
async fn a_namespace_filter_with_no_rows_says_so(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["default".into()], cx)
    });
    assert_eq!(state(cx, &list).count, "4 of 4");
    list.update(cx, |list, cx| list.set_namespaces(vec!["other".into()], cx));
    let shown = state(cx, &list);
    assert_eq!(shown.shown, 0);
    assert_eq!(shown.count, "0 of 4");
    // Staging is reconnecting, so a match may be missing there.
    assert_eq!(shown.placeholder, Some("no_match_in_part"));
}

#[gpui_kit::test]
async fn an_unknown_cluster_is_not_called_empty(cx: &mut TestAppContext) {
    let failed = || SyncState::Reconnecting { error: None };
    let source = |prod: &[(&str, &str)], other: SyncState| {
        CombinedSource::new(vec![
            member(
                snapshot("ctx-prod", "Status", prod, SyncState::Synced),
                "prod",
                None,
            ),
            member(snapshot("ctx-staging", "Node", &[], other), "staging", None),
        ])
        .unwrap()
    };
    let (_window, list) = open(cx, source(&[], failed()));
    assert_eq!(state(cx, &list).placeholder, Some("failed"));

    list.update(cx, |list, cx| {
        list.set_source(source(&[], SyncState::Synced), cx)
    });
    assert_eq!(state(cx, &list).placeholder, Some("empty"));

    // Filtered to a loading cluster while another holds rows: still loading, not "no match".
    list.update(cx, |list, cx| {
        list.set_source(source(&[("api", "Running")], SyncState::Loading), cx);
        list.toggle_cluster_filter("ctx-staging", cx);
    });
    assert_eq!(state(cx, &list).placeholder, Some("loading"));
}

#[gpui_kit::test]
async fn a_server_column_named_cluster_keeps_the_row_identity(cx: &mut TestAppContext) {
    let source = CombinedSource::new(vec![member(
        snapshot(
            "ctx-prod",
            "Cluster",
            &[("api", "workload-a")],
            SyncState::Synced,
        ),
        "prod",
        None,
    )])
    .unwrap();
    let (_window, list) = open(cx, source);
    let shown = state(cx, &list);
    assert_eq!(shown.rows[0].cells_by_column["Cluster"], "prod");
    assert!(shown.rows[0].cells.contains(&"workload-a".to_owned()));
}

/// `snapshot`, listed namespace by namespace: `default` at `revision`, and `other` denied.
fn limited(snapshot: Arc<KindSnapshot>, listed: &[&str], revision: u64) -> Arc<KindSnapshot> {
    let mut limited = (*snapshot).clone();
    limited.revision = revision;
    limited.limited_to = Some(Arc::new(flint_core::NamespaceLimit {
        listed: listed.iter().map(|n| (*n).to_owned()).collect(),
        denied: vec!["other".into()],
        reason: "pods is forbidden".into(),
        revisions: vec![revision; listed.len()],
        unlisted: 0,
        ..Default::default()
    }));
    Arc::new(limited)
}

fn one(snapshot: Arc<KindSnapshot>) -> CombinedSource {
    CombinedSource::new(vec![member(snapshot, "prod", None)]).unwrap()
}

fn prod(rows: &[(&str, &str)]) -> Arc<KindSnapshot> {
    snapshot("ctx-prod", "Status", rows, SyncState::Synced)
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn a_limited_member_says_which_namespaces_it_covers(cx: &mut TestAppContext) {
    let (window, list) = open(
        cx,
        one(limited(prod(&[("api", "Running")]), &["default"], 3)),
    );
    let shown = state(cx, &list);
    let banner = shown
        .banners
        .iter()
        .find(|b| b.id == "list-limited-ctx-prod")
        .expect("the limited member's banner");
    assert!(banner.text.contains("default"), "{}", banner.text);
    assert!(banner.text.contains("other"), "{}", banner.text);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("member-limited-ctx-prod").is_some());
    })
    .unwrap();

    // No rows in what it covers is not "no rows".
    list.update(cx, |list, cx| {
        list.set_source(one(limited(prod(&[]), &["default"], 4)), cx)
    });
    cx.run_until_parked();
    let empty = list.read_with(cx, |list, _| list.empty_state());
    assert_eq!(
        empty,
        Some(super::super::super::list_model::combined::EmptyState::NoRowsListed)
    );
}

#[gpui_kit::test]
async fn a_selection_survives_until_its_namespace_is_listed_anew(cx: &mut TestAppContext) {
    let rows = [("api", "Running")];
    let (window, list) = open(cx, one(limited(prod(&rows), &["default"], 5)));
    click(cx, window, "row-ctx-prod/uid-api");
    // Selected and not judged gone; a gone one stays selected, its pane marked gone.
    let selected = |cx: &mut TestAppContext| {
        list.read_with(cx, |l, _| l.selected().is_some() && !l.selected_gone)
    };
    assert!(selected(cx));

    // Its namespace left the watch: the object may still exist.
    list.update(cx, |list, cx| {
        list.set_source(one(limited(prod(&[]), &["team-a"], 6)), cx)
    });
    cx.run_until_parked();
    assert!(selected(cx), "a namespace not listed proves nothing");

    // Published again from the same rows of its namespace.
    list.update(cx, |list, cx| {
        list.set_source(one(limited(prod(&[]), &["default"], 5)), cx)
    });
    cx.run_until_parked();
    assert!(selected(cx), "rows no newer than it was seen in");

    // Its own namespace was listed anew without it: gone.
    list.update(cx, |list, cx| {
        list.set_source(one(limited(prod(&[]), &["default"], 7)), cx)
    });
    cx.run_until_parked();
    assert!(!selected(cx));
    assert!(list.read_with(cx, |l, _| l.selected().is_some() && l.selected_gone));
}

#[gpui_kit::test]
async fn a_key_steps_from_the_selection_in_the_new_view(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    // Computed before the click, over a list where staging's rows come first.
    let reordered = CombinedSource::new(vec![
        member(
            snapshot("ctx-staging", "Node", &[("db", "n")], SyncState::Synced),
            "a-staging",
            None,
        ),
        member(
            prod(&[("api", "Running"), ("web", "Pending")]),
            "prod",
            None,
        ),
    ])
    .unwrap();
    let query = list.read_with(cx, |list, _| list.query.clone());
    let computed = super::compute_view(&reordered, &query, None, None, None, None, None, 0);
    click(cx, window, "row-ctx-prod/uid-web");

    let expected = CombinedRowId {
        cluster: "ctx-prod".into(),
        uid: "uid-web".into(),
    };
    let line = list.update(cx, |list, cx| {
        list.install(computed, reordered.clone(), None, false, cx);
        // Before the follow-up computation runs.
        let line = list.selected_line.expect("the selection's line");
        let flint_core::combined::CombinedLine::Row(at) = list.view.line(line).unwrap() else {
            panic!("not a row");
        };
        list.shown.list.row_id(at)
    });
    assert_eq!(line, Some(expected));
}

#[gpui_kit::test]
async fn a_chip_of_a_cluster_that_left_cannot_filter(cx: &mut TestAppContext) {
    let member_of = |cluster: &str, name: &str| {
        member(
            snapshot(cluster, "Status", &[("api", "x")], SyncState::Synced),
            name,
            None,
        )
    };
    let three = CombinedSource::new(vec![
        member_of("ctx-a", "a"),
        member_of("ctx-b", "b"),
        member_of("ctx-c", "c"),
    ])
    .unwrap();
    let two = CombinedSource::new(vec![member_of("ctx-a", "a"), member_of("ctx-b", "b")]).unwrap();
    let (_window, list) = open(cx, three);
    list.update(cx, |list, cx| {
        list.set_source(two, cx);
        // Its chip is still drawn until the new view lands.
        list.toggle_cluster_filter("ctx-c", cx);
        list.toggle_group("ctx-c", cx);
    });
    let shown = state(cx, &list);
    assert_eq!(shown.shown, 2);
    list.read_with(cx, |list, _| {
        assert!(list.query.clusters.is_empty());
        assert!(list.query.collapsed.is_empty());
    });
}

#[gpui_kit::test]
async fn the_filter_keys_move_between_filter_and_rows(cx: &mut TestAppContext) {
    use crate::ui::registry::{FocusFilter, FocusRows, SelectFromFilter};
    use gpui_kit::Focusable as _;

    let (window, list) = open(cx, fixture());
    let in_filter = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            list.read(cx).filter.focus_handle(cx).is_focused(window)
        })
        .unwrap()
    };
    let dispatch = |cx: &mut TestAppContext, action: Box<dyn gpui_kit::Action>| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_action(action, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };

    dispatch(cx, Box::new(FocusFilter));
    assert!(in_filter(cx));
    dispatch(cx, Box::new(FocusRows));
    assert!(!in_filter(cx));
    assert!(list.read_with(cx, |list, _| list.selected().is_none()));

    dispatch(cx, Box::new(FocusFilter));
    dispatch(cx, Box::new(SelectFromFilter));
    assert!(!in_filter(cx));
    assert!(list.read_with(cx, |list, _| list.selected().is_some()));

    assert!(list.read_with(cx, |list, cx| {
        list.filter
            .read(cx)
            .presentation()
            .placeholder()
            .contains('/')
    }));
    // The registry's keys reach them from inside the filter's input.
    let press = |cx: &mut TestAppContext, key: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.press(key, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    press(cx, "/");
    assert!(in_filter(cx));
    cx.update_window(window, |_, window, cx| window.input("web", cx))
        .unwrap();
    assert_eq!(state(cx, &list).count, "1 of 4");
    press(cx, "enter");
    assert_eq!(state(cx, &list).filter, "web");
    dispatch(cx, Box::new(FocusFilter));
    press(cx, "escape");
    assert!(in_filter(cx));
    let cleared = state(cx, &list);
    assert!(cleared.filter.is_empty());
    assert_eq!(cleared.count, "4");
    for key in ["escape", "enter", "down"] {
        dispatch(cx, Box::new(FocusFilter));
        assert!(in_filter(cx));
        press(cx, key);
        assert!(!in_filter(cx), "{key} returns to the rows");
    }
}

#[gpui_kit::test]
async fn a_list_is_loading_until_its_first_view(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::registry::init(cx);
    });
    let (_window, list) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| {
                CombinedResourceList::new(
                    "Pods".into(),
                    fixture(),
                    Vec::new(),
                    Default::default(),
                    window,
                    cx,
                )
            })
        })
        .unwrap()
    });
    let before = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(before.placeholder, Some("loading"));
    assert_eq!(before.count, "4");
    let after = state(cx, &list);
    assert_eq!(after.placeholder, None);
    assert_eq!(after.shown, 4);
}

#[gpui_kit::test]
async fn filtering_keeps_the_measured_widths(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    let widths = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        list.read_with(cx, |list, _| list.measured.as_ref().unwrap().widths.clone())
    };
    let first = widths(cx);
    list.update(cx, |list, cx| list.toggle_cluster_filter("ctx-prod", cx));
    assert!(
        Arc::ptr_eq(&first, &widths(cx)),
        "a filter does not measure"
    );
    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["default".into()], cx)
    });
    assert!(!Arc::ptr_eq(&first, &widths(cx)), "a new scope measures");
}

#[gpui_kit::test]
async fn a_member_that_is_not_current_gets_a_note(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    let shown = state(cx, &list);
    assert_eq!(shown.sync, "reconnecting");
    assert_eq!(shown.banners.len(), 1);
    assert_eq!(shown.banners[0].id, "list-member-ctx-staging");
    assert!(shown.banners[0].text.starts_with("staging:"));
}

fn only(cluster: &str, uid: &str) -> Arc<CombinedObjects> {
    let mut objects = CombinedObjects::default();
    objects.extend(cluster, [uid.to_owned()], []);
    Arc::new(objects)
}

#[gpui_kit::test]
async fn an_opening_filter_hides_the_earlier_rows_at_once(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    assert_eq!(state(cx, &list).rows.len(), 4);
    list.update(cx, |list, cx| {
        list.show_objects("failing pods".into(), only("ctx-prod", "uid-web"), cx);
        assert_eq!(list.view.line_count(), 0);
        assert_eq!(list.empty_state(), Some(EmptyState::Loading));
    });
    assert_eq!(order(&state(cx, &list)), [pair("prod", "web")]);
}

#[gpui_kit::test]
async fn ending_the_narrowing_cancels_the_pending_selection(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    window
        .update(cx, |_, window, cx| {
            list.update(cx, |list, cx| {
                list.show_objects("one pod".into(), only("ctx-staging", "uid-api"), cx);
                list.select_object(
                    ObjectIdentity {
                        cluster: "ctx-staging".into(),
                        namespace: Some("default".into()),
                        name: "api".into(),
                        uid: Some("uid-api".into()),
                    },
                    window,
                    cx,
                );
                list.on_show_all(&ShowAllCombinedRows, window, cx);
            });
        })
        .unwrap();
    assert_eq!(state(cx, &list).rows.len(), 4);
    assert!(list.read_with(cx, |list, _| list.selected().is_none()));
}

#[gpui_kit::test]
async fn a_result_for_an_earlier_filter_or_membership_is_discarded(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    cx.run_until_parked();
    let stale = |list: &CombinedResourceList| {
        let source = list.latest.clone();
        let query = CombinedQuery::default();
        (
            compute_view(&source, &query, None, None, None, None, None, 0),
            source,
            list.filter_revision,
        )
    };
    let (computed, source, revision) = list.read_with(cx, |list, _| stale(list));
    list.update(cx, |list, cx| {
        list.show_objects("failing pods".into(), only("ctx-prod", "uid-web"), cx);
        list.install_at(revision, computed, source, None, false, cx);
        assert_eq!(list.view.line_count(), 0, "an earlier filter's rows");
    });
    assert_eq!(order(&state(cx, &list)), [pair("prod", "web")]);

    let (computed, source, revision) = list.read_with(cx, |list, _| stale(list));
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("web", "Pending")])), cx);
        assert_ne!(list.filter_revision, revision);
        list.install_at(revision, computed, source, None, false, cx);
        assert!(list.view.line_count() <= 1, "an earlier membership's rows");
    });
    assert_eq!(order(&state(cx, &list)), [pair("prod", "web")]);
}

#[gpui_kit::test]
async fn a_dashboard_filter_suspends_the_search_and_collapsed_groups(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    list.update(cx, |list, cx| {
        list.query.text = "db".to_owned();
        list.set_group_by_cluster(true, cx);
        list.toggle_group("ctx-prod", cx);
    });
    cx.run_until_parked();
    list.update(cx, |list, cx| {
        list.show_objects("failing pods".into(), only("ctx-prod", "uid-web"), cx);
    });
    assert_eq!(order(&state(cx, &list)), [pair("prod", "web")]);
    cx.update_window(window, |_, window, cx| {
        list.update(cx, |list, cx| {
            list.on_show_all(&ShowAllCombinedRows, window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert_eq!(list.query.collapsed, ["ctx-prod"]);
        assert_eq!(list.query.text, "db");
        assert_eq!(list.view.matched(), 1);
    });
}

/// The widths in characters of the columns the list draws from, by header.
fn column_chars(list: &CombinedResourceList) -> Vec<(String, usize)> {
    list.shown
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| (column.name.to_string(), list.widths.chars(i, column)))
        .collect()
}

#[gpui_kit::test]
async fn a_set_list_opens_at_saved_widths_and_reports_the_fresh_measurement(
    cx: &mut TestAppContext,
) {
    let saved: SavedColumnWidths = [
        ("flint:name".to_owned(), 30),
        ("flint:namespace".to_owned(), 25),
    ]
    .into();
    let (_window, list) = open_with(cx, fixture(), saved.clone());
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&list, move |_, event: &CombinedListEvent, _| {
            if let CombinedListEvent::WidthsChanged { set, kind, widths } = event {
                seen.lock()
                    .unwrap()
                    .push((set.clone(), kind.clone(), widths.clone()));
            }
        })
    });
    // Grow-only: the measurement does not take the saved widths down while the list is open.
    cx.run_until_parked();
    let drawn = list.read_with(cx, |list, _| column_chars(list));
    let chars = |name: &str| drawn.iter().find(|(n, _)| n == name).unwrap().1;
    assert_eq!(chars("Name"), 30);
    assert_eq!(chars("Namespace"), 25);

    // What is reported is the fresh measurement, under the members' set key and the kind.
    list.update(cx, |list, cx| {
        list.switch_kind("Pods".into(), fixture(), SavedColumnWidths::new(), cx)
    });
    cx.run_until_parked();
    let events = events.lock().unwrap();
    let (set, kind, widths) = events.last().expect("the measurement is reported");
    assert_eq!(set, r#"["ctx-prod","ctx-staging"]"#);
    assert_eq!(*kind, KindId::pods());
    assert!(widths["flint:namespace"] < 25, "{widths:?}");
    assert!(widths.contains_key("flint:name"), "{widths:?}");
}

#[gpui_kit::test]
async fn switching_kind_starts_from_the_widths_saved_for_the_new_kind(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    cx.run_until_parked();
    let saved: SavedColumnWidths = [("flint:name".to_owned(), 33)].into();
    list.update(cx, |list, cx| {
        list.switch_kind("Pods".into(), fixture(), saved, cx)
    });
    let name = list.read_with(cx, |list, _| {
        column_chars(list)
            .into_iter()
            .find(|(name, _)| name == "Name")
            .unwrap()
            .1
    });
    assert_eq!(name, 33, "the first frame of the new kind");
}

// A member that left namespaces out past its cap says how many in its note and its banner, even
// when every namespace it tried was refused (#143).
#[test]
fn a_limited_member_counts_the_namespaces_it_left_out() {
    use super::super::super::list_model::combined::limited_note;
    let limit = |listed: &[&str]| flint_core::NamespaceLimit {
        listed: listed.iter().map(|n| (*n).to_owned()).collect(),
        denied: vec!["other".into()],
        reason: "pods is forbidden".into(),
        revisions: vec![1; listed.len()],
        unlisted: 4,
        ..Default::default()
    };
    assert_eq!(
        limited_note(&limit(&["demo"])),
        "only demo; 4 more namespaces not listed"
    );
    assert_eq!(
        limited_note(&limit(&[])),
        "no namespaces listed; 4 more namespaces not listed"
    );
    assert_eq!(
        super::limit_detail("Pods", &limit(&[])),
        "Could not list Pods in any namespace: pods is forbidden. 4 more namespaces were not \
         listed: select this cluster to pick the ones you need in its namespace filter."
    );
    // The set's header offers no namespace filter: the text never points at one there.
    assert!(super::limit_detail("Pods", &limit(&["demo"])).ends_with(
        "4 more namespaces were not listed: select this cluster to pick the ones you need in \
         its namespace filter."
    ));
}

#[test]
fn usage_sorts_the_members_raw_values_and_keeps_unknown_last_within_groups() {
    use crate::ui::list_combined_usage::MemberSources;
    use crate::ui::list_usage::UsageSource;
    use flint_core::combined::CombinedSort;
    use flint_core::metrics::{Cpu, Memory, Usage};

    let nodes = |cluster: &str, shown: &str| {
        let mut snap = snapshot(
            cluster,
            "Status",
            &[("same", "ok"), ("unknown", "ok"), ("zero", "ok")],
            SyncState::Synced,
        );
        Arc::make_mut(&mut snap).kind = KindId::new("", "nodes");
        member(snap, shown, None)
    };
    let measured = |cpu, memory| {
        let sample = |cpu, memory| Usage {
            cpu: Cpu::from_nanos(cpu),
            memory: Memory::from_bytes(memory),
        };
        UsageSource::Nodes(
            Arc::new(
                [
                    ("same".into(), sample(cpu, memory)),
                    ("zero".into(), sample(0, 0)),
                ]
                .into(),
            ),
            None,
        )
    };
    let members = vec![nodes("west", "B"), nodes("east", "A")];
    let sources: MemberSources = [
        ("west".into(), (measured(10, 9), Default::default())),
        ("east".into(), (measured(9, 10), Default::default())),
    ]
    .into();
    let source = CombinedSource::with_usage(members, &sources).unwrap();
    let order = |column, descending, grouped| {
        let query = CombinedQuery {
            sort: Some(CombinedSort {
                column: key(column),
                descending,
            }),
            group_by_cluster: grouped,
            ..Default::default()
        };
        let computed = compute_view(&source, &query, None, None, None, None, None, 100);
        computed
            .view
            .rows()
            .iter()
            .map(|&at| {
                let member = &source.list.members()[at.member()];
                format!(
                    "{}:{}",
                    member.display_name(),
                    source.list.row_info(at).unwrap().name
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        order("flint:cpu-usage", false, false),
        [
            "A:zero",
            "B:zero",
            "A:same",
            "B:same",
            "A:unknown",
            "B:unknown"
        ]
    );
    assert_eq!(
        order("flint:cpu-usage", true, false),
        [
            "B:same",
            "A:same",
            "A:zero",
            "B:zero",
            "A:unknown",
            "B:unknown"
        ]
    );
    assert_eq!(
        order("flint:memory-usage", true, false),
        [
            "A:same",
            "B:same",
            "A:zero",
            "B:zero",
            "A:unknown",
            "B:unknown"
        ]
    );
    assert_eq!(
        order("flint:memory-usage", false, true),
        [
            "A:zero",
            "A:same",
            "A:unknown",
            "B:zero",
            "B:same",
            "B:unknown"
        ]
    );
    assert_eq!(
        order("flint:memory-usage", true, true),
        [
            "A:same",
            "A:zero",
            "A:unknown",
            "B:same",
            "B:zero",
            "B:unknown"
        ]
    );
}

#[test]
fn missing_metrics_name_the_members_and_hide_columns_when_none_can_show_them() {
    use crate::ui::list_combined_usage::MemberSources;
    use crate::ui::list_usage::UsageSource;
    use flint_core::combined::CombinedCell;

    let members = ["a", "b"].map(|cluster| {
        member(
            snapshot(cluster, "Status", &[("same", "ok")], SyncState::Synced),
            &format!("shown-{cluster}"),
            None,
        )
    });
    let mut sources: MemberSources = [
        ("a".into(), (UsageSource::Unknown, Default::default())),
        ("b".into(), (UsageSource::NotInstalled, Default::default())),
    ]
    .into();
    let source = CombinedSource::with_usage(members.to_vec(), &sources).unwrap();
    let view = source.list.compute(&CombinedQuery::default(), 0);
    let col = source.list.column_index(&key("flint:cpu-usage")).unwrap();
    assert_eq!(
        source.cell(view.rows()[0], col, 0),
        CombinedCell::Value("—".into())
    );
    assert_eq!(
        source.cell(view.rows()[1], col, 0),
        CombinedCell::Value("—".into())
    );
    assert_eq!(
        source
            .usage_hover(view.rows()[1], flint_core::ColumnRole::CpuUsage)
            .as_deref(),
        Some("No metrics-server installed.")
    );
    assert_eq!(
        source.usage.hint.as_deref(),
        Some("No metrics-server on shown-b.")
    );

    sources.get_mut("a").unwrap().0 = UsageSource::NoFeed;
    let source = CombinedSource::with_usage(members.to_vec(), &sources).unwrap();
    assert!(source.list.column_index(&key("flint:cpu-usage")).is_none());
    assert!(
        source
            .list
            .column_index(&key("flint:memory-usage"))
            .is_none()
    );
    assert_eq!(
        source.usage.hint.as_deref(),
        Some("No metrics-server on shown-b. No CPU and memory readings from shown-a.")
    );
}

#[test]
fn unchanged_members_keep_their_usage_values() {
    use crate::ui::list_combined_usage::MemberSources;
    use crate::ui::list_usage::UsageSource;
    use flint_core::thresholds::Thresholds;

    let listed = |cluster: &str| {
        member(
            snapshot(cluster, "Status", &[("same", "ok")], SyncState::Synced),
            cluster,
            None,
        )
    };
    let mut members = vec![listed("a"), listed("b")];
    let sources: MemberSources = ["a", "b"]
        .map(|c| (c.into(), (UsageSource::Unknown, Thresholds::default())))
        .into();
    let first = CombinedSource::with_usage(members.clone(), &sources).unwrap();
    // Only b's rows changed: a's values are the ones already worked out.
    members[1] = listed("b");
    let next =
        CombinedSource::with_usage_after(members.clone(), &sources, Some(&first.usage)).unwrap();
    let values = |source: &CombinedSource, member: usize| {
        let view = source.list.compute(&CombinedQuery::default(), 0);
        source.usage_values(view.rows()[member]).unwrap().0.clone()
    };
    assert!(Arc::ptr_eq(&values(&first, 0), &values(&next, 0)));
    assert!(!Arc::ptr_eq(&values(&first, 1), &values(&next, 1)));

    // New readings of the same rows are worked out again.
    let mut sources = sources;
    sources.get_mut("a").unwrap().0 = UsageSource::Nodes(Default::default(), None);
    let read = CombinedSource::with_usage_after(members, &sources, Some(&next.usage)).unwrap();
    assert!(!Arc::ptr_eq(&values(&next, 0), &values(&read, 0)));
    assert!(Arc::ptr_eq(&values(&next, 1), &values(&read, 1)));
}

#[gpui_kit::test]
async fn an_old_revision_asked_for_by_name_is_shown_and_selected(cx: &mut TestAppContext) {
    let source = CombinedSource::new(vec![member(
        replica_sets("ctx-prod", &[("web-new", 2, true), ("web-old", 0, true)]),
        "prod",
        None,
    )])
    .unwrap();
    let (window, list) = open(cx, source);
    assert_eq!(state(cx, &list).rows.len(), 1);
    window
        .update(cx, |_, window, cx| {
            list.update(cx, |list, cx| {
                list.select_object(
                    ObjectIdentity {
                        cluster: "ctx-prod".into(),
                        namespace: Some("default".into()),
                        name: "web-old".into(),
                        uid: None,
                    },
                    window,
                    cx,
                );
                list.recompute(cx);
            });
        })
        .unwrap();
    assert_eq!(state(cx, &list).rows.len(), 2);
    assert_eq!(
        list.read_with(cx, |list, _| list.selected().map(|id| id.uid.to_string())),
        Some("uid-web-old".to_owned())
    );
}

#[gpui_kit::test]
async fn the_old_revision_toggle_is_only_on_replica_sets(cx: &mut TestAppContext) {
    let source = CombinedSource::new(vec![member(
        replica_sets("ctx-prod", &[("web-new", 2, true), ("web-old", 0, true)]),
        "prod",
        None,
    )])
    .unwrap();
    let (window, list) = open(cx, source);
    state(cx, &list);
    click(cx, window, "toggle-old-revisions");
    assert!(list.read_with(cx, |list, _| list.has_old_revisions_toggle()));
    list.update(cx, |list, cx| {
        list.switch_kind("Pods".into(), fixture(), SavedColumnWidths::new(), cx)
    });
    state(cx, &list);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("toggle-old-revisions").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn a_set_list_of_only_old_revisions_says_they_are_hidden(cx: &mut TestAppContext) {
    let source = CombinedSource::new(vec![member(
        replica_sets("ctx-prod", &[("web-a", 0, true), ("web-b", 0, true)]),
        "prod",
        None,
    )])
    .unwrap();
    let (window, list) = open(cx, source);
    let shown = state(cx, &list);
    assert!(shown.rows.is_empty());
    assert_eq!(list.read_with(cx, |list, _| list.old_revisions_hidden), 2);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("list-placeholder").is_some());
        assert!(window.try_find("toggle-old-revisions").is_some());
    })
    .unwrap();
    click(cx, window, "toggle-old-revisions");
    assert_eq!(state(cx, &list).rows.len(), 2);
}

// #1231: Problems and Wide toggles on a combined list expose their on/off state.
#[gpui_kit::test]
async fn combined_wide_and_problems_toggles_report_their_checked_state(cx: &mut TestAppContext) {
    let mut wide_snap = (*snapshot(
        "ctx-prod",
        "Status",
        &[("api", "Running")],
        SyncState::Synced,
    ))
    .clone();
    let mut cols = wide_snap.columns.to_vec();
    cols.push(Column {
        name: "Node".into(),
        ty: ColumnType::String,
        format: "".into(),
        description: "".into(),
        priority: 1,
        role: ColumnRole::Value,
    });
    wide_snap.columns = cols.into();
    wide_snap.rows = wide_snap
        .rows
        .iter()
        .map(|row| {
            let mut r = (**row).clone();
            let mut cells = r.cells.to_vec();
            cells.push(Cell::Text("node-1".into()));
            r.cells = cells.into_boxed_slice();
            Arc::new(r)
        })
        .collect();
    let source = CombinedSource::new(vec![member(Arc::new(wide_snap), "prod", None)]).unwrap();
    let (window, list) = open(cx, source);
    state(cx, &list);

    let checked = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).checked()
        })
        .unwrap()
    };
    assert_eq!(checked(cx, "toggle-wide"), Some(false));
    assert_eq!(checked(cx, "toggle-problems"), Some(false));

    click(cx, window, "toggle-wide");
    assert_eq!(checked(cx, "toggle-wide"), Some(true));
    assert_eq!(checked(cx, "toggle-problems"), Some(false));

    click(cx, window, "toggle-problems");
    assert_eq!(checked(cx, "toggle-problems"), Some(true));
    assert_eq!(checked(cx, "toggle-wide"), Some(true));

    click(cx, window, "toggle-wide");
    assert_eq!(checked(cx, "toggle-wide"), Some(false));
    click(cx, window, "toggle-problems");
    assert_eq!(checked(cx, "toggle-problems"), Some(false));
}

fn computes(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>) -> usize {
    cx.run_until_parked();
    list.read_with(cx, |list, _| list.computes())
}

fn cover(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>) {
    list.update(cx, |list, cx| list.set_shown(false, false, cx));
}

fn show(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>) {
    list.update(cx, |list, cx| list.set_shown(true, false, cx));
}

#[gpui_kit::test]
async fn a_covered_list_computes_nothing_until_it_is_shown_and_then_once(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    assert_eq!(order(&state(cx, &list)).len(), 4);
    cover(cx, &list);
    let before = computes(cx, &list);

    // Rows, a sort, a grouping and a namespace choice arrive while another view is in front.
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("api", "Running"), ("web", "Pending")])), cx);
        list.toggle_sort(&key("flint:name"), cx);
        list.set_group_by_cluster(true, cx);
        list.set_namespaces(vec!["default".into()], cx);
        list.set_source(one(prod(&[("web", "Running"), ("worker", "Pending")])), cx);
    });
    assert_eq!(computes(cx, &list), before, "a covered list computed");
    list.read_with(cx, |list, _| assert!(list.out_of_date()));

    show(cx, &list);
    assert_eq!(computes(cx, &list), before + 1, "shown again: one compute");
    assert_eq!(
        order(&state(cx, &list)),
        [pair("prod", "web"), pair("prod", "worker")],
        "the newest rows, filtered and sorted"
    );
    list.read_with(cx, |list, _| assert!(!list.out_of_date()));

    // A list that did not change while covered computes nothing when shown.
    cover(cx, &list);
    show(cx, &list);
    assert_eq!(computes(cx, &list), before + 1);
}

#[gpui_kit::test]
async fn an_object_removed_while_covered_is_gone_when_the_list_is_shown(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-web");
    list.read_with(cx, |list, _| assert!(list.selected_object().is_some()));
    cover(cx, &list);
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("api", "Running")])), cx);
    });
    cx.run_until_parked();
    show(cx, &list);
    assert_eq!(order(&state(cx, &list)), [pair("prod", "api")]);
    list.read_with(cx, |list, _| {
        assert!(list.selected_object().is_none(), "the removed row stayed");
    });
}

#[gpui_kit::test]
async fn a_covered_list_that_changed_reads_and_acts_on_no_rows(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-web");
    list.read_with(cx, |list, _| {
        assert!(list.selected_object().is_some());
        assert!(!state_rows(list).is_empty());
    });
    cover(cx, &list);
    // Covered but unchanged: what it shows is still true, so it can still be read.
    list.read_with(cx, |list, _| assert!(list.selected_object().is_some()));
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("web", "Pending")])), cx)
    });
    list.update(cx, |list, cx| {
        assert!(list.selected_object().is_none(), "selection");
        assert!(!list.can_show_row_menu(), "row menu");
        let row = CombinedRowId {
            cluster: "ctx-prod".into(),
            uid: "uid-web".into(),
        };
        assert!(
            !crate::ui::row_menu::RowMenuHost::is_listed_row(list, &row),
            "listed row"
        );
        assert!(state_rows(list).is_empty(), "automation state");
        assert_eq!(list.view_state().placeholder, Some("loading"));
        list.clear_selection(cx);
    });
    cx.update_window(window, |_, window, cx| {
        list.update(cx, |list, cx| {
            list.select_first_if_none(window, cx);
            assert!(list.selected().is_none(), "a key picked a stale row");
            let row = CombinedRowId {
                cluster: "ctx-prod".into(),
                uid: "uid-api".into(),
            };
            list.reselect(&row, window, cx);
            assert!(list.selected().is_none(), "reselect picked a stale row");
        });
    })
    .unwrap();
}

#[gpui_kit::test]
async fn a_row_chosen_while_covered_is_selected_when_the_rows_land(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    cover(cx, &list);
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("web", "Pending"), ("api", "Running")])), cx)
    });
    let row = CombinedRowId {
        cluster: "ctx-prod".into(),
        uid: "uid-api".into(),
    };
    cx.update_window(window, |_, window, cx| {
        list.update(cx, |list, cx| {
            list.reselect(&row, window, cx);
            assert!(list.selected().is_none(), "nothing yet");
        });
    })
    .unwrap();
    show(cx, &list);
    cx.run_until_parked();
    list.read_with(cx, |list, _| assert_eq!(list.selected(), Some(&row)));
}

fn state_rows(list: &CombinedResourceList) -> Vec<String> {
    list.view_state().rows.into_iter().map(|r| r.name).collect()
}

#[gpui_kit::test]
async fn revoked_readings_are_dropped_at_once_from_a_covered_list(cx: &mut TestAppContext) {
    use crate::ui::list_combined_usage::MemberSources;
    use crate::ui::list_usage::UsageSource;
    use flint_core::metrics::{Cpu, Memory, Usage};

    let mut nodes = snapshot("west", "Status", &[("same", "ok")], SyncState::Synced);
    Arc::make_mut(&mut nodes).kind = KindId::new("", "nodes");
    let sources: MemberSources = [(
        "west".into(),
        (
            UsageSource::Nodes(
                Arc::new(
                    [(
                        "same".into(),
                        Usage {
                            cpu: Cpu::from_nanos(9),
                            memory: Memory::from_bytes(9),
                        },
                    )]
                    .into(),
                ),
                None,
            ),
            Default::default(),
        ),
    )]
    .into();
    let with = CombinedSource::with_usage(vec![member(nodes, "West", None)], &sources).unwrap();
    let (_window, list) = open(cx, with);
    list.read_with(cx, |list, _| assert!(list.shown.usage.visible()));
    cover(cx, &list);
    let before = computes(cx, &list);
    list.update(cx, |list, cx| list.forget_usage("west", cx));
    list.read_with(cx, |list, _| {
        assert!(!list.shown.usage.visible(), "drawn readings stayed");
        assert!(
            !list.latest_usage().visible(),
            "next source's readings stayed"
        );
    });
    assert_eq!(computes(cx, &list), before);
    show(cx, &list);
    assert_eq!(computes(cx, &list), before + 1);
    list.read_with(cx, |list, _| assert!(!list.shown.usage.visible()));
}

/// Everything that reads or acts on a row of `list`, which must do nothing: the selected
/// object, the row menu, a click, the keys, a pick and a confirmation's reselect.
fn assert_inert(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    list: &Entity<CombinedResourceList>,
) {
    let selected = list.read_with(cx, |list, _| list.selected().cloned());
    cx.update_window(window, |_, window, cx| {
        list.update(cx, |list, cx| {
            assert!(list.out_of_date());
            assert!(list.selected_object().is_none(), "selected object");
            assert!(!list.can_show_row_menu(), "row menu");
            let api = CombinedRowId {
                cluster: "ctx-prod".into(),
                uid: "uid-api".into(),
            };
            assert!(!crate::ui::row_menu::RowMenuHost::is_listed_row(list, &api));
            list.on_select_row(
                &super::SelectCombinedRow {
                    cluster: "ctx-prod".into(),
                    uid: "uid-api".into(),
                },
                window,
                cx,
            );
            list.on_next(&super::SelectNext, window, cx);
            list.on_first(&super::SelectFirst, window, cx);
            list.on_last(&super::SelectLast, window, cx);
            list.on_open_selected(&super::OpenSelectedRow, window, cx);
            list.select_first_if_none(window, cx);
            list.reselect(&api, window, cx);
            list.select_line(0, window, cx);
            list.select_object(
                ObjectIdentity {
                    cluster: "ctx-prod".into(),
                    namespace: Some("default".into()),
                    name: "api".into(),
                    uid: Some("uid-api".into()),
                },
                window,
                cx,
            );
            assert_eq!(list.selected().cloned(), selected, "a row was picked");
            let state = list.view_state();
            assert!(state.rows.is_empty(), "automation rows");
            assert_eq!(state.placeholder, Some("loading"));
        })
    })
    .unwrap();
}

async fn shown_again_stays_inactive_until_the_newest_rows_land(
    cx: &mut TestAppContext,
    source_follows: bool,
) {
    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-web");
    cover(cx, &list);
    let newest = || {
        one(prod(&[
            ("api", "Running"),
            ("web", "Pending"),
            ("zed", "Running"),
        ]))
    };
    list.update(cx, |list, cx| list.set_source(newest(), cx));
    list.update(cx, |list, cx| list.set_shown(true, source_follows, cx));
    // Before anything is computed: the old rows are not current, though the list is shown.
    assert_inert(cx, window, &list);
    if source_follows {
        // The merge lands, then one computation over it.
        list.update(cx, |list, cx| list.set_source(newest(), cx));
        assert_inert(cx, window, &list);
    }
    cx.run_until_parked();
    list.read_with(cx, |list, _| assert!(!list.out_of_date()));
    assert_eq!(
        order(&state(cx, &list)),
        [
            pair("prod", "api"),
            pair("prod", "web"),
            pair("prod", "zed")
        ]
    );
    // The object asked for while it was inactive is selected once the rows landed.
    list.read_with(cx, |list, _| {
        assert_eq!(list.selected_object().map(|o| o.name), Some("api".into()));
    });
    click(cx, window, "row-ctx-prod/uid-zed");
    list.read_with(cx, |list, _| {
        assert_eq!(list.selected_object().map(|o| o.name), Some("zed".into()));
    });
}

#[gpui_kit::test]
async fn a_list_shown_again_acts_on_no_old_row_until_its_computation_lands(
    cx: &mut TestAppContext,
) {
    shown_again_stays_inactive_until_the_newest_rows_land(cx, false).await;
}

#[gpui_kit::test]
async fn a_list_shown_before_its_merge_lands_acts_on_no_old_row(cx: &mut TestAppContext) {
    shown_again_stays_inactive_until_the_newest_rows_land(cx, true).await;
}

/// The running computation lands, as its job would: over `started`, the source it began with.
fn land(
    list: &mut CombinedResourceList,
    started: &CombinedSource,
    cx: &mut gpui_kit::Context<CombinedResourceList>,
) {
    assert!(list.computing, "no computation is running");
    let computed = compute_view(
        started,
        &CombinedQuery::default(),
        None,
        None,
        None,
        None,
        None,
        0,
    );
    list.install(computed, started.clone(), None, false, cx);
}

fn rows_of(list: &CombinedResourceList) -> Vec<String> {
    list.view_state().rows.into_iter().map(|r| r.name).collect()
}

// What changes after the list is shown again is an ordinary update, as for a list shown all
// along: the computation that was started when it was shown ends the wait.
#[gpui_kit::test]
async fn a_change_while_the_shown_list_computes_is_an_ordinary_update(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    cover(cx, &list);
    let covered = one(prod(&[("api", "Running")]));
    list.update(cx, |list, cx| list.set_source(covered.clone(), cx));
    list.update(cx, |list, cx| {
        list.set_shown(true, false, cx);
        // A change arrives while that computation runs.
        list.set_source(one(prod(&[("web", "Pending")])), cx);
        // The computation over what was there when it was shown lands.
        land(list, &covered, cx);
        assert!(!list.out_of_date(), "an ordinary update kept it waiting");
        assert_eq!(rows_of(list), ["api"], "rows as new as when it was shown");
    });
    cx.run_until_parked();
    assert_eq!(order(&state(cx, &list)), [pair("prod", "web")]);
}

// However often rows change, a list shown again is current after the computation that started
// when it was shown.
#[gpui_kit::test]
async fn steady_changes_cannot_keep_a_shown_list_waiting(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    cover(cx, &list);
    let at_show = one(prod(&[("api", "Running"), ("job", "Running")]));
    list.update(cx, |list, cx| list.set_source(at_show.clone(), cx));
    list.update(cx, |list, cx| {
        list.set_shown(true, false, cx);
        let mut started = at_show.clone();
        for step in 0..3 {
            if list.out_of_date() {
                // Every computation is overtaken by a change before it lands.
                let newer = one(prod(&[("web", &format!("v{step}"))]));
                list.set_source(newer.clone(), cx);
                land(list, &started, cx);
                started = newer;
            }
        }
        assert!(!list.out_of_date(), "never current");
        assert!(
            rows_of(list).contains(&"job".to_owned()),
            "{:?}",
            rows_of(list)
        );
    });
}

// A merge owed to the list: one that was collected before the list was shown again does not
// count, the next one does, and a change during every merge and every computation after
// that does not hold it up.
#[gpui_kit::test]
async fn a_merge_running_when_the_list_is_shown_does_not_count_and_the_next_one_does(
    cx: &mut TestAppContext,
) {
    let (_window, list) = open(cx, fixture());
    cover(cx, &list);
    list.update(cx, |list, cx| {
        // A merge collected while covered cannot have been asked for; this stands for one that
        // was running when the list was covered.
        let before_show = list.shown_epoch();
        list.mark_stale();
        list.set_shown(true, true, cx);
        assert!(list.out_of_date());
        // The merge that was running lands: rows are older than the covered changes.
        let old = one(prod(&[("old", "Running")]));
        assert!(!list.set_source_collected(old.clone(), before_show, cx));
        assert!(list.out_of_date(), "an earlier merge counted");
        land(list, &old, cx);
        assert!(list.out_of_date(), "a computation over it counted");

        // The next merge was collected after the list was shown. A change arrives during it
        // and during the computation after it.
        let fresh = one(prod(&[("fresh", "Running")]));
        assert!(list.set_source_collected(fresh.clone(), list.shown_epoch(), cx));
        list.set_source(one(prod(&[("later", "Running")])), cx);
        // The computation started over the merge counts, whatever changed after it.
        assert!(list.computing);
        land(list, &fresh, cx);
        assert!(!list.out_of_date(), "never current");
        assert_eq!(rows_of(list), ["fresh"]);
    });
}

// Covered again while loading starts over: what was started before does not count.
#[gpui_kit::test]
async fn covering_the_list_again_while_it_loads_starts_over(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, fixture());
    cover(cx, &list);
    let covered = one(prod(&[("api", "Running")]));
    list.update(cx, |list, cx| list.set_source(covered.clone(), cx));
    list.update(cx, |list, cx| {
        list.set_shown(true, false, cx);
        list.set_shown(false, false, cx);
        let newer = one(prod(&[("web", "Pending")]));
        list.set_source(newer.clone(), cx);
        // The first computation lands while covered again: not current.
        land(list, &covered, cx);
        assert!(list.out_of_date());
        list.set_shown(true, false, cx);
        assert!(list.out_of_date());
        // The one started when it was shown the second time ends it.
        land(list, &newer, cx);
        assert!(!list.out_of_date());
        assert_eq!(rows_of(list), ["web"]);
    });
}

#[gpui_kit::test]
async fn nothing_changed_while_covered_means_no_inactive_frame(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-web");
    cover(cx, &list);
    show(cx, &list);
    list.read_with(cx, |list, _| {
        assert!(!list.out_of_date());
        assert!(list.selected_object().is_some());
        assert_eq!(list.view_state().rows.len(), 4);
    });
}

// A shown list is never disabled by ordinary updates.
#[gpui_kit::test]
async fn a_shown_list_stays_usable_through_every_update(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    click(cx, window, "row-ctx-prod/uid-web");
    list.update(cx, |list, cx| {
        list.set_source(one(prod(&[("web", "Running")])), cx);
        assert!(!list.out_of_date());
        list.forget_usage("ctx-prod", cx);
        assert!(!list.out_of_date());
        assert!(list.selected_object().is_some());
    });
}

/// A pods list of two clusters that hold a pod of the same 48-character name.
fn long_pods() -> CombinedSource {
    let name = "payments-frontend-canary-7b9c8d5f4d-abcde-worker";
    assert_eq!(name.len(), 48);
    let pods = |cluster: &str, shown: &str| {
        let mut pods = super::super::tests::pod_like("pods", name, "CrashLoopBackOff");
        Arc::make_mut(&mut pods).cluster = cluster.into();
        member(pods, shown, None)
    };
    CombinedSource::new(vec![
        pods("ctx-prod", "prod"),
        pods("ctx-staging", "staging"),
    ])
    .unwrap()
}

fn header_right(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> f32 {
    let id = id.to_owned();
    cx.update_window(window, |_, window, _| {
        f32::from(window.find(id).bounds().right())
    })
    .unwrap()
}

/// The drawn columns, by header, in the order drawn.
fn drawn_headers(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>) -> Vec<String> {
    list.read_with(cx, |list, _| {
        let name = |&(i, _): &(usize, f32)| list.shown.columns[i].name.to_string();
        list.drawn.iter().map(name).collect()
    })
}

// #1422: a long pod name cuts neither Status nor Restarts at 1280 px, with the cluster sidebar
// and the navigation open.
#[gpui_kit::test]
async fn a_long_pod_name_keeps_status_and_restarts_in_view(cx: &mut TestAppContext) {
    let room = 1280. - 200. - 220.;
    let (window, list) = open_sized(cx, long_pods(), SavedColumnWidths::new(), room);
    let ids: Vec<(String, String)> = list.read_with(cx, |list, _| {
        let columns = list.shown.list.columns();
        let id = |c: &flint_core::combined::CombinedColumn| {
            (c.name.to_string(), super::header_id(&c.key))
        };
        columns.iter().map(id).collect()
    });
    for name in ["Status", "Restarts", "Age"] {
        let id = &ids.iter().find(|(n, _)| n == name).unwrap().1;
        let end = header_right(cx, window, id);
        assert!(end <= room, "{name} ends at {end}");
    }
    let status = list.read_with(cx, |list, _| {
        let at = |&&(i, _): &&(usize, f32)| &*list.shown.columns[i].name == "Status";
        list.drawn.iter().find(at).unwrap().1
    });
    assert!(status >= 16. * super::CHAR_WIDTH + super::CELL_PADDING);
}

// #1422: beside an open detail the list fits its pane and still says which object each row is
// and how it is doing.
#[gpui_kit::test]
async fn beside_a_detail_cluster_name_and_status_stay(cx: &mut TestAppContext) {
    let (window, list) = open_sized(cx, long_pods(), SavedColumnWidths::new(), 400.);
    click(cx, window, "row-ctx-prod/uid-api");
    cx.run_until_parked();
    let headers = drawn_headers(cx, &list);
    for name in ["Cluster", "Name", "Status"] {
        assert!(headers.iter().any(|h| h == name), "{name}: {headers:?}");
    }
    let (total, sideways) = list.read_with(cx, |list, _| {
        let total: f32 = list.drawn.iter().map(|(_, width)| width).sum();
        (total, list.hscroll.max_offset().x)
    });
    assert!(total <= 400., "{total}");
    assert_eq!(sideways, px(0.), "it scrolls sideways");
}

// #1422: rows of one name on two clusters are told apart wherever the table is scrolled to.
#[gpui_kit::test]
async fn cluster_and_name_stay_in_view_when_scrolled_sideways(cx: &mut TestAppContext) {
    let source = {
        let pods = |cluster: &str, shown: &str| {
            let mut pods = super::super::tests::pod_like("pods", "api", "CrashLoopBackOff");
            Arc::make_mut(&mut pods).cluster = cluster.into();
            member(pods, shown, None)
        };
        CombinedSource::new(vec![
            pods("ctx-prod", "prod"),
            pods("ctx-staging", "staging"),
        ])
        .unwrap()
    };
    let (window, list) = open_sized(cx, source, SavedColumnWidths::new(), 420.);
    let table = list.read_with(cx, |list, _| list.hscroll.clone());
    let id = |cx: &mut TestAppContext, name: &str| {
        list.read_with(cx, |list, _| {
            let columns = list.shown.list.columns();
            super::header_id(&columns.iter().find(|c| &*c.name == name).unwrap().key)
        })
    };
    let (cluster, name, restarts) = (id(cx, "Cluster"), id(cx, "Name"), id(cx, "Restarts"));
    super::super::tests::check_kept_when_scrolled(
        cx,
        window,
        &table,
        &[(&cluster, "staging"), (&name, "api")],
        (&restarts, "12"),
    );
    // Left and Right scroll it from the keyboard, as in a single cluster's list.
    cx.update_window(window, |_, window, cx| window.press("left", cx))
        .unwrap();
    assert!(table.offset().x > -table.max_offset().x);
}

// Two clusters' names that differ in the middle alone stay apart in a narrow column.
#[gpui_kit::test]
async fn cut_cluster_names_stay_apart(cx: &mut TestAppContext) {
    let pods = |cluster: &str, shown: &str| {
        let mut pods = super::super::tests::pod_like("pods", "api", "Running");
        Arc::make_mut(&mut pods).cluster = cluster.into();
        member(pods, shown, None)
    };
    let source = CombinedSource::new(vec![
        pods("ctx-1", "platform-prod-us-east"),
        pods("ctx-2", "platform-test-us-east"),
    ])
    .unwrap();
    let (window, _list) = open_sized(cx, source, SavedColumnWidths::new(), 500.);
    let texts = super::super::tests::painted_texts(cx, window);
    for part in ["prod", "test"] {
        assert!(
            texts.iter().any(|t| t.contains('…') && t.contains(part)),
            "{texts:?}"
        );
    }
}

// #1428: a set's list marks a protected node and a held autoscaler, on their own cluster's row.
#[gpui_kit::test]
async fn held_rows_carry_their_marker_in_a_set_list(cx: &mut TestAppContext) {
    let with_label = |cluster: &str, key: &str, value: &str| {
        let mut pods = snapshot(cluster, "Status", &[("api", "ok")], SyncState::Synced);
        let row = Arc::make_mut(&mut Arc::make_mut(&mut pods).rows[0]);
        row.labels = [(Arc::from(key), Arc::from(value))].into();
        pods
    };
    let protected = flint_core::karpenter_protect::ROW_PROTECTED_KEY;
    let held = flint_core::autoscaler_hold::ROW_HELD_KEY;
    let source = CombinedSource::new(vec![
        member(with_label("ctx-a", protected, "true"), "a", None),
        member(with_label("ctx-b", held, "held:3"), "b", None),
        member(with_label("ctx-c", "app", "web"), "c", None),
    ])
    .unwrap();
    let (window, _list) = open(cx, source);
    let label = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, _| {
            window
                .try_find(id)
                .map(|found| found.label().unwrap_or_default().to_owned())
        })
        .unwrap()
    };
    assert_eq!(
        label(cx, "held-ctx-a/uid-api").as_deref(),
        Some(crate::ui::held::PROTECTED)
    );
    assert_eq!(
        label(cx, "held-ctx-b/uid-api").as_deref(),
        Some("Held at 3 replicas")
    );
    assert_eq!(label(cx, "held-ctx-c/uid-api"), None);
}

#[path = "list_combined_members_tests.rs"]
mod members;

// #1166: ages count on only where the person can see them.
#[gpui_kit::test]
async fn a_covered_list_asks_for_no_redraw_as_time_passes(cx: &mut TestAppContext) {
    let mut aging = (*prod(&[("web", "Running")])).clone();
    let mut columns = aging.columns.to_vec();
    columns.last_mut().unwrap().role = ColumnRole::Age;
    aging.columns = columns.into();
    let (window, list) = open(cx, one(Arc::new(aging)));
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    let ticks = |cx: &mut TestAppContext| {
        let before = list.read_with(cx, |list, _| list.age_ticks);
        for _ in 0..5 {
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
        }
        list.read_with(cx, |list, _| list.age_ticks) - before
    };
    assert!(ticks(cx) > 0, "in front");
    cover(cx, &list);
    assert_eq!(ticks(cx), 0);
    show(cx, &list);
    list.update(cx, |_, cx| cx.notify());
    assert!(ticks(cx) > 0, "and again");
}
