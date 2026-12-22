//! Which of the releases listed are problems, as the cluster's problem feed judges them, and the
//! order, filter and counts the Helm releases tab makes of that.

use std::collections::HashSet;
use std::sync::Arc;

use flint_core::alerts::AlertSubject;
use flint_core::helm::HelmRelease;
use flint_core::problems::{HelmIssue, Problem, ProblemKind, ProblemSubject};
use flint_core::telemetry::{KindCheck, TelemetrySnapshot, WatchedKind};

/// The problems of `problems` that are about Helm releases.
pub(super) fn helm_problems(problems: &[Problem]) -> impl Iterator<Item = &Problem> {
    problems
        .iter()
        .filter(|p| matches!(p.id.subject, ProblemSubject::HelmRelease { .. }))
}

/// What the problem feed last said about the cluster's Helm releases.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Feed {
    pub(super) problems: Arc<[Problem]>,
    /// Releases (namespace, name) whose problem a suppression hides.
    pub(super) suppressed: HashSet<(String, String)>,
    /// Both of Helm's record kinds are read now, so a pending release the feed does not name is
    /// not stuck.
    pub(super) judged: bool,
}

impl Feed {
    /// This feed after `snapshot`. What it last knew is kept across a gap in the Helm watch,
    /// but no longer vouches for a release it does not name.
    pub(super) fn next(&self, snapshot: Option<&TelemetrySnapshot>) -> Feed {
        let current = |kind| snapshot.is_some_and(|s| s.kind(kind) == &KindCheck::Current);
        match snapshot {
            Some(snapshot) if current(WatchedKind::HelmSecrets) => Feed {
                problems: helm_problems(&snapshot.problems).cloned().collect(),
                suppressed: snapshot
                    .suppressed
                    .iter()
                    .filter_map(|key| match &key.subject {
                        AlertSubject::HelmRelease { namespace, name } => {
                            Some((namespace.clone(), name.clone()))
                        }
                        _ => None,
                    })
                    .collect(),
                judged: current(WatchedKind::HelmConfigMaps),
            },
            _ => Feed {
                judged: false,
                ..self.clone()
            },
        }
    }

    /// Whether `next` names, or hides, other releases than this feed: the list is read again.
    pub(super) fn names_other_releases(&self, next: &Feed) -> bool {
        self.problems != next.problems || self.suppressed != next.suppressed
    }

    /// The feed's problem with `release`, if it names one.
    pub(super) fn problem(&self, release: &HelmRelease) -> Option<&Problem> {
        helm_problems(&self.problems).find(|p| {
            matches!(&p.id.subject, ProblemSubject::HelmRelease { namespace, name }
                if *namespace == release.namespace && *name == release.name)
        })
    }

    pub(super) fn is_suppressed(&self, release: &HelmRelease) -> bool {
        !self.suppressed.is_empty()
            && self
                .suppressed
                .contains(&(release.namespace.clone(), release.name.clone()))
    }

    /// The names of the releases stuck pending, gathered once for a whole list.
    fn stuck(&self) -> HashSet<(&str, &str)> {
        helm_problems(&self.problems)
            .filter(|p| p.id.kind == ProblemKind::HelmRelease(HelmIssue::StuckPending))
            .filter_map(|p| match &p.id.subject {
                ProblemSubject::HelmRelease { namespace, name } => {
                    Some((namespace.as_str(), name.as_str()))
                }
                _ => None,
            })
            .collect()
    }
}

/// How a release stands, in the order the list shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mark {
    Failed,
    Stuck,
    SuppressedFailed,
    SuppressedStuck,
    /// Pending, with no feed to say whether it is stuck.
    Unchecked,
    /// Pending for less than the threshold.
    Pending,
    Other,
}

impl Mark {
    /// Whether the Problems Only toggle keeps it: everything not known to be no problem.
    pub(super) fn is_problem(self) -> bool {
        self < Mark::Pending
    }

    pub(super) fn is_stuck(self) -> bool {
        matches!(self, Mark::Stuck | Mark::SuppressedStuck)
    }
}

/// Each release's mark, in the order of `releases`.
pub(super) fn marks(releases: &[HelmRelease], feed: &Feed) -> Vec<Mark> {
    let stuck = feed.stuck();
    releases
        .iter()
        .map(|r| match r.status.as_str() {
            "failed" if feed.is_suppressed(r) => Mark::SuppressedFailed,
            "failed" => Mark::Failed,
            "pending-install" | "pending-upgrade" | "pending-rollback" => {
                if stuck.contains(&(r.namespace.as_str(), r.name.as_str())) {
                    Mark::Stuck
                } else if feed.is_suppressed(r) {
                    Mark::SuppressedStuck
                } else if feed.judged {
                    Mark::Pending
                } else {
                    Mark::Unchecked
                }
            }
            _ => Mark::Other,
        })
        .collect()
}

/// The indices of the releases shown: problems first, then as listed, less what the name or
/// namespace filter and Problems Only leave out.
pub(super) fn shown(
    releases: &[HelmRelease],
    marks: &[Mark],
    filter: &str,
    problems_only: bool,
) -> Vec<usize> {
    let filter = filter.trim().to_lowercase();
    let mut shown: Vec<usize> = (0..releases.len())
        .filter(|&ix| !problems_only || marks[ix].is_problem())
        .filter(|&ix| {
            let release = &releases[ix];
            filter.is_empty()
                || release.name.to_lowercase().contains(&filter)
                || release.namespace.to_lowercase().contains(&filter)
        })
        .collect();
    // Stable, so releases of one mark stay in the list's order, as do all that are no problem.
    shown.sort_by_key(|&ix| marks[ix].min(Mark::Pending));
    shown
}

