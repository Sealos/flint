//! Hosts the External Secrets screen (#941, ADR-0023): opens it from the navigation on clusters
//! that serve the operator's kinds, pinned to the definition it opens on, keeps it in step with
//! the connection, discovery and what the main area shows, and closes it when the cluster stops
//! serving the kinds.

// module-tests: external_secrets_tests.rs

use flint_core::external_secrets::{self, Detection, EsoKinds};
use flint_core::{ClusterDiscovery, ConnectionState};
use gpui_kit::*;

use super::super::external_secrets::ExternalSecretsView;
use super::super::focus::release_unfocused_input;
use super::keys::Place;
use super::{Workspace, connection_stopped};

impl Workspace {
    /// The kinds the active cluster serves, when discovery says it serves any.
    fn external_secrets_kinds(&self, cx: &App) -> Option<EsoKinds> {
        let model = self.model.read(cx);
        let cluster = model.active.as_ref()?;
        let discovery = model.discovered(cluster)?.discovery.as_ref()?;
        match external_secrets::detect(discovery) {
            Detection::Served(kinds) => Some(kinds),
            Detection::NotServed | Detection::Unknown => None,
        }
    }

    /// Whether the External Secrets screen can open: a cluster serving the kinds is active, and
    /// no set is.
    pub(in crate::ui) fn can_open_external_secrets(&self, cx: &App) -> bool {
        if self.sets.is_open() {
            return self.set_serves_external_secrets(cx);
        }
        self.cluster.is_some() && self.external_secrets_kinds(cx).is_some()
    }

