//! Draws the set's Helm matrix. The release column stays put while the member columns, which
//! share one scroll position, move under Shift-Left, Shift-Right and the trackpad.

// module-tests: set_helm_tests.rs

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::super::cluster_card::CardState;
use super::super::SetDashboardView;
use super::{APP, CHART, Cell, OpenSetHelmRelease, PAGE, Row, error_reason};
use crate::ui::focus::Reveals;
use crate::ui::helm_view::{read_clock, status_color};
use crate::ui::registry::{
    self, CompareSetHelmVersions, NextSetHelmPage, PreviousSetHelmPage, RefreshSetHelm,
    ToggleSetHelmDifferences,
};

const RELEASE_WIDTH: f32 = 180.;
/// The narrowest a member's column gets before the columns scroll.
const MEMBER_MIN_WIDTH: f32 = 128.;
/// The key context the column scrolling keys are bound in, as the registry names it.
const CONTEXT: &str = "SetHelm";

/// The focus of each cell drawn, with its column, for scrolling it into view.
pub(in super::super) type Cells = Vec<(FocusHandle, SharedString, usize)>;

fn release_column() -> Div {
    v_flex().flex_none().w(px(RELEASE_WIDTH)).p_2()
}

/// One member's share of a row. It has no padding of its own: padding would be added to its
/// share, and columns would no longer line up between rows.
fn member_column() -> Div {
    div().flex().flex_1().min_w(px(MEMBER_MIN_WIDTH))
}

/// What a column holds, padded the same whether it is a heading, a button or plain text.
fn member_content() -> Div {
    v_flex().w_full().min_w_0().items_start().text_xs()
}

impl SetDashboardView {
    /// The member's name as its card shows it.
    fn helm_member_name(&self, cluster: &str) -> String {
        self.model
            .card(cluster)
            .map_or_else(|| cluster.to_owned(), |card| card.shown.clone())
    }

    /// Why a member's column does not hold its whole list: a few words, and all that is known.
    fn helm_member_note(&self, cluster: &str) -> Option<(&'static str, String)> {
        if let Some(list) = self.helm.lists.get(cluster) {
            return list
                .partial
                .as_ref()
                .map(|partial| (partial.short, partial.full.clone()));
        }
        if let Some(error) = self.helm.errors.get(cluster) {
            return Some((error_reason(error), error.to_string()));
        }
        let state = self.model.card(cluster).map(|card| &card.state);
        Some(match state {
            Some(CardState::Paused(why)) => ("Paused", why.clone()),
            Some(CardState::Waiting) => (
                "No answer yet",
                "This cluster has not answered yet.".to_owned(),
            ),
            Some(CardState::Unavailable(why)) => ("Cannot be checked", why.clone()),
            Some(CardState::Blocked(why)) => ("Not read", why.clone()),
            _ => ("Not read", "Its releases were not read.".to_owned()),
        })
    }

