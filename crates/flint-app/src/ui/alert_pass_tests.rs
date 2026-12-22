//! What happens on the UI thread while a pass runs, with each step run by hand: no test waits.

use std::sync::Arc;

use flint_core::alerts::{AlertEvent, AlertKey, HiddenChange};
use flint_core::discovery::ClusterDiscovery;
use flint_core::handle::{ClusterSummary, ConnectionState};
use flint_core::incident_history::{self, IncidentDelivery, IncidentStore};
use flint_core::problems::{Problem, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind};
use flint_core::settings::SETTINGS_FILE;
use flint_core::suppressions::{Scope, Suppression};
use flint_core::telemetry::{Availability, TelemetrySnapshot};
use flint_core::thresholds::{ThresholdMetric, ThresholdOverrides, Thresholds};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use jiff::{SignedDuration, Timestamp};

use super::super::tests::{
    AlertTracker, PROD, TrackerInput, at, bad_node, complete, connected, feed, feed_of, input,
    kept, large_snapshot, raised, short_outage, snapshot, tracker,
};
use super::super::{
    AlertCenter, AlertJudge, AlertOrigin, Delivery, MAX_DISCARDED, PASS_EVERY, PASS_GAP, Reading,
    kept_watching,
};
use super::{AlertConfig, Change, Found, Held, Judged, PassInput, Running, Seen};
use crate::notifications::{FreedesktopSender, Notification};
use crate::ui::support_tests::{WAIT, kubeconfig_yaml, open_workspace, open_workspace_with};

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

    /// The answer arrives with nothing changed. Returns what is sent, what a later pass over the
    /// same two nodes sends, and the tracker.
    fn arrive_as_is(self) -> (Vec<Notification>, Vec<Notification>, AlertTracker) {
        let Self {
            mut tracker,
            prod,
            discovery,
            both,
            judged,
            ..
        } = self;
        let usual = [input(&prod, feed_of(&both, &discovery))];
        let sent = tracker.finish(judged, &usual).expect("it holds");
        let later = tracker.observe(&usual, at(640));
        (sent, later, tracker)
    }

    /// The answer arrives with the cluster as `change` makes it, so it is dropped. Returns what the
    /// pass that follows at once sends, what one sends once the cluster is as usual again, and the
    /// tracker.
    fn arrive_after(
        self,
        change: impl FnOnce(&mut TrackerInput<'_>),
    ) -> (Vec<Notification>, Vec<Notification>, AlertTracker) {
        let Self {
            mut tracker,
            prod,
            discovery,
            both,
            first,
            judged,
        } = self;
        let usual = || input(&prod, feed_of(&both, &discovery));
        let mut now = usual();
        change(&mut now);
        let now = [now];
        assert!(tracker.finish(judged, &now).is_none(), "it is dropped");
        assert_eq!(tracker.recent().count(), 1, "nothing is entered");
        assert!(!tracker.find(&first.tag).unwrap().acknowledged);
        let sent = tracker.observe(&now, at(621));
        let later = tracker.observe(&[usual()], at(640));
        (sent, later, tracker)
    }
}

/// The outages the inbox holds that nobody closed, and how many it was ever told of.
fn outages(tracker: &AlertTracker) -> (Vec<flint_core::alerts::CoverageLoss>, usize) {
    let mut open = Vec::new();
    let mut told = 0;
    for recent in tracker.recent() {
        if let AlertEvent::ClusterUnavailable { reason, .. } = &recent.event {
            told += 1;
            open.extend(reason.filter(|_| recent.is_open_outage()));
        }
    }
    (open, told)
}

// covers UP-124: a context back halfway through the grace, which then needs a sign-in, is one outage
// from the first check it missed, told once for what keeps it going.
#[test]
fn a_context_back_within_the_grace_is_told_once() {
    use flint_core::alerts::CoverageLoss::SignIn;
    let prod = connected(PROD);
    let mut back = prod.clone();
    back.generation += 1;
    let mut tracker = tracker();
    let grace = tracker.grace.as_secs();
    tracker.observe(&[kept(&prod, Reading::Missing)], at(0));
    let mut sent = 0;
    for second in [grace / 2, grace, grace + 1, 2 * grace, 3 * grace] {
        let told = tracker.observe(&[kept(&back, Reading::SignIn)], at(second));
        sent += told.len();
        assert_eq!(sent, usize::from(second >= grace), "at {second}");
    }
    assert_eq!(outages(&tracker), (vec![SignIn], 1));
}

