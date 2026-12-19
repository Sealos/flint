//! What happens on the UI thread while a pass runs, with each step run by hand: no test waits.

use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertKey};
use flint_core::discovery::ClusterDiscovery;
use flint_core::handle::{ClusterSummary, ConnectionState};
use flint_core::incident_history::{self, IncidentDelivery, IncidentStore};
use flint_core::problems::{Problem, ProblemSubject};
use flint_core::suppressions::{Scope, Suppression};
use flint_core::telemetry::{Availability, TelemetrySnapshot};
use flint_core::thresholds::{ThresholdMetric, ThresholdOverrides, Thresholds};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use jiff::{SignedDuration, Timestamp};

use super::super::tests::{
    AlertTracker, PROD, TrackerInput, at, bad_node, complete, connected, feed, feed_of, input,
    kept, large_snapshot, raised, short_outage, snapshot, tracker,
};
use super::super::{AlertCenter, AlertJudge, Delivery, PASS_EVERY, PASS_GAP, Reading};
use super::{AlertConfig, Found, Held, Judged, PassInput, Running};
use crate::notifications::{FreedesktopSender, Notification};
use crate::ui::support_tests::open_workspace;

/// A tracker that raised `n1`, with a pass over `n1` and the new `n2` on its way.
struct Late {
    tracker: AlertTracker,
    prod: ClusterSummary,
    discovery: ClusterDiscovery,
    both: TelemetrySnapshot,
    first: Notification,
    judged: Judged,
}

impl Late {
    /// Two bad nodes, as `alter` changes the cluster's part in the pass.
    fn with(alter: impl FnOnce(&mut TrackerInput<'_>)) -> Self {
        let prod = connected(PROD);
        let discovery = complete();
        let mut tracker = tracker();
        let first = raised(&mut tracker, &prod, "n1");
        let nodes = vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")];
        let both = snapshot(PROD, nodes, at(620));
        let mut pass = input(&prod, feed_of(&both, &discovery));
        alter(&mut pass);
        let judged = tracker.start(&[pass], at(620));
        assert_eq!(tracker.recent().count(), 1, "nothing is told yet");
        Self {
            tracker,
            prod,
            discovery,
            both,
            first,
            judged,
        }
    }

    fn new() -> Self {
        Self::with(|_| {})
    }

    /// The answer arrives with the cluster as `change` makes it. Returns what is sent, what a later
    /// pass over the same two nodes sends with nothing changed, and the tracker.
    fn arrive(
        self,
        change: impl FnOnce(&mut TrackerInput<'_>),
    ) -> (Vec<Notification>, Vec<Notification>, AlertTracker) {
        let Self {
            mut tracker,
            prod,
            discovery,
            both,
            judged,
            ..
        } = self;
        let usual = || input(&prod, feed_of(&both, &discovery));
        let mut now = usual();
        change(&mut now);
        let sent = tracker.finish(judged, &[now]);
        let later = tracker.observe(&[usual()], at(640));
        (sent, later, tracker)
    }
}

/// How many entries of the inbox raise a problem.
fn raises(tracker: &AlertTracker) -> usize {
    tracker
        .recent()
        .filter(|r| matches!(r.event, AlertEvent::Raised(_)))
        .count()
}

#[test]
fn a_late_answer_is_told_once_and_timed_by_the_start_of_its_pass() {
    let (sent, later, tracker) = Late::new().arrive(|_| {});
    assert_eq!(sent.len(), 1);
    assert!(later.is_empty(), "{later:?}");
    assert_eq!(raises(&tracker), 2);
    assert_eq!(tracker.recent().next().unwrap().at, at(620));
}

#[test]
fn acknowledging_and_snoozing_while_a_pass_runs_stand() {
    let mut late = Late::new();
    assert!(late.tracker.acknowledge(&late.first.tag));
    let tag = late.first.tag.clone();
    let (sent, _, tracker) = late.arrive(|_| {});
    assert!(tracker.find(&tag).unwrap().acknowledged);
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);

    let mut late = Late::new();
    let tag = late.first.tag.clone();
    assert!(late.tracker.snooze(&tag, at(621), 4));
    let until = late.tracker.find(&tag).unwrap().snoozed_until;
    let (_, _, tracker) = late.arrive(|_| {});
    assert_eq!(tracker.find(&tag).unwrap().snoozed_until, until);
    assert_eq!(tracker.unacknowledged_count(), 1, "only the new one");
}

#[test]
fn acknowledging_all_that_was_drawn_stands_around_a_late_answer() {
    // Drawn while the pass runs, clicked before its answer or after it.
    for clicked_first in [true, false] {
        let mut late = Late::new();
        let tag = late.first.tag.clone();
        let drawn = late.tracker.bulk_action();
        if clicked_first {
            late.tracker.acknowledge_all(&drawn);
        }
        let (sent, later, mut tracker) = late.arrive(|_| {});
        assert!(later.is_empty(), "{later:?}");
        if !clicked_first {
            tracker.acknowledge_all(&drawn);
        }
        assert!(tracker.find(&tag).unwrap().acknowledged, "{clicked_first}");
        assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);
        assert_eq!(tracker.unacknowledged_count(), 1, "only the new one");
    }

