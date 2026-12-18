//! The saved cluster sets on Home (#1067), ordered by how bad their members' problems are.
//!
//! A set is read only from the cards Home already has for its members: a member counts when it is
//! kept watching and its card was read from the server the set pins. Any other member is unknown,
//! so a set is never shown as healthy on part of its members. Nothing here connects a cluster;
//! a click on a set's name opens it, as the sidebar's saved set does.

// module-tests: home_sets_tests.rs

use std::cmp::Reverse;

use flint_core::cluster_sets::{ClusterSet, MAX_OPEN_TOGETHER_MEMBERS};
use flint_core::keep_watching::KeepWatching;
use flint_core::settings::ClusterPin;
use flint_core::thresholds::ThresholdLevel;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, Theme};
use gpui_kit::*;

use super::dashboard::cluster_card::{CardTone, ClusterCard, WORRY_CRITICAL, WORRY_UNKNOWN};
use super::home::WatchedCard;
use super::registry::{self, OpenClusterSet};

/// One saved set as Home shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HomeSet {
    pub name: String,
    /// What its members' cards add up to, and why any of them are not checked in full.
    pub line: String,
    /// The worst [`ClusterCard::worry`] of its members.
    pub worry: u8,
    /// How its border is drawn: as its worst member's card is ([`ClusterCard::tone`]).
    pub tone: CardTone,
    /// The problems its members' cards list.
    pub problems: usize,
}

/// How Home currently knows one member of a saved set.
#[derive(Clone, Copy, Debug)]
pub(super) enum MemberState<'a> {
    /// Not kept watching.
    NotWatched,
    /// Kept watching: its keep-watching state, whether its feed is currently unreachable, and its
    /// card once read.
    Watched {
        status: KeepWatching,
        unreachable: bool,
        card: Option<&'a ClusterCard>,
        /// Its card shows values carried from an earlier feed: the one serving it now has
        /// checked nothing yet.
        carried: bool,
    },
}

impl<'a> MemberState<'a> {
    /// Reads a member's state from its Home [`WatchedCard`].
    pub(super) fn from_watched(watched: &WatchedCard<'a>) -> Self {
        Self::Watched {
            status: keep_state(&watched.coverage),
            unreachable: watched.unreachable.is_some(),
            card: watched.card.map(|home| &home.card),
            carried: watched.card.is_some_and(|home| home.carried),
        }
    }
}

/// The store's state of a member, in the terms a set's summary counts.
fn keep_state(coverage: &super::clusters::Coverage) -> KeepWatching {
    use super::clusters::Coverage;
    match coverage {
        Coverage::NeedsSignIn { .. } => KeepWatching::SignInNeeded,
        Coverage::Paused { .. } | Coverage::Failed(_) => KeepWatching::Paused,
        Coverage::Watching { .. }
        | Coverage::Reconnecting { .. }
        | Coverage::Unreachable { .. }
        | Coverage::WaitingTurn
        | Coverage::Connecting { .. } => KeepWatching::Watching,
        Coverage::NotWatched | Coverage::Idle | Coverage::OffThisSession => KeepWatching::Off,
    }
}

/// Why a member of a set is not checked in full. Every unchecked member lands in exactly one cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UncheckedCause {
    Partial,
    Starting,
    SignIn,
    Unavailable,
    AnotherServer,
    NotWatched,
}

#[derive(Default)]
struct UncheckedCounts {
    partial: usize,
    starting: usize,
    sign_in: usize,
    unavailable: usize,
    another_server: usize,
    not_watched: usize,
}

impl UncheckedCounts {
    fn add(&mut self, cause: UncheckedCause) {
        match cause {
            UncheckedCause::Partial => self.partial += 1,
            UncheckedCause::Starting => self.starting += 1,
            UncheckedCause::SignIn => self.sign_in += 1,
            UncheckedCause::Unavailable => self.unavailable += 1,
            UncheckedCause::AnotherServer => self.another_server += 1,
            UncheckedCause::NotWatched => self.not_watched += 1,
        }
    }

    fn total(&self) -> usize {
        self.partial
            + self.starting
            + self.sign_in
            + self.unavailable
            + self.another_server
            + self.not_watched
    }

    fn push_parts(&self, members: usize, parts: &mut Vec<String>) {
        if self.not_watched == members && members > 0 {
            parts.push(if members > MAX_OPEN_TOGETHER_MEMBERS {
                "not watched: keep its clusters watching".to_owned()
            } else {
                "not watched: open it, or keep its clusters watching".to_owned()
            });
            return;
        }
        if self.partial > 0 {
            parts.push(format!("{} partly checked", self.partial));
        }
        if self.starting > 0 {
            parts.push(format!("{} starting", self.starting));
        }
        if self.sign_in > 0 {
            let verb = if self.sign_in == 1 { "needs" } else { "need" };
            parts.push(format!("{} {verb} sign-in", self.sign_in));
        }
        if self.unavailable > 0 {
            parts.push(format!("{} unavailable", self.unavailable));
        }
        if self.another_server > 0 {
            parts.push(format!("{} on another server", self.another_server));
        }
        if self.not_watched > 0 {
            parts.push(format!("{} not watched", self.not_watched));
        }
    }
}

