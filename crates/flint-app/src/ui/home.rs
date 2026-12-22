//! The fleet home screen (#806): what Flint shows on launch, and from the sidebar's Home entry.
//!
//! Each cluster kept watching gets a card (the shared [`cluster_card`]), read from its
//! keep-watching feed alone; every other cluster is a row with Open and Keep Watching. One flat
//! grid in sidebar order, no grouping by cluster set. Nothing here connects a cluster or starts a
//! feed, and Keep Watching goes through the same action as the row menu, so a sign-in command
//! still waits for its own consent.

use std::rc::Rc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::problems::ProblemSeverity;
use flint_core::settings::{ClusterTag, HomeLayout};
use flint_core::telemetry::Availability;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::cluster_tag::tag_dot;
use super::clusters::{Coverage, CoverageView as _};
use super::dashboard::cluster_card::{
    self, CARD_WIDTH, CardActions, CardLayout, ClusterCard, ClusterRead, ReadPhase, render_card,
};
use super::dashboard::cross_cluster::CrossClusterProblems;
use super::fleet_view::home::HomeFleet;
use super::focus::{AfterMove, RevealBlocks, Reveals, cycle_focus_within, link_focus_then};
use super::home_sets::{self, HomeSet};
use super::home_sign_in::{self, HomeSignIns, SignInClicks};
use super::home_summary;
use super::home_table::{
    self, CoverageFilter, HeldClusters, HomeFilter, SeverityFilter, TableRow, TableSort,
};
use super::keep_watching;
use super::registry::{
    self, CancelSignIn, ClearHomeFilters, CycleHomeCoverageFilter, CycleHomeSetFilter,
    CycleHomeSeverityFilter, FocusHomeProblems, FocusNextHomeCard, FocusPreviousHomeCard,
    SelectCluster, StopWatchingMissingCluster, ToggleHomeHeldFilter, ToggleHomeLayout,
    ToggleHomeOrder, ToggleKeepWatching,
};
use super::settings_view::{Section, ShowSettingsSection};
use super::since_last_looked::SinceLastLooked;
use super::version_skew::{Skew, VersionFilter};
use super::watch_gaps::SettingsProblem;

/// Horizontal padding on each side of the Home scroll area (`px_6` = 24 px).
pub(super) const HOME_PAD_X: f32 = 24.;

/// Which clusters get a card and which a row, each in sidebar order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HomePlan {
    /// Kept watching (in any state but off), with that state.
    pub watched: Vec<(String, KeepWatching)>,
    /// Sidebar positions and the coverage read when partitioning this render.
    pub unwatched: Vec<(usize, Coverage)>,
}

/// Splits `clusters` (in sidebar order, with their keep-watching state and their state in the
/// store) into cards and rows: a card for each cluster kept watching, and for one a feed reads,
/// as the selected cluster, which the sidebar calls watching too.
pub(super) fn plan<'a>(
    clusters: impl IntoIterator<Item = (&'a str, KeepWatching, Coverage)>,
) -> HomePlan {
    let mut plan = HomePlan::default();
    for (index, (cluster, status, coverage)) in clusters.into_iter().enumerate() {
        if status == KeepWatching::Off && !coverage.watching() {
            plan.unwatched.push((index, coverage));
        } else {
            plan.watched.push((cluster.to_owned(), status));
        }
    }
    plan
}

/// The word for `coverage` on a card or row, lowercase, marked when the state is the session's
/// choice alone (#962).
pub(super) fn state_word(coverage: &Coverage, session: Option<bool>) -> String {
    match coverage {
        // Its word says so already.
        Coverage::OffThisSession => coverage.word().to_owned(),
        // Turned off for the session but read anyway, as the selected cluster or a running set's
        // member: its state is not the session's choice, which turned watching off.
        _ if session == Some(false) => coverage.word().to_owned(),
        _ => keep_watching::for_session(coverage.word(), session),
    }
}

/// What a cluster needing sign-in asks of the reader: its row's Sign in once when it shows one
/// (`button`), else its Open, where selecting the cluster asks for the sign-in.
fn sign_in_step(button: bool) -> &'static str {
    if button {
        "Sign in once to resume watching."
    } else {
        "Open it to sign in."
    }
}

/// Why a watched cluster's feed may not be read now, if so: its card then shows no values. A
/// cluster needing sign-in says what its row's buttons do (#1296).
pub(super) fn blocked_text(
    coverage: &Coverage,
    view: Option<&KeepWatchView>,
    sign_in: Option<&Result<CardSignIn, &'static str>>,
) -> Option<String> {
    if let Some(Err(why)) = sign_in {
        return Some((*why).to_owned());
    }
    let button = matches!(sign_in, Some(Ok(_)));
    match coverage {
        Coverage::NeedsSignIn {
            may_need_browser: true,
            confirming: false,
            ..
        } => Some(format!(
            "{} {}",
            keep_watching::OUT_OF_TIME,
            sign_in_step(button)
        )),
        Coverage::NeedsSignIn {
            confirming: false, ..
        // Its background sign-in failed, was cancelled, or its credential expired: the state
        // does not say which, so the note does not either.
        } => Some(format!("Sign-in needed. {}", sign_in_step(button))),
        _ if button => Some(
            "Sign-in needed. Sign in once to resume watching, or open it to allow background \
             sign-in."
                .to_owned(),
        ),
        Coverage::NeedsSignIn { .. }
            if view.is_some_and(|v| v.sign_in == BackgroundSignIn::NotNeeded) =>
        {
            Some("Its server changed since Keep Watching was turned on.".to_owned())
        }
        Coverage::NeedsSignIn { .. }
            if view.is_some_and(|v| v.sign_in == BackgroundSignIn::Unavailable) =>
        {
            Some(format!("Sign-in needed. {}", sign_in_step(false)))
        }
        Coverage::NeedsSignIn { .. } => {
            Some("Sign-in needed. Open it to allow its background sign-in.".to_owned())
        }
        Coverage::Paused { .. } => {
            Some("Paused: a kubeconfig file defining it can't be read.".to_owned())
        }
        _ => None,
    }
}

/// Why a cluster kept watching has no feed to read while it should, if so, as of `now`: its
/// connection failed, its background connection failed and waits to try again, or it waits
/// behind other clusters' connections for its turn. Its card then says so with a warning in place
/// of its values, unless it shows values carried from an earlier feed, and counts as unavailable.
pub(super) fn unreachable_text(coverage: &Coverage, now: std::time::Instant) -> Option<String> {
    match coverage {
        Coverage::Unreachable { reason, retry_at } => {
            let why = reason.as_str().trim().trim_end_matches('.');
            let next = match retry_at.map(|at| at.saturating_duration_since(now)) {
                Some(left) if !left.is_zero() => format!(
                    "Trying again in {} s.",
                    left.as_secs() + u64::from(left.subsec_nanos() > 0)
                ),
                _ => "Trying again now.".to_owned(),
            };
            Some(format!("Can't reach the cluster: {why}. {next}"))
        }
        Coverage::WaitingTurn => Some("Waiting for its turn to connect.".to_owned()),
        Coverage::Failed(why) => Some(format!(
            "Can't connect: {}.",
            why.as_str().trim().trim_end_matches('.')
        )),
        _ => None,
    }
}

/// What a card's Sign in was drawn for. The click is the consent to run that cluster's sign-in
/// command once, now, for exactly this (`Workspace::sign_in_home_card`): the core refuses it if
/// any of it changed since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CardSignIn {
    pub cluster: String,
    /// The API server the card names.
    pub server: String,
    /// [`KeepWatchView::definition`].
    pub definition: Option<u64>,
    /// [`KeepWatchView::shown_sign_in`].
    pub shown: Option<u64>,
    /// Background sign-in is allowed for it and only waits for this: a sign-in that works
    /// resumes it ([`home_sign_in::afterwards`]).
    pub resumes: bool,
}

/// The route a card is drawn for: the cluster's server with its proxy as the kubeconfig names
/// them now, and as Keep Watching was turned on for them (`grant_server` and the watched entry).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CardRoute<'a> {
    pub now: Option<&'a str>,
    pub kept: Option<&'a str>,
}

/// Why a card's Sign in is disabled when its cluster's route changed since Keep Watching was
/// turned on: the core refuses such a click, so the card does not offer it.
pub(super) const ROUTE_CHANGED: &str = "Its server or proxy changed since Keep Watching was \
     turned on. Turn Keep Watching off and on again.";

/// The Sign in of a watched cluster's card, if it shows one: only for a cluster that needs a
/// sign-in through an exec plugin and does not sign in `elsewhere`: the selected cluster signs
/// in as the selected cluster, and a member of the open set from the set view. One signing in
/// through an auth provider keeps "select the cluster to sign in". A cluster whose `route`
/// changed since Keep Watching was turned on gets a disabled one, with why.
pub(super) fn card_sign_in(
    cluster: &str,
    view: Option<&KeepWatchView>,
    server: Option<&str>,
    route: CardRoute<'_>,
    elsewhere: bool,
) -> Option<Result<CardSignIn, &'static str>> {
    let view = view?;
    let waiting = matches!(
        view.status,
        KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
    );
    let plugin = matches!(view.sign_in, BackgroundSignIn::Off | BackgroundSignIn::On);
    let server = server.filter(|server| !server.is_empty())?;
    let drawn = view.shown_sign_in.is_some() && view.definition.is_some();
    if !(waiting && plugin && drawn && !elsewhere) {
        return None;
    }
    if route.now.is_none() || route.now != route.kept {
        return Some(Err(ROUTE_CHANGED));
    }
    Some(Ok(CardSignIn {
        cluster: cluster.to_owned(),
        server: server.to_owned(),
        definition: view.definition,
        shown: view.shown_sign_in,
        // Its consent stands: without one, or with a voided one, it is `NeedsConfirming`.
        resumes: view.status == KeepWatching::SignInNeeded,
    }))
}

/// Runs a card's Sign in.
pub(super) type OnSignIn = Rc<dyn Fn(CardSignIn, &mut App)>;

/// What a row's Keep Watching button does, as drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeepButton {
    pub enabled: bool,
    /// What a click does ([`keep_watching::button_label`]).
    pub label: &'static str,
    pub tip: String,
}

/// The Keep Watching button of a cluster not kept watching. Enabled only where the row menu's
/// toggle would turn watching on: a sign-in command still needs its own consent after that.
pub(super) fn keep_button(
    view: Option<&KeepWatchView>,
    settings: Option<SettingsProblem>,
) -> KeepButton {
    let label = keep_watching::button_label(view);
    let disabled = |tip: &str| KeepButton {
        enabled: false,
        label,
        tip: tip.to_owned(),
    };
    if let Some(problem) = settings {
        return disabled(&format!("{}.", problem.refusal()));
    }
    let Some(view) = view else {
        return disabled("Flint is still reading this cluster's sign-in.");
    };
    // Off for the session over a saved on (#962): the click saves off, as its label says. One that
    // saves on is checked as the toggle's turn on is.
    if view.session.is_some() && !keep_watching::saves_on(view) {
        return KeepButton {
            enabled: true,
            label,
            tip: keep_watching::view_tip(Some(view), true),
        };
    }
    if let Some(why) = &view.refusal {
        return disabled(why);
    }
    if view.session.is_some() && view.definition.is_some() {
        return KeepButton {
            enabled: true,
            label,
            tip: keep_watching::view_tip(Some(view), true),
        };
    }
    if view.status != KeepWatching::Off || view.definition.is_none() {
        return disabled("This cluster can't be kept watching now.");
    }
    KeepButton {
        enabled: true,
        label,
        tip: keep_watching::toggle_tip(KeepWatching::Off, false).to_owned(),
    }
}

/// Whether a feed reads its cluster now: it passes every few seconds, and what it holds is current.
pub(super) fn is_reading(telemetry: &flint_core::telemetry::ClusterTelemetry) -> bool {
    !telemetry.stopped
        // Values an earlier feed read are no read now: their age runs on.
        && !telemetry.carried
        && matches!(
            telemetry.snapshot.availability,
            Availability::Checked | Availability::Partial
        )
}

/// A watched cluster as the workspace found it, for [`build`].
pub(super) struct HomeRead {
    /// When Home last saw its feed reading it, before now.
    pub last_read: Option<Timestamp>,
    pub read: ClusterRead,
    pub status: KeepWatching,
    /// The text of its newest alert.
    pub latest_alert: Option<String>,
}

/// A watched cluster's card, with what the home screen says beside it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HomeCard {
    pub card: ClusterCard,
    pub lists: super::dashboard::ProblemLists,
    pub status: KeepWatching,
    /// Nodes and pods its feed counted.
    pub inventory: Option<(usize, usize)>,
    pub latest_alert: Option<String>,
    /// Seconds since its feed last read the cluster, when it has read it at all.
    pub age: Option<u64>,
}

/// A card's values older than this are drawn as stale. A feed that reads its cluster refreshes
/// them far more often, so one this old has stopped reading it.
pub(super) const STALE_AFTER_SECS: u64 = 120;

/// How old a card's data is, in a few words: "updated 12 s ago".
pub(super) fn age_text(seconds: u64) -> String {
    match seconds {
        0 => "updated just now".to_owned(),
        1..60 => format!("updated {seconds} s ago"),
        60..3600 => format!("updated {} min ago", seconds / 60),
        3600..86400 => format!("updated {} h ago", seconds / 3600),
        _ => format!("updated {} d ago", seconds / 86400),
    }
}

impl HomeCard {
    /// Its [`age_text`], once its feed has read the cluster.
    pub fn updated(&self) -> Option<String> {
        self.age.map(age_text)
    }

    /// Whether its data is older than [`STALE_AFTER_SECS`].
    pub fn stale(&self) -> bool {
        self.age.is_some_and(|age| age >= STALE_AFTER_SECS)
    }

    pub fn cluster(&self) -> &str {
        &self.card.cluster
    }

    /// The inventory line on the card.
    fn facts(&self) -> Option<String> {
        let mut facts = Vec::new();
        if let Some((nodes, pods)) = self.inventory {
            facts.push(format!(
                "{nodes} {}, {pods} {}",
                if nodes == 1 { "node" } else { "nodes" },
                if pods == 1 { "pod" } else { "pods" }
            ));
        }
        if let Some(version) = &self.card.version {
            facts.push(format!("Kubernetes {version}"));
        }
        (!facts.is_empty()).then(|| facts.join(" · "))
    }
}

/// The cards of `reads`, in their order. Runs off the UI thread.
pub(super) fn build(reads: Vec<HomeRead>, now: Timestamp) -> Vec<HomeCard> {
    reads
        .into_iter()
        .map(|home| {
            let telemetry = home
                .read
                .telemetry
                .as_ref()
                .filter(|_| home.read.blocked.is_none());
            let inventory = telemetry.and_then(|t| {
                let inventory = &t.snapshot.inventory;
                Some((inventory.nodes?, inventory.pods?))
            });
            // `at` moves only when what a feed read changed, so it is no read time: the age of
            // values a feed no longer refreshes counts from when Home last saw it reading.
            let age = telemetry.and_then(|t| {
                if is_reading(t) {
                    Some(0)
                } else {
                    let seen = home.last_read?;
                    Some(now.duration_since(seen).as_secs().max(0).unsigned_abs())
                }
            });

            let (card, lists) = cluster_card::card_with_lists(home.read, now);
            let live = card.state.counts();
            HomeCard {
                card,
                lists,
                status: home.status,
                inventory: inventory.filter(|_| live),
                latest_alert: home.latest_alert,
                age,
            }
        })
        .collect()
}

/// Sorts the cards worst first: by [`ClusterCard::worry`], then how many problems they have. A
/// card not read yet ranks as unknown. Clusters that rank alike keep their order.
pub(super) fn order_worst_first(watched: &mut [WatchedCard<'_>]) {
    watched.sort_by_key(|watched| {
        let card = watched.card.map(|home| &home.card);
        (
            std::cmp::Reverse(card.map_or(cluster_card::WORRY_UNKNOWN, ClusterCard::worry)),
            std::cmp::Reverse(card.map_or(0, ClusterCard::problem_count)),
        )
    });
}

/// How one watched cluster stands: the one rule Home's line and its set cards both count by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    Checked,
    Partial,
    SignIn,
    Starting,
    Unavailable,
}

