//! The dashboard of a running cluster set (#103, ADR-0017): under a totals strip, the ranked
//! problem list, then a card per member, worst first.
//!
//! The Helm matrix uses native release lists; Compare versions reads the visible page's records.
//! Cards use [`flint_core::CoreHandle::member_telemetry`] without adding a watch or feed.
//! The members' feeds poll Warning events and claims for the counts. A member with
//! no usable feed shows why, counts as unknown and is never healthy, and a total that lacks a
//! member says so. A card keeps counts and two sparklines, never the objects behind them: those
//! are read from the member's feed when a count is clicked.

#[cfg(test)]
use std::cell::RefCell;
use std::cmp::Reverse;
#[cfg(test)]
use std::collections::HashMap;
use std::rc::Rc;

use flint_core::dashboard::{ProblemCategory, ProblemTotals};
#[cfg(test)]
use flint_core::telemetry::Availability;
use flint_core::telemetry::ClusterTelemetry;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use serde::Deserialize;

use super::super::focus::{RevealBlocks, Reveals, link_focus_then};
use super::super::list::combined::render_member_wait;
use super::super::set_members::MemberHelp;
pub use super::cluster_card::CardState;
pub(in crate::ui) use super::cluster_card::unreadable_state;
use super::cluster_card::{CardActions, CardLayout, CardTarget, card, count_link, render_card};
pub use super::cluster_card::{ClusterCard as SetCard, ClusterRead as MemberRead};
use super::feed::{FeedId, ProblemLists, problem_lists};
use super::{CATEGORY_NAMES, NO_VALUE, category_name};

#[path = "set_helm.rs"]
pub(in crate::ui) mod helm;

/// How often an open dashboard reads again with no change from any feed.
pub(in crate::ui) const AGE_OUT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// The narrowest a total tile gets before the row wraps.
const TOTAL_TILE_MIN_WIDTH: f32 = 160.;

/// Open the combined list filtered to one member, or, from a large set's dashboard over Home, the
/// member's own view.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenSetMember {
    pub cluster: String,
    /// The [`SetDashboardView::drawn_feeds`] the link was drawn with.
    #[serde(default)]
    pub drawn: Option<u64>,
    /// The feed and server of the card on a large set's dashboard the link was drawn on.
    #[serde(skip)]
    pub(in crate::ui) feed: Option<FeedId>,
    #[serde(skip)]
    pub(in crate::ui) server: Option<String>,
}

/// Open the combined list filtered to what a dashboard count counted.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenSetProblem {
    /// As [`CATEGORY_NAMES`] names it.
    pub category: String,
    /// The member; every member the total counted when `None`.
    #[serde(default)]
    pub cluster: Option<String>,
    /// Which kind of short workload, when the count covers several.
    #[serde(default)]
    pub kind: Option<String>,
    /// The [`SetDashboardView::drawn_feeds`] the link was drawn with.
    #[serde(default)]
    pub drawn: Option<u64>,
}

/// The category [`OpenSetProblem`] names.
pub(in crate::ui) fn category_named(name: &str) -> Option<ProblemCategory> {
    ProblemCategory::ALL
        .into_iter()
        .zip(CATEGORY_NAMES)
        .find_map(|(category, named)| (named == name).then_some(category))
}

/// One count across the set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotalTile {
    pub category: ProblemCategory,
    pub label: &'static str,
    pub known: u32,
    /// Members this count could not include.
    pub missing: u32,
    /// Whether one list can show everything it counted.
    pub opens: bool,
}

impl TotalTile {
    /// The number as shown: an undercount says so, and a count of nothing shows no number.
    pub fn value(&self, members: usize) -> String {
        if self.missing as usize >= members {
            NO_VALUE.to_owned()
        } else if self.missing > 0 {
            format!("{}+", self.known)
        } else {
            self.known.to_string()
        }
    }

    /// Whether the total is left out: a count shown only when it is not zero, at zero on every
    /// counted member. One no member could count stays.
    pub fn hidden(&self, members: usize) -> bool {
        self.category.hidden_when_zero() && self.known == 0 && (self.missing as usize) < members
    }

    /// The tile in one line, for accessibility and tests.
    pub fn description(&self, members: usize) -> String {
        let value = self.value(members);
        match self.missing {
            0 => format!("{}: {value}", self.label),
            missing => format!(
                "{}: {value}, partial: {missing} of {members} clusters not counted",
                self.label
            ),
        }
    }
}

