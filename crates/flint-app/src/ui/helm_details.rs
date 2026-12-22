//! The Details pane of a release: its status and why first, then the rest as labels and values,
//! all of it wrapped, so none of it is cut.

use flint_core::helm::HelmRelease;
use flint_core::problems::{HelmIssue, Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::suppressions::Suppression;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{HelmView, Lines, one_line, read_clock, status_color};

/// The labels' column.
const LABEL_WIDTH: f32 = 110.;

/// How long `seconds` is, in its two largest units.
fn span(seconds: i64) -> String {
    match seconds {
        ..=59 => "less than a minute".to_owned(),
        60..3600 => format!("{} min", seconds / 60),
        3600..86400 => format!("{} h {} min", seconds / 3600, seconds / 60 % 60),
        _ => format!("{} d {} h", seconds / 86400, seconds / 3600 % 24),
    }
}

/// A details line, as [`super::details_text`] wrote it.
fn field(line: &str) -> (&str, &str) {
    line.split_once(": ").unwrap_or((line, ""))
}

/// The rule among `rules` that hides the problem of `release`, by core's own match, as the
/// problem its status makes on `cluster` at `server`.
fn rule_for(
    rules: Vec<Suppression>,
    cluster: &str,
    server: &str,
    release: &HelmRelease,
) -> Option<Suppression> {
    let issue = match release.status.as_str() {
        "failed" => HelmIssue::Failed,
        _ => HelmIssue::StuckPending,
    };
    let problem = Problem {
        id: ProblemId {
            cluster: cluster.into(),
            kind: ProblemKind::HelmRelease(issue),
            subject: ProblemSubject::HelmRelease {
                namespace: release.namespace.clone(),
                name: release.name.clone(),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    };
    let now = jiff::Timestamp::now();
    rules
        .into_iter()
        .find(|rule| rule.matches(server, &problem, now))
}

/// The reason's lines, the status it follows and how many lines both take.
fn status_and_reason(lines: &Lines) -> (String, String, usize) {
    let (_, status) = field(lines.line(0));
    let mut reason = field(lines.line(1)).1.to_owned();
    let mut next = 2;
    while let Some(more) = (next < lines.len())
        .then(|| lines.line(next))
        .and_then(|line| line.strip_prefix("  "))
    {
        reason.push('\n');
        reason.push_str(more);
        next += 1;
    }
    (status.to_owned(), reason, next)
}

impl HelmView {
    /// What the problem feed says of the selected release: how long it has been a problem, and
    /// whether a suppression hides it.
    fn problem_fields(&self) -> Vec<(&'static str, String)> {
        let Some(release) = self.selected_release() else {
            return Vec::new();
        };
        if self.needs_reopen() {
            return Vec::new();
        }
        let mut fields = Vec::new();
        // The list's status must still be the one the problem is about.
        if let Some(problem) = self.feed.problem(release)
            && let Some(since) = problem.since
        {
            let at = read_clock(since);
            let ago = span(jiff::Timestamp::now().as_second() - since.as_second());
            match problem.id.kind {
                ProblemKind::HelmRelease(HelmIssue::Failed) if release.status == "failed" => {
                    fields.push(("Failing since", format!("{at} ({ago} ago)")));
                }
                ProblemKind::HelmRelease(HelmIssue::StuckPending)
                    if release.status.starts_with("pending-") =>
                {
                    fields.push(("Pending for", format!("{ago} (since {at})")));
                }
                _ => {}
            }
        }
        if self.feed.is_suppressed(release) {
            let rule = match &self.pin {
                Some(Ok(pin)) => pin.server().and_then(|server| {
                    let rules = self.core.problem_suppressions();
                    rule_for(rules, &self.cluster, server, release)
                }),
                _ => None,
            };
            let mut text = "Hidden from Home and alerts".to_owned();
            if let Some(rule) = rule {
                text.push_str(&format!(
                    " until {}: {}",
                    read_clock(rule.expires_at),
                    one_line(&rule.reason)
                ));
            }
            fields.push(("Suppressed", text));
        }
        fields
    }

    pub(super) fn render_details(&self, lines: &Lines, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (status, reason, first_field) = status_and_reason(lines);
        let status = status.as_str();
        let color = match status {
            "deployed" | "superseded" | "uninstalled" => theme.foreground,
            status => status_color(status, theme),
        };
        let row = |id: ElementId, label: &str, value: &str| {
            h_flex()
                .id(id)
                .flex_none()
                .items_start()
                .gap_2()
                .aria_label(format!("{label}: {value}"))
                .child(
                    div()
                        .flex_none()
                        .w(crate::ui::text_size::at_base(LABEL_WIDTH))
                        .text_color(theme.muted_foreground)
                        .child(label.to_owned()),
                )
                .child(div().flex_1().min_w_0().child(value.to_owned()))
                .test_support()
        };
        v_flex()
            .id("helm-details")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.details_scroll)
            .px_2()
            .py_1()
            .gap_1()
            .text_xs()
            .font_family(theme.mono_font_family.clone())
            .child(
                v_flex()
                    .flex_none()
                    .pb_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_color(color)
                    .child(
                        div()
                            .id("helm-detail-status")
                            .font_weight(FontWeight::SEMIBOLD)
                            .aria_label(format!("Status: {status}"))
                            .child(status.to_owned())
                            .test_support(),
                    )
                    .when(!reason.is_empty(), |el| {
                        el.child(
                            div()
                                .id("helm-detail-reason")
                                .w_full()
                                .aria_label(reason.clone())
                                .child(reason.clone())
                                .test_support(),
                        )
                    }),
            )
            .children(
                self.problem_fields()
                    .into_iter()
                    .enumerate()
                    .map(|(ix, (label, value))| {
                        row(("helm-detail-problem", ix).into(), label, &value)
                    }),
            )
            .children((first_field..lines.len()).map(|ix| {
                let (label, value) = field(lines.line(ix));
                row(("helm-detail", ix).into(), label, value)
            }))
            .test_support()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use flint_core::helm::HelmRelease;
    use flint_core::problems::{HelmIssue, ProblemKind, ProblemSubject};
    use flint_core::suppressions::{Scope, Suppression};

    use super::{field, rule_for, span, status_and_reason};
    use crate::ui::helm_view::{Lines, details_text};

    #[test]
    fn a_span_reads_in_its_two_largest_units() {
        assert_eq!(span(-3), "less than a minute");
        assert_eq!(span(125), "2 min");
        assert_eq!(span(3 * 3600 + 120), "3 h 2 min");
        assert_eq!(span(2 * 86400 + 3600), "2 d 1 h");
    }

    #[test]
    fn a_line_splits_at_its_label_even_when_the_value_holds_a_colon() {
        assert_eq!(
            field("Description: Failed: timed out"),
            ("Description", "Failed: timed out")
        );
        assert_eq!(field("App version: "), ("App version", ""));
    }

    #[test]
    fn a_reason_of_several_lines_is_read_back_whole() {
        let details = flint_core::helm::HelmDetails {
            status: "failed".into(),
            description: "Failed: UPGRADE FAILED:\n  cannot patch: web".into(),
            ..Default::default()
        };
        let lines = Lines::new(details_text(&details));
        let (status, reason, next) = status_and_reason(&lines);
        assert_eq!(status, "failed");
        assert_eq!(reason, "Failed: UPGRADE FAILED:\n  cannot patch: web");
        assert_eq!(field(lines.line(next)).0, "Name");
    }

    #[test]
    fn only_a_rule_for_this_server_and_issue_is_shown() {
        const SERVER: &str = "https://a.example.invalid";
        let release = HelmRelease {
            name: "web".into(),
            namespace: "demo".into(),
            revision: 2,
            status: "failed".into(),
        };
        let rule = |server: &str, issue, reason: &str| Suppression {
            cluster: "dev".into(),
            server: server.into(),
            kind: ProblemKind::HelmRelease(issue),
            scope: Scope::Object(ProblemSubject::HelmRelease {
                namespace: "demo".into(),
                name: "web".into(),
            }),
            reason: reason.into(),
            who: "me".into(),
            expires_at: jiff::Timestamp::MAX,
        };
        let rules = vec![
            rule(
                "https://b.example.invalid",
                HelmIssue::Failed,
                "other server",
            ),
            rule(SERVER, HelmIssue::StuckPending, "other issue"),
            rule(SERVER, HelmIssue::Failed, "this one"),
        ];
        let found = rule_for(rules.clone(), "dev", SERVER, &release).unwrap();
        assert_eq!(found.reason, "this one");
        assert!(rule_for(rules.clone(), "prod", SERVER, &release).is_none());
        assert!(rule_for(rules[..2].to_vec(), "dev", SERVER, &release).is_none());
    }
}
