//! The sections of the dashboard, drawn from its view model.

// module-tests: dashboard_tests.rs

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Selectable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_card::{level_color, sparkline_color};
use super::cross_cluster::{CrossClusterProblems, showing, view_all_label};
use super::overview::{
    CAPACITY_UNKNOWN, CapacityCard, CapacityPanel, InventoryCount, InventoryPanel,
    MAX_PROBLEM_ROWS, NO_PROBLEMS, NO_PROBLEMS_SO_FAR, NodeRow, PROBLEMS_UNKNOWN, ProblemRow,
    ProblemsPanel, suppressed_note, with_suppressed,
};
use super::row_focus::{RowFocus, Section};
use super::sparkline::sparkline_keyboard;
use super::unready::{UnreadyNodes, WHAT_IS_LEFT_OUT};
use super::{
    CopyInstallCommand, DashboardModel, DashboardStatus, DrawnLinks, HistoryRange, INSTALL_HINT,
    INSTALL_NEEDS_RENAME, MAX_WARNING_ROWS, METRICS_WAITING, MetricTile, MetricsPanel, NO_WARNINGS,
    OpenProblemList, OpenShortWorkloads, ProblemList, ProblemLists, ProblemTile, SetHistoryRange,
    ToggleOverviewNodes, ToggleOverviewProblems, WarningRow, WarningsPanel, history_note,
};
use crate::ui::alert_center::inbox::suppressions::show_button;
use crate::ui::focus::Reveals;
use crate::ui::list_model::fit_name;
use crate::ui::list_usage_bar::BarLevel;
use crate::ui::registry;
use flint_core::dashboard::ProblemCategory;
use flint_core::problems::ProblemSeverity;
use flint_core::rollout::RolloutState;

/// The narrowest a tile gets before the row wraps.
const TILE_MIN_WIDTH: f32 = 132.;
const TILE_HEIGHT: f32 = 68.;
const METRIC_MIN_WIDTH: f32 = 220.;
const SPARKLINE_HEIGHT: f32 = 40.;

/// The element id of a problem tile.
pub fn tile_id(tile: &ProblemTile) -> ElementId {
    ("dashboard-tile", tile.category as usize).into()
}

/// The element id of a problem tile's content. It carries the description only when the tile is
/// not a button; a button is named on the control itself.
pub fn tile_content_id(tile: &ProblemTile) -> ElementId {
    ("dashboard-tile-content", tile.category as usize).into()
}

fn section(title: &'static str, theme: &Theme) -> Div {
    v_flex().gap_2().w_full().min_w_0().child(
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(title),
    )
}

