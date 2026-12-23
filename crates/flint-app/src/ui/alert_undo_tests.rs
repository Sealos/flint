use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertSummary};
use flint_core::problems::ProblemSeverity;
use gpui_kit::{AppContext as _, TestAppContext};

use super::super::menu::tests::Answering;
use super::super::tests::{PROD, at, bad_node, connected, feed, input, raised, tracker};
use super::super::{AlertOrigin, AlertTracker, Alerts, MAX_INCIDENTS, Reading, install_with};
use super::{UNDO_TIME, later};
use crate::ui::support_tests::{kubeconfig_yaml, open_workspace, open_workspace_with};

#[test]
fn undo_gives_back_exactly_what_the_bulk_acknowledged() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1").tag;
    let nodes = |names: &[&str]| names.iter().map(|n| bad_node(PROD, n)).collect::<Vec<_>>();
    let second = feed(&mut tracker, &prod, nodes(&["n1", "n2"]), at(615))[0]
        .tag
        .clone();
    let third = feed(&mut tracker, &prod, nodes(&["n1", "n2", "n3"]), at(630))[0]
        .tag
        .clone();
    tracker.acknowledge(&first);
    tracker.snooze(&second, at(640), 1);
    let until = tracker.find(&second).unwrap().snoozed_until;

    let done = tracker.acknowledge_tags(&[first.clone(), second.clone(), third.clone()]);
    assert_eq!(tracker.unacknowledged_count(), 0);
    let before: Vec<u32> = tracker.recent().map(|r| r.revision).collect();
    assert_eq!(tracker.undo_acknowledge(done.clone(), at(650)), 0);
    assert!(
        tracker.find(&first).unwrap().acknowledged,
        "by itself before"
    );
    let snoozed = tracker.find(&second).unwrap();
    assert!(!snoozed.acknowledged);
    assert_eq!(snoozed.snoozed_until, until, "its snooze is back");
    assert!(!tracker.find(&third).unwrap().acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
    assert!(
        tracker
            .recent()
            .zip(before)
            .any(|(r, was)| r.revision > was)
    );

    // A snooze that ran out meanwhile stays over.
    let done = tracker.acknowledge_tags(std::slice::from_ref(&second));
    tracker.undo_acknowledge(done, at(640 + 3601));
    assert_eq!(tracker.find(&second).unwrap().snoozed_until, None);
}

#[test]
fn a_bulk_acknowledgement_that_changes_nothing_leaves_the_offer_before_it() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &prod, "n1").tag;
    let done = tracker.acknowledge_tags(std::slice::from_ref(&tag));
    let kept = tracker.undoable.clone();
    assert_eq!(kept.len(), 1);
    assert!(tracker.acknowledge_tags(&[tag]).0.is_empty());
    assert_eq!(tracker.undoable, kept);
    assert_eq!(tracker.undo_acknowledge(done, at(650)), 0);
}

#[test]
fn a_snooze_and_its_end_note_when_as_an_acknowledgement_does() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &prod, "n1").tag;
    let changed = |tracker: &AlertTracker| tracker.find(&tag).unwrap().ack_changed;
    assert_eq!(changed(&tracker), None);
    tracker.snooze(&tag, at(640), 1);
    let snoozed = changed(&tracker);
    assert!(snoozed.is_some());
    tracker.unsnooze(&tag);
    assert!(changed(&tracker) > snoozed);
}

#[test]
fn a_pass_under_way_overrules_neither_an_acknowledgement_nor_its_undo() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &prod, "n1").tag;
    let nodes = vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")];
    let snapshot = super::super::tests::snapshot(PROD, nodes, at(615));
    let discovery = super::super::tests::complete();
    let inputs = [input(
        &prod,
        Reading::Feed {
            snapshot: &snapshot,
            discovery: Some(&discovery),
        },
    )];

    let running = tracker.start(&inputs, at(615));
    let done = tracker.acknowledge_tags(std::slice::from_ref(&tag));
    let sent = tracker.finish(running, &inputs).expect("it still holds");
    assert_eq!(sent.len(), 1, "n2 is new");
    assert!(tracker.find(&tag).unwrap().acknowledged);

    let running = tracker.start(&inputs, at(630));
    tracker.undo_acknowledge(done, at(630));
    tracker.finish(running, &inputs).expect("it still holds");
    assert!(!tracker.find(&tag).unwrap().acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 2);
}

#[test]
fn a_later_change_is_noted_as_later_even_with_the_clock_set_back() {
    let ahead = at(3600);
    assert!(later(Some(ahead)) > ahead);
    assert!(later(None) <= at(60));
}

