//! The ranked problem list shared by Home and the set dashboard.

// module-tests: cross_cluster_problems_tests.rs

use std::collections::HashMap;
use std::rc::Rc;

use flint_core::problem_list::{self, ClusterInput};
use flint_core::problems::{ProblemKind, ProblemReason, ProblemSeverity, ProblemSubject};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::{SignedDuration, Timestamp};

use super::super::focus::AfterMove;
use super::super::registry::{self, OpenCrossClusterProblem, OpenObject};
use super::FeedId;
use super::cleaned;
use super::cluster_card::ClusterCard;
use super::overview::{OpenScope, object_label, subject_label, subject_parts};

#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::ui) struct CrossClusterProblems {
    rows: Vec<Row>,
    total: usize,
    covered: usize,
    not_covered: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    open: OpenObject,
    feed: Option<FeedId>,
    cluster: String,
    object: String,
    kind: ProblemKind,
    /// The container a row of a bare pod is about: two of one pod are two rows.
    container: Option<String>,
    /// The row's focus and where it scrolls to, so the keyboard can bring it into view. Set by
    /// [`CrossClusterProblems::with_focus`].
    handle: Option<FocusHandle>,
    severity: ProblemSeverity,
    summary: &'static str,
    reason: Option<&'static str>,
    age: String,
    count: usize,
}

impl Row {
    fn new(row: problem_list::ProblemRow, card: &ClusterCard) -> Self {
        let scope = OpenScope {
            cluster: row.cluster,
            server: (!card.server.is_empty()).then(|| card.server.clone()),
        };
        let (kind, _, namespace, name) = subject_parts(&row.subject);
        let grouped = row.owner.is_some() && row.count > 1;
        let (object, open) = match row.owner {
            Some(owner) if row.count > 1 => {
                let qualifier = if owner.group.is_empty() {
                    "v1"
                } else {
                    &owner.group
                };
                let kind = format!("{}.{qualifier}", owner.kind);
                (
                    object_label(&owner.kind, namespace, &owner.name),
                    scope.object(kind, namespace, &owner.name),
                )
            }
            _ => (
                subject_label(&row.subject),
                scope.object(kind.to_owned(), namespace, name),
            ),
        };
        Self {
            cluster: cleaned(&card.shown),
            object,
            open,
            kind: row.kind,
            container: match (&row.subject, grouped) {
                (ProblemSubject::Container { container, .. }, false) => Some(container.clone()),
                _ => None,
            },
            handle: None,
            feed: card.feed.clone(),
            severity: row.severity,
            summary: row.summary,
            reason: row.reason.map(ProblemReason::as_str),
            age: row.age.map_or_else(|| "Unknown age".to_owned(), age),
            count: row.count,
        }
    }

    fn severity(&self) -> &'static str {
        match self.severity {
            ProblemSeverity::Critical => "Critical",
            ProblemSeverity::Warning => "Warning",
        }
    }

    fn details(&self) -> String {
        let mut text = format!("{} · {} · {}", self.severity(), self.summary, self.age);
        if let Some(reason) = self.reason {
            text.push_str(&format!(" · {reason}"));
        }
        if matches!(self.kind, ProblemKind::ExternalSecrets(..)) && self.count > 0 {
            text.push_str(&format!(" · {} affected", self.count));
        } else if self.count > 1 {
            text.push_str(&format!(" · {} problems", self.count));
        }
        text
    }
}

