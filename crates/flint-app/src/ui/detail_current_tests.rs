//! View tests for what the Overview puts first and how current it is: evidence of a failure,
//! events read again on their own, usage that covers only some pods, and the header in a narrow
//! pane (#1455).

use std::sync::Arc;
use std::time::Duration;

use flint_core::metrics::{PodBudgetCheck, PodMetrics};
use flint_core::telemetry::{Controllers, PodIndex, PodOwner, PodRecord};
use flint_core::{KindId, SyncState};
use gpui_kit::{Bounds, ElementId, Pixels, TestAppContext, VisualTestContext, px, size};
use serde_json::{Value, json};

use super::*;
use crate::ui::detail::EVENTS_INTERVAL;
use crate::ui::list_usage::UsageSource;
use crate::ui::list_usage_workloads::OwnerChain;

fn bounds(cx: &mut TestAppContext, t: &TestWorkspace, id: impl Into<ElementId>) -> Bounds<Pixels> {
    let id = id.into();
    let found = t.find(cx, id.clone());
    found.unwrap_or_else(|| panic!("{id} is drawn")).bounds()
}

fn heading(cx: &mut TestAppContext, t: &TestWorkspace, title: &str) -> Option<String> {
    let id = gpui_kit::SharedString::from(format!("section-{title}"));
    Some(t.find(cx, id)?.label()?.to_owned())
}

/// Whether a metadata line outside Details starts with `text`.
fn has_line(cx: &mut TestAppContext, t: &TestWorkspace, text: &str) -> bool {
    (0..10usize).any(|i| {
        t.label(cx, ("meta", i))
            .is_some_and(|line| line.starts_with(text))
    })
}

/// `pod("api")` selected in a window 800 px tall, not shown as fetched yet.
async fn selected_pod(cx: &mut TestAppContext, dir: &tempfile::TempDir) -> TestWorkspace {
    let t = open_workspace(cx, dir.path()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1500.), px(800.)));
    open_and_select(cx, &t, KindId::pods(), &[("demo", "api", 0)], "api").await;
    wait_for_failed_fetch(cx, &t).await;
    t
}

fn healthy_pod() -> ObjectDetail {
    let mut detail = pod("api");
    detail.object["status"] = json!({"phase": "Running",
        "conditions": [{"type": "Ready", "status": "True"}],
        "containerStatuses": [{"name": "app", "ready": true, "state": {"running": {}}}]});
    detail.events.clear();
    detail
}

fn crashing_pod() -> ObjectDetail {
    let mut detail = pod("api");
    let conditions = detail.object["status"]["conditions"]
        .as_array_mut()
        .unwrap();
    conditions.insert(0, json!({"type": "PodScheduled", "status": "True"}));
    detail.object["status"]["containerStatuses"] = json!([{
        "name": "app", "ready": false, "restartCount": 4,
        "state": {"waiting": {"reason": "CrashLoopBackOff"}},
        "lastState": {"terminated": {"reason": "Error", "exitCode": 2}}
    }]);
    let labels = detail.object["metadata"]["labels"].as_object_mut().unwrap();
    for i in 0..30 {
        labels.insert(format!("label-{i}"), "x".into());
    }
    detail
}

// covers #1455: a failing pod shows its container, its failing condition and its newest Warning
// event before anything else, in view without scrolling; a healthy one keeps the usual order.
#[gpui_kit::test]
async fn a_failing_object_shows_its_evidence_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let tops = |cx: &mut TestAppContext, titles: &[&str]| -> Vec<Pixels> {
        titles
            .iter()
            .map(|title| {
                let id = gpui_kit::SharedString::from(format!("section-{title}"));
                bounds(cx, &t, id).top()
            })
            .collect()
    };
    show_fetched(cx, &t, crashing_pod());
    let order = tops(
        cx,
        &[
            "Containers",
            "Failing conditions",
            "Warning events",
            "Metadata",
            "Other conditions",
            "Events",
        ],
    );
    assert!(order.is_sorted(), "{order:?}");
    let state = bounds(cx, &t, "container-state-app");
    let warning = bounds(cx, &t, ("warning", 0usize));
    assert!(state.bottom() < px(800.) && warning.bottom() < px(800.));
    // Many labels start closed.
    let v = view(cx, &t);
    assert!(!v.read_with(cx, |v, _| v.labels_open()));

    show_fetched(cx, &t, healthy_pod());
    let order = tops(cx, &["Metadata", "Containers", "Conditions", "Events"]);
    assert!(order.is_sorted(), "{order:?}");
    assert_eq!(heading(cx, &t, "Failing conditions"), None);
    assert_eq!(heading(cx, &t, "Warning events"), None);
    // Decided once: labels that come and go neither open nor close them.
    assert!(!v.read_with(cx, |v, _| v.labels_open()));
}