/// Everything the view draws.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SetDashboardModel {
    /// Worst severity first, then most problems; members that rank alike by name.
    pub cards: Vec<SetCard>,
    pub totals: Vec<TotalTile>,
    versions: Option<super::super::version_skew::Skew>,
    /// Names the members a total lacks.
    pub partial: Option<String>,
    pub problems: super::cross_cluster::CrossClusterProblems,
}

impl SetDashboardModel {
    /// The card of `cluster`.
    pub fn card(&self, cluster: &str) -> Option<&SetCard> {
        self.cards.iter().find(|card| card.cluster == cluster)
    }
}

/// `cards` worst first, with what they add up to.
pub(in crate::ui) fn assemble(mut cards: Vec<SetCard>) -> SetDashboardModel {
    cards.sort_by(|a, b| {
        let rank = |card: &SetCard| {
            (
                Reverse(card.worry()),
                Reverse(card.problem_count()),
                card.counts.attention_rank(&card.thresholds),
            )
        };
        (rank(a), &a.shown, &a.cluster).cmp(&(rank(b), &b.shown, &b.cluster))
    });
    let sums: ProblemTotals = cards.iter().map(|card| &card.counts).collect();
    let totals = ProblemCategory::ALL
        .into_iter()
        .map(|category| TotalTile {
            category,
            label: super::category_label(category),
            known: sums.known(category),
            missing: sums.unknown_clusters(category),
            opens: total_opens(&cards, category),
        })
        .collect();
    let lacking: Vec<&str> = cards
        .iter()
        .filter(|card| !card.state.counts())
        .map(|card| card.shown.as_str())
        .collect();
    let partial = (!lacking.is_empty()).then(|| {
        format!(
            "Partial: {} of {} clusters not counted ({}).",
            lacking.len(),
            cards.len(),
            lacking.join(", ")
        )
    });
    SetDashboardModel {
        versions: super::super::version_skew::summary(cards.iter().map(|card| {
            (
                card.cluster.as_str(),
                card.shown.as_str(),
                card.version.as_deref(),
            )
        })),
        problems: super::cross_cluster::CrossClusterProblems::build(
            cards.iter().map(|card| (card.cluster.as_str(), Some(card))),
            Timestamp::now(),
        )
        .of_set()
        .expandable(false),
        cards,
        totals,
        partial,
    }
}

/// Whether one list can show all a total counted: short workloads may span several kinds.
fn total_opens(cards: &[SetCard], category: ProblemCategory) -> bool {
    if !category.has_list() {
        return false;
    }
    let mut counted = cards
        .iter()
        .filter(|card| card.counts.get(category).is_some())
        .peekable();
    if counted.peek().is_none() {
        return false;
    }
    if category != ProblemCategory::ShortWorkloads {
        return true;
    }
    let mut kinds: Vec<&str> = Vec::new();
    for card in counted.filter(|card| card.counts.get(category) != Some(0)) {
        if card.short_kinds.is_empty() {
            return false;
        }
        kinds.extend(card.short_kinds.iter().copied());
    }
    kinds.sort_unstable();
    kinds.dedup();
    kinds.len() <= 1
}

/// The one kind the total's link opens, for categories that span several kinds.
pub(in crate::ui) fn total_kind(
    cards: &[SetCard],
    category: ProblemCategory,
) -> Option<&'static str> {
    if category == ProblemCategory::ExternalSecrets {
        use flint_core::problems::ProblemSubject;
        let problems = || {
            cards
                .iter()
                .filter(|card| card.counts.get(category).is_some_and(|count| count > 0))
                .flat_map(|card| card.problems.as_deref().unwrap_or_default())
        };
        return super::feed::EXTERNAL_SECRETS_LIST_ORDER.into_iter()
            .find(|kind| problems().any(|problem| matches!(
                &problem.id.subject, ProblemSubject::ExternalSecrets(subject) if subject.kind == *kind
            )))
            .map(flint_core::external_secrets::EsKind::qualified_plural);
    }
    if category != ProblemCategory::ShortWorkloads {
        return None;
    }
    cards
        .iter()
        .filter(|card| card.counts.get(category).is_some_and(|count| count > 0))
        .find_map(|card| card.short_kinds.first().copied())
}