// covers UP-124: a context that came back while Flint was closed, and needs a sign-in now, is the
// same outage: its alert says so, and there is no second one.
#[test]
fn a_context_back_while_flint_was_closed_is_the_same_outage() {
    use flint_core::alerts::CoverageLoss::SignIn;
    let prod = connected(PROD);
    let mut before = tracker();
    let grace = before.grace.as_secs();
    for second in [0, grace] {
        before.observe(&[kept(&prod, Reading::Missing)], at(second));
    }
    let mut after = tracker();
    after.restore(before.incidents());
    for second in [2 * grace, 3 * grace, 4 * grace] {
        let sent = after.observe(&[kept(&prod, Reading::SignIn)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    assert_eq!(outages(&after), (vec![SignIn], 1));
}

/// How many entries the inbox lists raise a problem.
fn raises(tracker: &AlertTracker) -> usize {
    tracker
        .recent()
        .filter(|r| !r.never_told())
        .filter(|r| matches!(r.event, AlertEvent::Raised(_)))
        .count()
}

/// How many new problems the inbox tells of, on their own and in summaries.
fn told(tracker: &AlertTracker) -> u32 {
    tracker
        .recent()
        .filter(|r| !r.never_told())
        .map(|r| match &r.event {
            AlertEvent::Raised(_) => 1,
            AlertEvent::Summary(summary) => summary.new,
            AlertEvent::FleetSummary(fleet) => fleet.new,
            _ => 0,
        })
        .sum()
}

#[test]
fn a_late_answer_is_told_once_and_timed_by_the_start_of_its_pass() {
    let (sent, later, tracker) = Late::new().arrive_as_is();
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
    let (sent, _, tracker) = late.arrive_as_is();
    assert!(tracker.find(&tag).unwrap().acknowledged);
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);

    let mut late = Late::new();
    let tag = late.first.tag.clone();
    assert!(late.tracker.snooze(&tag, at(621), 4));
    let until = late.tracker.find(&tag).unwrap().snoozed_until;
    let (_, _, tracker) = late.arrive_as_is();
    assert_eq!(tracker.find(&tag).unwrap().snoozed_until, until);
    assert_eq!(tracker.unacknowledged_count(), 1, "only the new one");
}

#[test]
fn acknowledging_all_that_was_drawn_stands_around_a_late_answer() {
    // Drawn while the pass runs, clicked before its answer or after it.
    for clicked_first in [true, false] {
        let mut late = Late::new();
        let tag = late.first.tag.clone();
        let drawn = late.tracker.bulk_action_on_all();
        if clicked_first {
            late.tracker.acknowledge_all(&drawn);
        }
        let (sent, later, mut tracker) = late.arrive_as_is();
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
    let drawn = tracker.bulk_action_on_all();
    let nodes = vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")];
    let both = snapshot(PROD, nodes, at(620));
    let pass = [input(&prod, feed_of(&both, &discovery))];
    let judged = tracker.start(&pass, at(620));
    let sent = tracker.finish(judged, &pass).unwrap();
    tracker.acknowledge_all(&drawn);
    assert!(tracker.find(&first.tag).unwrap().acknowledged);
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);
}

#[test]
fn a_cluster_muted_while_a_pass_runs_is_recorded_once_and_not_sent() {
    let (sent, later, mut tracker) = Late::new().arrive_after(|now| {
        now.deliver = false;
        now.turned_off = 1;
    });
    assert!(sent.is_empty() && later.is_empty(), "{sent:?} {later:?}");
    assert_eq!(raises(&tracker), 2);
    let newest = tracker.recent().next().unwrap();
    assert_eq!(newest.delivery, Delivery::Off);
    assert_eq!(tracker.take_outbox().len(), 1, "only n1 for the webhooks");
}

#[test]
fn a_cluster_unmuted_while_a_pass_runs_is_told_of_its_new_problem_once() {
    let late = Late::with(|input| input.deliver = false);
    let (sent, later, tracker) = late.arrive_after(|_| {});
    assert_eq!(sent.len(), 1);
    assert!(later.is_empty(), "{later:?}");
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn an_answer_for_a_cluster_no_longer_watched_waits_for_the_next_pass() {
    // Paused and disconnected clusters both read as not watched.
    let (sent, later, tracker) = Late::new().arrive_after(|now| {
        now.left = true;
        now.reading = Reading::NotWatched;
    });
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(later.len(), 1, "back at once: still there, so told now");
    assert_eq!(raises(&tracker), 2);
}

#[test]
fn an_answer_for_a_removed_or_replaced_cluster_does_nothing() {
    let late = Late::new();
    let Late {
        mut tracker,
        judged,
        ..
    } = late;
    assert!(tracker.finish(judged, &[]).is_none());
    tracker.observe(&[], at(640));
    assert!(tracker.checked.is_empty());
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
    assert!(tracker.finish(judged, &other).is_none());
    // What it shows first is its baseline, as for any other cluster.
    assert!(tracker.observe(&other, at(640)).is_empty());
    assert_eq!(tracker.recent().count(), 1);
}

/// [`input`] of a cluster that was paused or disconnected.
fn left(cluster: &ClusterSummary) -> TrackerInput<'static> {
    TrackerInput {
        left: true,
        ..input(cluster, Reading::NotWatched)
    }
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
    // The feed still shows it when the pass that follows reads it.
    let now = [with_rule(feed_of(&both, &discovery))];
    assert!(tracker.finish(judged, &now).is_none());
    assert!(tracker.observe(&now, at(621)).is_empty());
    assert_eq!(raises(&tracker), 1);

    // The feed follows the rule, then the rule goes.
    let mut hidden = snapshot(PROD, vec![bad_node(PROD, "n1")], at(640));
    hidden.hidden = [n2.clone()].into();
    let pass = [with_rule(feed_of(&hidden, &discovery))];
    assert!(tracker.observe(&pass, at(640)).is_empty());
    assert_eq!(raises(&tracker), 1);
    let pass = [input(&prod, feed_of(&both, &discovery))];
    assert_eq!(tracker.observe(&pass, at(660)).len(), 1);
    assert_eq!(raises(&tracker), 2);
}

/// Two problems of one alert, both hidden while the feed still shows one of them.
#[test]
fn a_group_hidden_in_two_ways_at_once_is_not_told_again() {
    let prod = connected(PROD);
    let discovery = complete();
    let pods = ["web-1", "web-2"].map(|pod| {
        let mut problem = bad_node(PROD, pod);
        problem.id.kind = ProblemKind::CrashLoop;
        problem.id.subject = ProblemSubject::Container {
            namespace: "shop".into(),
            pod: pod.into(),
            pod_uid: None,
            container: "app".into(),
        };
        problem.owner = Some(ProblemOwner::workload(WorkloadKind::Deployment, "web"));
        problem
    });
    let rule = |pod: &Problem| Suppression {
        kind: pod.kind(),
        scope: Scope::Object(pod.id.subject.clone()),
        ..rule(&bad_node(PROD, "any"))
    };
    let mut tracker = tracker();
    feed(&mut tracker, &prod, Vec::new(), at(0));
    assert_eq!(feed(&mut tracker, &prod, pods.to_vec(), at(600)).len(), 1);
    let mut lagging = snapshot(PROD, vec![pods[0].clone()], at(620));
    lagging.hidden = [pods[1].clone()].into();
    let with_rules = [TrackerInput {
        rules: pods.iter().map(rule).collect(),
        ..input(&prod, feed_of(&lagging, &discovery))
    }];
    assert!(tracker.observe(&with_rules, at(620)).is_empty());
    assert_eq!(tracker.unacknowledged_count(), 0);
    let hidden = pods.to_vec();
    for pod in &pods {
        let others: Vec<_> = pods
            .iter()
            .filter(|other| *other != pod)
            .map(rule)
            .collect();
        tracker.end(&rule(pod), &others, Some(&hidden), at(650));
    }
    assert!(feed(&mut tracker, &prod, hidden, at(700)).is_empty());
    assert_eq!((raises(&tracker), tracker.unacknowledged_count()), (1, 1));
}

#[test]
fn a_rule_gone_while_a_pass_runs_closes_no_alert() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let n1 = bad_node(PROD, "n1");
    let mut hidden = snapshot(PROD, vec![], at(620));
    hidden.hidden = [n1.clone()].into();
    let with_rule = || TrackerInput {
        rules: vec![rule(&n1)],
        ..input(&prod, feed_of(&hidden, &discovery))
    };
    let judged = tracker.start(&[with_rule()], at(620));
    tracker.finish(judged, &[input(&prod, feed_of(&hidden, &discovery))]);
    assert!(!tracker.find(&first.tag).unwrap().suppressed);
    tracker.observe(&[with_rule()], at(640));
    assert!(tracker.find(&first.tag).unwrap().suppressed);
}

#[test]
fn a_rule_that_expires_while_a_pass_runs_leaves_one_incident_open() {
    let prod = connected(PROD);
    let discovery = complete();
    let n1 = bad_node(PROD, "n1");
    let mut hidden = snapshot(PROD, vec![], at(620));
    hidden.hidden = [n1.clone()].into();
    let shown = snapshot(PROD, vec![n1.clone()], at(621));
    let start = || {
        let mut tracker = tracker();
        raised(&mut tracker, &prod, "n1");
        let with_rule = TrackerInput {
            rules: vec![rule(&n1)],
            ..input(&prod, feed_of(&hidden, &discovery))
        };
        let judged = tracker.start(&[with_rule], at(620));
        (tracker, judged)
    };
    let usual = [input(&prod, feed_of(&shown, &discovery))];
    // The feed shows the problem again: it is the incident already open.
    let (mut tracker, judged) = start();
    assert!(tracker.finish(judged, &usual).is_none());
    assert!(tracker.observe(&usual, at(621)).is_empty());
    assert_eq!((raises(&tracker), tracker.unacknowledged_count()), (1, 1));

    // The feed still hides it for a pass: it is the same incident all the same.
    let lagging = [input(&prod, feed_of(&hidden, &discovery))];
    let (mut tracker, judged) = start();
    assert!(tracker.finish(judged, &lagging).is_none());
    assert!(tracker.observe(&lagging, at(621)).is_empty());
    assert!(tracker.observe(&usual, at(622)).is_empty());
    assert_eq!((raises(&tracker), tracker.unacknowledged_count()), (1, 1));
}

#[test]
fn a_rule_for_another_object_does_not_restart_a_cooldown_that_ends() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "a");
    let calm = snapshot(PROD, Vec::new(), at(620));
    assert!(
        tracker
            .observe(&[input(&prod, feed_of(&calm, &discovery))], at(620))
            .is_empty()
    );
    let judged = tracker.start(&[input(&prod, feed_of(&calm, &discovery))], at(1220));
    let b = bad_node(PROD, "b");
    let with_rule = |snapshot| TrackerInput {
        rules: vec![rule(&b)],
        ..input(&prod, feed_of(snapshot, &discovery))
    };
    assert!(tracker.finish(judged, &[with_rule(&calm)]).is_none());
    assert_eq!(tracker.observe(&[with_rule(&calm)], at(1221)).len(), 1);
    let newest = tracker.recent().next().unwrap();
    assert!(matches!(newest.event, AlertEvent::Resolved(_)));
    let again = snapshot(PROD, vec![bad_node(PROD, "a")], at(1240));
    assert_eq!(tracker.observe(&[with_rule(&again)], at(1240)).len(), 1);
}