    // Drawn before the pass starts, clicked once its answer is in.
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let drawn = tracker.bulk_action();
    let nodes = vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")];
    let both = snapshot(PROD, nodes, at(620));
    let pass = [input(&prod, feed_of(&both, &discovery))];
    let judged = tracker.start(&pass, at(620));
    let sent = tracker.finish(judged, &pass);
    tracker.acknowledge_all(&drawn);
    assert!(tracker.find(&first.tag).unwrap().acknowledged);
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);
}

#[test]
fn a_cluster_muted_while_a_pass_runs_is_recorded_once_and_not_sent() {
    let (sent, later, mut tracker) = Late::new().arrive(|now| {
        now.deliver = false;
        now.turned_off = 1;
    });
    assert!(sent.is_empty() && later.is_empty(), "{sent:?} {later:?}");
    assert_eq!(raises(&tracker), 2);
    let newest = tracker.recent().next().unwrap();
    assert_eq!(newest.delivery, Delivery::Off);
    assert_eq!(tracker.take_outbox().len(), 1, "only n1 for the webhooks");

    // Off and on again meanwhile: what was on its way stays unsent.
    let (sent, later, tracker) = Late::new().arrive(|now| now.turned_off = 1);
    assert!(sent.is_empty() && later.is_empty(), "{sent:?} {later:?}");
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn a_cluster_unmuted_while_a_pass_runs_is_told_of_its_new_problem_once() {
    let late = Late::with(|input| input.deliver = false);
    let (sent, later, tracker) = late.arrive(|_| {});
    assert_eq!(sent.len(), 1);
    assert!(later.is_empty(), "{later:?}");
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn an_answer_for_a_cluster_no_longer_watched_waits_for_the_next_pass() {
    // Paused and disconnected clusters both read as not watched.
    let (sent, later, tracker) = Late::new().arrive(|now| now.reading = Reading::NotWatched);
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(later.len(), 1, "back at once: still there, so told now");
    assert_eq!(raises(&tracker), 2);

    let late = Late::new();
    let Late {
        mut tracker,
        prod,
        judged,
        ..
    } = late;
    let paused = [input(&prod, Reading::NotWatched)];
    assert!(tracker.finish(judged, &paused).is_empty());
    assert!(!tracker.checked.contains(PROD));
    assert_eq!(tracker.recent().count(), 1, "nothing is recorded");
    assert!(tracker.observe(&paused, at(640)).is_empty());
    assert!(tracker.observe(&paused, at(700)).is_empty());
    assert_eq!(tracker.recent().count(), 1);
}

#[test]
fn an_answer_for_a_removed_or_replaced_cluster_does_nothing() {
    let late = Late::new();
    let Late {
        mut tracker,
        judged,
        ..
    } = late;
    assert!(tracker.finish(judged, &[]).is_empty());
    assert!(tracker.checked.is_empty());
    tracker.observe(&[], at(640));
    assert_eq!(tracker.recent().count(), 0);
    assert!(tracker.judge.origins.is_empty());

    let late = Late::new();
    let Late {
        mut tracker,
        mut prod,
        discovery,
        both,
        judged,
        ..
    } = late;
    prod.generation += 1;
    let other = [input(&prod, feed_of(&both, &discovery))];
    assert!(tracker.finish(judged, &other).is_empty());
    assert!(!tracker.checked.contains(PROD), "its check was another's");
    assert_eq!(tracker.recent().count(), 1);
    // What it shows first is its baseline, as for any other cluster.
    assert!(tracker.observe(&other, at(640)).is_empty());
}

fn key(problem: &Problem) -> AlertKey {
    AlertKey::of(problem.kind(), &problem.id.subject, problem.owner.as_ref())
}

fn rule(problem: &Problem) -> Suppression {
    let ProblemSubject::Node { .. } = &problem.id.subject else {
        panic!("a node")
    };
    Suppression {
        cluster: PROD.into(),
        server: "https://prod.example:6443".into(),
        kind: problem.kind(),
        scope: Scope::Object(problem.id.subject.clone()),
        reason: "planned".into(),
        who: "operator".into(),
        expires_at: at(100_000),
    }
}

#[test]
fn a_problem_suppressed_while_a_pass_runs_is_not_told_until_the_rule_goes() {
    let late = Late::new();
    let Late {
        mut tracker,
        prod,
        discovery,
        both,
        judged,
        ..
    } = late;
    let n2 = bad_node(PROD, "n2");
    let with_rule = |reading| TrackerInput {
        rules: vec![rule(&n2)],
        ..input(&prod, reading)
    };
    let now = [with_rule(feed_of(&both, &discovery))];
    assert!(tracker.finish(judged, &now).is_empty());
    assert_eq!(raises(&tracker), 1);

    // The feed follows the rule, then the rule goes.
    let mut hidden = snapshot(PROD, vec![bad_node(PROD, "n1")], at(640));
    hidden.suppressed.push(key(&n2));
    let pass = [with_rule(feed_of(&hidden, &discovery))];
    assert!(tracker.observe(&pass, at(640)).is_empty());
    assert_eq!(raises(&tracker), 1);
    let pass = [input(&prod, feed_of(&both, &discovery))];
    assert_eq!(tracker.observe(&pass, at(660)).len(), 1);
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn a_rule_gone_while_a_pass_runs_closes_no_alert() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let n1 = bad_node(PROD, "n1");
    let mut hidden = snapshot(PROD, vec![], at(620));
    hidden.suppressed.push(key(&n1));
    let with_rule = || TrackerInput {
        rules: vec![rule(&n1)],
        ..input(&prod, feed_of(&hidden, &discovery))
    };
    let judged = tracker.start(&[with_rule()], at(620));
    tracker.finish(judged, &[input(&prod, feed_of(&hidden, &discovery))]);
    assert!(!tracker.find(&first.tag).unwrap().acknowledged);
    tracker.observe(&[with_rule()], at(640));
    assert!(tracker.find(&first.tag).unwrap().acknowledged);
}

#[test]
fn a_recovery_found_for_a_cluster_left_meanwhile_is_told_after_a_full_cooldown() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let calm = snapshot(PROD, Vec::new(), at(620));
    let usual = [input(&prod, feed_of(&calm, &discovery))];
    assert!(tracker.observe(&usual, at(620)).is_empty());
    let judged = tracker.start(&usual, at(1220));
    let paused = [input(&prod, Reading::NotWatched)];
    assert!(tracker.finish(judged, &paused).is_empty());
    assert!(tracker.observe(&usual, at(1230)).is_empty());
    assert!(tracker.observe(&usual, at(1820)).is_empty());
    let sent = tracker.observe(&usual, at(1830));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let newest = tracker.recent().next().unwrap();
    assert!(matches!(newest.event, AlertEvent::Resolved(_)));
}

#[test]
fn data_that_cannot_be_read_resolves_nothing_however_late() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let mut unread = snapshot(PROD, Vec::new(), at(620));
    unread.availability = Availability::CannotBeChecked(None);
    let mut denied = snapshot(PROD, Vec::new(), at(620));
    denied.unchecked = super::ALL_KINDS.to_vec();
    let calm = snapshot(PROD, Vec::new(), at(620));
    let readings = [
        feed_of(&unread, &discovery),
        feed_of(&denied, &discovery),
        Reading::Lost,
        Reading::NotWatched,
    ];
    for (n, reading) in (0..).zip(readings) {
        let judged = tracker.start(&[input(&prod, reading)], at(620 + 1500 * n));
        // Readable by the time the answer arrives, which says nothing about the pass.
        let now = [input(&prod, feed_of(&calm, &discovery))];
        tracker.finish(judged, &now);
        assert!(!tracker.checked.contains(PROD), "{n}");
        let resolved = |r: &super::super::RecentAlert| matches!(r.event, AlertEvent::Resolved(_));
        assert!(!tracker.recent().any(resolved), "{n}");
    }
}

