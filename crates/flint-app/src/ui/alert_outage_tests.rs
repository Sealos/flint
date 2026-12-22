//! Every row of the table in the module's docs, by hand. [`Way`] runs each through a restart and a
//! dropped pass too.

use flint_core::alerts::{AlertEvent, CoverageLoss};
use flint_core::handle::ClusterSummary;
use flint_core::problems::Problem;
use flint_core::suppressions::{Scope, Suppression};
use jiff::tz::TimeZone;

use super::super::tests::{
    AlertTracker, PROD, TrackerInput, at, bad_node, complete, connected, feed_of, input, kept,
    raised, snapshot, tracker,
};
use super::super::{AlertOrigin, Delivery, MAX_INCIDENTS, Reading};
use CoverageLoss::{NotInKubeconfig, SignIn, Unreachable};

/// The grace of [`tracker`], in seconds.
const GRACE: i64 = 600;

/// What happens to the alerts between two steps of a test, besides them.
#[derive(Clone, Copy, Debug)]
enum Way {
    Plain,
    /// Flint restarts before each step after the outage was told.
    Restarts,
    /// The first answer of each step is dropped, as something changed meanwhile.
    Drops,
}

const WAYS: [Way; 3] = [Way::Plain, Way::Restarts, Way::Drops];

/// An outage of `prod`, step by step.
struct Outage {
    way: Way,
    tracker: AlertTracker,
    prod: ClusterSummary,
    sent: usize,
}

impl Outage {
    fn new(way: Way) -> Self {
        Self {
            way,
            tracker: tracker(),
            prod: connected(PROD),
            sent: 0,
        }
    }

    /// An outage told at [`GRACE`] because its context left kubeconfig.
    fn told(way: Way) -> Self {
        let mut outage = Self::new(way);
        outage.miss(0, Reading::Missing);
        outage.miss(GRACE, Reading::Missing);
        assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1), "{way:?}");
        outage
    }

    /// One pass that reads `prod` as `alter` says.
    fn step(&mut self, second: i64, step: TrackerInput<'_>) {
        if matches!(self.way, Way::Restarts) && self.tracker.recent().count() > 0 {
            let mut next = tracker();
            next.restore(self.tracker.incidents());
            self.tracker = next;
        }
        let steps = [step];
        if matches!(self.way, Way::Drops) {
            let judged = self.tracker.start(&steps, at(second));
            let mut changed = steps[0].clone();
            changed.turned_off += 1;
            assert!(self.tracker.finish(judged, &[changed]).is_none(), "dropped");
        }
        self.sent += self.tracker.observe(&steps, at(second)).len();
    }

    fn miss(&mut self, second: i64, reading: Reading<'static>) {
        self.step(second, kept(&self.prod.clone(), reading));
    }

    fn check(&mut self, second: i64) {
        let (healthy, discovery) = (snapshot(PROD, Vec::new(), at(second)), complete());
        self.step(
            second,
            kept(&self.prod.clone(), feed_of(&healthy, &discovery)),
        );
    }

    /// Its context is another slot now.
    fn new_slot(&mut self) {
        self.prod.generation += 1;
        self.prod.definition += 1;
    }

    /// The outages open, how many were ever told, and how many notifications were sent.
    fn state(&self) -> (Vec<CoverageLoss>, usize, usize) {
        let mut open = Vec::new();
        let mut told = 0;
        for recent in self.tracker.recent() {
            if let AlertEvent::ClusterUnavailable { reason, .. } = &recent.event {
                told += 1;
                open.extend(reason.filter(|_| recent.is_open_outage()));
            }
        }
        (open, told, self.sent)
    }

    fn recoveries(&self) -> usize {
        let recovered = |event: &AlertEvent| matches!(event, AlertEvent::ClusterAvailable { .. });
        self.tracker
            .recent()
            .filter(|r| recovered(&r.event))
            .count()
    }

    fn note(&self) -> Option<String> {
        let mut outages = self.tracker.recent().filter_map(|r| {
            let now = at(100_000);
            r.outage_note(now, &TimeZone::UTC)
        });
        outages.next()
    }
}