// covers #1455: the finalizers that hold up a deletion show without opening Details.
#[gpui_kit::test]
async fn an_object_being_deleted_shows_its_finalizers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let mut detail = healthy_pod();
    detail.object["metadata"]["finalizers"] = json!(["example.com/hold"]);
    show_fetched(cx, &t, detail.clone());
    assert!(!has_line(cx, &t, "Finalizers: "), "under Details");
    detail.object["metadata"]["deletionTimestamp"] = "2026-01-01T01:00:00Z".into();
    show_fetched(cx, &t, detail);
    assert!(has_line(cx, &t, "Finalizers: example.com/hold"));
    assert!(has_line(cx, &t, "Deleting since: "));
}

/// `pod("api")`'s Warning event as `name`, last seen `minute` minutes past one.
fn warning(name: &str, minute: u32) -> k8s_openapi::api::core::v1::Event {
    let mut event = crashing_pod().events[0].clone();
    event.metadata.name = Some(name.into());
    let at = format!("2026-01-01T01:{minute:02}:00Z").parse().unwrap();
    event.last_timestamp = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(at));
    event
}

// covers #1455: when more events exist than were read, the newest may be missing: nothing is
// called the newest, and the pane says so.
#[gpui_kit::test]
async fn events_cut_short_are_not_called_the_newest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let mut detail = crashing_pod();
    detail.events = (0..5).rev().map(|i| warning(&i.to_string(), i)).collect();
    show_fetched(cx, &t, detail.clone());
    let title = heading(cx, &t, "Warning events").unwrap();
    assert_eq!(title, "WARNING EVENTS (newest 3 of 5)");
    assert!(t.find(cx, "events-truncated").is_none());
    detail.events_truncated = true;
    show_fetched(cx, &t, detail);
    let title = heading(cx, &t, "Warning events").unwrap();
    assert_eq!(title, "WARNING EVENTS (3 of 5+)");
    assert_eq!(heading(cx, &t, "Events").unwrap(), "EVENTS (5+)");
    assert!(t.find(cx, "events-truncated").is_some());
}

/// The pane of `pod("api")`, fetched, on a cluster that is current.
async fn current_pod(
    cx: &mut TestAppContext,
    dir: &tempfile::TempDir,
) -> (TestWorkspace, Box<dyn std::any::Any>) {
    let t = selected_pod(cx, dir).await;
    let sync = publish_sync(cx, &t, SyncState::Synced);
    cx.run_until_parked();
    show_fetched(cx, &t, crashing_pod());
    (t, Box::new(sync))
}

// covers #1455: back from the YAML after the next read was due, the events are old until it
// lands, and are not counted as if they were current.
#[gpui_kit::test]
async fn overdue_events_are_not_shown_as_current(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _sync) = current_pod(cx, &dir).await;
    let v = view(cx, &t);
    let back = |cx: &mut TestAppContext, after: Duration| {
        t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
        t.find(cx, "detail");
        v.update(cx, |v, _| v.age_events(after));
        cx.update_window(t.window, |_, window, cx| {
            let show = crate::ui::registry::ShowOverview;
            crate::ui::registry::perform(&show, window, cx).unwrap();
        })
        .unwrap();
        // The first draw, before any read can land.
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            let events = window.find(gpui_kit::SharedString::from("section-Events"));
            let note = window.try_find("events-note").is_some();
            (events.label().map(str::to_owned), note)
        })
        .unwrap()
    };
    assert_eq!(
        back(cx, Duration::from_secs(5)),
        (Some("EVENTS (1)".into()), false)
    );
    assert_eq!(back(cx, EVENTS_INTERVAL * 2), (Some("EVENTS".into()), true));
}

