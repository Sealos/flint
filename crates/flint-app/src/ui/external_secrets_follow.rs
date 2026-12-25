//! What became of the refreshes asked for from the External Secrets screen (UP-131), from what the
//! cluster says and nothing else. That a refresh was asked for is known from its write. That the
//! operator synced is known only from the `ExternalSecret`'s own status: a sync later than the one
//! the write found, never because time passed. One not seen to sync within [`FOLLOW_FOR`] is said
//! to be still failing, or not synced; one the screen cannot read now, or did not read again in
//! time, is not known.

use std::time::Duration;

use flint_core::external_secrets::refresh::RefreshTarget;
use flint_core::external_secrets::{ExternalSecret, Readiness, StoreKey};
use flint_core::table::human_duration;
use jiff::{SignedDuration, Timestamp};

/// How long after a refresh was asked for a sync is waited for.
pub const FOLLOW_FOR: SignedDuration = SignedDuration::from_mins(2);
/// How often the screen reads while it waits for one.
pub const FOLLOW_EVERY: Duration = Duration::from_secs(10);
/// How long after a refresh was asked for the read that ends the wait may come: [`FOLLOW_FOR`] and
/// two reads. Without one by then the wait ends all the same, and what came of it is not known.
const GIVE_UP_AFTER: SignedDuration = SignedDuration::from_secs(140);
/// The most refreshes the screen keeps saying the outcome of, beside those still waited for.
const KEPT: usize = 5;

/// What a refresh was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// What failed or was stale behind a store.
    Behind(StoreKey),
    /// One `ExternalSecret`.
    One,
}

/// One `ExternalSecret` whose refresh the cluster stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub target: RefreshTarget,
    /// When its own refresh was written, not when its batch ended.
    pub at: Timestamp,
    /// When it had last synced as the refresh was stored.
    pub before: Option<Timestamp>,
}

/// What the latest list said of a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// It synced after the refresh was asked for. Stays so whatever is read later.
    Synced,
    Failing,
    /// Not failing, and not synced since.
    NotSynced,
    /// Not listed, or another object of the name.
    Gone,
}

fn seen(asked: &Asked, listed: &[ExternalSecret]) -> Seen {
    let target = &asked.target;
    let found = listed.iter().find(|es| {
        es.namespace == target.namespace && es.name == target.name && es.uid == target.uid
    });
    let Some(es) = found else {
        return Seen::Gone;
    };
    let failing = es.ready.is_not_ready() || es.operator_reports_target_missing();
    let synced = matches!(es.ready, Readiness::Ready { .. })
        && match (es.refresh_time, asked.before) {
            (Some(now), Some(before)) => now > before,
            (Some(_), None) => true,
            (None, _) => false,
        };
    match (failing, synced) {
        (true, _) => Seen::Failing,
        (false, true) => Seen::Synced,
        (false, false) => Seen::NotSynced,
    }
}

/// One refresh and what is known of each target.
#[derive(Debug, Clone)]
struct Followed {
    subject: Subject,
    targets: Vec<(Asked, Option<Seen>)>,
    /// When the `ExternalSecret`s were last listed since.
    read_at: Option<Timestamp>,
}

/// How many targets of a refresh are in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub synced: usize,
    /// Asked for, and still waited for.
    pub waiting: usize,
    pub failing: usize,
    pub not_synced: usize,
    pub unknown: usize,
}