/// The [`Standing`] of a watched cluster. `sign_in`: it needs a sign-in; `stopped`: paused or
/// failed; `unreachable`: no feed can read it now ([`unreachable_text`]).
pub(super) fn standing(
    sign_in: bool,
    stopped: bool,
    unreachable: bool,
    card: Option<&ClusterCard>,
) -> Standing {
    match ReadPhase::of_card(card) {
        _ if sign_in => Standing::SignIn,
        _ if stopped => Standing::Unavailable,
        // Shown from an earlier feed, a connection waiting its turn included: the one serving it
        // now has checked nothing yet.
        _ if card.is_some_and(|card| card.carried) => Standing::Starting,
        _ if unreachable => Standing::Unavailable,
        ReadPhase::Current if card.is_some_and(ClusterCard::checked_in_full) => Standing::Checked,
        ReadPhase::Current => Standing::Partial,
        ReadPhase::Unavailable | ReadPhase::TimedOut => Standing::Unavailable,
        ReadPhase::Starting => Standing::Starting,
    }
}

/// How the watched clusters stand, for the line on top of Home. Every watched cluster counts in
/// exactly one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FleetCoverage {
    pub watched: usize,
    /// Every kind could be read.
    pub checked: usize,
    /// Some kinds could not be read.
    pub partial: usize,
    /// Waiting for a sign-in the cluster can't do by itself.
    pub sign_in: usize,
    /// Shown names of watched clusters waiting for sign-in, in card order.
    pub sign_in_names: Vec<String>,
    /// Its feed shows nothing yet.
    pub starting: usize,
    /// Paused, its feed can't read it now, or it has no feed it can read
    /// ([`unreachable_text`]).
    pub unavailable: usize,
    /// Members of the large set these are of that are not kept watching: in no other count, as
    /// nothing is known of them.
    pub not_watched: usize,
}

impl FleetCoverage {
    pub fn of(watched: &[WatchedCard<'_>]) -> Self {
        let mut coverage = Self {
            watched: watched.len(),
            ..Self::default()
        };
        for watched in watched {
            match watched.standing() {
                Standing::Checked => coverage.checked += 1,
                Standing::Partial => coverage.partial += 1,
                Standing::SignIn => {
                    coverage.sign_in += 1;
                    coverage.sign_in_names.push(watched.shown.clone());
                }
                Standing::Starting => coverage.starting += 1,
                Standing::Unavailable => coverage.unavailable += 1,
            }
        }
        coverage
    }

    /// How many of them `filter` keeps on Home.
    pub fn count(&self, filter: CoverageFilter) -> usize {
        [
            (self.checked, Standing::Checked),
            (self.partial, Standing::Partial),
            (self.sign_in, Standing::SignIn),
            (self.starting, Standing::Starting),
            (self.unavailable, Standing::Unavailable),
        ]
        .into_iter()
        .filter(|(_, standing)| filter.keeps(*standing))
        .map(|(count, _)| count)
        .sum()
    }

    #[cfg(any(test, feature = "automation"))]
    pub fn line(&self) -> String {
        home_summary::line(&home_summary::coverage(self))
    }

    /// Why the problem list has no data from any watched cluster.
    pub fn no_problem_data(&self) -> String {
        if self.watched == 0 {
            return String::new();
        }
        if self.starting == self.watched {
            return "No watched cluster has been read yet.".to_owned();
        }
        let mut sentences = Vec::new();
        let fallback_sign_in = if self.sign_in_names.is_empty() {
            self.sign_in
        } else {
            sentences.push(sign_in_sentence(&self.sign_in_names));
            0
        };
        let mut reasons = Vec::new();
        for (count, singular, plural) in [
            (fallback_sign_in, "needs sign-in", "need sign-in"),
            (self.starting, "is still starting", "are still starting"),
            (self.unavailable, "is unavailable", "are unavailable"),
            (
                self.partial,
                "was only partly checked",
                "were only partly checked",
            ),
            (self.checked, "has no problem data", "have no problem data"),
        ] {
            match count {
                0 => (),
                1 => reasons.push(format!("1 cluster {singular}")),
                n if reasons.is_empty() => reasons.push(format!("{n} clusters {plural}")),
                n => reasons.push(format!("{n} {plural}")),
            }
        }
        if !reasons.is_empty() {
            sentences.push(format!("{}.", reasons.join(", ")));
        }
        sentences.join(" ")
    }
}

/// Where Home draws its watched clusters, as indices into `watched`: the Needs attention rows
/// first (sign-in needed, paused or unreachable, in `watched`'s order, with each row's reason from
/// [`WatchedCard::needs_attention`]), then the cards or the compact table's rows. Healthy, fully
/// checked clusters may fold into one line.
pub(super) struct DrawnOrder {
    pub reasons: Vec<Option<String>>,
    /// The Needs attention rows.
    pub rows: Vec<usize>,
    /// The cards drawn, in `watched`'s order (cards layout only).
    pub grid: Vec<usize>,
    /// The table's rows with something to show, then its healthy rows, each sorted (compact only).
    pub table_attention: Vec<usize>,
    pub table_healthy: Vec<usize>,
    /// Every healthy, fully checked cluster, drawn or folded.
    pub healthy: Vec<usize>,
    /// The healthy clusters fold into one line.
    pub fold: bool,
    /// One table row per watched cluster (compact only).
    pub table_rows: Vec<TableRow>,
}

impl DrawnOrder {
    /// `may_fold` is [`home_table::should_fold_healthy`] for the current filter.
    pub(super) fn new(
        watched: &[WatchedCard<'_>],
        compact: bool,
        sort: home_table::TableSort,
        may_fold: bool,
        healthy_expanded: bool,
    ) -> Self {
        let reasons: Vec<Option<String>> =
            watched.iter().map(WatchedCard::needs_attention).collect();
        let rows: Vec<usize> = (0..watched.len())
            .filter(|&i| reasons[i].is_some())
            .collect();
        let (attention, healthy) = home_table::partition_healthy(watched);
        let attention: Vec<usize> = attention
            .into_iter()
            .filter(|&i| reasons[i].is_none())
            .collect();
        let healthy: Vec<usize> = healthy
            .into_iter()
            .filter(|&i| reasons[i].is_none())
            .collect();
        let fold = !healthy.is_empty() && may_fold;
        let table_rows: Vec<TableRow> = if compact {
            watched.iter().map(TableRow::from_watched).collect()
        } else {
            Vec::new()
        };
        // The table sorts its rows (see [`home_table::table_row_groups`]); the cards keep
        // `watched`'s order.
        let (grid, table_attention, table_healthy) = if compact {
            let (attention, healthy) = home_table::table_row_groups(
                &table_rows,
                &attention,
                &healthy,
                fold,
                healthy_expanded,
                sort,
            );
            (Vec::new(), attention, healthy)
        } else {
            let grid = (0..watched.len())
                .filter(|&i| reasons[i].is_none())
                .filter(|i| !(fold && healthy.contains(i)))
                .collect();
            (grid, Vec::new(), Vec::new())
        };
        Self {
            reasons,
            rows,
            grid,
            table_attention,
            table_healthy,
            healthy,
            fold,
            table_rows,
        }
    }

    /// Every drawn cluster, in the order drawn; folded healthy clusters are left out.
    pub(super) fn drawn(&self) -> impl Iterator<Item = usize> + '_ {
        self.rows
            .iter()
            .chain(&self.grid)
            .chain(&self.table_attention)
            .chain(self.table_healthy.iter().filter(|_| !self.fold))
            .copied()
    }
}

impl WatchedCard<'_> {
    pub(super) fn read_phase(&self) -> ReadPhase {
        let phase = ReadPhase::of_card(self.card.map(|home| &home.card));
        self.coverage.display_phase(phase)
    }

    pub(super) fn standing(&self) -> Standing {
        standing(
            matches!(self.coverage, Coverage::NeedsSignIn { .. }),
            matches!(self.coverage, Coverage::Paused { .. } | Coverage::Failed(_)),
            self.unreachable.is_some(),
            self.card.map(|card| &card.card),
        )
    }

    /// The Kubernetes version read from it, as its feed gives it.
    pub(super) fn version(&self) -> Option<&str> {
        self.card.and_then(|home| home.card.version.as_deref())
    }
}

/// Sentence naming the watched clusters waiting for sign-in, capped at three.
fn sign_in_sentence(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => format!("Sign in to {only} to check its problems."),
        [first, second] => format!("Sign in to {first} and {second} to check their problems."),
        [first, second, third] => {
            format!("Sign in to {first}, {second} and {third} to check their problems.")
        }
        [first, second, third, rest @ ..] => format!(
            "Sign in to {first}, {second}, {third} and {} more to check their problems.",
            rest.len()
        ),
    }
}

/// An unwatched cluster's row, as drawn.
pub(super) struct HomeRow {
    pub cluster: String,
    pub label: String,
    pub tag: Option<ClusterTag>,
    pub keep: KeepButton,
    /// Omitted when the NOT WATCHED heading already says it.
    pub state: Option<&'static str>,
    /// What a restart goes back to while a choice for the session is set.
    pub state_tip: Option<&'static str>,
}

/// A watched cluster on the home screen.
pub(super) struct WatchedCard<'a> {
    pub cluster: String,
    /// Its name as shown.
    pub shown: String,
    /// Its state, as the store says it.
    pub coverage: Coverage,
    /// Its Keep Watching button, while it is read only as the selected cluster: once left, it
    /// would no longer be.
    pub keep: Option<KeepButton>,
    /// Its choice for this session, if one is set ([`KeepWatchView::session`]).
    pub session: Option<bool>,
    /// What a restart goes back to while that choice is set ([`keep_watching::session_tip`]).
    pub session_tip: Option<&'static str>,
    /// Its card once read; until then its name and state stand in.
    pub card: Option<&'a HomeCard>,
    /// Its Sign in, or why it is disabled.
    pub sign_in: Option<Result<CardSignIn, &'static str>>,
    /// The cluster whose sign-in its sign-in waits for, if it waits.
    pub waiting_for: Option<String>,
    /// Whether its waiting Sign in click can be withdrawn here: a Cancel in place of Sign in.
    pub cancel: bool,
    /// Why its card shows no values, or a note beside carried ones: a connection issue
    /// ([`unreachable_text`]) or a blocked cluster whose current card has not arrived yet.
    pub unreachable: Option<String>,
    /// Its alerts are off while others' are on ([`super::alert_reach::Reach::is_muted`]).
    pub alerts_off: bool,
    /// Its state word when kubeconfig does not list it ([`Self::unreachable`] says why): it can
    /// only be stopped being watched here.
    pub missing: Option<&'static str>,
}

impl WatchedCard<'_> {
    /// Why it is a compact row under "Needs attention" rather than a card, if so (#1296): it
    /// needs a sign-in, it is paused, or its feed can't reach it and it shows no values. Decided
    /// by its state in the store, so a card's own brief read hiccup never moves it out of the
    /// grid; one waiting for its turn to connect, or showing values carried from an earlier
    /// feed, stays a card.
    pub fn needs_attention(&self) -> Option<String> {
        let reason = || {
            self.unreachable
                .clone()
                .or_else(|| self.card.and_then(|card| card.card.state.note()))
        };
        let shows_values = self.card.is_some_and(|card| card.card.state.counts());
        match &self.coverage {
            _ if self.missing.is_some() => reason(),
            Coverage::NeedsSignIn { .. } => Some(reason().unwrap_or_else(|| {
                format!(
                    "Sign-in needed. {}",
                    sign_in_step(matches!(self.sign_in, Some(Ok(_))))
                )
            })),
            Coverage::Paused { .. } => reason(),
            Coverage::Unreachable { .. } | Coverage::Failed(_) if !shows_values => reason(),
            _ => None,
        }
    }
}

/// What the home screen draws.
pub(super) struct HomeView<'a> {
    /// Watched clusters matching the active filter, in display order.
    pub watched: Vec<WatchedCard<'a>>,
    /// Total watched clusters before filtering.
    pub total_watched: usize,
    /// The summary counts only the members of the set in `filter`: a large one, opened on Home.
    pub counts_set: bool,
    pub versions: Option<Skew>,
    pub coverage: FleetCoverage,
    /// The saved cluster sets, worst first.
    pub sets: Vec<HomeSet>,
    /// Names of saved cluster sets, for the Set filter control.
    pub set_names: Vec<String>,
    pub unwatched: Vec<HomeRow>,
    pub problems: CrossClusterProblems,
    /// The workloads with a problem on several clusters, and the fleet actions on each.
    pub fleet: Vec<HomeFleet>,
    /// The cards are ordered worst first, and not in the sidebar's order.
    pub worst_first: bool,
    /// Active layout (cards or compact table).
    pub layout: HomeLayout,
    /// Active sort for compact table mode.
    pub sort: TableSort,
    /// Whether healthy, fully checked clusters are expanded instead of folded.
    pub healthy_expanded: bool,
    /// Active Home filter (name follows the sidebar filter; set/severity/coverage are local).
    pub filter: HomeFilter,
    /// The clusters with something held or not checked for it, before the filters.
    pub held_clusters: HeldClusters,
    /// New and resolved incidents per cluster since the user last looked (#1307).
    pub since_last_looked: Option<SinceLastLooked>,
    /// Which of the watched clusters post alerts, whatever the filter shows.
    pub reach: super::alert_reach::Reach,
    /// Why the last Sign in was refused.
    pub error: Option<String>,
    /// Why saved watches and alerts are stopped, if `settings.toml` is not in force.
    pub paused: Option<String>,
    /// The sign-ins of several clusters at once (#1306).
    pub sign_ins: HomeSignIns,
}

impl HomeView<'_> {
    fn order(&self) -> DrawnOrder {
        DrawnOrder::new(
            &self.watched,
            self.layout == HomeLayout::Compact,
            self.sort,
            home_table::should_fold_healthy(&self.filter, self.healthy_expanded),
            self.offers_fold(),
        )
    }

    /// Whether the healthy clusters are expanded and could fold: a filter that shows them all
    /// anyway offers no fold.
    fn offers_fold(&self) -> bool {
        self.healthy_expanded && home_table::should_fold_healthy(&self.filter, false)
    }

    /// What `filter` leaves out of the clusters the summary counts, which is what its links set.
    fn summary_filter(&self) -> HomeFilter {
        let mut filter = self.filter.clone();
        if self.counts_set {
            filter.set = None;
        }
        filter
    }

    /// The watched clusters drawn, in the order drawn: not one filtered out or folded.
    pub(super) fn drawn_clusters(&self) -> Vec<String> {
        self.order()
            .drawn()
            .map(|i| self.watched[i].cluster.clone())
            .collect()
    }
}

/// Like coverage, the summary includes every watched cluster before filtering, or every watched
/// member of a large set open on Home.
pub(super) fn versions(watched: &[WatchedCard<'_>]) -> Option<Skew> {
    super::version_skew::summary(
        watched
            .iter()
            .map(|item| (item.cluster.as_str(), item.shown.as_str(), item.version())),
    )
}

fn section_title(text: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted_foreground)
        .child(text)
}

fn open_button(id: String, cluster: &str, shown: &str) -> Button {
    Button::new(SharedString::from(id))
        .xsmall()
        .outline()
        .label("Open")
        .accessibility_label(format!("Open {shown}"))
        .tooltip(format!(
            "Select {shown}, as a click on it in the sidebar does."
        ))
        .on_click(registry::on_click(SelectCluster {
            cluster: cluster.to_owned(),
        }))
}