/// What the header adds after the release count: ", 2 failed, 1 stuck".
pub(super) fn problem_counts(marks: &[Mark]) -> String {
    let count = |wanted: fn(Mark) -> bool| marks.iter().filter(|m| wanted(**m)).count();
    let failed = count(|m| matches!(m, Mark::Failed | Mark::SuppressedFailed));
    let stuck = count(Mark::is_stuck);
    let unchecked = count(|m| m == Mark::Unchecked);
    let mut text = String::new();
    if failed > 0 {
        text.push_str(&format!(", {failed} failed"));
    }
    if stuck > 0 {
        text.push_str(&format!(", {stuck} stuck"));
    }
    if unchecked > 0 {
        text.push_str(&format!(", {unchecked} pending not checked"));
    }
    text
}

#[cfg(test)]
mod tests {
    use flint_core::alerts::AlertKey;
    use flint_core::problems::{HelmIssue, ProblemKind};
    use flint_core::telemetry::{Availability, ClusterTelemetry};

    use super::*;
    use crate::ui::helm_view::tests::{helm_problem_of, release_with};

    fn releases() -> Vec<HelmRelease> {
        vec![
            release_with("api", "deployed"),
            release_with("cron", "pending-upgrade"),
            release_with("db", "pending-install"),
            release_with("web", "failed"),
        ]
    }

    #[test]
    fn a_stuck_release_differs_from_one_pending_within_the_threshold() {
        let feed = Feed {
            problems: [helm_problem_of("db", HelmIssue::StuckPending)].into(),
            judged: true,
            ..Feed::default()
        };
        let marks = marks(&releases(), &feed);
        assert_eq!(
            marks,
            [Mark::Other, Mark::Pending, Mark::Stuck, Mark::Failed]
        );
        assert_eq!(shown(&releases(), &marks, "", false), [3, 2, 0, 1]);
        assert_eq!(shown(&releases(), &marks, "", true), [3, 2]);
        assert_eq!(shown(&releases(), &marks, "DB", false), [2]);
        assert_eq!(shown(&releases(), &marks, "demo", false), [3, 2, 0, 1]);
        assert_eq!(problem_counts(&marks), ", 1 failed, 1 stuck");
    }

    #[test]
    fn without_a_feed_a_pending_release_is_not_called_fine() {
        let marks = marks(&releases(), &Feed::default());
        assert_eq!(
            marks,
            [Mark::Other, Mark::Unchecked, Mark::Unchecked, Mark::Failed]
        );
        assert_eq!(shown(&releases(), &marks, "", true), [3, 1, 2]);
        assert_eq!(problem_counts(&marks), ", 1 failed, 2 pending not checked");
    }

    #[test]
    fn a_suppressed_problem_sorts_after_the_open_ones_and_is_still_counted() {
        let feed = Feed {
            problems: [helm_problem_of("db", HelmIssue::StuckPending)].into(),
            suppressed: [
                ("demo".into(), "web".into()),
                ("demo".into(), "cron".into()),
            ]
            .into(),
            judged: true,
        };
        let marks = marks(&releases(), &feed);
        assert_eq!(
            marks,
            [
                Mark::Other,
                Mark::SuppressedStuck,
                Mark::Stuck,
                Mark::SuppressedFailed
            ]
        );
        assert_eq!(shown(&releases(), &marks, "", true), [2, 3, 1]);
        assert_eq!(problem_counts(&marks), ", 1 failed, 2 stuck");
    }

    /// A pass that read Helm's records, finding `problems` and hiding `suppressed`.
    fn pass(problems: Vec<Problem>, suppressed: &[&str]) -> Arc<TelemetrySnapshot> {
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        snapshot.problems = problems.into();
        snapshot.suppressed = suppressed
            .iter()
            .map(|name| AlertKey {
                kind: ProblemKind::HelmRelease(HelmIssue::Failed),
                subject: AlertSubject::HelmRelease {
                    namespace: "demo".into(),
                    name: (*name).into(),
                },
            })
            .collect();
        for (_, check) in &mut snapshot.kinds {
            *check = KindCheck::Current;
        }
        telemetry.snapshot
    }

    #[test]
    fn the_list_is_read_again_only_when_the_releases_named_change() {
        let failed = || vec![helm_problem_of("web", HelmIssue::Failed)];
        let first = Feed::default().next(Some(&pass(failed(), &[])));
        let again =
            |next: Option<&TelemetrySnapshot>| first.names_other_releases(&first.next(next));
        // Losing and recovering telemetry is no change.
        assert!(!again(None));
        assert!(!again(Some(&pass(failed(), &[]))));
        assert!(again(Some(&pass(vec![], &[]))));
        assert!(again(Some(&pass(
            vec![helm_problem_of("web", HelmIssue::StuckPending)],
            &[]
        ))));
        // A release that fails under a suppression is in no problem, only in the hidden ones.
        assert!(again(Some(&pass(failed(), &["api"]))));
    }

    #[test]
    fn a_gap_in_the_watch_keeps_the_problems_and_stops_vouching() {
        let feed = Feed {
            problems: [helm_problem_of("web", HelmIssue::Failed)].into(),
            judged: true,
            ..Feed::default()
        };
        let next = feed.next(None);
        assert!(!next.judged);
        assert_eq!(next.problems, feed.problems);
        assert_eq!(
            next.problems[0].id.kind,
            ProblemKind::HelmRelease(HelmIssue::Failed)
        );
    }
}
