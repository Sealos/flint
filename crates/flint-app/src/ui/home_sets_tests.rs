//! The ranking of saved sets on Home: worst member severity first, then problem count, and never
//! healthy on part of the members.

use std::sync::Arc;

use flint_core::cluster_sets::ClusterSet;
use flint_core::dashboard::ProblemCounts;
use flint_core::keep_watching::KeepWatching;
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::settings::ClusterPin;
use flint_core::thresholds::Thresholds;
use jiff::Timestamp;

use super::super::dashboard::cluster_card::{
    CardState, ClusterCard, ClusterRead, WORRY_UNKNOWN, WORRY_WARNING, card,
};
use super::{HomeSet, MemberState, rank};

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
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: None,
            detail: None,
        })
        .collect();
    card.problems = state.counts().then(|| Arc::from(problems));
    card.recount_badge();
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
        cards
            .iter()
            .find(|card| card.cluster == cluster)
            .map_or(MemberState::NotWatched, |card| MemberState::Watched {
                status: KeepWatching::Watching,
                unreachable: false,
                card: Some(card),
                carried: false,
            })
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
    assert_eq!(sets[3].line, "2 clusters · 1 not watched");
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
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
    assert_eq!(sets[0].line, "2 clusters · 1 on another server");
}

#[test]
fn a_member_that_cannot_be_read_never_makes_its_set_healthy() {
    let cards = [
        card_of("a", CardState::Live, &[]),
        card_of("b", CardState::Blocked("sign in".into()), &[]),
    ];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(sets[0].line, "2 clusters · 1 unavailable");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

// A Live card whose problems were not judged in full (an unverified kind) is not "no problems".
#[test]
fn a_live_member_not_judged_in_full_is_not_fully_checked() {
    let mut partial = card_of("b", CardState::Live, &[]);
    partial.complete = false;
    let cards = [card_of("a", CardState::Live, &[]), partial];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(sets[0].line, "2 clusters · 1 partly checked");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

#[test]
fn an_all_unwatched_set_tells_how_to_fix_it() {
    let sets = ranked(&[set("s", &["a", "b"])], &[]);
    assert_eq!(
        sets[0].line,
        "2 clusters · not watched: open it, or keep its clusters watching"
    );
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

#[test]
fn partially_unwatched_set_counts_not_watched_members() {
    let cards = [card_of("a", CardState::Live, &[])];
    let sets = ranked(&[set("s", &["a", "b", "c"])], &cards);
    assert_eq!(sets[0].line, "3 clusters · 2 not watched");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

#[test]
fn starting_members_with_waiting_card_or_no_card_yet_say_starting() {
    let waiting = card_of("a", CardState::Waiting, &[]);
    let sets = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&waiting),
            carried: false,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: None,
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(sets[0].line, "2 clusters · 2 starting");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

// #1261: a member whose card shows values carried from an earlier feed is starting, not checked
// in full, as Home's own count says.
#[test]
fn a_member_with_carried_values_says_starting() {
    let a = card_of("a", CardState::Live, &[]);
    let b = card_of("b", CardState::Live, &[]);
    let sets = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&a),
            carried: true,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&b),
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(sets[0].line, "2 clusters · 1 starting");
    // Its kept connection waiting its turn, or unreachable, with those values shown: starting
    // still, as Home's own line counts it.
    let sets = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: true,
            card: Some(&a),
            carried: true,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&b),
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(sets[0].line, "2 clusters · 1 starting");
}

#[test]
fn sign_in_members_say_needs_or_need_sign_in() {
    let ok = card_of("a", CardState::Live, &[]);
    let blocked = card_of("b", CardState::Blocked("Sign-in needed".into()), &[]);
    let one = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&ok),
            carried: false,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::SignInNeeded,
            unreachable: false,
            card: Some(&blocked),
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(one[0].line, "2 clusters · 1 needs sign-in");
    assert_eq!(one[0].worry, WORRY_UNKNOWN);

    let two = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::SignInNeeded,
            unreachable: false,
            card: None,
            carried: false,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::NeedsConfirming,
            unreachable: false,
            card: None,
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(two[0].line, "2 clusters · 2 need sign-in");
    assert_eq!(two[0].worry, WORRY_UNKNOWN);
}

