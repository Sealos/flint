//! Hosts the running set's dashboard: feeds it from telemetry the core already holds, and answers
//! its links.
//!
//! A link opens only while the member is admitted, can be read, and still runs the feed the card
//! was drawn from. Anything else opens nothing and redraws the dashboard.

// module-tests: set_dashboard_tests.rs

use std::sync::Arc;

use flint_core::combined::CombinedObjects;
use flint_core::dashboard::ProblemCategory;
use flint_core::handle::ReadPin;
use flint_core::telemetry::{Availability, SideNeed};
use flint_core::{KindId, SlotBinding};
use gpui_kit::*;
use jiff::Timestamp;

use super::super::super::dashboard::set::{
    self, AGE_OUT_INTERVAL, CardState, MemberRead, OpenSetMember, OpenSetProblem, SetCard,
    SetDashboardModel, SetDashboardView, category_named, kind_entry,
};
use super::super::super::dashboard::{FeedId, ProblemList, ProblemLists, held};
use super::super::super::focus::release_unfocused_input;
use super::super::super::registry::{
    ActionError, Bind, CompareSetHelmVersions, NextSetHelmPage, OpenClusterSetDashboard,
    OpenSetHelmRelease, PreviousSetHelmPage, RefreshSetHelm, ScrollSetHelmLeft, ScrollSetHelmRight,
    ShowClusterSetList, ShowHelmReleases, ToggleSetHelmDifferences,
};
use super::super::super::set_members::{MemberCause, failure_text};
use super::Workspace;

/// The list of `category` to open: the one of `kind`, or the only one.
fn pick_list<'a>(
    lists: &'a ProblemLists,
    category: ProblemCategory,
    kind: Option<&str>,
) -> Option<&'a ProblemList> {
    let lists = lists.get(&category)?;
    match kind {
        // A member counting nothing holds an empty placeholder of some other kind.
        Some(kind) => lists.iter().find(|list| list.kind == kind).or_else(|| {
            lists
                .iter()
                .all(|list| list.filter.objects.len() == 0)
                .then(|| lists.first())
                .flatten()
        }),
        None if category == ProblemCategory::ExternalSecrets => lists
            .iter()
            .find(|list| list.filter.objects.len() > 0)
            .or_else(|| lists.first()),
        None => match lists.as_slice() {
            [list] => Some(list),
            _ => None,
        },
    }
}

/// Whether a link was drawn before the feeds on the dashboard last changed.
fn drawn_earlier(view: &Entity<SetDashboardView>, drawn: Option<u64>, cx: &App) -> bool {
    drawn.is_some_and(|drawn| drawn != view.read(cx).drawn_feeds)
}

/// Whether `card`'s feed still splits its short workloads into the kinds the card shows.
fn shows_drawn_kinds(lists: &ProblemLists, category: ProblemCategory, card: &SetCard) -> bool {
    category != ProblemCategory::ShortWorkloads
        || lists.get(&category).is_some_and(|lists| {
            lists
                .iter()
                .map(|list| list.kind)
                .eq(card.short_kinds.iter().copied())
        })
}