/// Waits until the events were read `reads` times on their own, the last time in vain: the core
/// of these tests is not connected.
async fn read_failed(cx: &mut TestAppContext, t: &TestWorkspace, reads: usize) {
    let v = view(cx, t);
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let events = &v.read(cx).events;
        events.reads == reads && events.error.is_some()
    })
    .await;
}

// covers #1455: a fetch that works ends the long wait failed reads led to, a read that was not
// wanted when its time came is taken up again, and a pane that is not drawn reads nothing.
#[gpui_kit::test]
async fn the_wait_for_the_next_read_starts_over(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _sync) = current_pod(cx, &dir).await;
    let v = view(cx, &t);
    let step = |cx: &mut TestAppContext, time: Duration| {
        t.find(cx, "detail");
        cx.run_until_parked();
        cx.executor().advance_clock(time);
        cx.run_until_parked();
    };
    step(cx, EVENTS_INTERVAL);
    read_failed(cx, &t, 1).await;
    // It now waits twice as long. A fetch works meanwhile.
    t.find(cx, "detail");
    show_fetched(cx, &t, crashing_pod());
    step(cx, EVENTS_INTERVAL);
    read_failed(cx, &t, 2).await;

    // Its time comes while the cluster is not current, before a draw could end the wait.
    show_fetched(cx, &t, crashing_pod());
    t.find(cx, "detail");
    v.update(cx, |v, _| {
        v.freshness
            .update(SyncState::Reconnecting { error: None }, false);
    });
    cx.executor().advance_clock(EVENTS_INTERVAL);
    cx.run_until_parked();
    assert_eq!(v.read_with(cx, |v, _| v.events.reads), 2);
    v.update(cx, |v, _| {
        v.freshness.update(SyncState::Synced, false);
        v.freshness.fetched(false);
    });
    step(cx, EVENTS_INTERVAL);
    read_failed(cx, &t, 3).await;

    show_fetched(cx, &t, crashing_pod());
    v.update(cx, |v, cx| v.set_on_screen(false, cx));
    cx.executor().advance_clock(EVENTS_INTERVAL * 40);
    cx.run_until_parked();
    assert_eq!(v.read_with(cx, |v, _| v.events.reads), 3, "it is not drawn");
}

// covers #1455: the identifiers are one step away, and no metadata label wraps or runs into
// the next line, at the default and the largest text size.
#[gpui_kit::test]
async fn metadata_lines_never_overlap(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    show_fetched(cx, &t, healthy_pod());
    assert!(
        t.find(cx, ("identifier", 0usize)).is_none(),
        "closed at first"
    );
    t.click(cx, "toggle-Details");
    for size in [15, *flint_core::settings::TEXT_SIZE_RANGE.end()] {
        t.model.update(cx, |model, _| model.set_text_size(size));
        cx.run_until_parked();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            model.read(cx).settings.text_size == size
        })
        .await;
        cx.run_until_parked();
        let lines: Vec<_> = [("meta", 0usize), ("meta", 1usize), ("meta", 2usize)]
            .into_iter()
            .chain([("identifier", 0usize), ("identifier", 1usize)])
            .map(|id| bounds(cx, &t, id))
            .collect();
        for pair in lines.windows(2) {
            assert!(pair[0].bottom() <= pair[1].top(), "{size}: {lines:?}");
            assert_eq!(
                pair[0].size.height, pair[1].size.height,
                "{size}: a label wraps"
            );
        }
    }
}

// covers #1455: with events that could not be read the heading has no number, and says so; with
// none it says zero.
#[gpui_kit::test]
async fn events_that_could_not_be_read_have_no_count(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let mut unread = healthy_pod();
    unread.events_error = Some("forbidden".into());
    show_fetched(cx, &t, unread);
    assert_eq!(heading(cx, &t, "Events").as_deref(), Some("EVENTS"));
    let note = t.label(cx, "events-note").unwrap();
    assert_eq!(note, "Events could not be read: forbidden");
    show_fetched(cx, &t, healthy_pod());
    assert_eq!(heading(cx, &t, "Events").as_deref(), Some("EVENTS (0)"));
    assert!(t.find(cx, "events-note").is_none());
}

