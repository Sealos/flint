//! View tests for the resource list, in a headless GPUI window (`#[gpui_kit::test]`). Rows are
//! fed by hand; filtering and sorting run through a real core's `compute_view`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use flint_core::{
    Cell, Column, ColumnRole, ColumnType, ConnectionState, CoreConfig, CoreHandle, KindId,
    KindSnapshot, RefusalCause, Row, Settings, SyncState,
};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Pixels, Point, TestAppContext, Window,
    WindowBounds, WindowOptions, px, size,
};

use super::{Remembered, ResourceList, UsageSource, UsageSubject};
use crate::ui::support_tests::{open_workspace_with, replicasets};

pub(super) const WAIT: Duration = Duration::from_secs(10);

pub(super) fn core() -> (CoreHandle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    (core, dir)
}

fn column(name: &str, role: ColumnRole, ty: ColumnType, priority: i32) -> Column {
    Column {
        name: name.into(),
        ty,
        format: "".into(),
        description: "".into(),
        priority,
        role,
    }
}

/// Pods as (namespace, name, restarts), in snapshot order (namespace, then name).
fn pods(rows: &[(&str, &str, i64)], state: SyncState, version: u64) -> Arc<KindSnapshot> {
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("Namespace", ColumnRole::Namespace, ColumnType::String, 0),
        column("Restarts", ColumnRole::Value, ColumnType::Integer, 0),
        column("Node", ColumnRole::Value, ColumnType::String, 1),
    ]
    .into();
    let mut rows: Vec<Arc<Row>> = rows
        .iter()
        .map(|(ns, name, restarts)| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: (*name).into(),
                namespace: Some((*ns).into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([
                    Cell::Name,
                    Cell::Namespace,
                    Cell::Int(*restarts),
                    Cell::Text("node-1".into()),
                ]),
            })
        })
        .collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Arc::new(KindSnapshot {
        cluster: "test".into(),
        kind: KindId::pods(),
        namespaced: true,
        columns,
        rows,
        state,
        version,
        ..Default::default()
    })
}

fn open(cx: &mut TestAppContext, core: CoreHandle) -> (AnyWindowHandle, Entity<ResourceList>) {
    open_sized(cx, core, "Pods", 900.)
}

/// A pods list titled `label`, in a window `width` wide.
fn open_sized(
    cx: &mut TestAppContext,
    core: CoreHandle,
    label: &'static str,
    width: f32,
) -> (AnyWindowHandle, Entity<ResourceList>) {
    open_kind(cx, core, ("", "pods", "Pod"), label, width)
}

/// A list of the given kind titled `label`, in a window `width` wide.
fn open_kind(
    cx: &mut TestAppContext,
    core: CoreHandle,
    (group, plural, kind): (&str, &str, &str),
    label: &'static str,
    width: f32,
) -> (AnyWindowHandle, Entity<ResourceList>) {
    open_kind_remembered(
        cx,
        core,
        (group, plural, kind),
        label,
        width,
        Remembered::default(),
    )
}

pub(super) fn open_kind_remembered(
    cx: &mut TestAppContext,
    core: CoreHandle,
    (group, plural, kind): (&str, &str, &str),
    label: &'static str,
    width: f32,
    remembered: Remembered,
) -> (AnyWindowHandle, Entity<ResourceList>) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::text_size::use_default_for_test(cx);
        crate::ui::registry::init(cx);
    });
    cx.update(|cx| {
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
                    let entry = crate::ui::support_tests::entry(group, plural, kind, label, true);
                    let mut list = ResourceList::new(
                        core,
                        "test".into(),
                        &entry,
                        Vec::new(),
                        remembered,
                        window,
                        cx,
                    );
                    list.stop_watching();
                    list
                })
            },
        )
        .unwrap();
        // The list has focus, as when opened in the app, so clicks have a place to dispatch
        // their actions from.
        window
            .update(cx, |_, window, cx| {
                let focus = list.read(cx).focus_handle().clone();
                window.focus(&focus, cx);
            })
            .unwrap();
        (window, list)
    })
}

/// The rows on screen, top to bottom, by uid.
fn visible_rows(window: &Window, uids: &[&str]) -> Vec<String> {
    let mut found: Vec<(Option<f32>, String)> = uids
        .iter()
        .map(|uid| {
            let y = window
                .try_find(format!("row-{uid}"))
                .map(|row| f32::from(row.bounds().origin.y));
            (y, uid.to_string())
        })
        .filter(|(y, _)| y.is_some())
        .collect();
    found.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    found.into_iter().map(|(_, uid)| uid).collect()
}

const ALL: &[&str] = &["uid-api", "uid-web", "uid-db", "uid-dns"];

#[gpui_kit::test]
async fn old_revisions_hide_by_default_and_search_reveals_matches_dimmed(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(
        cx,
        core,
        ("apps", "replicasets", "ReplicaSet"),
        "Replica Sets",
        900.,
    );
    let snapshot = replicasets(&[("web-a", 0), ("web-b", 0), ("web-c", 1)], 1);
    list.update(cx, |list, cx| list.set_snapshot(snapshot, cx));

    let ids = ["uid-web-a", "uid-web-b", "uid-web-c"];
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &ids) == ["uid-web-c"]
    })
    .await;
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.count, "1");
    assert_eq!(state.old_revisions_hidden, Some(2));
    cx.update_window(window, |_, window, cx| {
        window.press("home", cx);
        window.press("down", cx);
    })
    .unwrap();
    assert_eq!(
        list.read_with(cx, |list, _| list.selected_name())
            .as_deref(),
        Some("web-c")
    );

    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("web-a", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &ids) == ["uid-web-a"]
    })
    .await;
    let state = list.read_with(cx, |list, _| list.view_state());
    assert!(state.rows[0].dimmed);
    assert_eq!(state.count, "1 of 2");
    assert_eq!(state.old_revisions_hidden, Some(1));

    cx.update_window(window, |_, window, cx| {
        window.click("toggle-old-revisions", cx);
        list.update(cx, |list, cx| list.restore_filter("", window, cx));
    })
    .unwrap();
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &ids) == ids
    })
    .await;
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.show_old_revisions, Some(true));
    assert_eq!(state.old_revisions_hidden, None);
    assert_eq!(state.count, "3");
    assert!(state.rows.iter().all(|row| !row.dimmed));

    cx.update_window(window, |_, window, cx| {
        window.click("row-uid-web-a", cx);
        window.click("toggle-old-revisions", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &ids) == ["uid-web-c"]
    })
    .await;
    assert_eq!(list.read_with(cx, |list, _| list.selected_name()), None);
}

#[gpui_kit::test]
async fn the_old_revision_key_toggles_only_the_replicaset_list(cx: &mut TestAppContext) {
    use crate::ui::support_tests::open_replicaset_workspace;

    let dir = tempfile::tempdir().unwrap();
    let t = open_replicaset_workspace(cx, dir.path(), &[("active", 1), ("old", 0)]).await;
    let key = "secondary-shift-y";
    assert_eq!(t.row_count(cx), 1);
    t.press(cx, key);
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("row-uid-old").is_some()
    })
    .await;
    t.press(cx, key);
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("row-uid-old").is_none()
    })
    .await;

    t.open_kind(
        cx,
        "pods",
        crate::ui::support_tests::pods(&[("demo", "pod", 0)]),
    )
    .await;
    let list = t.list(cx).unwrap();
    let before = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(before.show_old_revisions, None);
    t.press(cx, key);
    let after = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(after.show_old_revisions, None);
    assert_eq!(after.rows, before.rows);
    assert!(t.detail(cx).is_none());
}

// covers UP-21: beside an open detail pane the list is about 280 px wide, and a long kind name
// must not push the filter out of the toolbar.
#[gpui_kit::test]
async fn a_long_kind_name_leaves_the_filter_usable_in_a_narrow_list(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Custom Resource Definitions", 280.);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("default", "api", 0)], SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-filter").is_some()
    })
    .await;
    cx.update_window(window, |_, window, _| {
        let filter = window.try_find("list-filter").unwrap().bounds();
        assert!(
            f32::from(filter.size.width) >= 72.,
            "filter is {:?} wide",
            filter.size.width
        );
        assert!(
            f32::from(filter.origin.x + filter.size.width) <= 280.,
            "filter ends at {:?}, past the list's edge",
            filter.origin.x + filter.size.width
        );
    })
    .unwrap();
}

/// The drawn width of the header cell of `column`.
fn header_width(cx: &mut TestAppContext, window: AnyWindowHandle, column: &str) -> f32 {
    let id = format!("sort-{column}");
    cx.update_window(window, |_, window, _| {
        f32::from(window.find(id).bounds().size.width)
    })
    .unwrap()
}

// covers #1209: long names stop at the cap instead of pushing Namespace far away; they truncate
// in the middle and show the full name in a tooltip.
#[gpui_kit::test]
async fn long_names_stop_at_the_cap_and_truncate_in_the_middle_with_a_tooltip(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let long = "podinfo-frontend-canary-7b9c8d5f4-abcde-with-a-long-suffix-xy";
    assert_eq!(long.chars().count(), 61);
    let (window, list) = open_sized(cx, core, "Pods", 1000.);
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[("local-path-storage", long, 0), ("demo", "api", 0)],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("sort-Name")
            .is_some_and(|h| f32::from(h.bounds().size.width) > 300.)
    })
    .await;
    cx.run_until_parked();
    let cap = super::NAME_CAP_CHARS as f32 * super::CHAR_WIDTH + super::CELL_PADDING;
    let name = header_width(cx, window, "Name");
    assert!(
        (name - cap).abs() < 0.5,
        "Name is {name} wide, expected cap {cap}"
    );
    let shown = cx
        .update_window(window, |_, window, _| {
            gpui_kit::base::test_support::texts(window)
                .into_iter()
                .map(|t| t.text().to_owned())
                .find(|t| t.starts_with("podinfo-"))
        })
        .unwrap()
        .expect("truncated name is drawn");
    assert!(
        shown.contains('…') && shown.ends_with("suffix-xy"),
        "expected middle-truncated name, got {shown}"
    );
    let long_uid = format!("row-uid-{long}");
    let tips = hover_tooltip(cx, window, |window| {
        let row = window.find(long_uid).bounds();
        let header = window.find("sort-Name").bounds();
        Point::new(header.center().x, row.center().y)
    });
    assert!(
        tips.iter().any(|tip| tip == long),
        "expected full name in tooltip, got {tips:?}"
    );
}

// covers UP-21: typing a filter leaves every column where it was, even when the row it hides is
// the widest; choosing a namespace still fits the columns to that namespace.
#[gpui_kit::test]
async fn a_text_filter_keeps_the_column_widths(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let long = "podinfo-frontend-canary-7b9c8d5f4-abcde-with-a-long-suffix-xy";
    let (window, list) = open_sized(cx, core, "Pods", 1000.);
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[("demo", long, 0), ("other", "api", 0)],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("sort-Name")
            .is_some_and(|h| f32::from(h.bounds().size.width) > 300.)
    })
    .await;
    cx.run_until_parked();
    let headers = ["Name", "Namespace", "Restarts"];
    let before = headers.map(|column| header_width(cx, window, column));
    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("api", cx);
    })
    .unwrap();
    let long_uid = format!("uid-{long}");
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &["uid-api", &long_uid]) == ["uid-api"]
    })
    .await;
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.rows.len(), 1, "the filter leaves one row");
    let after = headers.map(|column| header_width(cx, window, column));
    assert_eq!(after, before, "columns moved while filtering");

    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["other".to_owned()], cx)
    });
    // Back to the Name column's minimum (16 characters): "api" is all that namespace has.
    cx.wait_for(window, WAIT, |window, _| {
        window
            .try_find("sort-Name")
            .is_some_and(|h| f32::from(h.bounds().size.width) < 16. * 8.5 + 16. + 0.5)
    })
    .await;
}

// covers UP-23: beside an open detail pane the list is narrow; the names of one workload must
// stay distinguishable (cut in the middle), and NAMESPACE keeps room for its header. Only the
// columns through Namespace (no Status here) count against the width, so the pane is narrower
// than Name plus Namespace need (about 380 px) for the names to give way.
#[gpui_kit::test]
async fn a_narrow_list_cuts_names_in_the_middle(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 300.);
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[
                    ("local-path-storage", "podinfo-7b9c8d5f4-abcde", 0),
                    ("local-path-storage", "podinfo-7b9c8d5f4-vwxyz", 0),
                ],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Namespace").is_some()
    })
    .await;
    cx.run_until_parked();
    let namespace = header_width(cx, window, "Namespace");
    assert!(
        namespace >= 11. * 8.5 + 16. - 0.5,
        "Namespace is {namespace} wide"
    );
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.rows.len(), 2);
    let names = cx
        .update_window(window, |_, window, _| {
            gpui_kit::base::test_support::texts(window)
                .into_iter()
                .map(|t| t.text().to_owned())
                .filter(|t| t.starts_with("podi"))
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_ne!(
        names[0], names[1],
        "truncated names look the same: {names:?}"
    );
    assert!(
        names.iter().all(|n| n.contains('…')),
        "names are not cut in a 300 px pane (Name {} wide, Namespace {namespace} wide): {names:?}",
        header_width(cx, window, "Name"),
    );
}

/// One object of `plural` with the real pod columns.
pub(super) fn pod_like(plural: &str, name: &str, status: &str) -> Arc<KindSnapshot> {
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("Namespace", ColumnRole::Namespace, ColumnType::String, 0),
        column("Ready", ColumnRole::Value, ColumnType::String, 0),
        column("Status", ColumnRole::Value, ColumnType::String, 0),
        column("Restarts", ColumnRole::Value, ColumnType::Integer, 0),
        column("Age", ColumnRole::Age, ColumnType::Date, 0),
    ]
    .into();
    let row = Arc::new(Row {
        uid: "uid-api".into(),
        name: name.into(),
        namespace: Some(NARROW_NAMESPACE.into()),
        resource_version: "1".into(),
        generation: None,
        controller_owner: None,
        created: Some(0),
        labels: Box::new([]),
        cells: Box::new([
            Cell::Name,
            Cell::Namespace,
            Cell::Text("0/1".into()),
            Cell::Text(status.into()),
            Cell::Int(12),
            Cell::Age,
        ]),
    });
    Arc::new(KindSnapshot {
        cluster: "test".into(),
        kind: KindId::new("", plural),
        namespaced: true,
        columns,
        rows: vec![row],
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    })
}

