//! What a set's list says about each member: how many of its rows match, its problems of the
//! kind shown, and whether its rows are all of its current ones. Its chip and its group header
//! show it, and the message of an empty list names the members it cannot speak for.

// module-tests: list_combined_members_tests.rs

use flint_core::ClusterId;
use flint_core::combined::CombinedQuery;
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
use super::super::problems::{MemberFilter, ProblemBadge, ProblemListKind};
use super::CombinedResourceList;

/// How many of one member's rows passed the filters of a view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tally {
    /// By the text, the namespaces and the objects asked for.
    pub(super) found: usize,
    /// By Problems and the old revisions too: the rows listed.
    pub(super) matched: usize,
}

/// The settings a view was computed with. What is said of the rows shown comes from these, not
/// from settings changed since, whose rows are not there yet.
#[derive(Debug, Default)]
pub(super) struct Applied {
    pub(super) query: CombinedQuery,
    /// What Problems kept, with the problems known then. `None` when it hid nothing.
    pub(super) keep: Option<MemberFilter>,
    /// Per member. `None` for one the cluster filter leaves out.
    pub(super) tallies: Vec<Option<Tally>>,
}

impl Applied {
    fn tally(&self, at: usize) -> Option<Tally> {
        self.tallies.get(at).copied().flatten()
    }
}

/// What replaces the rows, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EmptyText {
    pub(super) title: String,
    pub(super) detail: Option<String>,
}

/// How many rows of the chosen members are not listed, by what hides them.
#[derive(Debug, Clone, Copy, Default)]
struct Hidden {
    by_filters: usize,
    by_problems: usize,
}

const OLDER_ROWS: &str = "These rows are the last ones read and may be out of date.";

impl CombinedResourceList {
    /// Each member's gap for the namespaces listed, in member order.
    pub(super) fn gaps(&self) -> Vec<Option<Gap>> {
        list_coverage::gaps(&self.shown, &self.applied.query.namespaces, &self.help)
    }

    /// The gaps of the message that replaces the rows. With only problems asked for, a member
    /// must also have had its problems checked, and none that its rows lack: the problem feed
    /// can be ahead of the list.
    pub(super) fn message_gaps(&self) -> Vec<Option<Gap>> {
        let mut gaps = self.gaps();
        let query = &self.applied.query;
        // A text filter asks for more than problems, and may be what hides their rows.
        let Some(keep) = self
            .applied
            .keep
            .as_ref()
            .filter(|_| query.text.trim().is_empty())
        else {
            return gaps;
        };
        let about_problems = self.about_problems(self.hidden());
        for (at, gap) in gaps.iter_mut().enumerate() {
            if gap.is_some() || self.applied.tally(at).is_none_or(|tally| tally.matched > 0) {
                continue;
            }
            *gap = match keep.badge(at, &query.namespaces) {
                Some(badge) if badge.severity.is_some() => Some(Gap::ProblemRowsMissing),
                Some(_) if about_problems => Some(Gap::ProblemsUnchecked),
                _ => None,
            };
        }
        gaps
    }

    /// The row count on the chip of member `at`: "2 of 17" while a filter is on. A member the
    /// cluster filter leaves out was not matched against the others, so it keeps its total.
    pub(super) fn member_count(&self, at: usize) -> String {
        let total = self.shown.list.members()[at].row_count();
        let Some(tally) = self.applied.tally(at).filter(|_| self.view_ready) else {
            return total.to_string();
        };
        let query = &self.applied.query;
        let filtered = !query.text.trim().is_empty()
            || (self.namespaced() && !query.namespaces.is_empty())
            || query.objects.is_some()
            || self.applied.keep.is_some();
        list_model::count_text(tally.matched, total, filtered)
    }

    /// The problems of the kind shown on `cluster`, or that they could not be checked.
    pub(super) fn member_problems(&self, cluster: &str) -> Option<ProblemBadge> {
        let kind = self.shown.kind.as_ref()?;
        self.problems
            .member_badge(kind, cluster, &self.applied.query.namespaces)
    }

    /// Whether the problems of `source` decide the order of its groups.
    pub(super) fn orders_by_problems(&self, source: &CombinedSource) -> bool {
        let judged = |kind| ProblemListKind::of(kind).is_some();
        self.worst_first && self.query.group_by_cluster && source.kind.as_ref().is_some_and(judged)
    }

