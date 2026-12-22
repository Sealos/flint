//! The summary lines under Home's title: each count is a link to what it counts.
//!
//! A count of clusters filters Home to those clusters, through the same [`HomeFilter`] as the
//! Watched toolbar, and is counted by the rule that filter applies, so as many clusters show as
//! the count says. A count of problems goes to the first of them. Nothing here connects a
//! cluster, signs in or reads one.

use flint_core::problems::ProblemSeverity;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::alert_center::inbox::suppressions::ShowSuppressed;
use super::dashboard::cross_cluster::CrossClusterProblems;
use super::home::FleetCoverage;
use super::home_table::{CoverageFilter, HomeFilter};
use super::registry::{
    self, FilterHomeCoverage, FilterHomeVersion, FocusHomeCluster, ShowHomeProblems,
};
use super::theme::severity_color;
use super::version_skew::{Skew, VersionFilter};

/// What a count counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Problems(ProblemSeverity),
    Clusters(CoverageFilter),
    /// Problems suppressions hide.
    Suppressed,
}

impl Target {
    /// Names its link by what it counts and not its place, so focus stays with the same count
    /// as others come and go.
    fn link_id(self, line: &str) -> SharedString {
        let what = match self {
            Self::Problems(severity) => severity_word(severity),
            Self::Clusters(filter) => filter.id(),
            Self::Suppressed => "suppressed",
        };
        format!("{line}-{what}").into()
    }
}

/// One count of a summary line. A count of 0 has no target: it is plain text.
pub(super) struct Segment {
    count: usize,
    text: String,
    target: Option<Target>,
    severity: Option<ProblemSeverity>,
}

impl Segment {
    fn new(count: usize, label: &str, target: Target, severity: Option<ProblemSeverity>) -> Self {
        Self {
            count,
            text: format!("{count} {label}"),
            target: (count > 0).then_some(target),
            severity: severity.filter(|_| count > 0),
        }
    }

    fn clusters(coverage: &FleetCoverage, filter: CoverageFilter) -> Self {
        let count = coverage.count(filter);
        let label = match filter {
            CoverageFilter::All => "watched",
            CoverageFilter::Checked => "fully checked",
            CoverageFilter::Partial => "partly checked",
            CoverageFilter::Starting => "starting",
            CoverageFilter::SignIn => super::keep_watching::SIGN_IN_NEEDED,
            CoverageFilter::Unavailable => "unavailable",
            CoverageFilter::Unchecked => "not checked",
        };
        let warns = match filter {
            CoverageFilter::Partial | CoverageFilter::SignIn | CoverageFilter::Unavailable => true,
            // Clusters still starting are no warning.
            CoverageFilter::Unchecked => coverage.sign_in + coverage.unavailable > 0,
            CoverageFilter::All | CoverageFilter::Checked | CoverageFilter::Starting => false,
        };
        Self::new(
            count,
            label,
            Target::Clusters(filter),
            warns.then_some(ProblemSeverity::Warning),
        )
    }
}

/// The members of a large set that are not kept watching, if any. No link: none has a card.
fn not_watched(coverage: &FleetCoverage) -> Option<Segment> {
    let count = coverage.not_watched;
    (count > 0).then(|| Segment {
        count,
        text: format!("{count} not watched"),
        target: None,
        severity: None,
    })
}

/// What stands in the summary's place for a large set of `members` with none kept watching.
pub(super) fn none_watched(members: usize) -> String {
    format!(
        "None of this set's {members} clusters is kept watching, so nothing is known of their \
         health. Keep them watching to see it here."
    )
}

/// "1 critical · 2 warnings · 2 not checked".
pub(super) fn health(coverage: &FleetCoverage, problems: &CrossClusterProblems) -> Vec<Segment> {
    let (critical, warnings) = problems.problem_counts();
    let suppressed = problems.suppressed();
    let problems = |count, label, severity| {
        Segment::new(count, label, Target::Problems(severity), Some(severity))
    };
    let mut segments = vec![
        problems(critical, "critical", ProblemSeverity::Critical),
        problems(
            warnings,
            if warnings == 1 { "warning" } else { "warnings" },
            ProblemSeverity::Warning,
        ),
    ];
    if suppressed > 0 {
        segments.push(Segment::new(
            suppressed,
            "suppressed",
            Target::Suppressed,
            None,
        ));
    }
    if coverage.count(CoverageFilter::Unchecked) > 0 {
        segments.push(Segment::clusters(coverage, CoverageFilter::Unchecked));
    }
    segments.extend(not_watched(coverage));
    segments
}

