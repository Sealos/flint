//! The workspace's side of the fleet home screen ([`home`]): when it shows, what it is read
//! from, and the sidebar's Home entry.
//!
//! The home screen shows in place of an empty main area (on launch), or over the active
//! cluster's view from the Home entry, which keeps that cluster connected. Selecting any cluster
//! (its card, Open, the sidebar) leaves it, back to that cluster's view. Its cards are read only
//! from feeds the core already runs for the clusters kept watching: nothing here connects.

// module-tests: workspace_home_tests.rs

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::rc::Rc;

use flint_core::ConnectionState;
use flint_core::cluster_sets::{ClusterSet, MAX_OPEN_TOGETHER_MEMBERS};
use flint_core::display::ClusterNames;
use flint_core::keep_watching::KeepWatching;
use flint_core::settings::HomeLayout;
use flint_core::sign_in_click::SignInClick;
use flint_core::telemetry::SideNeed;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Selectable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::super::alert_center::menu::{
    Scope as AlertScope, render_button as render_alerts_button,
};
use super::super::alert_reach::Reach;
use super::super::clusters::{Coverage, PickedCluster};
use super::super::dashboard::FeedId;
use super::super::dashboard::cluster_card::{
    CardActions, CardState, CardTarget, ClusterCard, ClusterRead, unreadable_state,
};
use super::super::dashboard::cross_cluster::CrossClusterProblems;
use super::super::dashboard::set::{AGE_OUT_INTERVAL, OpenSetMember, SetDashboardView};
use super::super::focus::RevealBlocks;
use super::super::home::{
    self, HomeCard, HomePlan, HomeRead, HomeRow, HomeView, OnSignIn, WatchedCard,
};
use super::super::home_sets;
use super::super::home_sign_in::{
    self, HomeSignIns, OnSignIns, QueuePanel, SignInClicks, SignInsClick,
};
use super::super::home_table::{self, HomeFilter, SortColumn, TableSort};
use super::super::keep_watching;
use super::super::registry::{self, OpenHome, SelectCluster};
use super::super::since_last_looked::{self, SinceLastLooked};
use super::Workspace;

/// How often Home redraws while a card counts down to its connection's next try.
const COUNTDOWN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

#[path = "workspace_home_problems.rs"]
mod problem_open;

#[cfg(test)]
pub(super) use problem_open::PARTIAL_DISCOVERY_WAIT;
use problem_open::ProblemActivation;

#[path = "workspace_home_summary.rs"]
mod summary;

use summary::HomeTarget;

/// What the main area shows, as far as the home screen gives way to a change of it: another
/// cluster or a set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct MainKey {
    cluster: Option<flint_core::ClusterId>,
    /// The running set's list.
    set: Option<EntityId>,
}

/// A dashboard over existing feeds. Its pins never become the running set.
pub(super) struct HomeDashboard {
    set: ClusterSet,
    pub(super) pins: flint_core::handle::OpenedSet,
    pub(super) view: Entity<SetDashboardView>,
}

/// The problem list of some of the watched clusters, with what it was built from: it stands only
/// for those clusters and that read of their cards.
struct ScopedProblems {
    /// [`HomePage::cards_read`] then.
    read: u64,
    clusters: ScopedClusters,
    problems: CrossClusterProblems,
}

/// Each cluster of a [`ScopedProblems`], with its shown name if it has no problem data: that name
/// is all the list says of it, and the cards hold everything it says of the others.
type ScopedClusters = BTreeMap<String, Option<String>>;

fn scoped_clusters<'a>(
    cards: impl IntoIterator<Item = (&'a str, Option<&'a ClusterCard>)>,
    names: &ClusterNames,
) -> ScopedClusters {
    cards
        .into_iter()
        .map(|(cluster, card)| {
            let uncovered = match card {
                Some(card) => card.problems.is_none().then(|| card.shown.clone()),
                None => Some(names.exact(cluster)),
            };
            (cluster.to_owned(), uncovered)
        })
        .collect()
}

/// The home screen's state in the workspace.
#[derive(Default)]
pub(in crate::ui) struct HomePage {
    /// Opened from the Home entry, over what the main area showed.
    pub open: bool,
    pub alerts: Option<crate::ui::alert_center::inbox::Filters>,
    /// What the main area showed when it opened: another cluster or set opened meanwhile
    /// leaves it.
    opened_over: Option<MainKey>,
    /// When each watched cluster's feed was last seen reading it, for the age of values the feed
    /// no longer refreshes.
    last_read: std::collections::HashMap<String, Timestamp>,
    /// The cards last read, in sidebar order.
    cards: Vec<HomeCard>,
    pub(super) problems: CrossClusterProblems,
    /// Moves whenever `cards` are read again.
    cards_read: u64,
    /// The problem list of part of `cards`, such as a large set's members, kept until the
    /// clusters or their cards change.
    scoped: RefCell<Option<ScopedProblems>>,
    /// How often a scoped list was built for a draw, and not with the cards.
    #[cfg(test)]
    scoped_builds: std::cell::Cell<usize>,
    /// The watched clusters and states those cards were read for.
    built_for: Vec<(String, KeepWatching)>,
    /// No feed changed since the cards were read.
    current: bool,
    reading: bool,
    /// A feed changed while the cards were being read.
    dirty: bool,
    /// The cards follow the sidebar's order, and not worst first.
    sidebar_order: bool,
    /// Healthy, fully checked clusters are expanded instead of folded into one summary line.
    healthy_expanded: bool,
    /// Active column sort in compact table mode.
    table_sort: TableSort,
    /// Home-local filters (set, severity, coverage); name query follows the sidebar filter.
    pub(super) filter: HomeFilter,
    pub(super) dashboard: Option<HomeDashboard>,
    dashboard_request: Option<Task<()>>,
    /// The problem list shows every row, and not only its top ones.
    problems_expanded: bool,
    /// Why the last card's Sign in was refused, until the next one.
    pub(in crate::ui) sign_in_error: Option<String>,
    /// The cluster that one was of. `None` for a Sign in to several.
    pub(super) sign_in_asked: Option<String>,
    _read: Option<Task<()>>,
    _watch: Vec<Task<()>>,
    /// Keeps the cards' clusters' Warning events and claims polled while the cards show.
    counts: flint_core::telemetry::SideInterests,
    /// The problem click being opened and the activations it asked for, reached through
    /// `Deref` as fields of this page.
    activation: ProblemActivation,
    /// The home screen's scroll, to bring a row the keyboard reaches into view.
    pub(in crate::ui) scroll: ScrollHandle,
    /// Kept across the frame that expands the problem list to reveal its first warning.
    problem_anchors: std::cell::OnceCell<home::ProblemAnchors>,
    /// What a summary link asked for, until the next frame is drawn.
    show_next: Option<HomeTarget>,
    /// A row of the list went while the keyboard was in the home screen: focus goes back to it
    /// if the row held it.
    refocus: u8,
    /// Focus was inside the home screen when it was last drawn.
    focus_inside: bool,
    /// The home screen itself had focus when the window was last drawn.
    focused: bool,
    /// Its cards and rows, scrolled into view as Up and Down reach them.
    blocks: RevealBlocks,
    /// The problem row that held focus when the home screen was last drawn.
    held_row: Option<FocusHandle>,
    /// Cutoff for Home's "Since you last looked" strip (#1307), initialized from `state.toml`.
    pub(in crate::ui) since_last_looked: Option<Timestamp>,
    /// The clusters of that strip whose incident rows are shown, by context name.
    since_expanded: std::collections::BTreeSet<String>,
    /// Whether this window was active on the last activation check.
    pub(in crate::ui) window_active: bool,
    /// Local recordings shared by problem menus, Alerts and the incident strip.
    recordings: Vec<flint_core::recordings::RecordingSummary>,
    /// Refresh the local list when a problem dashboard or Alerts is visible.
    pub(in crate::ui) recordings_dirty: bool,
    /// The connections up when [`Self::recordings`] was last asked for
    /// ([`Workspace::connections_up`]).
    recordings_read_on: u64,
    loading_recordings: bool,
    _recordings: Option<Task<()>>,
    /// The cards were given by a test, and are not read again.
    #[cfg(test)]
    frozen: bool,
}

