//! The workspace's side of the fleet home screen ([`home`]): when it shows, what it is read
//! from, and the sidebar's Home entry.
//!
//! The home screen shows in place of an empty main area (on launch), or over the active
//! cluster's view from the Home entry, which keeps that cluster connected. Selecting any cluster
//! (its card, Open, the sidebar) leaves it, back to that cluster's view. Its cards are read only
//! from feeds the core already runs for the clusters kept watching: nothing here connects.

// module-tests: workspace_home_tests.rs

use std::rc::Rc;
use std::sync::Arc;

use flint_core::SlotBinding;
use flint_core::handle::ReadPin;
use flint_core::keep_watching::KeepWatching;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Selectable as _, Sizable as _, Theme};
use gpui_kit::*;
use jiff::Timestamp;

use super::super::clusters::PickedCluster;
use super::super::dashboard::cluster_card::{
    CardActions, CardTarget, ClusterRead, unreadable_state,
};
use super::super::dashboard::cross_cluster::CrossClusterProblems;
use super::super::dashboard::set::AGE_OUT_INTERVAL;
use super::super::dashboard::{FeedId, HELM_RELEASES_KIND};
use super::super::focus::RevealBlocks;
use super::super::home::{
    self, HomeCard, HomePlan, HomeRead, HomeRow, HomeView, OnSignIn, WatchedCard,
};
use super::super::home_sets;
use super::super::keep_watching;
use super::super::registry::{
    self, ActionError, OpenCrossClusterProblem, OpenHome, OpenObject, SelectCluster,
};
use super::Workspace;
use super::forwards::{Confirmed, ForwardMove, SWITCH_QUESTION};

#[cfg(test)]
#[path = "workspace_home_problems_tests.rs"]
mod problems_tests;

/// How long a click waits for a discovery that vouches for its kind, after one that could not.
pub(super) const PARTIAL_DISCOVERY_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// What the main area shows, as far as the home screen gives way to a change of it: another
/// cluster or a set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct MainKey {
    cluster: Option<flint_core::ClusterId>,
    /// The running set's list.
    set: Option<EntityId>,
}

/// The home screen's state in the workspace.
#[derive(Default)]
pub(in crate::ui) struct HomePage {
    /// Opened from the Home entry, over what the main area showed.
    pub open: bool,
    /// What the main area showed when it opened: another cluster or set opened meanwhile
    /// leaves it.
    opened_over: Option<MainKey>,
    /// When each watched cluster's feed was last seen reading it, for the age of values the feed
    /// no longer refreshes.
    last_read: std::collections::HashMap<String, Timestamp>,
    /// The cards last read, in sidebar order.
    cards: Vec<HomeCard>,
    problems: CrossClusterProblems,
    /// The watched clusters and states those cards were read for.
    built_for: Vec<(String, KeepWatching)>,
    /// No feed changed since the cards were read.
    current: bool,
    reading: bool,
    /// A feed changed while the cards were being read.
    dirty: bool,
    /// The cards follow the sidebar's order, and not worst first.
    sidebar_order: bool,
    /// The problem list shows every row, and not only its top ones.
    problems_expanded: bool,
    /// Why the last card's Sign in was refused, until the next one.
    pub(in crate::ui) sign_in_error: Option<String>,
    _read: Option<Task<()>>,
    _watch: Vec<Task<()>>,
    /// The problem a click is waiting to open, until its cluster is active and discovered.
    pub(super) opening_problem: Option<PendingProblem>,
    /// Moves on with every navigation by the person (a pick, Disconnect, Home, a set, the list,
    /// another problem click). A waiting click and an answer to it count only in the epoch they
    /// were made in.
    pub(in crate::ui) epoch: u64,
    /// The home screen's scroll, to bring a row the keyboard reaches into view.
    pub(in crate::ui) scroll: ScrollHandle,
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
    /// Pinned activations asked for and not answered yet. The core reads them apart from the
    /// commands, so while any is out, a later selection may be undone by its arrival.
    pub(in crate::ui) activations_out: usize,
    /// The cluster picked in the sidebar while an activation was out: asked for again once the
    /// last answer is in, so the later choice wins.
    pub(in crate::ui) reselect: Option<Reselect>,
    /// Home was opened while an activation was out: the cluster it moves to is no one's
    /// navigation, so Home stays, until the next navigation.
    pub(in crate::ui) adopt: bool,
    _activate_problem: Vec<Task<()>>,
    /// Ends the wait for a fuller discovery.
    _partial_wait: Option<Task<()>>,
    /// The cards were given by a test, and are not read again.
    #[cfg(test)]
    frozen: bool,
}