#[test]
fn undo_reaches_an_alert_whose_context_shows_another_server_and_counts_the_gone() {
    let prod = connected(PROD);
    let mut first_run = tracker();
    raised(&mut first_run, &prod, "n1");
    let mut tracker = tracker();
    tracker.restore(first_run.incidents());
    tracker.resume(at(700), |_| Some(AlertOrigin::of(&prod)));
    let earlier = tracker.recent().next().unwrap().notification.tag.clone();
    let now = tracker
        .record(outage(), &input(&prod, Reading::Lost), at(700))
        .tag;
    let done = tracker.acknowledge_tags(&[earlier, now]);

    // Its context shows another server: the earlier run's alert only waits, and is saved.
    let moved = |_: &str| Some(Some("https://moved.example"));
    assert!(tracker.purge_removed(moved));
    assert_eq!(tracker.waiting.len(), 1);
    assert_eq!(tracker.undo_acknowledge(done, at(710)), 0);
    assert!(!tracker.waiting[0].acknowledged);
    assert!(tracker.incidents().iter().all(|i| !i.acknowledged));

    // One whose context left is gone, and counted.
    let tags: Vec<String> = tracker
        .recent()
        .map(|r| r.notification.tag.clone())
        .collect();
    let done = tracker.acknowledge_tags(&tags);
    tracker.purge_removed(|_| None);
    assert_eq!(tracker.undo_acknowledge(done, at(720)), 1);
}

fn outage() -> AlertEvent {
    AlertEvent::ClusterUnavailable {
        cluster: PROD.into(),
        open: 0,
        reason: None,
    }
}

#[test]
fn a_full_inbox_keeps_what_can_still_be_undone() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let input = input(&prod, Reading::Lost);
    let first = tracker.record(outage(), &input, at(0)).tag;
    let done = tracker.acknowledge_tags(std::slice::from_ref(&first));
    for _ in 0..MAX_INCIDENTS {
        tracker.record(outage(), &input, at(1));
    }
    assert_eq!(tracker.recent().count(), MAX_INCIDENTS);
    assert!(tracker.find(&first).is_some());
    assert_eq!(tracker.undo_acknowledge(done, at(2)), 0);
    // Over, it goes like any other.
    tracker.acknowledge(&first);
    tracker.record(outage(), &input, at(3));
    assert!(tracker.find(&first).is_none());
}

// Looking away right after Acknowledge All must not count the alerts as seen: Undo brings them back.
#[gpui_kit::test]
async fn undo_after_looking_away_shows_the_strip_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        install_with(&t.model, Arc::new(Answering), cx);
        cx.global::<Alerts>().0.clone()
    });
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    center.update(cx, |center, cx| {
        center.summary_alert_for_test("kind-alpha", cx);
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    t.click(cx, "home-since-acknowledge-all");
    assert!(t.find(cx, "home-since-last-looked").is_none());
    let away = |cx: &mut TestAppContext| {
        t.workspace.update(cx, |ws, cx| ws.record_last_looked(cx));
        cx.run_until_parked();
    };
    away(cx);
    t.click(cx, "alerts-undo");
    assert!(t.find(cx, "home-since-last-looked").is_some());
    // Once Undo is over, looking away counts.
    t.click(cx, "home-since-acknowledge-all");
    cx.executor().advance_clock(UNDO_TIME);
    cx.run_until_parked();
    away(cx);
    t.workspace.read_with(cx, |ws, cx| {
        assert!(!ws.has_unacknowledged_since(cx));
    });
}

#[gpui_kit::test]
async fn acknowledging_with_a_filter_leaves_a_hidden_critical_new(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        install_with(&t.model, Arc::new(Answering), cx);
        cx.global::<Alerts>().0.clone()
    });
    let [alpha, beta] = center.update(cx, |center, cx| {
        let clusters = center.model.read(cx).clusters.clone();
        let tags = ["kind-alpha", "kind-beta"].map(|name| {
            let cluster = clusters.iter().find(|c| c.info.name == name).unwrap();
            let event = AlertEvent::Summary(AlertSummary {
                cluster: name.into(),
                new: 1,
                resolved: 0,
                untracked: 0,
                highest: Some(ProblemSeverity::Critical),
            });
            let input = input(cluster, Reading::Lost);
            center.tracker.record(event, &input, at(0)).tag
        });
        cx.notify();
        tags
    });
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    assert_eq!(
        t.label(cx, "alerts-ack-all").as_deref(),
        Some("Acknowledge All 2")
    );
    t.dispatch(
        cx,
        "workspace::SetAlertFilter",
        serde_json::json!({ "field": "Cluster", "value": "kind-alpha" }),
    )
    .unwrap();
    assert_eq!(
        t.label(cx, "alerts-ack-all").as_deref(),
        Some("Acknowledge 1 Shown")
    );
    t.click(cx, "alerts-ack-all");
    let new = |cx: &TestAppContext, tag: &str| {
        center.read_with(cx, |c, _| !c.tracker.find(tag).unwrap().acknowledged)
    };
    assert!(!new(cx, &alpha));
    assert!(new(cx, &beta), "hidden by the filter");
    assert!(t.find(cx, "alerts-ack-all").is_none(), "nothing left shown");

    assert_eq!(
        t.label(cx, "alerts-undo-offer").as_deref(),
        Some("Acknowledged 1 alert.")
    );
    t.click(cx, "alerts-undo");
    assert!(new(cx, &alpha));
    assert!(t.find(cx, "alerts-undo-offer").is_none());

    // The offer ends by itself, and Undo then does nothing.
    t.click(cx, "alerts-ack-all");
    assert!(t.find(cx, "alerts-undo-offer").is_some());
    for _ in 0..40 {
        if t.find(cx, "alerts-undo").unwrap().focused() == Some(true) {
            break;
        }
        t.press(cx, "tab");
    }
    assert_eq!(t.find(cx, "alerts-undo").unwrap().focused(), Some(true));
    cx.executor().advance_clock(UNDO_TIME);
    cx.run_until_parked();
    assert!(t.find(cx, "alerts-undo-offer").is_none());
    // The keyboard goes on in the view.
    assert_eq!(t.find(cx, "alerts-view").unwrap().focused(), Some(true));
    t.dispatch(
        cx,
        "workspace::UndoAcknowledgeAlerts",
        serde_json::Value::Null,
    )
    .unwrap();
    assert!(!new(cx, &alpha));
}

