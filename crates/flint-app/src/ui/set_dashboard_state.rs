//! The set dashboard's part of the visible view tree ([`crate::ui::view_state`]): its cards, worst
//! first, and the totals under them.

use super::super::view_state::{
    SetCardState, SetCountState, SetDashboardState, SetTotalState, level_name,
};
use super::set::{CardState, SetCard, SetDashboardModel};
use super::{category_label, category_name};

fn state_name(card: &SetCard) -> &'static str {
    match card.state {
        CardState::Live => "live",
        CardState::Partial(_) => "partial",
        CardState::Waiting => "waiting",
        CardState::Unavailable(_) => "unavailable",
        CardState::Blocked(_) | CardState::Paused(_) => "blocked",
    }
}

impl super::set::SetDashboardView {
    pub(in crate::ui) fn view_state(&self) -> SetDashboardState {
        SetDashboardState {
            helm: self.helm.rows(),
            ..self.model.view_state()
        }
    }
}

impl SetDashboardModel {
    pub(in crate::ui) fn view_state(&self) -> SetDashboardState {
        SetDashboardState {
            helm: Vec::new(),
            problems: self.problems.view_state(),
            cards: self
                .cards
                .iter()
                .map(|card| SetCardState {
                    cluster: card.cluster.clone(),
                    shown: card.shown.clone(),
                    tag: card.tag,
                    state: state_name(card),
                    note: card.note(),
                    level: level_name(card.level),
                    tone: card.tone().name(),
                    counts: card
                        .tiles
                        .iter()
                        .filter(|tile| !tile.hidden())
                        .map(|tile| SetCountState {
                            category: category_name(tile.category),
                            label: tile.label,
                            count: tile.count,
                            opens: tile.opens_list(),
                        })
                        .collect(),
                })
                .collect(),
            totals: self
                .totals
                .iter()
                .filter(|total| !total.hidden(self.cards.len()))
                .map(|total| SetTotalState {
                    category: category_name(total.category),
                    label: category_label(total.category),
                    value: total.value(self.cards.len()),
                    known: total.known,
                    missing: total.missing,
                    opens: total.opens,
                })
                .collect(),
            partial: self.partial.clone(),
        }
    }
}

#[cfg(test)]
#[path = "set_dashboard_state_tests.rs"]
mod tests;
