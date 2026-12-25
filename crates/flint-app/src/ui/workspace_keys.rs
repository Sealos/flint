//! The workspace's keyboard paths (UP-31, UP-33): the resource switcher (Cmd-P), going back to
//! the kind and object shown before (Cmd-[) and forward again (Cmd-]), moving focus between the panes (Tab and
//! Shift-Tab: clusters, navigation, list, detail, dock), and the cluster sidebar's keys (the
//! arrows move its cursor, Enter connects to the cluster under it).
// module-tests: keyboard_tests.rs

use std::sync::Arc;

use flint_core::keep_watching::BackgroundSignIn;
use flint_core::{KindId, NavEntry, WatchMode};
use gpui_kit::*;

use super::super::dashboard::HELM_RELEASES_KIND;
use super::super::focus::{cycle_focus_within, release_unfocused_input, tab_stops_within};
use super::super::keep_watching;
use super::super::palette::{CommandPalette, Mode, SwitcherScope};
use super::super::registry::{
    ActionError, ActivateSelectedCluster, Bind, GoBack, GoForward, OpenObject, SelectCluster,
    SelectNextCluster, SelectPreviousCluster, ShowHelmReleases, TogglePickedCluster,
    ToggleResourceSwitcher, ToggleSelectedClusterInChoice,
};
use super::super::switcher_model::{Index, Member, Object};
use super::super::{write_follow, write_notices};
use super::Workspace;

/// How many places Go Back (and Go Forward) remembers.
const HISTORY: usize = 50;
/// How many recently opened objects the resource switcher lists first.
const RECENT: usize = 10;

/// A place Go Back returns to: a kind's list, and the object selected in it, if any.
#[derive(Debug, Clone, Eq)]
pub(in crate::ui) struct Place {
    pub kind: KindId,
    /// Namespace (`None`: cluster-scoped) and name.
    pub object: Option<(Option<String>, String)>,
    /// The revision of the rows the object was last seen in, if known
    /// (`ResourceList::selected_seen`): rows newer than that without it prove it gone on the
    /// way back, though the list opened again may start from them.
    pub seen: Option<u64>,
}

impl Place {
    /// The cluster overview: Go Back and Go Forward reach it like a list.
    pub fn overview() -> Self {
        Place {
            kind: KindId::new("flint.overview", "overview"),
            object: None,
            seen: None,
        }
    }

    fn is_overview(&self) -> bool {
        *self == Self::overview()
    }

    /// The External Secrets screen: Go Back and Go Forward reach it like a list.
    pub fn external_secrets() -> Self {
        Place {
            kind: KindId::new("flint.external-secrets", "external-secrets"),
            object: None,
            seen: None,
        }
    }

    fn is_external_secrets(&self) -> bool {
        *self == Self::external_secrets()
    }
}

/// The same place whatever was known about its object.
impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.object == other.object
    }
}

/// The places shown before on the active cluster, each with the text its list was filtered
/// by, oldest first, at most [`HISTORY`]; and the places Go Back stepped away from, for Go
/// Forward, latest last. It starts over when another cluster becomes active.
#[derive(Debug, Default, Clone)]
pub(in crate::ui) struct History {
    back: Vec<(Place, String)>,
    forward: Vec<(Place, String)>,
    /// The objects opened by name (the switcher), latest first, at most [`RECENT`]: kind,
    /// namespace and name.
    opened: Vec<(KindId, Option<String>, String)>,
}

fn capped(stack: &mut Vec<(Place, String)>, place: Place, filter: String) {
    match stack.last_mut() {
        Some((last, text)) if *last == place => *text = filter,
        _ => stack.push((place, filter)),
    }
    if stack.len() > HISTORY {
        stack.remove(0);
    }
}

impl History {
    /// Remembers `place` and its `filter`, on a new navigation: nothing is left to go forward
    /// to. The last place remembered again keeps one entry, with the newer filter.
    pub fn push(&mut self, place: Place, filter: String) {
        self.forward.clear();
        capped(&mut self.back, place, filter);
    }

    /// The place shown last and its filter, forgotten.
    pub fn pop(&mut self) -> Option<(Place, String)> {
        self.back.pop()
    }

    /// Remembers the place Go Back leaves, for Go Forward to return to.
    pub fn push_forward(&mut self, place: Place, filter: String) {
        capped(&mut self.forward, place, filter);
    }

    /// The place Go Back left last and its filter, forgotten.
    pub fn pop_forward(&mut self) -> Option<(Place, String)> {
        self.forward.pop()
    }

    /// Remembers the place Go Forward leaves, without ending the forward stack.
    pub fn push_back(&mut self, place: Place, filter: String) {
        capped(&mut self.back, place, filter);
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.back.is_empty()
    }