impl Workspace {
    pub(super) fn bind_set_dashboard_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<OpenClusterSetDashboard>(Self::open_set_dashboard)
            .bind::<ShowClusterSetList>(Self::show_set_list)
            .bind::<OpenSetMember>(Self::open_set_member)
            .bind::<OpenSetProblem>(Self::open_set_problem)
            .bind::<RefreshSetHelm>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, SetDashboardView::refresh_helm);
                }
            })
            .bind::<OpenSetHelmRelease>(Self::open_set_helm_release)
            .bind::<ToggleSetHelmDifferences>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, SetDashboardView::toggle_helm_differences);
                }
            })
            .bind::<ScrollSetHelmLeft>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, |view, cx| view.scroll_helm(false, cx));
                }
            })
            .bind::<ScrollSetHelmRight>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, |view, cx| view.scroll_helm(true, cx));
                }
            })
            .bind::<CompareSetHelmVersions>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, SetDashboardView::compare_helm_versions);
                }
            })
            .bind::<PreviousSetHelmPage>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, SetDashboardView::previous_helm_page);
                }
            })
            .bind::<NextSetHelmPage>(|ws, _, _, cx| {
                if let Some(view) = ws.set_dashboard() {
                    view.update(cx, SetDashboardView::next_helm_page);
                }
            })
    }

    /// The navigation's Overview: of the set while one is open, else of the active cluster.
    pub(in super::super) fn open_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sets.is_open() {
            self.leave_home();
            self.open_set_dashboard(&OpenClusterSetDashboard, window, cx);
        } else if self.cluster.is_some() {
            self.leave_home();
            self.navigated(cx);
            self.open_dashboard(window, cx);
        }
    }

    pub(in crate::ui) fn set_dashboard(&self) -> Option<Entity<SetDashboardView>> {
        if let Some(home) = &self.home.dashboard {
            return Some(home.view.clone());
        }
        self.sets.running.as_ref()?.dashboard.clone()
    }

    fn open_set_dashboard(
        &mut self,
        _: &OpenClusterSetDashboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(set) = self.large_home_set(cx) {
            self.show_home_dashboard(set.clone(), window, cx);
            return;
        }
        if !self.sets.is_open() {
            return;
        }
        // Back to a dashboard kept open under Home counts as a navigation too.
        self.navigated(cx);
        if let Some(view) = self.set_dashboard() {
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        self.close_set_detail(cx);
        // The two screens of a set never stand together.
        if let Some(run) = &mut self.sets.running
            && run.external_secrets.take().is_some()
        {
            self.nav
                .update(cx, |nav, cx| nav.set_external_secrets_open(false, cx));
        }
        // A set's members stay the same for as long as it is open.
        let members = (self.sets.running.iter())
            .flat_map(|run| run.members.iter().map(|member| member.context()));
        let mut updates = self.model.read(cx).core().telemetry_updates_of(members);
        let workspace = cx.weak_entity();
        let view = cx.new(|cx| {
            let mut view = SetDashboardView::new(cx);
            let on_update = workspace.clone();
            view._updates = cx.spawn(async move |_, cx| {
                while updates.changed().await {
                    if on_update
                        .update(cx, |ws, cx| ws.refresh_set_dashboard(cx))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            view._age_out = cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor().timer(AGE_OUT_INTERVAL).await;
                    if workspace
                        .update(cx, |ws, cx| ws.refresh_set_dashboard(cx))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            view
        });
        let focus = view.read(cx).focus_handle(cx);
        if let Some(run) = &mut self.sets.running {
            // What it last showed is drawn at once; the build below replaces it, off the UI
            // thread, and a card whose feed changed since is taken down first (#1261).
            if let Some(last) = run.last_dashboard.clone() {
                view.update(cx, |view, cx| view.set_model(last, cx));
            }
            run.dashboard = Some(view);
        }
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        self.nav.update(cx, |nav, cx| nav.set_overview(true, cx));
        self.hold_set_usage(cx);
        self.refresh_set_kinds(cx);
        self.refresh_set_dashboard(cx);
        cx.notify();
    }

    fn show_set_list(
        &mut self,
        _: &ShowClusterSetList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_set_dashboard(window, cx);
    }

    /// Back to the combined list, which was kept behind the dashboard.
    pub(super) fn close_set_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        // Either screen kept over the list: both are taken.
        let (dashboard, external_secrets) = (run.dashboard.take(), run.external_secrets.take());
        if dashboard.is_none() && external_secrets.is_none() {
            return;
        }
        let (kind, focus) = (run.kind.clone(), run.list.read(cx).focus_handle().clone());
        self.hold_set_usage(cx);
        self.navigated(cx);
        self.nav
            .update(cx, |nav, cx| nav.set_selected(Some(kind), cx));
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        cx.notify();
    }

    fn dashboard_member(&self, cluster: &str) -> Option<&flint_core::handle::AdmittedMember> {
        match &self.home.dashboard {
            Some(home) => home
                .pins
                .members
                .iter()
                .find(|member| member.context() == cluster),
            None => self.sets.member(cluster),
        }
    }

    fn dashboard_refusal(&self, cluster: &str, cx: &App) -> Option<String> {
        if self.home.dashboard.is_some() {
            // A background watch can supply a card without an interactive connection.
            let member = self.dashboard_member(cluster)?;
            let summary = self.cluster_summary(cluster, cx);
            let shown = self.cluster_names(cx).exact(cluster);
            return super::member_refusal(member.pin(), summary, None, &shown).or_else(|| {
                summary.and_then(|c| {
                    if !member.same_endpoint(c) {
                        Some(format!("{shown} changed. Open the dashboard again."))
                    } else if self.model.read(cx).sessions_paused(c) {
                        Some(super::paused_text(&shown))
                    } else {
                        None
                    }
                })
            });
        }
        self.set_row_refusal(cluster, cx)
    }

    fn dashboard_block(&self, cluster: &str, cx: &App) -> Option<CardState> {
        let why = self.dashboard_refusal(cluster, cx)?;
        let model = self.model.read(cx);
        let paused = self
            .cluster_summary(cluster, cx)
            .is_some_and(|c| model.sessions_paused(c))
            || (self.home.dashboard.is_none()
                && self.sets.running.as_ref().is_some_and(|run| {
                    run.reports
                        .iter()
                        .any(|report| report.cluster == cluster && report.paused)
                }));
        Some(CardState::blocked(why, paused))
    }

    /// What the card of `cluster` says when its connection in the open set failed. A failure is
    /// not a wait: the card says why, whatever its feed last knew.
    fn failed_connection(&self, cluster: &str, cx: &App) -> Option<CardState> {
        if self.home.dashboard.is_some() {
            return None;
        }
        let run = self.sets.running.as_ref()?;
        if !self
            .set_member_cause(run, cluster, cx)
            .is_some_and(MemberCause::is_unconnected)
        {
            return None;
        }
        let report = run.reports.iter().find(|r| r.cluster == cluster)?;
        failure_text(report).map(CardState::Unavailable)
    }

    /// The feed `cluster` runs now and its state, from one read.
    fn feed_state(&self, cluster: &str, cx: &App) -> Option<(FeedId, Availability)> {
        #[cfg(test)]
        if let Some(view) = self.set_dashboard()
            && let Some(test) = &view.read(cx).test_feeds
        {
            return test
                .read(cluster)
                .map(|(feed, availability, _)| (feed, availability));
        }
        let member = self.dashboard_member(cluster)?;
        let telemetry = self.model.read(cx).core().member_telemetry(member)?;
        let availability = telemetry.snapshot.availability.clone();
        Some((FeedId::of(&telemetry), availability))
    }

    /// The feed `cluster` runs now, if it is an admitted member whose feed can read it.
    fn running_feed_of(&self, cluster: &str, cx: &App) -> Option<FeedId> {
        if self.dashboard_refusal(cluster, cx).is_some() {
            return None;
        }
        let (feed, availability) = self.feed_state(cluster, cx)?;
        set::unreadable_state(&availability)
            .is_none()
            .then_some(feed)
    }

    /// The objects behind `cluster`'s counts, only if one read finds `drawn` still running and
    /// able to read the cluster. The check and the objects come from the same snapshot.
    pub(in super::super) fn lists_of_feed(
        &self,
        cluster: &str,
        drawn: &FeedId,
        cx: &App,
    ) -> Option<ProblemLists> {
        if self.dashboard_refusal(cluster, cx).is_some() {
            return None;
        }
        #[cfg(test)]
        if let Some(view) = self.set_dashboard()
            && let Some(test) = &view.read(cx).test_feeds
        {
            let (feed, availability, lists) = test.read(cluster)?;
            return (feed == *drawn && set::unreadable_state(&availability).is_none())
                .then_some(lists)
                .flatten();
        }
        let member = self.dashboard_member(cluster)?;
        let telemetry = self.model.read(cx).core().member_telemetry(member)?;
        (FeedId::of(&telemetry) == *drawn
            && set::unreadable_state(&telemetry.snapshot.availability).is_none())
        .then(|| set::lists_now(&telemetry))
    }

    /// What `card` must say instead of its values, if its feed is no longer the one it shows.
    fn withdrawn_state(&self, card: &SetCard, cx: &App) -> Option<CardState> {
        if let Some(state) = self.dashboard_block(&card.cluster, cx) {
            return Some(state);
        }
        let waiting = || {
            self.failed_connection(&card.cluster, cx)
                .unwrap_or(CardState::Waiting)
        };
        let Some((feed, availability)) = self.feed_state(&card.cluster, cx) else {
            return Some(waiting());
        };
        match set::unreadable_state(&availability) {
            Some(CardState::Waiting) => Some(waiting()),
            Some(state) => Some(state),
            None => (card.feed.as_ref() != Some(&feed)).then(waiting),
        }
    }

    /// Takes down, on the spot, every card whose member or feed no longer backs it.
    fn take_down_stale_cards(&self, view: &Entity<SetDashboardView>, cx: &mut Context<Self>) {
        let stale: Vec<(String, CardState)> = view
            .read(cx)
            .model
            .cards
            .iter()
            .filter(|card| card.feed.is_some())
            .filter_map(|card| Some((card.cluster.clone(), self.withdrawn_state(card, cx)?)))
            .collect();
        if !stale.is_empty() {
            view.update(cx, |view, cx| view.take_down(stale, cx));
        }
    }

    /// Each member as it stands now, and those left out when the set opened. Reads only what
    /// the core already holds, and never a feed of a member that may not be read.
    fn member_reads(&self, cx: &App) -> Vec<MemberRead> {
        let (members, left_out) = if let Some(home) = &self.home.dashboard {
            (&home.pins.members, &home.pins.left_out)
        } else if let Some(run) = &self.sets.running {
            (&run.members, &run.left_out)
        } else {
            return Vec::new();
        };
        let names = self.cluster_names(cx);
        let model = self.model.read(cx);
        let tag = |cluster: &str| {
            self.cluster_summary(cluster, cx)
                .and_then(|c| model.cluster_tag(c))
        };
        let admitted = members.iter().map(|member| {
            let cluster = member.context();
            let mut blocked = self.dashboard_block(cluster, cx);
            let telemetry = self.admitted_feed(member, blocked.is_none(), cx);
            // A feed of its own, kept watching, may still read a cluster whose connection in
            // the set failed: its values stay.
            if blocked.is_none()
                && telemetry.as_ref().is_none_or(|telemetry| {
                    set::unreadable_state(&telemetry.snapshot.availability).is_some()
                })
            {
                blocked = self.failed_connection(cluster, cx);
            }
            let coverage = model.coverage_of(cluster);
            if self.home.dashboard.is_some()
                && blocked.is_none()
                && telemetry.is_none()
                && !matches!(coverage, crate::ui::clusters::Coverage::Connecting { .. })
                && !coverage.watching()
            {
                blocked = Some(CardState::Blocked(
                    "No feed available. Keep this cluster watching on Home.".to_owned(),
                ));
            }
            let on_admitted = self.cluster_summary(cluster, cx).filter(|c| {
                c.info.server.as_deref() == Some(member.server()) && member.same_endpoint(c)
            });
            let blocked = match on_admitted {
                Some(summary) => model.card_block(summary, &coverage, telemetry.as_ref(), blocked),
                None => blocked,
            };
            MemberRead {
                cluster: cluster.to_owned(),
                shown: names.exact(cluster),
                tag: tag(cluster),
                telemetry,
                blocked,
                server: member.server().to_owned(),
                // Known only while the context is still on the member's server and endpoint.
                definition: on_admitted.map_or(0, |c| c.definition),
                // The whole definition the member was admitted on, which its rows were read on;
                // a token changed since is refused when Record checks it.
                fingerprint: on_admitted.and(member.fingerprint()).unwrap_or(0),
                thresholds: model
                    .settings
                    .thresholds_for(cluster, Some(member.server())),
            }
        });
        let left_out = left_out.iter().map(|member| MemberRead {
            cluster: member.context.clone(),
            shown: names.exact(&member.context),
            tag: tag(&member.context),
            blocked: Some(CardState::Blocked(format!(
                "{}, left out of this set.",
                member.reason.label()
            ))),
            telemetry: None,
            server: String::new(),
            definition: 0,
            fingerprint: 0,
            thresholds: model.settings.thresholds_for(&member.context, None),
        });
        admitted.chain(left_out).collect()
    }

    /// Takes down what no longer holds at once, then rebuilds the rest.
    pub(in super::super) fn refresh_set_dashboard(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.set_dashboard() {
            self.take_down_stale_cards(&view, cx);
        }
        self.rebuild_set_dashboard(cx);
    }

    /// Rebuilds the open dashboard off the UI thread, one build at a time.
    fn rebuild_set_dashboard(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.set_dashboard() else {
            return;
        };
        // Only a member whose card may show its counts asks for them: one refused, moved or
        // without its admitted feed has nothing polled for it.
        let readable: Vec<String> = self
            .member_reads(cx)
            .into_iter()
            .filter(|read| read.blocked.is_none() && read.telemetry.is_some())
            .map(|read| read.cluster)
            .collect();
        let core = self.model.read(cx).core().clone();
        view.update(cx, |view, _| {
            view.counts.hold(
                &core,
                SideNeed::EventsAndClaims,
                readable.iter().map(String::as_str),
            );
        });
        if view.read(cx).reading {
            view.update(cx, |view, _| view.dirty = true);
            return;
        }
        #[cfg(test)]
        if view.read(cx).test_feeds.is_some() {
            return;
        }
        let reads = self.member_reads(cx);
        let job = cx.background_spawn(async move { set::build(reads, Timestamp::now()) });
        let workspace = cx.weak_entity();
        view.update(cx, |view, cx| {
            view.reading = true;
            view.dirty = false;
            view._read = cx.spawn(async move |this, cx| {
                let built = job.await;
                let Some(this) = this.upgrade() else {
                    return;
                };
                let _ = workspace.update(cx, |ws, cx| ws.finish_set_read(&this, built, cx));
            });
        });
    }

    /// Shows a finished build, unless a card's feed is no longer the one running.
    pub(in crate::ui) fn finish_set_read(
        &mut self,
        view: &Entity<SetDashboardView>,
        built: SetDashboardModel,
        cx: &mut Context<Self>,
    ) {
        let again = view.update(cx, |view, _| {
            view.reading = false;
            std::mem::take(&mut view.dirty)
        });
        if self.set_dashboard().as_ref() != Some(view) {
            return;
        }
        let stale = built.cards.iter().any(|card| {
            card.feed.is_some() && card.feed != self.running_feed_of(&card.cluster, cx)
        });
        if !stale {
            if self.home.dashboard.is_none()
                && let Some(run) = &mut self.sets.running
            {
                run.last_dashboard = Some(built.clone());
            }
            let core = self.core(cx).clone();
            // Bound per member, so the core refuses a Helm read of a changed context.
            let bound = built
                .cards
                .iter()
                .filter_map(|card| {
                    let member = self.dashboard_member(&card.cluster)?;
                    Some((card.cluster.clone(), core.bound_to(member.clone())))
                })
                .collect();
            view.update(cx, |view, cx| {
                view.helm.bound = bound;
                // Start only after validating the feeds, never from last_dashboard.
                view.set_model(built, cx);
                if view.helm.core.is_none() {
                    view.helm.core = Some(core);
                    view.sync_helm(cx);
                }
            });
        }
        if stale || again {
            self.rebuild_set_dashboard(cx);
        }
    }

    /// Whether `cluster`'s card still shows the feed running now.
    pub(in crate::ui) fn card_is_current(
        &self,
        view: &Entity<SetDashboardView>,
        cluster: &str,
        cx: &App,
    ) -> bool {
        view.read(cx).model.card(cluster).is_some_and(|card| {
            card.state.counts()
                && card.feed.is_some()
                && card.feed == self.running_feed_of(cluster, cx)
        })
    }

    /// Whether a large set's dashboard still shows the member as the link was drawn: admitted on
    /// the same endpoint, and read by the same feed. With the pins to select it on.
    pub(in super::super) fn check_dashboard_member(
        &self,
        action: &OpenSetMember,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding), ActionError> {
        let cluster = action.cluster.as_str();
        // Starts with a word of ours: a cluster's name is not capitalised.
        let refused = |why: String| {
            ActionError::rejected::<OpenSetMember>(format!("this card can't open: {why}"))
        };
        if let Some(why) = self.dashboard_refusal(cluster, cx) {
            return Err(refused(why));
        }
        let checked = self.home.dashboard.as_ref().and_then(|dashboard| {
            let card = dashboard.view.read(cx).model.card(cluster)?;
            let as_drawn = action
                .server
                .as_ref()
                .is_none_or(|server| *server == card.server && action.feed == card.feed);
            (self.home_shown(cx) && as_drawn && self.card_is_current(&dashboard.view, cluster, cx))
                .then(|| self.cluster_summary(cluster, cx))
                .flatten()
        });
        checked
            .map(|summary| (summary.read_pin(), summary.slot_binding()))
            .ok_or_else(|| {
                let shown = self.cluster_names(cx).exact(cluster);
                refused(format!(
                    "{shown} changed on the dashboard. Try its card again."
                ))
            })
    }

    fn open_set_member(
        &mut self,
        action: &OpenSetMember,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.home.dashboard.is_some() {
            self.open_dashboard_member(action, window, cx);
            return;
        }
        let Some(view) = self.set_dashboard() else {
            return;
        };
        if drawn_earlier(&view, action.drawn, cx)
            || !self.card_is_current(&view, &action.cluster, cx)
        {
            self.rebuild_set_dashboard(cx);
            return;
        }
        self.close_set_dashboard(window, cx);
        if let Some(run) = &self.sets.running {
            run.list
                .update(cx, |list, cx| list.show_cluster(&action.cluster, cx));
        }
    }

    /// Whether a cell's release can open: the member still admitted, still on the server its
    /// releases were read from, and showing the feed the cell was drawn with.
    pub(in super::super) fn check_set_helm_release(
        &self,
        action: &OpenSetHelmRelease,
        cx: &App,
    ) -> Result<(), ActionError> {
        let cluster = action.cluster.as_str();
        let refused = |why: String| {
            ActionError::rejected::<OpenSetHelmRelease>(format!("this release can't open: {why}"))
        };
        let shown = self.cluster_names(cx).exact(cluster);
        let Some(view) = self.set_dashboard() else {
            return Err(refused("the set dashboard is closed.".to_owned()));
        };
        if let Some(why) = self.dashboard_refusal(cluster, cx) {
            return Err(refused(why));
        }
        let server = view
            .read(cx)
            .helm
            .server_of(cluster, &action.namespace, &action.name);
        let now = self
            .cluster_summary(cluster, cx)
            .and_then(|summary| summary.info.server.as_deref());
        if server.is_none()
            || server != now
            || drawn_earlier(&view, action.drawn, cx)
            || !self.card_is_current(&view, cluster, cx)
        {
            return Err(refused(format!(
                "{shown} changed since its releases were read. Refresh the Helm releases."
            )));
        }
        Ok(())
    }

    /// Opens the member's Helm releases tab on the release, leaving the dashboard as it is.
    fn open_set_helm_release(
        &mut self,
        action: &OpenSetHelmRelease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.check_set_helm_release(action, cx) {
            self.refuse(error.for_person(), cx);
            return;
        }
        // The tab reads on what the matrix was read on: a kubeconfig read again since the check
        // is refused there, and no other server's release is shown in the cell's name.
        let Some(pin) = self
            .set_dashboard()
            .and_then(|view| view.read(cx).helm.pin_of(&action.cluster))
        else {
            return;
        };
        let show = ShowHelmReleases {
            cluster: action.cluster.clone(),
            namespace: Some(action.namespace.clone()),
            name: Some(action.name.clone()),
        };
        self.show_helm_releases_on(&show, Some(pin), window, cx);
    }

    fn open_set_problem(
        &mut self,
        action: &OpenSetProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.set_dashboard() else {
            return;
        };
        if action.category == held::HELD {
            self.open_set_held(&view, action, window, cx);
            return;
        }
        let Some(category) = category_named(&action.category) else {
            return;
        };
        if drawn_earlier(&view, action.drawn, cx) {
            self.rebuild_set_dashboard(cx);
            return;
        }
        let (targets, members, set_kind): (Vec<SetCard>, usize, _) = {
            let model = &view.read(cx).model;
            let targets = model
                .cards
                .iter()
                .filter(|card| action.cluster.as_ref().is_none_or(|c| *c == card.cluster))
                .filter(|card| card.state.counts() && card.counts.get(category).is_some())
                .cloned()
                .collect();
            let set_kind = (action.cluster.is_none()
                && category == ProblemCategory::ExternalSecrets)
                .then(|| set::total_kind(&model.cards, category))
                .flatten();
            (targets, model.cards.len(), set_kind)
        };
        let requested_kind = action.kind.as_deref().or(set_kind);
        if targets.is_empty() {
            self.rebuild_set_dashboard(cx);
            return;
        }
        let mut objects = CombinedObjects::default();
        let mut opened: Option<(&'static str, String)> = None;
        for card in &targets {
            let lists = card
                .feed
                .as_ref()
                .and_then(|feed| self.lists_of_feed(&card.cluster, feed, cx));
            let Some(list) = lists
                .as_ref()
                .filter(|lists| shows_drawn_kinds(lists, category, card))
                .and_then(|lists| pick_list(lists, category, requested_kind))
            else {
                self.rebuild_set_dashboard(cx);
                return;
            };
            // Two members counting different kinds cannot open as one list.
            if list.filter.objects.len() > 0
                && !objects.is_empty()
                && opened.as_ref().is_some_and(|(kind, _)| *kind != list.kind)
            {
                self.rebuild_set_dashboard(cx);
                return;
            }
            list.filter.objects.add_to(&card.cluster, &mut objects);
            // A member counting nothing has a placeholder kind, which must not set the list's.
            if opened.is_none() || list.filter.objects.len() > 0 {
                opened = Some((list.kind, list.filter.label.clone()));
            }
        }
        let Some((kind, label)) = opened else {
            return;
        };
        if requested_kind.is_some_and(|pinned| pinned != kind) && !objects.is_empty() {
            self.rebuild_set_dashboard(cx);
            return;
        }
        let Some((id, kind_label)) = kind_entry(kind) else {
            return;
        };
        let label = match action.cluster.as_deref() {
            Some(cluster) => format!("{label} on {}", self.cluster_names(cx).exact(cluster)),
            None if targets.len() < members => {
                format!("{label} on {} of {members} clusters", targets.len())
            }
            None => format!("{label} on every cluster"),
        };
        self.navigated(cx);
        self.show_set_kind(id, kind_label.to_owned(), window, cx);
        if let Some(run) = &self.sets.running {
            run.list.update(cx, |list, cx| {
                list.show_counted(label, Arc::new(objects), cx)
            });
        }
    }

    /// Opens the held objects a member's card counted, in the combined list.
    fn open_set_held(
        &mut self,
        view: &Entity<SetDashboardView>,
        action: &OpenSetProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(cluster), Some(kind)) = (action.cluster.as_deref(), action.kind.as_deref())
        else {
            return;
        };
        let list = (!drawn_earlier(view, action.drawn, cx)
            && self.card_is_current(view, cluster, cx))
        .then(|| held::list(&view.read(cx).model.card(cluster)?.held, kind))
        .flatten();
        let Some((list, (id, kind_label))) =
            list.and_then(|list| kind_entry(list.kind).map(|entry| (list, entry)))
        else {
            self.rebuild_set_dashboard(cx);
            return;
        };
        let mut objects = CombinedObjects::default();
        list.filter.objects.add_to(cluster, &mut objects);
        let shown = self.cluster_names(cx).exact(cluster);
        let label = format!("{} on {shown}", list.filter.label);
        self.navigated(cx);
        self.show_set_kind(id, kind_label.to_owned(), window, cx);
        if let Some(run) = &self.sets.running {
            run.list.update(cx, |list, cx| {
                list.show_objects(label, Arc::new(objects), cx)
            });
        }
    }

    /// Shows `kind` across the set, in place of the dashboard if it is open.
    pub(in crate::ui::workspace) fn show_set_kind(
        &mut self,
        kind: KindId,
        kind_label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = &self.sets.running else {
            return;
        };
        if run.kind == kind {
            // Opening the kind again shows all of it, as a single cluster's list does.
            run.list.update(cx, |list, cx| list.show_all(cx));
            let focus = run.list.read(cx).focus_handle().clone();
            self.close_set_dashboard(window, cx);
            window.focus(&focus, cx);
            return;
        }
        let (label, members) = (run.label.clone(), run.members.clone());
        let gone = super::Gone {
            changed: run.changed.clone(),
            disconnected: run.disconnected.clone(),
        };
        let (set_id, left_out) = (run.set_id.clone(), run.left_out.clone());
        let opened = run.opened.clone();
        let list = run.list.clone();
        self.close_set_detail(cx);
        self.show_set(
            (label, members),
            (kind, kind_label),
            gone,
            Some(list),
            window,
            cx,
        );
        if let Some(run) = &mut self.sets.running {
            run.set_id = set_id;
            run.left_out = left_out;
            run.opened = opened;
        }
        // Only now: a member that changed must not count as serving, even for a moment.
        self.refresh_set_kinds(cx);
    }
}

#[cfg(test)]
impl Workspace {
    /// Stops the live feeds and shows `snapshots` as the members' rows.
    pub(in crate::ui) fn feed_set_rows_for_test(
        &mut self,
        snapshots: Vec<Arc<flint_core::KindSnapshot>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(run) = &mut self.sets.running {
            run._feeds.clear();
        }
        for snapshot in snapshots {
            self.feed_member(snapshot, window, cx);
        }
    }

    /// The running set's combined list.
    pub(in crate::ui) fn set_list_for_test(
        &self,
    ) -> Option<Entity<super::super::super::list::combined::CombinedResourceList>> {
        Some(self.sets.running.as_ref()?.list.clone())
    }

    pub(in crate::ui) fn set_is_open_for_test(&self) -> bool {
        self.sets.is_open()
    }

    /// A member leaving its server, as the sweep finds it.
    pub(in crate::ui) fn discard_member_for_test(&mut self, cluster: &str, cx: &mut Context<Self>) {
        self.discard_member(cluster, format!("{cluster} changed"), cx);
        self.refresh_set_dashboard(cx);
    }

    pub(in crate::ui) fn refresh_set_dashboard_for_test(&mut self, cx: &mut Context<Self>) {
        self.refresh_set_dashboard(cx);
    }
}