#[test]
fn a_changed_grace_or_keep_watching_turned_off_withholds_an_outage() {
    let prod = connected(PROD);
    let start = || {
        let mut tracker = AlertTracker::with_config("test".into(), short_outage());
        let lost = [kept(&prod, Reading::Lost)];
        assert!(tracker.observe(&lost, at(0)).is_empty());
        let judged = tracker.start(&lost, at(10));
        (tracker, judged)
    };
    let (mut tracker, judged) = start();
    assert_eq!(
        tracker.finish(judged, &[kept(&prod, Reading::Lost)]).len(),
        1
    );

    let (mut tracker, judged) = start();
    tracker.grace = SignedDuration::from_secs(60);
    let lost = [kept(&prod, Reading::Lost)];
    assert!(tracker.finish(judged, &lost).is_empty());
    assert!(tracker.observe(&lost, at(59)).is_empty());
    assert_eq!(tracker.observe(&lost, at(60)).len(), 1, "from the start");

    let (mut tracker, judged) = start();
    let off = [input(&prod, Reading::NotWatched)];
    assert!(tracker.finish(judged, &off).is_empty());
    assert!(tracker.observe(&off, at(20)).is_empty());
    assert_eq!(tracker.recent().count(), 0);
}

#[test]
fn a_message_about_several_clusters_leaves_out_those_changed_meanwhile() {
    let clusters: Vec<ClusterSummary> = (0..8).map(|n| connected(&format!("c{n}"))).collect();
    let discovery = complete();
    let snapshots = |nodes: usize, now: Timestamp| -> Vec<TelemetrySnapshot> {
        clusters
            .iter()
            .map(|cluster| {
                let id = &cluster.info.name;
                let nodes = (0..nodes).map(|n| bad_node(id, &format!("n{n}")));
                snapshot(id, nodes.collect(), now)
            })
            .collect()
    };
    let (calm, bad) = (snapshots(0, at(0)), snapshots(8, at(600)));
    let inputs = |snapshots| -> Vec<TrackerInput<'_>> {
        let snapshots: &Vec<TelemetrySnapshot> = snapshots;
        clusters
            .iter()
            .zip(snapshots)
            .map(|(cluster, snapshot)| input(cluster, feed_of(snapshot, &discovery)))
            .collect()
    };
    let combined = |tracker: &AlertTracker, delivery: &Delivery| {
        tracker.recent().find_map(|r| match &r.event {
            AlertEvent::FleetSummary(fleet) if r.delivery == *delivery => {
                Some((fleet.first.to_string(), fleet.clusters, fleet.new))
            }
            _ => None,
        })
    };
    let run = |change: &dyn Fn(&mut Vec<TrackerInput<'_>>)| {
        let mut tracker = tracker();
        tracker.observe(&inputs(&calm), at(0));
        let judged = tracker.start(&inputs(&bad), at(600));
        let mut now = inputs(&bad);
        change(&mut now);
        let sent = tracker.finish(judged, &now);
        (tracker, sent)
    };
    let (tracker, _) = run(&|_| {});
    let (first, all, new) = combined(&tracker, &Delivery::Sending).expect("one message");

    let gone = |now: &mut Vec<TrackerInput<'_>>| now.retain(|input| *input.cluster != *first);
    let (tracker, _) = run(&gone);
    let (next, left, fewer) = combined(&tracker, &Delivery::Sending).expect("still one");
    assert_ne!(next, first);
    assert_eq!(left, all - 1);
    assert!(fewer < new);

    let mute = |now: &mut Vec<TrackerInput<'_>>| {
        for input in now.iter_mut().filter(|input| *input.cluster == *first) {
            input.deliver = false;
            input.turned_off = 1;
        }
    };
    let (tracker, sent) = run(&mute);
    assert_eq!(
        combined(&tracker, &Delivery::Sending),
        Some((next, left, fewer))
    );
    assert!(sent.iter().all(|n| *n.cluster != *first), "{sent:?}");
    let recorded = tracker
        .recent()
        .any(|r| *r.notification.cluster == *first && r.delivery == Delivery::Off);
    assert!(recorded, "its own counts are in the inbox");

    // All of them left and came back: the next pass tells all of it, once.
    let all_left = |now: &mut Vec<TrackerInput<'_>>| {
        for input in now {
            input.reading = Reading::NotWatched;
        }
    };
    let bodies = |sent: &[Notification]| {
        let mut bodies: Vec<String> = sent.iter().map(|n| n.body.clone()).collect();
        bodies.sort();
        bodies
    };
    let (_, usual) = run(&|_| {});
    let (mut tracker, sent) = run(&all_left);
    assert!(sent.is_empty() && tracker.recent().count() == 0);
    let later = tracker.observe(&inputs(&bad), at(610));
    assert_eq!(bodies(&later), bodies(&usual));
    assert!(combined(&tracker, &Delivery::Sending).is_some());
    for second in [620, 1300, 2000] {
        let again = tracker.observe(&inputs(&bad), at(second));
        assert!(again.is_empty(), "{again:?}");
    }
}