fn note(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .aria_label(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
        .test_support()
}

/// The line above the tiles, when something is not fully checked. Its place is kept when there is
/// nothing to say, so the tiles do not move when "Checking this cluster…" goes away.
pub fn status_banner(status: &DashboardStatus, theme: &Theme) -> impl IntoElement {
    let line = match status {
        DashboardStatus::Checked => None,
        DashboardStatus::Starting => {
            Some((super::CHECKING_CLUSTER.to_owned(), theme.muted_foreground))
        }
        DashboardStatus::Partial(text) => Some((text.clone(), theme.warning)),
        DashboardStatus::CannotBeChecked(text) => Some((text.clone(), theme.danger)),
    };
    div()
        .w_full()
        .flex_none()
        .min_h(STATUS_LINE_HEIGHT)
        .when_some(line, |slot, (text, color)| {
            slot.child(note("dashboard-status", text, color))
        })
}

/// One `text_sm` line.
const STATUS_LINE_HEIGHT: Rems = Rems(20. / crate::ui::text_size::BASE);

pub fn problem_tiles(
    tiles: &[ProblemTile],
    lists: &ProblemLists,
    focus: FocusHandle,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    // Tiles beside one whose label wraps are as high.
    let mut row = h_flex().flex_wrap().items_stretch().gap_2().w_full();
    let mut by_kind: &[ProblemList] = &[];
    for tile in tiles.iter().filter(|tile| !tile.hidden()) {
        let drill = lists.get(&tile.category).map(Vec::as_slice);
        let drill = if tile.category == ProblemCategory::ExternalSecrets {
            drill
                .and_then(super::feed::preferred_external_secrets_list)
                .map(std::slice::from_ref)
        } else {
            drill
        };
        if let Some(several @ [_, _, ..]) = drill.filter(|_| tile.opens_list()) {
            by_kind = several;
        }
        row = row.child(
            reveals
                .block(
                    format!("tile-{}", tile.category as usize),
                    problem_tile(tile, drill, focus.clone(), theme),
                    cx,
                )
                .flex_1()
                .min_w(px(TILE_MIN_WIDTH)),
        );
    }
    section("What's wrong", theme)
        .child(row)
        .when(!by_kind.is_empty(), |el| {
            el.child(short_kind_buttons(by_kind, focus, reveals, cx))
        })
}

/// One button per kind, for a tile whose objects no single list can show.
fn short_kind_buttons(
    lists: &[ProblemList],
    focus: FocusHandle,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .flex_wrap()
        .gap_2()
        .children(lists.iter().enumerate().map(|(index, list)| {
            let text = format!("{} {}", list.filter.objects.len(), list.filter.label);
            let button = Button::new(("dashboard-short-kind", index))
                .accessibility_label(format!("Open {text}"))
                .outline()
                .small()
                .label(text)
                .on_click(registry::on_click_in(
                    focus.clone(),
                    OpenShortWorkloads { kind: list.kind },
                ));
            reveals.block(format!("short-{}", list.kind), button, cx)
        }))
}

/// `drill` is the tile's lists, when they have been read.
fn problem_tile(
    tile: &ProblemTile,
    drill: Option<&[ProblemList]>,
    focus: FocusHandle,
    theme: &Theme,
) -> AnyElement {
    let is_button = tile.opens_list() && drill.is_none_or(|lists| lists.len() == 1);
    let body = v_flex()
        .id(tile_content_id(tile))
        .when(!is_button, |el| el.aria_label(tile.description()))
        .items_start()
        .w_full()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .text_xl()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(level_color(tile.level, theme))
                .child(tile.value()),
        )
        .child(
            div()
                .id(SharedString::from(format!("tile-label-{}", tile.label)))
                .w_full()
                // A button's text stays on one line unless told otherwise.
                .whitespace_normal()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(tile.label)
                .test_support(),
        )
        .when(tile.count.is_none(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(tile.missing.tile_note()),
            )
        })
        .test_support();
    if is_button {
        Button::new(tile_id(tile))
            .accessibility_label(tile.description())
            .outline()
            .w_full()
            .h_full()
            .min_h(px(TILE_HEIGHT))
            .py_1()
            .child(body)
            .on_click(registry::on_click_in(
                focus,
                OpenProblemList {
                    category: tile.category,
                },
            ))
            .into_any_element()
    } else {
        div()
            .size_full()
            .min_h(px(TILE_HEIGHT))
            .py_1()
            .px_3()
            .flex()
            .items_center()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(body)
            .into_any_element()
    }
}

pub fn metrics_section(
    panel: &MetricsPanel,
    range: HistoryRange,
    (focus, install_focus): (FocusHandle, &FocusHandle),
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    let body = match panel {
        MetricsPanel::Waiting => note(
            "dashboard-metrics-waiting",
            METRICS_WAITING.to_owned(),
            theme.muted_foreground,
        )
        .into_any_element(),
        MetricsPanel::NotInstalled { install_command } => v_flex()
            .id("dashboard-metrics-hint")
            .aria_label(INSTALL_HINT)
            .gap_1()
            .text_sm()
            .child(div().text_color(theme.muted_foreground).child(INSTALL_HINT))
            .child(match install_command {
                Some(command) => h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .id("dashboard-install-command")
                            .aria_label(command.clone())
                            .flex_1()
                            .min_w_0()
                            .p_2()
                            .rounded(theme.radius)
                            .bg(theme.muted)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .child(command.clone())
                            .test_support(),
                    )
                    .child(
                        reveals.block(
                            "install-copy",
                            Button::new("dashboard-install-copy")
                                .track_focus(install_focus)
                                .outline()
                                .small()
                                .label("Copy")
                                .on_click(registry::on_click_in(focus.clone(), CopyInstallCommand)),
                            cx,
                        ),
                    )
                    .into_any_element(),
                None => div()
                    .id("dashboard-install-rename")
                    .aria_label(INSTALL_NEEDS_RENAME)
                    .child(INSTALL_NEEDS_RENAME)
                    .test_support()
                    .into_any_element(),
            })
            .test_support()
            .into_any_element(),
        MetricsPanel::Tiles {
            cpu,
            memory,
            notice,
        } => v_flex()
            .gap_2()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .children(HistoryRange::ALL.into_iter().map(|choice| {
                        let button = Button::new(choice.name())
                            .accessibility_label(format!(
                                "Show the last {} of CPU and memory history",
                                choice.label()
                            ))
                            .outline()
                            .small()
                            .selected(range == choice)
                            .toggled(range == choice)
                            .label(choice.label())
                            .on_click(registry::on_click_in(
                                focus.clone(),
                                SetHistoryRange { range: choice },
                            ));
                        reveals.block(choice.name(), button, cx)
                    })),
            )
            .when_some(notice.clone(), |el, text| {
                el.child(note("dashboard-metrics-notice", text, theme.warning))
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .w_full()
                    .child(metric_tile("dashboard-cpu", cpu, range, theme, reveals, cx))
                    .child(metric_tile(
                        "dashboard-memory",
                        memory,
                        range,
                        theme,
                        reveals,
                        cx,
                    )),
            )
            .into_any_element(),
    };
    section("CPU and memory history", theme)
        .id("dashboard-history")
        .child(body)
}

