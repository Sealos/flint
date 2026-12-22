//! Which members of a set's list were not read in full and currently, and why, so that a short
//! or empty list over several clusters never reads as a complete answer.

use flint_core::{NamespaceLimit, SyncState};

use super::list_model::combined::CombinedSource;
use super::set_members::{MemberCause, MemberHelp};

/// Why a member's rows are not all of its current ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum Gap {
    Loading,
    NotRead,
    Reconnecting,
    CheckingAccess,
    NoAccess,
    Failed,
    /// Its discovery cannot say whether it serves the kind, so nothing is listed.
    Unconfirmed,
    /// Its account may list only some namespaces, or some were left out.
    SomeNamespaces,
    /// The set knows what keeps the member from being read.
    Member(MemberCause),
    /// With only problems asked for: they were not checked on it.
    ProblemsUnchecked,
    /// With only problems asked for: it has some, and the list does not hold their rows yet.
    ProblemRowsMissing,
}

impl Gap {
    /// The gap of a member in `state`, for rows of `namespaces` (all when empty). `cause` is what
    /// the set knows of the member: it says more than the state of a list that is not current,
    /// and nothing about one that is. `unconfirmed`: its discovery cannot vouch for the kind. A
    /// member that does not serve the kind has no gap: it holds none of its rows.
    pub(in crate::ui) fn of(
        state: &SyncState,
        limit: Option<&NamespaceLimit>,
        namespaces: &[String],
        cause: Option<MemberCause>,
        unconfirmed: bool,
    ) -> Option<Self> {
        // The state of a list by namespace is that of its worst one, which may not be chosen.
        let covered = limit.is_some_and(|limit| {
            !namespaces.is_empty() && namespaces.iter().all(|name| limit.is_current(name))
        });
        if state.is_current() {
            return (limit.is_some() && !covered).then_some(Self::SomeNamespaces);
        }
        if let Some(cause) = cause {
            return Some(Self::Member(cause));
        }
        if covered {
            return None;
        }
        Some(match state {
            SyncState::Idle | SyncState::Loading | SyncState::Unavailable if unconfirmed => {
                Self::Unconfirmed
            }
            SyncState::Unavailable => return None,
            SyncState::Loading => Self::Loading,
            SyncState::RetryingRefusal { .. } if state.is_checking_access() => Self::CheckingAccess,
            SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {
                Self::Reconnecting
            }
            SyncState::Failed { .. } if state.is_no_access() => Self::NoAccess,
            SyncState::Failed { .. } => Self::Failed,
            SyncState::Idle | SyncState::Synced => Self::NotRead,
        })
    }

    /// Whether the member's rows are still on their way.
    pub(in crate::ui) fn is_loading(self) -> bool {
        matches!(
            self,
            Self::Loading | Self::NotRead | Self::ProblemRowsMissing
        )
    }

    pub(in crate::ui) fn text(self) -> &'static str {
        match self {
            Self::Loading => "Still loading",
            Self::NotRead => "Not read",
            Self::Reconnecting => "Reconnecting",
            Self::CheckingAccess => "Checking access",
            Self::NoAccess => "No access",
            Self::Failed => "Could not be listed",
            Self::Unconfirmed => "Not confirmed to serve this kind",
            Self::SomeNamespaces => "Only some namespaces listed",
            Self::Member(cause) => cause.line(),
            Self::ProblemsUnchecked => "Problems not checked",
            Self::ProblemRowsMissing => "Has problems whose rows are not in the list yet",
        }
    }
}

/// Whether a list in `state` keeps the rows of an earlier read. One that is loading does not:
/// the namespaces it has rows of are current, and others are still to come.
pub(in crate::ui) fn keeps_older_rows(state: &SyncState) -> bool {
    matches!(
        state,
        SyncState::Reconnecting { .. }
            | SyncState::RetryingRefusal { .. }
            | SyncState::Failed { .. }
    )
}

/// Each member's gap, in the order of `source`'s members.
pub(in crate::ui) fn gaps(
    source: &CombinedSource,
    namespaces: &[String],
    help: &MemberHelp,
) -> Vec<Option<Gap>> {
    source
        .list
        .members()
        .iter()
        .zip(source.coverage.iter())
        .map(|(member, coverage)| {
            Gap::of(
                member.state(),
                coverage.limit.as_deref(),
                namespaces,
                help.causes.get(member.cluster()).copied(),
                help.unconfirmed.contains(member.cluster()),
            )
        })
        .collect()
}