/// `count` bad nodes of `cluster`, from the `first` on.
fn nodes(cluster: &str, first: usize, count: usize) -> Vec<Problem> {
    (first..first + count)
        .map(|n| bad_node(cluster, &format!("n{n}")))
        .collect()
}

/// Eight clusters, each with a feed.
struct Fleet {
    clusters: Vec<ClusterSummary>,
    discovery: ClusterDiscovery,
    calm: Vec<TelemetrySnapshot>,
    /// Eight bad nodes each: more than one cluster, and all of them, may send one by one.
    bad: Vec<TelemetrySnapshot>,
}

impl Fleet {
    fn new() -> Self {
        let clusters: Vec<ClusterSummary> = (0..8).map(|n| connected(&format!("c{n}"))).collect();
        let snapshots = |count, now| {
            clusters
                .iter()
                .map(|c| snapshot(&c.info.name, nodes(&c.info.name, 0, count), now))
                .collect()
        };
        Self {
            calm: snapshots(0, at(0)),
            bad: snapshots(8, at(600)),
            discovery: complete(),
            clusters,
        }
    }

    fn inputs<'a>(&'a self, snapshots: &'a [TelemetrySnapshot]) -> Vec<TrackerInput<'a>> {
        self.clusters
            .iter()
            .zip(snapshots)
            .map(|(cluster, snapshot)| input(cluster, feed_of(snapshot, &self.discovery)))
            .collect()
    }

    /// A tracker that saw every cluster calm, with a pass over all the bad nodes on its way.
    fn start(&self) -> (AlertTracker, Judged) {
        let mut tracker = tracker();
        tracker.observe(&self.inputs(&self.calm), at(0));
        let judged = tracker.start(&self.inputs(&self.bad), at(600));
        (tracker, judged)
    }
}

fn bodies(sent: &[Notification]) -> Vec<String> {
    let mut bodies: Vec<String> = sent
        .iter()
        .map(|n| format!("{}: {}", n.title, n.body))
        .collect();
    bodies.sort();
    bodies
}

fn fleet_message(tracker: &AlertTracker) -> Option<u32> {
    tracker.recent().find_map(|r| match &r.event {
        AlertEvent::FleetSummary(fleet) => Some(fleet.clusters),
        _ => None,
    })
}

#[test]
fn a_problem_suppressed_while_a_pass_runs_is_in_no_summary() {
    // One cluster, whose own summary tells what is over its limit.
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    feed(&mut tracker, &prod, Vec::new(), at(0));
    let bad = snapshot(PROD, nodes(PROD, 0, 7), at(600));
    let judged = tracker.start(&[input(&prod, feed_of(&bad, &discovery))], at(600));
    let now = [TrackerInput {
        rules: vec![rule(&bad_node(PROD, "n6"))],
        ..input(&prod, feed_of(&bad, &discovery))
    }];
    assert!(tracker.finish(judged, &now).is_none());
    for second in [601, 620, 1300, 2000] {
        tracker.observe(&now, at(second));
        assert_eq!(told(&tracker), 6, "{second}");
    }

    // The message about several clusters, with one in each suppressed.
    let fleet = Fleet::new();
    let (mut tracker, judged) = fleet.start();
    let mut now = fleet.inputs(&fleet.bad);
    for input in &mut now {
        let mut rule = rule(&bad_node(&input.cluster, "n7"));
        rule.cluster = input.cluster.to_string();
        rule.server = input.origin.pin.server.clone().unwrap();
        input.rules = vec![rule];
    }
    assert!(tracker.finish(judged, &now).is_none());
    tracker.observe(&now, at(601));
    assert!(fleet_message(&tracker).is_some());
    for second in [620, 1300, 2000] {
        tracker.observe(&now, at(second));
        assert_eq!(told(&tracker), 7 * 8, "{second}");
    }
}

#[test]
fn counts_from_before_a_mute_are_never_sent() {
    let prod = connected(PROD);
    let discovery = complete();
    let seven = snapshot(PROD, nodes(PROD, 0, 7), at(600));
    let ten = snapshot(PROD, nodes(PROD, 0, 10), at(610));
    let pass = |snapshot, turned_off| TrackerInput {
        turned_off,
        ..input(&prod, feed_of(snapshot, &discovery))
    };
    // The window's one summary is sent, so three more wait for the next window.
    let waiting = || {
        let mut tracker = tracker();
        feed(&mut tracker, &prod, Vec::new(), at(0));
        tracker.observe(&[pass(&seven, 0)], at(600));
        assert_eq!(told(&tracker), 7);
        tracker.observe(&[pass(&ten, 0)], at(610));
        assert_eq!(told(&tracker), 7);
        tracker
    };
    let mut tracker = waiting();
    tracker.observe(&[pass(&ten, 0)], at(1300));
    assert_eq!(told(&tracker), 10, "without a mute they are sent");

    // Off and on again between two passes.
    let mut tracker = waiting();
    assert!(tracker.observe(&[pass(&ten, 1)], at(1300)).is_empty());
    assert!(tracker.observe(&[pass(&ten, 1)], at(2000)).is_empty());
    assert_eq!(told(&tracker), 7);

    // Off and on again while the pass that would send them runs.
    let mut tracker = waiting();
    let judged = tracker.start(&[pass(&ten, 0)], at(1300));
    assert!(tracker.finish(judged, &[pass(&ten, 1)]).is_none());
    assert!(tracker.observe(&[pass(&ten, 1)], at(1301)).is_empty());
    assert!(tracker.observe(&[pass(&ten, 1)], at(2000)).is_empty());
    assert_eq!(told(&tracker), 7);

    // While it stays off, on and off again in between loses nothing of the record.
    let off = |snapshot, turned_off| TrackerInput {
        deliver: false,
        ..pass(snapshot, turned_off)
    };
    let mut recorded = AlertTracker::with_config("test".into(), AlertConfig::default());
    let calm = snapshot(PROD, Vec::new(), at(0));
    for (seen, turned_off, second) in [(&calm, 0, 0), (&seven, 0, 600), (&ten, 0, 610)] {
        recorded.observe(&[off(seen, turned_off)], at(second));
    }
    assert!(recorded.observe(&[off(&ten, 1)], at(1300)).is_empty());
    assert_eq!(told(&recorded), 10);

    // What was open stays open, and a new problem is told.
    let eleven = snapshot(PROD, nodes(PROD, 0, 11), at(2010));
    assert_eq!(tracker.observe(&[pass(&eleven, 1)], at(2010)).len(), 1);
}