/// A cluster the person picked, asked for again (pinned to what they picked) once the
/// activations out are answered.
#[derive(Debug, Clone)]
pub(in crate::ui) struct Reselect {
    pub(in crate::ui) cluster: String,
    pub(in crate::ui) pin: ReadPin,
    pub(in crate::ui) generation: u64,
}

/// A problem click waiting for its cluster.
#[derive(Debug, Clone)]
pub(in crate::ui) struct PendingProblem {
    pub(in crate::ui) object: OpenObject,
    pub(in crate::ui) slot: SlotBinding,
    pub(in crate::ui) epoch: u64,
    /// The running set at the click. A different one opened since is not this click's.
    pub(in crate::ui) set: Option<EntityId>,
    /// The discovery that could not vouch for every API group and left the object unopened: the
    /// click waits for the next one, and is refused if that fails as well.
    pub(in crate::ui) partial: Option<Arc<flint_core::ClusterDiscovery>>,
}

impl HomePage {
    /// The person navigated: a waiting click and any pick to ask again are over.
    fn navigated(&mut self) {
        self.epoch += 1;
        self.opening_problem = None;
        self.reselect = None;
        self.adopt = false;
        self._partial_wait = None;
    }

    /// `cluster` is about to be the selection by the person's last navigation: if activations
    /// are still out, it is asked for again after them, so it wins.
    pub(in crate::ui) fn activating(&mut self, picked: &PickedCluster) {
        self.reselect = (self.activations_out > 0).then(|| Reselect {
            cluster: picked.name.clone(),
            pin: picked.pin.clone(),
            generation: picked.generation,
        });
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
        self.home._watch = vec![on_update, age_out];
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

    /// Shows the home screen over the main area. The active cluster stays connected.
    pub(super) fn open_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigated(cx);
        // Home is a view of the main area: a maximized dock gives it back.
        self.dock_maximized = false;
        // An activation still out moves the cluster later: not a reason to leave Home.
        self.home.adopt = self.home.activations_out > 0;
        self.home.open = true;
        self.home.opened_over = Some(self.main_key());
        // Out of a list or detail now hidden, onto the home screen, so keys reach the workspace
        // and Up and Down move between the cards' links.
        window.focus(&self.home_focus, cx);
        self.refresh_home(cx);
        cx.notify();
    }

    /// Puts the cards worst first, or back in the sidebar's order.
    pub(super) fn toggle_home_order(&mut self, cx: &mut Context<Self>) {
        self.home.sidebar_order = !self.home.sidebar_order;
        cx.notify();
    }

    /// Shows every row of the problem list, or only its top ones.
    pub(super) fn toggle_home_problems(&mut self, cx: &mut Context<Self>) {
        self.home.problems_expanded = !self.home.problems_expanded;
        self.home.problems =
            std::mem::take(&mut self.home.problems).expandable(self.home.problems_expanded);
        cx.notify();
    }

    /// Leaves the home screen for the view under it.
    pub(super) fn leave_home(&mut self) {
        // Every way to the main area (a kind, an object, an overview) leaves home first, and
        // asks to see it: a maximized dock gives it back.
        self.dock_maximized = false;
        self.home.open = false;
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
    }