// The grace runs from the first check missed, through a new slot and another reason, and what is
// told is the reason then.
#[test]
fn the_grace_runs_from_the_first_check_missed() {
    for way in [Way::Plain, Way::Drops] {
        let mut outage = Outage::new(way);
        outage.miss(0, Reading::Missing);
        outage.new_slot();
        outage.miss(GRACE / 2, Reading::SignIn);
        assert_eq!(outage.state(), (vec![], 0, 0), "{way:?}");
        outage.miss(GRACE, Reading::SignIn);
        assert_eq!(outage.state(), (vec![SignIn], 1, 1), "{way:?}");
        assert_eq!(outage.note(), None, "nothing changed since");
    }
}

#[test]
fn an_outage_over_within_the_grace_is_never_told() {
    for way in WAYS {
        let mut outage = Outage::new(way);
        outage.miss(0, Reading::Missing);
        outage.new_slot();
        outage.check(GRACE / 2);
        outage.miss(GRACE, Reading::Lost);
        assert_eq!(outage.state(), (vec![], 0, 0), "{way:?}");
        assert_eq!(outage.recoveries(), 0);
    }
}

#[test]
fn the_same_reason_again_is_nothing_new() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        for grace in 2..6 {
            outage.miss(grace * GRACE, Reading::Missing);
        }
        assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1), "{way:?}");
        assert_eq!(outage.note(), None);
    }
}

// Back in a new slot on the same server, it goes on for another reason, in the same alert.
#[test]
fn another_reason_changes_the_alert_and_sends_nothing() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        outage.new_slot();
        outage.miss(2 * GRACE, Reading::SignIn);
        assert_eq!(outage.state(), (vec![SignIn], 1, 1), "{way:?}");
        let changed = outage.note().expect("when it changed");
        assert!(changed.starts_with("changed "), "{changed}");
        for grace in 3..6 {
            outage.miss(grace * GRACE, Reading::SignIn);
        }
        assert_eq!(outage.note(), Some(changed), "the time of the change");
        outage.miss(6 * GRACE, Reading::Lost);
        assert_eq!(outage.state(), (vec![Unreachable], 1, 1), "{way:?}");
        let entry = outage.tracker.recent().next().unwrap();
        assert!(entry.notification.body.contains("unreachable"));
        assert_eq!(entry.at, at(GRACE), "its start stays");
    }
}

#[test]
fn a_full_check_closes_it_and_tells_the_recovery_once() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        outage.new_slot();
        outage.check(2 * GRACE);
        assert_eq!(outage.state(), (vec![], 1, 2), "{way:?}");
        assert_eq!(outage.recoveries(), 1, "{way:?}");
        assert!(outage.note().unwrap().starts_with("over since "));
        outage.check(3 * GRACE);
        assert_eq!((outage.recoveries(), outage.sent), (1, 2), "{way:?}");
        // The next one is another outage, with a grace of its own.
        outage.miss(4 * GRACE, Reading::Lost);
        assert_eq!(outage.state().1, 1, "{way:?}");
        if !matches!(way, Way::Restarts) {
            outage.miss(5 * GRACE, Reading::Lost);
            assert_eq!(outage.state(), (vec![Unreachable], 2, 3), "{way:?}");
        }
    }
}

// On another server it is over, and nothing recovered. What the new server does is its own.
#[test]
fn another_server_ends_it_without_a_recovery() {
    for way in [Way::Plain, Way::Drops] {
        let mut outage = Outage::told(way);
        outage.new_slot();
        outage.prod.info.server = Some("https://elsewhere.example".into());
        outage.miss(2 * GRACE, Reading::SignIn);
        assert_eq!(outage.state(), (vec![], 1, 1), "{way:?}");
        assert!(outage.tracker.recent().all(|r| r.acknowledged));
        outage.miss(3 * GRACE, Reading::SignIn);
        assert_eq!(outage.state(), (vec![SignIn], 2, 2), "{way:?}");
        assert_eq!(outage.recoveries(), 0);
    }
}