impl std::ops::Deref for HomePage {
    type Target = ProblemActivation;

    fn deref(&self) -> &ProblemActivation {
        &self.activation
    }
}

impl std::ops::DerefMut for HomePage {
    fn deref_mut(&mut self) -> &mut ProblemActivation {
        &mut self.activation
    }
}

impl HomePage {
    fn problem_anchors(&self) -> home::ProblemAnchors {
        self.problem_anchors
            .get_or_init(|| home::ProblemAnchors::new(&self.scroll))
            .clone()
    }
}

impl Workspace {
    /// Every navigation by the person passes here, once its checks have passed (a key that does
    /// nothing is not one): a waiting problem click, here or on an alert, is over. Called from
    /// each handler that changes the view or the cluster, and from nowhere else.
    pub(in crate::ui) fn navigated(&mut self, cx: &mut Context<Self>) {
        self.home.navigated();
        self.model
            .update(cx, |model, _| model.navigation_epoch += 1);
    }

    /// The cluster `name` as the person sees it now, for a pick that is asked for again pinned.
    pub(in crate::ui) fn picked(&self, name: &str, cx: &App) -> Option<PickedCluster> {
        let summary = self.cluster_summary(name, cx)?;
        Some(PickedCluster {
            name: name.to_owned(),
            pin: summary.read_pin(),
            generation: summary.generation,
            at: self.model.read(cx).navigation_epoch,
        })
    }