const NARROW_NAMESPACE: &str = "local-path-storage";
const LONG_POD: &str = "podinfo-frontend-7b9c8d5f4-abcde";

/// Shows `snapshot`, scoped to `namespaces`, and waits for it to be laid out.
async fn show_narrow(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    list: &Entity<ResourceList>,
    snapshot: Arc<KindSnapshot>,
    namespaces: &[&str],
) {
    let namespaces = namespaces.iter().map(|n| (*n).to_owned()).collect();
    list.update(cx, |list, cx| {
        list.set_namespaces(namespaces, cx);
        list.set_snapshot(snapshot, cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-api").is_some()
    })
    .await;
    cx.run_until_parked();
}

fn has_header(cx: &mut TestAppContext, window: AnyWindowHandle, column: &str) -> bool {
    let id = format!("sort-{column}");
    cx.update_window(window, |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

fn header_end(cx: &mut TestAppContext, window: AnyWindowHandle, column: &str) -> f32 {
    let id = format!("sort-{column}");
    cx.update_window(window, |_, window, _| {
        let bounds = window.find(id).bounds();
        f32::from(bounds.origin.x + bounds.size.width)
    })
    .unwrap()
}

// covers UP-20, UP-23: beside an open detail pane, in one namespace, Name and Status stay
// readable: Ready and Namespace leave before Name is cut to a stub or Status runs off the pane.
#[gpui_kit::test]
async fn a_narrow_list_keeps_name_and_status_readable(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    // A 1280 px window less the default sidebar, navigation and detail panes.
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    let pod = pod_like("pods", LONG_POD, "CrashLoopBackOff");
    show_narrow(cx, window, &list, pod, &[NARROW_NAMESPACE]).await;
    assert!(!has_header(cx, window, "Ready"));
    assert!(!has_header(cx, window, "Namespace"));
    let name = header_width(cx, window, "Name");
    assert!(name >= 16. * 8.5 + 16. - 0.5, "Name is {name} wide");
    let status_end = header_end(cx, window, "Status");
    assert!(status_end <= 400., "Status ends at {status_end}");
}

// covers UP-20, UP-23: when the columns through Status fit, they all show.
#[gpui_kit::test]
async fn a_narrow_list_hides_nothing_when_status_fits(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 450.);
    let pod = pod_like("pods", LONG_POD, "Running");
    show_narrow(cx, window, &list, pod, &[NARROW_NAMESPACE]).await;
    for column in ["Name", "Namespace", "Ready", "Status"] {
        assert!(has_header(cx, window, column), "{column} is hidden");
    }
    let status_end = header_end(cx, window, "Status");
    assert!(status_end <= 450., "Status ends at {status_end}");
}

// covers UP-20, UP-23: across namespaces, two rows could differ only by namespace, so its column
// stays, at its minimum.
#[gpui_kit::test]
async fn a_narrow_list_across_namespaces_keeps_namespace(cx: &mut TestAppContext) {
    for namespaces in [&[][..], &[NARROW_NAMESPACE, "demo"][..]] {
        let (core, _dir) = core();
        let (window, list) = open_sized(cx, core, "Pods", 400.);
        let pod = pod_like("pods", LONG_POD, "CrashLoopBackOff");
        show_narrow(cx, window, &list, pod, namespaces).await;
        assert!(!has_header(cx, window, "Ready"), "{namespaces:?}");
        let namespace = header_width(cx, window, "Namespace");
        assert!(
            (namespace - (11. * 8.5 + 16.)).abs() < 0.5,
            "Namespace is {namespace} wide for {namespaces:?}"
        );
    }
}

// covers UP-20, UP-23: choosing one namespace hides the column only once that namespace's rows
// are drawn: until then the old rows may differ by namespace alone.
#[gpui_kit::test]
async fn namespace_stays_until_the_scoped_rows_arrive(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    let pod = pod_like("pods", LONG_POD, "CrashLoopBackOff");
    show_narrow(cx, window, &list, pod, &[]).await;
    assert!(has_header(cx, window, "Namespace"));

    let permits = list.update(cx, |list, _| list.hold_computes());
    list.update(cx, |list, cx| {
        list.set_namespaces(vec![NARROW_NAMESPACE.to_owned()], cx)
    });
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(has_header(cx, window, "Namespace"), "hidden over old rows");

    permits.send(()).await.unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Namespace").is_none()
    })
    .await;
}

#[gpui_kit::test]
async fn trailing_columns_remain_reachable_by_horizontal_scroll(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    list.update(cx, |list, cx| {
        list.pin_usage_source(super::list_usage::UsageSource::Unknown, cx);
    });
    let pod = pod_like("pods", LONG_POD, "CrashLoopBackOff");
    show_narrow(cx, window, &list, pod, &[NARROW_NAMESPACE]).await;
    let columns = list.read_with(cx, |list, _| list.view_state().columns);
    for column in ["Name", "Status", "Age", "Restarts", "CPU", "Memory"] {
        assert!(
            columns.iter().any(|name| name == column),
            "{column} is hidden"
        );
    }
    list.update(cx, |list, cx| {
        let right = list.hscroll.max_offset().x;
        assert!(right > px(0.));
        list.hscroll.set_offset(Point::new(-right, px(0.)));
        cx.notify();
    });
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(header_end(cx, window, "Memory") <= 400.5);
}

/// The left edge of `column`'s header and of the painted text `text`, which starts a cell's
/// padding further right.
fn header_and_text(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    header: &str,
    text: &str,
) -> (f32, f32) {
    let header = header.to_owned();
    cx.update_window(window, |_, window, _| {
        let texts = gpui_kit::base::test_support::texts(window);
        let found = texts
            .iter()
            .find(|painted| painted.text() == text)
            .unwrap_or_else(|| panic!("{text} is not painted"));
        (
            f32::from(window.find(header).bounds().left()),
            f32::from(found.bounds().left()),
        )
    })
    .unwrap()
}

/// Asserts that `name` stays put under its header `header` at `left` while `table` is scrolled
/// all the way to the right, and that the header `last` is then in view with its cells under it.
pub(super) fn check_kept_when_scrolled(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    table: &gpui_kit::ScrollHandle,
    kept: &[(&str, &str)],
    (last, last_text): (&str, &str),
) {
    let at_rest: Vec<_> = kept
        .iter()
        .map(|(header, text)| header_and_text(cx, window, header, text))
        .collect();
    let (last_at_rest, last_text_at_rest) = header_and_text(cx, window, last, last_text);
    let right = table.max_offset().x;
    assert!(right > px(0.), "nothing to scroll");
    table.set_offset(Point::new(-right, px(0.)));
    cx.update_window(window, |_, window, cx| {
        window.refresh();
        window.render_frame(cx);
    })
    .unwrap();
    for ((header, text), before) in kept.iter().zip(at_rest) {
        assert_eq!(
            header_and_text(cx, window, header, text),
            before,
            "{header} moved"
        );
    }
    let (header, text) = header_and_text(cx, window, last, last_text);
    assert_eq!(header, last_at_rest - f32::from(right), "{last} scrolled");
    assert_eq!(
        text - header,
        last_text_at_rest - last_at_rest,
        "{last}'s cell left its header"
    );
}

// #1422: reading the columns past the pane's edge does not scroll the object's name away.
#[gpui_kit::test]
async fn the_name_stays_in_view_when_scrolled_sideways(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    let pod = pod_like("pods", "api", "CrashLoopBackOff");
    show_narrow(cx, window, &list, pod, &[]).await;
    let table = list.read_with(cx, |list, _| list.hscroll.clone());
    check_kept_when_scrolled(
        cx,
        window,
        &table,
        &[("sort-Name", "api")],
        ("sort-Restarts", "12"),
    );
    // The name is where it is drawn: a click on it selects its row.
    cx.update_window(window, |_, window, cx| {
        let list = window.find("list-hscroll").bounds();
        let row = window.find("row-uid-api").bounds();
        let at = Point::new(px(20.), row.center().y - list.top());
        window.click_at("list-hscroll", at, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.has_selection()));
}

// #1422: every default column is in view at 1280 px, with the cluster sidebar and the navigation
// open beside the list.
#[gpui_kit::test]
async fn every_default_column_is_in_view_at_1280(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let room = 1280. - 200. - 220.;
    let (window, list) = open_sized(cx, core, "Pods", room);
    list.update(cx, |list, cx| {
        list.pin_usage_source(super::list_usage::UsageSource::Unknown, cx);
    });
    let pod = pod_like("pods", LONG_POD, "ImagePullBackOff");
    show_narrow(cx, window, &list, pod, &[]).await;
    for column in ["Status", "Restarts", "Age", "CPU", "Memory"] {
        let end = header_end(cx, window, column);
        assert!(end <= room, "{column} ends at {end}");
    }
}

// covers UP-22: a CRD's own Ready printer column is never left out.
#[gpui_kit::test]
async fn a_narrow_list_keeps_a_custom_ready_column(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(cx, core, ("", "widgets", "Widget"), "Widgets", 400.);
    let widget = pod_like("widgets", LONG_POD, "CrashLoopBackOff");
    show_narrow(cx, window, &list, widget, &[NARROW_NAMESPACE]).await;
    assert!(has_header(cx, window, "Ready"));
}

// covers UP-20, UP-23: with Namespace hidden, the Name cell's tooltip says it, even for a name
// that fits. With the column shown, a name that fits has no tooltip.
#[gpui_kit::test]
async fn a_hidden_namespace_shows_in_the_name_tooltip(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    let pod = pod_like("pods", "api", "CrashLoopBackOff");
    show_narrow(cx, window, &list, pod.clone(), &[NARROW_NAMESPACE]).await;
    assert!(!has_header(cx, window, "Namespace"));
    let tips = hover_cell(cx, window, "uid-api", "Name");
    assert_eq!(tips, [format!("{NARROW_NAMESPACE}/api")]);

    let (core, _dir) = self::core();
    let (window, list) = open_sized(cx, core, "Pods", 400.);
    show_narrow(cx, window, &list, pod, &[]).await;
    assert!(has_header(cx, window, "Namespace"));
    assert!(hover_cell(cx, window, "uid-api", "Name").is_empty());
}

/// The texts painted in the window's last frame.
pub(super) fn painted_texts(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, _| {
        gpui_kit::base::test_support::texts(window)
            .into_iter()
            .map(|t| t.text().to_owned())
            .collect()
    })
    .unwrap()
}

/// Moves the pointer over `row`'s cell in `column` (cells line up with their headers), lets a
/// tooltip's delay pass, and returns the text of the tooltips built meanwhile.
pub(super) fn hover_cell(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    row: &str,
    column: &str,
) -> Vec<String> {
    let (row, header) = (format!("row-{row}"), format!("sort-{column}"));
    hover_tooltip(cx, window, |window| {
        let row = window.find(row).bounds();
        let header = window.find(header).bounds();
        Point::new(
            header.origin.x + header.size.width / 2.,
            row.origin.y + row.size.height / 2.,
        )
    })
}