fn metric_tile(
    id: &'static str,
    tile: &MetricTile,
    range: HistoryRange,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    let color = level_color(tile.level, theme);
    let line = sparkline_color(tile.level, theme);
    let shape = tile.history(range);
    let span = format!(
        "last {}",
        super::history_span(range.steps().min(tile.kept_steps))
    );
    let chart_label = tile.chart_label(&span);
    let collection = history_note(range.steps(), tile.kept_steps, shape.values());
    // Keep the configured threshold visible even when the guide is outside the plot.
    let threshold = tile
        .threshold
        .map(|_| format!("threshold {}%", tile.threshold_percent));
    v_flex()
        .id(id)
        .aria_label(tile.description())
        .flex_1()
        .min_w(px(METRIC_MIN_WIDTH))
        .p_3()
        .gap_1()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tile.label),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(tile.shown_value().to_owned()),
                ),
        )
        .child(
            h_flex()
                .justify_between()
                .gap_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .id("history-window")
                        .aria_label(span.clone())
                        .child(span)
                        .test_support(),
                )
                .when_some(threshold, |el, threshold| {
                    el.child(
                        div()
                            .id("history-threshold")
                            .aria_label(threshold.clone())
                            .child(threshold)
                            .test_support(),
                    )
                }),
        )
        .child(
            reveals.block(
                id,
                div()
                    .h(px(SPARKLINE_HEIGHT))
                    .w_full()
                    .child(sparkline_keyboard(shape, line, chart_label)),
                cx,
            ),
        )
        .when_some(collection, |el, text| {
            el.child(note("history-note", text, theme.muted_foreground))
        })
        .test_support()
}