    /// The places remembered, latest first.
    pub fn places(&self) -> impl Iterator<Item = &Place> {
        self.back.iter().rev().map(|(place, _)| place)
    }

    /// The places Go Forward returns to, latest first.
    pub fn forward_places(&self) -> impl Iterator<Item = &Place> {
        self.forward.iter().rev().map(|(place, _)| place)
    }

    /// The places a step reaches, latest first: Go Forward's with `forward`, else Go Back's.
    fn places_toward(&self, forward: bool) -> Box<dyn Iterator<Item = &Place> + '_> {
        if forward {
            Box::new(self.forward_places())
        } else {
            Box::new(self.places())
        }
    }

    /// The latest place a step reaches and its filter, forgotten.
    fn pop_toward(&mut self, forward: bool) -> Option<(Place, String)> {
        if forward {
            self.pop_forward()
        } else {
            self.pop()
        }
    }

    /// Remembers the place a step leaves, on the stack the opposite step reaches.
    fn push_leaving(&mut self, forward: bool, place: Place, filter: String) {
        if forward {
            self.push_back(place, filter);
        } else {
            self.push_forward(place, filter);
        }
    }

    /// Remembers that the object was opened: first in [`History::recent`], once.
    pub fn opened(&mut self, kind: KindId, namespace: Option<String>, name: String) {
        let object = (kind, namespace, name);
        self.opened.retain(|o| *o != object);
        self.opened.insert(0, object);
        self.opened.truncate(RECENT);
    }

    /// The objects opened lately, latest first.
    pub fn recent(&self) -> Vec<(KindId, Object)> {
        self.opened
            .iter()
            .map(|(kind, namespace, name)| {
                let object = Object {
                    namespace: namespace.as_deref().map(Arc::from),
                    name: name.as_str().into(),
                };
                (kind.clone(), object)
            })
            .collect()
    }

    pub fn clear(&mut self) {
        self.back.clear();
        self.forward.clear();
        self.opened.clear();
    }
}

/// A pane Tab moves focus to, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pane {
    Sidebar,
    ClusterFilter,
    Navigation,
    /// The home screen, which stands in place of the main area's other panes.
    Home,
    /// The question about the selected cluster's changed definition: its Connect and its command.
    Question,
    /// The overview's background sign-in switch, above the overview.
    SignIn,
    Overview,
    List,
    Detail,
    /// The Recordings screen, which stands in place of the main area's other panes.
    Recordings,
    /// The Action Log screen, which stands there too.
    ActionLog,
    /// The controls of the write notices and followed rollouts, over the dock.
    WriteStack,
    /// The controls of the failed port forwards' notice, over the dock.
    ForwardNotice,
    Dock,
}

