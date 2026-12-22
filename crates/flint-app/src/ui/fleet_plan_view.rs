//! The plan of a fleet action as its confirmation draws it (#1442, #1465, UP-100): a row per
//! cluster, numbered in run order, with its server and only what differs there, which cluster goes
//! first and whether the run pauses after it.
//!
//! What it says is [`Plan`]'s, which is also the dialog's label and title. It starts nothing: the
//! confirmation reads the plan from here, and the run is made to follow it.

// module-tests: fleet_tests.rs

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::cluster_tag::{ClusterMark, mark_chip};
use super::super::confirm;
use super::super::fleet_plan::{Plan, PlanRow, cut_diffs};
use super::super::registry::{self, Bind, OnView, RunFleetFirst, ToggleFleetPause, ViewFleetDiff};
use super::super::write_binding::ConnectionGuard;
use super::{HEADLINE_HEIGHT, open_full_diff};

/// The most the dialog takes besides the rows: its title, pinned target, run order, pause, buttons
/// and the room around them.
const TAKEN: f32 = 380.;

/// The content of a fleet action's confirmation.
pub(in crate::ui) struct FleetPlanView {
    pub(in crate::ui) plan: Plan,
    focus: FocusHandle,
    /// Reads each member's colour tag and protection, for the mark in its row. Display only.
    marks: ConnectionGuard,
    scroll: ScrollHandle,
    scroll_focus: FocusHandle,
    order_scroll: ScrollHandle,
    order_focus: FocusHandle,
    /// Each member's Run First and View Full Diff, by its cluster: focus stays with the cluster.
    buttons: Vec<(String, [FocusHandle; 2])>,
    /// The row whose button had focus when it was drawn last: another one is scrolled into view.
    focused_row: Option<usize>,
}

impl FleetPlanView {
    pub(in crate::ui) fn new(plan: Plan, marks: ConnectionGuard, cx: &mut Context<Self>) -> Self {
        let buttons = plan
            .lines
            .iter()
            .map(|line| (line.cluster.clone(), [cx.focus_handle(), cx.focus_handle()]))
            .collect();
        FleetPlanView {
            buttons,
            focused_row: None,
            order_scroll: ScrollHandle::new(),
            order_focus: cx.focus_handle(),
            plan,
            focus: cx.focus_handle(),
            marks,
            scroll: ScrollHandle::new(),
            scroll_focus: cx.focus_handle(),
        }
    }

