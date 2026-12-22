//! The Details pane of a release: its status and why first, then the rest as labels and values,
//! all of it wrapped, so none of it is cut.

use flint_core::problems::{HelmIssue, ProblemKind};
use flint_core::suppressions::{Scope, Suppression};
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

/// Whether `rule` hides a Helm problem of the release named on `cluster`.
fn hides(rule: &Suppression, cluster: &str, namespace: &str, name: &str) -> bool {
    use flint_core::problems::ProblemSubject::HelmRelease;
    matches!(rule.kind, ProblemKind::HelmRelease(_))
        && rule.cluster == cluster
        && match &rule.scope {
            Scope::Object(HelmRelease {
                namespace: ns,
                name: release,
            }) => ns == namespace && release == name,
            Scope::Namespace(ns) => ns == namespace,
            _ => false,
        }
}

impl HelmView {
    /// What the problem feed says of the selected release: how long it has been a problem, and
    /// whether a suppression hides it.
    fn problem_fields(&self, cx: &App) -> Vec<(&'static str, String)> {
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
            let rule = self
                .core
                .problem_suppressions()
                .into_iter()
                .find(|rule| hides(rule, &self.cluster, &release.namespace, &release.name));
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
        let (_, status) = field(lines.line(0));
        let (_, reason) = field(lines.line(1));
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
                                .aria_label(reason.to_owned())
                                .child(reason.to_owned())
                                .test_support(),
                        )
                    }),
            )
            .children(
                self.problem_fields(cx)
                    .into_iter()
                    .enumerate()
                    .map(|(ix, (label, value))| {
                        row(("helm-detail-problem", ix).into(), label, &value)
                    }),
            )
            .children((2..lines.len()).map(|ix| {
                let (label, value) = field(lines.line(ix));
                row(("helm-detail", ix).into(), label, value)
            }))
            .test_support()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use flint_core::problems::{HelmIssue, ProblemKind, ProblemSubject};
    use flint_core::suppressions::{Scope, Suppression};

    use super::{field, hides, span};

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
    fn a_suppression_is_matched_by_cluster_and_release_or_namespace() {
        let mut rule = Suppression {
            cluster: "dev".into(),
            server: "https://example.invalid".into(),
            kind: ProblemKind::HelmRelease(HelmIssue::Failed),
            scope: Scope::Object(ProblemSubject::HelmRelease {
                namespace: "demo".into(),
                name: "web".into(),
            }),
            reason: "known".into(),
            who: "me".into(),
            expires_at: jiff::Timestamp::MAX,
        };
        assert!(hides(&rule, "dev", "demo", "web"));
        assert!(!hides(&rule, "prod", "demo", "web"));
        assert!(!hides(&rule, "dev", "demo", "api"));
        rule.scope = Scope::Namespace("demo".into());
        assert!(hides(&rule, "dev", "demo", "api"));
        rule.kind = ProblemKind::WorkloadShort;
        assert!(!hides(&rule, "dev", "demo", "api"));
    }
}