#[test]
fn a_cluster_left_while_a_pass_runs_uses_up_nothing_of_the_others() {
    let fleet = Fleet::new();
    for left in 0..fleet.clusters.len() {
        let change = || {
            let mut inputs = fleet.inputs(&fleet.bad);
            inputs[left].left = true;
            inputs[left].reading = Reading::NotWatched;
            inputs
        };
        // As if it had been left before the pass.
        let mut usual = tracker();
        usual.observe(&fleet.inputs(&fleet.calm), at(0));
        let expected = usual.observe(&change(), at(601));
        assert_eq!(fleet_message(&usual), Some(6));

        let (mut tracker, judged) = fleet.start();
        assert!(tracker.finish(judged, &change()).is_none());
        let sent = tracker.observe(&change(), at(601));
        assert_eq!(bodies(&sent), bodies(&expected));
        for second in [620, 1300, 2000] {
            assert!(tracker.observe(&change(), at(second)).is_empty());
        }
    }
}

#[test]
fn a_message_about_several_clusters_dropped_once_is_told_once_later() {
    let fleet = Fleet::new();
    let (mut usual, judged) = fleet.start();
    let expected = usual.finish(judged, &fleet.inputs(&fleet.bad)).unwrap();
    assert!(fleet_message(&usual).is_some());

    let (mut tracker, judged) = fleet.start();
    assert!(tracker.finish(judged, &[]).is_none());
    let sent = tracker.observe(&fleet.inputs(&fleet.bad), at(601));
    assert_eq!(bodies(&sent), bodies(&expected));
    for second in [620, 1300, 2000] {
        let again = tracker.observe(&fleet.inputs(&fleet.bad), at(second));
        assert!(again.is_empty(), "{again:?}");
    }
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
    let paused = [left(&prod)];
    assert!(tracker.finish(judged, &paused).is_none());
    assert!(tracker.observe(&paused, at(1221)).is_empty());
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
    denied.unchecked = super::super::ALL_KINDS.to_vec();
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
    let sent = tracker.finish(judged, &[kept(&prod, Reading::Lost)]);
    assert_eq!(sent.unwrap().len(), 1);

    let (mut tracker, judged) = start();
    tracker.grace = SignedDuration::from_secs(60);
    let lost = [kept(&prod, Reading::Lost)];
    assert!(tracker.finish(judged, &lost).is_none());
    assert!(tracker.observe(&lost, at(59)).is_empty());
    assert_eq!(tracker.observe(&lost, at(60)).len(), 1, "from the start");

    let (mut tracker, judged) = start();
    let off = [left(&prod)];
    assert!(tracker.finish(judged, &off).is_none());
    assert!(tracker.observe(&off, at(20)).is_empty());
    assert_eq!(tracker.recent().count(), 0);
}

#[test]
fn an_outage_and_a_recovery_dropped_once_are_each_told_once_later() {
    let prod = connected(PROD);
    let discovery = complete();
    let calm = snapshot(PROD, Vec::new(), at(0));
    let full = [kept(&prod, feed_of(&calm, &discovery))];
    let lost = [kept(&prod, Reading::Lost)];
    let left = [left(&prod)];
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    assert!(tracker.observe(&full, at(0)).is_empty());
    assert!(tracker.observe(&lost, at(1)).is_empty());

    let judged = tracker.start(&lost, at(10));
    assert!(tracker.finish(judged, &left).is_none());
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.observe(&lost, at(11)).len(), 1);
    assert!(tracker.observe(&lost, at(12)).is_empty());

    let judged = tracker.start(&full, at(20));
    assert!(tracker.finish(judged, &left).is_none());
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
    assert!(tracker.finish(judged, &usual).unwrap().is_empty());
    assert!(tracker.observe(&usual, at(129)).is_empty());
    assert_eq!(tracker.observe(&usual, at(130)).len(), 1);
}

#[test]
fn a_problem_found_as_thresholds_change_is_told_once_if_the_feed_still_shows_it() {
    let metric = ThresholdMetric::ALL[0];
    let mut overrides = ThresholdOverrides::default();
    let value = metric.default_value() + 1;
    overrides.set(metric, Some(value)).unwrap();
    let changed = Thresholds::default().merged(&overrides);
    assert_ne!(changed, Thresholds::default());
    // A snapshot does not say which thresholds it was judged under, so this is as far as it goes.
    let (sent, later, tracker) = Late::new().arrive_after(|now| now.thresholds = changed);
    assert_eq!(sent.len(), 1);
    assert!(later.is_empty(), "{later:?}");
    assert_eq!(raises(&tracker), 2);

    // Gone from the feed by the next pass, it is not told for having been read before.
    let Late {
        mut tracker,
        prod,
        discovery,
        judged,
        ..
    } = Late::new();
    let one = snapshot(PROD, vec![bad_node(PROD, "n1")], at(621));
    let now = [TrackerInput {
        thresholds: changed,
        ..input(&prod, feed_of(&one, &discovery))
    }];
    assert!(tracker.finish(judged, &now).is_none());
    assert!(tracker.observe(&now, at(621)).is_empty());
    assert_eq!(raises(&tracker), 1);
}

/// Two clusters, with a pass whose answer is dropped because the second, `other`, is muted.
struct Dropped {
    prod: ClusterSummary,
    other: ClusterSummary,
    discovery: ClusterDiscovery,
    calm: TelemetrySnapshot,
}

impl Dropped {
    fn new() -> Self {
        Self {
            prod: connected(PROD),
            other: connected("other"),
            discovery: complete(),
            calm: snapshot("other", Vec::new(), at(0)),
        }
    }

    /// A pass that reads `then` of the first cluster at `second` and is dropped.
    fn drop_one(&self, tracker: &mut AlertTracker, then: Reading<'_>, second: i64) {
        let calm = feed_of(&self.calm, &self.discovery);
        let before = [input(&self.prod, then), input(&self.other, calm)];
        let judged = tracker.start(&before, at(second));
        let after = self.after(input(&self.prod, then));
        assert!(tracker.finish(judged, &after).is_none());
    }

    /// Both clusters once the second is muted, with `first` as the first.
    fn after<'a>(&'a self, first: TrackerInput<'a>) -> [TrackerInput<'a>; 2] {
        let calm = feed_of(&self.calm, &self.discovery);
        let mut other = input(&self.other, calm);
        (other.deliver, other.turned_off) = (false, 1);
        [first, other]
    }
}