#[test]
fn a_hold_down_counts_from_pass_starts_not_from_late_answers() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    feed(&mut tracker, &prod, Vec::new(), at(0));
    let mut waiting = bad_node(PROD, "n1");
    waiting.configured_hold_down = Some(SignedDuration::from_secs(120));
    let held = snapshot(PROD, vec![waiting], at(10));
    let usual = [input(&prod, feed_of(&held, &discovery))];
    // However late the first answer is taken, the wait runs from its pass.
    let judged = tracker.start(&usual, at(10));
    assert!(tracker.finish(judged, &usual).is_empty());
    assert!(tracker.observe(&usual, at(129)).is_empty());
    assert_eq!(tracker.observe(&usual, at(130)).len(), 1);
}

#[test]
fn a_failed_pass_loses_nothing_and_repeats_nothing() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let both = [bad_node(PROD, "n1"), bad_node(PROD, "n2")];
    let both = Arc::new(snapshot(PROD, both.into(), at(620)));
    let usual = [input(&prod, feed_of(&both, &discovery))];

    // n2 arrives with a pass that panics after judging it.
    let failing = PassInput {
        view: tracker.view(&usual),
        held: vec![Held::Feed {
            snapshot: Arc::clone(&both),
            discovery: Some(Arc::new(complete())),
        }],
        unacknowledged: Vec::new(),
        now: at(620),
    };
    let mut judge = tracker.judge.clone();
    judge.panics = true;
    let (mut judge, judged) = failing.judge(judge);
    assert!(judged.is_none());
    judge.panics = false;
    tracker.judge = judge;

    // The next pass tells it, once, and says nothing again of n1, which still resolves.
    let sent = tracker.observe(&usual, at(635));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].body.contains("n2"));
    assert!(tracker.observe(&usual, at(650)).is_empty());
    let calm = snapshot(PROD, Vec::new(), at(660));
    let calm = [input(&prod, feed_of(&calm, &discovery))];
    assert!(tracker.observe(&calm, at(660)).is_empty());
    assert_eq!(tracker.observe(&calm, at(1260)).len(), 2, "both resolve");
}