pub(super) fn hover_tooltip(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    position: impl FnOnce(&Window) -> Point<Pixels>,
) -> Vec<String> {
    super::LIST_TOOLTIPS.with_borrow_mut(Vec::clear);
    cx.update_window(window, |_, window, cx| {
        let at = position(window);
        window.simulate_mouse_move(at, cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    super::LIST_TOOLTIPS.with_borrow(Clone::clone)
}

// covers UP-20: a Secret list shows only identity columns; a printer column added by an
// extension could hold a value, so it is masked.
#[gpui_kit::test]
async fn a_secret_list_masks_its_non_safe_columns(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(cx, core, ("", "secrets", "Secret"), "Secrets", 900.);
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("Type", ColumnRole::Value, ColumnType::String, 0),
        column("Token", ColumnRole::Value, ColumnType::String, 0),
    ]
    .into();
    let row = Arc::new(Row {
        uid: "uid-creds".into(),
        name: "creds".into(),
        namespace: Some("demo".into()),
        resource_version: "1".into(),
        generation: None,
        controller_owner: None,
        created: Some(0),
        labels: Box::new([]),
        cells: Box::new([
            Cell::Name,
            Cell::Text("Opaque".into()),
            Cell::Text("printed-value".into()),
        ]),
    });
    let snapshot = Arc::new(KindSnapshot {
        cluster: "test".into(),
        kind: KindId::new("", "secrets"),
        namespaced: true,
        columns,
        rows: vec![row],
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    });
    list.update(cx, |list, cx| list.set_snapshot(snapshot, cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-creds").is_some()
    })
    .await;
    cx.run_until_parked();
    let texts = painted_texts(cx, window);
    assert!(texts.iter().any(|t| t == "creds"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Opaque"), "{texts:?}");
    assert!(
        texts.iter().any(|t| t == crate::ui::object::MASK),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("printed-value")),
        "{texts:?}"
    );
}

/// A Secret list with a masked `Token` column, in the order the tokens would not sort to.
fn secrets_with_tokens() -> Arc<KindSnapshot> {
    let rows = [("a", "z-value"), ("b", "m-value"), ("c", "a-value")]
        .into_iter()
        .map(|(name, token)| {
            Arc::new(Row {
                uid: format!("uid-{name}").into(),
                name: name.into(),
                namespace: Some("demo".into()),
                resource_version: "1".into(),
                generation: None,
                controller_owner: None,
                created: Some(0),
                labels: Box::new([]),
                cells: Box::new([Cell::Name, Cell::Text(token.into())]),
            })
        })
        .collect();
    Arc::new(KindSnapshot {
        cluster: "test".into(),
        kind: KindId::new("", "secrets"),
        namespaced: true,
        columns: vec![
            column("Name", ColumnRole::Name, ColumnType::String, 0),
            column("Token", ColumnRole::Value, ColumnType::String, 0),
        ]
        .into(),
        rows,
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    })
}

// covers UP-21: a masked column cannot be sorted, so no arrow claims an order the rows lack.
#[gpui_kit::test]
async fn a_masked_column_header_does_not_sort(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(cx, core, ("", "secrets", "Secret"), "Secrets", 900.);
    list.update(cx, |list, cx| list.set_snapshot(secrets_with_tokens(), cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Token").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| window.click("sort-Token", cx))
        .unwrap();
    cx.run_until_parked();
    list.read_with(cx, |list, _| {
        assert_eq!(list.query.sort, None);
        assert!(list.view_state().sort.is_none());
    });
    // The palette and automation refuse it up front instead of reporting a no-op.
    list.read_with(cx, |list, _| {
        use crate::ui::registry::{SortBy, SortByDescending};

        let sort = |column: &str, key: Option<&str>| SortBy {
            column: column.into(),
            key: key.map(str::to_owned),
        };
        assert!(list.check_sort::<SortBy>(&sort("Token", None)).is_err());
        assert!(
            list.check_sort::<SortByDescending>(&sort("", Some("server:Token")))
                .is_err()
        );
        assert!(list.check_sort::<SortBy>(&sort("Name", None)).is_ok());
        let offered = list.drawn_column_names();
        assert!(offered.iter().any(|c| c == "Name"), "{offered:?}");
        assert!(!offered.iter().any(|c| c == "Token"), "{offered:?}");
    });
    // A shown column still sorts.
    cx.update_window(window, |_, window, cx| window.click("sort-Name", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.view_state().sort.is_some()));
}

// covers UP-21: a sort remembered on a masked column stays suspended, without an arrow.
#[gpui_kit::test]
async fn a_remembered_sort_on_a_masked_column_is_suspended(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(cx, core, ("", "secrets", "Secret"), "Secrets", 900.);
    list.update(cx, |list, cx| {
        list.query.sort = Some(super::SortSpec {
            column: "server:Token".into(),
            descending: false,
        });
        list.set_snapshot(secrets_with_tokens(), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-a").is_some()
    })
    .await;
    cx.run_until_parked();
    let state = list.read_with(cx, |list, _| list.view_state());
    assert!(state.sort.is_none());
    let names: Vec<_> = state.rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
}

// covers UP-20: a column is not safe because of its header alone.
#[gpui_kit::test]
async fn a_repeated_safe_header_is_masked_in_a_secret_list(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(cx, core, ("", "secrets", "Secret"), "Secrets", 1600.);
    let columns: Arc<[Column]> = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("Namespace", ColumnRole::Namespace, ColumnType::String, 0),
        column("Type", ColumnRole::Value, ColumnType::String, 0),
        column("Data", ColumnRole::Value, ColumnType::Integer, 0),
        column("Age", ColumnRole::Age, ColumnType::Date, 0),
        column("Name", ColumnRole::Value, ColumnType::String, 0),
        column("Namespace", ColumnRole::Value, ColumnType::String, 0),
        column("Type", ColumnRole::Value, ColumnType::String, 0),
        column("Data", ColumnRole::Value, ColumnType::String, 0),
    ]
    .into();
    let row = Arc::new(Row {
        uid: "uid-creds".into(),
        name: "creds".into(),
        namespace: Some("demo".into()),
        resource_version: "1".into(),
        generation: None,
        controller_owner: None,
        created: Some(0),
        labels: Box::new([]),
        cells: Box::new([
            Cell::Name,
            Cell::Namespace,
            Cell::Text("Opaque".into()),
            Cell::Int(1),
            Cell::Age,
            Cell::Text("raw-name".into()),
            Cell::Text("raw-namespace".into()),
            Cell::Text("raw-type".into()),
            Cell::Text("raw-data".into()),
        ]),
    });
    let snapshot = Arc::new(KindSnapshot {
        cluster: "test".into(),
        kind: KindId::new("", "secrets"),
        namespaced: true,
        columns,
        rows: vec![row],
        state: SyncState::Synced,
        version: 1,
        ..Default::default()
    });
    list.update(cx, |list, cx| list.set_snapshot(snapshot, cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-creds").is_some()
    })
    .await;
    cx.run_until_parked();
    let texts = painted_texts(cx, window);
    assert!(!texts.iter().any(|t| t.starts_with("raw-")), "{texts:?}");
    assert!(texts.iter().any(|t| t == "creds"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "demo"), "{texts:?}");
    // All nine columns are drawn: both copies of Type and Data, and the extra Name and
    // Namespace, each with the mask.
    let drawn = list.read_with(cx, |list, _| list.drawn.len());
    assert_eq!(drawn, 9);
    let masks = texts
        .iter()
        .filter(|t| *t == crate::ui::object::MASK)
        .count();
    assert_eq!(masks, 6, "{texts:?}");
}

// covers UP-23: a cell that is cut offers its full text in a tooltip; one that fits has none.
#[gpui_kit::test]
async fn a_cut_cell_has_a_tooltip_and_a_fitting_cell_has_none(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let name = "podinfo-frontend-canary-7b9c8d5f4-abcde";
    let row = format!("uid-{name}");
    let (window, list) = open_sized(cx, core, "Pods", 360.);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", name, 0)], SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Restarts").is_some()
    })
    .await;
    cx.run_until_parked();
    let painted = painted_texts(cx, window);
    assert!(!painted.iter().any(|t| t == name), "not cut: {painted:?}");
    let fitting = hover_cell(cx, window, &row, "Restarts");
    assert!(
        fitting.is_empty(),
        "a fitting cell has a tooltip: {fitting:?}"
    );
    let cut = hover_cell(cx, window, &row, "Name");
    assert_eq!(cut.last().map(String::as_str), Some(name), "{cut:?}");
}

// covers UP-20, UP-21
#[gpui_kit::test]
async fn list_sorts_by_header_and_filters_by_namespace_and_text(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let data = pods(
        &[
            ("demo", "web", 3),
            ("demo", "api", 0),
            ("data", "db", 7),
            ("kube-system", "dns", 1),
        ],
        SyncState::Synced,
        1,
    );
    list.update(cx, |list, cx| list.set_snapshot(data.clone(), cx));

    // Snapshot order: namespace, then name.
    let expect = |order: &'static [&'static str]| {
        move |window: &mut Window, _: &mut gpui_kit::App| visible_rows(window, ALL) == order
    };
    cx.wait_for(
        window,
        WAIT,
        expect(&["uid-db", "uid-api", "uid-web", "uid-dns"]),
    )
    .await;

    // Header clicks: descending, ascending, back to the default order.
    cx.update_window(window, |_, window, cx| window.click("sort-Restarts", cx))
        .unwrap();
    cx.wait_for(
        window,
        WAIT,
        expect(&["uid-db", "uid-web", "uid-dns", "uid-api"]),
    )
    .await;
    cx.update_window(window, |_, window, cx| window.click("sort-Restarts", cx))
        .unwrap();
    cx.wait_for(
        window,
        WAIT,
        expect(&["uid-api", "uid-dns", "uid-web", "uid-db"]),
    )
    .await;

    // The sort survives an update that moves rows and changes the data.
    let updated = pods(
        &[
            ("demo", "web", 3),
            ("demo", "api", 9),
            ("data", "db", 7),
            ("kube-system", "dns", 1),
        ],
        SyncState::Synced,
        2,
    );
    list.update(cx, |list, cx| list.set_snapshot(updated, cx));
    cx.wait_for(
        window,
        WAIT,
        expect(&["uid-dns", "uid-web", "uid-db", "uid-api"]),
    )
    .await;

    cx.update_window(window, |_, window, cx| window.click("sort-Restarts", cx))
        .unwrap();
    cx.wait_for(
        window,
        WAIT,
        expect(&["uid-db", "uid-api", "uid-web", "uid-dns"]),
    )
    .await;

    // Namespace filter (several namespaces), then a text filter typed into the input.
    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["demo".into(), "kube-system".into()], cx)
    });
    cx.wait_for(window, WAIT, expect(&["uid-api", "uid-web", "uid-dns"]))
        .await;
    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("we", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, expect(&["uid-web"])).await;
    let count = list.read_with(cx, |list, _| list.shown().1);
    assert_eq!(count, 1);
    // UP-21: counted out of the 3 rows in the selected namespaces, not the 4 in the cluster,
    // which the tooltip adds.
    let count = list.read_with(cx, |list, _| list.row_count());
    assert_eq!(count.text, "1 of 3");
    assert_eq!(
        count.tip,
        "1 match the filter\n3 in 2 namespaces\n4 in all namespaces"
    );
    assert_eq!(
        list.read_with(cx, |list, _| list.view_state().count),
        "1 of 3"
    );

    // Nothing matches: the empty state explains that filters hide the rows.
    cx.update_window(window, |_, window, cx| window.input("zzz", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder").is_some() && visible_rows(window, ALL).is_empty()
    })
    .await;
}

// covers UP-20, UP-27
#[gpui_kit::test]
async fn list_shows_loading_stale_and_failed_states(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);

    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[], SyncState::Loading, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder").is_some()
    })
    .await;

    // Reconnecting keeps the rows, marked as possibly out of date.
    let rows = [("demo", "web", 0)];
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &rows,
                SyncState::Reconnecting {
                    error: Some("watch expired".into()),
                },
                2,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some() && window.try_find("list-banner").is_some()
    })
    .await;

    // Synced again: the banner goes away.
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&rows, SyncState::Synced, 3), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some() && window.try_find("list-banner").is_none()
    })
    .await;

    // Failed with no rows: the error replaces the table.
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[],
                SyncState::Failed {
                    error: "forbidden".into(),
                    cause: Some(RefusalCause::Denied),
                },
                4,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder").is_some() && window.try_find("row-uid-web").is_none()
    })
    .await;
}

// covers UP-27: with no rows from before the outage it says so, in the plain message that has no
// spinner, and rows that come with the state stay on screen as stale.
#[gpui_kit::test]
async fn an_outage_without_rows_says_reconnecting_not_loading(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let down = SyncState::Reconnecting {
        error: Some("the connection dropped".into()),
    };
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[], down.clone(), 1), cx)
    });
    cx.wait_for(window, WAIT, |_, cx| {
        let view = list.read(cx).view_state();
        view.placeholder == Some("reconnecting") && view.sync == "reconnecting"
    })
    .await;

    let rows = [("demo", "web", 0)];
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&rows, down.clone(), 2), cx)
    });
    cx.wait_for(window, WAIT, |window, cx| {
        let view = list.read(cx).view_state();
        window.try_find("row-uid-web").is_some()
            && view.placeholder.is_none()
            && view.sync == "reconnecting"
            && view.banners.iter().any(|b| b.id == "list-banner")
    })
    .await;
}

// covers UP-27
#[gpui_kit::test]
async fn live_waits_for_the_recovered_rows_even_if_the_outage_is_coalesced(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let rows = [("demo", "web", 0)];
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&rows, SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |_, cx| {
        list.read(cx).shown.version == 1 && !list.read(cx).computing
    })
    .await;
    let permits = list.update(cx, |list, _| list.hold_computes());
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&rows, SyncState::Synced, 2), cx);
        list.set_snapshot(pods(&rows, SyncState::Reconnecting { error: None }, 3), cx);
        assert_eq!(list.view_state().sync, "reconnecting");
        assert!(
            list.view_state()
                .banners
                .iter()
                .any(|b| b.id == "list-banner")
        );
        list.set_snapshot(pods(&[], SyncState::Synced, 4), cx);
        assert_eq!(list.view_state().sync, "reconnecting");
    });
    permits.try_send(()).unwrap();
    cx.wait_for(window, WAIT, |_, cx| list.read(cx).shown.version == 2)
        .await;
    list.update(cx, |list, _| {
        assert_eq!(list.view_state().sync, "reconnecting")
    });
    drop(permits);
    cx.wait_for(window, WAIT, |_, cx| {
        let view = list.read(cx).view_state();
        view.total == 0 && view.sync == "live"
    })
    .await;
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[], SyncState::Reconnecting { error: None }, 5), cx);
        assert_eq!(list.view_state().placeholder, Some("reconnecting"));
    });
}