#[test]
fn a_first_healthy_check_read_by_a_dropped_pass_is_still_the_baseline() {
    let two = Dropped::new();
    let mut tracker = tracker();
    let calm = snapshot(PROD, Vec::new(), at(0));
    two.drop_one(&mut tracker, feed_of(&calm, &two.discovery), 0);
    let bad = snapshot(PROD, vec![bad_node(PROD, "n1")], at(1));
    let now = two.after(input(&two.prod, feed_of(&bad, &two.discovery)));
    assert_eq!(tracker.observe(&now, at(1)).len(), 1);
    assert!(tracker.observe(&now, at(2)).is_empty(), "once");
    assert_eq!(tracker.recent().next().unwrap().at, at(1));
}

#[test]
fn a_moment_without_data_read_by_a_dropped_pass_restarts_a_cooldown() {
    let two = Dropped::new();
    let mut denied = snapshot(PROD, Vec::new(), at(900));
    denied.unchecked = super::super::ALL_KINDS.to_vec();
    let calm = snapshot(PROD, Vec::new(), at(620));
    for gap in [Reading::Lost, feed_of(&denied, &two.discovery)] {
        let mut tracker = tracker();
        raised(&mut tracker, &two.prod, "n1");
        let healthy = two.after(input(&two.prod, feed_of(&calm, &two.discovery)));
        assert!(tracker.observe(&healthy, at(620)).is_empty());
        two.drop_one(&mut tracker, gap, 900);
        assert!(tracker.observe(&healthy, at(901)).is_empty());
        assert!(tracker.observe(&healthy, at(1500)).is_empty(), "too early");
        assert_eq!(tracker.observe(&healthy, at(1501)).len(), 1);
    }
}

#[test]
fn every_reading_of_passes_dropped_in_a_row_counts() {
    let two = Dropped::new();
    let mut tracker = tracker();
    let calm = snapshot(PROD, Vec::new(), at(0));
    let bad = snapshot(PROD, vec![bad_node(PROD, "n1")], at(1));
    // Healthy, then bad, then gone for a moment, with no pass taken before the last.
    two.drop_one(&mut tracker, feed_of(&calm, &two.discovery), 0);
    for (then, second) in [(feed_of(&bad, &two.discovery), 1), (Reading::Lost, 2)] {
        let judged = tracker.start(&two.after(input(&two.prod, then)), at(second));
        tracker.grace += SignedDuration::from_secs(1);
        let now = two.after(input(&two.prod, then));
        assert!(tracker.finish(judged, &now).is_none());
    }
    assert_eq!(tracker.earlier.len(), 3);
    let now = two.after(input(&two.prod, feed_of(&calm, &two.discovery)));
    assert_eq!(tracker.observe(&now, at(3)).len(), 1);
    assert_eq!(
        tracker.recent().next().unwrap().at,
        at(1),
        "when it was read"
    );
    assert!(tracker.earlier.is_empty());
    assert!(tracker.observe(&now, at(602)).is_empty());
    assert_eq!(tracker.observe(&now, at(603)).len(), 1, "it resolves");
}

#[test]
fn what_a_dropped_pass_read_sends_nothing_that_is_forbidden_by_now() {
    let two = Dropped::new();
    let calm = snapshot(PROD, Vec::new(), at(600));
    let bad = snapshot(PROD, vec![bad_node(PROD, "n1")], at(600));
    // `n1` is only in what the dropped pass read. Returns how often it is listed.
    let listed = |change: &dyn Fn(&mut TrackerInput<'_>)| {
        let mut tracker = tracker();
        feed(&mut tracker, &two.prod, Vec::new(), at(0));
        two.drop_one(&mut tracker, feed_of(&bad, &two.discovery), 600);
        let mut now = input(&two.prod, feed_of(&calm, &two.discovery));
        change(&mut now);
        let allowed = now.deliver;
        let now = two.after(now);
        let sent = tracker.observe(&now, at(601));
        assert_eq!(sent.len(), if allowed { raises(&tracker) } else { 0 });
        assert_eq!(tracker.take_outbox().len(), sent.len());
        assert!(tracker.observe(&now, at(602)).is_empty());
        raises(&tracker)
    };
    assert_eq!(listed(&|_| {}), 1, "told, as it was there");
    let muted = |now: &mut TrackerInput<'_>| (now.deliver, now.turned_off) = (false, 1);
    assert_eq!(listed(&muted), 1, "recorded and not sent");
    let suppressed = |now: &mut TrackerInput<'_>| now.rules = vec![rule(&bad_node(PROD, "n1"))];
    assert_eq!(listed(&suppressed), 0);
    let left = |now: &mut TrackerInput<'_>| {
        now.left = true;
        now.reading = Reading::NotWatched;
    };
    assert_eq!(listed(&left), 0);
    let replaced = |now: &mut TrackerInput<'_>| now.origin.generation += 1;
    assert_eq!(listed(&replaced), 0);
}

#[test]
fn what_a_rule_hid_that_went_meanwhile_is_neither_closed_nor_recovering() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let n1 = bad_node(PROD, "n1");
    let mut hidden = snapshot(PROD, Vec::new(), at(620));
    hidden.hidden = [n1.clone()].into();
    let with_rule = TrackerInput {
        rules: vec![rule(&n1)],
        ..input(&prod, feed_of(&hidden, &discovery))
    };
    let judged = tracker.start(&[with_rule], at(620));
    let calm = snapshot(PROD, Vec::new(), at(621));
    let now = [input(&prod, feed_of(&calm, &discovery))];
    assert!(tracker.finish(judged, &now).is_none());
    assert!(tracker.observe(&now, at(621)).is_empty());
    assert!(!tracker.find(&first.tag).unwrap().acknowledged);
    assert!(tracker.observe(&now, at(1220)).is_empty(), "from 621 on");
    assert_eq!(tracker.observe(&now, at(1221)).len(), 1);
}

#[test]
fn an_outage_does_not_run_from_before_keep_watching_was_turned_on() {
    let prod = connected(PROD);
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    let judged = tracker.start(&[input(&prod, Reading::Lost)], at(0));
    let now = [kept(&prod, Reading::Lost)];
    assert!(tracker.finish(judged, &now).is_none());
    assert!(tracker.observe(&now, at(5)).is_empty());
    assert_eq!(tracker.observe(&now, at(6)).len(), 1);
}

#[test]
fn a_feed_that_restarts_while_a_pass_runs_drops_nothing() {
    let Late {
        mut tracker,
        prod,
        judged,
        ..
    } = Late::new();
    let now = [input(&prod, Reading::NotWatched)];
    assert_eq!(tracker.finish(judged, &now).expect("it holds").len(), 1);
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
    let held = Held::Feed {
        snapshot: Arc::clone(&both),
        discovery: Some(Arc::new(complete())),
    };
    let view = tracker.view(&usual);
    let mut judge = AlertJudge::clone(&tracker.judge);
    judge.panics = true;
    let failing = PassInput::new(&mut tracker, Vec::new(), view, vec![held], at(620));
    assert!(failing.judge(&judge).is_none());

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
    // Past the rest after its first pass.
    cx.executor().advance_clock(PASS_GAP);
    (dir, center)
}

