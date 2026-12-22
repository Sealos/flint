use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;

use super::super::{AlertConfig, AlertEngine, AlertEvent, ClusterSnapshot, CoverageLoss};
use super::OutageChange::{self, Ended, Reason};
use crate::problems::ProblemKind;
use CoverageLoss::{NotInKubeconfig, SignIn, Unreachable};

fn at(minute: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + minute * 60).unwrap()
}

fn name() -> Arc<str> {
    Arc::from("prod")
}

/// A pass that could not read it, for `reason`. Returns how many alerts it told.
fn lose(engine: &mut AlertEngine, minute: i64, reason: CoverageLoss) -> usize {
    engine
        .observe_coverage_loss(&name(), at(minute), ClusterSnapshot::Unavailable, reason)
        .unwrap()
        .len()
}

fn check(engine: &mut AlertEngine, minute: i64) -> Vec<AlertEvent> {
    engine
        .observe_full_check(&name(), at(minute), ClusterSnapshot::complete(&[]))
        .unwrap()
}

fn changes(engine: &mut AlertEngine) -> Vec<OutageChange> {
    engine.take_outage_changes("prod")
}

fn engine() -> AlertEngine {
    AlertEngine::new(AlertConfig::default())
}

#[test]
fn an_outage_is_told_once_whatever_its_reason_becomes() {
    let mut engine = engine();
    assert_eq!(lose(&mut engine, 0, NotInKubeconfig), 0);
    // The grace runs from the first missed check, and what is told is the reason then.
    assert_eq!(lose(&mut engine, 5, SignIn), 0);
    assert_eq!(changes(&mut engine), [], "nothing was told yet");
    assert_eq!(lose(&mut engine, 10, SignIn), 1);
    assert_eq!(lose(&mut engine, 11, SignIn), 0);
    assert_eq!(changes(&mut engine), []);
    assert_eq!(lose(&mut engine, 60, Unreachable), 0);
    assert_eq!(changes(&mut engine), [Reason(Unreachable)]);
    assert!(matches!(
        check(&mut engine, 61)[..],
        [AlertEvent::ClusterAvailable { .. }]
    ));
    assert_eq!(changes(&mut engine), []);
}

#[test]
fn a_recalled_outage_goes_on_as_told() {
    let mut engine = engine();
    engine.recall_outage(&name(), at(0), NotInKubeconfig);
    engine.recall_outage(&name(), at(5), NotInKubeconfig);
    assert_eq!(lose(&mut engine, 30, SignIn), 0, "told before");
    assert_eq!(changes(&mut engine), [Reason(SignIn)]);
    assert_eq!(check(&mut engine, 31).len(), 1);
    assert_eq!(check(&mut engine, 32).len(), 0);
}

#[test]
fn a_partial_pass_ends_no_recalled_outage_as_recovered() {
    let mut engine = engine();
    engine.recall_outage(&name(), at(0), NotInKubeconfig);
    let partial = ClusterSnapshot::Available {
        problems: &[],
        unchecked: &[ProblemKind::NodeNotReady],
        unverified: &[],
        partial: &[],
        hidden: &[],
    };
    // Nothing is known of its watch: it stays told and open.
    let told = engine.observe_unsure(&name(), at(1), partial).unwrap();
    assert_eq!((told, changes(&mut engine)), (vec![], vec![]));
    // Its watch was stopped, and it is read as an open cluster.
    let told = engine.observe(&name(), at(2), partial).unwrap();
    assert_eq!((told, changes(&mut engine)), (vec![], vec![Ended]));
}

#[test]
fn an_unsure_pass_tells_and_changes_nothing_until_a_full_check() {
    let mut engine = engine();
    engine.recall_outage(&name(), at(0), SignIn);
    for minute in [1, 500] {
        let told = engine.observe_unsure(&name(), at(minute), ClusterSnapshot::Unavailable);
        assert_eq!(told.unwrap(), []);
    }
    assert_eq!(changes(&mut engine), []);
    assert_eq!(check(&mut engine, 501).len(), 1);
}

#[test]
fn a_new_slot_keeps_the_outage_and_its_start() {
    let mut pending = engine();
    lose(&mut pending, 0, NotInKubeconfig);
    pending.restart(&name(), at(5));
    assert_eq!(lose(&mut pending, 10, SignIn), 1, "from the first missed");

    let mut told = engine();
    lose(&mut told, 0, NotInKubeconfig);
    lose(&mut told, 10, NotInKubeconfig);
    told.restart(&name(), at(11));
    assert_eq!(lose(&mut told, 60, SignIn), 0);
    assert_eq!(changes(&mut told), [Reason(SignIn)]);

    let mut healthy = engine();
    check(&mut healthy, 0);
    healthy.restart(&name(), at(1));
    assert!(!healthy.tracks("prod"));
}

#[test]
fn a_stopped_watch_ends_an_outage_told_and_drops_one_that_was_not() {
    let mut engine = engine();
    lose(&mut engine, 0, SignIn);
    engine.end_outage("prod");
    assert_eq!(changes(&mut engine), []);
    lose(&mut engine, 1, SignIn);
    assert_eq!(lose(&mut engine, 11, SignIn), 1);
    engine.end_outage("prod");
    assert_eq!(changes(&mut engine), [Ended]);
    engine.end_outage("prod");
    assert_eq!(changes(&mut engine), []);
}

#[test]
fn an_untold_loss_runs_and_is_told_by_the_next_check_missed() {
    let mut engine = engine();
    let mut untold = |minute| {
        let told =
            engine.observe_untold_loss(&name(), at(minute), ClusterSnapshot::Unavailable, SignIn);
        told.unwrap().len()
    };
    assert_eq!((untold(0), untold(10), untold(60)), (0, 0, 0));
    assert!(engine.has_outage("prod"));
    assert_eq!(lose(&mut engine, 61, SignIn), 1);
}

#[test]
fn unknown_time_neither_ends_the_grace_nor_counts_for_it() {
    let mut engine = engine();
    lose(&mut engine, 0, SignIn);
    engine.pause("prod", at(5));
    engine.pause("prod", at(50));
    // A new slot meanwhile changes nothing of that.
    engine.restart(&name(), at(60));
    assert_eq!(lose(&mut engine, 65, SignIn), 0, "five minutes are left");
    assert_eq!(lose(&mut engine, 69, SignIn), 0);
    assert_eq!(lose(&mut engine, 70, SignIn), 1);
    // Told, it stays told.
    engine.pause("prod", at(71));
    assert_eq!(lose(&mut engine, 500, SignIn), 0);
}

#[test]
fn an_outage_nobody_holds_open_starts_over() {
    let mut engine = engine();
    lose(&mut engine, 0, SignIn);
    assert_eq!(lose(&mut engine, 10, SignIn), 1);
    engine.let_go_of_outage("prod");
    assert_eq!(changes(&mut engine), []);
    assert_eq!(lose(&mut engine, 11, SignIn), 0);
    assert_eq!(lose(&mut engine, 21, SignIn), 1);
    // One not told yet is nobody's to hold.
    let mut pending = AlertEngine::new(AlertConfig::default());
    lose(&mut pending, 0, SignIn);
    pending.let_go_of_outage("prod");
    assert_eq!(lose(&mut pending, 10, SignIn), 1);
}