/// The individual problems, each opening its object on this cluster.
pub fn problems_section(
    model: &DashboardModel,
    expanded: bool,
    links: &DrawnLinks,
    starting: bool,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    let (panel, actions) = (&model.problems, &model.actions);
    let muted = theme.muted_foreground;
    let body = match panel {
        ProblemsPanel::Unknown => note(
            "dashboard-problems-unknown",
            if starting {
                "Checking individual problems…"
            } else {
                PROBLEMS_UNKNOWN
            }
            .to_owned(),
            muted,
        )
        .into_any_element(),
        ProblemsPanel::Rows {
            rows,
            settling,
            suppressed,
            incomplete,
        } => {
            let empty = with_suppressed(incomplete_or_clear(*incomplete), *suppressed);
            let shown = if expanded {
                rows.len()
            } else {
                rows.len().min(MAX_PROBLEM_ROWS)
            };
            v_flex()
                .w_full()
                .min_w_0()
                .when(rows.is_empty(), |el| {
                    el.child(note("dashboard-problems-empty", empty, muted))
                })
                .children(rows[..shown].iter().enumerate().map(|(index, row)| {
                    let button = problem_row(index, row, actions, links, theme);
                    reveals.block(
                        row.id.clone(),
                        actions.with_row_actions(&row.id, button, &links.focus),
                        cx,
                    )
                }))
                .when(shown < rows.len(), |el| {
                    let text = showing(shown, rows.len());
                    el.child(note("dashboard-problems-more", text, muted))
                })
                .when(rows.len() > MAX_PROBLEM_ROWS, |el| {
                    let focus = links.focus.clone();
                    el.child(
                        reveals.block(
                            "problems-view-all",
                            h_flex().text_color(muted).child(
                                Button::new("dashboard-problems-view-all")
                                    .xsmall()
                                    .ghost()
                                    .label(view_all_label(expanded, rows.len()))
                                    .on_click(registry::on_click_in(focus, ToggleOverviewProblems)),
                            ),
                            cx,
                        ),
                    )
                })
                .when(*settling > 0, |el| {
                    el.child(note(
                        "dashboard-problems-settling",
                        format!("{settling} more may still settle by themselves."),
                        muted,
                    ))
                })
                .when(*suppressed > 0, |el| {
                    let button = show_button("dashboard-problems-show-suppressed");
                    let line = h_flex()
                        .gap_2()
                        // An empty list has said how many already.
                        .when(!rows.is_empty(), |el| {
                            let text = suppressed_note(*suppressed);
                            el.child(note("dashboard-problems-suppressed", text, muted))
                        })
                        .child(button);
                    el.child(reveals.block("problems-suppressed", line, cx))
                })
                .when(*incomplete && !rows.is_empty(), |el| {
                    el.child(note(
                        "dashboard-problems-incomplete",
                        "Some kinds could not be checked, so there may be more.".to_owned(),
                        theme.warning,
                    ))
                })
                .into_any_element()
        }
    };
    section("Problems by severity", theme).child(body)
}

const fn incomplete_or_clear(incomplete: bool) -> &'static str {
    if incomplete {
        NO_PROBLEMS_SO_FAR
    } else {
        NO_PROBLEMS
    }
}

fn problem_row(
    index: usize,
    row: &ProblemRow,
    actions: &CrossClusterProblems,
    links: &DrawnLinks,
    theme: &Theme,
) -> Button {
    let color = crate::ui::theme::severity_color(Some(row.severity), theme);
    let severity = match row.severity {
        ProblemSeverity::Critical => "Critical",
        ProblemSeverity::Warning => "Warning",
    };
    let description = row.description().into_owned();
    let mut button = Button::new(("dashboard-problem", index));
    // The focus is the problem's, so it stays on that one as others rank above it.
    if let Some(handle) = actions.focus_of(&row.id) {
        button = button.track_focus(&handle);
    }
    button
        .accessibility_label(format!("Open {}", row.label()))
        .tooltip(description.clone())
        .ghost()
        .small()
        .w_full()
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .text_xs()
                .child(
                    div()
                        .w(px(56.))
                        .flex_none()
                        .text_color(color)
                        .child(severity),
                )
                .child(
                    div()
                        .w(px(240.))
                        .flex_shrink(1.)
                        .min_w_0()
                        .truncate()
                        .child(row.object.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(description),
                )
                .when_some(row.since.clone(), |el, since| {
                    el.child(
                        div()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(since),
                    )
                }),
        )
        .on_click(links.on_click(
            row.open.clone(),
            DashboardModel::links_object,
            registry::on_click_in(links.focus.clone(), row.open.clone()),
        ))
}

/// What is left of each resource.
pub fn capacity_section(
    panel: &CapacityPanel,
    unready: &UnreadyNodes,
    starting: bool,
    theme: &Theme,
) -> impl IntoElement {
    let body =
        match panel {
            CapacityPanel::Unknown => note(
                "dashboard-capacity-unknown",
                if starting {
                    "Checking capacity…"
                } else {
                    CAPACITY_UNKNOWN
                }
                .to_owned(),
                theme.muted_foreground,
            )
            .into_any_element(),
            CapacityPanel::Known {
                cards, usage_note, ..
            } => v_flex()
                .gap_2()
                .w_full()
                .min_w_0()
                .child(h_flex().flex_wrap().gap_2().w_full().children(
                    cards.iter().enumerate().map(|(index, card)| {
                        let left_out = unready.left_out.as_ref().map(|all| &all[index]);
                        capacity_card(index, card, left_out, theme)
                    }),
                ))
                .when_some(unready.note.clone(), |el, text| {
                    el.child(
                        div()
                            .id("dashboard-unready-hover")
                            .tooltip(|window, cx| Tooltip::new(WHAT_IS_LEFT_OUT).build(window, cx))
                            .child(note("dashboard-unready-note", text, theme.warning)),
                    )
                })
                .when_some(usage_note.clone(), |el, text| {
                    el.child(note("dashboard-usage-note", text, theme.warning))
                })
                .into_any_element(),
        };
    section("Capacity left", theme).child(body)
}