    /// Whether the main area shows the home screen: opened from the Home entry, or in place of
    /// an empty main area.
    pub(in crate::ui) fn home_shown(&self, cx: &App) -> bool {
        let model = self.model.read(cx);
        // With no context at all, the main area keeps saying where Flint looked.
        if !model.loaded || model.clusters.is_empty() {
            return false;
        }
        self.home.open
            || (model.loaded
                && !model.clusters.is_empty()
                && model.active_cluster().is_none()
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
            (name, status)
        }))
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
                let may_need_browser = model
                    .keep_watching(cluster)
                    .is_some_and(|view| view.may_need_browser);
                let blocked = home::blocked_reason(*status, may_need_browser);
                let server = summary.info.server.clone();
                Some(HomeRead {
                    last_read: self.home.last_read.get(cluster.as_str()).copied(),
                    read: ClusterRead {
                        cluster: cluster.clone(),
                        shown: names.exact(cluster),
                        tag: model.cluster_tag(summary),
                        telemetry: blocked
                            .is_none()
                            .then(|| model.core().telemetry(cluster))
                            .flatten()
                            .filter(|telemetry| telemetry.generation == summary.generation),
                        blocked,
                        thresholds: model.settings.thresholds_for(cluster, server.as_deref()),
                        server: server.unwrap_or_default(),
                    },
                    status: *status,
                    latest_alert: alerts.and_then(|alerts| alerts.latest_alert(summary)),
                })
            })
            .collect()
    }

    /// Reads the cards again off the UI thread, one read at a time, while the home screen shows.
    pub(super) fn refresh_home(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        if self.home.frozen {
            return;
        }
        if !self.home_shown(cx) {
            self.home.current = false;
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
        self.home.reading = true;
        self.home.dirty = false;
        self.home.current = true;
        self.home.built_for = watched;
        let expanded = self.home.problems_expanded;
        let job = cx.background_spawn(async move {
            let now = Timestamp::now();
            let cards = home::build(reads, now);
            let problems = CrossClusterProblems::build(
                cards.iter().map(|card| (card.cluster(), Some(&card.card))),
                now,
            )
            .expandable(expanded);
            (cards, problems)
        });
        self.home._read =
            Some(cx.spawn(async move |this, cx| {
                let (cards, problems) = job.await;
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

    fn home_view(&self, cx: &App) -> HomeView<'_> {
        let plan = self.home_plan(cx);
        let model = self.model.read(cx);
        let names = model.names();
        let settings_ok = model.settings_error.is_none();
        let active = model.active_cluster().map(|c| c.info.name.as_str());
        let in_set = |cluster: &str| self.sets.has_member(Some(cluster));
        let mut watched: Vec<_> = plan
            .watched
            .into_iter()
            .map(|(cluster, status)| {
                let summary = self.cluster_summary(&cluster, cx);
                let server = summary.and_then(|summary| summary.info.server.as_deref());
                let now = summary.and_then(|summary| summary.info.grant_server());
                let view = model.keep_watching(&cluster);
                // The route kept watching for: the session's choice's, else the saved entry's.
                let route = home::CardRoute {
                    now: now.as_deref(),
                    kept: view.and_then(|view| view.route.as_deref()),
                };
                let sign_in = home::card_sign_in(
                    &cluster,
                    view,
                    server,
                    route,
                    active == Some(cluster.as_str()) || in_set(&cluster),
                );
                // A connected cluster's refresh waiting is no click to withdraw.
                let connected = self
                    .cluster_summary(&cluster, cx)
                    .is_some_and(|c| matches!(c.state, flint_core::ConnectionState::Connected(_)));
                let waiting_for = model.sign_in_waits_for(&cluster);
                WatchedCard {
                    card: self.home_card(&cluster, status, cx),
                    shown: names.exact(&cluster),
                    cancel: waiting_for.is_some() && !connected,
                    waiting_for,
                    cluster,
                    status,
                    session: view.and_then(|view| view.session),
                    session_tip: view.and_then(keep_watching::session_tip),
                    sign_in,
                }
            })
            .collect();
        if !self.home.sidebar_order {
            home::order_worst_first(&mut watched);
        }
        let problems = if watched.len() == self.home.cards.len()
            && watched.iter().all(|watched| watched.card.is_some())
        {
            self.home.problems.clone()
        } else {
            // A card disappeared or a newly watched cluster has not been read yet.
            CrossClusterProblems::build(
                watched.iter().map(|watched| {
                    (
                        watched.cluster.as_str(),
                        watched.card.map(|home| &home.card),
                    )
                }),
                Timestamp::now(),
            )
            .expandable(self.home.problems_expanded)
        };
        let fleet = super::super::fleet_view::home::offers(self, problems.workload_groups(), cx);
        let sets = home_sets::rank(self.sets.saved(), |cluster| {
            watched
                .iter()
                .find(|watched| watched.cluster == cluster)
                .and_then(|watched| watched.card.map(|home| &home.card))
        });
        HomeView {
            worst_first: !self.home.sidebar_order,
            watched,
            sets,
            fleet,
            problems,
            error: self.home.sign_in_error.clone(),
            unwatched: plan
                .unwatched
                .into_iter()
                .map(|cluster| {
                    let view = model.keep_watching(&cluster);
                    let (state, state_tip) = home::row_state(view);
                    HomeRow {
                        label: names.of(&cluster),
                        tag: self
                            .cluster_summary(&cluster, cx)
                            .and_then(|c| model.cluster_tag(c)),
                        keep: home::keep_button(view, settings_ok),
                        state,
                        state_tip,
                        cluster,
                    }
                })
                .collect(),
        }
    }

    /// The problem list Home shows now.
    pub(in crate::ui) fn home_problems(&self, cx: &App) -> CrossClusterProblems {
        self.home_view(cx).problems
    }

    /// A row can only open while the dashboard still shows data from its cluster and server.
    pub(super) fn check_cross_cluster_problem(
        &self,
        action: &OpenCrossClusterProblem,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding), ActionError> {
        let refused = || {
            ActionError::rejected::<OpenCrossClusterProblem>(
                "this problem is no longer on the dashboard",
            )
        };
        let cluster = action.object.cluster.as_deref().ok_or_else(refused)?;
        let summary = self.cluster_summary(cluster, cx).ok_or_else(refused)?;
        if summary.paused
            || summary.info.server.is_none()
            || summary.info.server != action.object.server
        {
            return Err(refused());
        }
        let shown = if self.home_shown(cx) {
            self.home_view(cx).problems.contains(action)
        } else if let Some(view) = self.set_dashboard() {
            self.card_is_current(&view, cluster, cx)
                && view.read(cx).model.problems.contains(action)
        } else {
            false
        };
        if !shown {
            return Err(refused());
        }
        Ok((summary.read_pin(), summary.slot_binding()))
    }

    pub(super) fn open_cross_cluster_problem(
        &mut self,
        action: &OpenCrossClusterProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(action, &Confirmed::none(), window, cx);
    }

    /// [`Self::open_cross_cluster_problem`], again after `confirmed` was: the row must still be
    /// on the dashboard shown, for its cluster and server, and only a forward the question did
    /// not name asks again.
    fn open_problem_confirmed(
        &mut self,
        action: &OpenCrossClusterProblem,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_confirmed(confirmed, |ws| {
            ws.open_problem_checked(action, confirmed, window, cx)
        });
    }

    fn open_problem_checked(
        &mut self,
        action: &OpenCrossClusterProblem,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok((pin, slot)) = self.check_cross_cluster_problem(action, cx) else {
            return;
        };
        let again = action.clone();
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.open_cross_cluster_problem(&again, window, cx);
        }) {
            return;
        }
        let again = action.clone();
        if self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
            ws.open_cross_cluster_problem(&again, window, cx);
        }) {
            return;
        }
        let mv = self.problem_move(&action.object);
        let again = action.clone();
        if self.asks_before_ending_forwards(
            &mv,
            &SWITCH_QUESTION,
            confirmed,
            window,
            cx,
            move |ws, confirmed, window, cx| {
                ws.open_problem_confirmed(&again, confirmed, window, cx);
            },
        ) {
            return;
        }
        self.expect_forward_ends(&mv, cx);
        self.begin_problem(action.object.clone(), slot, pin, window, cx);
    }

    /// Opening a problem on `object`'s cluster: [`Self::begin_problem`] selects it and leaves an
    /// open set.
    pub(super) fn problem_move(&self, object: &OpenObject) -> ForwardMove {
        let cluster = object.cluster.as_deref().unwrap_or_default();
        self.switch_move(cluster, self.sets.is_open())
    }

    /// The click on a problem, once the dashboard it is on and anything open have agreed.
    pub(super) fn begin_problem(
        &mut self,
        object: OpenObject,
        slot: SlotBinding,
        pin: ReadPin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = object
            .cluster
            .clone()
            .expect("a problem row names its cluster");
        self.navigated(cx);
        let epoch = self.home.epoch;
        self.home.opening_problem = Some(PendingProblem {
            object,
            slot,
            epoch,
            set: self.sets.running.as_ref().map(|r| r.list.entity_id()),
            partial: None,
        });
        // Opened at once only with no activation out: a later answer to an earlier one would
        // move the cluster away from the object just opened. With one out, this click's own
        // activation is asked for behind it, and the object opens when that is answered.
        if self.home.activations_out == 0 && self.finish_cross_cluster_problem(false, window, cx) {
            return;
        }
        self.activate_for_problem(&cluster, pin, slot.generation, epoch, window, cx);
    }

    /// Asks the core to activate the click's cluster, if it is still the slot and identity the
    /// row was drawn for. The answer comes apart from the commands after it, so a pick made
    /// since is asked again once the answer is in.
    pub(super) fn activate_for_problem(
        &mut self,
        cluster: &str,
        pin: ReadPin,
        generation: u64,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(picked) = self.picked(cluster, cx) {
            self.model
                .update(cx, |model, _| model.picked = Some(picked));
        }
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(cluster, pin, generation)
        });
        if self.home.activations_out == 0 {
            self.home._activate_problem.clear();
        }
        self.home.activations_out += 1;
        let refused_cluster = cluster.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.home.activations_out -= 1;
                if let Err(error) = answer
                    && ws
                        .home
                        .opening_problem
                        .as_ref()
                        .is_some_and(|pending| pending.epoch == epoch)
                {
                    ws.home.opening_problem = None;
                    tracing::warn!(?error, "problem's cluster could not be selected");
                    // It ends no forward after all.
                    let doing = ws.switch_move(&refused_cluster, false).doing;
                    ws.withdraw_forward_ends(&doing, cx);
                    ws.refuse(
                        "The problem's cluster could not be selected.".to_owned(),
                        cx,
                    );
                }
                if ws.home.activations_out == 0 {
                    if let Some(again) = ws.home.reselect.take() {
                        ws.reselect(again, cx);
                    } else {
                        // The cluster may already be the active one, with nothing else to say
                        // it changed.
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        });
        self.home._activate_problem.push(task);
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

    /// Whether a problem click is waiting for its cluster.
    #[cfg(test)]
    pub(in crate::ui) fn problem_waiting_for_test(&self) -> bool {
        self.home.opening_problem.is_some()
    }

    /// A click on a problem of `cluster`'s pod `demo/web`, as a row of the dashboard would make it.
    #[cfg(test)]
    pub(in crate::ui) fn begin_problem_for_test(
        &mut self,
        cluster: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = self
            .cluster_summary(cluster, cx)
            .expect("cluster is listed");
        let (pin, slot, server) = (
            summary.read_pin(),
            summary.slot_binding(),
            summary.info.server.clone(),
        );
        let object = OpenObject {
            kind: "pods".into(),
            namespace: Some("demo".into()),
            name: "web".into(),
            cluster: Some(cluster.to_owned()),
            server,
        };
        self.begin_problem(object, slot, pin, window, cx);
    }

    /// Asks again for the cluster the person picked while activations were out. Pinned to what
    /// they picked: if that changed since, or was disconnected, nothing moves.
    fn reselect(&mut self, again: Reselect, cx: &mut Context<Self>) {
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(&again.cluster, again.pin, again.generation)
        });
        cx.spawn(async move |_, _| {
            if let Err(error) = answer.await {
                tracing::warn!(?error, "the picked cluster was not selected again");
            }
        })
        .detach();
    }

    /// Wait for the pinned activation and discovery, then use the single-cluster row handler.
    pub(super) fn finish_cross_cluster_problem(
        &mut self,
        moved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(PendingProblem {
            object, slot, set, ..
        }) = self.home.opening_problem.as_ref()
        else {
            return false;
        };
        let cluster = object
            .cluster
            .as_deref()
            .expect("a problem row names its cluster");
        let current = self.cluster_summary(cluster, cx).is_some_and(|summary| {
            !summary.paused
                && summary.slot_binding() == *slot
                && summary.info.server == object.server
        });
        let active = self.cluster.as_deref() == Some(cluster);
        // Another set opened since the click is not the click's to close.
        let other_set = self
            .sets
            .running
            .as_ref()
            .is_some_and(|running| Some(running.list.entity_id()) != *set);
        // The cluster moves to one that is not the click's while its own activation, or an
        // earlier click's, is still out.
        let moved_away = moved && !active && self.home.activations_out == 0;
        if !current || other_set || moved_away {
            self.home.opening_problem = None;
            return false;
        }
        // An activation still out moves the cluster when it is answered: wait for the last.
        if self.home.activations_out > 0 {
            return false;
        }
        if !active
            || self
                .model
                .read(cx)
                .discovered(cluster)
                .is_none_or(|found| found.discovery.is_none())
        {
            return false;
        }
        // A discovery that could not vouch for every API group proves nothing about a kind it
        // lacks: the click waits for the next one, and is refused if that lacks it too.
        // A Helm release is no discovered kind: its tab opens whatever discovery holds.
        if object.kind != HELM_RELEASES_KIND
            && self.nav_entry(&object.kind, cx).is_none()
            && let Some(found) = self
                .model
                .read(cx)
                .discovered(cluster)
                .and_then(|found| found.discovery.clone())
            && !found.incomplete_groups.is_empty()
            && let Some(pending) = self.home.opening_problem.as_mut()
            && pending
                .partial
                .as_ref()
                .is_none_or(|seen| Arc::ptr_eq(seen, &found))
        {
            let epoch = pending.epoch;
            let first = pending.partial.is_none();
            pending.partial = Some(found);
            if first {
                self.give_up_on_partial_discovery(epoch, window, cx);
            }
            return false;
        }
        let object = self
            .home
            .opening_problem
            .take()
            .expect("checked above")
            .object;
        if let Err(error) = self.check_open_object(&object, cx) {
            self.refuse(error.for_person(), cx);
            return true;
        }
        self.sidebar_cursor = object.cluster.clone();
        self.leave_home();
        self.list_in_front = false;
        if self.sets.is_open() {
            self.close_list(cx);
        }
        self.open_object(&object, window, cx);
        cx.notify();
        true
    }

    /// Bounds the wait for a fuller discovery: the click is refused when none came in time,
    /// instead of waiting silently for good. Moves on with the next navigation or click.
    fn give_up_on_partial_discovery(
        &mut self,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home._partial_wait = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PARTIAL_DISCOVERY_WAIT).await;
            let _ = this.update_in(cx, |ws, window, cx| {
                let waiting = ws
                    .home
                    .opening_problem
                    .as_ref()
                    .is_some_and(|pending| pending.epoch == epoch && pending.partial.is_some());
                if !waiting {
                    return;
                }
                let pending = ws.home.opening_problem.take().expect("checked above");
                match ws.check_open_object(&pending.object, cx) {
                    Err(error) => ws.refuse(error.for_person(), cx),
                    // The kind arrived without a change that said so: open it now.
                    Ok(()) => {
                        ws.home.opening_problem = Some(PendingProblem {
                            partial: None,
                            ..pending
                        });
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        }));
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
        let asked = self.model.read(cx).core().sign_in_watched(
            &target.cluster,
            &target.server,
            target.definition,
            target.shown,
            std::time::Instant::now(),
        );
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

    /// The home screen, when the main area shows it.
    pub(super) fn render_home(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.home_shown(cx) {
            return None;
        }
        // A card's name selects its cluster, as a click on it in the sidebar does. Its counts
        // open nothing: their lists belong to the cluster's own overview.
        let actions: CardActions = Rc::new(|cluster, target| match target {
            CardTarget::Cluster => Some(Box::new(SelectCluster {
                cluster: cluster.to_owned(),
            })),
            CardTarget::Problem { .. } => None,
        });
        let workspace = cx.entity().downgrade();
        let on_sign_in: OnSignIn = Rc::new(move |target, cx| {
            let _ = workspace.update(cx, |ws, cx| ws.sign_in_home_card(target, cx));
        });
        Some(home::render(
            &self.home_view(cx),
            &actions,
            &on_sign_in,
            &self.focus,
            home::HomeScroll {
                scope: &self.home_focus,
                scroll: &self.home.scroll,
                blocks: &self.home.blocks,
                focused: self.home.focused,
            },
            super::super::alert_center::render_button(cx).map(IntoElement::into_any_element),
            cx,
        ))
    }

    /// The sidebar's Home entry, at its top.
    pub(super) fn render_home_entry(&self, theme: &Theme, cx: &App) -> impl IntoElement {
        div()
            .id("home-entry")
            .flex_none()
            .w_full()
            .px_2()
            .pb_1()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(
                Button::new("open-home")
                    .xsmall()
                    .ghost()
                    .w_full()
                    .label("Home")
                    .selected(self.home_shown(cx))
                    .tooltip("Every cluster at a glance. The active cluster stays connected.")
                    .on_click(registry::on_click(OpenHome)),
            )
            .test_support()
    }

    #[cfg(any(test, feature = "automation"))]
    pub(super) fn home_state(&self, cx: &App) -> super::super::view_state::Main {
        use super::super::view_state::{
            HomeCardState, HomeRowState, HomeSetState, Main, level_name,
        };
        let view = self.home_view(cx);
        Main::Home {
            sets: view
                .sets
                .iter()
                .map(|set| HomeSetState {
                    name: set.name.clone(),
                    line: set.line.clone(),
                })
                .collect(),
            coverage: home::Coverage::of(&view.watched).line(),
            worst_first: view.worst_first,
            problems: view.problems.view_state(),
            watched: view
                .watched
                .iter()
                .map(|watched| HomeCardState {
                    cluster: watched.cluster.clone(),
                    status: home::status_word(watched.status),
                    sign_in_wait: watched.waiting_for.clone(),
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
                    version: watched.card.and_then(|card| card.version.clone()),
                    // A click waiting for the sign-in slot shows its Cancel instead.
                    sign_in: watched.waiting_for.is_none()
                        && matches!(watched.sign_in, Some(Ok(_))),
                    sign_in_disabled: watched
                        .sign_in
                        .as_ref()
                        .filter(|_| watched.waiting_for.is_none())
                        .and_then(|s| s.as_ref().err().copied()),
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