/// A card's Sign in. Deliberately not a registered action: no command palette entry, key
/// binding or automation `dispatch` reaches it, only a click (or Enter or Space on it).
pub(super) fn sign_in_button(target: &CardSignIn, shown: &str, on_sign_in: &OnSignIn) -> Button {
    let (target, on_sign_in) = (target.clone(), Rc::clone(on_sign_in));
    Button::new(SharedString::from(format!(
        "home-sign-in-{}",
        target.cluster
    )))
    .xsmall()
    .primary()
    .label("Sign In Once")
    .accessibility_label(format!("Sign in once to {shown}"))
    .tooltip(format!(
        "Run {shown}'s sign-in command once, now. {}",
        home_sign_in::afterwards(&[(shown.to_owned(), target.resumes)])
    ))
    // not-an-action: the click is the consent for one sign-in run.
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        on_sign_in(target.clone(), cx);
    })
}

/// A card's Sign in that can't be used now, saying why ([`card_sign_in`]).
pub(super) fn disabled_sign_in_button(cluster: &str, shown: &str, why: &'static str) -> Button {
    Button::new(SharedString::from(format!("home-sign-in-{cluster}")))
        .xsmall()
        .outline()
        .label("Sign In Once")
        .accessibility_label(format!("Sign in once to {shown}, unavailable"))
        .disabled(true)
        .tooltip(why)
}

/// The Cancel of a card whose Sign in click waits for the sign-in slot: it withdraws the click,
/// and nothing runs.
pub(super) fn cancel_sign_in_button(cluster: &str, shown: &str) -> Button {
    Button::new(SharedString::from(format!("home-cancel-sign-in-{cluster}")))
        .xsmall()
        .ghost()
        .label("Cancel")
        .accessibility_label(format!("Cancel the sign-in to {shown}"))
        .tooltip("Withdraw this sign-in before it starts.")
        .on_click(registry::on_click(CancelSignIn {
            cluster: cluster.to_owned(),
        }))
}

/// Opens the kubeconfig files Flint reads, for a watched cluster none of them defines.
fn kubeconfig_paths_button(cluster: &str, shown: &str) -> Button {
    Button::new(SharedString::from(format!("home-paths-{cluster}")))
        .xsmall()
        .outline()
        .label("Open Settings")
        .accessibility_label(format!("Open the kubeconfig files settings for {shown}"))
        .tooltip("Add or change the kubeconfig files Flint reads")
        .on_click(registry::on_click(ShowSettingsSection {
            section: Section::Paths,
        }))
}

/// Forgets the watch of a cluster that is not in kubeconfig, `session`: one for this session only.
fn stop_missing_button(cluster: &str, shown: &str, session: bool) -> Button {
    Button::new(SharedString::from(format!("home-stop-missing-{cluster}")))
        .xsmall()
        .ghost()
        .label("Stop Watching")
        .accessibility_label(format!("Stop watching {shown}"))
        .tooltip(if session {
            "Remove this row. The watch was for this session only and does not start again."
        } else {
            "Forget this saved watch. It does not start again if the context returns."
        })
        .on_click(registry::on_click(StopWatchingMissingCluster {
            cluster: cluster.to_owned(),
        }))
}

pub(super) fn card_grid() -> Div {
    h_flex().w_full().flex_wrap().items_stretch().gap_3()
}

pub(super) fn card_column() -> Div {
    v_flex()
        .w(px(CARD_WIDTH))
        .max_w_full()
        .min_w_0()
        .flex_none()
        .gap_1()
}

/// A watched cluster's state word, or what its sign-in waits for, with its tooltip.
fn status_of(watched: &WatchedCard<'_>) -> (SharedString, String) {
    let text = SharedString::from(match (watched.missing, &watched.waiting_for) {
        (Some(word), _) => keep_watching::for_session(word, watched.session),
        (None, Some(wait)) => keep_watching::for_session(wait, watched.session),
        (None, None) => watched.read_phase().word().map_or_else(
            || state_word(&watched.coverage, watched.session),
            |word| keep_watching::for_session(word, watched.session),
        ),
    });
    let text = if watched.alerts_off {
        SharedString::from(format!("{text} · alerts off"))
    } else {
        text
    };
    let tip = match watched.session_tip {
        Some(tip) => format!("{text}. {tip}"),
        None => text.to_string(),
    };
    (text, tip)
}

/// A watched cluster's status dot and state word.
fn status_element(watched: &WatchedCard<'_>, theme: &Theme) -> Div {
    let cluster = &watched.cluster;
    let (status_text, status_tip) = status_of(watched);
    // Red and amber dots on Home mean problem severity only (#1297): a cluster that is not
    // currently watching gets a muted ring rather than a warning-coloured dot.
    let current = watched.coverage.watching() && watched.read_phase() == ReadPhase::Current;
    let status_color = if !current {
        theme.muted_foreground
    } else {
        theme.success
    };
    h_flex()
        .gap_1()
        .min_w_0()
        .child(super::theme::status_dot(status_color, current))
        .child(
            div()
                .id(SharedString::from(format!("home-status-{cluster}")))
                .aria_label(status_text.clone())
                .text_color(theme.muted_foreground)
                .truncate()
                .child(status_text)
                .tooltip(move |window, cx| Tooltip::new(status_tip.clone()).build(window, cx))
                .test_support(),
        )
}

/// A watched cluster's Cancel, Sign in once and Keep Watching, those it shows.
fn watched_actions(watched: &WatchedCard<'_>, on_sign_in: &OnSignIn) -> Div {
    let WatchedCard {
        cluster,
        shown,
        keep,
        sign_in,
        waiting_for,
        cancel,
        ..
    } = watched;
    h_flex()
        .flex_none()
        .gap_1()
        // A click waiting for the sign-in slot can be withdrawn, and is never clicked again
        // meanwhile.
        .when(*cancel, |el| {
            el.child(cancel_sign_in_button(cluster, shown))
        })
        .when_some(
            sign_in.as_ref().filter(|_| waiting_for.is_none()),
            |el, sign_in| match sign_in {
                Ok(target) => el.child(sign_in_button(target, shown, on_sign_in)),
                Err(why) => el.child(disabled_sign_in_button(cluster, shown, why)),
            },
        )
        .when_some(keep.as_ref(), |el, keep| {
            el.child(keep_button_element(cluster, shown, keep))
        })
}

/// A watched cluster that needs attention, as one compact row (#1296): its name, `reason`, its
/// state, Open and Sign in once (or Cancel). The row itself takes no click: only its buttons act,
/// so nothing but Sign in once starts a sign-in.
/// The least width of an attention row's reason, beside a long name and state.
const NOTE_MIN_WIDTH: f32 = 80.;

fn render_attention(
    watched: &WatchedCard<'_>,
    reason: String,
    on_sign_in: &OnSignIn,
    handle: &FocusHandle,
    theme: &Theme,
) -> Stateful<Div> {
    let cluster = &watched.cluster;
    let shown = &watched.shown;
    let (status_text, _) = status_of(watched);
    let tag = watched.card.and_then(|card| card.card.tag);
    let tip = reason.clone();
    let label = format!("{shown}: {reason} ({status_text})");
    // The name, reason and state share what the buttons leave and truncate; in a pane too narrow
    // for them and the buttons, the buttons wrap below rather than past the edge.
    let info = h_flex()
        .flex_1()
        .min_w(px(180.))
        .gap_2()
        .child(
            h_flex()
                .flex_shrink(1.)
                .max_w(px(200.))
                .min_w(px(60.))
                .gap_1()
                .text_sm()
                .child(cluster_card::cluster_name(shown))
                .when_some(tag, |el, tag| el.child(tag_dot(cluster, tag, theme))),
        )
        .child(
            div()
                .id(SharedString::from(format!("home-note-{cluster}")))
                .aria_label(reason.clone())
                .flex_1()
                // Always some of the reason to read and to hover for the whole of it.
                .min_w(px(NOTE_MIN_WIDTH))
                .truncate()
                .text_color(if matches!(watched.coverage, Coverage::Paused { .. }) {
                    theme.muted_foreground
                } else {
                    theme.warning
                })
                .child(reason)
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .test_support(),
        )
        .child(
            status_element(watched, theme)
                .flex_shrink(1.)
                .max_w(px(160.)),
        );
    h_flex()
        .id(SharedString::from(format!("home-attention-{cluster}")))
        .track_focus(handle)
        .aria_label(label)
        .w_full()
        .flex_wrap()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_sm()
        .text_xs()
        .child(info)
        .child(
            h_flex()
                .flex_none()
                .gap_1()
                // Open first: moving across Home's clusters lands on it, never on Sign in once.
                .map(|el| {
                    if watched.missing.is_some() {
                        // Nothing to open. Its files first, so moving across Home's clusters
                        // never lands on the button that forgets one.
                        el.child(kubeconfig_paths_button(cluster, shown)).child(
                            stop_missing_button(cluster, shown, watched.session.is_some()),
                        )
                    } else {
                        el.child(open_button(format!("home-open-{cluster}"), cluster, shown))
                            .child(watched_actions(watched, on_sign_in))
                    }
                }),
        )
}

fn render_watched(
    watched: &WatchedCard<'_>,
    actions: &CardActions,
    on_sign_in: &OnSignIn,
    focus: &FocusHandle,
    card_handle: &FocusHandle,
    reveals: &mut Reveals<'_>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let WatchedCard {
        cluster,
        shown,
        card,
        unreachable,
        ..
    } = watched;
    let (status_text, _) = status_of(watched);
    let placeholder = unreachable
        .as_deref()
        .unwrap_or(super::dashboard::CHECKING_CLUSTER);
    let body = match card {
        Some(card) => render_card(
            &card.card,
            actions,
            focus,
            theme,
            CardLayout::Home,
            &mut |key, part| reveals.block(key, part, cx).into_any_element(),
        )
        .w_full()
        .flex_grow_1()
        .when_some(card.facts(), |el, facts| {
            el.child(
                div()
                    .id(SharedString::from(format!("home-facts-{cluster}")))
                    .aria_label(facts.clone())
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(facts)
                    .test_support(),
            )
        })
        .when_some(card.updated(), |el, text| {
            let stale = card.stale();
            let text = if stale {
                format!("{text} (stale)")
            } else {
                text
            };
            el.child(
                div()
                    .id(SharedString::from(format!("home-age-{cluster}")))
                    .aria_label(text.clone())
                    .px_1()
                    .text_xs()
                    .text_color(if stale {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    })
                    .truncate()
                    .child(text)
                    .test_support(),
            )
        })
        .when_some(card.latest_alert.as_ref(), |el, alert| {
            let text = format!("Latest alert: {alert}");
            el.child(
                div()
                    .id(SharedString::from(format!("home-alert-{cluster}")))
                    .aria_label(text.clone())
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(text)
                    .test_support(),
            )
        })
        .test_support()
        .into_any_element(),
        // Not read yet: the name and state, in a card's place.
        None => v_flex()
            .w_full()
            .flex_grow_1()
            .p_3()
            .gap_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(
                reveals.block(
                    format!("set-card-open-{cluster}"),
                    cluster_card::home_header(
                        cluster,
                        shown,
                        cluster_card::cluster_name(shown)
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD),
                        focus,
                        Box::new(SelectCluster {
                            cluster: cluster.clone(),
                        }),
                    ),
                    cx,
                ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("home-note-{cluster}")))
                    .aria_label(placeholder.to_owned())
                    .text_xs()
                    // Two lines at most, as a card's note: the reason may be long, and the grid
                    // keeps its row heights. The whole of it is in the tooltip.
                    .line_height(rems(1.))
                    .line_clamp(2)
                    .text_ellipsis()
                    .when_some(unreachable.clone(), |el, full| {
                        el.tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                    })
                    .text_color(if unreachable.is_some() {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    })
                    .child(placeholder.to_owned())
                    .test_support(),
            )
            .into_any_element(),
    };
    card_column()
        .id(SharedString::from(format!("home-card-{cluster}")))
        .track_focus(card_handle)
        .aria_label(match card {
            Some(card) => format!("{} ({status_text})", card.card.description()),
            None => match unreachable {
                Some(why) => format!("{shown}: {why} ({status_text})"),
                None => format!("{shown} ({status_text})"),
            },
        })
        .child(body)
        .child(
            reveals.block(
                format!("watched-{cluster}"),
                h_flex()
                    .px_1()
                    .gap_2()
                    .justify_between()
                    .text_xs()
                    .child(status_element(watched, theme))
                    .child(watched_actions(watched, on_sign_in)),
                cx,
            ),
        )
}

pub(super) fn row_state(coverage: &Coverage) -> Option<&'static str> {
    match coverage {
        Coverage::NotWatched | Coverage::Idle => None,
        _ => Some(coverage.word()),
    }
}

fn order_label(worst_first: bool) -> &'static str {
    if worst_first {
        "Card order: worst first. Activate for sidebar order."
    } else {
        "Card order: sidebar order. Activate for worst first."
    }
}

/// The toggle between worst first and sidebar order, over the rows and cards alike.
fn order_button(worst_first: bool) -> Button {
    Button::new("home-order")
        .xsmall()
        .ghost()
        .label(if worst_first {
            "Worst first"
        } else {
            "Sidebar order"
        })
        .accessibility_label(order_label(worst_first))
        .tooltip(if worst_first {
            "Clusters with the worst problems come first. Click for the sidebar's order."
        } else {
            "Clusters follow the sidebar's order. Click to put the worst problems first."
        })
        .on_click(registry::on_click(ToggleHomeOrder))
}

fn render_row(row: &HomeRow, theme: &Theme) -> impl IntoElement {
    let cluster = &row.cluster;
    let label = match row.state {
        Some(state) => format!("{}: {state}", row.label),
        None => row.label.clone(),
    };
    h_flex()
        .id(SharedString::from(format!("home-row-{cluster}")))
        .aria_label(label)
        .w_full()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_sm()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .text_sm()
                .child(cluster_card::cluster_name(&row.label))
                .when_some(row.tag, |el, tag| el.child(tag_dot(cluster, tag, theme))),
        )
        .when_some(row.state, |el, state| {
            el.child(
                div()
                    .id(SharedString::from(format!("home-row-state-{cluster}")))
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(state)
                    .when_some(row.state_tip, |el, tip| {
                        el.tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                    }),
            )
        })
        .child(open_button(
            format!("home-open-{cluster}"),
            cluster,
            &row.label,
        ))
        .child(keep_button_element(cluster, &row.label, &row.keep))
        .test_support()
}

/// A cluster's Keep Watching button on Home, on its row or its card.
pub(super) fn keep_button_element(cluster: &str, label: &str, keep: &KeepButton) -> Button {
    Button::new(SharedString::from(format!("home-keep-{cluster}")))
        .xsmall()
        .ghost()
        .label(keep.label)
        .accessibility_label(format!("{}: {label}", keep.label))
        .disabled(!keep.enabled)
        .tooltip(keep.tip.clone())
        .on_click(registry::on_click(ToggleKeepWatching {
            cluster: cluster.to_owned(),
        }))
}

/// One fleet action's button on a workload of [`render_fleet`]: what a click performs, or
/// disabled, saying why.
fn fleet_button(
    id: String,
    label: String,
    on: &str,
    offer: &Result<super::registry::FleetFromHomeProblem, String>,
    focus: &FocusHandle,
) -> Button {
    let button = Button::new(SharedString::from(id))
        .xsmall()
        .outline()
        .accessibility_label(format!("{label} {on}"))
        .label(label);
    match offer {
        Ok(action) => button
            .tooltip(
                "Review and dry-run it on each of these clusters first. Nothing changes before \
                 you confirm the plan.",
            )
            .on_click(registry::on_click_in(focus.clone(), action.clone())),
        Err(why) => button.disabled(true).tooltip(why.clone()),
    }
}