/// Takes the pass under way out of the center's hands, so only the test answers it.
fn hold(center: &mut AlertCenter) -> async_channel::Receiver<Option<Judged>> {
    let running = center.running.as_mut().expect("a pass is under way");
    running.taking = gpui_kit::Task::ready(());
    running.answer.clone()
}

#[gpui_kit::test]
async fn passes_run_one_at_a_time_and_one_asked_for_meanwhile_follows(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    let answer = center.update(cx, |center, cx| {
        center.pass(cx);
        assert!(!center.pass_again);
        let answer = hold(center);
        // Neither starts a second pass beside it.
        center.pass(cx);
        center.pass(cx);
        assert!(center.pass_again);
        let running = center.running.as_ref().map(|r| r.answer.clone());
        assert!(running.unwrap().same_channel(&answer));
        answer
    });
    let judged = answer.recv().await.unwrap();
    center.update(cx, |center, cx| {
        center.answered(judged, cx);
        assert!(center.running.is_none() && center.pass_again, "it waits");
        // So does one asked for now, whoever asks.
        center.pass(cx);
        assert!(center.running.is_none());
    });
    cx.executor().advance_clock(PASS_GAP / 2);
    center.read_with(cx, |center, _| {
        assert!(center.pass_again && center.resting);
    });
    // The gap over, the one pass that was asked for three times runs.
    cx.executor().advance_clock(PASS_GAP / 2);
    center.read_with(cx, |center, _| assert!(!center.pass_again));
    cx.executor().advance_clock(PASS_GAP);
    center.read_with(cx, |center, _| {
        assert!(center.running.is_none() && !center.resting && !center.pass_again);
    });
    // With nothing before it, one starts at once.
    center.update(cx, |center, cx| {
        center.pass(cx);
        assert!(center.running.is_some());
    });
}

#[gpui_kit::test]
async fn a_dropped_pass_is_repeated_and_never_starved(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    center.update(cx, |center, cx| center.pass(cx));
    for dropped in 1..=MAX_DISCARDED {
        let (answer, before) = center.update(cx, |center, _| {
            // Anything that decides a pass, changed while one runs.
            center.grace += SignedDuration::from_secs(1);
            (hold(center), Arc::clone(&center.judge))
        });
        let judged = answer.recv().await.unwrap();
        center.update(cx, |center, cx| {
            center.answered(judged, cx);
            // The pass that starts at once holds what the first one read.
            let kept = if dropped == 1 { 0 } else { dropped };
            assert_eq!(center.earlier.len(), kept);
            assert!(Arc::ptr_eq(&before, &center.judge), "its judge goes too");
            // The first time another starts at once, then after the gap.
            assert_eq!(center.running.is_some(), dropped == 1);
            assert_eq!(center.resting, dropped > 1);
        });
        if dropped == MAX_DISCARDED {
            break;
        }
        if dropped > 1 {
            // Only the timer's own step runs, so the pass it starts is still to be answered.
            center.update(cx, |center, cx| {
                center.resting = false;
                center.pass(cx);
                assert!(center.running.is_some());
            });
        }
    }
    // This one runs here, and nothing can change under it.
    center.update(cx, |center, cx| {
        let before = Arc::clone(&center.judge);
        center.resting = false;
        center.pass(cx);
        assert!(center.running.is_none());
        assert!(center.earlier.is_empty());
        assert!(!Arc::ptr_eq(&before, &center.judge));
    });
}

/// Drops passes until the next one runs on the UI thread.
async fn drop_as_many_as_allowed(center: &Entity<AlertCenter>, cx: &mut TestAppContext) {
    for _ in 0..MAX_DISCARDED {
        let answer = center.update(cx, |center, cx| {
            center.resting = false;
            if center.running.is_none() {
                center.pass(cx);
            }
            center.grace += SignedDuration::from_secs(1);
            hold(center)
        });
        let judged = answer.recv().await.unwrap();
        center.update(cx, |center, cx| center.answered(judged, cx));
    }
}

#[gpui_kit::test]
async fn after_a_failure_the_next_pass_is_off_the_ui_thread_again(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    drop_as_many_as_allowed(&center, cx).await;
    center.update(cx, |center, cx| {
        Arc::make_mut(&mut center.judge).panics = true;
        center.resting = false;
        center.pass(cx);
        assert!(center.running.is_none() && center.failing_since.is_some());
        center.resting = false;
        center.pass(cx);
        assert!(center.running.is_some(), "in the background");
    });
}

#[gpui_kit::test]
async fn a_pass_that_ends_without_an_answer_failed_unless_the_app_quits(cx: &mut TestAppContext) {
    for quits in [false, true] {
        let history = tempfile::tempdir().unwrap();
        let store = IncidentStore::new(history.path());
        let (_dir, center) = center(cx, Some(store)).await;
        let (done, answer) = async_channel::bounded(1);
        let saving = center.update(cx, |center, cx| {
            center.wait_for(answer, cx);
            quits.then(|| center.save_on_quit(cx))
        });
        cx.run_until_parked();
        center.read_with(cx, |center, _| assert_eq!(center.failing_since, None));
        drop(done);
        cx.run_until_parked();
        center.read_with(cx, |center, _| {
            assert_eq!(center.failing_since.is_some(), !quits);
            assert_eq!(center.pass_again, !quits, "it is tried again");
            assert!(center.running.is_none());
        });
        if let Some(saving) = saving {
            saving.await;
        }
    }
}

#[gpui_kit::test]
async fn quitting_judges_what_dropped_passes_read(cx: &mut TestAppContext) {
    let history = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(history.path());
    let (_dir, center) = center(cx, Some(store)).await;
    let saving = center.update(cx, |center, cx| {
        center.model.update(cx, |model, _| {
            model.clusters[0].state = ConnectionState::Connecting;
        });
        let cluster = center.model.read(cx).clusters[0].info.name.clone();
        for (second, problems) in [(1, Vec::new()), (0, nodes(&cluster, 0, 1))] {
            let now = Timestamp::now() - SignedDuration::from_secs(second);
            let (view, mut held) = center.view(cx);
            held[0] = Held::Feed {
                snapshot: Arc::new(snapshot(&cluster, problems, now)),
                discovery: Some(Arc::new(complete())),
            };
            center.earlier.push(Seen { view, held, now });
        }
        center.pass_again = true;
        center.save_on_quit(cx)
    });
    saving.await;
    let saved = incident_history::load(history.path());
    assert_eq!(saved.len(), 1);
    assert!(matches!(saved[0].event, AlertEvent::Raised(_)));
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

    // The pass really panics on the background executor.
    center.update(cx, |center, cx| {
        Arc::make_mut(&mut center.judge).panics = true;
        center.tracker.checked.insert("kind-alpha".into());
        center.pass(cx);
    });
    cx.run_until_parked();
    let since = center.read_with(cx, |center, _| {
        assert!(center.running.is_none() && center.tracker.checked.is_empty());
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
        Arc::make_mut(&mut center.judge).panics = false;
    });

    cx.executor().advance_clock(PASS_EVERY);
    center.read_with(cx, |center, _| assert_eq!(center.failing_since, None));
    assert!(t.find(cx, "alerts-failing").is_none());
    assert_ne!(t.label(cx, "alerts-menu").unwrap(), label);
}

