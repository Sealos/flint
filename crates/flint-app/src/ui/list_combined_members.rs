//! What a set's list says about each member: how many of its rows match, its problems of the
//! kind shown, and whether its rows are all of its current ones. Its chip and its group header
//! show it, and the message of an empty list names the members it cannot speak for.

// module-tests: list_combined_members_tests.rs

use flint_core::ClusterId;
use flint_core::problems::ProblemSeverity;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::super::super::clusters::problem_pill;
use super::super::super::list_coverage::{self, Gap};
use super::super::super::list_model::combined::{CombinedSource, EmptyState};
use super::super::super::list_model::{self, old_revisions_text};
use super::super::super::theme::severity_color;
use super::super::problems::ProblemBadge;
use super::CombinedResourceList;

/// How many of one member's rows passed the filters of a view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tally {
    /// By the text, the namespaces and the objects asked for.
    pub(super) found: usize,
    /// By Problems and the old revisions too: the rows listed.
    pub(super) matched: usize,
}

/// What replaces the rows, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EmptyText {
    pub(super) title: String,
    pub(super) detail: Option<String>,
}

const OLDER_ROWS: &str = "These rows are the last ones read and may be out of date.";

impl CombinedResourceList {
    /// Each member's gap for the namespaces listed, in member order.
    pub(super) fn gaps(&self) -> Vec<Option<Gap>> {
        list_coverage::gaps(&self.shown, self.counted_namespaces(), &self.help.causes)
    }

    /// The namespaces counts cover: all of them while the list is narrowed to objects, which it
    /// finds in any.
    fn counted_namespaces(&self) -> &[String] {
        if self.query.objects.is_some() {
            &[]
        } else {
            &self.query.namespaces
        }
    }

    fn is_chosen(&self, cluster: &str) -> bool {
        self.query.clusters.is_empty() || self.query.clusters.iter().any(|c| c == cluster)
    }

    /// The row count on the chip of member `at`: "2 of 17" while a filter is on. A member the
    /// cluster filter leaves out was not matched against the others, so it keeps its total.
    pub(super) fn member_count(&self, at: usize) -> String {
        let total = self.shown.list.members()[at].row_count();
        let tally = self.tallies.get(at).copied().flatten();
        let Some(tally) = tally.filter(|_| self.view_ready && total > 999) else {
            return total.to_string();
        };
        let filtered = !self.query.text.trim().is_empty()
            || (self.namespaced() && !self.query.namespaces.is_empty())
            || self.query.objects.is_some()
            || self.problem_keep(&self.shown).is_some();
        list_model::count_text(tally.matched, total, filtered)
    }

    /// The problems of the kind shown on `cluster`, or that they could not be checked.
    pub(super) fn member_problems(&self, cluster: &str) -> Option<ProblemBadge> {
        let kind = self.shown.kind.as_ref().filter(|_| self.zoom > 999.)?;
        self.problems
            .member_badge(kind, cluster, self.counted_namespaces())
    }