/// The workloads with a problem on several watched clusters, each with the fleet actions that
/// act on it on those clusters (UP-103). A click opens the same review as a cluster set's.
fn render_fleet(
    fleet: &[HomeFleet],
    focus: &FocusHandle,
    reveals: &mut Reveals<'_>,
    theme: &Theme,
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .id("home-fleet")
        .gap_1()
        .max_w(px(720.))
        .child(section_title("SAME WORKLOAD ON SEVERAL CLUSTERS", theme))
        .children(fleet.iter().map(|entry| {
            let workload = &entry.workload;
            // Each name after its length, so no two entries share an id.
            let key = format!(
                "{}-{}:{}-{}:{}",
                workload.plural(),
                workload.namespace.len(),
                workload.namespace,
                workload.name.len(),
                workload.name
            );
            let count = entry.shown.len();
            let text = entry.text();
            let row = h_flex()
                .id(SharedString::from(format!("home-fleet-{key}")))
                .aria_label(text.clone())
                .w_full()
                .gap_2()
                .px_2()
                .py_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .truncate()
                        .child(text.clone()),
                )
                .child(fleet_button(
                    format!("home-fleet-restart-{key}"),
                    HomeFleet::label("Restart", count),
                    &text,
                    &entry.restart,
                    focus,
                ))
                .when_some(entry.scale.as_ref(), |el, scale| {
                    el.child(fleet_button(
                        format!("home-fleet-scale-{key}"),
                        HomeFleet::label("Scale", count),
                        &text,
                        scale,
                        focus,
                    ))
                })
                .test_support();
            reveals.block(format!("fleet-{key}"), row, cx)
        }))
        .test_support()
}

/// Where Home's first critical problem and its first warning are drawn.
#[derive(Clone)]
pub(super) struct ProblemAnchors {
    critical: ScrollAnchor,
    warning: ScrollAnchor,
}

impl ProblemAnchors {
    pub(super) fn new(scroll: &ScrollHandle) -> Self {
        Self {
            critical: ScrollAnchor::for_handle(scroll.clone()),
            warning: ScrollAnchor::for_handle(scroll.clone()),
        }
    }

    pub(super) fn of(&self, severity: ProblemSeverity) -> &ScrollAnchor {
        match severity {
            ProblemSeverity::Critical => &self.critical,
            ProblemSeverity::Warning => &self.warning,
        }
    }
}

/// Scrolls `anchor` to the top of Home.
pub(super) fn jump(anchor: &ScrollAnchor, window: &mut Window, cx: &mut App) {
    anchor.scroll_to(window, cx);
    window.refresh();
    // GPUI applies the offset in its own next-frame callback. Redraw after it runs.
    window.on_next_frame(|window, _| window.refresh());
}

/// The block holding the Watched toolbar, whose filters say what is shown.
pub(super) const TOOLBAR_BLOCK: &str = "order";

/// The keys of the blocks that draw `cluster`, as a row needing attention, a card or a table row.
pub(super) fn cluster_blocks(cluster: &str) -> [String; 4] {
    [
        format!("attention-row-{cluster}"),
        format!("set-card-open-{cluster}"),
        format!("watched-{cluster}"),
        format!("table-row-{cluster}"),
    ]
}

/// The focus scope `cluster` is drawn in: the same ones Left and Right move between.
pub(super) fn cluster_handle(blocks: &RevealBlocks, cluster: &str) -> Option<FocusHandle> {
    ["attention", "card"]
        .into_iter()
        .find_map(|kind| blocks.handle(&format!("{kind}-{cluster}")))
}

/// The focus scope and scroll position of the home screen.
pub(super) struct HomeScroll<'a> {
    pub scope: &'a FocusHandle,
    pub scroll: &'a ScrollHandle,
    pub problem_anchors: ProblemAnchors,
    pub blocks: &'a RevealBlocks,
    /// The screen itself has focus, as Tab leaves it: it shows the pane's ring.
    pub focused: bool,
}

/// Moves focus across Home's watched cluster cards by `step` (+1 right, -1 left), landing on the
/// target card's Open header and revealing it.
fn move_card(
    cards: &[FocusHandle],
    step: isize,
    after: &AfterMove,
    window: &mut Window,
    cx: &mut App,
) {
    if cards.is_empty() {
        return;
    }
    let at = cards
        .iter()
        .position(|card| card.contains_focused(window, cx));
    let next = match at {
        Some(at) => (at as isize + step).rem_euclid(cards.len() as isize) as usize,
        None if step > 0 => 0,
        None => cards.len() - 1,
    };
    window.focus(&cards[next], cx);
    cycle_focus_within(&cards[next], true, window, cx);
    after(window, cx);
}

/// Jumps focus to the first row of Home's problem list, or scrolls the section into view when it
/// has no focusable rows.
fn focus_problems(
    problems: &FocusHandle,
    scope: &FocusHandle,
    scroll: &ScrollHandle,
    after: &AfterMove,
    window: &mut Window,
    cx: &mut App,
) {
    window.focus(problems, cx);
    cycle_focus_within(problems, true, window, cx);
    if problems.is_focused(window) {
        window.focus(scope, cx);
        scroll.set_offset(point(px(0.), px(0.)));
        window.refresh();
    } else {
        after(window, cx);
    }
}

/// The hint while no cluster is kept watching. Not while `settings.toml` is not in force: some
/// may be, and the notice on top says why none shows.
fn no_watched(view: &HomeView<'_>, theme: &Theme) -> Option<impl IntoElement + use<>> {
    view.paused.is_none().then(|| {
        div()
            .id("home-no-watched")
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(
                "No cluster is kept watching. Keep one watching to see its health here \
                 without selecting it.",
            )
            .test_support()
    })
}