/// The dashboard of `members`. Runs off the UI thread.
pub(in crate::ui) fn build(members: Vec<MemberRead>, now: Timestamp) -> SetDashboardModel {
    assemble(
        members
            .into_iter()
            .map(|member| card(member, now))
            .collect(),
    )
}

/// The card catalogue uses short keys for HPAs and ScaledObjects.
pub(in crate::ui) fn kind_entry(kind: &str) -> Option<(flint_core::KindId, &'static str)> {
    use flint_core::Scaler;

    let key = [Scaler::Hpa, Scaler::Keda]
        .into_iter()
        .find(|scaler| scaler.qualified_plural() == kind)
        .map(Scaler::resource)
        .unwrap_or(kind);
    super::cluster_card::kind_entry(key)
}

/// The objects behind each count of `telemetry`, read when a count is clicked.
pub(in crate::ui) fn lists_now(telemetry: &ClusterTelemetry) -> ProblemLists {
    problem_lists(telemetry, Timestamp::now())
}

/// Stands in for the core's running feeds in a view test.
#[cfg(test)]
#[derive(Default)]
pub(in crate::ui) struct TestFeeds {
    pub feeds: HashMap<String, FeedId>,
    pub lists: HashMap<String, ProblemLists>,
    /// A member's feed state, `Checked` when absent.
    pub availability: HashMap<String, Availability>,
    /// Replaces a member's feed and lists right after its next read.
    pub replace_after_read: RefCell<Option<(String, FeedId, ProblemLists)>>,
    replaced: RefCell<HashMap<String, (FeedId, ProblemLists)>>,
}

#[cfg(test)]
impl TestFeeds {
    /// One read of `cluster`'s feed: its id, state and lists, all from the same moment.
    pub fn read(&self, cluster: &str) -> Option<(FeedId, Availability, Option<ProblemLists>)> {
        let replaced = self.replaced.borrow().get(cluster).cloned();
        let (feed, lists) = match replaced {
            Some((feed, lists)) => (feed, Some(lists)),
            None => (
                self.feeds.get(cluster)?.clone(),
                self.lists.get(cluster).cloned(),
            ),
        };
        let next = self
            .replace_after_read
            .borrow_mut()
            .take_if(|(member, ..)| member == cluster);
        if let Some((member, feed, lists)) = next {
            self.replaced.borrow_mut().insert(member, (feed, lists));
        }
        let availability = self
            .availability
            .get(cluster)
            .cloned()
            .unwrap_or(Availability::Checked);
        Some((feed, availability, lists))
    }
}

/// Draws a [`SetDashboardModel`]. The workspace feeds it, and answers its links.
pub struct SetDashboardView {
    /// Home has no combined list. Its cards open single-cluster views instead.
    pub(in crate::ui) home_actions: Option<CardActions>,
    pub(in crate::ui) model: SetDashboardModel,
    /// Moves whenever a card's feed changes, so a link drawn before that opens nothing.
    pub(in crate::ui) drawn_feeds: u64,
    pub(in crate::ui) helm: helm::Matrix,
    /// What each member that needs the person offers on its card.
    help: MemberHelp,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// Its totals and cards, scrolled into view as Up and Down reach them.
    blocks: RevealBlocks,
    /// A problem row went with a rebuild while focus was inside: focus goes back to the
    /// dashboard if the row held it. Counts the frames left to look.
    refocus: u8,
    /// Focus was inside the dashboard when it was last drawn.
    focus_inside: bool,
    /// The problem row that held focus when it was last drawn.
    held_row: Option<FocusHandle>,
    /// The problem list shows every row, and not only its top ones.
    problems_expanded: bool,
    #[cfg(test)]
    pub(in crate::ui) test_feeds: Option<TestFeeds>,
    /// Keeps the members' Warning events and claims polled while the dashboard shows.
    pub(in crate::ui) counts: flint_core::telemetry::SideInterests,
    /// A build is running.
    pub(in crate::ui) reading: bool,
    /// Something changed during a build: build again when it ends.
    pub(in crate::ui) dirty: bool,
    pub(in crate::ui) _read: Task<()>,
    pub(in crate::ui) _updates: Task<()>,
    pub(in crate::ui) _age_out: Task<()>,
}