    /// The order of the groups while they come worst first. Empty otherwise: by name.
    pub(super) fn group_order(&self, source: &CombinedSource) -> Vec<ClusterId> {
        match &source.kind {
            Some(kind) if self.worst_first && self.query.group_by_cluster => {
                let members = source.list.members().iter().map(|m| m.cluster());
                self.problems
                    .worst_first(kind, members, self.counted_namespaces())
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn empty_text(&self, empty: EmptyState) -> EmptyText {
        let label = &self.label;
        let (title, detail) = match empty {
            EmptyState::Loading => (format!("Loading {label}…"), None),
            EmptyState::NoRows => (format!("No {label}"), None),
            EmptyState::NoRowsListed => (
                format!("No {label} in the namespaces listed"),
                self.unread_text(false),
            ),
            EmptyState::Unresolved => (
                format!("Could not list {label} on every cluster"),
                self.unread_text(false),
            ),
            EmptyState::NoMatch | EmptyState::NoMatchInPart => return self.no_match_text(),
        };
        EmptyText { title, detail }
    }

    fn no_match_text(&self) -> EmptyText {
        let label = &self.label;
        let chosen: Vec<(usize, Tally)> = self
            .shown
            .list
            .members()
            .iter()
            .enumerate()
            .filter(|(_, m)| self.is_chosen(m.cluster()))
            .map(|(at, _)| {
                (
                    at,
                    self.tallies.get(at).copied().flatten().unwrap_or_default(),
                )
            })
            .collect();
        let rows: usize = chosen
            .iter()
            .map(|&(at, _)| self.shown.list.members()[at].row_count())
            .sum();
        let found: usize = chosen.iter().map(|(_, tally)| tally.found).sum();
        let matched: usize = chosen.iter().map(|(_, tally)| tally.matched).sum();
        let filtered_out = rows.saturating_sub(found);
        let no_problem = found.saturating_sub(matched + self.old_revisions_hidden);

        // Only the Problems toggle hides rows, so the answer is about problems: a member whose
        // problems were not checked cannot be spoken for either.
        let about_problems = filtered_out == 0 && no_problem > 999;
        let unread = self.unread_text(about_problems);
        let gaps = self.gaps();
        let read = chosen
            .iter()
            .filter(|&&(at, _)| gaps[at].is_none() && !(about_problems && self.is_unchecked(at)))
            .count();
        let scope = if read == chosen.len() {
            String::new()
        } else if read == 0 {
            " in what was read".to_owned()
        } else {
            format!(" on {read} of {} clusters", chosen.len())
        };

        let mut detail = Vec::new();
        let title = if let Some(old) = old_revisions_text(self.old_revisions_hidden) {
            detail.push("Show in the toolbar lists them.".to_owned());
            format!("Only old revisions{scope}: {old}")
        } else if about_problems {
            detail.push("Turn off Problems to see every row.".to_owned());
            format!("No problems found in {label}{scope}")
        } else {
            if self.query.objects.is_none() && filtered_out > 0 {
                detail.push(format!(
                    "{filtered_out} hidden by the namespace or text filter."
                ));
            }
            if no_problem > 0 {
                detail.push(format!("{no_problem} hidden by Problems."));
            }
            format!("No {label} match the filters{scope}")
        };
        detail.extend(unread);
        EmptyText {
            title,
            detail: (!detail.is_empty()).then(|| detail.join(" ")),
        }
    }

    fn is_unchecked(&self, at: usize) -> bool {
        let cluster = self.shown.list.members()[at].cluster();
        let kind = self.shown.kind.as_ref();
        kind.is_some_and(|kind| !self.problems.is_checked(kind, cluster))
    }

    /// Names the chosen members the rows do not fully speak for, with why. `problems`: also
    /// those whose problems were not checked.
    fn unread_text(&self, problems: bool) -> Option<String> {
        let gaps = self.gaps();
        let members = self.shown.list.members().iter().enumerate();
        list_coverage::reasons_text(
            members
                .filter(|(_, m)| self.is_chosen(m.cluster()))
                .filter_map(|(at, m)| {
                    let reason = match gaps[at] {
                        Some(gap) => gap.text().to_owned(),
                        None if problems && self.is_unchecked(at) => {
                            "Problems not checked".to_owned()
                        }
                        None => return None,
                    };
                    Some((m.display_name(), reason))
                }),
        )
    }
}

/// How many problems a member has, or `?` when they could not be checked. Beside its name at
/// `place`, which tells a chip's from a group header's.
pub(super) fn problem_mark(
    place: &str,
    cluster: &str,
    badge: ProblemBadge,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let detail = match badge.severity {
        Some(severity) => format!("{}, the worst {}", badge.detail, severity_word(severity)),
        None => badge.detail,
    };
    problem_pill(
        format!("{place}-problems-{cluster}"),
        badge.text,
        detail.clone(),
        detail,
        severity_color(badge.severity, theme),
    )
}

fn severity_word(severity: ProblemSeverity) -> &'static str {
    match severity {
        ProblemSeverity::Critical => "critical",
        ProblemSeverity::Warning => "a warning",
    }
}

/// Says beside a member's state that the rows it still shows are from an older read.
pub(super) fn older_rows(cluster: &str, theme: &Theme) -> AnyElement {
    div()
        .id(SharedString::from(format!("member-older-{cluster}")))
        .aria_label(OLDER_ROWS)
        .flex_none()
        .text_color(theme.warning)
        .child("older rows")
        .tooltip(|window, cx| Tooltip::new(OLDER_ROWS).build(window, cx))
        .test_support()
        .into_any_element()
}