// Back on the first server later, an outage ended while Flint was closed stays ended.
#[test]
fn one_that_moved_while_flint_was_closed_is_over_too() {
    let mut outage = Outage::told(Way::Restarts);
    let first = outage.prod.info.server.clone();
    outage.prod.info.server = Some("https://elsewhere.example".into());
    outage.check(2 * GRACE);
    assert_eq!(
        outage.tracker.recent().count(),
        0,
        "it waits for its server"
    );
    outage.prod.info.server = first;
    outage.miss(3 * GRACE, Reading::Lost);
    assert_eq!(outage.state(), (vec![], 1, 1));
}

#[test]
fn a_stopped_watch_ends_it_without_a_recovery() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        outage.step(2 * GRACE, input(&outage.prod.clone(), Reading::NotWatched));
        assert_eq!(outage.state(), (vec![], 1, 1), "{way:?}");
        assert_eq!(outage.recoveries(), 0);
        assert!(outage.tracker.recent().all(|r| r.acknowledged));
    }
}

// Stopped while it is the open cluster, it is read as any open cluster is, and recovers so.
#[test]
fn an_open_cluster_whose_watch_was_stopped_recovers_when_read() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        outage.step(2 * GRACE, input(&outage.prod.clone(), Reading::Lost));
        assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1), "{way:?}");
        let (healthy, discovery) = (snapshot(PROD, Vec::new(), at(3 * GRACE)), complete());
        let read = feed_of(&healthy, &discovery);
        outage.step(3 * GRACE, input(&outage.prod.clone(), read));
        assert_eq!(outage.state(), (vec![], 1, 2), "{way:?}");
        assert_eq!(outage.recoveries(), 1);
    }
}

#[test]
fn a_stopped_watch_that_is_not_in_kubeconfig_drops_it() {
    let mut outage = Outage::told(Way::Plain);
    outage.tracker.observe(&[], at(2 * GRACE));
    assert_eq!(outage.state(), (vec![], 0, 1));
    outage.miss(3 * GRACE, Reading::Missing);
    assert_eq!(outage.state(), (vec![], 0, 1), "another grace");
}

// While a file can't be read, nothing is told, changed or closed, however long it lasts. A full
// check of the cluster still is one.
#[test]
fn what_is_not_known_changes_nothing() {
    let unsure = |prod: &ClusterSummary| TrackerInput {
        unsure: true,
        provisional: true,
        left: true,
        ..input(prod, Reading::NotWatched)
    };
    for way in WAYS {
        let mut outage = Outage::told(way);
        // Behind a broken file another server may show.
        let mut fallback = outage.prod.clone();
        fallback.info.server = Some("https://elsewhere.example".into());
        for grace in 2..5 {
            outage.step(grace * GRACE, unsure(&outage.prod.clone()));
            if !matches!(way, Way::Restarts) {
                outage.step(grace * GRACE + 100, unsure(&fallback));
            }
        }
        assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1), "{way:?}");
        assert_eq!(outage.note(), None, "{way:?}");
        outage.miss(5 * GRACE, Reading::SignIn);
        assert_eq!(outage.state(), (vec![SignIn], 1, 1), "{way:?}");

        let (healthy, discovery) = (snapshot(PROD, Vec::new(), at(6 * GRACE)), complete());
        let read = TrackerInput {
            unsure: true,
            ..input(&outage.prod.clone(), feed_of(&healthy, &discovery))
        };
        outage.step(6 * GRACE, read);
        assert_eq!(outage.state(), (vec![], 1, 2), "{way:?}");

        let mut never = Outage::new(way);
        never.miss(0, Reading::Missing);
        for grace in 1..4 {
            never.step(grace * GRACE, unsure(&never.prod.clone()));
        }
        assert_eq!(never.state(), (vec![], 0, 0), "{way:?}");
    }
}

/// A pass over `prod` while nothing is known of it.
fn unknown(prod: &ClusterSummary) -> TrackerInput<'static> {
    TrackerInput {
        unsure: true,
        provisional: true,
        left: true,
        ..input(prod, Reading::NotWatched)
    }
}