fn capacity_line(label: &'static str, value: String, theme: &Theme) -> impl IntoElement {
    h_flex()
        .justify_between()
        .gap_2()
        .text_xs()
        .child(div().text_color(theme.muted_foreground).child(label))
        .child(div().truncate().child(value))
}

fn capacity_card(
    index: usize,
    card: &CapacityCard,
    left_out: Option<&String>,
    theme: &Theme,
) -> impl IntoElement {
    let label = match left_out {
        Some(amount) => format!(
            "{}; what is left leaves out {amount} on cordoned or NotReady nodes",
            card.description()
        ),
        None => card.description(),
    };
    let filled = card
        .requested_percent
        .map_or(0., |p| p.min(100) as f32 / 100.);
    let over = card.requested_percent.is_some_and(|p| p > 100);
    v_flex()
        .id(("dashboard-capacity", index))
        .aria_label(label)
        .flex_1()
        .min_w(px(METRIC_MIN_WIDTH))
        .p_3()
        .gap_1()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(card.label),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{} {}", card.left, card.word)),
                ),
        )
        .child(
            div()
                .relative()
                .my(px(2.))
                .h(px(4.))
                .w_full()
                .rounded(theme.radius)
                .bg(theme.muted)
                .child(
                    div()
                        .h_full()
                        .w(relative(filled))
                        .rounded(theme.radius)
                        .bg(if over {
                            BarLevel::Over
                        } else {
                            BarLevel::Normal
                        }
                        .color(theme)),
                )
                // Live usage as a tick across the bar, apart from the requested fill by its
                // shape as well as its colour.
                .when_some(card.used_percent, |el, used| {
                    el.child(
                        div()
                            .absolute()
                            .left(relative(used.min(100) as f32 / 100.))
                            .top(px(-2.))
                            .h(px(8.))
                            .w(px(2.))
                            .bg(level_color(card.used_level, theme)),
                    )
                }),
        )
        .child(capacity_line(
            "Allocatable",
            card.allocatable.clone(),
            theme,
        ))
        .child(capacity_line("Requested", card.requested.clone(), theme))
        .when_some(card.used.clone(), |el, used| {
            el.child(capacity_line("Used now", used, theme))
        })
        .when_some(card.limits.clone(), |el, limits| {
            el.child(capacity_line("Limits", limits, theme))
        })
        .test_support()
}

fn table_cell(text: impl Into<SharedString>) -> Div {
    div().flex_1().min_w_0().truncate().child(text.into())
}

/// The longest node name drawn whole. A longer one is cut in the middle, since cloud node names
/// share their start.
const NODE_NAME_CHARS: usize = 34;
/// The node rows shown until asked for all.
const NODES_SHOWN: usize = 5;

/// The node's name, after why it takes no new pods.
fn node_cell(name: &str, mark: Option<&'static str>, theme: &Theme) -> Div {
    let name = fit_name(name, NODE_NAME_CHARS).unwrap_or_else(|| name.to_owned());
    h_flex()
        .w(relative(0.28))
        .flex_none()
        .min_w_0()
        .gap_1()
        .when_some(mark, |el, mark| {
            el.child(div().flex_none().text_color(theme.warning).child(mark))
        })
        .child(div().min_w_0().truncate().child(name))
}