/// Puts a pass under way that found what `found` says of the first cluster, and returns how to
/// answer it.
fn under_way<F: FnOnce(Arc<str>) -> Found>(
    center: &mut AlertCenter,
    found: F,
    cx: &gpui_kit::App,
) -> impl FnOnce() + use<F> {
    let (view, held) = center.view(cx);
    let found = found(Arc::clone(&view.clusters[0].cluster));
    let judged = Judged {
        judge: Arc::clone(&center.judge),
        earlier: Vec::new(),
        seen: Seen {
            view,
            held,
            now: Timestamp::now(),
        },
        found,
    };
    let (done, answer) = async_channel::bounded(1);
    center.running = Some(Running {
        answer,
        taking: gpui_kit::Task::ready(()),
    });
    move || assert!(done.try_send(Some(judged)).is_ok())
}

fn a_problem(cluster: Arc<str>) -> Found {
    let problem = bad_node(&cluster, "n1");
    let event = AlertEvent::Raised(flint_core::alerts::Alert {
        cluster: Arc::clone(&cluster),
        key: key(&problem),
        affected: 1,
        summary: problem.summary(),
    });
    Found {
        changes: vec![(cluster, Change::Tell(event), Timestamp::now())],
        ..Found::default()
    }
}

/// A check that ran between the rule going and its marks being cleared would tell again what a
/// person just stopped hiding.
#[gpui_kit::test]
async fn no_check_starts_while_a_suppression_is_being_ended(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    let (saved, rule) = center.update(cx, |center, cx| {
        center.running = None;
        center.resting = false;
        let rule = Suppression {
            expires_at: Timestamp::now() + SignedDuration::from_hours(1),
            ..rule(&bad_node(PROD, "n1"))
        };
        let core = center.model.read(cx).core().clone();
        core.suppress_problem(rule.clone()).unwrap();
        let saved = center.end_suppression(rule.clone(), cx);
        center.pass(cx);
        assert!(center.running.is_none() && center.pass_again);
        center.start_pass(cx);
        assert!(center.running.is_none() && center.pass_again);
        (saved, rule)
    });
    assert!(saved.recv().await.unwrap());
    center.read_with(cx, |center, cx| {
        assert!(center.ending.is_empty());
        // It may be over by now, and the next one waits.
        let checked = center.running.is_some() || center.resting;
        assert!(checked && !center.pass_again, "the one asked for follows");
        let left = center.model.read(cx).core().problem_suppressions();
        assert!(!left.contains(&rule));
    });
}

/// `center` with one acknowledged alert about two pods of a Deployment, hidden by a rule for each of
/// `scopes`. Its feed is as fast as it can be: it always follows the rules in force. `followed`: a
/// check has read it since the start.
fn hidden_alert(
    center: &mut AlertCenter,
    scopes: impl Fn(&[Problem; 2]) -> Vec<Scope>,
    followed: bool,
    cx: &gpui_kit::App,
) -> Vec<Suppression> {
    let summary = center.model.read(cx).clusters[0].clone();
    let context = summary.info.name.clone();
    let core = center.model.read(cx).core().clone();
    let pods = ["web-1", "web-2"].map(|pod| {
        let mut problem = bad_node(&context, pod);
        problem.id.kind = ProblemKind::CrashLoop;
        problem.id.subject = ProblemSubject::Container {
            namespace: "shop".into(),
            pod: pod.into(),
            pod_uid: None,
            container: "app".into(),
        };
        problem.owner = Some(ProblemOwner::workload(WorkloadKind::Deployment, "web"));
        problem
    });
    let server = summary.info.server.clone().unwrap();
    let rules: Vec<Suppression> = scopes(&pods)
        .into_iter()
        .map(|scope| Suppression {
            cluster: context.clone(),
            server: server.clone(),
            kind: pods[0].kind(),
            scope,
            reason: "planned".into(),
            who: "operator".into(),
            expires_at: Timestamp::now() + SignedDuration::from_hours(1),
        })
        .collect();
    for rule in &rules {
        core.suppress_problem(rule.clone()).unwrap();
    }
    let key = AlertKey::of(pods[0].kind(), &pods[0].id.subject, pods[0].owner.as_ref());
    let cluster: Arc<str> = Arc::from(context.as_str());
    let now = Timestamp::now();
    if followed {
        let judge = Arc::make_mut(&mut center.judge);
        judge
            .engine_of(&cluster)
            .recall(&cluster, now, [(&key, true)]);
    }
    let event = AlertEvent::Raised(flint_core::alerts::Alert {
        cluster,
        key,
        affected: 2,
        summary: pods[0].summary(),
    });
    let origin = AlertOrigin::of(&summary);
    let tag = center
        .tracker
        .enter(event, &origin, &context, false, now)
        .tag;
    assert!(center.tracker.acknowledge(&tag));
    center.tracker.recent.back_mut().unwrap().suppressed = true;
    center.read_for_test = Some(Box::new(move || {
        let rules = core.problem_suppressions();
        let hidden = |p: &Problem| {
            rules
                .iter()
                .any(|r| r.matches(&server, p, Timestamp::now()))
        };
        let (hidden, shown): (Vec<_>, Vec<_>) = pods.iter().cloned().partition(hidden);
        let mut read = snapshot(&context, shown, Timestamp::now());
        read.hidden = hidden.into();
        read
    }));
    rules
}

fn pod_scopes(pods: &[Problem; 2]) -> Vec<Scope> {
    let of = |pod: &Problem| Scope::Object(pod.id.subject.clone());
    pods.iter().map(of).collect()
}

/// The feed follows a rule that goes before its marks are cleared. What it shows by then no longer
/// says what the rule hid.
#[gpui_kit::test]
async fn ending_one_of_two_rules_keeps_an_acknowledged_alert_acknowledged(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    let saved = center.update(cx, |center, cx| {
        let rules = hidden_alert(center, pod_scopes, true, cx);
        center.end_suppression(rules[0].clone(), cx)
    });
    assert!(saved.recv().await.unwrap());
    center.read_with(cx, |center, _| {
        let entry = center.tracker.recent().next().unwrap();
        assert!(entry.acknowledged && !entry.suppressed);
    });
}

/// Neither counts as still hiding what the other one hides.
#[gpui_kit::test]
async fn ending_two_rules_at_once_keeps_an_acknowledged_alert_acknowledged(
    cx: &mut TestAppContext,
) {
    let (_dir, center) = center(cx, None).await;
    let saved = center.update(cx, |center, cx| {
        let both = |_: &[Problem; 2]| {
            let owner = ProblemOwner::workload(WorkloadKind::Deployment, "web");
            let namespace = "shop".to_owned();
            vec![
                Scope::Namespace("shop".into()),
                Scope::Owner { namespace, owner },
            ]
        };
        let rules = hidden_alert(center, both, true, cx);
        let end = |rule| center.end_suppression(rule, cx);
        rules.into_iter().map(end).collect::<Vec<_>>()
    });
    for saved in saved {
        assert!(saved.recv().await.unwrap());
    }
    center.read_with(cx, |center, _| {
        let entry = center.tracker.recent().next().unwrap();
        assert!(entry.acknowledged && !entry.suppressed);
    });
}