    /// The navigation's External Secrets entry. Go Back returns to what was shown before.
    pub(in crate::ui) fn open_external_secrets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_external_secrets(true, window, cx);
    }

    /// Shows the screen; `remember` puts the place shown before on Go Back's history (Go Back
    /// and Go Forward keep the history themselves).
    pub(in crate::ui) fn show_external_secrets(
        &mut self,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_open_external_secrets(cx) {
            return;
        }
        if self.sets.is_open() {
            self.show_set_external_secrets(window, cx);
            return;
        }
        let (Some(cluster), Some(kinds)) = (self.cluster.clone(), self.external_secrets_kinds(cx))
        else {
            return;
        };
        // Even over Home: it comes to the front.
        self.leave_home();
        if let Some(view) = &self.external_secrets {
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.show_external_secrets(remember, window, cx)
        }) {
            return;
        }
        let model = self.model.read(cx);
        let Some(active) = model.active_cluster() else {
            return;
        };
        // Every read stays on the definition the screen opens on.
        let pin = active.read_pin();
        let slot = active.slot_binding();
        let connected = matches!(active.state, ConnectionState::Connected(_));
        let core = model.core().clone();
        self.navigated(cx);
        if remember {
            self.remember_place(&Place::external_secrets(), cx);
        }
        self.close_list(cx);
        // A refresh from the screen is bound to the connection it opens on, its credentials too.
        let guard = self.connection_guard(&cluster, cx);
        let view = cx.new(|cx| {
            let mut view = ExternalSecretsView::new(core, cluster, pin, kinds, connected, cx);
            if let Some(guard) = guard {
                view.bind_refresh(slot, guard);
            }
            view
        });
        let focus = view.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        self.external_secrets = Some(view);
        self.nav
            .update(cx, |nav, cx| nav.set_external_secrets_open(true, cx));
        cx.notify();
    }

    /// Shows or hides what is behind the root cause `row` on the open screen.
    pub(in crate::ui) fn toggle_external_secrets(&mut self, row: &str, cx: &mut Context<Self>) {
        if let Some(view) = self.set_external_secrets() {
            view.update(cx, |view, cx| view.toggle_group(row, cx));
        } else if let Some(view) = &self.external_secrets {
            view.update(cx, |view, cx| view.toggle_group(row, cx));
        }
    }

    /// Draws more of `list` on the open screen.
    pub(in crate::ui) fn show_more_external_secrets(&mut self, list: &str, cx: &mut Context<Self>) {
        if let Some(view) = self.set_external_secrets() {
            view.update(cx, |view, cx| view.show_more(list, cx));
        } else if let Some(view) = &self.external_secrets {
            view.update(cx, |view, cx| view.show_more(list, cx));
        }
    }

    /// Closes the screen, when it is open.
    pub(in crate::ui) fn close_external_secrets(&mut self, cx: &mut Context<Self>) {
        if self.external_secrets.take().is_some() {
            self.nav
                .update(cx, |nav, cx| nav.set_external_secrets_open(false, cx));
        }
    }

    /// Keeps the open screen in step with the connection and with what the cluster serves: it
    /// reads the kinds at the versions discovery serves now, and closes, on to the overview,
    /// once discovery says the kinds are gone. A discovery that cannot vouch for the operator's
    /// group says nothing yet, so the screen stays as it is.
    pub(in crate::ui) fn follow_external_secrets(
        &mut self,
        discovery: Option<&ClusterDiscovery>,
        connected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.external_secrets.clone() else {
            return;
        };
        let detected = discovery.map(external_secrets::detect);
        if matches!(detected, Some(Detection::NotServed)) {
            self.close_external_secrets(cx);
            self.open_default_overview(window, cx);
            return;
        }
        view.update(cx, |view, cx| {
            if let Some(Detection::Served(kinds)) = detected {
                view.set_kinds(kinds);
            }
            view.set_connected(connected, cx);
        });
    }

    /// The screen's focus, while the main area of the active cluster draws it.
    pub(in crate::ui) fn external_secrets_focus(&self, cx: &App) -> Option<FocusHandle> {
        let view = self.external_secrets.as_ref()?;
        let model = self.model.read(cx);
        let cluster = model.active_cluster()?;
        let drawn = !self.sets.is_open() && !connection_stopped(&model.coverage(cluster));
        drawn.then(|| view.read(cx).focus_handle(cx))
    }

    /// The screens that show clusters now, each with its cluster: the active cluster's, or that of
    /// each member the open set's screen counts.
    pub(super) fn shown_screens(&self, cx: &App) -> Vec<(String, Entity<ExternalSecretsView>)> {
        if self.sets.is_open() {
            return self
                .set_external_secrets()
                .map_or_else(Vec::new, |view| view.read(cx).counted_views(cx));
        }
        self.external_secrets
            .iter()
            .map(|view| (view.read(cx).scope().0.to_owned(), view.clone()))
            .collect()
    }

    /// Whether an External Secrets screen, the active cluster's or the open set's, is what the
    /// header is about: it lists every namespace, whatever the namespace filter says.
    pub(in crate::ui) fn external_secrets_open(&self) -> bool {
        if self.sets.is_open() {
            self.set_external_secrets().is_some()
        } else {
            self.external_secrets.is_some()
        }
    }

    /// Tells the open screen whether the main area shows it, so it reads only while it does, and
    /// why its refreshes are off. Called as the workspace draws.
    pub(in crate::ui) fn external_secrets_follow_main(&mut self, cx: &mut Context<Self>) {
        let main_shown = !self.home_shown(cx) && !self.settings_page.open && !self.dock_maximized;
        self.set_external_secrets_follow_main(main_shown, cx);
        let Some(view) = self.external_secrets.clone() else {
            return;
        };
        let shown = !self.home_shown(cx)
            && !self.sets.is_open()
            && !self.settings_page.open
            && !self.dock_maximized;
        let cluster = self.cluster.clone();
        let read_only = cluster.and_then(|cluster| self.refresh_blocked(&cluster, cx));
        let under_way = {
            let (cluster, server) = view.read(cx).scope();
            self.refreshes_under_way(cluster, server)
        };
        view.update(cx, |view, cx| {
            view.set_read_only(read_only);
            view.set_under_way(under_way);
            view.set_shown(shown, cx);
        });
    }
}

#[cfg(test)]
impl Workspace {
    pub(in crate::ui) fn external_secrets_view(&self) -> Option<Entity<ExternalSecretsView>> {
        self.external_secrets.clone()
    }
}