// Seven clusters, one of them with six incidents: more than Home lists of either.
#[gpui_kit::test]
async fn home_says_what_acknowledge_all_covers_and_leads_to_the_rest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..7).map(|i| format!("prod-{i}")).collect();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts: Vec<_> = (names.iter())
            .map(|name| (name.as_str(), servers.silent.as_str()))
            .collect();
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    let center = cx.update(|cx| {
        install_with(&t.model, Arc::new(Answering), cx);
        cx.global::<Alerts>().0.clone()
    });
    center.update(cx, |center, cx| {
        let clusters = center.model.read(cx).clusters.clone();
        for cluster in &clusters {
            let name = &cluster.info.name;
            let count = if name == "prod-0" { 6 } else { 1 };
            for _ in 0..count {
                let event = AlertEvent::Summary(AlertSummary {
                    cluster: name.as_str().into(),
                    new: 1,
                    resolved: 0,
                    untracked: 0,
                    highest: (name == "prod-0").then_some(ProblemSeverity::Critical),
                });
                let input = input(cluster, Reading::Lost);
                center.tracker.record(event, &input, at(0));
            }
        }
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    assert_eq!(
        t.label(cx, "home-since-acknowledge-all").as_deref(),
        Some("Acknowledge all 12 incidents since you last looked")
    );
    assert_eq!(
        t.label(cx, "home-since-not-shown").as_deref(),
        Some("12 incidents are not shown here, 6 of them critical.")
    );
    t.dispatch(
        cx,
        "workspace::ToggleSinceLastLookedCluster",
        serde_json::json!({ "cluster": "prod-0" }),
    )
    .unwrap();
    assert_eq!(
        t.label(cx, "home-since-not-shown").as_deref(),
        Some("7 incidents are not shown here, 1 of them critical.")
    );

    let rows = |cx: &mut TestAppContext| t.ids_with_prefix(cx, "alert-row-").len();
    t.click(cx, "home-since-more-prod-0");
    assert!(t.find(cx, "alerts-view").is_some());
    assert_eq!(rows(cx), 6, "only that cluster's");
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    t.click(cx, "home-since-more-clusters");
    assert!(t.find(cx, "alerts-view").is_some());
    assert_eq!(rows(cx), 12);

    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    t.click(cx, "home-since-acknowledge-all");
    assert!(t.find(cx, "home-since-last-looked").is_none());
    t.click(cx, "alerts-undo");
    assert!(t.find(cx, "home-since-last-looked").is_some());
    center.read_with(cx, |center, _| assert_eq!(center.view_count(), 12));
}

#[test]
fn a_new_alert_is_saved_though_every_other_can_still_be_undone() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let input = input(&prod, Reading::Lost);
    let tags: Vec<String> = (0..MAX_INCIDENTS)
        .map(|_| tracker.record(outage(), &input, at(0)).tag)
        .collect();
    let done = tracker.acknowledge_tags(&tags);
    let new = tracker.record(outage(), &input, at(1)).tag;
    assert!(tracker.find(&new).is_some());

    let dir = tempfile::tempdir().unwrap();
    let store = flint_core::incident_history::IncidentStore::new(dir.path());
    store.save(1, tracker.incidents()).unwrap();
    let saved = flint_core::incident_history::load(dir.path());
    let open: Vec<_> = saved.iter().filter(|i| !i.acknowledged).collect();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].at, at(1));
    // The oldest on offer made room, and Undo says so.
    assert_eq!(tracker.undo_acknowledge(done, at(2)), 1);
}