impl Focusable for SetDashboardView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SetDashboardView {
    /// Whether `focus` is the row of a problem listed here.
    pub fn is_problem_row(&self, focus: &FocusHandle) -> bool {
        self.model.problems.is_row(focus)
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            home_actions: None,
            model: SetDashboardModel::default(),
            drawn_feeds: 0,
            helm: Default::default(),
            help: Default::default(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            blocks: RevealBlocks::default(),
            refocus: 0,
            focus_inside: false,
            held_row: None,
            problems_expanded: false,
            #[cfg(test)]
            test_feeds: None,
            counts: Default::default(),
            reading: false,
            dirty: false,
            _read: Task::ready(()),
            _updates: Task::ready(()),
            _age_out: Task::ready(()),
        }
    }

    /// Shows `model`, redrawing only if it differs.
    pub fn set_model(&mut self, mut model: SetDashboardModel, cx: &mut Context<Self>) {
        // A row keeps its focus across rebuilds, and the expanded flag survives them.
        model.problems = model
            .problems
            .expandable(self.problems_expanded)
            .with_focus(&self.model.problems, cx);
        if self.model != model {
            // Only a row that held focus gives it back: focus the person put elsewhere stays.
            if self
                .held_row
                .as_ref()
                .is_some_and(|held| model.problems.dropped_row_held(&self.model.problems, held))
            {
                self.refocus = 3;
            }
            let feeds_moved = self.model.cards.len() != model.cards.len()
                || model.cards.iter().any(|card| {
                    self.model
                        .card(&card.cluster)
                        .is_none_or(|old| old.feed != card.feed)
                });
            if feeds_moved {
                self.drawn_feeds += 1;
            }
            self.model = model;
            self.sync_helm(cx);
            cx.notify();
        }
    }

    /// Shows on the cards what `help` offers the members that need the person.
    pub(in crate::ui) fn set_member_help(&mut self, help: MemberHelp, cx: &mut Context<Self>) {
        let same = self.help.shows_same(&help);
        self.help = help;
        if !same {
            cx.notify();
        }
    }

    /// Drops the build under way, which was read for other members.
    pub(in crate::ui) fn drop_read(&mut self) {
        self._read = Task::ready(());
        self.reading = false;
        self.dirty = false;
    }

    /// Shows every row of the problem list, or only its top ones.
    pub(in crate::ui) fn toggle_problems(&mut self, cx: &mut Context<Self>) {
        self.problems_expanded = !self.problems_expanded;
        self.model.problems =
            std::mem::take(&mut self.model.problems).expandable(self.problems_expanded);
        cx.notify();
    }

    /// Takes down the named cards now, and the totals they counted towards.
    pub(in crate::ui) fn take_down(
        &mut self,
        cards: Vec<(String, CardState)>,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.model.cards.clone();
        for (cluster, state) in cards {
            if let Some(card) = next.iter_mut().find(|card| card.cluster == cluster) {
                card.take_down(state);
            }
        }
        self.set_model(assemble(next), cx);
    }
}

