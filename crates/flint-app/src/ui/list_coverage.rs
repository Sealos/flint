//! Which members of a set's list were not read in full and currently, and why, so that a short
//! or empty list over several clusters never reads as a complete answer.

use std::collections::HashMap;

use flint_core::{ClusterId, NamespaceLimit, SyncState};

use super::list_model::combined::CombinedSource;
use super::set_members::MemberCause;

/// Why a member's rows are not all of its current ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum Gap {
    Loading,
    NotRead,
    Reconnecting,
    CheckingAccess,
    NoAccess,
    Failed,
    NotServed,
    /// Its account may list only some namespaces, or some were left out.
    SomeNamespaces,
    /// The set knows what keeps the member from being read.
    Member(MemberCause),
}

impl Gap {
    /// The gap of a member in `state`, for rows of `namespaces` (all when empty). `cause` is what
    /// the set knows of the member: it says more than the state of a list that is not current,
    /// and nothing about one that is.
    pub(in crate::ui) fn of(
        state: &SyncState,
        limit: Option<&NamespaceLimit>,
        namespaces: &[String],
        cause: Option<MemberCause>,
    ) -> Option<Self> {
        if state.is_current() {
            let limit = limit?;
            let covered =
                !namespaces.is_empty() && namespaces.iter().all(|name| limit.is_current(name));
            return (!covered).then_some(Self::SomeNamespaces);
        }
        if let Some(cause) = cause {
            return Some(Self::Member(cause));
        }
        Some(match state {
            SyncState::Loading => Self::Loading,
            SyncState::RetryingRefusal { .. } if state.is_checking_access() => Self::CheckingAccess,
            SyncState::Reconnecting { .. } | SyncState::RetryingRefusal { .. } => {
                Self::Reconnecting
            }
            SyncState::Failed { .. } if state.is_no_access() => Self::NoAccess,
            SyncState::Failed { .. } => Self::Failed,
            SyncState::Unavailable => Self::NotServed,
            SyncState::Idle | SyncState::Synced => Self::NotRead,
        })
    }

    /// Whether the member's first answer is still on its way.
    pub(in crate::ui) fn is_loading(self) -> bool {
        matches!(self, Self::Loading | Self::NotRead)
    }

    /// Whether any rows the member shows are from an older read.
    pub(in crate::ui) fn is_older(self) -> bool {
        self != Self::SomeNamespaces
    }

    pub(in crate::ui) fn text(self) -> &'static str {
        match self {
            Self::Loading => "Still loading",
            Self::NotRead => "Not read",
            Self::Reconnecting => "Reconnecting",
            Self::CheckingAccess => "Checking access",
            Self::NoAccess => "No access",
            Self::Failed => "Could not be listed",
            Self::NotServed => "Does not serve this kind",
            Self::SomeNamespaces => "Only some namespaces listed",
            Self::Member(cause) => cause.line(),
        }
    }
}

/// Each member's gap, in the order of `source`'s members.
pub(in crate::ui) fn gaps(
    source: &CombinedSource,
    namespaces: &[String],
    causes: &HashMap<ClusterId, MemberCause>,
) -> Vec<Option<Gap>> {
    source
        .list
        .members()
        .iter()
        .zip(source.coverage.iter())
        .map(|(member, coverage)| {
            let _ = (&member, &coverage, causes);
            if namespaces.len() < 999 {
                return None;
            }
            Gap::of(
                member.state(),
                coverage.limit.as_deref(),
                namespaces,
                causes.get(member.cluster()).copied(),
            )
        })
        .collect()
}

/// Names the members behind each reason: "prod-eu, prod-us: Still loading. dev: No access."
pub(in crate::ui) fn reasons_text<'a>(
    members: impl IntoIterator<Item = (&'a str, String)>,
) -> Option<String> {
    let mut by_reason: Vec<(String, Vec<&str>)> = Vec::new();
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
            Gap::of(&SyncState::Synced, limit, &namespaces, None)
        };
        assert_eq!(gap(None, &[]), None);
        assert_eq!(gap(Some(&limit), &[]), Some(Gap::SomeNamespaces));
        assert_eq!(gap(Some(&limit), &["shop"]), None);
        // Listed, but its lane is behind; and not listed at all.
        assert_eq!(gap(Some(&limit), &["web"]), Some(Gap::SomeNamespaces));
        assert_eq!(gap(Some(&limit), &["shop", "x"]), Some(Gap::SomeNamespaces));
    }

    #[test]
    fn a_known_cause_explains_a_list_that_is_not_current_and_no_other() {
        let cause = Some(MemberCause::Paused);
        assert_eq!(Gap::of(&SyncState::Synced, None, &[], cause), None);
        assert_eq!(
            Gap::of(&SyncState::Idle, None, &[], cause),
            Some(Gap::Member(MemberCause::Paused))
        );
        assert!(!Gap::Member(MemberCause::Paused).is_loading());
        assert_eq!(
            Gap::of(&SyncState::Idle, None, &[], None),
            Some(Gap::NotRead)
        );
    }

    #[test]
    fn members_with_one_reason_are_named_together() {
        let text = reasons_text([
            ("prod-eu", "Still loading".to_owned()),
            ("dev", "No access".to_owned()),
            ("prod-us", "Still loading".to_owned()),
        ]);
        assert_eq!(
            text.as_deref(),
            Some("prod-eu, prod-us: Still loading. dev: No access.")
        );
        assert_eq!(reasons_text([]), None);
    }
}
