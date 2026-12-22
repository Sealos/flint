//! What a cluster's list costs while another view covers it, and that it is current when it is
//! shown again (#1166).

use std::sync::Arc;

use flint_core::{KindSnapshot, SyncState};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::tests::{connect, open_both, open_quiet_workspace};
use crate::ui::alert_center;
use crate::ui::background_tests::close_all;
use crate::ui::list::{ListEvent, ResourceList};
use crate::ui::support_tests::{TestWorkspace, WAIT, objects};

/// What stands over the cluster's list.
#[derive(Clone, Copy, Debug)]
enum Cover {
    Home,
    Alerts,
    MaximizedDock,
}

const COVERS: [Cover; 3] = [Cover::Home, Cover::Alerts, Cover::MaximizedDock];

/// Rows of the large lists here.
const ROWS: usize = 40_000;

/// `count` pods with `restarts` each.
fn many(count: usize, restarts: i64, version: u64) -> Arc<KindSnapshot> {
    let names: Vec<String> = (0..count).map(|i| format!("pod-{i:05}")).collect();
    let rows: Vec<_> = names
        .iter()
        .map(|name| ("demo", name.as_str(), restarts))
        .collect();
    objects(
        flint_core::KindId::pods(),
        &rows,
        SyncState::Synced,
        version,
    )
}

/// Three pods with an age.
fn aging() -> Arc<KindSnapshot> {
    let mut aging = (*many(3, 0, 1)).clone();
    let mut columns = aging.columns.to_vec();
    columns[2].role = flint_core::ColumnRole::Age;
    columns[2].name = "Age".into();
    aging.columns = columns.into();
    Arc::new(aging)
}

/// Lets five seconds pass.
fn age(cx: &mut TestAppContext) {
    for _ in 0..5 {
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
    }
}

/// Asks for a frame and draws it. What was started stays under way.
fn frame(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.update(cx, |_, cx| cx.notify());
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn settle(cx: &mut TestAppContext, t: &TestWorkspace) {
    frame(cx, t);
    cx.run_until_parked();
    frame(cx, t);
    cx.run_until_parked();
}

fn cover(cx: &mut TestAppContext, t: &TestWorkspace, with: Cover) {
    match with {
        Cover::Home => t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap(),
        Cover::Alerts => cx.update(|cx| cx.dispatch_action(&alert_center::ShowAlerts)),
        Cover::MaximizedDock => {
            // Still open from an earlier time.
            let visible = (t.workspace).read_with(cx, |ws, cx| ws.dock.read(cx).is_visible());
            if !visible {
                t.dispatch(cx, "dock::ToggleDock", Value::Null).unwrap();
            }
            t.dispatch(cx, "workspace::MaximizeDock", Value::Null)
                .unwrap();
        }
    }
    settle(cx, t);
    let covered = (t.workspace).read_with(cx, |ws, cx| ws.usage_panes_covered(cx));
    assert!(covered, "{with:?} covers the list");
}

/// Shows the list again and draws one frame, before anything computed for it can land.
fn uncover(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.workspace.update(cx, |ws, _| ws.leave_home());
    frame(cx, t);
}

/// `kind-alpha`'s pods, `snapshot`'s, in front.
async fn open_list(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    snapshot: Arc<KindSnapshot>,
) -> (TestWorkspace, Entity<ResourceList>) {
    let t = open_quiet_workspace(cx, dir).await;
    cx.update(|cx| alert_center::install(&t.model, cx));
    t.open_pods(cx, &[]).await;
    for cluster in ["kind-alpha", "kind-beta"] {
        connect(cx, &t, cluster);
    }
    t.feed_list(cx, snapshot).await;
    settle(cx, &t);
    let list = t.list(cx).unwrap();
    (t, list)
}

fn feed(cx: &mut TestAppContext, list: &Entity<ResourceList>, snapshot: Arc<KindSnapshot>) {
    list.update(cx, |list, cx| list.set_snapshot(snapshot, cx));
    cx.run_until_parked();
}

/// The version of the rows the list has, and how many it lists.
fn listed(cx: &mut TestAppContext, list: &Entity<ResourceList>) -> (u64, usize) {
    list.read_with(cx, |list, _| {
        let (shown, rows) = list.shown();
        (shown.version, rows)
    })
}

/// Waits until the list, in front, has the rows of `version`: they are computed on the core's
/// threads, which parking does not wait for.
async fn has(cx: &mut TestAppContext, t: &TestWorkspace, version: u64, rows: usize) {
    let list = t.list(cx).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let (shown, listed) = list.read(cx).shown();
        (shown.version, listed) == (version, rows)
    })
    .await;
}

#[gpui_kit::test]
async fn a_covered_list_computes_nothing_and_once_when_it_is_shown(cx: &mut TestAppContext) {
    for with in COVERS {
        let dir = tempfile::tempdir().unwrap();
        let (t, list) = open_list(cx, dir.path(), many(3, 0, 1)).await;
        cover(cx, &t, with);
        let before = list.read_with(cx, |list, _| list.costs.computes);
        for version in 2..12 {
            feed(cx, &list, many(version as usize, 0, version));
        }
        let hidden = list.read_with(cx, |list, _| list.costs.computes);
        assert_eq!(hidden, before, "{with:?}: worked for nobody");

        uncover(cx, &t);
        let (version, rows) = listed(cx, &list);
        assert!(
            rows == 0 || version == 11,
            "{with:?}: drew {rows} rows of version {version}"
        );
        has(cx, &t, 11, 11).await;
        let shown = list.read_with(cx, |list, _| list.costs.computes);
        assert_eq!(shown, before + 1, "{with:?}");

        // Covered and shown again with nothing new: its rows are there in the first frame.
        cover(cx, &t, with);
        uncover(cx, &t);
        assert_eq!(listed(cx, &list), (11, 11), "{with:?}");
        let again = list.read_with(cx, |list, _| list.costs.computes);
        assert_eq!(again, shown, "{with:?}");
        // Show Alerts acts in the first window there is.
        close_all(cx);
    }
}