// covers UP-27
#[gpui_kit::test]
async fn a_denied_list_checks_access_then_says_no_access(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let refused = |retrying: bool, cause| {
        let error = "pods is forbidden".to_owned();
        if retrying {
            SyncState::RetryingRefusal { error, cause }
        } else {
            SyncState::Failed { error, cause }
        }
    };
    let denied = Some(RefusalCause::Denied);
    // (state, rows, chip, placeholder, banner start)
    let rows = [("demo", "web", 0)];
    type Rows<'a> = &'a [(&'a str, &'a str, i64)];
    let cases: [(SyncState, Rows<'_>, _, _, _); 6] = [
        (
            refused(true, denied),
            &[],
            "checking access",
            Some("checking_access"),
            None,
        ),
        (
            refused(false, denied),
            &[],
            "no access",
            Some("no_access"),
            None,
        ),
        (
            refused(true, denied),
            &rows,
            "checking access",
            None,
            Some("Checking access"),
        ),
        (
            refused(false, denied),
            &rows,
            "no access",
            None,
            Some("No access"),
        ),
        // Not a denial: nothing may claim the account lacks access.
        (
            refused(true, Some(RefusalCause::NotFound)),
            &[],
            "reconnecting",
            Some("reconnecting"),
            Some("Reconnecting"),
        ),
        (refused(false, None), &[], "failed", Some("failed"), None),
    ];
    for (version, (state, shown, chip, placeholder, banner)) in cases.into_iter().enumerate() {
        list.update(cx, |list, cx| {
            list.set_snapshot(pods(shown, state.clone(), version as u64 + 1), cx)
        });
        // The rows and the state drawn with them land when the recompute does.
        cx.wait_for(window, WAIT, |_, cx| {
            let view = list.read(cx).view_state();
            let text = view.banners.iter().find(|b| b.id == "list-banner");
            view.sync == chip
                && view.total == shown.len()
                && view.placeholder == placeholder
                && match banner {
                    Some(start) => text.is_some_and(|b| b.text.starts_with(start)),
                    None => text.is_none(),
                }
        })
        .await;
    }
}

// covers UP-27
#[gpui_kit::test]
async fn a_denial_over_filtered_out_rows_does_not_mention_them(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let error = "pods is forbidden".to_owned();
    let cause = Some(RefusalCause::Denied);
    let cases = [
        (
            SyncState::RetryingRefusal {
                error: error.clone(),
                cause,
            },
            "checking access",
            "Checking access",
        ),
        (
            SyncState::Failed {
                error: error.clone(),
                cause,
            },
            "no access",
            "No access",
        ),
    ];
    for (version, (state, chip, status)) in cases.into_iter().enumerate() {
        list.update(cx, |list, cx| {
            list.set_namespaces(vec!["elsewhere".to_owned()], cx);
            list.set_snapshot(pods(&[("demo", "web", 0)], state, version as u64 + 1), cx)
        });
        cx.wait_for(window, WAIT, |_, cx| {
            let view = list.read(cx).view_state();
            view.sync == chip && view.placeholder == Some("no_match")
        })
        .await;
        let hidden = list.read_with(cx, |list, _| list.access_banner(status, &error));
        assert_eq!(hidden, format!("{status}: {error}"));

        list.update(cx, |list, cx| list.set_namespaces(Vec::new(), cx));
        cx.wait_for(window, WAIT, |_, cx| {
            list.read(cx).view_state().placeholder.is_none()
        })
        .await;
        let shown = list.read_with(cx, |list, _| list.access_banner(status, &error));
        assert_eq!(
            shown,
            format!("{status}. These rows may be out of date: {error}")
        );
    }
}

async fn open_fake_pods(
    cx: &mut TestAppContext,
    server: &FakeApiServer,
    dir: &std::path::Path,
) -> crate::ui::support_tests::TestWorkspace {
    let t = open_workspace_with(cx, dir, |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered(CONTEXT)
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({"kind": "pods"}),
    )
    .unwrap();
    t
}

// #1183: Home keeps the active cluster and list, but stops reading pod metrics.
#[gpui_kit::test]
async fn pod_usage_stops_on_home_and_resumes_on_return_to_the_list(cx: &mut TestAppContext) {
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_fake_pods(cx, &server, dir.path()).await;
    let list = t.list(cx).expect("a list is open");
    let polls = || {
        server
            .requests()
            .iter()
            .filter(|r| r.path == "/apis/metrics.k8s.io/v1beta1/pods")
            .count()
    };
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        matches!(shown.read(cx).usage.source(), UsageSource::Pods(..))
    })
    .await;
    let readings = |list: &ResourceList| match list.usage.source() {
        UsageSource::Pods(usage, _) => Some(Arc::clone(usage)),
        _ => None,
    };
    let old = list.read_with(cx, |list, _| readings(list)).unwrap();
    let before = polls();
    assert!(before > 0);
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    // Only after a full poll interval does the idle feed forget its last reading. The covered list
    // reads nothing, so the feed itself is asked.
    let core = t.model.read_with(cx, |model, _| model.core().clone());
    cx.wait_for(
        t.window,
        flint_core::metrics::POLL_INTERVAL + WAIT,
        move |_, _| {
            let telemetry = core.telemetry(CONTEXT);
            let source = UsageSource::of(UsageSubject::Pods, telemetry.as_ref());
            matches!(source, UsageSource::Hidden)
        },
    )
    .await;
    assert_eq!(polls(), before);
    t.activate(cx, CONTEXT).await;
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let list = list.read(cx);
        !list.is_stale() && readings(list).is_some_and(|usage| !Arc::ptr_eq(&usage, &old))
    })
    .await;
    assert!(polls() > before);
}

// covers UP-27
#[gpui_kit::test]
async fn a_real_403_goes_from_checking_to_no_access_without_reconnecting(cx: &mut TestAppContext) {
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    server.inject(Fault::forbidden().on(&Gvr::new("", "v1", "pods")));
    let dir = tempfile::tempdir().unwrap();
    let t = open_fake_pods(cx, &server, dir.path()).await;
    let list = t.list(cx).expect("a list is open");

    // Every state the list reports on its way, not only the ones a poll happens to see.
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = seen.clone();
    let _recording = cx.update(|cx| {
        cx.observe(&list, move |list, cx| {
            let view = list.read(cx).view_state();
            let banner = view.banners.iter().find(|b| b.id == "list-banner");
            assert!(
                banner.is_none(),
                "no rows to warn about: {:?}",
                banner.map(|b| &b.text)
            );
            assert_ne!(view.placeholder, Some("reconnecting"));
            let sync = view.sync.to_string();
            assert_ne!(sync, "reconnecting");
            let mut seen = record.borrow_mut();
            if seen.last() != Some(&sync) {
                seen.push(sync);
            }
        })
    });
    let done = list.clone();
    cx.wait_for(t.window, Duration::from_secs(30), move |_, cx| {
        let view = done.read(cx).view_state();
        view.sync == "no access" && view.placeholder == Some("no_access")
    })
    .await;
    let seen = seen.borrow();
    let checking = seen.iter().position(|s| s == "checking access");
    let refused = seen.iter().position(|s| s == "no access");
    assert!(
        matches!((checking, refused), (Some(c), Some(r)) if c < r),
        "checks access, then says so: {seen:?}"
    );
}

// covers UP-27
#[test]
fn only_a_denial_is_titled_as_access() {
    let title = |state: SyncState| super::access_title(&state, "Pods", None);
    let error = || "refused".to_owned();
    assert_eq!(
        title(SyncState::RetryingRefusal {
            error: error(),
            cause: Some(RefusalCause::Denied),
        })
        .as_deref(),
        Some("Checking access to Pods…")
    );
    assert_eq!(
        title(SyncState::Failed {
            error: error(),
            cause: Some(RefusalCause::Denied),
        })
        .as_deref(),
        Some("No access to Pods")
    );
    for cause in [Some(RefusalCause::NotFound), None] {
        assert_eq!(
            title(SyncState::Failed {
                error: error(),
                cause
            }),
            None
        );
        assert_eq!(
            title(SyncState::RetryingRefusal {
                error: error(),
                cause
            }),
            None
        );
    }
}

fn namespace_limit(listed: &[&str], denied: &[&str]) -> flint_core::NamespaceLimit {
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
    flint_core::NamespaceLimit {
        listed: names(listed),
        denied: names(denied),
        reason: "server text \"quoted-user\"".into(),
        revisions: vec![1; listed.len()],
        unlisted: 0,
        ..Default::default()
    }
}

// covers UP-27: a denial of every namespace tried names them, and only a denial does.
#[test]
fn a_denied_limited_list_names_its_namespaces() {
    let failed = |cause| SyncState::Failed {
        error: "server text \"quoted-user\"".into(),
        cause,
    };
    let denied = failed(Some(RefusalCause::Denied));
    let title = |state: &SyncState, limit| super::access_title(state, "Pods", Some(&limit));
    assert_eq!(
        title(&denied, namespace_limit(&[], &["demo"])).as_deref(),
        Some("No access to Pods in demo")
    );
    assert_eq!(
        title(&denied, namespace_limit(&[], &["demo", "team-a"])).as_deref(),
        Some("No access to Pods in 2 namespaces")
    );
    assert_eq!(
        title(&denied, namespace_limit(&[], &[])).as_deref(),
        Some("No access to Pods")
    );
    for cause in [Some(RefusalCause::NotFound), None] {
        assert_eq!(title(&failed(cause), namespace_limit(&[], &["demo"])), None);
    }
}

// covers UP-27: a namespace whose list failed may be missing rather than forbidden, so the
// banner claims neither, and no server text reaches it.
#[test]
fn the_limited_banner_does_not_call_a_failed_namespace_forbidden() {
    let text = super::limited_text(
        "Pods",
        &namespace_limit(&["demo"], &["gone"]),
        super::NamespacePick::Filter,
    );
    assert_eq!(
        text,
        "Showing Pods in 1 namespace only (demo): you may not list Pods in all namespaces. \
         Could not list Pods in: gone."
    );
    assert!(!text.contains("Not allowed"), "{text}");
    assert!(!text.contains("quoted-user"), "{text}");
}

// A list that tried namespaces, was refused in each and left more out past its cap still
// says how many it left out; one that left none out has its state say why (#143).
#[test]
fn a_list_refused_in_every_namespace_tried_counts_those_left_out() {
    let mut limit = namespace_limit(&[], &["gone"]);
    assert_eq!(super::limited_banner("Pods", &limit), None);
    limit.unlisted = 1;
    assert_eq!(
        super::limited_banner("Pods", &limit).as_deref(),
        Some(
            "Could not list Pods in: gone. 1 more namespace was not listed: pick it in the \
             namespace filter."
        )
    );
}

// A list that left namespaces out past its cap says how many, and how to list them (#143).
#[test]
fn the_limited_banner_counts_namespaces_left_out() {
    let mut limit = namespace_limit(&["demo"], &[]);
    limit.unlisted = 3;
    let text = super::limited_text("Pods", &limit, super::NamespacePick::Filter);
    assert!(
        text.ends_with(
            " 3 more namespaces were not listed: pick the ones you need in the namespace filter."
        ),
        "{text}"
    );
}

// covers UP-20
#[gpui_kit::test]
async fn wide_columns_appear_only_when_toggled(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", "web", 0)], SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Restarts").is_some() && window.try_find("sort-Node").is_none()
    })
    .await;
    cx.update_window(window, |_, window, cx| window.click("toggle-wide", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Node").is_some()
    })
    .await;
}

// #1231: Problems and Wide toggles expose their on/off state to assistive technology.
#[gpui_kit::test]
async fn wide_and_problems_toggles_report_their_checked_state(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", "web", 0)], SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("toggle-wide").is_some() && window.try_find("toggle-problems").is_some()
    })
    .await;
    let checked = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).checked()
        })
        .unwrap()
    };
    assert_eq!(checked(cx, "toggle-wide"), Some(false));
    assert_eq!(checked(cx, "toggle-problems"), Some(false));

    cx.update_window(window, |_, window, cx| window.click("toggle-wide", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.find("toggle-wide").checked() == Some(true)
    })
    .await;
    assert_eq!(checked(cx, "toggle-problems"), Some(false));

    cx.update_window(window, |_, window, cx| window.click("toggle-problems", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.find("toggle-problems").checked() == Some(true)
    })
    .await;
    assert_eq!(checked(cx, "toggle-wide"), Some(true));

    cx.update_window(window, |_, window, cx| window.click("toggle-wide", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.find("toggle-wide").checked() == Some(false)
    })
    .await;
    cx.update_window(window, |_, window, cx| window.click("toggle-problems", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.find("toggle-problems").checked() == Some(false)
    })
    .await;
}

// covers UP-23 (selection opens the detail); also the list's part of UP-33 (arrows)
#[gpui_kit::test]
async fn clicking_and_arrows_select_rows(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&list, move |_, event: &super::ListEvent, _| {
            if let super::ListEvent::Selected(selected) = event {
                seen.borrow_mut()
                    .push(selected.as_ref().map(|s| s.name.clone()));
            }
        })
    });
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[("demo", "api", 0), ("demo", "web", 0)],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        window.click("row-uid-api", cx);
        window.press("down", cx);
        window.press("escape", cx);
    })
    .unwrap();
    assert_eq!(
        *events.borrow(),
        [Some("api".to_owned()), Some("web".to_owned()), None]
    );
}

// The registry drives the list by name, through the handlers its keys and clicks use.
#[gpui_kit::test]
async fn registered_actions_drive_the_list(cx: &mut TestAppContext) {
    use crate::ui::registry::{self, ActionError};
    use serde_json::json;

    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[("demo", "api", 0), ("demo", "web", 2), ("data", "db", 1)],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some()
    })
    .await;
    let focus = list.read_with(cx, |list, _| list.focus_handle().clone());
    let dispatch = |cx: &mut TestAppContext, name: &str, args: serde_json::Value| {
        cx.update_window(window, |_, window, cx| {
            window.focus(&focus, cx);
            registry::dispatch(name, args, window, cx)
        })
        .unwrap()
    };
    let selected = |cx: &mut TestAppContext| {
        list.read_with(cx, |list, _| list.selected.as_ref().map(|s| s.name.clone()))
    };

    dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected(cx).as_deref(), Some("web"));

    dispatch(cx, "resource_list::SelectFirst", serde_json::Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(selected(cx).as_deref(), Some("db"));

    // Sorting by a column, as a header click does: descending restarts.
    dispatch(cx, "resource_list::SortBy", json!({"column": "Restarts"})).unwrap();
    let expect = ["uid-web", "uid-db", "uid-api"];
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &expect) == expect
    })
    .await;

    // Requesting the current direction leaves it selected instead of cycling.
    dispatch(
        cx,
        "resource_list::SortByDescending",
        json!({"column": "Restarts"}),
    )
    .unwrap();
    assert!(list.read_with(cx, |list, _| {
        list.query.sort.as_ref().is_some_and(|sort| sort.descending)
    }));

    dispatch(
        cx,
        "resource_list::SortByAscending",
        json!({"column": "Restarts", "key": "server:Restarts"}),
    )
    .unwrap();
    let expect = ["uid-api", "uid-db", "uid-web"];
    cx.wait_for(window, WAIT, move |window, _| {
        visible_rows(window, &expect) == expect
    })
    .await;

    dispatch(cx, "resource_list::ToggleWide", serde_json::Value::Null).unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Node").is_some()
    })
    .await;

    dispatch(cx, "resource_list::CloseDetail", serde_json::Value::Null).unwrap();
    cx.run_until_parked();
    assert_eq!(selected(cx), None);

    // Nothing in this window handles the detail pane's actions, and bad input is refused.
    assert_eq!(
        dispatch(cx, "detail::Close", serde_json::Value::Null),
        Err(ActionError::NotAvailable("detail::Close".into()))
    );
    assert!(matches!(
        dispatch(cx, "resource_list::SelectRow", json!({"row": 1})),
        Err(ActionError::InvalidArgs { .. })
    ));
    assert_eq!(
        dispatch(cx, "nope::Nothing", serde_json::Value::Null),
        Err(ActionError::Unknown("nope::Nothing".into()))
    );
}