impl Tally {
    /// `3 synced since, 1 still failing`.
    pub fn text(self) -> String {
        [
            (self.synced, "synced since"),
            (self.waiting, "waiting for the operator"),
            (self.failing, "still failing"),
            (self.not_synced, "not synced since"),
            (self.unknown, "not known"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

impl Followed {
    /// Whether a list read [`FOLLOW_FOR`] after `asked` or later says what came of it.
    fn has_verdict(&self, asked: &Asked) -> bool {
        self.read_at
            .is_some_and(|read| read.duration_since(asked.at) >= FOLLOW_FOR)
    }

    /// Whether the sync of `asked`, last `seen` so, is still waited for at `now`.
    fn waits_for(&self, asked: &Asked, seen: Option<Seen>, now: Timestamp) -> bool {
        !matches!(seen, Some(Seen::Synced | Seen::Gone))
            && !self.has_verdict(asked)
            && now.duration_since(asked.at) < GIVE_UP_AFTER
    }

    fn waits(&self, now: Timestamp) -> bool {
        self.targets
            .iter()
            .any(|(asked, seen)| self.waits_for(asked, *seen, now))
    }

    fn tally(&self, now: Timestamp, readable: bool) -> Tally {
        let mut tally = Tally::default();
        for (asked, seen) in &self.targets {
            let count = match seen {
                Some(Seen::Synced) => &mut tally.synced,
                _ if !readable => &mut tally.unknown,
                Some(Seen::Gone) => &mut tally.unknown,
                _ if self.waits_for(asked, *seen, now) => &mut tally.waiting,
                _ if !self.has_verdict(asked) => &mut tally.unknown,
                Some(Seen::Failing) => &mut tally.failing,
                Some(Seen::NotSynced) => &mut tally.not_synced,
                None => &mut tally.unknown,
            };
            *count += 1;
        }
        tally
    }
}

/// One refresh as the screen says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub text: String,
    pub tally: Tally,
}

/// The refreshes asked for from one screen, newest first. Kept with the open screen only.
#[derive(Debug, Default)]
pub struct Follows(Vec<Followed>);

impl Follows {
    /// Follows a refresh at `now`. A target asked for more than once is followed from the request
    /// written last, whichever refresh ended last; what became of the others stays.
    pub fn add(&mut self, subject: Subject, mut targets: Vec<Asked>, now: Timestamp) {
        for followed in &mut self.0 {
            followed.targets.retain(|(asked, _)| {
                let again = targets.iter().position(|new| new.target == asked.target);
                match again {
                    Some(at) if targets[at].at < asked.at => {
                        targets.swap_remove(at);
                        true
                    }
                    Some(_) => false,
                    None => true,
                }
            });
        }
        self.0.retain(|followed| !followed.targets.is_empty());
        if targets.is_empty() {
            return;
        }
        self.0.insert(
            0,
            Followed {
                subject,
                targets: targets.into_iter().map(|asked| (asked, None)).collect(),
                read_at: None,
            },
        );
        while self.0.len() > KEPT
            && let Some(ended) = self.0.iter().rposition(|followed| !followed.waits(now))
        {
            self.0.remove(ended);
        }
    }

    /// Takes `listed`, every `ExternalSecret` as read at `at`.
    pub fn read(&mut self, listed: &[ExternalSecret], at: Timestamp) {
        for followed in &mut self.0 {
            followed.read_at = Some(at);
            for (asked, seen_before) in &mut followed.targets {
                if *seen_before != Some(Seen::Synced) {
                    *seen_before = Some(seen(asked, listed));
                }
            }
        }
    }

    /// Whether a sync is waited for at `now`, so the screen reads more often.
    pub fn waits(&self, now: Timestamp) -> bool {
        self.0.iter().any(|followed| followed.waits(now))
    }

    /// When a refresh of `target`, that very object, was asked for, while its sync is waited for.
    pub fn waited_since(&self, target: &RefreshTarget, now: Timestamp) -> Option<Timestamp> {
        self.0.iter().find_map(|followed| {
            let mut targets = followed.targets.iter();
            targets
                .find(|(asked, seen)| {
                    asked.target == *target && followed.waits_for(asked, *seen, now)
                })
                .map(|(asked, _)| asked.at)
        })
    }

    /// What is known of each refresh at `now`. `readable`: the cluster can be read, and its
    /// `ExternalSecret`s could be listed; else nothing new is known of what had not synced.
    pub fn outcomes(&self, now: Timestamp, readable: bool) -> Vec<Outcome> {
        self.0
            .iter()
            .map(|followed| {
                let what = match (&followed.subject, followed.targets.first()) {
                    (Subject::Behind(store), _) => {
                        format!(
                            "{} behind {} {}",
                            match followed.targets.len() {
                                1 => "1 ExternalSecret".to_owned(),
                                n => format!("{n} ExternalSecrets"),
                            },
                            store.kind().kind(),
                            match store.namespace() {
                                Some(namespace) => format!("{namespace}/{}", store.name),
                                None => store.name.clone(),
                            }
                        )
                    }
                    (Subject::One, Some((asked, _))) => {
                        format!("{}/{}", asked.target.namespace, asked.target.name)
                    }
                    (Subject::One, None) => String::new(),
                };
                let tally = followed.tally(now, readable);
                let last = followed.targets.iter().map(|(asked, _)| asked.at).max();
                let age = last.map_or(0, |at| now.duration_since(at).as_secs().max(0));
                let age = human_duration(age);
                Outcome {
                    text: format!("Refresh of {what} asked for {age} ago: {}.", tally.text()),
                    tally,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + seconds).unwrap()
    }

    fn asked(name: &str, before: Option<i64>) -> Asked {
        Asked {
            target: RefreshTarget {
                namespace: "shop".into(),
                name: name.into(),
                uid: Some(format!("uid-{name}")),
            },
            at: at(0),
            before: before.map(at),
        }
    }

    fn asked_at(name: &str, seconds: i64, before: i64) -> Asked {
        Asked {
            at: at(seconds),
            ..asked(name, Some(before))
        }
    }

    fn behind(store: &str) -> Subject {
        Subject::Behind(StoreKey {
            scope: flint_core::external_secrets::StoreScope::Cluster,
            name: store.into(),
        })
    }

    fn es(name: &str, ready: &str, synced: Option<i64>) -> ExternalSecret {
        ExternalSecret::from_object(&json!({
            "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
            "status": {"refreshTime": synced.map(|s| at(s).to_string()),
                       "conditions": [{"type": "Ready", "status": ready}]},
        }))
        .unwrap()
    }

    fn follow(targets: Vec<Asked>) -> Follows {
        let mut follows = Follows::default();
        follows.add(Subject::One, targets, at(0));
        follows
    }

    /// What is known a moment after the request, or after the limit once a list was read then.
    fn tally(follows: &Follows, readable: bool) -> Tally {
        follows.outcomes(at(30), readable)[0].tally
    }

    // covers UP-131: only a sync later than the one the write found counts, however long ago the
    // refresh was asked for, and only while the resource is ready.
    #[test]
    fn only_its_own_status_says_that_it_synced() {
        let mut follows = follow(vec![
            asked("moved", Some(-60)),
            asked("same", Some(-60)),
            asked("first", None),
            asked("failing", Some(-60)),
        ]);
        let listed = [
            es("moved", "True", Some(5)),
            es("same", "True", Some(-60)),
            es("first", "True", Some(5)),
            es("failing", "False", Some(5)),
        ];
        follows.read(&listed, at(10));
        assert_eq!(
            tally(&follows, true),
            Tally {
                synced: 2,
                waiting: 2,
                ..Tally::default()
            },
            "no list was read after the limit, so the others are still waited for"
        );
        assert!(follows.waits(at(30)));
        follows.read(&listed, at(130));
        assert_eq!(
            tally(&follows, true),
            Tally {
                synced: 2,
                failing: 1,
                not_synced: 1,
                ..Tally::default()
            }
        );
        assert!(!follows.waits(at(130)));
    }

    // covers UP-131: a cluster lost half way says nothing of those not seen to sync, and what was
    // seen stays seen.
    #[test]
    fn a_lost_cluster_leaves_the_rest_unknown() {
        let mut follows = follow(vec![asked("a", Some(-60)), asked("b", Some(-60))]);
        assert_eq!(tally(&follows, false).unknown, 2);
        follows.read(
            &[es("a", "True", Some(5)), es("b", "False", Some(-60))],
            at(10),
        );
        let lost = tally(&follows, false);
        assert_eq!((lost.synced, lost.unknown), (1, 1));
        assert_eq!(
            follows.outcomes(at(70), false)[0].text,
            "Refresh of shop/a asked for 70s ago: 1 synced since, 1 not known."
        );
        // Failing again later does not take back that it synced.
        follows.read(&[es("a", "False", Some(5))], at(20));
        let gone = tally(&follows, true);
        assert_eq!((gone.synced, gone.unknown), (1, 1), "b is not listed");
    }

    // covers UP-131: a target created again under the name is not the one asked for.
    #[test]
    fn another_object_of_the_name_is_not_taken_for_it() {
        let mut follows = follow(vec![asked("a", Some(-60))]);
        let mut other = es("a", "True", Some(5));
        other.uid = Some("uid-other".into());
        follows.read(&[other], at(10));
        assert_eq!(tally(&follows, true).unknown, 1);
        assert!(!follows.waits(at(30)));
        let made_anew = RefreshTarget {
            uid: Some("uid-other".into()),
            ..asked("a", None).target
        };
        let fresh = follow(vec![asked("a", Some(-60))]);
        assert_eq!(fresh.waited_since(&made_anew, at(5)), None);
        assert_eq!(
            fresh.waited_since(&asked("a", None).target, at(5)),
            Some(at(0))
        );
    }

    // covers UP-131: a refresh asked for again is followed from the later request.
    #[test]
    fn a_later_request_takes_the_place_of_the_earlier() {
        let mut follows = follow(vec![asked("a", Some(-60))]);
        follows.read(&[es("a", "True", Some(5))], at(10));
        follows.add(Subject::One, vec![asked_at("a", 20, 5)], at(20));
        assert_eq!(follows.outcomes(at(30), true).len(), 1);
        assert_eq!(tally(&follows, true).waiting, 1);
        assert_eq!(
            follows.waited_since(&asked("a", None).target, at(30)),
            Some(at(20))
        );
    }

    // covers UP-131: the next batch behind a store does not erase what became of the first, and a
    // refresh still waited for is not dropped for being the oldest.
    #[test]
    fn the_next_batch_keeps_what_became_of_the_first() {
        let mut follows = Follows::default();
        let first = vec![asked("a", Some(-60)), asked("b", Some(-60))];
        follows.add(behind("vault"), first, at(0));
        follows.read(&[es("a", "True", Some(5))], at(10));
        let next = vec![asked_at("b", 20, -60), asked_at("c", 20, -60)];
        follows.add(behind("vault"), next, at(20));
        let outcomes = follows.outcomes(at(30), true);
        let tallies: Vec<_> = outcomes
            .iter()
            .map(|outcome| (outcome.tally.synced, outcome.tally.waiting))
            .collect();
        assert_eq!(tallies, [(0, 2), (1, 0)], "only b moved to the later one");

        let mut many = follow(vec![asked("waited", Some(-60))]);
        for n in 0..8 {
            let name = format!("done{n}");
            many.add(Subject::One, vec![asked(&name, Some(-60))], at(1));
            let listed = [es(&name, "True", Some(5)), es("waited", "False", Some(-60))];
            many.read(&listed, at(2));
        }
        assert!(
            many.waited_since(&asked("waited", None).target, at(3))
                .is_some()
        );
        assert_eq!(many.outcomes(at(3), true).len(), KEPT);
    }

    // covers UP-131: the later request is the one written later, not the one whose batch ended
    // last: a sync between the two is no answer to the later one.
    #[test]
    fn a_slow_batch_does_not_take_back_a_later_request() {
        let mut follows = Follows::default();
        follows.add(behind("b"), vec![asked_at("a", 50, 40)], at(51));
        // Written before that, and ended after it.
        let slow = vec![asked_at("a", 10, -60), asked_at("other", 90, -60)];
        follows.add(behind("a"), slow, at(91));
        follows.read(
            &[es("a", "True", Some(40)), es("other", "False", Some(-60))],
            at(95),
        );
        let outcomes = follows.outcomes(at(95), true);
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|outcome| { (outcome.tally.synced, outcome.tally.waiting) == (0, 1) })
        );
        assert_eq!(
            follows.waited_since(&asked("a", None).target, at(95)),
            Some(at(50))
        );
    }

    // covers UP-131: while no list can be read, the wait ends by the clock, and what came of the
    // refresh is not known.
    #[test]
    fn the_wait_ends_without_a_read() {
        let follows = follow(vec![asked("a", Some(-60))]);
        assert!(follows.waits(at(119)));
        assert!(!follows.waits(at(141)));
        assert_eq!(follows.outcomes(at(141), true)[0].tally.unknown, 1);
        assert_eq!(
            follows.waited_since(&asked("a", None).target, at(141)),
            None
        );
    }
}
