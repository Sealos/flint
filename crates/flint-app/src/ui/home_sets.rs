//! The saved cluster sets on Home (#1067), ordered by how bad their members' problems are.
//!
//! A set is read only from the cards Home already has for its members: a member counts when it is
//! kept watching and its card was read from the server the set pins. Any other member is unknown,
//! so a set is never shown as healthy on part of its members. Nothing here connects a cluster;
//! a click on a set's name opens it, as the sidebar's saved set does.

// module-tests: home_sets_tests.rs

use std::cmp::Reverse;

use flint_core::cluster_sets::ClusterSet;
use flint_core::problems::ProblemSeverity;
use flint_core::settings::ClusterPin;
use flint_core::thresholds::ThresholdLevel;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

use super::dashboard::cluster_card::{
    CARD_WIDTH, CardTone, ClusterCard, WORRY_CRITICAL, WORRY_UNKNOWN,
};
use super::registry::{self, OpenClusterSet};

/// One saved set as Home shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HomeSet {
    pub name: String,
    /// What its members' cards add up to, and how many of them are not known in full.
    pub line: String,
    /// The worst [`ClusterCard::worry`] of its members.
    pub worry: u8,
    /// How its border is drawn: as its worst member's card is ([`ClusterCard::tone`]).
    pub tone: CardTone,
    /// The problems its members' cards list.
    pub problems: usize,
}

/// `saved` worst first: by the worst severity among their members, then how many problems the
/// members list. Sets that rank alike keep their saved order. `card` gives the card read for a
/// context, if it is kept watching.
pub(super) fn rank<'a>(
    saved: &[ClusterSet],
    card: impl Fn(&str) -> Option<&'a ClusterCard>,
) -> Vec<HomeSet> {
    let mut sets: Vec<HomeSet> = saved.iter().map(|set| summarise(set, &card)).collect();
    sets.sort_by_key(|set| (Reverse(set.worry), Reverse(set.problems)));
    sets
}

/// The card of the cluster `pin` names, if it was read from the server the set pins.
fn member_card<'a>(
    pin: &ClusterPin,
    card: &impl Fn(&str) -> Option<&'a ClusterCard>,
) -> Option<&'a ClusterCard> {
    card(&pin.context).filter(|card| pin.matches(&card.cluster, &card.server))
}

fn summarise<'a>(set: &ClusterSet, card: &impl Fn(&str) -> Option<&'a ClusterCard>) -> HomeSet {
    let cards: Vec<_> = set
        .members
        .iter()
        .map(|pin| member_card(pin, card))
        .collect();
    let worry = cards
        .iter()
        .map(|card| card.map_or(WORRY_UNKNOWN, ClusterCard::worry))
        .max()
        .unwrap_or(WORRY_UNKNOWN);
    // Critical before a warning, a warning (a member's usage past its threshold included)
    // before none.
    let tone = cards.iter().flatten().map(|card| card.tone()).fold(
        CardTone::of(worry, ThresholdLevel::Healthy),
        CardTone::worse,
    );
    let listed = || {
        cards
            .iter()
            .flatten()
            .flat_map(|card| card.problems.as_deref().unwrap_or_default())
    };
    let critical = listed()
        .filter(|problem| problem.severity() == ProblemSeverity::Critical)
        .count();
    let problems = listed().count();
    let unknown = cards
        .iter()
        .filter(|card| !card.is_some_and(|card| card.checked_in_full()))
        .count();
    let members = set.members.len();
    let mut parts = vec![format!("{members} clusters")];
    if problems > 0 {
        let warnings = problems - critical;
        let plural = if warnings == 1 { "" } else { "s" };
        parts.push(format!("{critical} critical, {warnings} warning{plural}"));
    } else if worry > WORRY_UNKNOWN && worry < WORRY_CRITICAL {
        parts.push("problems counted".to_owned());
    } else if unknown == 0 {
        parts.push("no problems".to_owned());
    }
    if unknown > 0 {
        parts.push(format!("{unknown} of {members} not fully checked"));
    }
    HomeSet {
        name: set.name.clone(),
        line: parts.join(" · "),
        worry,
        tone,
        problems,
    }
}

/// The sets, each a small card whose name opens it.
pub(super) fn render(sets: &[HomeSet], theme: &Theme) -> impl IntoElement {
    h_flex()
        .id("home-sets")
        .flex_wrap()
        .items_start()
        .gap_3()
        .children(sets.iter().map(|set| {
            let name = set.name.clone();
            v_flex()
                .id(SharedString::from(format!("home-set-{name}")))
                .aria_label(format!("{name}: {}", set.line))
                .w(px(CARD_WIDTH))
                .gap_1()
                .p_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(set.tone.border(theme))
                .child(
                    Button::new(SharedString::from(format!("home-open-set-{name}")))
                        .xsmall()
                        .ghost()
                        .justify_start()
                        .label(name.clone())
                        .accessibility_label(format!("Open cluster set {name}"))
                        .tooltip("Open its clusters together, as the sidebar's saved set does.")
                        .on_click(registry::on_click(OpenClusterSet { name })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(set.line.clone()),
                )
                .test_support()
        }))
        .test_support()
}

#[cfg(test)]
#[path = "home_sets_tests.rs"]
mod tests;