/// Draws the home screen. A click on a card performs what `actions` names, from `focus`.
pub(super) fn render(
    view: &HomeView<'_>,
    actions: &CardActions,
    clicks: &SignInClicks,
    focus: &FocusHandle,
    HomeScroll {
        scope,
        scroll,
        problem_anchors,
        blocks,
        focused,
    }: HomeScroll<'_>,
    alerts: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let on_sign_in = &clicks.one;
    let mut reveals = Reveals::new(blocks, scroll);
    let compact = view.layout == HomeLayout::Compact;
    let summary_filter = view.summary_filter();
    let order = view.order();
    let fold_healthy = order.fold;
    let mut content = v_flex()
        .gap_4()
        .child(
            reveals.block(
                "header",
                h_flex()
                    .gap_2()
                    .items_start()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_lg().child("Home"))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                "Clusters kept watching show their health here. Opening this \
                     screen connects nothing.",
                            )),
                    )
                    // The alerts inbox, which reads only what is already held.
                    .children(alerts.map(|alerts| div().flex_none().child(alerts))),
                cx,
            ),
        )
        .when_some(view.paused.clone(), |el, why| {
            el.child(
                reveals.block(
                    "settings-paused",
                    div()
                        .id("home-settings-paused")
                        .aria_label(why.clone())
                        .text_sm()
                        .text_color(theme.danger)
                        .child(why)
                        .test_support(),
                    cx,
                ),
            )
        })
        .when(view.coverage.watched > 0, |el| {
            el.child(
                v_flex()
                    .gap_1()
                    .child(reveals.block(
                        "summary-health",
                        home_summary::render_counts(
                            "home-health",
                            home_summary::health(&view.coverage, &view.problems),
                            &summary_filter,
                            theme,
                        ),
                        cx,
                    ))
                    .child(reveals.block(
                        "summary-coverage",
                        home_summary::render_counts(
                            "home-coverage",
                            home_summary::coverage(&view.coverage),
                            &summary_filter,
                            theme,
                        ),
                        cx,
                    ))
                    .when_some(view.versions.as_ref(), |el, versions| {
                        el.child(reveals.block(
                            "summary-versions",
                            home_summary::render_versions(versions, &summary_filter, theme),
                            cx,
                        ))
                    }),
            )
        })
        // With nothing read of the set on Home, counts of 0 would read as healthy.
        .when(view.counts_set && view.coverage.watched == 0, |el| {
            let note = home_summary::none_watched(view.coverage.not_watched);
            el.child(
                div()
                    .id("home-set-not-watched")
                    .aria_label(note.clone())
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(note)
                    .test_support(),
            )
        })
        .when_some(view.since_last_looked.as_ref(), |el, summary| {
            el.child(super::since_last_looked::render(summary, theme))
        })
        .children(super::alert_center::undo::render(cx))
        .when_some(view.error.clone(), |el, error| {
            el.child(
                div()
                    .id("home-error")
                    .aria_label(error.clone())
                    .text_sm()
                    .text_color(theme.danger)
                    .child(error)
                    .test_support(),
            )
        });
    let (problems_handle, reveal): (Option<FocusHandle>, AfterMove) = if view.coverage.watched > 0 {
        let handle = reveals.handle("problems-section", cx);
        let (problems, reveal) = view.problems.render_with_anchors(
            scope,
            scroll,
            theme,
            Some((problem_anchors.critical, problem_anchors.warning)),
        );
        content = content.child(div().track_focus(&handle).child(problems));
        (Some(handle), reveal)
    } else {
        (None, Rc::new(|_, _| {}))
    };
    if !view.sets.is_empty() {
        content = content.child(
            v_flex()
                .gap_2()
                .child(section_title("CLUSTER SETS", theme))
                .child(reveals.block("home-sets", home_sets::render(&view.sets, theme), cx)),
        );
    }
    let mut card_handles = Vec::with_capacity(view.watched.len());
    if view.total_watched == 0 && !view.filter.is_active() {
        content = content.children(no_watched(view, theme));
    } else {
        let severity_btn = {
            let active = view.filter.severity != SeverityFilter::All;
            let btn = Button::new("home-filter-severity")
                .xsmall()
                .label(view.filter.severity.label())
                .accessibility_label(format!(
                    "Filter by severity: {}. Activate to cycle.",
                    view.filter.severity.label()
                ))
                .tooltip("Filter watched clusters by health severity.")
                .on_click(registry::on_click(CycleHomeSeverityFilter));
            if active { btn.outline() } else { btn.ghost() }
        };
        let coverage_btn = {
            let active = view.filter.coverage != CoverageFilter::All;
            let btn = Button::new("home-filter-coverage")
                .xsmall()
                .label(view.filter.coverage.label())
                .accessibility_label(format!(
                    "Filter by coverage: {}. Activate to cycle.",
                    view.filter.coverage.label()
                ))
                .tooltip("Filter watched clusters by telemetry coverage.")
                .on_click(registry::on_click(CycleHomeCoverageFilter));
            if active { btn.outline() } else { btn.ghost() }
        };
        let toolbar = h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(section_title("WATCHED", theme))
            // The table sorts by its column headers instead.
            .when(!compact, |el| el.child(order_button(view.worst_first)))
            .child(
                Button::new("home-layout")
                    .xsmall()
                    .ghost()
                    .label(if compact { "Compact table" } else { "Cards" })
                    .accessibility_label(if compact {
                        "Layout: compact table. Activate for cards."
                    } else {
                        "Layout: cards. Activate for compact table."
                    })
                    .tooltip(if compact {
                        "Showing compact table. Click to switch to cluster cards."
                    } else {
                        "Showing cluster cards. Click to switch to compact table."
                    })
                    .on_click(registry::on_click(ToggleHomeLayout)),
            )
            .child(severity_btn)
            .child(coverage_btn)
            .when(
                view.held_clusters.offers_filter() || view.filter.held,
                |el| {
                    let label = view.held_clusters.label();
                    let active = view.filter.held;
                    let btn = Button::new("home-filter-held")
                        .xsmall()
                        .label(label.clone())
                        .accessibility_label(format!(
                            "Filter by holds: {label}. Activate to {}.",
                            if active {
                                "show all"
                            } else {
                                "show only these"
                            }
                        ))
                        .tooltip(
                            "Show only watched clusters with a paused or held autoscaler or a \
                             protected node, and those not checked for one.",
                        )
                        .selected(active)
                        .toggled(active)
                        .on_click(registry::on_click(ToggleHomeHeldFilter));
                    el.child(if active { btn.outline() } else { btn.ghost() })
                },
            )
            .when(!view.set_names.is_empty(), |el| {
                let active = view.filter.set.is_some();
                let label = match &view.filter.set {
                    Some(name) => format!("Set: {name}"),
                    None => "All sets".to_owned(),
                };
                let btn = Button::new("home-filter-set")
                    .xsmall()
                    .label(label.clone())
                    .accessibility_label(format!(
                        "Filter by cluster set: {label}. Activate to cycle."
                    ))
                    .tooltip("Filter watched clusters to a saved cluster set.")
                    .on_click(registry::on_click(CycleHomeSetFilter));
                el.child(if active { btn.outline() } else { btn.ghost() })
            })
            .when(view.filter.version != VersionFilter::All, |el| {
                el.child(
                    div()
                        .id("home-filter-version")
                        .text_xs()
                        .child(view.filter.version.label())
                        .test_support(),
                )
            })
            .when(!view.filter.query.trim().is_empty(), |el| {
                let query = view.filter.query.trim().to_owned();
                el.child(
                    div()
                        .id("home-filter-query")
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Sidebar filter: {query}"))
                        .test_support(),
                )
            })
            .when(view.filter.has_local_filters(), |el| {
                el.child(
                    Button::new("home-filter-clear")
                        .xsmall()
                        .ghost()
                        .label("Clear Filters")
                        .accessibility_label("Clear Home filters")
                        .tooltip("Reset Home severity, coverage, held, version and set filters.")
                        .on_click(registry::on_click(ClearHomeFilters)),
                )
            })
            .when(view.total_watched > 0 && view.filter.is_active(), |el| {
                el.child(
                    div()
                        .id("home-filter-count")
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Showing {} of {}",
                            view.watched.len(),
                            view.total_watched
                        ))
                        .test_support(),
                )
            });

        let mut watched_section = v_flex()
            .gap_2()
            .child(reveals.block(TOOLBAR_BLOCK, toolbar, cx));

        if view.total_watched == 0 {
            watched_section = watched_section.children(no_watched(view, theme));
        } else if view.watched.is_empty() {
            watched_section = watched_section.child(
                div()
                    .id("home-filter-empty")
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No watched clusters match the current filter.")
                    .test_support(),
            );
        }
        // Over the clusters it is for, whose own rows still offer each one's sign-in.
        if let Some(sign_ins) = home_sign_in::render(&view.sign_ins, &clicks.several, theme) {
            watched_section = watched_section.child(reveals.block("sign-ins", sign_ins, cx));
        }
        // Those that need attention are compact rows above the cards or table, in the view's
        // order, and Home's filters apply to them as to the rest.
        if !order.rows.is_empty() {
            let rows: Vec<_> = order
                .rows
                .iter()
                .map(|&idx| {
                    let watched = &view.watched[idx];
                    let handle = reveals.handle(format!("attention-{}", watched.cluster), cx);
                    // Left and Right move across these rows too, before the cards.
                    card_handles.push(handle.clone());
                    let row = render_attention(
                        watched,
                        order.reasons[idx].clone().unwrap_or_default(),
                        on_sign_in,
                        &handle,
                        theme,
                    )
                    .test_support();
                    reveals.block(format!("attention-row-{}", watched.cluster), row, cx)
                })
                .collect();
            watched_section = watched_section.child(
                v_flex()
                    .gap_1()
                    .max_w(px(720.))
                    .child(section_title("NEEDS ATTENTION", theme))
                    .child(
                        v_flex()
                            .id("home-attention")
                            .gap_px()
                            .children(rows)
                            .test_support(),
                    ),
            );
        }
        if compact && !(order.table_attention.is_empty() && order.table_healthy.is_empty()) {
            let group = |indices: &[usize]| -> Vec<(&WatchedCard<'_>, TableRow)> {
                indices
                    .iter()
                    .map(|&idx| (&view.watched[idx], order.table_rows[idx].clone()))
                    .collect()
            };
            let attention_rows = group(&order.table_attention);
            let healthy_rows = group(&order.table_healthy);
            watched_section = watched_section.child(home_table::render_table(
                &attention_rows,
                &healthy_rows,
                fold_healthy,
                view.offers_fold(),
                view.sort,
                on_sign_in,
                &mut card_handles,
                &mut reveals,
                theme,
                cx,
            ));
        } else if !compact {
            if !order.grid.is_empty() {
                let cards: Vec<_> = order
                    .grid
                    .iter()
                    .map(|&idx| {
                        let watched = &view.watched[idx];
                        let card_handle = reveals.handle(format!("card-{}", watched.cluster), cx);
                        card_handles.push(card_handle.clone());
                        render_watched(
                            watched,
                            actions,
                            on_sign_in,
                            focus,
                            &card_handle,
                            &mut reveals,
                            cx,
                        )
                        .test_support()
                    })
                    .collect();
                watched_section = watched_section
                    .child(card_grid().id("home-cards").children(cards).test_support());
            }
            if !order.healthy.is_empty() && (fold_healthy || view.offers_fold()) {
                watched_section = watched_section.child(reveals.block(
                    "healthy-fold",
                    home_table::render_healthy_fold(
                        order.healthy.len(),
                        home_table::fold_holds(order.healthy.iter().map(|&i| &view.watched[i])),
                        !fold_healthy,
                        theme,
                    ),
                    cx,
                ));
            }
        }
        content = content.child(watched_section);
    }
    if !view.fleet.is_empty() {
        content = content.child(render_fleet(&view.fleet, focus, &mut reveals, theme, cx));
    }
    if !view.unwatched.is_empty() {
        content = content.child(
            v_flex()
                .gap_1()
                .max_w(px(720.))
                .child(section_title("NOT WATCHED", theme))
                .child(
                    v_flex()
                        .id("home-unwatched")
                        .gap_px()
                        .children(view.unwatched.iter().map(|row| {
                            let key = format!("row-{}", row.cluster);
                            reveals.block(key, render_row(row, theme), cx)
                        }))
                        .test_support(),
                ),
        );
    }
    let after_move = reveals.after_move(reveal);
    let screen = link_focus_then(v_flex().id("home"), scope, after_move.clone())
        .track_focus(scope)
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(px(HOME_PAD_X))
        .pb_6()
        // Under the blank band on macOS, which replaces the top padding.
        .pt(px(if cfg!(target_os = "macos") { 16. } else { 24. }))
        .child(content)
        .test_support();
    // On macOS the top strip is its own element, outside the focusable screen: a press on the
    // screen takes focus and arrives handled, so the window's drag strip under a screen that
    // reached the top would never move the window. Elsewhere nothing drags the window, and the
    // screen keeps the whole area.
    let band = if cfg!(target_os = "macos") {
        super::workspace::HEADER_HEIGHT
    } else {
        0.
    };
    let next_cards = card_handles.clone();
    let next_after = after_move.clone();
    let prev_cards = card_handles;
    let prev_after = after_move.clone();
    let jump_scope = scope.clone();
    let jump_scroll = scroll.clone();
    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .child(div().flex_none().w_full().h(px(band)))
        .child(
            v_flex()
                .key_context(registry::HOME)
                .on_action(move |_: &FocusNextHomeCard, window, cx| {
                    move_card(&next_cards, 1, &next_after, window, cx);
                })
                .on_action(move |_: &FocusPreviousHomeCard, window, cx| {
                    move_card(&prev_cards, -1, &prev_after, window, cx);
                })
                .when_some(problems_handle, |el, problems_handle| {
                    el.on_action(move |_: &FocusHomeProblems, window, cx| {
                        focus_problems(
                            &problems_handle,
                            &jump_scope,
                            &jump_scroll,
                            &after_move,
                            window,
                            cx,
                        );
                    })
                })
                .flex_1()
                .min_h_0()
                .w_full()
                .relative()
                .child(screen)
                .when(focused, |el| {
                    el.child(
                        super::theme::pane_focus_ring(theme)
                            .id("home-focus-ring")
                            .test_support(),
                    )
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemReason, ProblemSubject};
    use flint_core::telemetry::{Availability, ClusterTelemetry};
    use flint_core::thresholds::Thresholds;
    use jiff::Timestamp;

    use super::super::dashboard::cluster_card::{CardState, ClusterRead};
    use super::{
        CardRoute, CardSignIn, Coverage, FleetCoverage, HomeCard, HomeRead, ROUTE_CHANGED,
        STALE_AFTER_SECS, WatchedCard, age_text, blocked_text, build, card_sign_in, keep_button,
        order_label, order_worst_first, plan, row_state, state_word, unreachable_text,
    };
    use flint_core::cluster_status::FeedSource;

    fn watching() -> Coverage {
        Coverage::Watching {
            source: FeedSource::Kept,
        }
    }

    fn sign_in(may_need_browser: bool, confirming: bool) -> Coverage {
        Coverage::NeedsSignIn {
            may_need_browser,
            confirming,
            waiting_for: None,
        }
    }

    /// The store's word for a cluster kept watching in `status`, with its feed up.
    fn kept(status: KeepWatching) -> Coverage {
        match status {
            KeepWatching::Watching => watching(),
            KeepWatching::NeedsConfirming => sign_in(false, true),
            KeepWatching::SignInNeeded => sign_in(false, false),
            KeepWatching::Paused => Coverage::Paused { connected: false },
            KeepWatching::Off => Coverage::NotWatched,
        }
    }

    fn view(status: KeepWatching, definition: Option<u64>) -> KeepWatchView {
        KeepWatchView {
            status,
            sign_in: BackgroundSignIn::NotNeeded,
            command: None,
            shown_sign_in: None,
            definition,
            refusal: None,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: false,
            connect_failure: None,
            retry_at: None,
            session: None,
            saved: false,
            route: None,
            grant_route: None,
            credential: None,
        }
    }

    #[test]
    fn a_row_omits_the_state_already_in_the_heading() {
        assert_eq!(row_state(&Coverage::NotWatched), None);
        assert_eq!(row_state(&Coverage::Idle), None);
    }

    #[test]
    fn a_row_turned_off_for_the_session_says_off() {
        assert_eq!(
            row_state(&Coverage::OffThisSession),
            Some("off · this session")
        );
    }

    #[test]
    fn the_order_label_names_the_current_and_next_order() {
        assert_eq!(
            order_label(true),
            "Card order: worst first. Activate for sidebar order."
        );
        assert_eq!(
            order_label(false),
            "Card order: sidebar order. Activate for worst first."
        );
    }

    #[test]
    fn cards_keep_the_full_state_word() {
        assert_eq!(state_word(&Coverage::NotWatched, None), "not watched");
        assert_eq!(
            state_word(&Coverage::OffThisSession, Some(false)),
            "off · this session"
        );
    }

    // covers UP-139: a card whose state is the session's choice alone says so.
    #[test]
    fn a_card_kept_for_the_session_says_this_session() {
        assert_eq!(
            state_word(&watching(), Some(true)),
            "watching · this session"
        );
        assert_eq!(state_word(&watching(), None), "watching");
        assert_eq!(
            state_word(&sign_in(false, true), Some(true)),
            "sign-in needed · this session"
        );
    }

    #[test]
    fn watched_clusters_get_cards_and_the_rest_rows_in_sidebar_order() {
        let plan = plan(
            [
                ("pinned", KeepWatching::Off),
                ("prod", KeepWatching::Watching),
                ("dev", KeepWatching::Off),
                ("eks", KeepWatching::NeedsConfirming),
                ("gke", KeepWatching::SignInNeeded),
                ("moved", KeepWatching::Paused),
            ]
            .map(|(name, status)| (name, status, kept(status))),
        );
        assert_eq!(
            plan.watched,
            [
                ("prod".to_owned(), KeepWatching::Watching),
                ("eks".to_owned(), KeepWatching::NeedsConfirming),
                ("gke".to_owned(), KeepWatching::SignInNeeded),
                ("moved".to_owned(), KeepWatching::Paused),
            ]
        );
        assert_eq!(
            plan.unwatched
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            [0, 2]
        );
    }

    #[test]
    fn large_home_keeps_sidebar_positions_and_coverage_across_watched_gaps() {
        let names: Vec<_> = (0..1000).map(|i| format!("ctx-{i}")).collect();
        let plan = plan(names.iter().enumerate().map(|(i, name)| {
            let status = if i % 50 == 0 {
                KeepWatching::Watching
            } else {
                KeepWatching::Off
            };
            (name.as_str(), status, Coverage::Idle)
        }));
        assert_eq!(plan.unwatched.len(), 980);
        assert_eq!(plan.unwatched[49], (51, Coverage::Idle));
        assert_eq!(plan.unwatched[979], (999, Coverage::Idle));
    }

    #[test]
    fn with_nothing_watched_every_cluster_is_a_row() {
        let plan = plan([
            ("a", KeepWatching::Off, Coverage::NotWatched),
            ("b", KeepWatching::Off, Coverage::Idle),
        ]);
        assert!(plan.watched.is_empty());
        assert_eq!(
            plan.unwatched,
            [(0, Coverage::NotWatched), (1, Coverage::Idle)]
        );
    }

    // #1261: a cluster turned off for the session but read as the selected cluster or a set's
    // member says it is watching, never "watching · this session", which would say the session
    // turned watching on.
    #[test]
    fn a_cluster_off_for_the_session_but_read_is_plainly_watching() {
        assert_eq!(state_word(&watching(), Some(false)), "watching");
        assert_eq!(
            state_word(&watching(), Some(true)),
            "watching · this session"
        );
    }

    #[test]
    fn the_card_says_watching_or_sign_in_needed() {
        assert_eq!(state_word(&watching(), None), "watching");
        assert_eq!(state_word(&sign_in(false, false), None), "sign-in needed");
        assert_eq!(state_word(&sign_in(false, true), None), "sign-in needed");
        assert_eq!(
            state_word(&Coverage::Paused { connected: false }, None),
            "paused"
        );
        assert_eq!(blocked_text(&watching(), None, None), None);
        for coverage in [
            sign_in(false, false),
            sign_in(false, true),
            Coverage::Paused { connected: false },
        ] {
            assert!(
                blocked_text(&coverage, None, None).is_some(),
                "{coverage:?}"
            );
        }
        let out_of_time = blocked_text(&sign_in(true, false), None, None).unwrap();
        assert!(out_of_time.contains("may need a browser"), "{out_of_time}");
    }

    // #1261: the selected cluster, read as it is selected, is a watching card on Home as it is
    // in the sidebar, with Keep Watching offered on it; a cluster connected but not selected is
    // a row.
    #[test]
    fn the_selected_cluster_is_a_watching_card() {
        let plan = plan([
            (
                "selected",
                KeepWatching::Off,
                Coverage::Watching {
                    source: FeedSource::Slot,
                },
            ),
            ("left", KeepWatching::Off, Coverage::Idle),
        ]);
        assert_eq!(plan.watched, [("selected".to_owned(), KeepWatching::Off)]);
        assert_eq!(plan.unwatched, [(1, Coverage::Idle)]);
    }

    // #1296: the note says what the row's buttons do, and never asks to select the cluster: with
    // no Sign in once on the row, its Open is the way to sign in.
    #[test]
    fn the_note_names_the_row_buttons_not_selecting_the_cluster() {
        for coverage in [
            sign_in(true, false),
            sign_in(false, false),
            sign_in(false, true),
        ] {
            let reason = blocked_text(&coverage, None, None).unwrap();
            assert!(reason.contains("Open it"), "{reason}");
            assert!(
                !reason.to_lowercase().contains("select the cluster"),
                "{reason}"
            );
        }
        assert_eq!(
            blocked_text(&sign_in(false, false), None, None).as_deref(),
            Some("Sign-in needed. Open it to sign in.")
        );
    }

    #[test]
    fn keep_watching_is_offered_only_where_the_toggle_would_turn_it_on() {
        let on = keep_button(Some(&view(KeepWatching::Off, Some(7))), None);
        assert!(on.enabled);
        // Not reported yet, no definition, already on, refused, or settings invalid.
        assert!(!keep_button(None, None).enabled);
        assert!(!keep_button(Some(&view(KeepWatching::Off, None)), None).enabled);
        assert!(!keep_button(Some(&view(KeepWatching::Watching, Some(7))), None).enabled);
        let mut refused = view(KeepWatching::Off, Some(7));
        refused.refusal = Some("Five clusters are kept watching already.".to_owned());
        let button = keep_button(Some(&refused), None);
        assert!(!button.enabled);
        assert_eq!(button.tip, "Five clusters are kept watching already.");
        assert!(
            !keep_button(
                Some(&view(KeepWatching::Off, Some(7))),
                Some(crate::ui::watch_gaps::SettingsProblem::Invalid)
            )
            .enabled
        );
    }

    // covers UP-139: a row off for the session over a saved on offers what its click does, saving
    // off, never a "Keep Watching" that would delete the saved entry; one saved off offers saving on.
    #[test]
    fn a_row_off_for_the_session_names_what_its_click_saves() {
        let mut paused = view(KeepWatching::Off, Some(7));
        paused.session = Some(false);
        paused.saved = true;
        let button = keep_button(Some(&paused), None);
        assert!(button.enabled);
        assert_eq!(button.label, "Stop Watching");
        assert!(button.tip.contains("After a restart"), "{}", button.tip);
        paused.saved = false;
        let button = keep_button(Some(&paused), None);
        assert!(button.enabled);
        assert_eq!(button.label, "Keep Watching");
        assert_eq!(
            keep_button(Some(&view(KeepWatching::Off, Some(7))), None).label,
            "Keep Watching"
        );
    }

    fn read(cluster: &str, blocked: Option<String>) -> ClusterRead {
        ClusterRead {
            definition: 0,
            fingerprint: 0,
            cluster: cluster.to_owned(),
            shown: cluster.to_owned(),
            tag: None,
            blocked: blocked.map(CardState::Blocked),
            telemetry: None,
            server: "https://127.0.0.1:6443".to_owned(),
            thresholds: Thresholds::default(),
        }
    }

    #[test]
    fn a_card_reads_only_its_feed_and_shows_nothing_while_blocked() {
        let cards = build(
            vec![
                HomeRead {
                    read: read("prod", None),
                    status: KeepWatching::Watching,
                    latest_alert: Some("Pod web failed".to_owned()),
                    last_read: None,
                },
                HomeRead {
                    read: read("eks", blocked_text(&sign_in(false, true), None, None)),
                    status: KeepWatching::NeedsConfirming,
                    latest_alert: None,
                    last_read: None,
                },
            ],
            Timestamp::now(),
        );
        let clusters: Vec<&str> = cards.iter().map(HomeCard::cluster).collect();
        assert_eq!(clusters, ["prod", "eks"], "in the order given");
        // No feed yet: waiting, with no values.
        assert_eq!(cards[0].card.state, CardState::Waiting);
        assert_eq!(cards[0].card.version, None);
        assert_eq!(cards[0].latest_alert.as_deref(), Some("Pod web failed"));
        assert!(matches!(cards[1].card.state, CardState::Blocked(_)));
        assert!(cards[1].card.feed.is_none());
        assert!(
            flint_core::dashboard::ProblemCategory::ALL
                .iter()
                .all(|category| cards[1].card.counts.get(*category).is_none())
        );
    }

    /// The store's state of a cluster whose keep watching stands as `view` says.
    fn coverage_for(view: &KeepWatchView) -> Coverage {
        match view.status {
            KeepWatching::NeedsConfirming => sign_in(false, true),
            KeepWatching::SignInNeeded => sign_in(view.may_need_browser, false),
            KeepWatching::Paused => Coverage::Paused { connected: false },
            _ => watching(),
        }
    }

    #[test]
    fn the_blocked_note_matches_the_sign_in_on_the_card() {
        let server = Some("https://example.test");
        let reason = |view: &KeepWatchView, kept| {
            let route = CardRoute { now: server, kept };
            let button = card_sign_in("eks", Some(view), server, route, false);
            blocked_text(&coverage_for(view), Some(view), button.as_ref()).unwrap()
        };
        let mut plugin = view(KeepWatching::NeedsConfirming, Some(7));
        assert_eq!(
            reason(&plugin, server),
            "Its server changed since Keep Watching was turned on."
        );
        plugin.sign_in = BackgroundSignIn::Unavailable;
        assert_eq!(
            reason(&plugin, server),
            "Sign-in needed. Open it to sign in."
        );
        plugin.sign_in = BackgroundSignIn::Off;
        plugin.shown_sign_in = Some(9);
        assert_eq!(
            reason(&plugin, server),
            "Sign-in needed. Sign in once to resume watching, or open it to allow background \
             sign-in."
        );
        for status in [KeepWatching::NeedsConfirming, KeepWatching::SignInNeeded] {
            plugin.status = status;
            assert_eq!(
                reason(&plugin, Some("https://old.example.test")),
                "Its server or proxy changed since Keep Watching was turned on. Turn Keep Watching off and on again."
            );
        }
    }

    #[test]
    fn an_available_sign_in_button_preserves_the_background_sign_in_failure() {
        let server = Some("https://example.test");
        let route = CardRoute {
            now: server,
            kept: server,
        };
        let mut plugin = view(KeepWatching::SignInNeeded, Some(7));
        plugin.sign_in = BackgroundSignIn::On;
        plugin.shown_sign_in = Some(9);
        let button = card_sign_in("eks", Some(&plugin), server, route, false).expect("shown");
        assert!(button.is_ok());
        for (may_need_browser, explanation) in [
            (true, super::keep_watching::OUT_OF_TIME),
            (false, "Sign-in needed."),
        ] {
            plugin.may_need_browser = may_need_browser;
            assert_eq!(
                blocked_text(&coverage_for(&plugin), Some(&plugin), Some(&button)),
                Some(format!("{explanation} Sign in once to resume watching."))
            );
        }
    }

    #[test]
    fn a_card_offers_sign_in_for_exactly_what_it_shows() {
        let mut plugin = view(KeepWatching::NeedsConfirming, Some(7));
        plugin.sign_in = BackgroundSignIn::Off;
        plugin.shown_sign_in = Some(9);
        let server = Some("https://127.0.0.1:6443");
        let route = CardRoute {
            now: server,
            kept: server,
        };
        let target = card_sign_in("eks", Some(&plugin), server, route, false)
            .expect("shown")
            .expect("offered");
        assert_eq!(
            target,
            CardSignIn {
                cluster: "eks".to_owned(),
                server: "https://127.0.0.1:6443".to_owned(),
                definition: Some(7),
                shown: Some(9),
                resumes: false,
            }
        );
        // Background sign-in allowed, and only waiting for this: its tooltip says it resumes.
        plugin.status = KeepWatching::SignInNeeded;
        let resuming = card_sign_in("eks", Some(&plugin), server, route, false);
        assert!(matches!(resuming, Some(Ok(it)) if it.resumes));
        // Signed in elsewhere, no server, or not drawn with a plugin definition: nothing.
        assert!(card_sign_in("eks", Some(&plugin), server, route, true).is_none());
        assert!(card_sign_in("eks", Some(&plugin), None, route, false).is_none());
        assert!(card_sign_in("eks", Some(&plugin), Some(""), route, false).is_none());
        assert!(card_sign_in("eks", None, server, route, false).is_none());
        let mut unnamed = plugin.clone();
        unnamed.shown_sign_in = None;
        assert!(card_sign_in("eks", Some(&unnamed), server, route, false).is_none());
        // An auth provider keeps "select the cluster"; a watching card needs nothing.
        let mut provider = plugin.clone();
        provider.sign_in = BackgroundSignIn::Unavailable;
        assert!(card_sign_in("eks", Some(&provider), server, route, false).is_none());
        let mut watching = plugin.clone();
        watching.status = KeepWatching::Watching;
        assert!(card_sign_in("eks", Some(&watching), server, route, false).is_none());
        // A route changed since Keep Watching was turned on: disabled, saying why.
        let moved = CardRoute {
            now: Some("https://127.0.0.1:6443"),
            kept: Some("https://127.0.0.1:6444"),
        };
        assert_eq!(
            card_sign_in("eks", Some(&plugin), server, moved, false),
            Some(Err(ROUTE_CHANGED))
        );
        let unkept = CardRoute {
            kept: None,
            ..route
        };
        assert_eq!(
            card_sign_in("eks", Some(&plugin), server, unkept, false),
            Some(Err(ROUTE_CHANGED))
        );
    }

    #[test]
    fn the_facts_line_names_nodes_pods_and_version() {
        let mut card = build(
            vec![HomeRead {
                read: read("prod", None),
                status: KeepWatching::Watching,
                latest_alert: None,
                last_read: None,
            }],
            Timestamp::now(),
        )
        .remove(0);
        assert_eq!(card.facts(), None);
        card.inventory = Some((1, 12));
        card.card.version = Some("v1.31.0".to_owned());
        assert_eq!(
            card.facts().as_deref(),
            Some("1 node, 12 pods · Kubernetes v1.31.0")
        );
    }

    fn problem(kind: ProblemKind, pod: &str) -> Problem {
        Problem {
            id: ProblemId {
                cluster: "c".into(),
                kind,
                subject: ProblemSubject::Pod {
                    namespace: "demo".into(),
                    name: pod.into(),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: Some(ProblemReason::CrashLoopBackOff),
            since: None,
            detail: None,
        }
    }

    type Spec = (String, KeepWatching, CardState, Option<Vec<Problem>>);

    /// A watched cluster in `state`, holding `problems`.
    fn spec(
        cluster: &str,
        status: KeepWatching,
        state: CardState,
        problems: Option<Vec<Problem>>,
    ) -> Spec {
        (cluster.to_owned(), status, state, problems)
    }

    /// The cards for `specs`, as the workspace would have read them.
    fn cards(specs: &[Spec]) -> Vec<HomeCard> {
        specs
            .iter()
            .map(|(cluster, status, state, problems)| {
                let mut card = build(
                    vec![HomeRead {
                        read: read(cluster, None),
                        status: *status,
                        latest_alert: None,
                        last_read: None,
                    }],
                    Timestamp::now(),
                )
                .remove(0);
                card.card.state = state.clone();
                card.card.complete = *state == CardState::Live;
                card.card.problems = problems.clone().map(Into::into);
                card.card.recount_badge();
                card
            })
            .collect()
    }

    fn views(cards: &[HomeCard]) -> Vec<WatchedCard<'_>> {
        cards
            .iter()
            .map(|card| WatchedCard {
                cluster: card.cluster().to_owned(),
                shown: card.cluster().to_owned(),
                coverage: kept(card.status),
                keep: None,
                session: None,
                session_tip: None,
                card: Some(card),
                sign_in: None,
                waiting_for: None,
                cancel: false,
                unreachable: None,
                alerts_off: false,
                missing: None,
            })
            .collect()
    }

    #[test]
    fn unread_cards_have_no_green_status_or_checked_coverage() {
        use super::{ReadPhase, status_of};
        let mut cards = cards(&[
            spec("new", KeepWatching::Watching, CardState::Waiting, None),
            spec("old", KeepWatching::Watching, CardState::Live, None),
            spec(
                "late",
                KeepWatching::Watching,
                CardState::Unavailable(crate::ui::dashboard::START_FAILED.into()),
                None,
            ),
        ]);
        cards[1].card.carried = true;
        let watched = views(&cards);
        for w in &watched[..2] {
            assert_eq!(w.read_phase(), ReadPhase::Starting);
            assert_eq!(status_of(w).0.as_ref(), "starting");
        }
        assert_eq!(status_of(&watched[2]).0.as_ref(), "unavailable");
        let coverage = FleetCoverage::of(&watched);
        assert_eq!(
            (coverage.starting, coverage.unavailable, coverage.checked),
            (2, 1, 0)
        );
    }

    // #1296: a cluster needing sign-in, and one paused, are compact rows under "Needs attention"
    // above the healthy cards, each with its name, reason and Open; the one that can sign in here
    // offers Sign in once, and its note says what that does. A click on the row runs nothing:
    // only Sign in once does.
    #[gpui_kit::test]
    fn a_cluster_needing_sign_in_is_a_compact_row_above_the_cards(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{CardActions, CardSignIn, HomeScroll, HomeView, OnSignIn, registry};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::*;
        use std::cell::Cell;
        use std::rc::Rc;

        struct TestHome(Vec<HomeCard>, Rc<Cell<usize>>, Option<String>);

        fn target() -> CardSignIn {
            CardSignIn {
                cluster: "east".to_owned(),
                server: "https://127.0.0.1:6443".to_owned(),
                definition: Some(7),
                shown: Some(9),
                resumes: false,
            }
        }

        impl Render for TestHome {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut watched = views(&self.0);
                watched[1].sign_in = Some(Ok(target()));
                if let Some(shown) = &self.2 {
                    watched[1].shown = shown.clone();
                }
                let actions: CardActions = Rc::new(|_, _| None);
                let runs = Rc::clone(&self.1);
                let sign_in: OnSignIn = Rc::new(move |clicked, _| {
                    assert_eq!(clicked, target());
                    runs.set(runs.get() + 1);
                });
                let focus = cx.focus_handle();
                let total_watched = watched.len();
                super::render(
                    &HomeView {
                        versions: super::versions(&watched),
                        coverage: FleetCoverage::of(&watched),
                        watched,
                        total_watched,
                        counts_set: false,
                        sets: vec![],
                        set_names: vec![],
                        unwatched: vec![],
                        problems: Default::default(),
                        fleet: vec![],
                        worst_first: false,
                        layout: super::HomeLayout::Cards,
                        sort: Default::default(),
                        healthy_expanded: true,
                        filter: Default::default(),
                        held_clusters: Default::default(),
                        since_last_looked: None,
                        reach: Default::default(),
                        paused: None,
                        error: None,
                        sign_ins: Default::default(),
                    },
                    &actions,
                    &super::SignInClicks::one(&sign_in),
                    &focus,
                    HomeScroll {
                        scope: &focus,
                        scroll: &ScrollHandle::new(),
                        problem_anchors: super::ProblemAnchors::new(&ScrollHandle::new()),
                        blocks: &Default::default(),
                        focused: false,
                    },
                    None,
                    cx,
                )
            }
        }

        let expired = blocked_text(&sign_in(false, false), None, Some(&Ok(target()))).unwrap();
        assert_eq!(expired, "Sign-in needed. Sign in once to resume watching.");
        let paused = blocked_text(&Coverage::Paused { connected: false }, None, None).unwrap();
        let cards = cards(&[
            spec("west", KeepWatching::Watching, CardState::Live, None),
            spec(
                "east",
                KeepWatching::SignInNeeded,
                CardState::Blocked(expired.clone()),
                None,
            ),
            spec(
                "north",
                KeepWatching::Paused,
                CardState::Blocked(paused.clone()),
                None,
            ),
        ]);
        let runs = Rc::new(Cell::new(0));
        let (window, home) = cx.update(|cx| {
            gpui_kit::init(cx);
            registry::init(cx);
            let runs = Rc::clone(&runs);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|_| TestHome(cards, runs, None))
            })
            .unwrap()
        });
        VisualTestContext::from_window(window, cx).simulate_resize(size(px(1100.), px(900.)));
        let (row, note) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let find = |id: &str| window.try_find(SharedString::from(id.to_owned()));
                let bounds = |id: &str| find(id).unwrap_or_else(|| panic!("missing {id}")).bounds();
                for name in ["east", "north"] {
                    assert!(
                        find(&format!("home-card-{name}")).is_none(),
                        "{name} is no card"
                    );
                    bounds(&format!("home-open-{name}"));
                }
                let card = bounds("home-card-west");
                let row = bounds("home-attention-east");
                // Compact: one line, well short of a card, and above the healthy cards.
                assert!(row.size.height < px(48.), "{row:?}");
                assert!(
                    row.size.height * 3. < card.size.height,
                    "{row:?} vs {card:?}"
                );
                assert!(bounds("home-attention-north").bottom() <= card.top());
                assert!(bounds("home-attention").top() < bounds("home-cards").top());
                let note = find("home-note-east").unwrap();
                assert_eq!(note.label(), Some(expired.as_str()));
                assert_eq!(
                    find("home-note-north").unwrap().label(),
                    Some(paused.as_str())
                );
                let button = find("home-sign-in-east").unwrap();
                assert_eq!(button.label(), Some("Sign in once to east"));
                assert!(find("home-sign-in-north").is_none());
                (row, (note.bounds(), button.bounds()))
            })
            .unwrap();
        let (note, button) = note;
        // Beside a long name, as an EKS ARN is, in a medium pane, the reason keeps some width.
        let long = "arn:aws:eks:eu-north-1:123456789012:cluster/production-platform-primary";
        home.update(cx, |home, cx| {
            home.2 = Some(long.to_owned());
            cx.notify();
        });
        VisualTestContext::from_window(window, cx).simulate_resize(size(px(500.), px(900.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let note = window
                .try_find("home-note-east")
                .expect("the reason")
                .bounds();
            assert!(note.size.width >= px(80.), "{note:?}");
            let row = window
                .try_find("home-attention-east")
                .expect("the row")
                .bounds();
            assert!(
                note.right() <= row.right() + px(0.5),
                "{note:?} past {row:?}"
            );
        })
        .unwrap();
        // In a narrow pane the buttons wrap inside the row, never past its edge.
        VisualTestContext::from_window(window, cx).simulate_resize(size(px(300.), px(900.)));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let bounds = |id: &str| {
                window
                    .try_find(SharedString::from(id.to_owned()))
                    .unwrap_or_else(|| panic!("missing {id}"))
                    .bounds()
            };
            let row = bounds("home-attention-east");
            assert!(row.right() <= px(300.), "{row:?}");
            for id in ["home-open-east", "home-sign-in-east", "home-note-east"] {
                let at = bounds(id);
                assert!(
                    at.right() <= row.right() + px(0.5),
                    "{id} at {at:?} past {row:?}"
                );
            }
        })
        .unwrap();
        VisualTestContext::from_window(window, cx).simulate_resize(size(px(1100.), px(900.)));
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        let mut visual = VisualTestContext::from_window(window, cx);
        // The row and its note take no click that signs in.
        visual.simulate_click(note.center(), Modifiers::none());
        visual.simulate_click(
            point(row.left() + px(4.), row.center().y),
            Modifiers::none(),
        );
        assert_eq!(runs.get(), 0, "clicking the row runs no sign-in");
        visual.simulate_click(button.center(), Modifiers::none());
        assert_eq!(runs.get(), 1, "Sign in once runs it, once");
    }

    #[gpui_kit::test]
    fn home_aligns_mixed_cards_and_wraps_both_grids_together(cx: &mut gpui_kit::TestAppContext) {
        use super::{
            CardActions, HomeLayout, HomeScroll, HomeSet, HomeView, cluster_card, registry,
        };
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::*;
        use std::rc::Rc;

        struct TestHome(Vec<HomeCard>, HomeLayout);

        impl Render for TestHome {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let watched = views(&self.0);
                let sets = self
                    .0
                    .iter()
                    .map(|card| HomeSet {
                        name: card.cluster().to_owned(),
                        line: card.card.description(),
                        worry: 0,
                        tone: card.card.tone(),
                        problems: 0,
                    })
                    .collect();
                let actions: CardActions = Rc::new(|card, target| match target {
                    cluster_card::CardTarget::Cluster => Some(Box::new(registry::SelectCluster {
                        cluster: card.cluster.clone(),
                    })),
                    _ => None,
                });
                let on_sign_in: super::OnSignIn = Rc::new(|_, _| {});
                let focus = cx.focus_handle();
                let total_watched = watched.len();
                super::render(
                    &HomeView {
                        versions: super::versions(&watched),
                        coverage: FleetCoverage::of(&watched),
                        watched,
                        total_watched,
                        counts_set: false,
                        sets,
                        set_names: vec![],
                        unwatched: vec![],
                        problems: Default::default(),
                        fleet: vec![],
                        worst_first: false,
                        layout: self.1,
                        sort: Default::default(),
                        healthy_expanded: true,
                        filter: Default::default(),
                        held_clusters: Default::default(),
                        since_last_looked: None,
                        reach: Default::default(),
                        paused: None,
                        error: None,
                        sign_ins: Default::default(),
                    },
                    &actions,
                    &super::SignInClicks::one(&on_sign_in),
                    &focus,
                    HomeScroll {
                        scope: &focus,
                        scroll: &ScrollHandle::new(),
                        problem_anchors: super::ProblemAnchors::new(&ScrollHandle::new()),
                        blocks: &Default::default(),
                        focused: false,
                    },
                    None,
                    cx,
                )
            }
        }

        // A cluster needing sign-in is a row above the grid now (#1296): see
        // `a_cluster_needing_sign_in_is_a_compact_row_above_the_cards`.
        let mut cards = cards(&[
            spec("west", KeepWatching::Watching, CardState::Waiting, None),
            spec("east", KeepWatching::Watching, CardState::Waiting, None),
            spec("north", KeepWatching::Watching, CardState::Live, None),
        ]);
        cards[2].inventory = Some((2, 10));
        let (window, home) = cx.update(|cx| {
            gpui_kit::init(cx);
            registry::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|_| TestHome(cards, HomeLayout::Cards))
            })
            .unwrap()
        });
        for (width, columns) in [(1100., 3), (750., 2), (320., 1)] {
            VisualTestContext::from_window(window, cx).simulate_resize(size(px(width), px(900.)));
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let bounds = |id: &str| {
                    window
                        .try_find(SharedString::from(id.to_owned()))
                        .unwrap_or_else(|| panic!("missing {id}"))
                        .bounds()
                };
                for name in ["west", "east"] {
                    bounds(&format!("set-card-note-{name}"));
                    assert!(
                        window
                            .try_find(SharedString::from(format!("set-card-{name}-failing_pods")))
                            .is_none()
                    );
                }
                bounds("set-card-north-failing_pods");
                let first = bounds("home-card-west");
                let set = bounds("home-set-west");
                for (index, name) in ["west", "east", "north"].into_iter().enumerate() {
                    let card = bounds(&format!("home-card-{name}"));
                    let group = bounds(&format!("home-set-{name}"));
                    assert_eq!(group.left(), card.left());
                    assert_eq!(group.size.width, card.size.width);
                    let wrapped = index >= columns;
                    assert_eq!(group.top() > set.top(), wrapped);
                    assert_eq!(card.top() > first.top(), wrapped);
                    if index % columns == 0 {
                        assert_eq!(card.left(), first.left());
                    }
                    if !wrapped {
                        assert_eq!(group.size.height, set.size.height);
                        assert_eq!(card.size.height, first.size.height);
                        // Layout rounds fractional heights: half a pixel is the same row.
                        let near = |id: &str, west: &str, edge: fn(&Bounds<Pixels>) -> Pixels| {
                            let drift = edge(&bounds(id)) - edge(&bounds(west));
                            assert!(drift.abs() <= px(0.5), "{id} is {drift:?} off {west}");
                        };
                        near(&format!("set-card-{name}"), "set-card-west", Bounds::bottom);
                        near(
                            &format!("home-status-{name}"),
                            "home-status-west",
                            Bounds::top,
                        );
                        near(&format!("home-open-{name}"), "home-open-west", Bounds::top);
                    }
                }
            })
            .unwrap();
        }
        // The same fleet line stays above the grid and the compact table.
        for layout in [HomeLayout::Cards, HomeLayout::Compact] {
            home.update(cx, |home, cx| {
                home.1 = layout;
                home.0[0].card.state = CardState::Live;
                home.0[0].card.version = Some("v1.35.1".into());
                home.0[2].card.version = Some("v1.37.2".into());
                cx.notify();
            });
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert_eq!(
                    window.try_find("kubernetes-versions").unwrap().label(),
                    Some("Kubernetes 1.37 (1), 1.35 (1) · Behind 1.37: west · 1 not read yet")
                );
                let header = window.find("home-open-west");
                assert_eq!(header.label(), Some("Open west"));
                assert_eq!(header.description(), None);
            })
            .unwrap();
        }
    }

    // #1295: "Problems across clusters" sits directly below the coverage line and above cluster
    // sets and the watched card grid, and Up/Down follow that order.
    #[gpui_kit::test]
    fn home_shows_problems_above_sets_and_cards_in_visual_and_keyboard_order(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{
            CardActions, CrossClusterProblems, HomeLayout, HomeScroll, HomeSet, HomeView,
            RevealBlocks, cluster_card, registry,
        };
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::*;
        use std::rc::Rc;

        struct TestHome {
            cards: Vec<HomeCard>,
            problems: CrossClusterProblems,
            focus: FocusHandle,
            scroll: ScrollHandle,
            blocks: RevealBlocks,
        }

        impl Render for TestHome {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let watched = views(&self.cards);
                let sets = vec![HomeSet {
                    name: "west".to_owned(),
                    line: self.cards[0].card.description(),
                    worry: 0,
                    tone: self.cards[0].card.tone(),
                    problems: 1,
                }];
                let actions: CardActions = Rc::new(|card, target| match target {
                    cluster_card::CardTarget::Cluster => Some(Box::new(registry::SelectCluster {
                        cluster: card.cluster.clone(),
                    })),
                    _ => None,
                });
                let on_sign_in: super::OnSignIn = Rc::new(|_, _| {});
                let total_watched = watched.len();
                super::render(
                    &HomeView {
                        versions: super::versions(&watched),
                        coverage: FleetCoverage::of(&watched),
                        watched,
                        total_watched,
                        counts_set: false,
                        sets,
                        set_names: vec![],
                        unwatched: vec![],
                        problems: self.problems.clone(),
                        fleet: vec![],
                        worst_first: false,
                        layout: HomeLayout::Cards,
                        sort: Default::default(),
                        healthy_expanded: true,
                        filter: Default::default(),
                        held_clusters: Default::default(),
                        since_last_looked: None,
                        reach: Default::default(),
                        paused: None,
                        error: None,
                        sign_ins: Default::default(),
                    },
                    &actions,
                    &super::SignInClicks::one(&on_sign_in),
                    &self.focus,
                    HomeScroll {
                        scope: &self.focus,
                        scroll: &self.scroll,
                        problem_anchors: super::ProblemAnchors::new(&self.scroll),
                        blocks: &self.blocks,
                        focused: false,
                    },
                    None,
                    cx,
                )
            }
        }

        let cards = cards(&[spec(
            "west",
            KeepWatching::Watching,
            CardState::Live,
            Some(vec![problem(ProblemKind::CrashLoop, "web-0")]),
        )]);
        let (window, home) = cx.update(|cx| {
            gpui_kit::init(cx);
            registry::init(cx);
            let problems =
                CrossClusterProblems::build([("west", Some(&cards[0].card))], Timestamp::now())
                    .expandable(false)
                    .with_focus(&CrossClusterProblems::default(), cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    TestHome {
                        cards,
                        problems,
                        focus,
                        scroll: ScrollHandle::new(),
                        blocks: RevealBlocks::default(),
                    }
                })
            })
            .unwrap()
        });
        let problem_id =
            home.read_with(cx, |home, _| home.problems.view_state().rows[0].id.clone());

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let bounds = |id: &str| {
                window
                    .try_find(SharedString::from(id.to_owned()))
                    .unwrap_or_else(|| panic!("missing {id}"))
                    .bounds()
            };
            let health = bounds("home-health");
            let coverage = bounds("home-coverage");
            assert!(health.top() < coverage.top());
            assert_eq!(
                window.try_find("home-health").unwrap().label(),
                Some("1 critical · 0 warnings")
            );
            let problems = bounds("cross-cluster-problems");
            let set = bounds("home-set-west");
            let card = bounds("home-card-west");
            assert!(
                coverage.top() < problems.top(),
                "coverage ({coverage:?}) should be above problems ({problems:?})"
            );
            assert!(
                problems.top() < set.top(),
                "problems ({problems:?}) should be above sets ({set:?})"
            );
            assert!(
                set.top() < card.top(),
                "sets ({set:?}) should be above cards ({card:?})"
            );

            let expect_focused = |window: &Window, id: &str| {
                assert_eq!(
                    window
                        .try_find(SharedString::from(id.to_owned()))
                        .unwrap_or_else(|| panic!("missing {id}"))
                        .focused(),
                    Some(true),
                    "expected {id} to be focused"
                );
            };
            // The summary's links first: critical, watched and fully checked.
            for link in [
                "home-health-critical",
                "home-coverage-all",
                "home-coverage-checked",
            ] {
                window.press("down", cx);
                window.render_frame(cx);
                assert_eq!(
                    window.try_find(link).unwrap().focused(),
                    Some(true),
                    "{link:?}"
                );
            }
            for expected in [problem_id.as_str(), "home-open-set-west", "home-order"] {
                window.press("down", cx);
                window.render_frame(cx);
                expect_focused(window, expected);
            }
            for expected in ["home-open-set-west", problem_id.as_str()] {
                window.press("up", cx);
                window.render_frame(cx);
                expect_focused(window, expected);
            }
        })
        .unwrap();
    }

    // #1302: Left and Right move across Home's watched cluster cards (one stop per card, even
    // when a card has sub-controls), and P jumps directly to the problem list.
    #[gpui_kit::test]
    fn left_and_right_move_between_cards_and_p_jumps_to_problems(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{
            CardActions, CrossClusterProblems, HomeLayout, HomeScroll, HomeView, RevealBlocks,
            cluster_card, registry,
        };
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::*;
        use std::rc::Rc;

        struct TestHome {
            cards: Vec<HomeCard>,
            problems: CrossClusterProblems,
            focus: FocusHandle,
            scroll: ScrollHandle,
            blocks: RevealBlocks,
        }

        impl Render for TestHome {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let watched = views(&self.cards);
                let actions: CardActions = Rc::new(|card, target| match target {
                    cluster_card::CardTarget::Cluster => Some(Box::new(registry::SelectCluster {
                        cluster: card.cluster.clone(),
                    })),
                    cluster_card::CardTarget::Problem { category, kind } => {
                        Some(Box::new(registry::OpenHomeProblemList {
                            cluster: card.cluster.clone(),
                            category: category.to_owned(),
                            kind,
                            feed: card.feed.clone(),
                            server: Some(card.server.clone()),
                        }))
                    }
                });
                let on_sign_in: super::OnSignIn = Rc::new(|_, _| {});
                let total_watched = watched.len();
                super::render(
                    &HomeView {
                        versions: super::versions(&watched),
                        coverage: FleetCoverage::of(&watched),
                        watched,
                        total_watched,
                        counts_set: false,
                        sets: vec![],
                        set_names: vec![],
                        unwatched: vec![],
                        problems: self.problems.clone(),
                        fleet: vec![],
                        worst_first: false,
                        layout: HomeLayout::Cards,
                        sort: Default::default(),
                        healthy_expanded: true,
                        filter: Default::default(),
                        held_clusters: Default::default(),
                        since_last_looked: None,
                        reach: Default::default(),
                        paused: None,
                        error: None,
                        sign_ins: Default::default(),
                    },
                    &actions,
                    &super::SignInClicks::one(&on_sign_in),
                    &self.focus,
                    HomeScroll {
                        scope: &self.focus,
                        scroll: &self.scroll,
                        problem_anchors: super::ProblemAnchors::new(&self.scroll),
                        blocks: &self.blocks,
                        focused: false,
                    },
                    None,
                    cx,
                )
            }
        }

        let cards = cards(&[
            spec(
                "west",
                KeepWatching::Watching,
                CardState::Live,
                Some(vec![problem(ProblemKind::CrashLoop, "web-0")]),
            ),
            spec("east", KeepWatching::Watching, CardState::Live, None),
            spec("north", KeepWatching::Watching, CardState::Live, None),
        ]);
        let (window, home) = cx.update(|cx| {
            gpui_kit::init(cx);
            registry::init(cx);
            let problems = CrossClusterProblems::build(
                cards.iter().map(|card| (card.cluster(), Some(&card.card))),
                Timestamp::now(),
            )
            .expandable(false)
            .with_focus(&CrossClusterProblems::default(), cx);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    TestHome {
                        cards,
                        problems,
                        focus,
                        scroll: ScrollHandle::new(),
                        blocks: RevealBlocks::default(),
                    }
                })
            })
            .unwrap()
        });
        let problem_id =
            home.read_with(cx, |home, _| home.problems.view_state().rows[0].id.clone());

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let expect_focused = |window: &Window, id: &str| {
                assert_eq!(
                    window
                        .try_find(SharedString::from(id.to_owned()))
                        .unwrap_or_else(|| panic!("missing {id}"))
                        .focused(),
                    Some(true),
                    "expected {id} to be focused"
                );
            };
            assert!(
                registry::available(window, cx).any(|spec| spec.name == "home::FocusHomeProblems"),
                "Jump to Problems is available from Home"
            );

            // Right moves across cards, one stop per card.
            for expected in [
                "home-open-west",
                "home-open-east",
                "home-open-north",
                "home-open-west",
            ] {
                window.press("right", cx);
                window.render_frame(cx);
                expect_focused(window, expected);
            }
            // Left moves backwards across cards and wraps.
            for expected in ["home-open-north", "home-open-east", "home-open-west"] {
                window.press("left", cx);
                window.render_frame(cx);
                expect_focused(window, expected);
            }
            // P jumps straight from the card grid to the first problem row.
            window.press("p", cx);
            window.render_frame(cx);
            expect_focused(window, problem_id.as_str());
        })
        .unwrap();
    }

    #[test]
    fn the_age_line_counts_in_the_largest_whole_unit() {
        assert_eq!(age_text(0), "updated just now");
        assert_eq!(age_text(12), "updated 12 s ago");
        assert_eq!(age_text(59), "updated 59 s ago");
        assert_eq!(age_text(60), "updated 1 min ago");
        assert_eq!(age_text(3599), "updated 59 min ago");
        assert_eq!(age_text(7200), "updated 2 h ago");
        assert_eq!(age_text(3 * 86400), "updated 3 d ago");
    }

    #[test]
    fn a_card_is_stale_from_the_threshold_on_and_not_before_a_read() {
        let mut card = cards(&[spec("a", KeepWatching::Watching, CardState::Live, None)]).remove(0);
        // No telemetry: nothing read yet, so no age to show or to call stale.
        assert_eq!(card.age, None);
        assert_eq!(card.updated(), None);
        assert!(!card.stale());
        card.age = Some(STALE_AFTER_SECS - 1);
        assert!(!card.stale());
        assert_eq!(card.updated().as_deref(), Some("updated 1 min ago"));
        card.age = Some(STALE_AFTER_SECS);
        assert!(card.stale());
    }

    fn card_with_feed(availability: Availability, seen_secs_ago: Option<i64>) -> HomeCard {
        let mut telemetry = ClusterTelemetry::for_tests(availability, Default::default(), false);
        let now = Timestamp::now();
        // Far in the past: `at` is when the values last changed, and no read time.
        std::sync::Arc::make_mut(&mut telemetry.snapshot).at = now
            .checked_sub(jiff::SignedDuration::from_secs(86400))
            .unwrap();
        let mut feed = read("a", None);
        feed.telemetry = Some(telemetry);
        build(
            vec![HomeRead {
                read: feed,
                status: KeepWatching::Watching,
                latest_alert: None,
                last_read: seen_secs_ago.map(|secs| {
                    now.checked_sub(jiff::SignedDuration::from_secs(secs))
                        .unwrap()
                }),
            }],
            now,
        )
        .remove(0)
    }

    #[test]
    fn a_feed_that_read_the_cluster_gives_its_card_an_age() {
        // Values a feed still refreshes are current, however long ago they last changed.
        assert_eq!(card_with_feed(Availability::Checked, None).age, Some(0));
        // Values kept after the cluster went away age from when Home last saw it read.
        let lost = Availability::CannotBeChecked(None);
        assert_eq!(card_with_feed(lost.clone(), Some(400)).age, Some(400));
        // A cluster never seen read has no age, and nor has one that has read nothing yet.
        assert_eq!(card_with_feed(lost, None).age, None);
        assert_eq!(card_with_feed(Availability::Starting, None).age, None);
    }

    #[test]
    fn home_counts_problems_beyond_the_visible_rows() {
        use super::CrossClusterProblems;
        use super::home_summary::{health, line};
        use flint_core::problems::ProblemSeverity;
        let limit = flint_core::problem_list::MAX_PROBLEM_ROWS;
        let mut problems: Vec<_> = (0..limit)
            .map(|i| problem(ProblemKind::CrashLoop, &format!("web-{i}")))
            .collect();
        problems.push(problem(ProblemKind::OomKilled, "worker"));
        let cards = cards(&[
            spec(
                "west",
                KeepWatching::Watching,
                CardState::Live,
                Some(problems),
            ),
            spec(
                "east",
                KeepWatching::SignInNeeded,
                CardState::Blocked("sign in".into()),
                None,
            ),
        ]);
        let coverage = FleetCoverage::of(&views(&cards));
        let list = CrossClusterProblems::build([("west", Some(&cards[0].card))], Timestamp::now())
            .expandable(false);
        let segments = health(&coverage, &list);
        assert_eq!(
            line(&segments),
            format!("{limit} critical · 1 warning · 1 not checked")
        );
        assert!(list.first_shown(ProblemSeverity::Critical).is_some());
        assert!(list.first_shown(ProblemSeverity::Warning).is_none());
        let all = list.expandable(true);
        assert!(all.first_shown(ProblemSeverity::Warning).is_some());
        let empty = health(&coverage, &CrossClusterProblems::default());
        assert_eq!(line(&empty), "0 critical · 0 warnings · 1 not checked");
    }

    #[gpui_kit::test]
    fn deferred_warning_jump_requests_redraw_after_layout_and_scroll(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::*;
        use std::{cell::Cell, rc::Rc};

        struct Counting(Rc<Cell<usize>>);
        impl Render for Counting {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
            }
        }

        let renders = Rc::new(Cell::new(0));
        let window = cx.add_window({
            let renders = renders.clone();
            move |_, _| Counting(renders)
        });
        let anchor = ScrollAnchor::for_handle(ScrollHandle::new());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.on_next_frame(move |window, cx| super::jump(&anchor, window, cx));
        })
        .unwrap();
        // The jump runs after the expanded rows lay out, then once more after GPUI applies the
        // scroll offset; each must leave a redraw behind.
        for phase in ["expanded layout", "scroll offset"] {
            let before = renders.get();
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
            assert!(renders.get() > before, "missing redraw for {phase}");
        }
    }

    #[test]
    fn the_coverage_line_counts_each_watched_cluster_once() {
        let cards = cards(&[
            spec("ok", KeepWatching::Watching, CardState::Live, None),
            spec("ok2", KeepWatching::Watching, CardState::Live, None),
            spec(
                "part",
                KeepWatching::Watching,
                CardState::Partial("pods".into()),
                None,
            ),
            spec(
                "auth",
                KeepWatching::SignInNeeded,
                CardState::Blocked("sign in".into()),
                None,
            ),
            spec(
                "ask",
                KeepWatching::NeedsConfirming,
                CardState::Blocked("allow".into()),
                None,
            ),
            spec(
                "down",
                KeepWatching::Watching,
                CardState::Unavailable("down".into()),
                None,
            ),
            spec(
                "moved",
                KeepWatching::Paused,
                CardState::Blocked("paused".into()),
                None,
            ),
            spec("new", KeepWatching::Watching, CardState::Waiting, None),
        ]);
        let coverage = FleetCoverage::of(&views(&cards));
        assert_eq!(
            coverage,
            FleetCoverage {
                watched: 8,
                checked: 2,
                partial: 1,
                sign_in: 2,
                sign_in_names: vec!["auth".into(), "ask".into()],
                starting: 1,
                unavailable: 2,
                not_watched: 0,
            }
        );

        // Each count is the number of clusters its filter keeps.
        use super::CoverageFilter;
        let views = views(&cards);
        let mut filter = CoverageFilter::All;
        loop {
            let kept = views.iter().filter(|w| filter.keeps(w.standing())).count();
            assert_eq!(coverage.count(filter), kept, "{filter:?}");
            filter = filter.next();
            if filter == CoverageFilter::All {
                break;
            }
        }

        assert_eq!(
            coverage.line(),
            "8 watched · 2 fully checked · 1 partly checked · 1 starting · 2 sign-in needed · 2 unavailable"
        );
    }

    // #1218: when no watched cluster has problem data and some need sign-in, name them using
    // their shown card names (capped at 3) and append any other reasons afterwards.
    #[test]
    fn no_problem_data_names_sign_in_clusters_up_to_three() {
        let sign_in_only = |names: &[&str]| FleetCoverage {
            watched: names.len(),
            sign_in: names.len(),
            sign_in_names: names.iter().map(|name| (*name).to_owned()).collect(),
            ..Default::default()
        };
        assert_eq!(
            sign_in_only(&["n-prod"]).no_problem_data(),
            "Sign in to n-prod to check its problems."
        );
        assert_eq!(
            sign_in_only(&["n-prod", "n-qa"]).no_problem_data(),
            "Sign in to n-prod and n-qa to check their problems."
        );
        assert_eq!(
            sign_in_only(&["a", "b", "c"]).no_problem_data(),
            "Sign in to a, b and c to check their problems."
        );
        assert_eq!(
            sign_in_only(&["a", "b", "c", "d", "e"]).no_problem_data(),
            "Sign in to a, b, c and 2 more to check their problems."
        );

        let cards = cards(&[
            spec(
                "arn:aws:eks:eu-west-1:123:cluster/prod",
                KeepWatching::SignInNeeded,
                CardState::Blocked("sign in".into()),
                None,
            ),
            spec("starting", KeepWatching::Watching, CardState::Waiting, None),
        ]);
        let mut watched = views(&cards);
        watched[0].shown = "prod".to_owned();
        let coverage = FleetCoverage::of(&watched);
        assert_eq!(coverage.sign_in_names, ["prod"]);
        assert_eq!(
            coverage.no_problem_data(),
            "Sign in to prod to check its problems. 1 cluster is still starting."
        );
    }

    // #1306: once signed in, a cluster with kinds it may not read is told apart from one whose
    // sign-in failed, also when it may read none.
    #[test]
    fn a_finished_sign_in_queue_names_what_cannot_be_checked() {
        use super::home_sign_in::QueuePanel;
        use flint_core::keep_watching::{SignInQueueView, SignInResult};
        let watching = KeepWatching::Watching;
        let cards = cards(&[
            spec("full", watching, CardState::Live, None),
            spec(
                "some",
                watching,
                CardState::Partial("No Secrets.".into()),
                None,
            ),
            spec(
                "none",
                watching,
                CardState::Unavailable("Forbidden.".into()),
                None,
            ),
            spec(
                "again",
                KeepWatching::SignInNeeded,
                CardState::Blocked("out".into()),
                None,
            ),
        ]);
        let watched = views(&cards);
        let signed_in = |names: &[&str]| SignInQueueView {
            id: 1,
            running: None,
            waiting: Vec::new(),
            asks: None,
            finished: names
                .iter()
                .map(|name| ((*name).to_owned(), SignInResult::SignedIn))
                .collect(),
            stopped: None,
        };
        let panel = |queue: &SignInQueueView| QueuePanel::new(queue, &watched, str::to_owned);

        let mut queue = signed_in(&["full", "some", "none", "again"]);
        queue
            .finished
            .push(("bad".to_owned(), SignInResult::Failed));
        let why = flint_core::cluster::SafeErrorText::reduced("no answer");
        queue
            .finished
            .push(("away".to_owned(), SignInResult::Unread(why)));
        assert_eq!(
            panel(&queue).unwrap().lines,
            [
                "Signed in to full.",
                "Signed in to some. No Secrets.",
                "Signed in to none. Forbidden.",
                "The sign-in of away ran, but it can't be read: no answer",
                "Sign-in failed for bad.",
            ]
        );
        assert_eq!(panel(&signed_in(&["again"])), None, "nothing to say");

        let mut carried = cards.clone();
        carried[1].card.carried = true;
        let watched = views(&carried);
        let panel = QueuePanel::new(&signed_in(&["some"]), &watched, str::to_owned);
        assert_eq!(
            panel.unwrap().lines,
            ["Signed in to some."],
            "read before it"
        );
    }

    // A watched cluster whose background connection failed says why and when it tries again; one
    // queued behind others says it waits its turn. Both count as unavailable, not starting, and
    // draw a warning dot.
    // #1296: summary links go to the first cluster as drawn, Needs attention rows before the
    // cards, not in sidebar order.
    #[test]
    fn summary_links_follow_the_drawn_order() {
        use super::{CoverageFilter, DrawnOrder, Standing};
        let first = |watched: &[WatchedCard<'_>], filter: CoverageFilter| {
            DrawnOrder::new(watched, false, Default::default(), false, false)
                .drawn()
                .find(|&i| filter.keeps(watched[i].standing()))
                .map(|i| watched[i].cluster.clone())
        };
        let row = |cluster: &str, coverage, unreachable: Option<&str>| WatchedCard {
            cluster: cluster.to_owned(),
            shown: cluster.to_owned(),
            coverage,
            keep: None,
            session: None,
            session_tip: None,
            card: None,
            sign_in: None,
            waiting_for: None,
            cancel: false,
            unreachable: unreachable.map(str::to_owned),
            alerts_off: false,
            missing: None,
        };
        // A healthy card first in the sidebar, a sign-in row after it: "2 watched" lands on the
        // row, which is drawn first.
        let healthy = cards(&[spec("prod", KeepWatching::Watching, CardState::Live, None)]);
        let mut watched = views(&healthy);
        watched.push(row(
            "staging",
            sign_in(false, false),
            Some("Sign-in needed. Open it to sign in."),
        ));
        assert!(watched[0].needs_attention().is_none());
        assert_eq!(
            first(&watched, CoverageFilter::All).as_deref(),
            Some("staging")
        );
        assert_eq!(
            first(&watched, CoverageFilter::SignIn).as_deref(),
            Some("staging")
        );
        // A card waiting its turn first, an unreachable row after it: "unavailable" lands on the
        // row.
        let watched = [
            row(
                "alpha",
                Coverage::WaitingTurn,
                Some("Waiting for its turn to connect."),
            ),
            row(
                "beta",
                Coverage::Unreachable {
                    reason: flint_core::SafeErrorText::reduced("connection refused."),
                    retry_at: None,
                },
                Some("Can't reach the cluster: connection refused. Trying again now."),
            ),
        ];
        assert!(watched[0].needs_attention().is_none());
        assert!(watched[1].needs_attention().is_some());
        assert_eq!(watched[0].standing(), Standing::Unavailable);
        assert_eq!(
            first(&watched, CoverageFilter::Unavailable).as_deref(),
            Some("beta")
        );
    }

    #[test]
    fn a_watched_cluster_with_no_feed_says_why_and_counts_as_unavailable() {
        let now = std::time::Instant::now();
        let failed = |retry_at| Coverage::Unreachable {
            reason: flint_core::SafeErrorText::reduced("connection refused."),
            retry_at,
        };
        assert_eq!(
            unreachable_text(
                &failed(Some(now + std::time::Duration::from_millis(39_200))),
                now
            )
            .as_deref(),
            Some("Can't reach the cluster: connection refused. Trying again in 40 s.")
        );
        assert!(
            unreachable_text(&failed(None), now)
                .unwrap()
                .ends_with("Trying again now.")
        );
        assert_eq!(
            unreachable_text(&Coverage::WaitingTurn, now).as_deref(),
            Some("Waiting for its turn to connect.")
        );
        assert_eq!(unreachable_text(&watching(), now), None);
        // A stopped or paused cluster says why on its own.
        assert_eq!(unreachable_text(&sign_in(false, false), now), None);
        assert!(!failed(None).watching());
        assert!(!Coverage::WaitingTurn.watching());

        let card = |cluster: &str, unreachable: Option<&str>| WatchedCard {
            cluster: cluster.to_owned(),
            shown: cluster.to_owned(),
            coverage: watching(),
            keep: None,
            session: None,
            session_tip: None,
            card: None,
            sign_in: None,
            waiting_for: None,
            cancel: false,
            unreachable: unreachable.map(str::to_owned),
            alerts_off: false,
            missing: None,
        };
        let coverage = FleetCoverage::of(&[
            card(
                "down",
                Some("Can't reach the cluster: refused. Trying again now."),
            ),
            card("queued", Some("Waiting for its turn to connect.")),
            card("new", None),
        ]);
        assert_eq!((coverage.unavailable, coverage.starting), (2, 1));
        assert_eq!(
            coverage.line(),
            "3 watched · 0 fully checked · 1 starting · 2 unavailable"
        );
    }

    // #1261: a card showing values carried from an earlier feed is starting, not fully checked:
    // the feed serving it now has checked nothing yet.
    #[test]
    fn a_card_with_carried_values_is_starting() {
        let mut cards = cards(&[spec("a", KeepWatching::Watching, CardState::Live, None)]);
        assert_eq!(FleetCoverage::of(&views(&cards)).checked, 1);
        cards[0].card.carried = true;
        let coverage = FleetCoverage::of(&views(&cards));
        assert_eq!((coverage.checked, coverage.starting), (0, 1));
        // Its connection waiting its turn: still starting, its values shown.
        let mut waiting = views(&cards);
        waiting[0].coverage = Coverage::WaitingTurn;
        waiting[0].unreachable =
            unreachable_text(&Coverage::WaitingTurn, std::time::Instant::now());
        let coverage = FleetCoverage::of(&waiting);
        assert_eq!((coverage.starting, coverage.unavailable), (1, 0));
    }

    // #1261: a kept cluster whose connection failed says why on its card.
    #[test]
    fn a_failed_cluster_says_why() {
        let failed = Coverage::Failed(flint_core::SafeErrorText::reduced("connection refused."));
        assert_eq!(
            unreachable_text(&failed, std::time::Instant::now()).as_deref(),
            Some("Can't connect: connection refused.")
        );
    }

    #[test]
    fn the_coverage_line_omits_empty_categories_and_uses_singular_needs() {
        let cards = cards(&[
            spec("a", KeepWatching::Watching, CardState::Live, None),
            spec(
                "b",
                KeepWatching::SignInNeeded,
                CardState::Blocked("sign in".into()),
                None,
            ),
        ]);
        let coverage = FleetCoverage::of(&views(&cards));
        assert_eq!(
            coverage.line(),
            "2 watched · 1 fully checked · 1 sign-in needed"
        );
    }

    #[test]
    fn cards_order_worst_problem_first_then_by_count_and_keep_ties_in_order() {
        let crash = |pod| problem(ProblemKind::CrashLoop, pod);
        let warn = |pod| problem(ProblemKind::OomKilled, pod);
        let live = |name, problems| spec(name, KeepWatching::Watching, CardState::Live, problems);
        let cards = cards(&[
            live("clean", Some(vec![])),
            live("one-warning", Some(vec![warn("a")])),
            spec(
                "no-data",
                KeepWatching::SignInNeeded,
                CardState::Blocked("sign in".into()),
                None,
            ),
            live("one-crash", Some(vec![crash("a")])),
            live("many-warnings", Some(vec![warn("a"), warn("b"), warn("c")])),
            live("two-crashes", Some(vec![crash("a"), warn("b"), crash("c")])),
            live("clean-too", Some(vec![])),
        ]);
        let mut watched = views(&cards);
        order_worst_first(&mut watched);
        let order: Vec<&str> = watched.iter().map(|w| w.cluster.as_str()).collect();
        assert_eq!(
            order,
            [
                "two-crashes",
                "one-crash",
                "many-warnings",
                "one-warning",
                "no-data",
                "clean",
                "clean-too"
            ]
        );
    }
}