/// `saved` worst first: by the worst severity among their members, then how many objects with
/// problems their badges count. Sets that rank alike keep their saved order. `member` reports how Home knows a
/// context.
pub(super) fn rank<'a>(
    saved: &[ClusterSet],
    member: impl Fn(&str) -> MemberState<'a>,
) -> Vec<HomeSet> {
    let mut sets: Vec<HomeSet> = saved.iter().map(|set| summarise(set, &member)).collect();
    sets.sort_by_key(|set| (Reverse(set.worry), Reverse(set.problems)));
    sets
}

/// Classifies one member of a set: the card whose problems, worry and tone count (if any), and
/// the single cause why it is not checked in full (if it is not).
fn classify_member<'a>(
    pin: &ClusterPin,
    state: MemberState<'a>,
) -> (Option<&'a ClusterCard>, Option<UncheckedCause>) {
    let MemberState::Watched {
        status,
        unreachable,
        card,
        carried,
    } = state
    else {
        return (None, Some(UncheckedCause::NotWatched));
    };
    if status == KeepWatching::Off {
        return (None, Some(UncheckedCause::NotWatched));
    }
    if card.is_some_and(|card| !pin.matches(&card.cluster, &card.server)) {
        return (None, Some(UncheckedCause::AnotherServer));
    }
    let cause = match super::home::standing(
        matches!(
            status,
            KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
        ),
        status == KeepWatching::Paused,
        unreachable,
        carried,
        card,
    ) {
        super::home::Standing::Checked => None,
        super::home::Standing::Partial => Some(UncheckedCause::Partial),
        super::home::Standing::SignIn => Some(UncheckedCause::SignIn),
        super::home::Standing::Starting => Some(UncheckedCause::Starting),
        super::home::Standing::Unavailable => Some(UncheckedCause::Unavailable),
    };
    let usable_card = card.filter(|_| status == KeepWatching::Watching && !unreachable);
    (usable_card, cause)
}

fn summarise<'a>(set: &ClusterSet, member: &impl Fn(&str) -> MemberState<'a>) -> HomeSet {
    let classified: Vec<_> = set
        .members
        .iter()
        .map(|pin| classify_member(pin, member(&pin.context)))
        .collect();
    let worry = classified
        .iter()
        .map(|(card, cause)| {
            let base = card.map_or(WORRY_UNKNOWN, ClusterCard::worry);
            if cause.is_some() {
                base.max(WORRY_UNKNOWN)
            } else {
                base
            }
        })
        .max()
        .unwrap_or(WORRY_UNKNOWN);
    // Critical before a warning, a warning (a member's usage past its threshold included)
    // before none.
    let tone = classified
        .iter()
        .filter_map(|(card, _)| *card)
        .map(ClusterCard::tone)
        .fold(
            CardTone::of(worry, ThresholdLevel::Healthy),
            CardTone::worse,
        );
    // Objects with problems, counted as each member's badge counts them.
    let (critical, problems) = classified
        .iter()
        .filter_map(|(card, _)| card.and_then(|card| card.badge))
        .fold((0, 0), |(critical, problems), badge| {
            (
                critical + badge.critical as usize,
                problems + badge.total() as usize,
            )
        });
    let mut unchecked = UncheckedCounts::default();
    for (_, cause) in &classified {
        if let Some(cause) = cause {
            unchecked.add(*cause);
        }
    }
    let members = set.members.len();
    let mut parts = vec![format!("{members} clusters")];
    if problems > 0 {
        let warnings = problems - critical;
        let plural = if warnings == 1 { "" } else { "s" };
        parts.push(format!("{critical} critical, {warnings} warning{plural}"));
    } else if worry > WORRY_UNKNOWN && worry < WORRY_CRITICAL {
        parts.push("problems found, not yet listed".to_owned());
    } else if unchecked.total() == 0 {
        parts.push("no problems".to_owned());
    }
    unchecked.push_parts(members, &mut parts);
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
    super::home::card_grid()
        .id("home-sets")
        .children(sets.iter().map(|set| {
            let name = set.name.clone();
            super::home::card_column()
                .id(SharedString::from(format!("home-set-{name}")))
                .aria_label(format!("{name}: {}", set.line))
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
                        .tooltip("Open the set. Large sets open as a Home filter.")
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