#[test]
fn a_problem_judged_under_old_thresholds_is_told_only_under_the_new_ones() {
    let metric = ThresholdMetric::ALL[0];
    let mut overrides = ThresholdOverrides::default();
    overrides
        .set(metric, Some(metric.default_value() + 1))
        .unwrap();
    let changed = Thresholds::default().merged(&overrides);
    assert_ne!(changed, Thresholds::default());
    let late = Late::new();
    let Late {
        mut tracker,
        prod,
        discovery,
        both,
        judged,
        ..
    } = late;
    let now = [TrackerInput {
        thresholds: changed,
        ..input(&prod, feed_of(&both, &discovery))
    }];
    assert!(tracker.finish(judged, &now).is_empty());
    assert_eq!(raises(&tracker), 1);
    assert_eq!(tracker.observe(&now, at(640)).len(), 1);
    assert!(tracker.observe(&now, at(660)).is_empty());
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn an_outage_and_a_recovery_dropped_once_are_each_told_once_later() {
    let prod = connected(PROD);
    let discovery = complete();
    let calm = snapshot(PROD, Vec::new(), at(0));
    let full = [kept(&prod, feed_of(&calm, &discovery))];
    let lost = [kept(&prod, Reading::Lost)];
    let left = [input(&prod, Reading::NotWatched)];
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    assert!(tracker.observe(&full, at(0)).is_empty());
    assert!(tracker.observe(&lost, at(1)).is_empty());

    let judged = tracker.start(&lost, at(10));
    assert!(tracker.finish(judged, &left).is_empty());
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.observe(&lost, at(11)).len(), 1);
    assert!(tracker.observe(&lost, at(12)).is_empty());

    let judged = tracker.start(&full, at(20));
    assert!(tracker.finish(judged, &left).is_empty());
    assert_eq!(tracker.recent().count(), 1);
    assert_eq!(tracker.observe(&full, at(21)).len(), 1);
    assert!(tracker.observe(&full, at(22)).is_empty());

    let events: Vec<&AlertEvent> = tracker.recent().map(|r| &r.event).collect();
    assert!(matches!(
        events[..],
        [
            AlertEvent::ClusterAvailable { .. },
            AlertEvent::ClusterUnavailable { .. }
        ]
    ));
}