#[gpui_kit::test]
async fn a_covered_large_list_computes_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), many(ROWS, 0, 1)).await;
    cover(cx, &t, Cover::Home);
    let before = list.read_with(cx, |list, _| list.costs.computes);
    for version in 2..7 {
        feed(cx, &list, many(ROWS, version as i64, version));
    }
    let hidden = list.read_with(cx, |list, _| list.costs.computes);
    assert_eq!(hidden, before);
    uncover(cx, &t);
    has(cx, &t, 6, ROWS).await;
}

#[gpui_kit::test]
async fn a_covered_list_asks_for_no_redraw_as_time_passes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), aging()).await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    let ticks = |cx: &mut TestAppContext| {
        let before = list.read_with(cx, |list, _| list.costs.age_ticks);
        age(cx);
        list.read_with(cx, |list, _| list.costs.age_ticks) - before
    };
    assert!(ticks(cx) > 0, "ages count on in front");
    cover(cx, &t, Cover::Home);
    assert_eq!(ticks(cx), 0);
    uncover(cx, &t);
    assert!(ticks(cx) > 0, "and again");
}

// In a narrow window the details take the list's place: nobody sees its ages.
#[gpui_kit::test]
async fn a_list_behind_its_details_asks_for_no_redraw_as_time_passes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), aging()).await;
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    select(cx, &t, "pod-00001");
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(gpui_kit::size(gpui_kit::px(500.), gpui_kit::px(700.)));
    settle(cx, &t);
    age(cx);
    let before = list.read_with(cx, |list, _| list.costs.age_ticks);
    age(cx);
    let after = list.read_with(cx, |list, _| list.costs.age_ticks);
    assert_eq!(after, before);
}

// The object selected in a covered list is still followed: its details say that it is gone when
// they are shown again, in the first frame.
#[gpui_kit::test]
async fn an_object_deleted_behind_home_is_gone_when_its_details_show(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), many(3, 0, 1)).await;
    select(cx, &t, "pod-00002");
    cover(cx, &t, Cover::Home);
    feed(cx, &list, many(2, 0, 2));
    uncover(cx, &t);
    let gone = t.detail(cx).unwrap().read_with(cx, |d, _| d.is_gone());
    assert!(gone);
}

/// Opens the details of the pod `name`.
fn select(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({ "namespace": "demo", "name": name }),
    )
    .unwrap();
    settle(cx, t);
}

// The deletion comes while an older sort still runs, and the list is covered before that ends.
#[gpui_kit::test]
async fn an_object_deleted_just_before_home_opens_is_gone_when_its_details_show(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), many(3, 0, 1)).await;
    select(cx, &t, "pod-00002");
    let gate = list.update(cx, |list, _| list.hold_computes());
    feed(cx, &list, many(3, 1, 2));
    feed(cx, &list, many(2, 1, 3));
    cover(cx, &t, Cover::Home);
    let gone = |cx: &mut TestAppContext| {
        let detail = t.detail(cx).unwrap();
        detail.read_with(cx, |detail, _| detail.is_gone())
    };
    assert!(gone(cx), "covered");
    uncover(cx, &t);
    assert!(gone(cx), "in the first frame");
    drop(gate);
}

// The details behind Home are not fetched for each version of the object: once, when they show.
#[gpui_kit::test]
async fn a_covered_object_is_fetched_once_when_it_shows_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, list) = open_list(cx, dir.path(), many(3, 0, 1)).await;
    select(cx, &t, "pod-00001");
    let asked = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = asked.clone();
    let _counting = cx.update(|cx| {
        cx.subscribe(&list, move |_, event, _| {
            if let ListEvent::SelectedChanged = event {
                count.set(count.get() + 1);
            }
        })
    });
    cover(cx, &t, Cover::Home);
    for version in 2..7 {
        feed(cx, &list, many(3, 0, version));
    }
    assert_eq!(asked.get(), 0, "covered");
    uncover(cx, &t);
    has(cx, &t, 6, 3).await;
    assert_eq!(asked.get(), 1);
}

// Recordings, an open set and the like take the list's place: it is closed, not covered.
#[gpui_kit::test]
async fn a_view_that_takes_the_place_of_the_list_closes_it(cx: &mut TestAppContext) {
    for set in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (t, list) = open_list(cx, dir.path(), many(3, 0, 1)).await;
        let closed = list.downgrade();
        drop(list);
        if set {
            open_both(cx, &t).await;
        } else {
            t.dispatch(cx, "recordings::ShowRecordings", Value::Null)
                .unwrap();
        }
        settle(cx, &t);
        assert!(t.list(cx).is_none(), "set: {set}");
        assert!(closed.upgrade().is_none(), "set: {set}: it works on");
    }
}