impl Workspace {
    /// The sidebar's actions, bound on the sidebar's own element: they work only while it has
    /// focus, for [`Bind`].
    pub fn bind_sidebar_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<SelectPreviousCluster>(|this, _, _, cx| this.move_sidebar_cursor(-1, cx))
            .bind::<SelectNextCluster>(|this, _, _, cx| this.move_sidebar_cursor(1, cx))
            .bind::<ActivateSelectedCluster>(Self::activate_sidebar_cursor)
            .bind::<ToggleSelectedClusterInChoice>(Self::toggle_sidebar_cursor_in_choice)
    }

    /// Moves focus into the sidebar's cluster filter, from anywhere.
    pub(super) fn focus_cluster_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panes.clusters_collapsed || self.sets.picking() {
            return;
        }
        let focus = self.cluster_filter.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn sidebar_rows<'a>(
        &'a self,
        names: &flint_core::display::ClusterNames,
        cx: &'a App,
    ) -> Vec<&'a flint_core::ClusterSummary> {
        let model = self.model.read(cx);
        if self.sets.picking() {
            return model.clusters.iter().collect();
        }
        let query = self.cluster_filter.read(cx).value();
        model.sidebar_rows(
            if self.panes.clusters_collapsed {
                ""
            } else {
                &query
            },
            names,
        )
    }

    /// The cursor falls back to the active cluster or first visible row when a filter hides it.
    pub(in crate::ui) fn sidebar_cursor(&self, cx: &App) -> Option<String> {
        let model = self.model.read(cx);
        let rows = self.sidebar_rows(&model.names(), cx);
        self.cursor_in(&rows, cx)
            .map(|index| rows[index].info.name.clone())
    }

    pub(super) fn cursor_in(
        &self,
        rows: &[&flint_core::ClusterSummary],
        cx: &App,
    ) -> Option<usize> {
        self.sidebar_cursor
            .iter()
            .chain(self.model.read(cx).active.iter())
            .find_map(|name| rows.iter().position(|row| row.info.name == *name))
            .or_else(|| (!rows.is_empty()).then_some(0))
    }

    fn move_sidebar_cursor(&mut self, step: isize, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let before =
            super::watch_gaps::blocks_before_clusters(model, self.panes.clusters_collapsed);
        let rows = self.sidebar_rows(&model.names(), cx);
        let Some(at) = self.cursor_in(&rows, cx) else {
            return;
        };
        let next = at.saturating_add_signed(step).min(rows.len() - 1);
        self.sidebar_cursor = Some(rows[next].info.name.clone());
        self.sidebar_scroll.scroll_to_item(before + next);
        cx.notify();
    }

    /// Enter in the sidebar (or Connect to Selected Cluster from anywhere in the sidebar): the
    /// cluster under the cursor becomes the active one, as a click on it does. Focus stays in
    /// the sidebar.
    fn activate_sidebar_cursor(
        &mut self,
        _: &ActivateSelectedCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // While choosing, Enter must not connect to a cluster the user is only picking.
        if self.sets.picking() {
            return;
        }
        if let Some(cluster) = self.sidebar_cursor(cx) {
            self.select_cluster(&SelectCluster { cluster }, window, cx);
        }
    }

    /// Space in the sidebar while choosing clusters: the cluster under the cursor joins the choice,
    /// or leaves it, as a click on it does.
    fn toggle_sidebar_cursor_in_choice(
        &mut self,
        _: &ToggleSelectedClusterInChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sets.picking() {
            return;
        }
        if let Some(cluster) = self.sidebar_cursor(cx) {
            self.toggle_picked(&TogglePickedCluster { cluster }, window, cx);
        }
    }

    /// Whether the main area draws the active cluster's background sign-in switch, usable.
    fn sign_in_switch_shown(&self, cx: &App) -> bool {
        let model = self.model.read(cx);
        self.dashboard.is_some()
            && self
                .cluster
                .as_deref()
                .and_then(|cluster| model.keep_watching(cluster))
                .is_some_and(|view| {
                    view.sign_in != BackgroundSignIn::NotNeeded
                        && keep_watching::sign_in_enabled(
                            view.status,
                            view.sign_in,
                            view.refusal.is_some(),
                        )
                })
    }

    pub(super) fn home_pane_focus(&self, cx: &App) -> FocusHandle {
        self.home.dashboard.as_ref().map_or_else(
            || self.home_focus.clone(),
            |dashboard| dashboard.view.read(cx).focus_handle(cx),
        )
    }

    /// The panes and sidebar controls shown now, in Tab order, with their focus.
    fn panes(&self, window: &mut Window, cx: &mut App) -> Vec<(Pane, FocusHandle)> {
        let mut panes = vec![(Pane::Sidebar, self.sidebar_focus.clone())];
        // The filter is a stop of its own, right after the rows it narrows.
        let filter = (!self.panes.clusters_collapsed && !self.sets.picking())
            .then(|| self.cluster_filter.read(cx).focus_handle(cx));
        if let Some(filter) = &filter {
            panes.push((Pane::ClusterFilter, filter.clone()));
        }
        // The sidebar's buttons (Home, Recordings, Action Log, saved sets, New Cluster Set, Settings) in
        // visual order, before moving on to the next pane.
        for stop in tab_stops_within(&self.sidebar_focus, window, cx) {
            if filter.as_ref() != Some(&stop) {
                panes.push((Pane::Sidebar, stop));
            }
        }
        if !self.panes.navigation_collapsed && self.nav_shown(cx) {
            panes.push((Pane::Navigation, self.nav.read(cx).focus_handle().clone()));
        }
        let screen = (self
            .recordings_focus(cx)
            .map(|focus| (Pane::Recordings, focus)))
        .or_else(|| Some((Pane::ActionLog, self.action_log_focus(cx)?)));
        // Over the dock, whatever the main area shows.
        let window_id = window.window_handle().window_id();
        let stack = if write_notices::any(cx) || write_follow::is_following_in(window_id, cx) {
            tab_stops_within(&self.write_stack_focus, window, cx)
        } else {
            Vec::new()
        };
        let stack = stack.into_iter().map(|stop| (Pane::WriteStack, stop));
        let notice = if self.forward_failures(cx).is_empty() {
            Vec::new()
        } else {
            tab_stops_within(&self.forward_notice_focus, window, cx)
        };
        let notice = notice.into_iter().map(|stop| (Pane::ForwardNotice, stop));
        if let Some(screen) = screen.filter(|_| !self.dock_maximized) {
            panes.push(screen);
            panes.extend(stack);
            panes.extend(notice);
            panes.extend(self.dock_panes(window, cx));
            return panes;
        }
        let home = self.home_shown(cx) && !self.dock_maximized;
        if home {
            panes.push((Pane::Home, self.home_pane_focus(cx)));
            if self.home.alerts.is_some() {
                for stop in tab_stops_within(&self.home_focus, window, cx) {
                    panes.push((Pane::Home, stop));
                }
            }
        }
        let covered = self.home.open || home || self.dock_maximized;
        if !covered {
            let stops = self.connect_question.tab_stops(window, cx);
            panes.extend(stops.into_iter().map(|stop| (Pane::Question, stop)));
        }
        if let Some(set) = self.set_body_pane(cx).filter(|_| !covered) {
            panes.push(set);
        }
        // A set's view stands in place of the active cluster's.
        let single = !covered && !self.sets.is_open();
        if single && self.sign_in_switch_shown(cx) {
            panes.push((Pane::SignIn, self.sign_in_focus.clone()));
        }
        if let Some((overview, _)) = self.dashboard.as_ref().filter(|_| single) {
            panes.push((Pane::Overview, overview.read(cx).focus_handle(cx)));
        }
        if let Some(screen) = self.external_secrets_focus(cx).filter(|_| single) {
            panes.push((Pane::List, screen));
        }
        if let Some(list) = self.list.as_ref().filter(|_| single) {
            panes.push((Pane::List, list.read(cx).focus_handle().clone()));
        }
        if let Some(detail) = self
            .detail
            .as_ref()
            .filter(|_| !covered && !self.detail_hidden_by_menu(cx))
        {
            let detail = detail.read(cx);
            panes.push((Pane::Detail, detail.focus_handle().clone()));
            // Its links to other objects, in the order they are drawn.
            let links = detail.link_stops().iter().cloned();
            panes.extend(links.map(|link| (Pane::Detail, link)));
        }
        panes.extend(stack);
        panes.extend(notice);
        panes.extend(self.dock_panes(window, cx));
        panes
    }

    /// The dock's stops: the tab shown and, once its shell ended and takes no keys, that tab's
    /// buttons (Restart Shell, Copy Error).
    fn dock_panes(&self, window: &mut Window, cx: &mut App) -> Vec<(Pane, FocusHandle)> {
        let dock = self.dock.read(cx);
        let Some(tab) = dock.shown_tab_focus(cx) else {
            return Vec::new();
        };
        let ended = dock
            .active_terminal()
            .is_some_and(|shell| !shell.read(cx).is_live());
        let mut stops = vec![tab.clone()];
        if ended {
            stops.extend(tab_stops_within(&tab, window, cx));
        }
        stops.into_iter().map(|stop| (Pane::Dock, stop)).collect()
    }

    /// Tab (`step` 1) or Shift-Tab (-1): focus moves to the next or previous pane shown,
    /// wrapping around. From outside every pane, Tab starts at the sidebar and Shift-Tab at
    /// the last pane.
    pub(super) fn focus_pane(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let panes = self.panes(window, cx);
        let at = panes
            .iter()
            // The last one that holds focus: the filter and buttons sit inside the sidebar.
            .rposition(|(_, focus)| focus.contains_focused(window, cx));
        let next = match at {
            Some(at) => (at as isize + step).rem_euclid(panes.len() as isize) as usize,
            None if step > 0 => 0,
            None => panes.len() - 1,
        };
        let revealed =
            panes[next].0 == Pane::Detail && self.main_panes(cx) == super::MainPanes::ListAlone;
        // In a narrow window the list and the detail take turns: the one reached is shown.
        match panes[next].0 {
            Pane::List => self.list_in_front = true,
            Pane::Detail => self.list_in_front = false,
            _ => {}
        }
        window.focus(&panes[next].1, cx);
        if panes[next].0 == Pane::Sidebar {
            self.sidebar_blocks
                .reveal_focused(&self.sidebar_scroll, window, cx);
        }
        if panes[next].0 == Pane::Detail
            && let Some(detail) = &self.detail
        {
            detail.read(cx).reveal_focused_link(window, cx);
        }
        // The switch itself takes focus, so Space and Enter work it as they do any switch.
        if panes[next].0 == Pane::SignIn {
            cycle_focus_within(&panes[next].1, true, window, cx);
        }
        // An edit left behind by Back to List is typed in again as soon as it returns.
        if revealed && let Some(detail) = &self.detail {
            detail.update(cx, |detail, cx| detail.focus_shown_editor(window, cx));
        }
        // A field left behind (the list's filter, a log tab's search).
        release_unfocused_input(window, cx);
        cx.notify();
    }

    /// Takes focus back after it was lost, using the visible view in the main area.
    pub(super) fn recover_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock_maximized && self.dock.read(cx).is_visible() {
            let focus = self.dock.read(cx).visible_focus(cx);
            window.focus(&focus, cx);
            release_unfocused_input(window, cx);
            return;
        }
        if self.settings_page.open {
            window.focus(&self.settings_page.focus, cx);
            return;
        }
        if let Some(screen) = self.recordings_focus(cx).or(self.action_log_focus(cx)) {
            window.focus(&screen, cx);
            return;
        }
        if self.home_shown(cx) {
            window.focus(&self.home_pane_focus(cx), cx);
            release_unfocused_input(window, cx);
            return;
        }
        if self.list.is_none()
            && !self.namespace_popover_open
            && let Some((overview, _)) = &self.dashboard
        {
            let focus = overview.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            release_unfocused_input(window, cx);
            return;
        }
        self.reclaim_focus(window, cx);
    }

    /// Where the main area is: the open kind and its selected object.
    fn place(&self, cx: &App) -> Option<Place> {
        let Some(list) = self.list.as_ref() else {
            if self.external_secrets.is_some() {
                return Some(Place::external_secrets());
            }
            return self.dashboard.as_ref().map(|_| Place::overview());
        };
        let list = list.read(cx);
        let object = self.detail.as_ref().map(|d| {
            let object = d.read(cx).object();
            (object.namespace.clone(), object.name.clone())
        });
        Some(Place {
            kind: list.kind().clone(),
            seen: object.as_ref().and(list.selected_seen()),
            object,
        })
    }

    /// Remembers where the main area is before it shows `next`, for Go Back.
    pub(super) fn remember_place(&mut self, next: &Place, cx: &App) {
        if let Some(here) = self.place(cx).filter(|here| here != next) {
            let filter = self
                .list
                .as_ref()
                .map_or_else(String::new, |list| list.read(cx).filter_text().to_owned());
            self.history.push(here, filter);
        }
    }

    /// Forgets the places of the cluster that was active.
    pub(super) fn forget_places(&mut self) {
        self.history.clear();
    }

    /// The place shown, for Go Back to skip: none while an object opened by name waits for its
    /// row or is shown missing, since going back to the bare list is what cancels that pick (or
    /// dismisses the missing notice).
    fn shown_place(&self, cx: &App) -> Option<Place> {
        let picking = self.list.as_ref().is_some_and(|l| l.read(cx).picking());
        self.place(cx).filter(|_| !picking)
    }

    /// The object an open by name still waits for, as a place: where Go Back and Go Forward
    /// return to once it has loaded.
    fn pending_place(&self, cx: &App) -> Option<Place> {
        let list = self.list.as_ref()?.read(cx);
        Some(Place {
            kind: list.kind().clone(),
            object: Some(list.pending_object()?.clone()),
            seen: None,
        })
    }

    /// Whether Go Back or Go Forward can show `place`: the overview while the cluster is
    /// active, a kind the cluster still serves.
    fn place_served(&self, place: &Place, cx: &App) -> bool {
        if place.is_overview() {
            return self.cluster.is_some() && self.generation.is_some();
        }
        if place.is_external_secrets() {
            return self.can_open_external_secrets(cx);
        }
        self.view_entry(place.kind.as_str(), cx).is_some()
    }

    /// Whether Go Back has somewhere to go: a place other than the one shown, of a kind the
    /// cluster still serves.
    pub(super) fn can_go_back(&self, cx: &App) -> bool {
        self.can_step_place(false, cx)
    }

    /// Whether Go Forward has somewhere to go: a place Go Back left, other than the one shown,
    /// of a kind the cluster still serves.
    pub(super) fn can_go_forward(&self, cx: &App) -> bool {
        self.can_step_place(true, cx)
    }

    /// Whether a step (forward with `forward`, else back) has somewhere to go.
    fn can_step_place(&self, forward: bool, cx: &App) -> bool {
        let here = self.shown_place(cx);
        self.cluster.is_some()
            && self
                .history
                .places_toward(forward)
                .any(|p| here.as_ref() != Some(p) && self.place_served(p, cx))
    }

    /// Go Back: shows the kind and object shown before.
    pub(super) fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        // Nothing to go to: the history stays as it is.
        if !self.can_go_back(cx) {
            return;
        }
        if self.asks_before_leaving(window, cx, |ws, window, cx| ws.go_back(&GoBack, window, cx)) {
            return;
        }
        self.navigated(cx);
        self.step_place(false, window, cx);
    }

    /// Go Forward: shows the place Go Back left, until a new navigation.
    pub(super) fn go_forward(
        &mut self,
        _: &GoForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_go_forward(cx) {
            return;
        }
        if self.asks_before_leaving(window, cx, |ws, window, cx| {
            ws.go_forward(&GoForward, window, cx)
        }) {
            return;
        }
        self.navigated(cx);
        self.step_place(true, window, cx);
    }

    /// Shows the latest place of the back stack, or of the forward stack, and puts the place
    /// shown on the other one.
    fn step_place(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Selecting a row or clearing the selection records nothing, so the last place
        // remembered can be the one shown; a press never goes there.
        let here = self.shown_place(cx);
        // An object waited for is left too: Back or Forward returns to it once it has loaded.
        let leaving = here.clone().or_else(|| self.pending_place(cx));
        let here_filter = self
            .list
            .as_ref()
            .map_or_else(String::new, |list| list.read(cx).filter_text().to_owned());
        loop {
            let Some((place, filter)) = self.history.pop_toward(forward) else {
                return;
            };
            if here.as_ref() == Some(&place) {
                continue;
            }
            // A kind the cluster no longer serves is skipped.
            if !self.place_served(&place, cx) {
                continue;
            }
            if let Some(leaving) = leaving {
                self.history.push_leaving(forward, leaving, here_filter);
            }
            // The place stepped to must be seen: it gives the main area back from a maximized dock.
            self.dock_maximized = false;
            if place.is_overview() {
                self.show_overview(false, window, cx);
                return;
            }
            if place.is_external_secrets() {
                self.show_external_secrets(false, window, cx);
                return;
            }
            let Some(entry) = self.view_entry(place.kind.as_str(), cx) else {
                return;
            };
            self.show_kind(&entry, false, true, window, cx);
            if let Some(list) = &self.list {
                let focus = list.read(cx).focus_handle().clone();
                list.update(cx, |list, cx| {
                    list.restore_filter(&filter, window, cx);
                    match place.object {
                        Some((namespace, name)) => {
                            list.select_listed(namespace, name, place.seen, cx)
                        }
                        None => list.clear_selection(cx),
                    }
                });
                // Also when the kind was open already.
                window.focus(&focus, cx);
            }
            return;
        }
    }

    /// [`OpenObject`]: a kind the active cluster serves, and a name. While a set is open, a row
    /// that names its cluster is checked as the set's row.
    pub(super) fn check_open_object(
        &self,
        action: &OpenObject,
        cx: &App,
    ) -> Result<(), ActionError> {
        let set_row = action
            .cluster
            .as_deref()
            .filter(|_| self.sets.is_open() && !action.name.trim().is_empty());
        let Some(cluster) = set_row else {
            return self.check_open_object_alone(action, cx);
        };
        // A row of a set's screen names its member and the server it was read on. A Helm
        // release is no discovered kind, so only its member is checked.
        let why = if action.kind == HELM_RELEASES_KIND {
            self.check_set_member(cluster, action.server.as_deref(), cx)
        } else {
            self.check_set_object(action, cx)
        };
        match why {
            Some(why) => Err(ActionError::rejected::<OpenObject>(why)),
            None => Ok(()),
        }
    }

    /// [`Self::check_open_object`] by the active cluster's own rules, whatever set is open: for
    /// an object that opens once the set is left.
    pub(super) fn check_open_object_alone(
        &self,
        action: &OpenObject,
        cx: &App,
    ) -> Result<(), ActionError> {
        if action.name.trim().is_empty() {
            return Err(ActionError::rejected::<OpenObject>("empty object name"));
        }
        if action.kind == HELM_RELEASES_KIND {
            // A Helm release opens its cluster's Helm releases tab, which is no resource list:
            // only the kind lookup is skipped, never the check of the cluster and server the
            // row was listed on.
            let Some(cluster) = action.cluster.as_deref() else {
                return Err(ActionError::rejected::<OpenObject>(
                    "a Helm release names its cluster",
                ));
            };
            return self.check_listed_on::<OpenObject>(Some(cluster), action.server.as_deref(), cx);
        }
        self.check_listed_on::<OpenObject>(
            action.cluster.as_deref(),
            action.server.as_deref(),
            cx,
        )?;
        match self.nav_entry(&action.kind, cx) {
            Some(_) => Ok(()),
            None => Err(ActionError::rejected::<OpenObject>(format!(
                "the active cluster does not serve {} (or discovery has not finished)",
                action.kind
            ))),
        }
    }

    /// Opens the object's list with it selected, which shows its details. The namespace filter
    /// is left alone: when it hides the object, the list says so and the details still show.
    pub(super) fn open_object(
        &mut self,
        action: &OpenObject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_open_object(action, cx) {
            tracing::warn!("{e}");
            return;
        }
        if action.kind == HELM_RELEASES_KIND
            && let Some(cluster) = action.cluster.clone()
        {
            let show = ShowHelmReleases {
                cluster,
                namespace: action.namespace.clone(),
                name: Some(action.name.clone()),
            };
            self.show_helm_releases(&show, window, cx);
            return;
        }
        if self.sets.is_open() && action.cluster.is_some() {
            self.open_set_object(action, window, cx);
            return;
        }
        let Some(entry) = self.nav_entry(&action.kind, cx) else {
            return;
        };
        let namespace = action
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty() && entry.namespaced)
            .map(str::to_owned);
        let name = action.name.trim().to_owned();
        let shown_here = self.detail.as_ref().is_some_and(|detail| {
            let object = detail.read(cx).object();
            object.kind == entry.id && object.namespace == namespace && object.name == name
        });
        let again = action.clone();
        if !shown_here
            && self.asks_before_leaving(window, cx, move |ws, window, cx| {
                ws.open_object(&again, window, cx)
            })
        {
            return;
        }
        self.navigated(cx);
        let target = Place {
            kind: entry.id.clone(),
            object: Some((namespace.clone(), name.clone())),
            seen: None,
        };
        self.history
            .opened(entry.id.clone(), namespace.clone(), name.clone());
        self.remember_place(&target, cx);
        self.show_kind(&entry, false, true, window, cx);
        if let Some(list) = &self.list {
            let focus = list.read(cx).focus_handle().clone();
            list.update(cx, |list, cx| list.select_listed(namespace, name, None, cx));
            window.focus(&focus, cx);
        }
    }

    /// Opens the resource switcher, or closes it when it is open.
    pub(super) fn toggle_switcher(
        &mut self,
        _: &ToggleResourceSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_palette_in(Mode::Resources, window, cx);
    }

    /// What the resource switcher lists now: the active cluster and its listable kinds (the
    /// objects come later, [`Workspace::load_switcher`]), and what it was built from, to see
    /// when that changes.
    fn switcher_scope(&self, cx: &App) -> (SwitcherScope, Vec<NavEntry>, SwitcherKey) {
        if let Some(set) = self.set_switcher_scope(cx) {
            return set;
        }
        let model = self.model.read(cx);
        let discovered = self.cluster.as_ref().and_then(|c| model.discovered(c));
        let entries: Vec<NavEntry> = discovered
            .and_then(|d| d.discovery.as_ref())
            .map(|d| {
                d.navigation
                    .sections
                    .iter()
                    .flat_map(|s| s.entries.iter().cloned())
                    .collect()
            })
            .unwrap_or_default();
        let discovery_failed =
            discovered.is_some_and(|d| d.discovery.is_none() && d.error.is_some());
        let on_view = self
            .cluster
            .as_deref()
            .is_some_and(|c| model.settings.watch_mode_for(c) == WatchMode::OnView);
        let summary = self
            .cluster
            .as_ref()
            .and_then(|c| model.clusters.iter().find(|s| s.info.name == *c));
        let cluster_id = self
            .cluster
            .as_ref()
            .map(|c| (c.to_string(), summary.and_then(|s| s.info.server.clone())));
        let label = self.cluster.as_deref().map(|c| model.names().of(c));
        let key = SwitcherKey {
            cluster: cluster_id.clone(),
            label: label.clone(),
            generation: summary.map(|s| s.generation),
            kinds: entries.clone(),
            discovery_failed,
            on_view,
            set: Vec::new(),
        };
        let scope = SwitcherScope {
            cluster: label.map(SharedString::from),
            cluster_id,
            generation: summary.map(|s| s.generation),
            index: Index::new(&entries, &[]),
            loading: self.cluster.is_some() && !entries.is_empty(),
            discovery_failed,
            unreadable: false,
            on_view,
            recent: self.history.recent(),
        };
        (scope, entries, key)
    }

    /// Reads the objects in memory for `palette`, the switcher, off the UI thread. Nothing here
    /// reaches the API server: the core reads its stores without subscribing
    /// (`CoreHandle::stored_snapshots`).
    fn load_switcher(
        &mut self,
        palette: &Entity<CommandPalette>,
        entries: Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) {
        if self.sets.is_open() {
            self._switcher = self.load_set_switcher(palette, entries, cx);
            return;
        }
        let cluster = self.cluster.clone().filter(|_| !entries.is_empty());
        self._switcher = match cluster {
            Some(cluster) => {
                let stored = self.model.read(cx).core().stored_snapshots(&cluster);
                let scope = palette.read(cx).scope_generation();
                let palette = palette.downgrade();
                cx.spawn(async move |_, cx| {
                    let snapshots = stored.await;
                    let index = cx
                        .background_spawn(async move { Index::new(&entries, &snapshots) })
                        .await;
                    let _ = palette.update(cx, |p, cx| p.set_index(Arc::new(index), scope, cx));
                })
            }
            None => Task::ready(()),
        };
    }

    /// The resource switcher, from `previous`: the active cluster's kinds at once, and the
    /// objects its watches hold once read.
    pub(super) fn new_switcher(
        &mut self,
        previous: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<CommandPalette> {
        let (scope, entries, key) = self.switcher_scope(cx);
        let fallback = self.focus.clone();
        let palette = cx.new(|cx| CommandPalette::switcher(previous, fallback, scope, window, cx));
        self.load_switcher(&palette, entries, cx);
        self.switcher_key = Some(key);
        palette
    }

    /// Keeps an open switcher on what is active: when another cluster becomes active, or the
    /// active one's discovery arrives (or fails, or its watch mode changes), it lists anew,
    /// with what was typed kept. Rows of the cluster before never stay to be opened on the new
    /// one.
    pub(super) fn refresh_switcher(&mut self, cx: &mut Context<Self>) {
        let Some((palette, _)) = &self.palette else {
            return;
        };
        let palette = palette.clone();
        if palette.read(cx).mode() != Mode::Resources {
            return;
        }
        let (scope, entries, key) = self.switcher_scope(cx);
        if self.switcher_key.as_ref() == Some(&key) {
            return;
        }
        palette.update(cx, |p, cx| p.rescope(scope, cx));
        self.load_switcher(&palette, entries, cx);
        self.switcher_key = Some(key);
    }

    /// [`OpenView`](super::super::registry::OpenView) and [`OpenObject`] from the switcher name the cluster their row was listed
    /// on: refused once another cluster, or another API server, is active.
    pub(super) fn check_listed_on<A: Action>(
        &self,
        cluster: Option<&str>,
        server: Option<&str>,
        cx: &App,
    ) -> Result<(), ActionError> {
        let Some(cluster) = cluster else {
            return Ok(());
        };
        let active_server = self
            .cluster_summary(cluster, cx)
            .and_then(|c| c.info.server.as_deref());
        if self.cluster.as_deref() != Some(cluster) || active_server != server {
            return Err(ActionError::rejected::<A>(format!(
                "listed on {cluster}, which is not the active cluster any more"
            )));
        }
        Ok(())
    }
}