// covers #1455: the open Overview reads the events again on its own. A read that fails keeps the
// events, says when they are from and why, and drops the count. Nothing is read on the YAML tab,
// under Settings, or while the cluster is not current.
#[gpui_kit::test]
async fn the_open_overview_reads_its_events_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let _sync = publish_sync(cx, &t, SyncState::Synced);
    cx.run_until_parked();
    show_fetched(cx, &t, crashing_pod());
    let v = view(cx, &t);
    let wait = |cx: &mut TestAppContext, time: Duration| {
        t.find(cx, "detail");
        cx.run_until_parked();
        cx.executor().advance_clock(time);
        cx.run_until_parked();
    };
    let reads = |cx: &mut TestAppContext| v.read_with(cx, |v, _| v.events.reads);
    assert_eq!(heading(cx, &t, "Events").as_deref(), Some("EVENTS (1)"));
    assert_eq!(reads(cx), 0);

    t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
    wait(cx, EVENTS_INTERVAL * 4);
    assert_eq!(reads(cx), 0, "the YAML shows no events");
    t.dispatch(cx, "detail::ShowOverview", Value::Null).unwrap();

    let _sync = publish_sync(cx, &t, SyncState::Reconnecting { error: None });
    cx.run_until_parked();
    wait(cx, EVENTS_INTERVAL * 4);
    assert_eq!(reads(cx), 0, "the cluster is not current");
    // They are then as old as the copy, and say so.
    let note = t.label(cx, "events-note").unwrap();
    assert!(note.starts_with("Events as of "), "{note}");

    let _sync = publish_sync(cx, &t, SyncState::Synced);
    cx.run_until_parked();
    show_fetched(cx, &t, crashing_pod());
    assert!(t.find(cx, "events-note").is_none());
    wait(cx, EVENTS_INTERVAL);
    let read = v.clone();
    // The core of these tests is not connected, so the read fails.
    cx.wait_for(t.window, WAIT, move |_, cx| {
        read.read(cx).events.error.is_some()
    })
    .await;
    assert_eq!(reads(cx), 1);
    assert_eq!(heading(cx, &t, "Events").as_deref(), Some("EVENTS"));
    let note = t.label(cx, "events-note").unwrap();
    assert!(
        note.starts_with("These events are from ") && note.contains("not connected"),
        "{note}"
    );
    assert!(
        t.find(cx, ("event", 0usize)).is_some(),
        "the last ones stay"
    );
    assert!(v.read_with(cx, |v, _| v.refresh_error.is_none()));

    v.update(cx, |v, cx| v.mark_gone(cx));
    wait(cx, EVENTS_INTERVAL * 40);
    assert_eq!(reads(cx), 1, "its object is gone");
}

/// `count` pods of the StatefulSet `uid-db`, of which the first `reporting` have a sample.
fn stateful_set_pods(count: usize, reporting: usize) -> UsageSource {
    let owner = PodOwner {
        group: "apps".into(),
        kind: "StatefulSet".into(),
        name: "db".into(),
        uid: "uid-db".into(),
    };
    let spec = serde_json::from_value(json!({"containers": [{"name": "app"}]})).unwrap();
    let pods: Vec<_> = (0..count)
        .map(|i| {
            let record = PodRecord {
                namespace: "demo".into(),
                name: format!("db-{i}").into(),
                created: Some(0),
                budget: PodBudgetCheck::of(&spec),
                node: None,
                owner: Some(owner.clone()),
                finished: false,
            };
            (["a", "b", "c", "d", "e"][i], record)
        })
        .collect();
    let samples = (0..reporting)
        .map(|i| {
            let sample = PodMetrics {
                namespace: "demo".into(),
                name: format!("db-{i}"),
                timestamp: Some(jiff::Timestamp::from_second(1_000).unwrap()),
                window: Some(jiff::SignedDuration::from_secs(15)),
                containers: Vec::new(),
            };
            (("demo".to_owned(), format!("db-{i}")), sample.sample())
        })
        .collect();
    let index = PodIndex::for_tests(pods, Controllers::new());
    UsageSource::workloads(Arc::new(samples), index, OwnerChain::Direct)
}