// The list's part of the automation `state`: rows as drawn, in order, with the selection.
#[gpui_kit::test]
async fn view_state_reports_the_rows_as_drawn(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.placeholder, Some("loading"));
    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &[("demo", "api", 0), ("demo", "web", 2)],
                SyncState::Synced,
                1,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some()
    })
    .await;
    list.update(cx, |list, cx| {
        list.select_when_listed(Some("demo".into()), "web".into(), cx)
    });
    cx.run_until_parked();
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.sync, "live");
    assert_eq!((state.total, state.shown), (2, 2));
    assert_eq!(state.placeholder, None);
    assert_eq!(state.columns, ["Name", "Namespace", "Restarts"]);
    let rows: Vec<(&str, bool, &str)> = state
        .rows
        .iter()
        .map(|r| (r.name.as_str(), r.selected, r.cells[2].as_str()))
        .collect();
    assert_eq!(rows, [("api", false, "0"), ("web", true, "2")]);
    let row = |name: &str| crate::ui::registry::SelectRow {
        namespace: Some("demo".into()),
        name: name.into(),
    };
    assert!(list.read_with(cx, |list, _| list.check_select_row(&row("api")).is_ok()));
    assert!(list.read_with(cx, |list, _| list.check_select_row(&row("nope")).is_err()));
}

// A snapshot with other columns replaces the drawn ones at once: the automation state read
// before the next frame names the new columns (it named the old ones, or panicked when the new
// snapshot had fewer).
#[gpui_kit::test]
async fn new_columns_are_reported_before_the_next_frame(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", "api", 0)], SyncState::Synced, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-api").is_some()
    })
    .await;
    let mut fewer = (*pods(&[("demo", "api", 0)], SyncState::Synced, 2)).clone();
    fewer.columns = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("Age", ColumnRole::Value, ColumnType::String, 0),
    ]
    .into();
    fewer.rows = vec![Arc::new(Row {
        controller_owner: None,
        cells: Box::new([Cell::Name, Cell::Text("1d".into())]),
        ..(*fewer.rows[0]).clone()
    })];
    let state = list.update(cx, |list, cx| {
        list.apply(Arc::new(fewer), vec![0].into(), None, None, false, cx);
        list.view_state()
    });
    assert_eq!(state.columns, ["Name", "Age"]);
    assert_eq!(state.rows[0].cells, ["api", "1d"]);
    // And back to more columns, which the stale indexes reported only in part.
    let state = list.update(cx, |list, cx| {
        let more = pods(&[("demo", "api", 3)], SyncState::Synced, 3);
        list.apply(more, vec![0].into(), None, None, false, cx);
        list.view_state()
    });
    assert_eq!(state.columns, ["Name", "Namespace", "Restarts"]);
    assert_eq!(state.rows[0].cells, ["api", "demo", "3"]);
}

// A limited list that no longer covers the selected object's namespace says nothing about it:
// it is gone only once that namespace is listed anew without it.
#[gpui_kit::test]
async fn a_selection_outlives_its_namespace_leaving_a_limited_list(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let gone = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = gone.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&list, move |_, event: &super::ListEvent, _| {
            if matches!(event, super::ListEvent::SelectedGone) {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        })
    });
    let limited = |rows: &[(&str, &str, i64)], listed: &str, revision: u64, version: u64| {
        let mut snapshot = (*pods(rows, SyncState::Synced, version)).clone();
        snapshot.limited_to = Some(Arc::new(flint_core::NamespaceLimit {
            listed: vec![listed.into()],
            denied: Vec::new(),
            reason: "pods is forbidden".into(),
            revisions: vec![revision],
            unlisted: 0,
            ..Default::default()
        }));
        Arc::new(snapshot)
    };
    let web = [("demo", "web", 0)];
    list.update(cx, |list, cx| {
        list.set_snapshot(limited(&web, "demo", 5, 1), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("row-uid-web", cx);
    })
    .unwrap();
    cx.run_until_parked();
    list.update(cx, |list, cx| {
        list.selected_seen = Some(5);
        list.set_snapshot(limited(&[], "team-a", 6, 2), cx)
    });
    // The rows are computed off the test's executor: wait until these are the ones applied.
    cx.wait_for(window, WAIT, |_, cx| list.read(cx).shown.version == 2)
        .await;
    assert_eq!(gone.load(std::sync::atomic::Ordering::SeqCst), 0);

    list.update(cx, |list, cx| {
        list.set_snapshot(limited(&[], "demo", 7, 3), cx)
    });
    cx.wait_for(window, WAIT, |_, cx| list.read(cx).shown.version == 3)
        .await;
    assert_eq!(gone.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// covers UP-21, UP-27: banners over the rows. A list the user may not read in every namespace
// says which namespaces it shows; a failed list that still has rows keeps them under a banner
// saying they may be out of date, until it syncs again.
#[gpui_kit::test]
async fn banners_say_what_the_rows_cover(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let rows = [("demo", "web", 0), ("team-a", "api", 0)];
    let mut limited = (*pods(&rows, SyncState::Synced, 1)).clone();
    limited.limited_to = Some(Arc::new(flint_core::NamespaceLimit {
        listed: vec!["demo".into(), "team-a".into()],
        denied: Vec::new(),
        reason: "pods is forbidden".into(),
        revisions: vec![1, 1],
        unlisted: 0,
        ..Default::default()
    }));
    list.update(cx, |list, cx| list.set_snapshot(Arc::new(limited), cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-limited").is_some()
            && window.try_find("row-uid-api").is_some()
            && window.try_find("list-banner").is_none()
    })
    .await;

    list.update(cx, |list, cx| {
        list.set_snapshot(
            pods(
                &rows,
                SyncState::Failed {
                    error: "connection refused".into(),
                    cause: None,
                },
                2,
            ),
            cx,
        )
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-banner").is_some()
            && window.try_find("row-uid-web").is_some()
            && window.try_find("list-limited").is_none()
    })
    .await;

    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&rows, SyncState::Synced, 3), cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-banner").is_none() && window.try_find("row-uid-web").is_some()
    })
    .await;
}

// covers UP-21: in the main window, Home and End jump to the ends of the list, the arrows move
// the selection, Focus Filter's key moves focus to the text filter (where typing narrows the
// list), and the arrows leave the selection alone while typing there.
#[gpui_kit::test]
async fn keys_drive_the_list_in_the_main_window(cx: &mut TestAppContext) {
    use crate::ui::support_tests::open_workspace;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(
        cx,
        &[("demo", "api", 0), ("demo", "db", 0), ("demo", "web", 0)],
    )
    .await;
    t.press(cx, "end");
    assert_eq!(t.selected(cx).as_deref(), Some("web"));
    t.press(cx, "up");
    assert_eq!(t.selected(cx).as_deref(), Some("db"));
    t.press(cx, "home");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));

    t.press_key_of(cx, "resource_list::FocusFilter");
    let filter_focused = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            window.within("list-filter").find("input-state").focused()
        })
        .unwrap();
    assert_eq!(filter_focused, Some(true));
    t.type_text(cx, "we");
    let list = t.list(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| list.read(cx).shown().1 == 1)
        .await;
    t.press(cx, "down");
    assert_eq!(t.selected(cx).as_deref(), Some("api"));
}

// covers UP-21 (#406): with nothing selected, Down from the filter selects the first row left
// by the filter and opens it. Enter only moves focus back to the rows.
#[gpui_kit::test]
async fn down_from_the_filter_selects_the_first_row(cx: &mut TestAppContext) {
    use crate::ui::support_tests::open_workspace;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(
        cx,
        &[
            ("demo", "api", 0),
            ("demo", "web-a", 0),
            ("demo", "web-b", 0),
        ],
    )
    .await;
    assert_eq!(t.selected(cx), None);

    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let list = t.list(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| list.read(cx).shown().1 == 2)
        .await;
    t.press(cx, "enter");
    assert_eq!(t.selected(cx), None, "Enter selects nothing");
    t.press_key_of(cx, "resource_list::FocusFilter");

    t.press(cx, "down");
    assert_eq!(t.selected(cx).as_deref(), Some("web-a"));
    assert!(t.detail(cx).is_some(), "the row opened");
    let filter_focused = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            window.within("list-filter").find("input-state").focused()
        })
        .unwrap();
    assert_ne!(filter_focused, Some(true), "focus left the filter");
}

// covers UP-21 (#406): Down while the filter's rows are still being computed waits for them, so
// it never opens a row the filter hides. Going back to the filter meanwhile cancels it.
#[gpui_kit::test]
async fn down_from_the_filter_waits_for_its_rows(cx: &mut TestAppContext) {
    use crate::ui::support_tests::open_workspace;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(
        cx,
        &[
            ("demo", "api", 0),
            ("demo", "web-a", 0),
            ("demo", "web-b", 0),
        ],
    )
    .await;
    let list = t.list(cx).unwrap();
    t.press_key_of(cx, "resource_list::FocusFilter");

    let permits = list.update(cx, |list, _| list.hold_computes());
    t.type_text(cx, "web-b");
    t.press(cx, "down");
    assert_eq!(t.selected(cx), None, "the old rows are not selected");
    t.press_key_of(cx, "resource_list::FocusFilter");
    for _ in 0..8 {
        permits.try_send(()).unwrap();
    }
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| shown.read(cx).shown().1 == 1)
        .await;
    cx.run_until_parked();
    assert_eq!(t.selected(cx), None, "back in the filter, it was cancelled");

    let permits = list.update(cx, |list, _| list.hold_computes());
    t.press(cx, "backspace");
    t.press(cx, "down");
    assert_eq!(t.selected(cx), None, "still computing");
    for _ in 0..8 {
        permits.try_send(()).unwrap();
    }
    cx.wait_for(t.window, WAIT, move |_, cx| {
        list.read(cx).selected_name().as_deref() == Some("web-a")
    })
    .await;
    assert!(t.detail(cx).is_some(), "the row opened");
}

/// A quick measure of what one frame of a 10,000-row list costs on the UI thread (layout and
/// paint of the visible rows, in the headless test window). Ignored: run it in release mode
/// with `--ignored --nocapture` to compare changes to the row rendering.
#[gpui_kit::test]
#[ignore = "measurement: run with --release --ignored --nocapture"]
async fn measure_frame_cost_with_10k_rows(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    let rows: Vec<(String, String, i64)> = (0..10_000)
        .map(|i| (format!("ns-{}", i % 50), format!("pod-{i:05}"), i % 7))
        .collect();
    let refs: Vec<(&str, &str, i64)> = rows
        .iter()
        .map(|(ns, n, r)| (ns.as_str(), n.as_str(), *r))
        .collect();
    let data = pods(&refs, SyncState::Synced, 1);
    list.update(cx, |list, cx| list.set_snapshot(data, cx));
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-pod-00000").is_some()
    })
    .await;
    let frames = 300usize;
    let mut times = Vec::with_capacity(frames);
    for _ in 0..frames {
        let started = std::time::Instant::now();
        cx.update_window(window, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        times.push(started.elapsed());
    }
    times.sort();
    let (p50, p95) = (times[frames / 2], times[frames * 95 / 100]);
    eprintln!("10k rows: p50 {p50:?}, p95 {p95:?} per frame (headless, {frames} frames)");
}

// A closed list is freed, with its filter: when another kind replaces it (focus moves to the
// new list), and when a cluster switch closes it (the workspace takes focus back). Each list is
// closed with its filter focused, so the window holds the filter as its focused text field
// (gpui-component's `WindowState`, a strong handle) until asked after focus moved on. Nothing
// else the list registered (for the next frame, its tasks) keeps it alive either. With
// GPUI_LEAK_DETECTION=1 a failure lists the live handles.
//
// Not `assert_no_new_leaks`: each cluster switch also rebuilds the other cluster's screen (its
// Retry buttons' focus handles are new and alive), which is not the list's.
#[gpui_kit::test]
async fn a_closed_list_is_released(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{
        assert_focused_input, open_workspace, pods, standard_sections, weaken,
    };

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    let filtering = |cx: &mut TestAppContext| {
        t.press_key_of(cx, "resource_list::FocusFilter");
        cx.run_until_parked();
        assert_focused_input(cx, t.window, "the filter");
        let list = t.list(cx).unwrap();
        let filter = list.read_with(cx, |l, _| l.filter.downgrade());
        (weaken(list), filter)
    };

    // Replaced by another kind.
    t.open_kind(cx, "pods", pods(&[("demo", "api", 0)])).await;
    let (pods_list, pods_filter) = filtering(cx);
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({"kind": "services"}),
    )
    .unwrap();
    cx.run_until_parked();
    pods_list.assert_released();
    pods_filter.assert_released();

    // Closed by a cluster switch.
    let (services_list, services_filter) = filtering(cx);
    t.activate(cx, "kind-beta").await;
    cx.run_until_parked();
    assert!(t.list(cx).is_none());
    services_list.assert_released();
    services_filter.assert_released();
}