/// "5 watched · 3 fully checked · 2 sign-in needed".
pub(super) fn coverage(coverage: &FleetCoverage) -> Vec<Segment> {
    [
        CoverageFilter::All,
        CoverageFilter::Checked,
        CoverageFilter::Partial,
        CoverageFilter::Starting,
        CoverageFilter::SignIn,
        CoverageFilter::Unavailable,
    ]
    .into_iter()
    .filter(|&filter| {
        // Of a set with no member watched, "0 fully checked" says nothing.
        (filter == CoverageFilter::Checked && (coverage.watched > 0 || coverage.not_watched == 0))
            || coverage.count(filter) > 0
    })
    .map(|filter| Segment::clusters(coverage, filter))
    .chain(not_watched(coverage))
    .collect()
}

/// The text of a line of counts.
pub(super) fn line(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What a link that filters to `count` clusters says it does.
fn filter_tip(count: usize, active: bool) -> String {
    match (active, count) {
        (true, _) => "Showing only these. Activate again to show every cluster.".to_owned(),
        (false, 1) => "Show only this cluster.".to_owned(),
        (false, count) => format!("Show only these {count} clusters."),
    }
}

/// A link in a summary line. `active`: whether the filter it sets is the one applied, for a link
/// that sets one.
fn link<A: Action>(
    id: impl Into<ElementId>,
    text: String,
    tip: String,
    active: Option<bool>,
    action: A,
) -> Button {
    Button::new(id)
        .small()
        .link()
        .label(text)
        .tooltip(tip)
        .max_w_full()
        .when(active == Some(true), |el| {
            el.underline().font_weight(FontWeight::SEMIBOLD)
        })
        .when_some(active, |el, active| el.toggled(active))
        .on_click(registry::on_click(action))
}

fn row(id: &'static str, label: String, theme: &Theme) -> Stateful<Div> {
    h_flex()
        .id(id)
        .aria_label(label)
        .min_w_0()
        .text_sm()
        .flex_wrap()
        .gap_x_1()
        .text_color(theme.muted_foreground)
}

/// Draws a line of counts. `filter` is the one Home applies now.
pub(super) fn render_counts(
    id: &'static str,
    segments: Vec<Segment>,
    filter: &HomeFilter,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let mut el = row(id, line(&segments), theme);
    for (index, segment) in segments.into_iter().enumerate() {
        if index > 0 {
            el = el.child("·");
        }
        let Segment {
            count,
            text,
            target,
            severity,
        } = segment;
        let button = match target {
            None => {
                el = el.child(text);
                continue;
            }
            Some(target @ Target::Problems(severity)) => link(
                target.link_id(id),
                text,
                format!("Go to the first {} problem.", severity_word(severity)),
                None,
                ShowHomeProblems {
                    severity: severity_word(severity).to_owned(),
                },
            ),
            Some(target @ Target::Suppressed) => link(
                target.link_id(id),
                text,
                "Show what is suppressed in Alerts.".to_owned(),
                None,
                ShowSuppressed,
            ),
            Some(target @ Target::Clusters(CoverageFilter::All)) => link(
                target.link_id(id),
                text,
                "Show every watched cluster.".to_owned(),
                None,
                FilterHomeCoverage {
                    coverage: CoverageFilter::All.id().to_owned(),
                },
            ),
            Some(target @ Target::Clusters(wanted)) => {
                let active = *filter == HomeFilter::by_coverage(wanted);
                link(
                    target.link_id(id),
                    text,
                    filter_tip(count, active),
                    Some(active),
                    FilterHomeCoverage {
                        coverage: wanted.id().to_owned(),
                    },
                )
            }
        };
        el = el.child(button.when_some(severity, |el, severity| {
            el.text_color(severity_color(Some(severity), theme))
        }));
    }
    el.test_support()
}

/// Draws the Kubernetes versions: each version filters to its clusters, and each cluster behind
/// the newest is a link to its card.
pub(super) fn render_versions(
    skew: &Skew,
    filter: &HomeFilter,
    theme: &Theme,
) -> impl IntoElement + use<> {
    const ID: &str = "kubernetes-versions";
    let version_link = |id: String, wanted: VersionFilter, count: usize, text: String| {
        let active = *filter == HomeFilter::by_version(wanted);
        link(
            SharedString::from(id),
            text,
            filter_tip(count, active),
            Some(active),
            FilterHomeVersion {
                version: wanted.id(),
            },
        )
    };
    // The comma stays with the link before it when the line wraps.
    let listed = |button: Button, last: bool| {
        h_flex()
            .min_w_0()
            .max_w_full()
            .child(button)
            .when(!last, |el| el.child(","))
    };
    let mut el = row(ID, skew.line(), theme).child("Kubernetes");
    for (index, &(version, count)) in skew.versions.iter().enumerate() {
        let wanted = VersionFilter::Minor(version);
        let button = version_link(
            format!("{ID}-{}", wanted.id()),
            wanted,
            count,
            format!("{} ({count})", wanted.id()),
        )
        .accessibility_label(format!("{} ({count})", wanted.label()));
        el = el.child(listed(button, index + 1 == skew.versions.len()));
    }
    if !skew.behind.is_empty() {
        el = el.child("·").child(skew.behind_label());
        for (index, (cluster, shown)) in skew.behind.iter().enumerate() {
            let button = link(
                SharedString::from(format!("{ID}-behind-{cluster}")),
                shown.clone(),
                format!("Go to {shown} below."),
                None,
                FocusHomeCluster {
                    cluster: cluster.clone(),
                },
            )
            .accessibility_label(format!("Go to {shown}"));
            el = el.child(listed(button, index + 1 == skew.behind.len()));
        }
    }
    if skew.unread > 0 {
        el = el.child("·").child(version_link(
            format!("{ID}-unread"),
            VersionFilter::Unread,
            skew.unread,
            skew.unread_label(),
        ));
    }
    el.test_support()
}

/// The word a severity is named by in [`ShowHomeProblems`] and shown as.
fn severity_word(severity: ProblemSeverity) -> &'static str {
    match severity {
        ProblemSeverity::Critical => "critical",
        ProblemSeverity::Warning => "warning",
    }
}