async fn center(
    cx: &mut TestAppContext,
    history: Option<IncidentStore>,
) -> (tempfile::TempDir, Entity<AlertCenter>) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let model = t.model.clone();
    let center = cx.update(|cx| {
        cx.new(|cx| AlertCenter::with_history(model, Arc::new(FreedesktopSender), history, cx))
    });
    cx.run_until_parked();
    (dir, center)
}

#[gpui_kit::test]
async fn passes_run_one_at_a_time_and_one_asked_for_meanwhile_follows(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    let mut started = None;
    center.update(cx, |center, cx| {
        center.pass(cx);
        assert!(center.judge.is_none(), "the pass has it");
        assert!(center.running.is_some() && !center.pass_again);
        // Only this test takes the answer.
        let running = center.running.as_mut().unwrap();
        running.taking = gpui_kit::Task::ready(());
        started = Some(running.answer.clone());
        // Neither starts a second pass beside it.
        center.pass(cx);
        center.pass(cx);
        assert!(center.pass_again);
        let running = center.running.as_ref().map(|r| r.answer.clone());
        assert!(running.unwrap().same_channel(started.as_ref().unwrap()));
    });
    let answer = started.unwrap().recv().await.unwrap();
    center.update(cx, |center, cx| {
        center.answered(answer, cx);
        assert!(center.running.is_none() && center.judge.is_some());
        assert!(center.pass_again, "it waits for the gap");
        // Nor does one asked for now, whoever asks.
        center.pass(cx);
        assert!(center.running.is_none() && center.judge.is_some());
    });
    cx.executor().advance_clock(PASS_GAP / 2);
    center.read_with(cx, |center, _| assert!(center.pass_again && center.resting));
    // The gap over, the one pass that was asked for three times runs.
    cx.executor().advance_clock(PASS_GAP / 2);
    center.read_with(cx, |center, _| assert!(!center.pass_again));
    cx.executor().advance_clock(PASS_GAP);
    center.read_with(cx, |center, _| {
        assert!(center.running.is_none() && center.judge.is_some());
        assert!(!center.resting && !center.pass_again);
    });
    // With nothing under way, one starts at once.
    center.update(cx, |center, cx| {
        center.pass(cx);
        assert!(center.running.is_some());
    });
}