impl Render for SetDashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A problem row that held focus went with a rebuild: focus falls back to the dashboard,
        // so Up and Down keep moving through what is left. Only the frames right after the
        // rebuild count, so focus the person moved elsewhere is left alone.
        let inside = self.focus.contains_focused(window, cx);
        if self.refocus > 0 {
            self.refocus -= 1;
            if self.focus_inside && !inside {
                self.refocus = 0;
                let scope = self.focus.clone();
                window.defer(cx, move |window, cx| window.focus(&scope, cx));
            }
        }
        self.focus_inside = inside;
        self.held_row = self.model.problems.focused_row(window, cx);
        let theme = cx.theme();
        let members = self.model.cards.len();
        let drawn = self.drawn_feeds;
        let focus = &self.focus;
        let open: CardActions = Rc::new(move |card, target| {
            let cluster = &card.cluster;
            Some(match target {
                CardTarget::Cluster => Box::new(OpenSetMember {
                    cluster: cluster.to_owned(),
                    drawn: Some(drawn),
                    ..Default::default()
                }),
                CardTarget::Problem { category, kind } => Box::new(OpenSetProblem {
                    category: category.to_owned(),
                    cluster: Some(cluster.to_owned()),
                    kind,
                    drawn: Some(drawn),
                }),
            })
        });
        let (problems, reveal) = self
            .model
            .problems
            .render_scrolling(focus, &self.scroll, theme);
        let mut reveals = Reveals::new(&self.blocks, &self.scroll);
        let totals = h_flex()
            .id("set-dashboard-totals")
            .w_full()
            .flex_wrap()
            .gap_2()
            .children(
                self.model
                    .totals
                    .iter()
                    .filter(|t| !t.hidden(members))
                    .map(|total| {
                        let name = category_name(total.category);
                        let action =
                            (total.opens && self.home_actions.is_none()).then(|| OpenSetProblem {
                                category: name.to_owned(),
                                cluster: None,
                                kind: total_kind(&self.model.cards, total.category)
                                    .map(str::to_owned),
                                drawn: Some(drawn),
                            });
                        div()
                            .id(SharedString::from(format!("set-total-tile-{name}")))
                            .aria_label(total.description(members))
                            .flex_grow_1()
                            .min_w(px(TOTAL_TILE_MIN_WIDTH))
                            .max_w_full()
                            .p_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .child(reveals.block(
                                format!("set-total-{name}"),
                                count_link(
                                    format!("set-total-{name}"),
                                    (None, total.label.to_owned()),
                                    (
                                        total.value(members),
                                        match (total.known, total.missing) {
                                            (0, 0) => theme.foreground,
                                            (0, _) => theme.muted_foreground,
                                            _ => theme.warning,
                                        },
                                    ),
                                    None,
                                    action.map(|action| Box::new(action) as Box<dyn Action>),
                                    focus,
                                    theme,
                                ),
                                cx,
                            ))
                            .test_support()
                    }),
            )
            .test_support();
        let cards = h_flex()
            .id("set-dashboard-cards")
            .flex_wrap()
            .items_start()
            .gap_3()
            .children(self.model.cards.iter().map(|card| {
                render_card(
                    card,
                    self.home_actions.as_ref().unwrap_or(&open),
                    focus,
                    theme,
                    CardLayout::Dashboard,
                    &mut |key, part| reveals.block(key, part, cx).into_any_element(),
                )
                // Its values come from a watch of its own: say why a button is under them.
                .children(
                    self.help
                        .failed
                        .get(&card.cluster)
                        .filter(|_| card.state.counts())
                        .map(|why| {
                            let text = format!("{why} Its background watch still reads it.");
                            div()
                                .id(SharedString::from(format!(
                                    "set-card-failed-{}",
                                    card.cluster
                                )))
                                .aria_label(text.clone())
                                .text_xs()
                                .text_color(theme.warning)
                                .child(text)
                                .test_support()
                        }),
                )
                .children(self.help.waits.get(&card.cluster).map(|wait| {
                    let key = format!("set-card-wait-{}", card.cluster);
                    let row =
                        h_flex()
                            .text_xs()
                            .child(render_member_wait(&card.cluster, wait, theme));
                    reveals.block(key, row, cx)
                }))
                .children(
                    self.help
                        .card_action(&card.cluster, &card.shown)
                        .map(|help| {
                            let key = format!("set-card-help-{}", card.cluster);
                            h_flex().child(reveals.block(key, help, cx))
                        }),
                )
                .test_support()
            }))
            .test_support();
        // Before the reveal order closes: its controls and rows scroll into view like the cards.
        let (helm, helm_cells) = self.render_helm(&mut reveals, cx);
        let screen = link_focus_then(
            v_flex().id("set-dashboard"),
            focus,
            reveals.after_move(reveal),
        )
        .track_focus(focus)
        .size_full()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&self.scroll)
        .gap_3()
        .p_3()
        .child(totals)
        .when_some(self.model.versions.as_ref(), |el, versions| {
            el.child(super::super::version_skew::render(versions, theme))
        })
        .when_some(self.model.partial.clone(), |el, partial| {
            el.child(
                div()
                    .id("set-dashboard-partial")
                    .aria_label(partial.clone())
                    .text_xs()
                    .text_color(theme.warning)
                    .child(partial)
                    .test_support(),
            )
        })
        // The worst incidents come first, the cards under them.
        .child(problems)
        .child(cards)
        .child(helm)
        .test_support();
        let ring = focus.is_focused(window);
        self.reveal_helm_cell(&helm_cells, window, cx);
        let theme = cx.theme();
        div().size_full().relative().child(screen).when(ring, |el| {
            el.child(
                super::super::theme::pane_focus_ring(theme)
                    .id("set-dashboard-focus-ring")
                    .test_support(),
            )
        })
    }
}

#[cfg(test)]
#[path = "set_dashboard_tests.rs"]
mod tests;