/// The nodes, most allocated first: the top few and those that take no new pods, until asked
/// for all. `None` without nodes to show.
pub fn nodes_section(
    model: &DashboardModel,
    focus: &RowFocus,
    expanded: bool,
    links: &DrawnLinks,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> Option<Div> {
    let unready = &model.unready;
    let CapacityPanel::Known {
        rows, total_nodes, ..
    } = &model.capacity
    else {
        return None;
    };
    if rows.is_empty() {
        return None;
    }
    let shown: Vec<(usize, &NodeRow)> = rows
        .iter()
        .enumerate()
        .filter(|(index, row)| {
            expanded || *index < NODES_SHOWN || unready.marks.contains_key(&row.name)
        })
        .collect();
    let drawn = shown.len();
    let more = rows.len() > NODES_SHOWN && (expanded || drawn < rows.len());
    let header = h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .px_2()
        .h(crate::ui::text_size::at_base(24.))
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(node_cell("Node", None, theme))
        .child(table_cell("CPU requested"))
        .child(table_cell("Memory requested"))
        .child(table_cell("Pods"))
        .child(table_cell("CPU used"))
        .child(table_cell("Memory used"));
    let mut table = v_flex()
        .id("dashboard-allocation")
        .aria_label("Allocation by node, most allocated first")
        .w_full()
        .min_w_0()
        .child(header);
    for (_, row) in shown {
        table = table.child(reveals.block(
            format!("node-{}", row.node),
            node_row(row, unready, focus, links, theme),
            cx,
        ));
    }
    Some(
        section("Nodes", theme)
            .child(table.test_support())
            .when(more, |el| {
                let text = if expanded {
                    format!("Show Top {NODES_SHOWN}")
                } else {
                    if *total_nodes > rows.len() {
                        format!("Show {} Most Allocated", rows.len())
                    } else {
                        format!("Show All {} Nodes", rows.len())
                    }
                };
                let button = Button::new("dashboard-nodes-view-all")
                    .xsmall()
                    .ghost()
                    .label(text)
                    .on_click(registry::on_click_in(
                        links.focus.clone(),
                        ToggleOverviewNodes,
                    ));
                el.child(reveals.block("nodes-view-all", h_flex().child(button), cx))
            })
            .when(drawn < *total_nodes, |el| {
                el.child(note(
                    "dashboard-nodes-more",
                    format!("Showing {drawn} of {total_nodes} nodes."),
                    theme.muted_foreground,
                ))
            }),
    )
}

fn node_row(
    row: &NodeRow,
    unready: &UnreadyNodes,
    focus: &RowFocus,
    links: &DrawnLinks,
    theme: &Theme,
) -> AnyElement {
    let mark = unready.marks.get(&row.name).copied();
    let label = match mark {
        Some(mark) => format!("{}, {mark}", row.label()),
        None => row.label(),
    };
    let cells = h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .h(crate::ui::text_size::at_base(24.))
        .text_xs()
        .child(node_cell(&row.name, mark, theme))
        .child(table_cell(row.cpu_requested.clone()))
        .child(table_cell(row.memory_requested.clone()))
        .child(table_cell(row.pods.clone()))
        .child(table_cell(row.cpu_used.clone()))
        .child(table_cell(row.memory_used.clone()));
    let id = ElementId::Name(format!("dashboard-node-{}", row.node).into());
    let Some(open) = row.open.clone() else {
        return cells
            .id(id)
            .aria_label(label)
            .test_support()
            .into_any_element();
    };
    let mut button = Button::new(id);
    if let Some(handle) = focus.of(Section::Nodes, &row.node) {
        button = button.track_focus(&handle);
    }
    button
        .accessibility_label(label)
        .tooltip(format!("{}\n{}", row.name, row.limits))
        .ghost()
        .small()
        .w_full()
        .child(cells)
        .on_click(links.on_click(
            open.clone(),
            DashboardModel::links_object,
            registry::on_click_in(links.focus.clone(), open),
        ))
        .into_any_element()
}

/// The version, and a count per kind that opens its list.
pub fn inventory_section(
    panel: &InventoryPanel,
    links: &DrawnLinks,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    let version = format!("Kubernetes {}", panel.version);
    section("What's in the cluster", theme)
        .child(note("dashboard-version", version, theme.foreground))
        .child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .w_full()
                .children(panel.counts.iter().enumerate().map(|(index, count)| {
                    reveals.block(
                        format!("inventory-{index}"),
                        inventory_count(index, count, links, theme),
                        cx,
                    )
                })),
        )
}