    /// Every action of the plan and its handler, for [`Bind`].
    pub(in crate::ui) fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<RunFleetFirst>(|this, action, _, cx| {
            this.plan.put_first(&action.cluster);
            cx.notify();
        })
        .bind::<ToggleFleetPause>(|this, _, _, cx| {
            this.plan.toggle_pause();
            cx.notify();
        })
        .bind::<ViewFleetDiff>(|this, action, window, cx| {
            let cut = cut_diffs(&this.plan.lines);
            if let Some((_, shown, diff)) = cut.iter().find(|d| d.0 == action.cluster) {
                open_full_diff(shown, diff, window, cx);
            }
        })
    }

    /// The focus of `cluster`'s Run First and of its View Full Diff.
    fn focus_of(&self, cluster: &str) -> Option<&[FocusHandle; 2]> {
        let mut buttons = self.buttons.iter();
        buttons.find(|(c, _)| c == cluster).map(|(_, focus)| focus)
    }

    /// Scrolls the row whose button took focus into view, once: scrolling on is the person's.
    fn follow_focus(&mut self, rows: &[PlanRow], window: &Window) {
        let focused = rows.iter().position(|row| {
            self.focus_of(&row.cluster)
                .is_some_and(|focus| focus.iter().any(|f| f.is_focused(window)))
        });
        if focused != self.focused_row
            && let Some(at) = focused
        {
            // The intro comes before the rows.
            self.scroll.scroll_to_item(at + 1);
        }
        self.focused_row = focused;
    }

    fn row(
        &self,
        i: usize,
        row: &PlanRow,
        mark: Option<&ClusterMark>,
        theme: &Theme,
    ) -> AnyElement {
        let warned = row.refused || !row.warnings.is_empty();
        let changed = if row.refused {
            theme.warning
        } else {
            theme.muted_foreground
        };
        let name = match row.place {
            Some(place) => format!("{place}. {}", row.shown),
            None => row.shown.clone(),
        };
        // One left out never runs. The first keeps its button, which then changes nothing, so focus
        // stays on it.
        let orders = self.plan.has_order() && row.place.is_some();
        let goes_first = match row.place {
            Some(1) => "Runs First",
            _ => "Run First",
        };
        let focus = self.focus_of(&row.cluster);
        let button = |name: &str| SharedString::from(format!("{name}-{}", row.cluster));
        v_flex()
            .id(("fleet-plan-row", i))
            .aria_label(row.lines().join("\n"))
            .flex_none()
            .pl_2()
            .border_l_2()
            .border_color(if warned { theme.warning } else { theme.border })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x_2()
                    .child(
                        div()
                            .min_w_0()
                            .when(row.place.is_some(), |el| {
                                el.font_weight(FontWeight::SEMIBOLD)
                            })
                            .child(name),
                    )
                    .children(
                        mark.map(|m| mark_chip(("fleet-plan-mark", i).into(), m, false, theme)),
                    )
                    .when(orders, |el| {
                        el.child(
                            Button::new(button("fleet-run-first"))
                                .xsmall()
                                .label(goes_first)
                                .accessibility_label(format!("{goes_first}: {}", row.shown))
                                .when_some(focus, |button, [first, _]| button.track_focus(first))
                                .on_click(registry::on_click_in(
                                    self.focus.clone(),
                                    RunFleetFirst {
                                        cluster: row.cluster.clone(),
                                    },
                                )),
                        )
                    })
                    .when(row.cut.is_some(), |el| {
                        el.child(
                            Button::new(button("fleet-full-diff"))
                                .xsmall()
                                .label("View Full Diff")
                                .accessibility_label(format!("View Full Diff on {}", row.shown))
                                .when_some(focus, |button, [_, diff]| button.track_focus(diff))
                                .on_click(registry::on_click_in(
                                    self.focus.clone(),
                                    ViewFleetDiff {
                                        cluster: row.cluster.clone(),
                                    },
                                )),
                        )
                    }),
            )
            .children(row.server.as_ref().map(|server| {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Server: {server}"))
            }))
            .when(!row.change.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(changed)
                        .child(row.change.clone()),
                )
            })
            .children(row.warnings.iter().map(|warning| {
                div()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(warning.clone())
            }))
            .children(row.diff.iter().map(|line| {
                div()
                    .pl_2()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(line.clone())
            }))
            .when_some(row.cut.clone(), |el, cut| {
                el.child(div().pl_2().text_xs().child(cut))
            })
            .test_support()
            .into_any_element()
    }
}

impl Render for FleetPlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let marks = self.marks.marks(cx);
        let theme = cx.theme().clone();
        let intro = self.plan.intro().join("\n");
        let order = self.plan.order_text();
        let rows = self.plan.rows();
        self.follow_focus(&rows, window);
        let height = confirm::height_left(window, TAKEN);
        let order_area = confirm::scroll_area(
            "fleet-plan-order-area",
            &self.order_scroll,
            &self.order_focus,
            px(HEADLINE_HEIGHT),
            window,
            cx,
        );
        let area = confirm::scroll_area(
            "fleet-plan-rows",
            &self.scroll,
            &self.scroll_focus,
            height,
            window,
            cx,
        );
        let element = v_flex()
            .id("fleet-plan")
            .track_focus(&self.focus)
            .gap_1()
            .child(
                // In sight however far the rows are scrolled: every cluster it writes.
                order_area.child(
                    div()
                        .id("fleet-plan-order")
                        .aria_label(order.clone())
                        .child(order)
                        .test_support(),
                ),
            )
            .child(
                // Each row is the area's own child, for its scroll handle to find.
                area.flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id("fleet-plan-intro")
                            .flex_none()
                            .aria_label(intro.clone())
                            .child(intro)
                            .test_support(),
                    )
                    .children(rows.iter().enumerate().map(|(i, row)| {
                        let mark = marks
                            .iter()
                            .find(|m| row.place.is_some() && m.cluster == row.cluster);
                        self.row(i, row, mark, &theme)
                    })),
            )
            .when(self.plan.has_order(), |el| {
                el.child(
                    Checkbox::new("fleet-plan-pause")
                        .label("Pause after the first cluster")
                        .checked(self.plan.pauses())
                        .on_click(registry::on_click_in(self.focus.clone(), ToggleFleetPause)),
                )
            });
        Self::bind_actions(OnView::new(element, cx)).into_element()
    }
}