// A list whose filter had focus when a dock tab took it, closed by a cluster switch before it
// draws again, is freed: no list opens on the new cluster (no saved view) and focus stays in
// the dock, so only the switch itself can let the window drop the field.
#[gpui_kit::test]
async fn a_list_closed_by_a_switch_from_the_dock_is_released(cx: &mut TestAppContext) {
    use crate::ui::log_view::LogRequest;
    use crate::ui::support_tests::{
        assert_focused_input, open_workspace, pods, standard_sections, weaken,
    };
    use flint_core::{LogSubject, LogTarget};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(cx, "pods", pods(&[("demo", "api", 0)])).await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    cx.run_until_parked();
    assert_focused_input(cx, t.window, "the filter");
    let list = t.list(cx).unwrap();
    let filter = list.read_with(cx, |l, _| l.filter.downgrade());
    let list = weaken(list);

    // A log tab takes focus, and the cluster switches before the list draws again.
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let request = LogRequest {
                cluster: "kind-alpha".into(),
                subject: LogSubject::Pod(LogTarget {
                    namespace: "demo".into(),
                    pod: "api".into(),
                    container: None,
                }),
                previous: false,
            };
            ws.open_logs(request, true, window, cx);
        });
        // The core reports the switch (as after SelectCluster) in the same update, before
        // anything is drawn.
        t.model.update(cx, |m, cx| {
            m.feed(
                flint_core::Event::ActiveChanged(Some("kind-beta".into())),
                cx,
            )
        });
    })
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, crate::ui::support_tests::WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-beta")
    })
    .await;
    cx.run_until_parked();
    assert!(t.list(cx).is_none());
    list.assert_released();
    filter.assert_released();
}

#[gpui_kit::test]
async fn a_missing_namespace_is_named_with_a_way_out(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[("demo", "web", 0)], SyncState::Synced, 1), cx);
        list.set_namespaces(vec!["dem".to_owned()], cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder").is_some()
            && window.try_find("show-all-namespaces").is_some()
    })
    .await;
}

fn show_pod_with_problems_on(cx: &mut TestAppContext, list: &Entity<ResourceList>, name: &str) {
    let problems = super::problems_tests::checked_with_pod("web", "uid-web", &["uid-healthy"]);
    list.update(cx, |list, cx| {
        list.set_problems([("test".to_owned(), problems)].into(), cx);
        list.problems.toggle();
        list.set_snapshot(pods(&[("default", name, 0)], SyncState::Synced, 1), cx);
    });
}

/// The title and detail the list's placeholder shows.
fn placeholder_texts(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.run_until_parked();
    cx.update_window(window, |_, window, _| {
        ["list-placeholder-title", "list-placeholder-detail"]
            .into_iter()
            .filter_map(|id| window.try_find(id))
            .filter_map(|element| element.label().map(str::to_owned))
            .collect()
    })
    .unwrap()
}

// covers #1227: turning off Problems would still leave the text filter with no matches.
#[gpui_kit::test]
async fn a_text_filter_with_no_matches_explains_the_empty_list_with_problems_on(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    show_pod_with_problems_on(cx, &list, "web");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-web").is_some()
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        window.click("list-filter", cx);
        window.input("api", cx);
    })
    .unwrap();
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder-title").is_some()
    })
    .await;
    let texts = placeholder_texts(cx, window);
    assert!(
        texts.iter().any(|text| text == "No Pods match the filters"),
        "{texts:?}"
    );
}

// #1454: a row kept only because nothing judged it yet is told from a reported problem.
#[gpui_kit::test]
async fn a_row_not_judged_yet_is_marked_with_problems_on(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    show_pod_with_problems_on(cx, &list, "web");
    list.update(cx, |list, cx| {
        let rows = [("default", "fresh", 0), ("default", "web", 0)];
        list.set_snapshot(pods(&rows, SyncState::Synced, 2), cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("row-uid-fresh").is_some() && window.try_find("row-uid-web").is_some()
    })
    .await;
    let marks = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            ["unjudged-uid-fresh", "unjudged-uid-web"].map(|id| window.try_find(id).is_some())
        })
        .unwrap()
    };
    assert_eq!(marks(cx), [true, false]);
    // #1468: each says so on a line of its own, and the selected one again under the list.
    list.update(cx, |list, cx| {
        list.select_when_listed(Some("default".into()), "web".into(), cx);
    });
    cx.run_until_parked();
    let labels = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            ["reason-uid-fresh", "reason-uid-web", "list-selected-reason"].map(|id| {
                let found = window.try_find(id);
                found.and_then(|found| found.label().map(|label| label.to_string()))
            })
        })
        .unwrap();
    let [fresh, web, selected] = labels.map(|label| label.unwrap());
    assert_eq!(fresh, super::problems::UNJUDGED);
    assert_eq!(web, "Container keeps crashing and restarting");
    assert_eq!(selected, format!("web: {web}"));
    list.update(cx, |list, cx| {
        list.problems.toggle();
        cx.notify();
    });
    assert_eq!(
        marks(cx),
        [false, false],
        "nothing is hidden, so nothing is marked"
    );
}

// #1468: a list narrowed by a problem count says why each row is in it, whatever its problems
// are now; one narrowed by a count of held objects or by Show Pods says nothing of problems.
#[gpui_kit::test]
async fn only_a_problem_counts_list_says_why(cx: &mut TestAppContext) {
    use super::{CountedObjects, FoundBy, ObjectFilter};
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    show_pod_with_problems_on(cx, &list, "web");
    let mut objects = CountedObjects::default();
    objects.insert(Some("default"), "web", Some("uid-web"));
    let objects = Arc::new(objects);
    let web = FoundBy::Workload("web".into());
    let mut tall = None;
    for (found_by, healthy) in [
        (FoundBy::Overview, false),
        (FoundBy::Overview, true),
        (FoundBy::Held, false),
        (web, false),
    ] {
        let problems = if healthy {
            super::problems_tests::healthy(&["uid-web"])
        } else {
            super::problems_tests::checked_with_pod("web", "uid-web", &[])
        };
        let counted = ObjectFilter {
            label: "pods".into(),
            found_by: found_by.clone(),
            objects: objects.clone(),
        };
        cx.update_window(window, |_, window, cx| {
            list.update(cx, |list, cx| {
                list.set_problems([("test".to_owned(), problems)].into(), cx);
                list.show_counted(counted, window, cx);
            })
        })
        .unwrap();
        // The rows are filtered on the core's own thread.
        cx.wait_for(window, WAIT, |window, _| {
            window.try_find("row-uid-web").is_some()
        })
        .await;
        let (says, height) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let height = f32::from(window.find("row-uid-web").bounds().size.height);
                (window.try_find("reason-uid-web").is_some(), height)
            })
            .unwrap();
        if found_by == FoundBy::Overview {
            assert!(says, "healthy: {healthy}");
            assert_eq!(*tall.get_or_insert(height), height, "healthy: {healthy}");
        } else {
            assert!(!says, "{found_by:?}");
            assert!(height < tall.unwrap(), "{found_by:?}");
        }
    }
}

#[gpui_kit::test]
async fn a_missing_namespace_keeps_its_way_out_with_problems_on(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    show_pod_with_problems_on(cx, &list, "web");
    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["dem".to_owned()], cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("missing-namespace-text").is_some()
            && window.try_find("show-all-namespaces").is_some()
    })
    .await;
}

#[gpui_kit::test]
async fn problems_reports_no_problems_for_a_healthy_pod_in_the_selected_namespace(
    cx: &mut TestAppContext,
) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| {
        list.set_namespaces(vec!["default".to_owned()], cx)
    });
    show_pod_with_problems_on(cx, &list, "healthy");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder-title").is_some()
    })
    .await;
    let texts = placeholder_texts(cx, window);
    assert!(
        texts.iter().any(|text| text == "No problems found in Pods"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Turn off Problems to see every row."),
        "{texts:?}"
    );
}

#[gpui_kit::test]
async fn problems_alone_reports_no_problems_for_a_healthy_pod(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    show_pod_with_problems_on(cx, &list, "healthy");
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-placeholder-title").is_some()
    })
    .await;
    let texts = placeholder_texts(cx, window);
    assert!(
        texts.iter().any(|text| text == "No problems found in Pods"),
        "{texts:?}"
    );
}

// covers #251: the keyboard menu anchors to the shown table, not to the rows inside it, which
// move left when the columns are scrolled sideways.
#[test]
fn the_keyboard_row_menu_anchors_inside_the_shown_table() {
    use gpui_kit::{point, px, size};

    let shown = Bounds::new(point(px(200.), px(40.)), size(px(600.), px(300.)));
    // The rows are wider than the pane and scrolled 120 px to the left.
    let rows = Bounds::new(point(px(80.), px(64.)), size(px(1200.), px(276.)));
    let at = |scrolled: f32, ix: usize| {
        super::row_menu_anchor(shown, rows, px(scrolled), ix, px(super::ROW_HEIGHT))
    };
    let p = at(0., 2);
    assert_eq!(
        p.x,
        px(232.),
        "the shown table's left edge, not the scrolled rows'"
    );
    let row = super::ROW_HEIGHT;
    assert_eq!(p.y, px(64. + 3. * row), "under the row");
    // A row scrolled out above or below is kept inside the shown rows.
    assert_eq!(at(-480., 0).y, px(64. + row));
    assert_eq!(at(0., 40).y, px(340.));
}

#[test]
fn usage_headers_keep_the_description_and_show_the_metric_specific_threshold() {
    use flint_core::thresholds::{ThresholdMetric, ThresholdOverrides, Thresholds};

    let mut custom = ThresholdOverrides::default();
    custom.set(ThresholdMetric::CpuPercent, Some(65)).unwrap();
    custom
        .set(ThresholdMetric::MemoryPercent, Some(82))
        .unwrap();
    let mut usage = super::ListUsage::default();
    usage.set_thresholds(Thresholds::default().merged(&custom));

    for (name, role, threshold) in [
        ("CPU", ColumnRole::CpuUsage, 65),
        ("Memory", ColumnRole::MemoryUsage, 82),
    ] {
        let mut metric = column(name, role, ColumnType::Number, 0);
        metric.description = "Current usage".into();
        let tip = super::header_tooltip(&metric, &usage, &KindId::pods(), None);
        assert_eq!(
            tip,
            format!(
                "{name}\nCurrent usage\n{}",
                super::list_usage_bar::legend(threshold, false)
            )
        );
        let node_tip = super::header_tooltip(&metric, &usage, &KindId::new("", "nodes"), None);
        assert!(
            node_tip.contains(&super::list_usage_bar::legend(threshold, true)),
            "{node_tip}"
        );
    }
}