    /// The order of the groups while they come worst first. Empty otherwise: by name.
    pub(super) fn group_order(&self, source: &CombinedSource) -> Vec<ClusterId> {
        match &source.kind {
            Some(kind) if self.orders_by_problems(source) => {
                let members = source.list.members().iter().map(|m| m.cluster());
                // A narrowing to objects finds them in every namespace.
                let namespaces = match self.query.objects {
                    Some(_) => &[][..],
                    None => &self.query.namespaces,
                };
                self.problems.worst_first(kind, members, namespaces)
            }
            _ => Vec::new(),
        }
    }

    /// The kind's name, without the set's that the title ends with: a sentence that counts
    /// clusters would name them twice.
    fn kind_label(&self) -> &str {
        self.label.split(" · ").next().unwrap_or(&self.label)
    }

    pub(super) fn empty_text(&self, empty: EmptyState) -> EmptyText {
        let label = self.kind_label();
        let (title, detail) = match empty {
            EmptyState::Loading => (format!("Loading {label}…"), None),
            EmptyState::NoRows => (format!("No {label}"), None),
            EmptyState::NoRowsListed => (
                format!("No {label} in the namespaces listed"),
                self.unread_text(),
            ),
            EmptyState::Unresolved => (
                format!("Could not list {label} on every cluster"),
                self.unread_text(),
            ),
            EmptyState::NoMatch | EmptyState::NoMatchInPart => return self.no_match_text(),
        };
        EmptyText { title, detail }
    }

    /// What hides the rows of the chosen members, when none is listed.
    fn hidden(&self) -> Hidden {
        let mut hidden = Hidden::default();
        for (at, member) in self.shown.list.members().iter().enumerate() {
            if let Some(tally) = self.applied.tally(at) {
                hidden.by_filters += member.row_count().saturating_sub(tally.found);
                hidden.by_problems += tally.found.saturating_sub(tally.matched);
            }
        }
        // Old revisions pass the filters too, and are counted on their own.
        hidden.by_problems = hidden.by_problems.saturating_sub(self.old_revisions_hidden);
        hidden
    }

    /// Whether only Problems hides rows, so that an empty list says there are no problems. Not
    /// with a text filter, even one that every row passes: the list is then about matches.
    fn about_problems(&self, hidden: Hidden) -> bool {
        self.applied.query.text.trim().is_empty()
            && hidden.by_filters == 0
            && hidden.by_problems > 0
    }

    fn no_match_text(&self) -> EmptyText {
        let label = self.kind_label();
        let hidden = self.hidden();
        let gaps = self.message_gaps();
        let chosen = || (0..gaps.len()).filter(|&at| self.applied.tally(at).is_some());
        let (read, asked) = (
            chosen().filter(|&at| gaps[at].is_none()).count(),
            chosen().count(),
        );
        let scope = if read == asked {
            String::new()
        } else if read == 0 {
            " in what was read".to_owned()
        } else {
            format!(" on {read} of {asked} clusters")
        };

        let mut detail = Vec::new();
        let title = if let Some(old) = old_revisions_text(self.old_revisions_hidden) {
            detail.push("Show in the toolbar lists them.".to_owned());
            format!("Only old revisions{scope}: {old}")
        } else if self.about_problems(hidden) {
            detail.push("Turn off Problems to see every row.".to_owned());
            format!("No problems found in {label}{scope}")
        } else {
            if self.applied.query.objects.is_none() && hidden.by_filters > 0 {
                detail.push(format!(
                    "{} hidden by the namespace or text filter.",
                    hidden.by_filters
                ));
            }
            if hidden.by_problems > 0 {
                detail.push(format!("{} hidden by Problems.", hidden.by_problems));
            }
            format!("No {label} match the filters{scope}")
        };
        detail.extend(self.unread_text());
        EmptyText {
            title,
            detail: (!detail.is_empty()).then(|| detail.join(" ")),
        }
    }

    /// Names the chosen members the message does not speak for, with why.
    fn unread_text(&self) -> Option<String> {
        let gaps = self.message_gaps();
        let members = self.shown.list.members().iter().enumerate();
        list_coverage::reasons_text(
            members
                .filter(|&(at, _)| self.applied.tally(at).is_some())
                .filter_map(|(at, m)| Some((m.display_name(), gaps[at]?.text()))),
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