#[gpui_kit::test]
async fn failing_checks_are_shown_and_tried_again_until_one_works(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::super::install_with(&t.model, Arc::new(FreedesktopSender), cx);
        cx.global::<super::super::Alerts>().0.clone()
    });
    cx.run_until_parked();
    cx.executor().advance_clock(PASS_GAP);
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    assert!(t.find(cx, "alerts-failing").is_none());

    // The pass really panics on a background thread of the executor.
    center.update(cx, |center, cx| {
        center.judge.as_mut().expect("no pass is running").panics = true;
        center.tracker.checked.insert("kind-alpha".into());
        center.pass(cx);
    });
    cx.run_until_parked();
    let since = center.read_with(cx, |center, _| {
        assert!(center.judge.is_some() && center.running.is_none());
        assert!(center.tracker.checked.is_empty(), "nothing was checked");
        assert!(center.pass_again, "what it was for is still to be judged");
        center.failing_since.expect("failing")
    });
    assert!(t.find(cx, "alerts-failing").is_some());
    let label = t.label(cx, "alerts-menu").unwrap();
    assert_eq!(label, "Alerts: checks failing");

    // Nothing starts sooner, and the next failure keeps the time of the first.
    cx.executor().advance_clock(PASS_EVERY - PASS_GAP);
    center.update(cx, |center, cx| {
        center.pass(cx);
        assert!(center.resting && center.running.is_none());
    });
    cx.executor().advance_clock(PASS_GAP);
    center.update(cx, |center, _| {
        assert_eq!(center.failing_since, Some(since));
        assert!(center.resting && center.pass_again);
        center.judge.as_mut().expect("no pass is running").panics = false;
    });

    cx.executor().advance_clock(PASS_EVERY);
    center.read_with(cx, |center, _| assert_eq!(center.failing_since, None));
    assert!(t.find(cx, "alerts-failing").is_none());
    assert_ne!(t.label(cx, "alerts-menu").unwrap(), label);
}

/// Puts a pass under way that found a problem on the first cluster, and returns how to answer it.
fn under_way(center: &mut AlertCenter, cx: &gpui_kit::App) -> impl FnOnce() + use<> {
    let (view, _) = center.view(cx);
    let cluster = Arc::clone(&view.clusters[0].cluster);
    let problem = bad_node(&cluster, "n1");
    let event = AlertEvent::Raised(flint_core::alerts::Alert {
        cluster: Arc::clone(&cluster),
        key: key(&problem),
        affected: 1,
        summary: problem.summary(),
    });
    let judged = Judged {
        view,
        now: Timestamp::now(),
        found: Found {
            events: vec![(cluster, event)],
            ..Found::default()
        },
    };
    let judge = center.judge.take().expect("no pass is running");
    let (done, answer) = async_channel::bounded(1);
    center.running = Some(Running {
        answer,
        taking: gpui_kit::Task::ready(()),
    });
    move || {
        assert!(done.try_send((judge, Some(judged))).is_ok());
    }
}