// covers #1007: usage bars start at the same x in a column, whatever the width of a row's value
// and whether or not it carries the Over marker.
#[gpui_kit::test]
async fn usage_bars_line_up_whatever_the_value(cx: &mut TestAppContext) {
    use flint_core::metrics::{ContainerMetrics, Cpu, Memory, PodBudgetCheck, PodMetrics, Usage};
    use flint_core::telemetry::{PodIndex, PodRecord};
    const AT: i64 = 1_000;
    const WINDOW: i64 = 15;
    let pods = [
        (
            "uid-s",
            "3m",
            3,
            r#"{"limits": {"cpu": "100m", "memory": "2Mi"}}"#,
        ),
        ("uid-m", "110m", 110, r#"{"limits": {"cpu": "200m"}}"#),
        ("uid-o", "150m", 150, r#"{"requests": {"cpu": "100m"}}"#),
    ];
    let mut usage = std::collections::BTreeMap::new();
    let mut records = Vec::new();
    let template = pod_like("pods", "x", "Running");
    let mut rows = Vec::new();
    for (uid, name, millis, resources) in pods {
        let sample = PodMetrics {
            namespace: "a".into(),
            name: name.into(),
            timestamp: Some(jiff::Timestamp::from_second(AT).unwrap()),
            window: Some(jiff::SignedDuration::from_secs(WINDOW)),
            containers: vec![ContainerMetrics {
                name: "app".into(),
                usage: Usage {
                    cpu: Cpu::from_nanos(millis * 1_000_000),
                    memory: Memory::from_bytes(1 << 20),
                },
            }],
        }
        .sample();
        usage.insert(("a".to_owned(), name.to_owned()), sample);
        let spec = serde_json::from_value(serde_json::json!({
            "containers": [{"name": "app", "resources": serde_json::from_str::<serde_json::Value>(resources).unwrap()}]
        }))
        .unwrap();
        records.push((
            uid,
            PodRecord {
                namespace: "a".into(),
                name: name.into(),
                created: Some(AT - WINDOW),
                budget: PodBudgetCheck::of(&spec),
                node: None,
                owner: None,
                finished: false,
            },
        ));
        let mut row = (*template.rows[0]).clone();
        row.uid = uid.into();
        row.name = name.into();
        row.namespace = Some("a".into());
        row.created = Some(AT - WINDOW);
        rows.push(Arc::new(row));
    }
    let snapshot = Arc::new(KindSnapshot {
        rows,
        ..(*template).clone()
    });
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 1300.);
    let source = super::list_usage::UsageSource::Pods(
        Arc::new(usage),
        Some(PodIndex::for_tests(records, Default::default())),
    );
    list.update(cx, |list, cx| {
        list.pin_usage_source(source, cx);
        list.set_namespaces(vec!["a".to_owned()], cx);
        list.set_snapshot(snapshot, cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("usage-bar-uid-o-CpuUsage").is_some()
    })
    .await;
    cx.run_until_parked();
    let lefts: Vec<f32> = cx
        .update_window(window, |_, window, _| {
            let memory = window.find("usage-bar-uid-s-MemoryUsage").bounds();
            let cpu = window.find("sort-CPU").bounds();
            assert!(
                memory.origin.x - (cpu.origin.x + cpu.size.width)
                    >= px(super::USAGE_GROUP_GAP + 4.)
            );
            ["uid-s", "uid-m", "uid-o"]
                .map(|uid| {
                    let id = format!("usage-bar-{uid}-CpuUsage");
                    f32::from(window.find(id).bounds().origin.x)
                })
                .to_vec()
        })
        .unwrap();
    assert!(
        lefts
            .windows(2)
            .all(|pair| (pair[0] - pair[1]).abs() < 0.01),
        "bars start at {lefts:?}"
    );
}

#[test]
fn column_width_caps_names_and_right_sizes_numeric_columns() {
    let name = column("Name", ColumnRole::Name, ColumnType::String, 0);
    let ready = column("Ready", ColumnRole::Value, ColumnType::String, 0);
    let restarts = column("Restarts", ColumnRole::Value, ColumnType::Integer, 0);
    let age = column("Age", ColumnRole::Age, ColumnType::Date, 0);
    let mem = column("Memory", ColumnRole::MemoryUsage, ColumnType::Number, 0);

    // Name fits its content up to NAME_CAP_CHARS.
    assert_eq!(
        super::column_width(&name, 24),
        24. * super::CHAR_WIDTH + super::CELL_PADDING
    );
    assert_eq!(
        super::column_width(&name, 48),
        super::NAME_CAP_CHARS as f32 * super::CHAR_WIDTH + super::CELL_PADDING
    );
    // Narrow numeric columns use NUMERIC_CHAR_WIDTH.
    assert_eq!(
        super::column_width(&ready, 7),
        7. * super::CHAR_WIDTH + super::CELL_PADDING
    );
    for (col, chars) in [(&restarts, 10), (&age, 6)] {
        assert_eq!(
            super::column_width(col, chars),
            chars as f32 * super::NUMERIC_CHAR_WIDTH + super::CELL_PADDING,
            "{}",
            col.name
        );
    }
    // Usage columns keep CHAR_WIDTH and the Memory group gap.
    assert_eq!(
        super::column_width(&mem, 17),
        17. * super::CHAR_WIDTH + super::CELL_PADDING + super::USAGE_GROUP_GAP
    );
}

#[test]
fn widen_usage_splits_spare_room_up_to_bar_cap() {
    let columns = vec![
        column("Name", ColumnRole::Name, ColumnType::String, 0),
        column("CPU", ColumnRole::CpuUsage, ColumnType::Number, 0),
        column("Memory", ColumnRole::MemoryUsage, ColumnType::Number, 0),
    ];
    let bars = super::list_usage::UsageWidths::for_tests([4, 4], true);
    let mut drawn = vec![(0, 200.), (1, 160.), (2, 172.)];
    super::widen_usage(&mut drawn, &columns, 632., bars);
    assert_eq!(drawn, vec![(0, 200.), (1, 210.), (2, 222.)]);

    // Huge room stops at the bar width cap.
    let mut wide = vec![(0, 200.), (1, 160.), (2, 172.)];
    let max_extra = super::USAGE_BAR_MAX_WIDTH - super::USAGE_BAR_WIDTH;
    super::widen_usage(&mut wide, &columns, 2000., bars);
    assert_eq!(
        wide,
        vec![(0, 200.), (1, 160. + max_extra), (2, 172. + max_extra)]
    );

    // No spare room: unchanged.
    let mut tight = vec![(0, 200.), (1, 160.), (2, 172.)];
    super::widen_usage(&mut tight, &columns, 500., bars);
    assert_eq!(tight, vec![(0, 200.), (1, 160.), (2, 172.)]);

    // Without bars the room stays free: a value belongs beside the column before it.
    let mut plain = vec![(0, 200.), (1, 60.), (2, 90.)];
    let none = super::list_usage::UsageWidths::for_tests([4, 4], false);
    super::widen_usage(&mut plain, &columns, 2000., none);
    assert_eq!(plain, vec![(0, 200.), (1, 60.), (2, 90.)]);
}

#[test]
fn stretch_to_room_fills_unused_width_beside_detail() {
    let mut drawn = vec![(0, 200.), (1, 100.), (2, 100.)];
    super::stretch_to_room(&mut drawn, 500.);
    let total: f32 = drawn.iter().map(|(_, w)| *w).sum();
    assert_eq!(total, 500.);
    assert!(drawn[0].1 > 200. && drawn[1].1 > 100. && drawn[2].1 > 100.);

    // Already at or past room: unchanged.
    let mut full = vec![(0, 300.), (1, 200.)];
    super::stretch_to_room(&mut full, 500.);
    assert_eq!(full, vec![(0, 300.), (1, 200.)]);
}

#[test]
fn usage_bar_width_expands_into_extra_column_width() {
    let base_cpu = 17. * super::CHAR_WIDTH + super::CELL_PADDING;
    let base_mem = base_cpu + super::USAGE_GROUP_GAP;
    let slot = 10;
    let at_base = super::usage_bar_width(ColumnRole::CpuUsage, base_cpu, slot);
    assert!(at_base >= super::USAGE_BAR_WIDTH);
    let expanded_cpu = super::usage_bar_width(ColumnRole::CpuUsage, base_cpu + 60., slot);
    let expanded_mem = super::usage_bar_width(ColumnRole::MemoryUsage, base_mem + 60., slot);
    assert!((expanded_cpu - (at_base + 60.)).abs() < 0.01);
    assert!((expanded_mem - expanded_cpu).abs() < 0.01);
    assert_eq!(
        super::usage_bar_width(ColumnRole::CpuUsage, base_cpu + 500., slot),
        super::USAGE_BAR_MAX_WIDTH
    );
}

/// A pod `api` with a CPU and a memory limit, and what a metrics read says it uses.
fn limited_pod() -> (Arc<KindSnapshot>, UsageSource) {
    use flint_core::metrics::{ContainerMetrics, Cpu, Memory, PodBudgetCheck, PodMetrics, Usage};
    use flint_core::telemetry::{PodIndex, PodRecord};

    const AT: i64 = 1_000;
    const WINDOW: i64 = 15;
    let template = pod_like("pods", "api", "Running");
    let sample = PodMetrics {
        namespace: NARROW_NAMESPACE.into(),
        name: "api".into(),
        timestamp: Some(jiff::Timestamp::from_second(AT).unwrap()),
        window: Some(jiff::SignedDuration::from_secs(WINDOW)),
        containers: vec![ContainerMetrics {
            name: "app".into(),
            usage: Usage {
                cpu: Cpu::from_nanos(25_000_000),
                memory: Memory::from_bytes(32 << 20),
            },
        }],
    }
    .sample();
    let mut usage = std::collections::BTreeMap::new();
    usage.insert((NARROW_NAMESPACE.to_owned(), "api".to_owned()), sample);
    let spec = serde_json::from_value(serde_json::json!({
        "containers": [{"name": "app", "resources": {"limits": {"cpu": "100m", "memory": "128Mi"}}}]
    }))
    .unwrap();
    let records = vec![(
        "uid-api",
        PodRecord {
            namespace: NARROW_NAMESPACE.into(),
            name: "api".into(),
            created: Some(AT - WINDOW),
            budget: PodBudgetCheck::of(&spec),
            node: None,
            owner: None,
            finished: false,
        },
    )];
    let mut row = (*template.rows[0]).clone();
    row.created = Some(AT - WINDOW);
    row.cells[4] = Cell::Int(0);
    let snapshot = Arc::new(KindSnapshot {
        rows: vec![Arc::new(row)],
        ..(*template).clone()
    });
    let source = super::list_usage::UsageSource::Pods(
        Arc::new(usage),
        Some(PodIndex::for_tests(records, Default::default())),
    );
    (snapshot, source)
}

// covers #1209: narrow numeric columns are right-sized and the freed width expands metric bars.
#[gpui_kit::test]
async fn narrow_numeric_columns_are_right_sized_and_freed_width_goes_to_metric_bars(
    cx: &mut TestAppContext,
) {
    let (snapshot, source) = limited_pod();
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 1100.);
    list.update(cx, |list, cx| {
        list.pin_usage_source(source, cx);
        list.set_snapshot(snapshot, cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("usage-bar-uid-api-CpuUsage").is_some()
    })
    .await;
    cx.run_until_parked();

    // Narrow numeric columns stay tighter than CHAR_WIDTH-based sizing.
    assert!(
        header_width(cx, window, "Restarts") < 10. * super::CHAR_WIDTH + super::CELL_PADDING,
        "Restarts is {} wide",
        header_width(cx, window, "Restarts")
    );
    assert!(
        header_width(cx, window, "Ready") <= 7. * super::CHAR_WIDTH + super::CELL_PADDING,
        "Ready is {} wide",
        header_width(cx, window, "Ready")
    );
    assert!(
        header_width(cx, window, "Age") < 7. * super::CHAR_WIDTH + super::CELL_PADDING,
        "Age is {} wide",
        header_width(cx, window, "Age")
    );
    // Freed width goes to the metric bars.
    let (cpu_bar, mem_bar) = cx
        .update_window(window, |_, window, _| {
            (
                f32::from(
                    window
                        .find("usage-bar-uid-api-CpuUsage")
                        .bounds()
                        .size
                        .width,
                ),
                f32::from(
                    window
                        .find("usage-bar-uid-api-MemoryUsage")
                        .bounds()
                        .size
                        .width,
                ),
            )
        })
        .unwrap();
    assert!(
        cpu_bar > super::USAGE_BAR_WIDTH + 20.,
        "CPU bar did not expand: {cpu_bar}"
    );
    assert!(
        (cpu_bar - mem_bar).abs() < 1.0,
        "CPU ({cpu_bar}) and Memory ({mem_bar}) bars should match"
    );
}

// #1183: shedding both columns releases demand even after the feed forgets its values.
#[gpui_kit::test]
async fn usage_demand_follows_the_columns_beside_detail(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 280.);
    let pod = pod_like("pods", "api", "Running");
    list.update(cx, |list, cx| {
        list.pin_usage_source(UsageSource::Unknown, cx)
    });
    show_narrow(cx, window, &list, pod, &[]).await;
    let held = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            list.read(cx).usage_interest.held()
        })
        .unwrap()
    };
    assert!(held(cx), "scrollable columns");
    // The scrollable row's center is outside the 280 px viewport. Click in Name.
    cx.update_window(window, |_, window, cx| {
        window.click_at("row-uid-api", Point::new(px(16.), px(10.)), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(list.read_with(cx, |list, _| list.selected.is_some()));
    let held_beside_detail = held(cx);
    assert!(!has_header(cx, window, "CPU"));
    assert!(!has_header(cx, window, "Memory"));
    assert!(!held_beside_detail, "neither column fits");
    list.update(cx, |list, cx| {
        list.pin_usage_source(UsageSource::Hidden, cx)
    });
    cx.run_until_parked();
    assert!(!held(cx), "waiting does not restart polling");
    list.update(cx, |list, cx| list.clear_selection(cx));
    cx.run_until_parked();
    assert!(held(cx), "the columns can appear again");
}

// Part of #1232: columns stretch to the list width when the detail pane is open.
#[gpui_kit::test]
async fn columns_stretch_to_the_list_width_when_the_detail_pane_is_open(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 520.);
    let pod = pod_like("pods", "api", "Running");
    show_narrow(cx, window, &list, pod, &[]).await;

    // Selecting a row opens the detail-beside layout; the remaining columns fill the pane width.
    cx.update_window(window, |_, window, cx| {
        window.click("row-uid-api", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();

    let (drawn_total, pane_width) = cx
        .update_window(window, |_, window, cx| {
            let total: f32 = list.read(cx).drawn.iter().map(|(_, w)| *w).sum();
            let pane = f32::from(window.find("list-hscroll").bounds().size.width);
            (total, pane)
        })
        .unwrap();
    assert!(
        (drawn_total - (pane_width - super::SCROLLBAR_TRACK)).abs() < 1.0,
        "drawn columns total {drawn_total}, expected {} for pane {pane_width}",
        pane_width - super::SCROLLBAR_TRACK
    );
}

pub(super) fn check_placeholder_toolbar(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    laid_out_width: impl Fn(&gpui_kit::App) -> Option<f32>,
) {
    for (width, compact) in [(1000., false), (400., true), (900., false)] {
        if width != 1000. {
            cx.simulate_window_resize(window, size(px(width), px(600.)));
        }
        cx.update_window(window, |_, window, cx| {
            // The first frame lays out the probe, the next draws the toolbar at that width.
            window.render_frame(cx);
            window.simulate_next_frame(cx);
            window.render_frame(cx);
            assert!(window.try_find("list-placeholder").is_some());
            let measured = laid_out_width(cx);
            assert_eq!(measured, Some(width / crate::ui::text_size::zoom(window)));
            assert_eq!(super::compact_toolbar(measured), compact);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
async fn empty_list_toolbar_tracks_pane_width(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 1000.);
    list.update(cx, |list, cx| {
        list.set_snapshot(pods(&[], SyncState::Synced, 1), cx)
    });
    cx.run_until_parked();
    check_placeholder_toolbar(cx, window, |cx| list.read(cx).laid_out_width);
}

// #1232: measure the editor inside the input, excluding borders, padding and any prefix.
pub(super) fn check_narrow_filter(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    filter: Entity<super::InputState>,
    hint: &str,
    extra_control: &'static str,
) {
    use gpui_kit::component::ActiveTheme as _;

    for size in [
        flint_core::settings::DEFAULT_TEXT_SIZE,
        *flint_core::settings::TEXT_SIZE_RANGE.end(),
    ] {
        cx.update(|cx| crate::ui::text_size::show(size, cx));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.rem_size(), px(size as f32));
            let input = filter.read(cx);
            let placeholder = input.presentation().placeholder().clone();
            assert!(placeholder.contains('/'));
            // Input::small uses text_sm in the root theme font.
            let mut style = window.text_style();
            style.font_family = cx.theme().font_family.clone();
            let run = style.to_run(placeholder.len());
            let line = window.text_system().shape_line(
                placeholder.clone(),
                window.rem_size() * 0.875,
                &[run],
                None,
            );
            let editor = input.text_bounds().expect("filter was drawn");
            assert!(
                line.width <= editor.size.width,
                "{placeholder:?} needs {:?}, editor has {:?} at size {size}",
                line.width,
                editor.size.width
            );
            let bounds = window.find("list-filter").bounds();
            assert!(
                bounds.right() <= px(400.),
                "filter extends beyond the list: {bounds:?}"
            );
            for id in ["list-kind", "row-count", extra_control, "toggle-problems"] {
                let control = window.find(id).bounds();
                assert!(
                    control.size.width > px(0.) && control.right() <= bounds.left(),
                    "{id} must be visible before the filter: {control:?}"
                );
            }
        })
        .unwrap();
    }
    let tips = hover_tooltip(cx, window, |window| {
        window.find("list-filter").bounds().center()
    });
    assert!(
        tips.iter().any(|tip| tip == hint),
        "expected {hint:?} in {tips:?}"
    );
}

#[gpui_kit::test]
async fn the_filter_placeholder_fits_beside_detail(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(
        cx,
        core,
        ("apps", "deployments", "Deployment"),
        "Deployments",
        400.,
    );
    list.update(cx, |list, cx| {
        let mut snapshot = pods(&[("default", "api", 0)], SyncState::Synced, 1);
        Arc::make_mut(&mut snapshot).kind = KindId::new("apps", "deployments");
        list.set_snapshot(snapshot, cx)
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("list-filter-box").is_some()
    })
    .await;
    let filter = list.read_with(cx, |list, _| list.filter.clone());
    check_narrow_filter(cx, window, filter, super::FILTER_TOOLTIP, "sync-state");
}

// covers #1210: Status header tooltip explains the health-based sort order and tie-breaker,
// updating its heading for the active sort direction; other columns are unaffected.
#[test]
fn status_header_tooltip_explains_order_and_direction() {
    let usage = super::ListUsage::default();
    let kind = KindId::pods();
    let mut status = column("Status", ColumnRole::Value, ColumnType::String, 0);
    assert_eq!(
        super::header_tooltip(&status, &usage, &kind, None),
        format!("Status\n{}", super::STATUS_SORT_ORDER),
    );
    assert_eq!(
        super::header_tooltip(&status, &usage, &kind, Some(false)),
        format!("Status: problems first\n{}", super::STATUS_SORT_ORDER),
    );
    assert_eq!(
        super::header_tooltip(&status, &usage, &kind, Some(true)),
        format!("Status: problems last\n{}", super::STATUS_SORT_ORDER),
    );

    status.description = "The aggregate status of the pod".into();
    assert_eq!(
        super::header_tooltip(&status, &usage, &kind, Some(false)),
        format!(
            "Status: problems first\nThe aggregate status of the pod\n{}",
            super::STATUS_SORT_ORDER
        ),
    );

    let name = column("Name", ColumnRole::Name, ColumnType::String, 0);
    assert_eq!(
        super::header_tooltip(&name, &usage, &kind, Some(false)),
        "Name"
    );

    let problems = column(
        "Problems",
        ColumnRole::NamespaceProblems,
        ColumnType::Integer,
        0,
    );
    assert_eq!(
        super::header_tooltip(&problems, &usage, &kind, Some(false)),
        "Problems"
    );
}

// covers #1210: hovering the Status header explains problems-first sorting and reflects clicks
// cycling ascending then descending; non-Status headers get no such line.
#[gpui_kit::test]
async fn hovering_the_status_header_explains_its_sort_order(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 900.);
    list.update(cx, |list, cx| {
        list.set_snapshot(pod_like("pods", "api", "Running"), cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("sort-Status").is_some()
    })
    .await;

    let clear_hover = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.simulate_mouse_move(Point::new(px(5000.), px(5000.)), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };

    let name_tips = hover_tooltip(cx, window, |window| {
        window.find("sort-Name").bounds().center()
    });
    assert!(
        name_tips.iter().any(|tip| tip == "Name"),
        "expected plain Name tooltip, got {name_tips:?}"
    );
    assert!(
        name_tips
            .iter()
            .all(|tip| !tip.contains(super::STATUS_SORT_ORDER)),
        "Name tooltip should not mention Status sort order: {name_tips:?}"
    );

    let unsorted_tips = hover_tooltip(cx, window, |window| {
        window.find("sort-Status").bounds().center()
    });
    assert!(
        unsorted_tips
            .iter()
            .any(|tip| tip == &format!("Status\n{}", super::STATUS_SORT_ORDER)),
        "expected Status sort-order tooltip when unsorted, got {unsorted_tips:?}"
    );

    // First click sorts Status ascending (problems first).
    cx.update_window(window, |_, window, cx| window.click("sort-Status", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |_, cx| {
        list.read(cx)
            .view_state()
            .sort
            .is_some_and(|s| s.column == "Status" && !s.descending)
    })
    .await;
    clear_hover(cx);
    let asc_tips = hover_tooltip(cx, window, |window| {
        window.find("sort-Status").bounds().center()
    });
    assert!(
        asc_tips
            .iter()
            .any(|tip| tip == &format!("Status: problems first\n{}", super::STATUS_SORT_ORDER)),
        "expected problems-first Status tooltip when sorted ascending, got {asc_tips:?}"
    );

    // Second click sorts Status descending (problems last).
    cx.update_window(window, |_, window, cx| window.click("sort-Status", cx))
        .unwrap();
    cx.wait_for(window, WAIT, |_, cx| {
        list.read(cx)
            .view_state()
            .sort
            .is_some_and(|s| s.column == "Status" && s.descending)
    })
    .await;
    clear_hover(cx);
    let desc_tips = hover_tooltip(cx, window, |window| {
        window.find("sort-Status").bounds().center()
    });
    assert!(
        desc_tips
            .iter()
            .any(|tip| tip == &format!("Status: problems last\n{}", super::STATUS_SORT_ORDER)),
        "expected healthy-first Status tooltip when sorted descending, got {desc_tips:?}"
    );
}

// A count opens the objects it counted, whatever the list it reuses was left with: a search and
// the Problems toggle would each hide them.
#[gpui_kit::test]
async fn a_count_takes_off_what_hides_its_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = super::super::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, super::super::support_tests::standard_sections())
        .await;
    t.dispatch(
        cx,
        "workspace::OpenView",
        serde_json::json!({ "kind": "pods" }),
    )
    .unwrap();
    t.feed_list(
        cx,
        super::super::support_tests::pods(&[("demo", "web", 0), ("demo", "api", 0)]),
    )
    .await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "api");
    t.dispatch(
        cx,
        "resource_list::ToggleProblemsOnly",
        serde_json::Value::Null,
    )
    .unwrap();
    let list = t.list(cx).expect("a list is open");
    let mut counted = super::CountedObjects::default();
    counted.insert(Some("demo"), "web", Some("uid-web"));
    let counted = super::ObjectFilter {
        found_by: Default::default(),
        label: "held pods".to_owned(),
        objects: Arc::new(counted),
    };
    cx.update_window(t.window, |_, window, cx| {
        list.update(cx, |list, cx| list.show_counted(counted, window, cx));
    })
    .unwrap();
    let shown = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let state = shown.read(cx).view_state();
        state.rows.len() == 1 && state.rows[0].name == "web"
    })
    .await;
    let state = list.read_with(cx, |list, _| list.view_state());
    assert_eq!(state.filter, "");
    assert!(!state.problems_only);
    let typed = list.read_with(cx, |list, cx| list.filter.read(cx).value().to_string());
    assert_eq!(typed, "", "the field says what applies");
}