/// Names the members behind each reason: "prod-eu, prod-us: Still loading. dev: No access."
pub(in crate::ui) fn reasons_text<'a>(
    members: impl IntoIterator<Item = (&'a str, &'static str)>,
) -> Option<String> {
    let mut by_reason: Vec<(&str, Vec<&str>)> = Vec::new();
    for (name, reason) in members {
        match by_reason.iter_mut().find(|(known, _)| *known == reason) {
            Some((_, names)) => names.push(name),
            None => by_reason.push((reason, vec![name])),
        }
    }
    let sentences: Vec<String> = by_reason
        .iter()
        .map(|(reason, names)| format!("{}: {reason}.", names.join(", ")))
        .collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_current_list_has_a_gap_only_outside_the_namespaces_it_lists() {
        let limit = NamespaceLimit {
            listed: vec!["shop".into(), "web".into()],
            revisions: vec![3, 4],
            current: vec![true, false],
            ..Default::default()
        };
        let gap = |limit: Option<&NamespaceLimit>, namespaces: &[&str]| {
            let namespaces: Vec<String> = namespaces.iter().map(|n| (*n).to_owned()).collect();
            Gap::of(&SyncState::Synced, limit, &namespaces, None, false)
        };
        assert_eq!(gap(None, &[]), None);
        assert_eq!(gap(Some(&limit), &[]), Some(Gap::SomeNamespaces));
        assert_eq!(gap(Some(&limit), &["shop"]), None);
        // Listed, but its lane is behind; and not listed at all.
        assert_eq!(gap(Some(&limit), &["web"]), Some(Gap::SomeNamespaces));
        assert_eq!(gap(Some(&limit), &["shop", "x"]), Some(Gap::SomeNamespaces));
    }

    // Another namespace that is behind says nothing of the ones chosen.
    #[test]
    fn current_chosen_namespaces_have_no_gap_while_another_reconnects() {
        let limit = NamespaceLimit {
            listed: vec!["shop".into(), "web".into()],
            revisions: vec![3, 4],
            current: vec![true, false],
            ..Default::default()
        };
        let state = SyncState::Reconnecting { error: None };
        let gap = |names: &[&str], cause| {
            let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
            Gap::of(&state, Some(&limit), &names, cause, false)
        };
        assert_eq!(gap(&["shop"], None), None);
        assert_eq!(gap(&["shop", "web"], None), Some(Gap::Reconnecting));
        assert_eq!(gap(&[], None), Some(Gap::Reconnecting));
        // What the set knows of the member itself still counts.
        let paused = MemberCause::Paused;
        assert_eq!(gap(&["shop"], Some(paused)), Some(Gap::Member(paused)));
    }

    #[test]
    fn a_known_cause_explains_a_list_that_is_not_current_and_no_other() {
        let cause = Some(MemberCause::Paused);
        assert_eq!(Gap::of(&SyncState::Synced, None, &[], cause, false), None);
        assert_eq!(
            Gap::of(&SyncState::Idle, None, &[], cause, false),
            Some(Gap::Member(MemberCause::Paused))
        );
        assert!(!Gap::Member(MemberCause::Paused).is_loading());
        assert_eq!(
            Gap::of(&SyncState::Idle, None, &[], None, false),
            Some(Gap::NotRead)
        );
    }

    #[test]
    fn a_member_without_the_kind_has_a_gap_only_while_that_is_not_confirmed() {
        let gap = |state: SyncState, unconfirmed| Gap::of(&state, None, &[], None, unconfirmed);
        assert_eq!(gap(SyncState::Unavailable, false), None);
        for state in [SyncState::Unavailable, SyncState::Idle, SyncState::Loading] {
            assert_eq!(gap(state, true), Some(Gap::Unconfirmed));
        }
        assert_eq!(gap(SyncState::Synced, true), None);
        assert!(!Gap::Unconfirmed.is_loading());
    }

    #[test]
    fn only_a_state_that_keeps_an_earlier_read_has_older_rows() {
        assert!(keeps_older_rows(&SyncState::Reconnecting { error: None }));
        // Some namespaces of a limited list are current, others still to come.
        assert!(!keeps_older_rows(&SyncState::Loading));
        assert!(!keeps_older_rows(&SyncState::Synced));
    }

    #[test]
    fn members_with_one_reason_are_named_together() {
        let text = reasons_text([
            ("prod-eu", "Still loading"),
            ("dev", "No access"),
            ("prod-us", "Still loading"),
        ]);
        assert_eq!(
            text.as_deref(),
            Some("prod-eu, prod-us: Still loading. dev: No access.")
        );
        assert_eq!(reasons_text([]), None);
    }
}