// covers #1455: the Usage section says which part of a workload's pods it covers, only when it
// is not all of them.
#[gpui_kit::test]
async fn a_workload_says_how_many_of_its_pods_report(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let kind = KindId::new("apps", "deployments");
    open_and_select(cx, &t, kind, &[("demo", "db", 0)], "db").await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, deployment("db", &["app"]));
    let v = view(cx, &t);
    let feed = |cx: &mut TestAppContext, count, reporting| {
        v.update(cx, |v, cx| {
            v.usage.set_source(stateful_set_pods(count, reporting));
            cx.notify();
        });
    };
    feed(cx, 5, 2);
    let text = t.label(cx, "usage-partial").expect("three are missing");
    assert!(text.starts_with("2 of 5 pods reporting"), "{text}");
    feed(cx, 5, 5);
    assert!(t.find(cx, "usage-partial").is_none());
    feed(cx, 5, 0);
    let text = t.label(cx, "usage-hint").expect("none reports");
    assert!(text.contains("0 of 5 pods reporting"), "{text}");
}

// covers #1455: on a protected cluster, Refresh and Close stay whole in the narrowest pane, and
// at the default width the end of a pod's name, which tells it from its siblings, shows.
#[gpui_kit::test]
async fn the_header_keeps_the_name_and_close_in_a_narrow_pane(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1500.), px(800.)));
    let name = "checkout-service-69c6f74b8b-qv4xv";
    open_and_select(cx, &t, KindId::pods(), &[("demo", name, 0)], name).await;
    wait_for_failed_fetch(cx, &t).await;
    show_fetched(cx, &t, pod(name));
    view(cx, &t).update(cx, |v, cx| v.set_protected(true, "prod".into(), cx));
    for width in [300, 460] {
        let args = json!({"pane": "detail", "width": width});
        t.dispatch(cx, "workspace::SetPaneWidth", args).unwrap();
        let pane = bounds(cx, &t, "detail");
        assert!(pane.size.width <= px(width as f32), "{width}: {pane:?}");
        let end = bounds(cx, &t, "detail-name-end");
        let refresh = bounds(cx, &t, "detail-refresh");
        let close = bounds(cx, &t, "detail-close");
        assert!(
            end.right() <= refresh.left(),
            "{width}: {end:?} {refresh:?}"
        );
        assert!(end.left() > pane.left() && end.size.width > px(0.));
        assert!(refresh.right() <= close.left() && close.right() <= pane.right());
        let actions = bounds(cx, &t, "detail-actions");
        assert!(actions.top() >= close.bottom(), "{width}: a row of its own");
        for id in ["detail-logs", "detail-shell", "detail-unlock"] {
            let button = bounds(cx, &t, id);
            assert!(button.right() <= pane.right(), "{width}: {id} is whole");
        }
    }
    assert_eq!(
        t.label(cx, "detail-name-end").as_deref(),
        Some("4b8b-qv4xv")
    );
}

// covers #1455: a condition's long reason gives way to its age, which stays in the pane.
#[gpui_kit::test]
async fn a_long_condition_keeps_its_age_in_the_pane(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = selected_pod(cx, &dir).await;
    let mut detail = crashing_pod();
    detail.object["status"]["conditions"] = json!([{
        "type": "ContainersReady", "status": "False",
        "reason": "ContainersNotReadyForAReasonThatIsLong",
        "lastTransitionTime": "2026-01-01T00:00:00Z"}]);
    show_fetched(cx, &t, detail);
    let args = json!({"pane": "detail", "width": 300});
    t.dispatch(cx, "workspace::SetPaneWidth", args).unwrap();
    let pane = bounds(cx, &t, "detail");
    let age = t.find(cx, ("condition-age", 0usize)).unwrap().bounds();
    assert!(
        age.size.width > px(0.) && age.right() <= pane.right(),
        "{age:?} {pane:?}"
    );
}