#[test]
fn paused_unreachable_and_unavailable_members_say_unavailable() {
    let unavail = card_of("c", CardState::Unavailable("offline".into()), &[]);
    let sets = rank(&[set("s", &["a", "b", "c"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Paused,
            unreachable: false,
            card: None,
            carried: false,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: true,
            card: None,
            carried: false,
        },
        "c" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&unavail),
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(sets[0].line, "3 clusters · 3 unavailable");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);
}

#[test]
fn partial_card_says_partly_checked_and_keeps_its_problems() {
    let partial = card_of(
        "b",
        CardState::Partial("nodes could not be read".into()),
        &[ProblemKind::OomKilled],
    );
    let cards = [card_of("a", CardState::Live, &[]), partial];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(
        sets[0].line,
        "2 clusters · 0 critical, 1 warning · 1 partly checked"
    );
    assert_eq!(sets[0].worry, WORRY_WARNING);
}

#[test]
fn mixed_causes_are_listed_in_coverage_order() {
    let sets = rank(&[set("s", &["a", "b"])], |cluster| match cluster {
        "a" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: None,
            carried: false,
        },
        "b" => MemberState::Watched {
            status: KeepWatching::SignInNeeded,
            unreachable: false,
            card: None,
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(sets[0].line, "2 clusters · 1 starting · 1 needs sign-in");
    assert_eq!(sets[0].worry, WORRY_UNKNOWN);

    let partial = card_of("p", CardState::Partial("partial".into()), &[]);
    let moved = card_of("m", CardState::Live, &[]);
    let all_causes = ClusterSet::new(
        "all",
        vec![
            ClusterPin::new("p", server("p")),
            ClusterPin::new("si", server("si")),
            ClusterPin::new("un", server("un")),
            ClusterPin::new("m", "https://elsewhere.example:6443"),
            ClusterPin::new("nw", server("nw")),
        ],
    )
    .unwrap();
    let mixed = rank(&[all_causes], |cluster| match cluster {
        "p" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&partial),
            carried: false,
        },
        "si" => MemberState::Watched {
            status: KeepWatching::SignInNeeded,
            unreachable: false,
            card: None,
            carried: false,
        },
        "un" => MemberState::Watched {
            status: KeepWatching::Paused,
            unreachable: false,
            card: None,
            carried: false,
        },
        "m" => MemberState::Watched {
            status: KeepWatching::Watching,
            unreachable: false,
            card: Some(&moved),
            carried: false,
        },
        _ => MemberState::NotWatched,
    });
    assert_eq!(
        mixed[0].line,
        "5 clusters · 1 partly checked · 1 needs sign-in · 1 unavailable · 1 on another server · 1 not watched"
    );
    assert_eq!(mixed[0].worry, WORRY_UNKNOWN);
}

#[test]
fn a_saved_set_ignores_warning_events_below_the_members_threshold() {
    use super::super::dashboard::cluster_card::{CardTone, WORRY_NONE};
    use flint_core::dashboard::ProblemCategory;
    use flint_core::thresholds::ThresholdMetric;

    let limit = Thresholds::default().get(ThresholdMetric::WarningEventsLastHour);
    for (events, worry, tone) in [
        (limit - 1, WORRY_NONE, CardTone::Plain),
        (limit, WORRY_WARNING, CardTone::Warning),
    ] {
        let mut member = card_of("b", CardState::Live, &[]);
        member.counts = ProblemCounts::from_fn(|category| {
            Some(if category == ProblemCategory::WarningEvents {
                events
            } else {
                0
            })
        });
        let cards = [card_of("a", CardState::Live, &[]), member];
        let sets = ranked(&[set("s", &["a", "b"])], &cards);
        assert_eq!((sets[0].worry, sets[0].tone), (worry, tone));
    }
}

#[test]
fn problems_counted_without_listed_problems_says_problems_found_not_yet_listed() {
    let mut counted = card_of("b", CardState::Live, &[]);
    counted.counts = ProblemCounts::from_fn(|_| Some(1));
    let cards = [card_of("a", CardState::Live, &[]), counted];
    let sets = ranked(&[set("s", &["a", "b"])], &cards);
    assert_eq!(sets[0].line, "2 clusters · problems found, not yet listed");
    assert_eq!(sets[0].worry, WORRY_WARNING);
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