// Back on the same server, it waits for its turn to connect: nothing is known of it meanwhile, so
// that time neither ends the grace nor counts for it.
#[test]
fn a_grace_stands_still_while_nothing_is_known() {
    for way in [Way::Plain, Way::Drops] {
        let mut outage = Outage::new(way);
        outage.miss(0, Reading::Missing);
        outage.new_slot();
        for second in [GRACE - 60, GRACE, GRACE + 3600] {
            let waiting = TrackerInput {
                unsure: true,
                ..input(&outage.prod.clone(), Reading::NotWatched)
            };
            outage.step(second, waiting);
        }
        // An hour of it, and one check missed: the grace still has its last minute.
        outage.miss(GRACE + 3601, Reading::Lost);
        outage.miss(GRACE + 3650, Reading::Lost);
        assert_eq!(outage.state(), (vec![], 0, 0), "{way:?}");
        outage.miss(GRACE + 3661, Reading::Lost);
        assert_eq!(outage.state(), (vec![Unreachable], 1, 1), "{way:?}");
    }
}

// Behind a broken kubeconfig file another server shows for a moment. It is not confirmed, so it is
// no move, and the grace goes on where it was.
#[test]
fn a_fallback_server_does_not_end_the_grace() {
    for way in [Way::Plain, Way::Drops] {
        let mut outage = Outage::new(way);
        outage.miss(0, Reading::Lost);
        let mut fallback = outage.prod.clone();
        fallback.info.server = Some("https://elsewhere.example".into());
        outage.step(GRACE / 2, unknown(&fallback));
        outage.miss(GRACE / 2 + 10, Reading::Lost);
        outage.miss(GRACE + 10, Reading::Lost);
        assert_eq!(outage.state(), (vec![Unreachable], 1, 1), "{way:?}");
    }
}

// Repointed and back while a pass ran: the inbox closed the outage, and the pass that would have told
// the engine was dropped. The inbox counts, so the server that is still down is told again.
#[test]
fn an_outage_closed_beside_a_dropped_pass_is_told_again() {
    let mut outage = Outage::told(Way::Plain);
    let mut elsewhere = outage.prod.clone();
    elsewhere.generation += 1;
    elsewhere.info.server = Some("https://elsewhere.example".into());
    let judged = (outage.tracker).start(&[kept(&elsewhere, Reading::Lost)], at(2 * GRACE));
    let back = kept(&outage.prod, Reading::Lost);
    assert!(outage.tracker.finish(judged, &[back]).is_none(), "dropped");
    assert_eq!(outage.state(), (vec![], 1, 1), "over on the first server");
    for grace in 2..5 {
        outage.miss(grace * GRACE + 1, Reading::Lost);
    }
    assert_eq!(outage.state(), (vec![Unreachable], 2, 2));
}

// A full inbox lets older entries go. The outage is the record that it was told, so it stays.
#[test]
fn a_full_inbox_keeps_an_open_outage() {
    let mut outage = Outage::new(Way::Plain);
    raised(&mut outage.tracker, &outage.prod, "n1");
    let problem = outage.tracker.recent().next().unwrap().event.clone();
    let of = input(&outage.prod.clone(), Reading::Lost);
    while outage.tracker.recent().count() < MAX_INCIDENTS {
        outage.tracker.record(problem.clone(), &of, at(610));
    }
    for grace in 2..6 {
        outage.miss(grace * GRACE, Reading::Lost);
    }
    assert_eq!(outage.state(), (vec![Unreachable], 1, 1));
    assert_eq!(outage.tracker.recent().count(), MAX_INCIDENTS);
}

// The history keeps 30 days. An outage that lasts longer is still the one that was told.
#[test]
fn an_open_outage_outlasts_the_history() {
    const DAY: i64 = 24 * 3600;
    let mut outage = Outage::told(Way::Restarts);
    for second in [31 * DAY, 31 * DAY + GRACE, 32 * DAY] {
        outage.miss(second, Reading::Missing);
    }
    assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1));
    // Closed, it goes with the rest.
    outage.check(33 * DAY);
    outage.check(70 * DAY);
    assert_eq!(outage.state().1, 0);
}

