//! The ranking of saved sets on Home: worst member severity first, then problem count, and never
//! healthy on part of the members.

use std::sync::Arc;

use flint_core::cluster_sets::ClusterSet;
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::settings::ClusterPin;
use flint_core::thresholds::Thresholds;
use jiff::Timestamp;

use super::super::dashboard::cluster_card::{
    CardState, ClusterCard, ClusterRead, WORRY_UNKNOWN, card,
};
use super::{HomeSet, rank};

fn server(cluster: &str) -> String {
    format!("https://{cluster}.example:6443")
}

/// A card of `cluster` read in `state`, listing a problem of each of `kinds`.
fn card_of(cluster: &str, state: CardState, kinds: &[ProblemKind]) -> ClusterCard {
    let mut card = card(
        ClusterRead {
            definition: 0,
            fingerprint: 0,
            cluster: cluster.to_owned(),
            shown: cluster.to_owned(),
            tag: None,
            blocked: Some("not read".to_owned()),
            telemetry: None,
            server: server(cluster),
            thresholds: Thresholds::default(),
        },
        Timestamp::now(),
    );
    let problems: Vec<Problem> = kinds
        .iter()
        .enumerate()
        .map(|(at, &kind)| Problem {
            id: ProblemId {
                cluster: cluster.into(),
                kind,
                subject: ProblemSubject::Pod {
                    namespace: "demo".into(),
                    name: format!("pod-{at}"),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            affected: 0,
            reason: None,
            since: None,
        })
        .collect();
    card.problems = state.counts().then(|| Arc::from(problems));
    card.complete = state == CardState::Live;
    card.state = state;
    card
}

fn set(name: &str, members: &[&str]) -> ClusterSet {
    let pins = members
        .iter()
        .map(|m| ClusterPin::new(*m, server(m)))
        .collect();
    ClusterSet::new(name, pins).unwrap()
}

fn ranked(saved: &[ClusterSet], cards: &[ClusterCard]) -> Vec<HomeSet> {
    rank(saved, |cluster| {
        cards.iter().find(|card| card.cluster == cluster)
    })
}

#[test]
fn sets_run_by_worst_severity_then_problem_count_and_keep_ties_in_saved_order() {
    use ProblemKind::{CrashLoop, OomKilled};
    let cards = [
        card_of("ok", CardState::Live, &[]),
        card_of("ok2", CardState::Live, &[]),
        card_of("warn", CardState::Live, &[OomKilled, OomKilled, OomKilled]),
        card_of("one-warn", CardState::Live, &[OomKilled]),
        card_of("crash", CardState::Live, &[CrashLoop]),
    ];
    let saved = [
        set("healthy", &["ok", "ok2"]),
        set("one warning", &["ok", "one-warn"]),
        set("unknown", &["ok", "unwatched"]),
        set("many warnings", &["warn", "ok"]),
        set("critical", &["ok", "crash"]),
        set("healthy too", &["ok2", "ok"]),
    ];
    let sets = ranked(&saved, &cards);
    let order: Vec<&str> = sets.iter().map(|set| set.name.as_str()).collect();
    assert_eq!(
        order,
        [
            "critical",
            "many warnings",
            "one warning",
            "unknown",
            "healthy",
            "healthy too"
        ]
    );
    assert_eq!(sets[0].line, "2 clusters · 1 critical, 0 warnings");
    assert_eq!(sets[2].line, "2 clusters · 0 critical, 1 warning");
    assert_eq!(sets[3].line, "2 clusters · 1 of 2 not fully checked");
    assert_eq!(sets[4].line, "2 clusters · no problems");
}

#[test]
fn a_member_read_from_another_server_is_unknown_not_its_problems() {
    let cards = [
        card_of("a", CardState::Live, &[ProblemKind::CrashLoop]),
        card_of("b", CardState::Live, &[]),
    ];
    let moved = ClusterSet::new(
        "moved",
        vec![
            ClusterPin::new("a", "https://elsewhere.example:6443"),
            ClusterPin::new("b", server("b")),
        ],
    )
    .unwrap();
    let sets = ranked(&[moved], &cards);
    assert_eq!(sets[0].problems, 0);
    assert_eq!(sets[0].line, "2 clusters · 1 of 2 not fully checked");
}

#[test]
fn a_member_that_cannot_be_read_never_makes_its_set_healthy() {
    let cards = [
        card_of("a", CardState::Live, &[]),
        card_of("b", CardState::Blocked("sign in".into()), &[]),
    ];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(sets[0].line, "2 clusters · 1 of 2 not fully checked");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

// A Live card whose problems were not judged in full (an unverified kind) is not "no problems".
#[test]
fn a_live_member_not_judged_in_full_is_not_fully_checked() {
    let mut partial = card_of("b", CardState::Live, &[]);
    partial.complete = false;
    let cards = [card_of("a", CardState::Live, &[]), partial];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(sets[0].line, "2 clusters · 1 of 2 not fully checked");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

// covers #1167, UP-85: a saved set's card is drawn as its worst member's card: red for a critical
// problem, amber for a member past its CPU or memory threshold, plain for none.
#[test]
fn a_saved_sets_card_is_drawn_as_its_worst_members_card() {
    use super::super::dashboard::cluster_card::CardTone;
    use flint_core::thresholds::ThresholdLevel;
    let mut hot = card_of("hot", CardState::Live, &[]);
    hot.level = ThresholdLevel::Warning;
    let cards = [
        card_of("ok", CardState::Live, &[]),
        card_of("ok2", CardState::Live, &[]),
        hot,
        card_of("crash", CardState::Live, &[ProblemKind::CrashLoop]),
    ];
    let tone = |members: &[&str]| ranked(&[set("s", members)], &cards)[0].tone;
    assert_eq!(tone(&["ok", "hot"]), CardTone::Warning);
    assert_eq!(tone(&["hot", "crash"]), CardTone::Critical);
    assert_eq!(tone(&["ok", "ok2"]), CardTone::Plain);
}