#[gpui_kit::test]
async fn quitting_records_what_the_pass_under_way_finds(cx: &mut TestAppContext) {
    let delivery = quit_with_a_pass_under_way(cx, true).await;
    assert_eq!(delivery, IncidentDelivery::Unanswered);
}

#[gpui_kit::test]
async fn quitting_records_what_the_pass_under_way_finds_with_alerts_off(cx: &mut TestAppContext) {
    let delivery = quit_with_a_pass_under_way(cx, false).await;
    assert_eq!(delivery, IncidentDelivery::Off);
}

/// Quits while a pass that found a problem is under way, with alerts on or off. Returns what is
/// saved of the problem's delivery.
async fn quit_with_a_pass_under_way(cx: &mut TestAppContext, alerts: bool) -> IncidentDelivery {
    let history = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(history.path());
    let (_dir, center) = center(cx, Some(store)).await;
    let (answer, saving) = center.update(cx, |center, cx| {
        let context = center.model.read(cx).clusters[0].info.name.clone();
        center.summary_alert_for_test(&context, cx);
        // A connection on its way counts as followed, and needs no server to answer.
        center.model.update(cx, |model, _| {
            model.clusters[0].state = ConnectionState::Connecting;
            Arc::make_mut(&mut model.settings).desktop_notifications = Some(alerts);
        });
        center.enabled = alerts;
        let answer = under_way(center, cx);
        (answer, center.save_on_quit(cx))
    });
    cx.run_until_parked();
    let saved = incident_history::load(history.path());
    assert_eq!(saved.len(), 1, "what was known is saved without waiting");

    answer();
    saving.await;
    let saved = incident_history::load(history.path());
    assert_eq!(saved.len(), 2);
    let found = saved
        .iter()
        .find(|i| matches!(i.event, AlertEvent::Raised(_)));
    assert!(!found.unwrap().acknowledged);
    found.unwrap().delivery
}

#[test]
#[ignore = "prints how long a pass takes on the UI thread and off it"]
fn measure_a_pass_over_12500_problems_on_and_off_the_ui_thread() {
    use std::time::{Duration, Instant};
    const PASSES: u32 = 20;
    let prod = connected(PROD);
    let discovery = Arc::new(complete());
    let large = Arc::new(large_snapshot(PROD, at(1)));
    let mut inbox = super::AlertTracker::new("test".into());
    let mut judge = AlertJudge::new(AlertConfig::default());
    let calm = Arc::new(snapshot(PROD, Vec::new(), at(0)));
    let (mut on, mut off) = (Duration::ZERO, Duration::ZERO);
    for pass in 0..PASSES + 3 {
        if pass == 3 {
            (on, off) = (Duration::ZERO, Duration::ZERO);
        }
        let source = if pass == 0 { &calm } else { &large };
        let started = Instant::now();
        let held = super::Held::Feed {
            snapshot: Arc::clone(source),
            discovery: Some(Arc::clone(&discovery)),
        };
        let view = super::View {
            grace: AlertConfig::default().coverage_loss_after,
            clusters: vec![input(&prod, held.reading()).standing()],
        };
        let now = at(i64::from(pass));
        let unacknowledged = inbox.begin(&view, held.suppresses(), now);
        let later = view.clone();
        let input = PassInput {
            view,
            held: vec![held],
            unacknowledged,
            now,
        };
        on += started.elapsed();
        let started = Instant::now();
        let (next, judged) = input.judge(judge);
        judge = next;
        off += started.elapsed();
        let started = Instant::now();
        inbox.apply(judged.unwrap(), &later, &mut judge);
        on += started.elapsed();
    }
    eprintln!(
        "a pass: {:?} on the UI thread, {:?} off it",
        on / PASSES,
        off / PASSES
    );
    assert!(inbox.recent().count() > 0);
}