// Open and Investigate act on the cluster as it is now, whether or not the reason changed.
#[test]
fn an_open_outage_follows_its_cluster_to_a_new_definition() {
    for way in WAYS {
        let mut outage = Outage::told(way);
        outage.new_slot();
        outage.miss(2 * GRACE, Reading::Missing);
        let entry = outage.tracker.recent().next().unwrap();
        assert_eq!(entry.origin, AlertOrigin::of(&outage.prod), "{way:?}");
        assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1), "{way:?}");
    }
}

// A saved watch behind a proxy lost the slash its server ends in. After a restart it is the same
// cluster, and its outage stays told and acknowledged.
#[test]
fn a_trailing_slash_is_no_other_server_after_a_restart() {
    let mut outage = Outage::new(Way::Plain);
    outage.prod.info.server = Some("https://prod.example/".into());
    outage.miss(0, Reading::Missing);
    outage.miss(GRACE, Reading::Missing);
    let tag = outage
        .tracker
        .recent()
        .next()
        .unwrap()
        .notification
        .tag
        .clone();
    assert!(outage.tracker.acknowledge(&tag));

    let mut next = tracker();
    next.restore(outage.tracker.incidents());
    outage.tracker = next;
    outage.prod.info.server = Some("https://prod.example".into());
    for grace in 2..5 {
        outage.miss(grace * GRACE, Reading::Missing);
    }
    assert_eq!(outage.state(), (vec![NotInKubeconfig], 1, 1));
    assert!(outage.tracker.recent().all(|r| r.acknowledged));
}

// Watched for this session while settings.toml can't be read, its outage waits to be told: to
// everyone once the file reads, or only recorded for a muted cluster. One over by then never was.
#[test]
fn an_outage_waits_while_nobody_knows_whether_to_notify() {
    for way in [Way::Plain, Way::Drops] {
        for deliver in [true, false] {
            let untold = |outage: &Outage| TrackerInput {
                untold: true,
                deliver: false,
                ..kept(&outage.prod, Reading::Lost)
            };
            let mut outage = Outage::new(way);
            for grace in 0..4 {
                let step = untold(&outage);
                outage.step(grace * GRACE, step);
            }
            assert_eq!(outage.state(), (vec![], 0, 0), "{way:?}");
            let repaired = TrackerInput {
                deliver,
                ..kept(&outage.prod.clone(), Reading::Lost)
            };
            outage.step(4 * GRACE, repaired);
            let sent = usize::from(deliver);
            assert_eq!(outage.state(), (vec![Unreachable], 1, sent), "{way:?}");
        }
        let mut over = Outage::new(way);
        for second in [0, GRACE] {
            let step = TrackerInput {
                untold: true,
                ..kept(&over.prod.clone(), Reading::Lost)
            };
            over.step(second, step);
        }
        over.check(2 * GRACE);
        assert_eq!((over.state(), over.recoveries()), ((vec![], 0, 0), 0));
    }
}

/// A watched cluster whose node `n1` was told and then suppressed, for the cases where an outage
/// and a suppression meet.
struct Suppressed {
    outage: Outage,
    n1: Problem,
    ruled: bool,
}

/// When [`Suppressed::told`] is over.
const SUPPRESSED: i64 = 700;

impl Suppressed {
    fn told(way: Way) -> Self {
        let mut run = Self {
            outage: Outage::new(way),
            n1: bad_node(PROD, "n1"),
            ruled: false,
        };
        run.outage.check(0);
        assert_eq!(run.read(600), ["Critical alert"], "{way:?}");
        run.ruled = true;
        assert!(run.read(SUPPRESSED).is_empty(), "{way:?}");
        run
    }

    fn rule(&self) -> Suppression {
        Suppression {
            cluster: PROD.into(),
            server: self.outage.prod.info.server.clone().unwrap(),
            kind: self.n1.kind(),
            scope: Scope::Object(self.n1.id.subject.clone()),
            reason: "planned".into(),
            who: "operator".into(),
            expires_at: at(1_000_000),
        }
    }

