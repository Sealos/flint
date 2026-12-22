use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertSummary};
use flint_core::problems::ProblemSeverity;
use gpui_kit::TestAppContext;

use super::super::tests::{PROD, at, bad_node, connected, feed, input, raised, tracker};
use super::super::{Alerts, Reading, install_with};
use super::UNDO_TIME;
use crate::notifications::FreedesktopSender;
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
    tracker.undo_acknowledge(done.clone(), at(650));
    assert!(
        tracker.find(&first).unwrap().acknowledged,
        "by itself before"
    );
    let snoozed = tracker.find(&second).unwrap();
    assert!(!snoozed.acknowledged);
    assert_eq!(snoozed.snoozed_until, until, "its snooze is back");
    assert!(!tracker.find(&third).unwrap().acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
    // A copy saved acknowledged meanwhile must not win over the undo.
    let saved = tracker.incidents();
    assert_eq!(saved.iter().map(|i| i.undone_acks).sum::<u32>(), 2);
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

#[gpui_kit::test]
async fn acknowledging_with_a_filter_leaves_a_hidden_critical_new(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        install_with(&t.model, Arc::new(FreedesktopSender), cx);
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
    cx.executor().advance_clock(UNDO_TIME);
    cx.run_until_parked();
    assert!(t.find(cx, "alerts-undo-offer").is_none());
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
        install_with(&t.model, Arc::new(FreedesktopSender), cx);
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