fn age(age: SignedDuration) -> String {
    let seconds = age.as_secs();
    match seconds {
        ..=0 => "now".to_owned(),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

impl CrossClusterProblems {
    pub fn build<'a>(
        cards: impl IntoIterator<Item = (&'a str, Option<&'a ClusterCard>)>,
        now: Timestamp,
    ) -> Self {
        let cards: HashMap<_, _> = cards.into_iter().collect();
        let inputs = cards.iter().map(|(&cluster, card)| {
            match card.and_then(|card| card.problems.as_deref()) {
                Some(problems) => ClusterInput::Covered { cluster, problems },
                None => ClusterInput::NoData { cluster },
            }
        });
        let list = problem_list::build(inputs, now);
        Self {
            rows: list
                .rows
                .into_iter()
                .map(|row| {
                    let card = cards[row.cluster.as_str()].expect("a row has a card");
                    Row::new(row, card)
                })
                .collect(),
            total: list.total,
            covered: list.covered_clusters,
            not_covered: list.not_covered,
        }
    }

    /// Gives each row the focus handle of the same problem in `previous`, or a new one, so a row
    /// keeps its focus across refreshes.
    pub fn with_focus(mut self, previous: &Self, cx: &mut App) -> Self {
        let old: HashMap<_, _> = previous
            .rows
            .iter()
            .filter_map(|row| Some((row.id(), row.handle.clone()?)))
            .collect();
        for row in &mut self.rows {
            row.handle = Some(
                old.get(&row.id())
                    .cloned()
                    .unwrap_or_else(|| cx.focus_handle()),
            );
        }
        self
    }

    /// The row focus is in, by its handle, if any.
    pub fn focused_row(&self, window: &Window, cx: &App) -> Option<FocusHandle> {
        self.rows
            .iter()
            .filter_map(|row| row.handle.clone())
            .find(|handle| handle.contains_focused(window, cx))
    }

    /// Whether the row `held` (a handle from [`Self::focused_row`] of `previous`) is gone from
    /// this list.
    pub fn dropped_row_held(&self, previous: &Self, held: &FocusHandle) -> bool {
        let now: std::collections::HashSet<_> = self.rows.iter().map(Row::id).collect();
        previous
            .rows
            .iter()
            .any(|row| row.handle.as_ref() == Some(held) && !now.contains(&row.id()))
    }

    /// The focus handle of the `index`th row, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn handle_for_test(&self, index: usize) -> FocusHandle {
        self.rows[index].handle.clone().expect("rows have handles")
    }

    /// The element id of the `index`th row, for tests.
    #[cfg(test)]
    fn row_id(&self, index: usize) -> String {
        self.rows[index].id()
    }

    pub fn contains(&self, action: &OpenCrossClusterProblem) -> bool {
        self.rows.iter().any(|row| {
            row.open == action.object
                && action
                    .feed
                    .as_ref()
                    .is_none_or(|feed| row.feed.as_ref() == Some(feed))
        })
    }

    fn status(&self) -> String {
        if self.rows.len() < self.total {
            format!(
                "Showing {} of {} problem rows.",
                self.rows.len(),
                self.total
            )
        } else if self.total > 0 {
            format!(
                "{} problem {}.",
                self.total,
                if self.total == 1 { "row" } else { "rows" }
            )
        } else if self.covered > 0 {
            "No problems found in available data.".to_owned()
        } else {
            "Problem data is unavailable.".to_owned()
        }
    }

    fn coverage(&self) -> Option<String> {
        (!self.not_covered.is_empty()).then(|| {
            let names: Vec<_> = self.not_covered.iter().map(|name| cleaned(name)).collect();
            format!("Not covered: {}", names.join(", "))
        })
    }

    /// The list, with no scrolling to a row the keyboard reaches.
    #[cfg(test)]
    pub fn render(&self, focus: &FocusHandle, theme: &Theme) -> impl IntoElement {
        self.render_scrolling(focus, &ScrollHandle::new(), theme).0
    }

    /// The list, and what scrolls the row that has focus into view in `scroll`, for the view
    /// to run after Up and Down: they move focus without scrolling.
    pub fn render_scrolling(
        &self,
        focus: &FocusHandle,
        scroll: &ScrollHandle,
        theme: &Theme,
    ) -> (AnyElement, AfterMove) {
        let mut reveal = Vec::new();
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|row| {
                let anchor = ScrollAnchor::for_handle(scroll.clone());
                reveal.extend(row.handle.clone().map(|handle| (handle, anchor.clone())));
                row.render(focus, theme, anchor)
            })
            .collect();
        let reveal: AfterMove = Rc::new(move |window, cx| {
            for (handle, anchor) in &reveal {
                if handle.contains_focused(window, cx) {
                    anchor.scroll_to(window, cx);
                }
            }
        });
        let list = v_flex()
            .id("cross-cluster-problems")
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Problems across clusters"),
            )
            .child(note(
                "cross-cluster-problem-status",
                self.status(),
                theme.muted_foreground,
            ))
            .when_some(self.coverage(), |el, coverage| {
                el.child(note(
                    "cross-cluster-problem-coverage",
                    coverage,
                    theme.warning,
                ))
            })
            .children(rows)
            .test_support()
            .into_any_element();
        (list, reveal)
    }
}

fn note(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_xs()
        .text_color(color)
        .child(text)
        .test_support()
}

impl Row {
    /// The element id, from what the row is about and not its rank, so keyboard focus stays
    /// with the same problem when the list refreshes and never passes to the next one.
    fn id(&self) -> String {
        let open = &self.open;
        let kind = format!("{:?}", self.kind);
        // Each field after its length, so no two rows share an id whatever the names hold.
        let fields = [
            open.cluster.as_deref().unwrap_or_default(),
            &kind,
            &open.kind,
            open.namespace.as_deref().unwrap_or_default(),
            &open.name,
            self.container.as_deref().unwrap_or_default(),
        ];
        let mut id = String::from("cross-cluster-problem");
        for field in fields {
            id.push_str(&format!("-{}:{field}", field.len()));
        }
        id
    }
}

impl Row {
    fn render(&self, focus: &FocusHandle, theme: &Theme, anchor: ScrollAnchor) -> impl IntoElement {
        let details = self.details();
        let color = match self.severity {
            ProblemSeverity::Critical => theme.danger,
            ProblemSeverity::Warning => theme.warning,
        };
        let id = self.id();
        let mut button = Button::new(id.clone());
        if let Some(handle) = &self.handle {
            button = button.track_focus(handle);
        }
        let button = button
            .accessibility_label(format!(
                "Open {} on {}. {details}",
                self.object, self.cluster
            ))
            .ghost()
            .w_full()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .text_xs()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .child(self.cluster.clone()),
                            )
                            .child(div().truncate().child(self.object.clone())),
                    )
                    .child(div().truncate().text_color(color).child(details)),
            )
            .on_click(registry::on_click_in(
                focus.clone(),
                OpenCrossClusterProblem {
                    object: self.open.clone(),
                    feed: self.feed.clone(),
                },
            ));
        div()
            .id(format!("{id}-row"))
            .w_full()
            .anchor_scroll(Some(anchor))
            .child(button)
    }
}

#[cfg(any(test, feature = "automation"))]
impl CrossClusterProblems {
    pub fn view_state(&self) -> super::super::view_state::CrossClusterProblemsState {
        use super::super::view_state::{CrossClusterProblemState, CrossClusterProblemsState};
        CrossClusterProblemsState {
            rows: self
                .rows
                .iter()
                .map(|row| CrossClusterProblemState {
                    id: row.id(),
                    cluster: row
                        .open
                        .cluster
                        .clone()
                        .expect("a problem row names its cluster"),
                    object: row.object.clone(),
                    severity: row.severity(),
                    summary: row.summary,
                    reason: row.reason,
                    age: row.age.clone(),
                    count: row.count,
                })
                .collect(),
            total: self.total,
            not_covered: self.not_covered.clone(),
            status: self.status(),
        }
    }
}

#[cfg(test)]
#[path = "cross_cluster_problems_tests.rs"]
mod tests;