/// The severity [`ShowHomeProblems`] names.
pub(super) fn severity_named(word: &str) -> Option<ProblemSeverity> {
    [ProblemSeverity::Critical, ProblemSeverity::Warning]
        .into_iter()
        .find(|&severity| severity_word(severity) == word)
}

#[cfg(test)]
mod tests {
    use flint_core::problems::ProblemSeverity;

    use super::{
        CoverageFilter, CrossClusterProblems, FleetCoverage, Target, coverage, health, line,
        severity_named, severity_word,
    };

    fn fleet() -> FleetCoverage {
        FleetCoverage {
            watched: 7,
            checked: 2,
            partial: 1,
            sign_in: 2,
            sign_in_names: vec![],
            starting: 1,
            unavailable: 1,
            not_watched: 0,
        }
    }

    // Members nobody watches are said to be so, and never as a count of 0 alone.
    #[test]
    fn members_not_watched_are_counted_apart() {
        let part = FleetCoverage {
            watched: 1,
            checked: 1,
            not_watched: 11,
            ..Default::default()
        };
        assert_eq!(
            line(&health(&part, &CrossClusterProblems::default())),
            "0 critical · 0 warnings · 11 not watched"
        );
        let segments = coverage(&part);
        assert_eq!(
            line(&segments),
            "1 watched · 1 fully checked · 11 not watched"
        );
        assert!(segments[2].target.is_none());
        let none = FleetCoverage {
            not_watched: 12,
            ..Default::default()
        };
        assert_eq!(line(&coverage(&none)), "12 not watched");
    }

    // "not checked" is the clusters nothing was read from: one read in part has a count of its
    // own.
    #[test]
    fn not_checked_counts_what_nothing_was_read_from() {
        let segments = health(&fleet(), &CrossClusterProblems::default());
        assert_eq!(line(&segments), "0 critical · 0 warnings · 4 not checked");
        assert_eq!(
            segments[2].target,
            Some(Target::Clusters(CoverageFilter::Unchecked))
        );
        assert_eq!(segments[2].severity, Some(ProblemSeverity::Warning));
        let starting = FleetCoverage {
            watched: 1,
            starting: 1,
            ..Default::default()
        };
        let segments = health(&starting, &CrossClusterProblems::default());
        assert_eq!(segments[2].severity, None, "starting is no warning");
    }

    #[test]
    fn a_count_of_zero_links_to_nothing() {
        let segments = health(&fleet(), &CrossClusterProblems::default());
        assert!(
            segments[..2]
                .iter()
                .all(|s| s.target.is_none() && s.severity.is_none())
        );
        let none_checked = FleetCoverage {
            watched: 1,
            sign_in: 1,
            ..Default::default()
        };
        let segments = coverage(&none_checked);
        assert_eq!(
            line(&segments),
            "1 watched · 0 fully checked · 1 sign-in needed"
        );
        assert_eq!(segments[1].target, None);
        assert!(segments[2].target.is_some());
    }

    #[test]
    fn partly_checked_sign_in_and_unavailable_warn_and_starting_does_not() {
        let segments = coverage(&fleet());
        let warns: Vec<bool> = segments.iter().map(|s| s.severity.is_some()).collect();
        assert_eq!(
            line(&segments),
            "7 watched · 2 fully checked · 1 partly checked · 1 starting · 2 sign-in needed · 1 unavailable"
        );
        assert_eq!(warns, [false, false, true, false, true, true]);
    }

    #[test]
    fn severities_are_named_as_their_action_takes_them() {
        for severity in [ProblemSeverity::Critical, ProblemSeverity::Warning] {
            assert_eq!(severity_named(severity_word(severity)), Some(severity));
        }
        assert_eq!(severity_named("other"), None);
    }
}