    /// Reads the cards again whenever a feed changes, and as their values age.
    pub(super) fn watch_home_feeds(&mut self, cx: &mut Context<Self>) {
        let mut updates = self.model.read(cx).core().telemetry_updates();
        let on_update = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                if this
                    .update(cx, |ws, cx| {
                        ws.refresh_home(cx);
                        // Sidebar problem counts follow this feed on every screen.
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let age_out = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AGE_OUT_INTERVAL).await;
                if this.update(cx, |ws, cx| ws.refresh_home(cx)).is_err() {
                    break;
                }
            }
        });
        // A card counting down to its connection's next try says so to the second.
        let countdown = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(COUNTDOWN_INTERVAL).await;
                let alive = this.update(cx, |ws, cx| {
                    let counting = ws.home_shown(cx)
                        && ws
                            .model
                            .read(cx)
                            .keep_watching_views()
                            .values()
                            .any(|view| view.retry_at.is_some());
                    if ws.model.read(cx).first_read_due() {
                        ws.refresh_home(cx);
                        if ws.home.dashboard.is_none() && ws.set_dashboard().is_some() {
                            ws.refresh_set_dashboard(cx);
                        }
                        cx.notify();
                    } else if counting {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self.home._watch = vec![on_update, age_out, countdown];
    }

    /// What the main area shows under the home screen, as far as it gives way to it: another
    /// cluster or a set opened meanwhile. Views that open by themselves (a list restored, the
    /// overview once discovery ends) do not count; the navigation and Open Object leave the
    /// home screen on their own.
    fn main_key(&self) -> MainKey {
        MainKey {
            cluster: self.cluster.clone(),
            set: self.sets.running.as_ref().map(|r| r.list.entity_id()),
        }
    }

    pub(super) fn open_home_set(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home.filter = HomeFilter {
            set: Some(name),
            ..Default::default()
        };
        self.open_home(window, cx);
    }

    /// Home filters by a set's name: carries the filter, and the dashboard over it, to the name
    /// that set has now, and drops the filter with a deleted set, so that a later set of that name
    /// is not filtered to. `before` are the saved sets as they were.
    pub(super) fn follow_renamed_home_set(&mut self, before: &[ClusterSet]) {
        let Some(name) = &self.home.filter.set else {
            return;
        };
        let Some(was) = before.iter().find(|set| set.name == *name) else {
            return;
        };
        let Some(now) = self.sets.saved().iter().find(|set| set.id == was.id) else {
            self.home.filter.set = None;
            return;
        };
        let name = now.name.clone();
        if let Some(dashboard) = &mut self.home.dashboard
            && dashboard.set.id == now.id
        {
            dashboard.set.name = name.clone();
        }
        self.home.filter.set = Some(name);
    }

    pub(super) fn large_home_set(&self, cx: &App) -> Option<&ClusterSet> {
        let name = self.home.filter.set.as_ref()?;
        if self.home.alerts.is_some() || !self.home_shown(cx) {
            return None;
        }
        self.sets
            .saved()
            .iter()
            .find(|set| set.name == *name && set.members.len() > MAX_OPEN_TOGETHER_MEMBERS)
    }

    pub(super) fn show_home_dashboard(
        &mut self,
        set: ClusterSet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigated(cx);
        if let Some(dashboard) = &self.home.dashboard {
            window.focus(&dashboard.view.read(cx).focus_handle(cx), cx);
        }
        self.read_home_dashboard(set, window, cx);
    }

    /// Takes a large set's dashboard off Home. `true` if focus was in it.
    pub(super) fn take_home_dashboard(&mut self, window: &Window, cx: &App) -> bool {
        self.home.dashboard_request = None;
        self.home.dashboard.take().is_some_and(|dashboard| {
            dashboard
                .view
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
        })
    }

    /// Keeps Home's dashboard on its set: closed once that set is no longer a large one open on
    /// Home, and read again, in place, once its members were edited.
    fn follow_home_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dashboard) = &self.home.dashboard else {
            return;
        };
        let now = self
            .large_home_set(cx)
            .filter(|now| now.id == dashboard.set.id)
            .cloned();
        match now {
            Some(now) if now.members == dashboard.set.members => {}
            Some(now) => {
                if let Some(dashboard) = &mut self.home.dashboard {
                    dashboard.set = now.clone();
                }
                self.read_home_dashboard(now, window, cx);
            }
            None => {
                if self.take_home_dashboard(window, cx) && self.home_shown(cx) {
                    let home = self.home_focus.clone();
                    window.defer(cx, move |window, cx| window.focus(&home, cx));
                }
            }
        }
    }

    /// Asks the core which members of `set` its dashboard may read, and shows them: in the
    /// dashboard already open, which keeps its focus, or in a new one.
    fn read_home_dashboard(
        &mut self,
        set: ClusterSet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = self.core(cx).dashboard_members(set.clone());
        self.home.dashboard_request = Some(cx.spawn_in(window, async move |this, cx| {
            let pins = request.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                // Renamed meanwhile, it is the same set.
                let Some(set) = ws
                    .large_home_set(cx)
                    .filter(|now| now.id == set.id && now.members == set.members)
                    .cloned()
                else {
                    return;
                };
                let Some(pins) = pins else {
                    if ws.take_home_dashboard(window, cx) {
                        window.focus(&ws.home_focus, cx);
                    }
                    ws.refuse("Could not read the cluster set.".to_owned(), cx);
                    return;
                };
                if let Some(dashboard) = &mut ws.home.dashboard {
                    dashboard.view.update(cx, |view, _| view.drop_read());
                    (dashboard.set, dashboard.pins) = (set, pins);
                    ws.refresh_set_dashboard(cx);
                    cx.notify();
                    return;
                }
                let view = cx.new(|cx| {
                    let mut view = SetDashboardView::new(cx);
                    view.home_actions = Some(Self::dashboard_card_actions());
                    view
                });
                window.focus(&view.read(cx).focus_handle(cx), cx);
                ws.home.dashboard = Some(HomeDashboard { set, pins, view });
                ws.refresh_set_dashboard(cx);
                cx.notify();
            });
        }));
    }

    /// Shows the home screen over the main area. The active cluster stays connected.
    pub(super) fn open_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_fleet_page(window, cx);
        self.home.alerts = None;
        self.home.recordings_dirty = true;
        self.refresh_home(cx);
        cx.notify();
    }

    pub(in crate::ui) fn can_open_alerts(&self) -> bool {
        !self.settings_page.open
    }

    pub(in crate::ui) fn open_alerts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_fleet_page(window, cx);
        self.home.alerts.get_or_insert_default();
        // Alerts says when the webhooks can't be sent to, so look again, however it was opened.
        crate::ui::alert_webhook::reload(cx).detach();
        self.home.recordings_dirty = true;
        self.refresh_home(cx);
        cx.notify();
    }

    /// Home and Alerts cover the same panes and give way to the same navigation.
    fn open_fleet_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.home.dashboard_request = None;
        self.home.dashboard = None;
        self.navigated(cx);
        // Home is a view of the main area: a maximized dock gives it back.
        self.dock_maximized = false;
        // An activation still out moves the cluster later: not a reason to leave Home.
        self.home.adopt = self.home.activations_out > 0;
        self.home.open = true;
        self.home.opened_over = Some(self.main_key());
        window.focus(&self.home_focus, cx);
    }

    pub(in crate::ui) fn change_alert_filters(
        &mut self,
        change: impl FnOnce(&mut crate::ui::alert_center::inbox::Filters),
        cx: &mut Context<Self>,
    ) {
        if let Some(filters) = &mut self.home.alerts {
            change(filters);
            cx.notify();
        }
    }

    pub(in crate::ui) fn alert_filters_mut(
        &mut self,
    ) -> Option<&mut crate::ui::alert_center::inbox::Filters> {
        self.home.alerts.as_mut()
    }

    /// Initializes the "Since you last looked" cutoff from `state.toml` and current window focus.
    pub(super) fn init_home_last_looked(&mut self, window: &Window) {
        self.home.since_last_looked = self.ui_state.last_looked_at();
        self.home.window_active = window.is_window_active();
        self.home.recordings_dirty = true;
    }

    /// Tracks window focus/blur: when the window loses focus and nothing new is waiting in the
    /// strip, advances and persists `last_looked_at`.
    pub(super) fn on_window_activation(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        let was_active = std::mem::replace(&mut self.home.window_active, active);
        if was_active && !active {
            self.record_last_looked(cx);
        }
    }

    pub(in crate::ui) fn record_last_looked(&mut self, cx: &mut Context<Self>) {
        if self.has_unacknowledged_since(cx) {
            return;
        }
        let now = Timestamp::now();
        self.home.since_last_looked = Some(now);
        // A new strip starts with every cluster folded again.
        self.home.since_expanded.clear();
        let save = self.ui_state.set_last_looked_at(Some(now));
        self.persist(save, cx);
    }

    /// Updates `last_looked_at` in `ui_state` on quit/close when the window was active and no
    /// unacknowledged incidents are waiting in the strip.
    pub(super) fn finish_last_looked_for_save(
        &mut self,
        cx: &App,
    ) -> Option<(std::path::PathBuf, flint_core::settings::State)> {
        if !self.home.window_active || self.has_unacknowledged_since(cx) {
            return None;
        }
        let now = Timestamp::now();
        self.home.since_last_looked = Some(now);
        self.ui_state.set_last_looked_at(Some(now))
    }

    pub(in crate::ui) fn has_unacknowledged_since(&self, cx: &App) -> bool {
        let Some(alerts) = cx.try_global::<super::super::alert_center::Alerts>() else {
            return false;
        };
        let cutoff = self.home.since_last_looked;
        // Acknowledged a moment ago, they can still come back.
        if crate::ui::alert_center::undo::offered(cx) {
            return true;
        }
        alerts.0.read(cx).recent_alerts().any(|alert| {
            !alert.acknowledged
                && !alert.suppressed
                && alert.snoozed_until.is_none()
                && cutoff.is_none_or(|since| alert.at >= since)
        })
    }

    fn since_last_looked(&self, cx: &App) -> Option<SinceLastLooked> {
        let alerts = cx.try_global::<super::super::alert_center::Alerts>()?;
        let center = alerts.0.read(cx);
        let names = self.model.read(cx).names();
        since_last_looked::build(
            center.recent_alerts(),
            self.home.since_last_looked,
            &self.home.recordings,
            |context| names.exact(context),
            Timestamp::now(),
            &jiff::tz::TimeZone::system(),
        )
        .map(|summary| summary.expand(|key| self.home.since_expanded.contains(key)))
    }

    /// Shows or hides one cluster's incident rows in the "Since you last looked" strip.
    pub(super) fn toggle_since_last_looked_cluster(
        &mut self,
        cluster: &str,
        cx: &mut Context<Self>,
    ) {
        if !self.home.since_expanded.remove(cluster) {
            self.home.since_expanded.insert(cluster.to_owned());
        }
        cx.notify();
    }

    pub(super) fn incident_recordings(&self) -> &[flint_core::recordings::RecordingSummary] {
        &self.home.recordings
    }

    /// Changes whenever a cluster's connection comes up or goes, or becomes another one. The core
    /// names an earlier recording's server only while it is connected as it was recorded.
    fn connections_up(&self, cx: &App) -> u64 {
        let model = self.model.read(cx);
        let mut hash = DefaultHasher::new();
        for cluster in &model.clusters {
            let name = &cluster.info.name;
            let connected = matches!(cluster.state, ConnectionState::Connected(_));
            let kept = model.keep_watching(name).is_some_and(|view| view.feed_up);
            if (connected || kept) && !cluster.paused {
                (name, cluster.generation, cluster.fingerprint).hash(&mut hash);
            }
        }
        hash.finish()
    }

    fn refresh_home_recordings(&mut self, cx: &mut Context<Self>) {
        let up = self.connections_up(cx);
        if self.home.recordings_read_on != up {
            self.home.recordings_read_on = up;
            self.home.recordings_dirty = true;
        }
        if self.home.loading_recordings || !self.home.recordings_dirty {
            return;
        }
        self.home.recordings_dirty = false;

        self.home.loading_recordings = true;
        let core = self.model.read(cx).core().clone();
        let read = cx.background_spawn(async move { core.list_recordings().await });
        self.home._recordings = Some(cx.spawn(async move |this, cx| {
            let listed = read.await;
            let _ = this.update(cx, |ws, cx| {
                ws.home.loading_recordings = false;
                if let Ok(recordings) = listed {
                    ws.home.recordings = recordings;
                    cx.notify();
                }
            });
        }));
    }

    /// Puts the cards worst first, or back in the sidebar's order.
    pub(super) fn toggle_home_order(&mut self, cx: &mut Context<Self>) {
        self.home.sidebar_order = !self.home.sidebar_order;
        cx.notify();
    }

    /// Switches Home between compact table and cards, saving the choice in `state.toml`.
    pub(super) fn toggle_home_layout(&mut self, cx: &mut Context<Self>) {
        let missing = self.model.read(cx).missing_watches().len();
        let watched_count = self.home_plan(cx).watched.len() + missing;
        let current = home_table::resolve_layout(self.ui_state.home_layout(), watched_count);
        let next = match current {
            HomeLayout::Cards => HomeLayout::Compact,
            HomeLayout::Compact => HomeLayout::Cards,
        };
        let save = self.ui_state.set_home_layout(Some(next));
        self.persist(save, cx);
        cx.notify();
    }

    /// Expands or folds healthy, fully checked clusters on Home.
    pub(super) fn toggle_home_healthy(&mut self, cx: &mut Context<Self>) {
        self.home.healthy_expanded = !self.home.healthy_expanded;
        cx.notify();
    }

    /// Sorts the Home compact table by `column`, flipping direction if already active.
    pub(super) fn sort_home_table(&mut self, column: &str, cx: &mut Context<Self>) {
        let Some(column) = SortColumn::from_id(column) else {
            return;
        };
        self.home.table_sort = self.home.table_sort.toggle(column);
        cx.notify();
    }

    pub(super) fn cycle_home_severity_filter(&mut self, cx: &mut Context<Self>) {
        self.home.filter.severity = self.home.filter.severity.next();
        cx.notify();
    }

    pub(super) fn cycle_home_coverage_filter(&mut self, cx: &mut Context<Self>) {
        self.home.filter.coverage = self.home.filter.coverage.next();
        cx.notify();
    }

    pub(super) fn toggle_home_held_filter(&mut self, cx: &mut Context<Self>) {
        self.home.filter.held = !self.home.filter.held;
        cx.notify();
    }

    pub(super) fn cycle_home_set_filter(&mut self, cx: &mut Context<Self>) {
        let names: Vec<String> = self
            .sets
            .saved()
            .iter()
            .map(|set| set.name.clone())
            .collect();
        self.home.filter.set = match &self.home.filter.set {
            None => names.into_iter().next(),
            Some(current) => names
                .iter()
                .position(|name| name == current)
                .and_then(|pos| names.get(pos + 1).cloned()),
        };
        cx.notify();
    }

    pub(super) fn clear_home_filters(&mut self, cx: &mut Context<Self>) {
        self.home.filter = HomeFilter::default();
        cx.notify();
    }

    pub(super) fn toggle_problem_group(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let header = if self.home_shown(cx) && self.home.dashboard.is_none() {
            cx.notify();
            let header = self.home.problems.toggle_group(id, window, cx);
            let fleet = &self.home.problems;
            if let Some(scoped) = self.home.scoped.get_mut() {
                scoped.problems = std::mem::take(&mut scoped.problems).keep_focus_of(fleet);
            }
            header
        } else {
            let Some(view) = self.set_dashboard() else {
                return;
            };
            view.update(cx, |view, cx| {
                cx.notify();
                view.model.problems.toggle_group(id, window, cx)
            })
        };
        if let Some(header) = header {
            window.focus(&header, cx);
        }
    }

    /// Shows every row of the problem list, or only its top ones.
    pub(super) fn toggle_home_problems(&mut self, cx: &mut Context<Self>) {
        if (!self.home_shown(cx) || self.home.dashboard.is_some())
            && !self.local_screen_open()
            && let Some(view) = self.set_dashboard()
        {
            view.update(cx, |view, cx| view.toggle_problems(cx));
            return;
        }
        self.expand_home_problems(!self.home.problems_expanded);
        cx.notify();
    }

    fn expand_home_problems(&mut self, expanded: bool) {
        self.home.problems_expanded = expanded;
        self.home.problems = std::mem::take(&mut self.home.problems).expandable(expanded);
        if let Some(scoped) = self.home.scoped.get_mut() {
            scoped.problems = std::mem::take(&mut scoped.problems).expandable(expanded);
        }
    }

    /// Leaves the home screen for the view under it.
    pub(super) fn leave_home(&mut self) {
        // Every way to the main area (a kind, an object, an overview) leaves home first, and
        // asks to see it: a maximized dock gives it back.
        self.dock_maximized = false;
        self.home.alerts = None;
        self.home.open = false;
        self.home.dashboard_request = None;
        self.home.dashboard = None;
        self.home.opened_over = None;
    }

    /// Leaves the home screen when another cluster or a set was opened meanwhile, and reads the
    /// cards when what they show changed. Called as the workspace draws.
    pub(super) fn home_follow_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.home.open && self.home.opened_over.as_ref() != Some(&self.main_key()) {
            if self.home.adopt {
                self.home.opened_over = Some(self.main_key());
            } else {
                self.leave_home();
            }
        }
        self.follow_home_dashboard(window, cx);
        // A problem row that held focus went with a refresh: focus falls back to the list, so
        // Up and Down keep moving through what is left. Only the frames right after the
        // refresh count, so focus the person moved elsewhere is left alone.
        let inside = self.home_shown(cx) && self.home_focus.contains_focused(window, cx);
        if self.home.refocus > 0 {
            self.home.refocus -= 1;
            if self.home.focus_inside && !inside && self.home_shown(cx) {
                self.home.refocus = 0;
                let list = self.home_focus.clone();
                window.defer(cx, move |window, cx| window.focus(&list, cx));
            }
        }
        self.home.focus_inside = inside;
        self.home.focused = self.home_focus.is_focused(window);
        self.home.held_row = self.home.problems.focused_row(window, cx);
        if self.home_shown(cx)
            && !self.home.reading
            && (!self.home.current || self.home.built_for != self.home_plan(cx).watched)
        {
            self.refresh_home(cx);
        }
        // The Overview's rows offer Replay too.
        if self.home_shown(cx) || self.set_dashboard().is_some() || self.dashboard.is_some() {
            self.refresh_home_recordings(cx);
        }
        self.show_home_target(window, cx);
        self.reveal_suppressed(window, cx);
    }

    /// Whether the main area shows the home screen: opened from the Home entry, or in place of
    /// an empty main area.
    pub(in crate::ui) fn home_shown(&self, cx: &App) -> bool {
        let model = self.model.read(cx);
        if self.home.alerts.is_some() {
            return true;
        }
        // With no context at all, the main area keeps saying where Flint looked, unless a saved
        // watch is missing: Home says which.
        if self.local_screen_open() || !model.loaded || model.nothing_listed() {
            return false;
        }
        self.home.open
            || (model.active_cluster().is_none()
                && !self.sets.is_open()
                && self.edit_shown_alone(cx).is_none())
    }

    /// Every cluster in sidebar order, split into cards and rows.
    fn home_plan(&self, cx: &App) -> HomePlan {
        let model = self.model.read(cx);
        home::plan(model.clusters.iter().map(|cluster| {
            let name = cluster.info.name.as_str();
            let status = model
                .keep_watching(name)
                .map_or(KeepWatching::Off, |view| view.status);
            (name, status, model.coverage(cluster))
        }))
    }

    /// Use the same route and sign-in eligibility for the card note and its button.
    pub(super) fn home_sign_in(
        &self,
        cluster: &str,
        cx: &App,
    ) -> Option<Result<home::CardSignIn, &'static str>> {
        let model = self.model.read(cx);
        let view = model.keep_watching(cluster)?;
        if !matches!(
            view.status,
            KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
        ) || model.sign_in_waits_for(cluster).is_some()
        {
            return None;
        }
        let summary = self.cluster_summary(cluster, cx)?;
        home::card_sign_in(
            cluster,
            Some(view),
            summary.info.server.as_deref(),
            home::CardRoute {
                now: summary.info.grant_server().as_deref(),
                kept: view.route.as_deref(),
            },
            model
                .active_cluster()
                .is_some_and(|c| c.info.name == cluster)
                || self.sets.has_member(Some(cluster)),
        )
    }

    /// Each watched cluster as it stands now. Reads only what the core already holds, and no
    /// feed of a cluster whose keep-watching state says it may not run.
    fn home_reads(&self, watched: &[(String, KeepWatching)], cx: &App) -> Vec<HomeRead> {
        let model = self.model.read(cx);
        let names = model.names();
        let alerts = cx
            .try_global::<super::super::alert_center::Alerts>()
            .map(|alerts| alerts.0.read(cx));
        watched
            .iter()
            .filter_map(|(cluster, status)| {
                let summary = self.cluster_summary(cluster, cx)?;
                let coverage = model.coverage(summary);
                let blocked = home::blocked_text(
                    &coverage,
                    model.keep_watching(cluster),
                    self.home_sign_in(cluster, cx).as_ref(),
                );
                let server = summary.info.server.clone();
                let telemetry = blocked
                    .is_none()
                    .then(|| model.core().cluster_status(cluster))
                    .flatten()
                    .filter(|status| status.generation == summary.generation)
                    .and_then(|status| status.telemetry);
                let blocked = blocked.map(|why| {
                    CardState::blocked(why, matches!(coverage, Coverage::Paused { .. }))
                });
                let blocked = model.card_block(summary, &coverage, telemetry.as_ref(), blocked);
                Some(HomeRead {
                    last_read: self.home.last_read.get(cluster.as_str()).copied(),
                    read: ClusterRead {
                        cluster: cluster.clone(),
                        shown: names.exact(cluster),
                        tag: model.cluster_tag(summary),
                        telemetry,
                        blocked,
                        thresholds: model.settings.thresholds_for(cluster, server.as_deref()),
                        server: server.unwrap_or_default(),
                        definition: summary.definition,
                        fingerprint: summary.fingerprint.unwrap_or(0),
                    },
                    status: *status,
                    latest_alert: alerts.and_then(|alerts| alerts.latest_alert(summary)),
                })
            })
            .collect()
    }

    /// Reads the cards again off the UI thread, one read at a time, while the home screen shows.
    pub(super) fn refresh_home(&mut self, cx: &mut Context<Self>) {
        if self.home.dashboard.is_some() {
            self.refresh_set_dashboard(cx);
        }
        #[cfg(test)]
        if self.home.frozen {
            return;
        }
        if !self.home_shown(cx) {
            self.home.current = false;
            // Kept clusters' counts are held by the core while a feed reads them for keep
            // watching: Home's own interest covers only what it shows.
            self.home.counts.clear();
            return;
        }
        if self.home.reading {
            self.home.dirty = true;
            return;
        }
        let watched = self.home_plan(cx).watched;
        let seen = Timestamp::now();
        let model = self.model.read(cx);
        for (cluster, _) in &watched {
            if model
                .core()
                .telemetry(cluster)
                .is_some_and(|telemetry| home::is_reading(&telemetry))
            {
                self.home.last_read.insert(cluster.clone(), seen);
            }
        }
        let reads = self.home_reads(&watched, cx);
        // Only a card that may show its counts asks for them: a paused, moved or unconfirmed
        // cluster's card reads nothing, and so has nothing polled for it.
        let core = self.model.read(cx).core().clone();
        self.home.counts.hold(
            &core,
            SideNeed::EventsAndClaims,
            reads
                .iter()
                .filter(|read| read.read.blocked.is_none() && read.read.telemetry.is_some())
                .map(|read| read.read.cluster.as_str()),
        );
        self.home.reading = true;
        self.home.dirty = false;
        self.home.current = true;
        self.home.built_for = watched;
        let expanded = self.home.problems_expanded;
        let set = self.large_home_set(cx).map(|set| set.members.clone());
        let job = cx.background_spawn(async move {
            let now = Timestamp::now();
            let cards = home::build(reads, now);
            let problems = CrossClusterProblems::build(
                cards.iter().map(|card| (card.cluster(), Some(&card.card))),
                now,
            )
            .expandable(expanded);
            // A large set's own list, unless it has every card.
            let scoped = set.and_then(|pins| {
                let members: Vec<_> = cards
                    .iter()
                    .filter(|card| {
                        home_table::matches_set(
                            card.cluster(),
                            Some(&card.card.server),
                            None,
                            Some(&pins),
                        )
                    })
                    .map(|card| (card.cluster(), Some(&card.card)))
                    .collect();
                (members.len() < cards.len()).then(|| ScopedProblems {
                    read: 0,
                    clusters: scoped_clusters(members.iter().copied(), &ClusterNames::default()),
                    problems: CrossClusterProblems::build(members, now),
                })
            });
            (cards, problems, scoped)
        });
        self.home._read =
            Some(cx.spawn(async move |this, cx| {
                let (cards, problems, scoped) = job.await;
                let _ =
                    this.update(cx, |ws, cx| {
                        ws.home.reading = false;
                        #[cfg(test)]
                        if ws.home.frozen {
                            return;
                        }
                        // Read from a feed that has since been replaced or stopped: read again.
                        let stale = cards.iter().any(|card| {
                            !ws.feed_still_runs(card.cluster(), card.card.feed.as_ref(), cx)
                        });
                        if !stale {
                            ws.home.cards = cards;
                            ws.home.cards_read += 1;
                            // The list may have been expanded or collapsed while this read ran.
                            let problems = problems
                                .expandable(ws.home.problems_expanded)
                                .with_focus(&ws.home.problems, cx);
                            // Only a row that held focus gives it back.
                            if ws.home.held_row.as_ref().is_some_and(|held| {
                                problems.dropped_row_held(&ws.home.problems, held)
                            }) {
                                ws.home.refocus = 3;
                            }
                            ws.home.problems = problems;
                            ws.home.scoped = RefCell::new(scoped.map(|scoped| {
                                ScopedProblems {
                                    read: ws.home.cards_read,
                                    problems: scoped
                                        .problems
                                        .expandable(ws.home.problems_expanded)
                                        .keep_focus_of(&ws.home.problems),
                                    ..scoped
                                }
                            }));
                        }
                        if std::mem::take(&mut ws.home.dirty) || stale {
                            ws.refresh_home(cx);
                        }
                        cx.notify();
                    });
            }));
    }

    /// Whether `cluster`'s feed is still `feed`, the one a card was read from (`None`: the card
    /// read no feed, so nothing can have gone stale).
    fn feed_still_runs(&self, cluster: &str, feed: Option<&FeedId>, cx: &App) -> bool {
        feed.is_none_or(|feed| {
            self.model
                .read(cx)
                .core()
                .telemetry(cluster)
                .is_some_and(|telemetry| {
                    self.cluster_summary(cluster, cx)
                        .is_some_and(|summary| summary.generation == telemetry.generation)
                        && unreadable_state(&telemetry.snapshot.availability).is_none()
                        && FeedId::of(&telemetry) == *feed
                })
        })
    }

    /// The card read for `cluster` in its present state and from the feed it runs now, if any.
    fn home_card(&self, cluster: &str, status: KeepWatching, cx: &App) -> Option<&HomeCard> {
        self.home.cards.iter().find(|card| {
            card.cluster() == cluster
                && card.status == status
                && self.feed_still_runs(cluster, card.card.feed.as_ref(), cx)
        })
    }

    /// The problem list of `watched` alone, built once for these clusters and this read of their
    /// cards.
    fn scoped_problems(
        &self,
        watched: &[WatchedCard<'_>],
        names: &ClusterNames,
    ) -> CrossClusterProblems {
        let cards = || {
            watched.iter().map(|watched| {
                (
                    watched.cluster.as_str(),
                    watched.card.map(|home| &home.card),
                )
            })
        };
        let read = self.home.cards_read;
        let clusters = scoped_clusters(cards(), names);
        let mut scoped = self.home.scoped.borrow_mut();
        if let Some(scoped) = &*scoped
            && scoped.read == read
            && scoped.clusters == clusters
        {
            return scoped.problems.clone();
        }
        #[cfg(test)]
        self.home.scoped_builds.update(|builds| builds + 1);
        let problems = CrossClusterProblems::build_with_names(cards(), Timestamp::now(), names)
            .expandable(self.home.problems_expanded)
            .keep_focus_of(&self.home.problems);
        *scoped = Some(ScopedProblems {
            read,
            clusters,
            problems: problems.clone(),
        });
        problems
    }

    fn home_view(&self, cx: &App) -> HomeView<'_> {
        let plan = self.home_plan(cx);
        let model = self.model.read(cx);
        let names = model.names();
        let settings = model.settings_problem();
        let ids = plan.watched.iter().map(|(cluster, _)| cluster.as_str());
        let reach = Reach::over(model, ids);
        let mut watched: Vec<_> = plan
            .watched
            .into_iter()
            .map(|(cluster, status)| {
                let summary = self.cluster_summary(&cluster, cx);
                let view = model.keep_watching(&cluster);
                let sign_in = self.home_sign_in(&cluster, cx);
                // A connected cluster's refresh waiting is no click to withdraw.
                let connected = summary
                    .is_some_and(|c| matches!(c.state, flint_core::ConnectionState::Connected(_)));
                let coverage =
                    summary.map_or(Coverage::NotWatched, |summary| model.coverage(summary));
                let waiting_for =
                    summary.and_then(|summary| model.waiting_phrase(summary, &coverage));
                let unreachable = home::unreachable_text(&coverage, std::time::Instant::now());
                // Read only as the selected cluster: it may be kept watching from here.
                let keep = (status == KeepWatching::Off).then(|| home::keep_button(view, settings));
                // The button can change before the background card read catches up.
                let blocked = home::blocked_text(&coverage, view, sign_in.as_ref());
                // With no feed to read, it has no values to show: why stands in their place.
                // Values carried from an earlier feed stay while its connection waits its turn,
                // its state saying so.
                let card = self
                    .home_card(&cluster, status, cx)
                    .filter(|card| unreachable.is_none() || card.card.carried)
                    .filter(|card| blocked.is_none() || card.card.state.note() == blocked);
                let moved = super::super::clusters::moved_word(&coverage, view);
                WatchedCard {
                    alerts_off: false,
                    coverage,
                    keep,
                    card,
                    unreachable: if card.is_none() {
                        unreachable.or(blocked)
                    } else {
                        unreachable
                    },
                    missing: None,
                    shown: names.exact(&cluster),
                    cancel: waiting_for.is_some() && !connected,
                    waiting_for,
                    cluster,
                    session: view.and_then(|view| view.session),
                    kept: super::super::clusters::kept_watching(view),
                    moved,
                    session_tip: view.and_then(keep_watching::session_tip),
                    sign_in,
                }
            })
            .collect();
        let missing = model.missing_watches();
        watched.extend(self.missing_cards(&missing, &names));
        for card in &mut watched {
            card.alerts_off = reach.is_muted(&card.cluster);
        }
        if !self.home.sidebar_order {
            home::order_worst_first(&mut watched);
        }
        // Over every watched cluster: a queue may hold some outside a large set open here.
        let queue = model
            .sign_in_queue()
            .and_then(|queue| QueuePanel::new(queue, &watched, |cluster| names.exact(cluster)));
        let saved_sets = self.sets.saved();
        let sets = home_sets::rank(saved_sets, |cluster| {
            watched
                .iter()
                .find(|watched| watched.cluster == cluster)
                .map_or(
                    home_sets::MemberState::NotWatched,
                    home_sets::MemberState::from_watched,
                )
        });
        let set_names: Vec<String> = saved_sets.iter().map(|set| set.name.clone()).collect();
        let total_watched = watched.len();
        let layout = home_table::resolve_layout(self.ui_state.home_layout(), total_watched);
        let filter = self.home_filter(cx);
        let set_members: Option<&[flint_core::settings::ClusterPin]> =
            filter.set.as_deref().and_then(|name| {
                saved_sets
                    .iter()
                    .find(|set| set.name == name)
                    .map(|set| set.members.as_slice())
            });
        let server_of = |cluster: &str| {
            self.cluster_summary(cluster, cx).map_or_else(
                || {
                    (missing.iter())
                        .find(|missing| missing.cluster == cluster)
                        .map(|missing| missing.server.as_str())
                },
                |summary| summary.info.server.as_deref(),
            )
        };
        // A large set opens here instead of a combined list. Keep its comparisons and
        // fleet offers on the same pins, before applying the other row filters.
        let counts_set = self.home.alerts.is_none()
            && set_members.is_some_and(|pins| pins.len() > MAX_OPEN_TOGETHER_MEMBERS);
        if counts_set {
            watched.retain(|item| {
                let server = server_of(&item.cluster);
                home_table::matches_filter(item, server, &HomeFilter::default(), set_members)
            });
        }
        let problems = if watched.len() == self.home.cards.len()
            && watched.iter().all(|watched| watched.card.is_some())
        {
            self.home.problems.clone()
        } else {
            // A large set leaves some cards out, a card disappeared, or a newly watched cluster
            // has not been read yet.
            self.scoped_problems(&watched, &names)
        };
        let versions = home::versions(&watched);
        let held_clusters = home_table::HeldClusters::of(&watched);
        let mut coverage = home::FleetCoverage::of(&watched);
        if counts_set && let Some(pins) = set_members {
            coverage.not_watched = pins.len().saturating_sub(watched.len());
        }
        let problems = problems.with_home_coverage(coverage.clone());
        let fleet = super::super::fleet_view::home::offers(self, problems.workload_groups(), cx);
        if filter.is_active() {
            watched.retain(|item| {
                let server = server_of(&item.cluster);
                home_table::matches_filter(item, server, &filter, set_members)
            });
        }
        let sign_ins = HomeSignIns {
            // One queue at a time, and only over clusters the filters show.
            groups: if model.sign_in_queue().is_some_and(|queue| queue.live()) {
                Vec::new()
            } else {
                home_sign_in::groups(&watched, |cluster| model.keep_watching(cluster))
            },
            queue,
        };
        let unwatched = plan
            .unwatched
            .into_iter()
            .filter_map(|(index, coverage)| {
                let summary = &model.clusters[index];
                let cluster = summary.info.name.clone();
                let label = names.of(&cluster);
                if filter.is_active()
                    && !home_table::matches_unwatched(
                        &cluster,
                        &label,
                        summary.info.server.as_deref(),
                        &filter,
                        set_members,
                    )
                {
                    return None;
                }
                let view = model.keep_watching(&cluster);
                let state = home::row_state(&coverage);
                let state_tip = view.and_then(keep_watching::session_tip);
                Some(HomeRow {
                    label,
                    tag: model.cluster_tag(summary),
                    keep: home::keep_button(view, settings),
                    state,
                    state_tip,
                    cluster,
                })
            })
            .collect();
        let since_last_looked = self.since_last_looked(cx);
        HomeView {
            worst_first: !self.home.sidebar_order,
            layout,
            sort: self.home.table_sort,
            healthy_expanded: self.home.healthy_expanded,
            filter,
            total_watched,
            counts_set,
            versions,
            coverage,
            watched,
            sets,
            set_names,
            fleet,
            problems,
            held_clusters,
            since_last_looked,
            reach,
            error: self.home.sign_in_error.clone(),
            paused: settings.map(|problem| match model.still_watched_note() {
                Some(still) => format!("{}. {still}", problem.paused()),
                None => problem.paused().to_owned(),
            }),
            sign_ins,
            unwatched,
        }
    }

    /// The problem list Home shows now.
    pub(in crate::ui) fn home_problems(&self, cx: &App) -> CrossClusterProblems {
        if let Some(dashboard) = &self.home.dashboard {
            return dashboard.view.read(cx).model.problems.clone();
        }
        let problems = self.home_view(cx).problems;
        if self.home.alerts.is_some() {
            // Alerts can refer to live rows below Home's fold.
            problems.expandable(true)
        } else {
            problems
        }
    }

    /// Shows `cards` on Home as if its feeds had read them, and reads none again, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn show_home_cards_for_test(
        &mut self,
        cards: Vec<HomeCard>,
        cx: &mut Context<Self>,
    ) {
        self.home.frozen = true;
        self.home.built_for = self.home_plan(cx).watched;
        self.home.current = true;
        self.home.problems = CrossClusterProblems::build(
            cards.iter().map(|card| (card.cluster(), Some(&card.card))),
            Timestamp::now(),
        )
        .expandable(self.home.problems_expanded)
        .with_focus(&self.home.problems, cx);
        self.home.cards = cards;
        self.home.cards_read += 1;
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::ui) fn set_home_recordings_for_test(
        &mut self,
        recordings: Vec<flint_core::recordings::RecordingSummary>,
        cx: &mut Context<Self>,
    ) {
        self.home._recordings = None;
        self.home.loading_recordings = false;
        self.home.recordings = recordings;
        self.home.recordings_dirty = false;
        self.home.recordings_read_on = self.connections_up(cx);
        cx.notify();
    }

    /// Home's fleet action on its first workload with a problem on several clusters, as a
    /// click would perform it, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn home_fleet_for_test(
        &self,
        scale: bool,
        cx: &App,
    ) -> Result<registry::FleetFromHomeProblem, String> {
        let fleet = self.home_view(cx).fleet;
        let entry = fleet.first().ok_or("no fleet entry")?;
        match scale {
            false => entry.restart.clone(),
            true => entry.scale.clone().ok_or("no scale")?,
        }
    }

    /// For a click on a card's Sign in alone ([`home::CardSignIn`]): runs the cluster's sign-in
    /// once, now, for the server and definitions the card was drawn with. The core refuses it if
    /// any of them changed since, and nothing runs; why shows on the home screen. The card
    /// comes back with the cluster's next keep-watching state.
    pub(in crate::ui) fn sign_in_home_card(
        &mut self,
        target: home::CardSignIn,
        cx: &mut Context<Self>,
    ) {
        self.home.sign_in_asked = Some(target.cluster.clone());
        let asked = self.model.read(cx).core().sign_in_watched(
            &target.cluster,
            &target.server,
            target.definition,
            target.shown,
            SignInClick::now(),
        );
        self.await_home_sign_in(asked, cx);
    }

    /// For a click on Home's Sign in to several clusters, or on what their queue asks, alone
    /// ([`SignInsClick`]): the consent for one run for each cluster the button named. The core
    /// refuses it if any of them changed since, and nothing runs; why shows on the home screen.
    pub(in crate::ui) fn sign_in_home_clusters(
        &mut self,
        click: SignInsClick,
        cx: &mut Context<Self>,
    ) {
        let clicked = SignInClick::now();
        self.home.sign_in_asked = None;
        let core = self.model.read(cx).core().clone();
        match click {
            SignInsClick::Start(targets) => {
                self.await_home_sign_in(core.start_sign_ins(targets, clicked), cx);
            }
            SignInsClick::Allow { queue, targets } => {
                self.await_home_sign_in(core.allow_sign_ins(queue, targets, clicked), cx);
            }
        }
    }

    /// Shows why the core refused the Sign in `asked`, if it does.
    fn await_home_sign_in(
        &mut self,
        asked: impl Future<Output = Result<(), String>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.home.sign_in_error = None;
        cx.spawn(async move |ws, cx| {
            if let Err(why) = asked.await {
                let _ = ws.update(cx, |ws, cx| {
                    ws.home.sign_in_error = Some(why);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    /// The links of a large set's dashboard: Home's, with a member opened only on the endpoint and
    /// feed its card was drawn from.
    fn dashboard_card_actions() -> CardActions {
        let home = Self::home_card_actions();
        Rc::new(move |card, target| match target {
            CardTarget::Cluster => Some(Box::new(OpenSetMember {
                cluster: card.cluster.clone(),
                drawn: None,
                feed: card.feed.clone(),
                server: Some(card.server.clone()),
            })),
            CardTarget::Problem { .. } => home(card, target),
        })
    }

    /// What a click on a Home card opens.
    fn home_card_actions() -> CardActions {
        Rc::new(|card, target| match target {
            CardTarget::Cluster => Some(Box::new(SelectCluster {
                cluster: card.cluster.clone(),
            })),
            CardTarget::Problem { category, kind } => {
                Some(Box::new(registry::OpenHomeProblemList {
                    cluster: card.cluster.clone(),
                    category: category.to_owned(),
                    kind,
                    feed: card.feed.clone(),
                    server: Some(card.server.clone()),
                }))
            }
        })
    }

    pub(super) fn render_home(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.home_shown(cx) {
            return None;
        }
        if let Some(filters) = &self.home.alerts {
            return Some(crate::ui::alert_center::inbox::render(
                filters,
                &self.home.recordings,
                self.sets.saved(),
                &self.home_focus,
                cx,
            ));
        }
        if let Some(dashboard) = &self.home.dashboard {
            return Some(
                v_flex()
                    .size_full()
                    .child(
                        h_flex()
                            .gap_2()
                            .p_2()
                            .child(
                                Button::new("back-to-set-filter")
                                    .small()
                                    .label("Back to Home")
                                    .on_click(registry::on_click(OpenHome)),
                            )
                            .child(dashboard.set.name.clone()),
                    )
                    .child(div().flex_1().min_h_0().child(dashboard.view.clone()))
                    .into_any_element(),
            );
        }
        let actions = Self::home_card_actions();
        let workspace = cx.entity().downgrade();
        let on_sign_in: OnSignIn = Rc::new(move |target, cx| {
            let _ = workspace.update(cx, |ws, cx| ws.sign_in_home_card(target, cx));
        });
        let workspace = cx.entity().downgrade();
        let on_sign_ins: OnSignIns = Rc::new(move |click, cx| {
            let _ = workspace.update(cx, |ws, cx| ws.sign_in_home_clusters(click, cx));
        });
        let view = self.home_view(cx);
        let alerts = AlertScope::Fleet(view.reach.clone());
        let page = home::render(
            &view,
            &actions,
            &SignInClicks {
                one: on_sign_in,
                several: on_sign_ins,
            },
            &self.focus,
            home::HomeScroll {
                scope: &self.home_focus,
                scroll: &self.home.scroll,
                problem_anchors: self.home.problem_anchors(),
                blocks: &self.home.blocks,
                focused: self.home.focused,
            },
            render_alerts_button(alerts, cx).map(IntoElement::into_any_element),
            cx,
        );
        let Some(set) = self.large_home_set(cx) else {
            return Some(page);
        };
        Some(
            v_flex()
                .size_full()
                .child(
                    h_flex()
                        .gap_2()
                        .p_2()
                        .child(
                            Button::new("home-set-dashboard")
                                .small()
                                .label(format!("Open {} Dashboard", set.name))
                                .on_click(registry::on_click(registry::OpenClusterSetDashboard)),
                        )
                        .child(div().text_xs().child(format!(
                            "Open Together supports at most {MAX_OPEN_TOGETHER_MEMBERS} clusters."
                        ))),
                )
                .child(div().flex_1().min_h_0().child(page))
                .into_any_element(),
        )
    }

    pub(in crate::ui) fn open_home_button(&self, cx: &App) -> Button {
        Button::new("open-home")
            .xsmall()
            .ghost()
            .w_full()
            .label("Home")
            .selected(self.home_shown(cx) && self.home.alerts.is_none())
            .tooltip("Every cluster at a glance. The active cluster stays connected.")
            .on_click(registry::on_click(OpenHome))
    }

    /// The sidebar's Home entry, at its top.
    pub(super) fn render_home_entry(&self, theme: &Theme, cx: &App) -> impl IntoElement {
        div()
            .id("home-entry")
            .key_context(registry::SIDEBAR_BUTTON)
            .flex_none()
            .w_full()
            .px_2()
            .pb_1()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(self.open_home_button(cx))
            .when_some(
                cx.try_global::<crate::ui::alert_center::Alerts>(),
                |entry, alerts| {
                    let count = alerts.0.read(cx).view_count();
                    entry.child(
                        Button::new("open-alerts")
                            .xsmall()
                            .ghost()
                            .w_full()
                            .label(if count == 0 {
                                "Alerts".to_owned()
                            } else {
                                format!("Alerts ({count})")
                            })
                            .selected(self.home.alerts.is_some())
                            .on_click(registry::on_click(crate::ui::alert_center::ShowAlerts)),
                    )
                },
            )
            .test_support()
    }

    #[cfg(any(test, feature = "automation"))]
    pub(super) fn home_state(&self, cx: &App) -> super::super::view_state::Main {
        use super::super::view_state::{
            HomeCardState, HomeRowState, HomeSetState, HomeSignInsState, Main, level_name,
        };
        if let Some(dashboard) = &self.home.dashboard {
            return Main::SetDashboard {
                dashboard: dashboard.view.read(cx).view_state(),
            };
        }
        if self.home.alerts.is_some() {
            return Main::Alerts;
        }
        let view = self.home_view(cx);
        let (_, healthy) = home_table::partition_healthy(&view.watched);
        let folded_healthy = if home_table::should_fold_healthy(&view.filter, view.healthy_expanded)
        {
            healthy.len()
        } else {
            0
        };
        Main::Home {
            sets: view
                .sets
                .iter()
                .map(|set| HomeSetState {
                    name: set.name.clone(),
                    line: set.line.clone(),
                })
                .collect(),
            coverage: view.coverage.line(),
            paused: view.paused,
            worst_first: view.worst_first,
            compact: view.layout == HomeLayout::Compact,
            healthy_expanded: view.healthy_expanded,
            folded_healthy,
            problems: view.problems.view_state(),
            sign_ins: Box::new(HomeSignInsState {
                groups: view
                    .sign_ins
                    .groups
                    .iter()
                    .map(|group| (group.label(), group.text()))
                    .collect(),
                queue: view
                    .sign_ins
                    .queue
                    .as_ref()
                    .map(|queue| queue.now.iter().chain(&queue.lines).cloned().collect()),
                asks: view
                    .sign_ins
                    .queue
                    .as_ref()
                    .and_then(|queue| Some(queue.asks.as_ref()?.0.clone())),
            }),
            watched: view
                .watched
                .iter()
                .map(|watched| HomeCardState {
                    cluster: watched.cluster.clone(),
                    status: watched.missing.map_or_else(
                        || {
                            super::super::clusters::state_words(
                                &watched.coverage,
                                watched.kept,
                                None,
                                watched.read_phase().word().or(watched.moved),
                            )
                        },
                        str::to_owned,
                    ),
                    sign_in_wait: watched.waiting_for.clone(),
                    note: watched.unreachable.clone(),
                    dot: if let Some(word) = watched.read_phase().word() {
                        word
                    } else if !watched.coverage.watching() {
                        "warning"
                    } else {
                        "watching"
                    },
                    cpu_level: watched
                        .card
                        .and_then(|c| c.card.cpu.as_ref())
                        .map(|tile| level_name(tile.level)),
                    memory_level: watched
                        .card
                        .and_then(|c| c.card.memory.as_ref())
                        .map(|tile| level_name(tile.level)),
                    card: watched.card.map(|card| card.card.description()),
                    updated: watched.card.and_then(HomeCard::updated),
                    stale: watched.card.is_some_and(HomeCard::stale),
                    version: watched.card.and_then(|card| card.card.version.clone()),
                    // A click waiting for the sign-in slot shows its Cancel instead.
                    sign_in: watched.waiting_for.is_none()
                        && matches!(watched.sign_in, Some(Ok(_))),
                    sign_in_disabled: watched
                        .sign_in
                        .as_ref()
                        .filter(|_| watched.waiting_for.is_none())
                        .and_then(|s| s.as_ref().err().copied()),
                    attention: watched.needs_attention().is_some(),
                })
                .collect(),
            unwatched: view
                .unwatched
                .iter()
                .map(|row| HomeRowState {
                    cluster: row.cluster.clone(),
                    label: row.label.clone(),
                    keep_watching: row.keep.enabled,
                })
                .collect(),
        }
    }
}