/// What an open switcher was built from: when it changes, the switcher lists anew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct SwitcherKey {
    pub(in crate::ui) cluster: Option<(String, Option<String>)>,
    /// What the active cluster is called: a custom name can change while the switcher is open.
    pub(in crate::ui) label: Option<String>,
    /// The active context's slot: one that started over (re-pointed and put back between reads,
    /// so name, server and kinds match again) has other objects, and the index is rebuilt.
    pub(in crate::ui) generation: Option<u64>,
    /// The entries used to build the search index, including their discovery aliases.
    pub(in crate::ui) kinds: Vec<NavEntry>,
    pub(in crate::ui) discovery_failed: bool,
    pub(in crate::ui) on_view: bool,
    /// The open set's members that can be read, each with its slot; empty without a set.
    pub(in crate::ui) set: Vec<(Member, Option<u64>)>,
}

#[cfg(test)]
mod tests {
    use flint_core::KindId;

    use super::{HISTORY, History, Place};

    fn place(kind: &str, name: Option<&str>) -> Place {
        Place {
            kind: KindId::new("", kind),
            object: name.map(|n| (Some("demo".to_owned()), n.to_owned())),
            seen: None,
        }
    }

    // covers UP-33: Go Back returns to the places shown, latest first, each once.
    #[test]
    fn history_goes_back_latest_first_without_repeats() {
        let mut history = History::default();
        assert!(history.is_empty());
        history.push(place("pods", None), String::new());
        history.push(place("pods", Some("web")), String::new());
        assert_eq!(history.places().count(), 2);
        history.push(place("pods", Some("web")), String::new());
        history.push(place("services", None), String::new());
        let mut popped = || history.pop().map(|(place, _)| place);
        assert_eq!(popped(), Some(place("services", None)));
        assert_eq!(popped(), Some(place("pods", Some("web"))));
        assert_eq!(popped(), Some(place("pods", None)));
        assert_eq!(popped(), None);
        history.push(place("pods", None), String::new());
        history.clear();
        assert!(history.is_empty());
    }

    // covers #415: a place remembered twice in a row keeps the filter it was left with last.
    #[test]
    fn history_keeps_the_newest_filter_of_a_repeated_place() {
        let mut history = History::default();
        history.push(place("pods", None), "web".to_owned());
        history.push(place("pods", None), "api".to_owned());
        assert_eq!(history.pop(), Some((place("pods", None), "api".to_owned())));
        assert_eq!(history.pop(), None);
    }

    #[test]
    fn history_keeps_the_latest_places() {
        let mut history = History::default();
        for i in 0..HISTORY + 5 {
            history.push(place(&format!("kind{i}"), None), String::new());
        }
        let mut count = 0;
        let mut last = None;
        while let Some((p, _)) = history.pop() {
            count += 1;
            last = Some(p);
        }
        assert_eq!(count, HISTORY);
        assert_eq!(last, Some(place("kind5", None)));
    }
}