// A namespace chosen while the metrics read fails measures the columns again. The room for bars
// is as the last good read left it, so CPU and Memory are not squeezed below their headers.
#[gpui_kit::test]
async fn choosing_a_namespace_during_a_failed_read_keeps_the_usage_columns(
    cx: &mut TestAppContext,
) {
    let (snapshot, source) = limited_pod();
    let (core, _dir) = core();
    let (window, list) = open_sized(cx, core, "Pods", 1100.);
    list.update(cx, |list, cx| {
        list.pin_usage_source(source, cx);
        list.set_snapshot(snapshot, cx);
    });
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("usage-bar-uid-api-CpuUsage").is_some()
    })
    .await;
    cx.run_until_parked();
    let usage = |cx: &mut TestAppContext| -> Vec<(String, usize)> {
        let mut columns = list.read_with(cx, |list, _| list.column_chars());
        columns.retain(|(name, _)| name == "CPU" || name == "Memory");
        columns
    };
    let before = usage(cx);
    assert_eq!(before.len(), 2);

    list.update(cx, |list, cx| {
        list.pin_usage_source(UsageSource::Unknown, cx);
        list.set_namespaces(vec![NARROW_NAMESPACE.to_owned()], cx);
    });
    let scoped = list.clone();
    cx.wait_for(window, WAIT, move |window, cx| {
        window.try_find("usage-bar-uid-api-CpuUsage").is_none()
            && scoped.read(cx).rows_namespaces == [NARROW_NAMESPACE]
    })
    .await;
    cx.run_until_parked();
    assert_eq!(usage(cx), before);
}

/// `count` pods.
fn some_pods(count: usize, version: u64) -> Arc<KindSnapshot> {
    let names: Vec<String> = (0..count).map(|i| format!("pod-{i}")).collect();
    let rows: Vec<_> = names.iter().map(|n| ("demo", n.as_str(), 0)).collect();
    pods(&rows, SyncState::Synced, version)
}

/// The version of the rows the list has, and how many it lists.
fn listed(cx: &mut TestAppContext, list: &Entity<ResourceList>) -> (u64, usize) {
    list.read_with(cx, |list, _| {
        let (shown, rows) = list.shown();
        (shown.version, rows)
    })
}

/// Waits until the list has the rows of `expected`'s version, as many as it says.
async fn current(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    list: &Entity<ResourceList>,
    expected: (u64, usize),
) {
    let list = list.clone();
    cx.wait_for(window, WAIT, move |_, cx| {
        let (shown, rows) = list.read(cx).shown();
        (shown.version, rows) == expected
    })
    .await;
}

// The readings beside the rows are not taken while the list is covered. It says that it is loading
// until the newest are in, and computes over those alone.
#[gpui_kit::test]
async fn a_covered_list_reads_its_usage_once_when_it_is_shown(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| list.set_snapshot(some_pods(1, 1), cx));
    current(cx, window, &list, (1, 1)).await;
    cx.run_until_parked();
    // Followed anew, its telemetry offers a reading at once, which is not the one it has.
    let fresh = list.update(cx, |list, cx| {
        list.usage.set_source(UsageSource::Unknown);
        list.follow_usage_again(cx);
        list.set_shown(false, cx);
        list.costs
    });
    let costs = |cx: &mut TestAppContext| list.read_with(cx, |list, _| list.costs);
    cx.run_until_parked();
    let covered = costs(cx);
    assert_eq!(covered.usage_reads, fresh.usage_reads);
    list.update(cx, |list, cx| {
        list.set_snapshot(some_pods(3, 2), cx);
        list.set_shown(true, cx);
        assert!(list.is_stale(), "its rows wait for the readings");
        assert_eq!(list.costs.computes, covered.computes);
    });
    current(cx, window, &list, (2, 3)).await;
    let shown = costs(cx);
    assert_eq!(shown.usage_reads, fresh.usage_reads + 1);
    assert_eq!(shown.computes, covered.computes + 1);
}

// A signal of the cluster's telemetry that brings the list nothing new leaves its rows alone.
#[gpui_kit::test]
async fn a_covered_list_keeps_its_rows_while_its_readings_stay_the_same(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| list.set_snapshot(some_pods(3, 1), cx));
    current(cx, window, &list, (1, 3)).await;
    cx.run_until_parked();
    let before = list.update(cx, |list, cx| {
        assert_eq!(*list.usage.source(), UsageSource::NoFeed);
        list.set_shown(false, cx);
        list.follow_usage_again(cx);
        list.costs
    });
    cx.run_until_parked();
    list.update(cx, |list, cx| {
        assert_eq!(list.shown().1, 3, "covered");
        list.set_shown(true, cx);
        assert!(!list.is_stale());
        assert_eq!(list.costs, before);
    });
}

// Covered, changed, shown and covered in any order: once it is shown and its work is done, the
// list has the newest rows, and at no time a row older than the feed's while it was covered.
#[gpui_kit::test]
async fn a_list_ends_current_after_any_order_of_events(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open(cx, core);
    list.update(cx, |list, cx| list.set_snapshot(some_pods(2, 1), cx));
    let mut seed = 0x1166_u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % 5
    };
    let mut version = 1;
    for round in 0..200 {
        let mut log = Vec::new();
        for _ in 0..8 {
            let step = next();
            log.push(step);
            match step {
                0 => list.update(cx, |list, cx| list.set_shown(false, cx)),
                1 => list.update(cx, |list, cx| list.set_shown(true, cx)),
                2 | 3 => {
                    version += 1;
                    let rows = some_pods(version as usize % 7 + 1, version);
                    let covered = list.update(cx, |list, cx| {
                        list.set_snapshot(rows, cx);
                        !list.is_shown()
                    });
                    assert!(
                        !covered || listed(cx, &list).1 == 0,
                        "round {round}: {log:?}"
                    );
                }
                _ => cx.run_until_parked(),
            }
        }
        list.update(cx, |list, cx| list.set_shown(true, cx));
        current(cx, window, &list, (version, version as usize % 7 + 1)).await;
    }
}

// The Namespaces list adds nothing up while it is covered, and has the sums when it is shown.
#[gpui_kit::test]
async fn a_covered_namespaces_list_adds_nothing_up_until_it_is_shown(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, list) = open_kind(
        cx,
        core,
        ("", "namespaces", "Namespace"),
        "Namespaces",
        900.,
    );
    let mut namespaces = (*some_pods(3, 1)).clone();
    namespaces.kind = KindId::namespaces();
    list.update(cx, |list, cx| {
        list.set_snapshot(Arc::new(namespaces), cx);
        list.set_shown(false, cx);
        list.follow_namespaces_again(cx);
    });
    let waiting = list.clone();
    cx.wait_for(window, WAIT, move |_, cx| {
        waiting.read(cx).cover.source_owed
    })
    .await;
    list.update(cx, |list, cx| {
        assert_eq!(list.costs.namespace_sums, 0, "covered");
        list.set_shown(true, cx);
    });
    current(cx, window, &list, (1, 3)).await;
    // More of what it adds up may arrive by now.
    assert!(list.read_with(cx, |list, _| list.costs.namespace_sums) > 0);
}