fn inventory_count(
    index: usize,
    count: &InventoryCount,
    links: &DrawnLinks,
    theme: &Theme,
) -> AnyElement {
    let text = format!("{} {}", count.value(), count.label);
    if count.count.is_some() {
        Button::new(("dashboard-count", index))
            .accessibility_label(format!("Open {}", count.description()))
            .outline()
            .small()
            .label(text)
            .on_click(links.on_click(
                count.open.clone(),
                DashboardModel::links_view,
                registry::on_click_in(links.focus.clone(), count.open.clone()),
            ))
            .into_any_element()
    } else {
        div()
            .id(("dashboard-count-unknown", index))
            .aria_label(count.description())
            .px_2()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(text)
            .test_support()
            .into_any_element()
    }
}

pub fn warnings_section(
    panel: &WarningsPanel,
    focus: &RowFocus,
    links: &DrawnLinks,
    theme: &Theme,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> impl IntoElement {
    let body = match panel {
        WarningsPanel::Unavailable(missing) => note(
            "dashboard-warnings-unavailable",
            missing.activity_note("Warning events"),
            theme.muted_foreground,
        )
        .into_any_element(),
        WarningsPanel::Rows {
            rows,
            total,
            notice,
            loading,
        } => v_flex()
            .w_full()
            .min_w_0()
            .when_some(notice.clone(), |el, text| {
                // Still reading is not a warning: only a source that cannot be read is.
                let color = if *loading {
                    theme.muted_foreground
                } else {
                    theme.warning
                };
                el.child(note("dashboard-warnings-notice", text, color))
            })
            .when(rows.is_empty() && notice.is_none(), |el| {
                el.child(note(
                    "dashboard-warnings-empty",
                    NO_WARNINGS.to_owned(),
                    theme.muted_foreground,
                ))
            })
            .children(rows.iter().map(|row| {
                reveals.block(
                    format!("warning-{}", row.key),
                    warning_row(row, focus, links, theme),
                    cx,
                )
            }))
            .when(*total > MAX_WARNING_ROWS, |el| {
                el.child(note(
                    "dashboard-warnings-more",
                    format!("Showing {} of {total}, newest first.", rows.len()),
                    theme.muted_foreground,
                ))
            })
            .into_any_element(),
    };
    section("Recent activity", theme).child(body)
}

/// A row that opens its object, or plain text when the event names none exactly. Its id follows
/// the event, so keyboard focus stays on it as rows above come and go.
fn warning_row(
    row: &WarningRow,
    focus: &RowFocus,
    links: &DrawnLinks,
    theme: &Theme,
) -> AnyElement {
    let id = ElementId::Name(format!("dashboard-warning-{}", row.key).into());
    let Some(open) = row.open.clone() else {
        let full = row.label();
        return warning_cells(row, theme)
            .id(id)
            .aria_label(row.label())
            .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
            .test_support()
            .into_any_element();
    };
    let mut button = Button::new(id);
    if let Some(handle) = focus.of(Section::Warnings, &row.key) {
        button = button.track_focus(&handle);
    }
    button
        .accessibility_label(format!("Open {}", row.label()))
        .tooltip(row.label())
        .ghost()
        .small()
        .w_full()
        .child(warning_cells(row, theme))
        .on_click(links.on_warning_click(row, open, registry::dispatch_in))
        .into_any_element()
}

fn warning_cells(row: &WarningRow, theme: &Theme) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .h(crate::ui::text_size::at_base(24.))
        .gap_3()
        .text_xs()
        .child(
            div()
                .w(crate::ui::text_size::at_base(36.))
                .flex_none()
                .text_color(theme.muted_foreground)
                .child(row.age.clone()),
        )
        .child(
            div()
                // Wide enough for Flint's own rollout labels at any text size.
                .w(crate::ui::text_size::at_base(160.))
                .flex_none()
                .truncate()
                .text_color(match row.rollout {
                    None | Some(RolloutState::Started | RolloutState::Progressing) => theme.warning,
                    Some(RolloutState::Complete) => theme.success,
                    Some(RolloutState::Stalled) => theme.danger,
                })
                .child(row.reason.clone()),
        )
        .child(
            div()
                .w(px(200.))
                .flex_shrink(1.)
                .min_w_0()
                .truncate()
                .child(row.object.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(theme.muted_foreground)
                .child(row.message.clone()),
        )
        .when(row.occurrences > 1, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(format!("x{}", row.occurrences)),
            )
        })
}