    fn helm_controls(&self, theme: &Theme) -> Div {
        let matrix = &self.helm;
        let total = matrix.shown().len();
        let start = matrix.page_start(total);
        let read = |at: &str, when: jiff::Timestamp| {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("{at} {}", read_clock(when)))
        };
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Helm releases"),
            )
            .child(
                Button::new("set-helm-refresh")
                    .ghost()
                    .xsmall()
                    .label("Refresh")
                    .tooltip("Read the release lists again. Versions must then be compared again.")
                    .disabled(!matrix.can_refresh())
                    .on_click(registry::on_click(RefreshSetHelm)),
            )
            .when_some(matrix.read_at, |el, at| {
                let text = format!("Read at {}", read_clock(at));
                el.child(
                    read("Read at", at)
                        .id("set-helm-read-at")
                        .aria_label(text)
                        .test_support(),
                )
            })
            .when_some(matrix.versions_read_at, |el, at| {
                el.child(read("Versions read from", at))
            })
            .when(matrix.can_compare(), |el| {
                el.child(
                    Button::new("set-helm-compare")
                        .ghost()
                        .xsmall()
                        .label("Compare Versions")
                        .on_click(registry::on_click(CompareSetHelmVersions)),
                )
            })
            .when(matrix.can_filter(), |el| {
                el.child(
                    Button::new("set-helm-differences")
                        .ghost()
                        .xsmall()
                        .label("Differences Only")
                        .selected(matrix.differences_only)
                        .toggled(matrix.differences_only)
                        .on_click(registry::on_click(ToggleSetHelmDifferences)),
                )
            })
            .when(matrix.has_previous(), |el| {
                el.child(
                    Button::new("set-helm-prev")
                        .ghost()
                        .xsmall()
                        .label("Previous")
                        .on_click(registry::on_click(PreviousSetHelmPage)),
                )
            })
            .when(total > PAGE, |el| {
                el.child(format!(
                    "{}–{} of {total}",
                    start + 1,
                    (start + PAGE).min(total)
                ))
            })
            .when(matrix.has_next(), |el| {
                el.child(
                    Button::new("set-helm-next")
                        .ghost()
                        .xsmall()
                        .label("Next")
                        .on_click(registry::on_click(NextSetHelmPage)),
                )
            })
    }

    /// Why nothing is listed although releases were read, when that is so.
    fn helm_empty_note(&self) -> Option<String> {
        let matrix = &self.helm;
        if matrix.keys.is_empty() {
            return Some(
                if matrix.lists.is_empty() {
                    "Helm releases unavailable"
                } else {
                    "No releases found in readable lists"
                }
                .to_owned(),
            );
        }
        if !matrix.shown().is_empty() {
            return None;
        }
        let total = matrix.keys.len();
        let open = matrix
            .keys
            .iter()
            .filter(|key| !matrix.verdict(key).compared)
            .count();
        Some(if open > 0 {
            format!("No release is known to differ. {open} of {total} are not fully compared.")
        } else if matrix.partial().next().is_some() {
            "No release differs among those listed.".to_owned()
        } else {
            "No release differs.".to_owned()
        })
    }

    fn helm_headings(&self, theme: &Theme) -> impl IntoElement {
        h_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .child(release_column().child("Release / namespace"))
            .child(
                self.helm_strip("set-helm-headings")
                    .children(self.helm.members.iter().map(|(cluster, _)| {
                        let shown = self.helm_member_name(cluster);
                        let note = self.helm_member_note(cluster);
                        member_column().child(
                            member_content()
                                .px_2()
                                .py_1()
                                .id(SharedString::from(format!("set-helm-member-{cluster}")))
                                .child(shown.clone())
                                .when_some(note, |el, (short, full)| {
                                    let tip = full.clone();
                                    el.aria_label(format!("{shown}: {short}. {full}"))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        })
                                        .child(div().text_color(theme.warning).child(short))
                                })
                                .test_support(),
                        )
                    })),
            )
    }

    /// One row's member columns. Every strip tracks the same scroll handle.
    fn helm_strip(&self, id: impl Into<ElementId>) -> Stateful<Div> {
        h_flex()
            .id(id)
            .flex_1()
            .min_w_0()
            .items_start()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.helm.scroll)
    }

    fn helm_cell(
        &self,
        row: &Row,
        cell: &Cell,
        theme: &Theme,
    ) -> (Option<SharedString>, AnyElement) {
        let lines = member_content()
            .whitespace_normal()
            .when(!cell.status.is_empty(), |el| {
                el.child(
                    div()
                        .text_color(status_color(&cell.status, theme))
                        .child(cell.status.clone()),
                )
            })
            .when_some(cell.mark, |el, mark| {
                el.child(div().text_color(theme.warning).child(mark))
            })
            .when_some(cell.note, |el, note| {
                el.child(div().text_color(theme.muted_foreground).child(note))
            });
        let value = |text: &str| {
            if text.is_empty() {
                super::super::super::NO_VALUE.to_owned()
            } else {
                text.to_owned()
            }
        };
        // Each version that is known: a hidden one does not take the other with it.
        let versions: Vec<String> = [("Chart", CHART, &cell.chart), ("App", APP, &cell.app)]
            .into_iter()
            .filter(|(_, field, _)| cell.whole[*field].is_some())
            .map(|(label, _, text)| format!("{label} {}", value(text)))
            .collect();
        let lines = lines.children(versions.clone());
        if !cell.held {
            return (None, lines.px_2().py_1().into_any_element());
        }
        let shown = self.helm_member_name(&cell.cluster);
        let said: Vec<String> = [
            Some(cell.status.clone()),
            cell.mark.map(str::to_owned),
            cell.note.map(str::to_owned),
        ]
        .into_iter()
        .flatten()
        .chain(versions)
        .chain(cell.why.clone())
        .filter(|part| !part.is_empty())
        .collect();
        // Each part after its length, so no two cells share an id whatever the names hold.
        let id = SharedString::from(format!(
            "set-helm-cell-{}:{}-{}:{}-{}",
            cell.cluster.len(),
            cell.cluster,
            row.namespace.len(),
            row.namespace,
            row.name
        ));
        let button = Button::new(id.clone())
            .ghost()
            .compact()
            .w_full()
            .h_auto()
            .px_2()
            .py_1()
            .accessibility_label(format!(
                "Open Helm release {}/{} on {shown}: {}",
                row.namespace,
                row.name,
                said.join(", ")
            ))
            .when_some(cell.why.clone(), |el, why| el.tooltip(why))
            .child(lines)
            .on_click(registry::on_click(OpenSetHelmRelease {
                cluster: cell.cluster.clone(),
                namespace: row.namespace.clone(),
                name: row.name.clone(),
                drawn: Some(self.drawn_feeds),
            }));
        (Some(id), button.into_any_element())
    }

    pub(in super::super) fn render_helm(
        &self,
        reveals: &mut Reveals<'_>,
        cx: &App,
    ) -> (AnyElement, Cells) {
        let theme = cx.theme();
        let matrix = &self.helm;
        let mut cells = Cells::new();
        let mut section = v_flex()
            .id("set-helm")
            .key_context(CONTEXT)
            .flex_none()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(reveals.block("set-helm-controls", self.helm_controls(theme), cx));
        if matrix.loading || matrix.core.is_none() {
            let section = section.child("Loading Helm releases…");
            return (section.into_any_element(), cells);
        }
        let name = |cluster: &str| self.helm_member_name(cluster);
        if let Some(summary) = matrix.summary(name) {
            section = section.child(
                div()
                    .id("set-helm-summary")
                    .aria_label(summary.clone())
                    .text_xs()
                    .child(summary)
                    .test_support(),
            );
        }
        let empty = self.helm_empty_note();
        if empty.is_none() {
            section = section.child(div().text_xs().text_color(theme.muted_foreground).child(
                if matrix.compare {
                    "Drift marks a cell that differs from the most common chart version, app \
                     version and status. With no single most common one, every compared cell is \
                     marked Different. Missing marks a member without a release another has. \
                     Releases the lists show to differ come first."
                } else {
                    "Compare Versions reads each release's record on this page from every \
                     member. Missing marks a member without a release another has. Releases the \
                     lists show to differ come first."
                },
            ));
            let mut table = v_flex()
                .id("set-helm-table")
                .w_full()
                .min_w_0()
                .text_xs()
                .child(self.helm_headings(theme));
            for (at, row) in matrix.rows().iter().enumerate() {
                let mut strip = self.helm_strip(("set-helm-row", at));
                for (column, cell) in row.cells.iter().enumerate() {
                    let marked = cell.mark.is_some();
                    let (focus, content) = self.helm_cell(row, cell, theme);
                    let handle = focus.map(|id| {
                        let handle = reveals.handle(id.clone(), cx);
                        cells.push((handle.clone(), id, column));
                        handle
                    });
                    strip = strip.child(
                        member_column()
                            .id(("set-helm-slot", at * row.cells.len() + column))
                            .when(marked, |el| el.bg(theme.warning.opacity(0.12)))
                            .when_some(handle, |el, handle| el.track_focus(&handle))
                            .child(content)
                            .test_support(),
                    );
                }
                let line = h_flex()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        release_column().child(row.name.clone()).child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(row.namespace.clone()),
                        ),
                    )
                    .child(strip);
                table = table.child(reveals.block(format!("set-helm-row-{at}"), line, cx));
            }
            section = section.child(table.test_support());
        } else {
            // No table to head: the reasons of the members not read stay.
            let notes = matrix.members.iter().filter_map(|(cluster, _)| {
                let (short, full) = self.helm_member_note(cluster)?;
                let text = format!("{}: {short}. {full}", self.helm_member_name(cluster));
                Some(div().text_xs().text_color(theme.warning).child(text))
            });
            section = section.children(notes).children(empty);
        }
        (section.test_support().into_any_element(), cells)
    }

    /// Scrolls the member columns to the cell focus has moved to.
    pub(in super::super) fn reveal_helm_cell(
        &mut self,
        cells: &Cells,
        window: &mut Window,
        cx: &App,
    ) {
        let focused = cells
            .iter()
            .find(|(handle, ..)| handle.contains_focused(window, cx));
        let key = focused.map(|(_, id, _)| id.clone());
        if self.helm.revealed != key {
            self.helm.revealed = key;
            if let Some((.., column)) = focused {
                self.helm.reveal_column(*column);
            }
        }
    }
}