/// After a restart the engine knows nothing of the alert until a check has read its cluster. Opened
/// before that, its recovery would never be told.
#[gpui_kit::test]
async fn an_alert_no_check_has_read_since_the_start_keeps_its_mark(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    let saved = center.update(cx, |center, cx| {
        let whole = |_: &[Problem; 2]| vec![Scope::Namespace("shop".into())];
        let rules = hidden_alert(center, whole, false, cx);
        // Only the end itself, without the check that follows it.
        center.resting = true;
        center.end_suppression(rules[0].clone(), cx)
    });
    assert!(saved.recv().await.unwrap());
    center.read_with(cx, |center, _| {
        assert!(center.tracker.recent().next().unwrap().suppressed);
    });
}

#[gpui_kit::test]
async fn a_card_does_not_name_a_problem_that_was_never_told(cx: &mut TestAppContext) {
    let (_dir, center) = center(cx, None).await;
    center.update(cx, |center, cx| {
        let summary = center.model.read(cx).clusters[0].clone();
        let context = summary.info.name.clone();
        let origin = AlertOrigin::of(&summary);
        let (_, change, now) = a_problem(Arc::from(context.as_str())).changes.remove(0);
        let Change::Tell(event) = change else {
            panic!("a problem is raised")
        };
        center.tracker.enter(event, &origin, &context, false, now);
        assert!(center.latest_alert(&summary).is_some());
        // It started while suppressed, and recovered.
        let entry = center.tracker.recent.back_mut().unwrap();
        (entry.delivery, entry.acknowledged) = (Delivery::Suppressed, true);
        assert_eq!(center.latest_alert(&summary), None);
    });
}

#[gpui_kit::test]
async fn an_alert_a_suppression_hides_is_saved_and_drawn_at_once(cx: &mut TestAppContext) {
    let history = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(history.path());
    let (_dir, center) = center(cx, Some(store)).await;
    let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = drawn.clone();
    cx.update(|cx| cx.observe(&center, move |_, _| count.set(count.get() + 1)))
        .detach();
    let found = async |found: fn(Arc<str>) -> Found, cx: &mut TestAppContext| {
        let answer = center.update(cx, |center, cx| {
            under_way(center, found, cx)();
            hold(center)
        });
        let judged = answer.recv().await.unwrap();
        center.update(cx, |center, cx| center.answered(judged, cx));
        cx.run_until_parked();
    };
    found(a_problem, cx).await;
    center.update(cx, |center, cx| {
        let tag = center.tracker.recent().next().unwrap();
        let tag = tag.notification.tag.clone();
        assert!(center.tracker.snooze(&tag, Timestamp::now(), 4));
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!incident_history::load(history.path())[0].suppressed);
    drawn.set(0);

    let hid = |cluster: Arc<str>| {
        let mut found = a_problem(cluster);
        let (_, change, _) = &mut found.changes[0];
        let Change::Tell(AlertEvent::Raised(alert)) = change.clone() else {
            panic!("a problem is raised")
        };
        *change = Change::Hidden(HiddenChange::Hid { alert, told: true });
        found
    };
    found(hid, cx).await;
    assert!(drawn.get() > 0);
    let saved = &incident_history::load(history.path())[0];
    assert!(saved.suppressed && !saved.acknowledged);
    assert!(saved.snoozed_until.is_some());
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
        // A connection on its way needs no server to answer.
        center.model.update(cx, |model, _| {
            model.clusters[0].state = ConnectionState::Connecting;
            Arc::make_mut(&mut model.settings).desktop_notifications = Some(alerts);
        });
        center.enabled = alerts;
        let answer = under_way(center, a_problem, cx);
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

#[gpui_kit::test]
async fn quitting_with_nothing_due_judges_nothing(cx: &mut TestAppContext) {
    assert_eq!(
        quit_after_losing_a_cluster(cx, false, false).await,
        [false; 0]
    );
}

#[gpui_kit::test]
async fn quitting_judges_what_was_still_due(cx: &mut TestAppContext) {
    assert_eq!(quit_after_losing_a_cluster(cx, false, true).await, [true]);
}

#[gpui_kit::test]
async fn quitting_judges_again_what_a_dropped_pass_judged(cx: &mut TestAppContext) {
    assert_eq!(quit_after_losing_a_cluster(cx, true, false).await, [true]);
}

/// Quits with an unreachable cluster kept watching and its grace just over, so a last pass reports
/// it. A pass that goes by the old grace is under way if `under`, and another is due if `due`.
/// Returns whether each incident saved is that outage.
async fn quit_after_losing_a_cluster(cx: &mut TestAppContext, under: bool, due: bool) -> Vec<bool> {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.refused.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        let settings = format!(
            "[[watched_clusters]]\ncontext = \"kind-beta\"\nserver = \"{}\"\n",
            servers.refused
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let deadline = std::time::Instant::now() + WAIT;
    while !(t.model).read_with(cx, |m, _| kept_watching(m.keep_watching("kind-beta"))) {
        assert!(std::time::Instant::now() < deadline, "never kept watching");
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.run_until_parked();
    }
    let history = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(history.path());
    let model = t.model.clone();
    let center = cx.update(|cx| {
        let sender = Arc::new(FreedesktopSender);
        cx.new(|cx| AlertCenter::with_history(model, sender, Some(store), cx))
    });
    cx.run_until_parked();
    cx.executor().advance_clock(PASS_GAP);
    let saving = center.update(cx, |center, cx| {
        let answer = under.then(|| under_way(center, a_problem, cx));
        center.grace = SignedDuration::ZERO;
        center.pass_again = due;
        if let Some(answer) = answer {
            answer();
        }
        center.save_on_quit(cx)
    });
    saving.await;
    incident_history::load(history.path())
        .iter()
        .map(|i| matches!(i.event, AlertEvent::ClusterUnavailable { .. }))
        .collect()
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
    let mut judge = Arc::new(AlertJudge::new(AlertConfig::default()));
    let calm = Arc::new(snapshot(PROD, Vec::new(), at(0)));
    let (mut on, mut off, mut copy) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    for pass in 0..PASSES + 3 {
        if pass == 3 {
            (on, off, copy) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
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
        let later = view.clone();
        let input = PassInput::new(&mut inbox, Vec::new(), view, vec![held], now);
        on += started.elapsed();
        let started = Instant::now();
        drop(AlertJudge::clone(&judge));
        copy += started.elapsed();
        let started = Instant::now();
        let mut judged = input.judge(&judge).unwrap();
        off += started.elapsed();
        let started = Instant::now();
        assert!(judged.holds(&later));
        inbox.apply(&mut judged);
        std::mem::swap(&mut judge, &mut judged.judge);
        on += started.elapsed();
        drop(judged);
    }
    eprintln!(
        "a pass: {:?} on the UI thread, {:?} off it, {:?} of that for the copy",
        on / PASSES,
        off / PASSES,
        copy / PASSES
    );
    assert!(inbox.recent().count() > 0);
}