    /// One step, with the rule while it holds. Returns the headings of what it sends.
    fn step(&mut self, second: i64, reading: Reading<'_>) -> Vec<String> {
        let before = self.outage.sent;
        let step = TrackerInput {
            rules: self.ruled.then(|| self.rule()).into_iter().collect(),
            ..kept(&self.outage.prod.clone(), reading)
        };
        self.outage.step(second, step);
        let sent = self.outage.sent - before;
        for recent in self.outage.tracker.recent() {
            let outage = !matches!(recent.event, AlertEvent::Raised(_));
            assert!(!(outage && recent.suppressed), "an outage is never hidden");
        }
        let newest = self.outage.tracker.recent().filter(|r| r.at == at(second));
        let told = newest.filter(|r| r.delivery == Delivery::Sending);
        let heading = |title: &str| title.split(':').next().unwrap_or_default().to_owned();
        let mut told: Vec<_> = told.map(|r| heading(&r.notification.title)).collect();
        assert_eq!(told.len(), sent, "{told:?}");
        told.sort();
        told
    }

    /// A full check that finds `n1`, hidden while the rule holds.
    fn read(&mut self, second: i64) -> Vec<String> {
        let found = |there: bool| {
            there
                .then(|| self.n1.clone())
                .into_iter()
                .collect::<Vec<_>>()
        };
        let mut read = snapshot(PROD, found(!self.ruled), at(second));
        read.hidden = found(self.ruled).into();
        let discovery = complete();
        self.step(second, feed_of(&read, &discovery))
    }

    /// The outage from here on, told at the end of it. Returns when that was.
    fn lose(&mut self) -> i64 {
        let start = SUPPRESSED + 100;
        assert!(self.step(start, Reading::Lost).is_empty());
        let told = self.step(start + GRACE, Reading::Lost);
        assert_eq!(told, ["Cluster unavailable"], "{:?}", self.outage.way);
        start + GRACE
    }
}

/// The ways an outage that has a problem before it can go: the grace of an outage not told yet
/// does not outlive a restart, so that one restarts only once it is told.
const MEETING_WAYS: [Way; 2] = [Way::Plain, Way::Drops];

// The outage of a cluster whose problems are suppressed is told, and neither it nor its end tells
// what is hidden.
#[test]
fn an_outage_tells_nothing_a_suppression_hides() {
    for way in MEETING_WAYS {
        let mut run = Suppressed::told(way);
        let told = run.lose();
        for restarts in [false, true] {
            if restarts {
                run.outage.way = Way::Restarts;
            }
            assert!(run.step(told + 100, Reading::SignIn).is_empty(), "{way:?}");
        }
        assert_eq!(run.read(told + 200), ["Cluster available"], "{way:?}");
        assert!(run.read(told + 300).is_empty(), "{way:?}");
        let mut problems = run.outage.tracker.recent().filter(|r| r.suppressed);
        assert!(problems.next().is_some(), "still hidden");
    }
}

// Whether it expired or was ended by a person, nobody saw what it hid during the outage: the problem
// is told once, by the first check that shows it.
#[test]
fn a_suppression_over_during_an_outage_is_told_once_afterwards() {
    for way in MEETING_WAYS {
        for ended in [false, true] {
            for restarts in [false, true] {
                let case = format!("{way:?}, ended: {ended}, restarts: {restarts}");
                let mut run = Suppressed::told(way);
                let told = run.lose();
                if ended {
                    let rule = run.rule();
                    (run.outage.tracker).end(&rule, &[], None, at(told + 50));
                }
                run.ruled = false;
                if restarts {
                    run.outage.way = Way::Restarts;
                }
                assert!(run.step(told + 100, Reading::Lost).is_empty(), "{case}");
                assert_eq!(
                    run.read(told + 200),
                    ["Cluster available", "Critical alert"],
                    "{case}"
                );
                run.outage.way = way;
                assert!(run.read(told + 300).is_empty(), "{case}");
            }
        }
    }
}

// Back in a new slot, what was hidden is known from the inbox alone.
#[test]
fn a_new_slot_after_an_outage_keeps_what_is_hidden() {
    for way in MEETING_WAYS {
        let mut run = Suppressed::told(way);
        let told = run.lose();
        run.outage.new_slot();
        assert_eq!(run.read(told + 100), ["Cluster available"], "{way:?}");
        run.ruled = false;
        assert_eq!(run.read(told + 200), ["Critical alert"], "{way:?}");
    }
}
