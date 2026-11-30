//! Hosts the External Secrets screen (#941, ADR-0023): opens it from the navigation on clusters
//! that serve the operator's kinds, keeps it in step with the connection, and closes it when the
//! cluster stops serving them.

// module-tests: external_secrets_tests.rs

use flint_core::external_secrets::{self, Detection, EsoKinds};
use flint_core::{ClusterDiscovery, ConnectionState};
use gpui_kit::*;

use super::super::external_secrets::ExternalSecretsView;
use super::super::focus::release_unfocused_input;
use super::Workspace;

impl Workspace {
    /// The kinds the active cluster serves, when it serves any.
    fn external_secrets_kinds(&self, cx: &App) -> Option<EsoKinds> {
        let model = self.model.read(cx);
        let cluster = model.active.as_ref()?;
        let discovery = model.discovered(cluster)?.discovery.as_ref()?;
        match external_secrets::detect(discovery) {
            Detection::Served(kinds) => Some(kinds),
            Detection::NotServed | Detection::Unknown => None,
        }
    }

    /// Whether the External Secrets screen can open: a cluster is active, and no set is.
    pub(in crate::ui) fn can_open_external_secrets(&self, cx: &App) -> bool {
        self.cluster.is_some() && !self.sets.is_open() && self.external_secrets_kinds(cx).is_some()
    }

    /// The navigation's External Secrets entry.
    pub(in crate::ui) fn open_external_secrets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(cluster), Some(kinds)) = (self.cluster.clone(), self.external_secrets_kinds(cx))
        else {
            return;
        };
        if self.sets.is_open() {
            return;
        }
        // Even over Home: it comes to the front.
        self.leave_home();
        if let Some(view) = &self.external_secrets {
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        if self.asks_before_leaving(window, cx, |ws, window, cx| {
            ws.open_external_secrets(window, cx)
        }) {
            return;
        }
        self.navigated(cx);
        self.close_list(cx);
        let model = self.model.read(cx);
        let core = model.core().clone();
        let server = model
            .active_cluster()
            .and_then(|active| active.info.server.clone());
        let connected = model
            .active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Connected(_)));
        let view = cx.new(|cx| {
            let mut view = ExternalSecretsView::new(core, cluster, server, kinds, cx);
            view.set_connected(connected, cx);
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

    /// Closes the screen, when it is open.
    pub(in crate::ui) fn close_external_secrets(&mut self, cx: &mut Context<Self>) {
        if self.external_secrets.take().is_some() {
            self.nav
                .update(cx, |nav, cx| nav.set_external_secrets_open(false, cx));
        }
    }

    /// Keeps the open screen in step with the connection and with what the cluster serves: it
    /// closes, on to the overview, once discovery says the operator's kinds are gone.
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
        if discovery.is_some_and(|d| matches!(external_secrets::detect(d), Detection::NotServed)) {
            self.close_external_secrets(cx);
            self.open_default_overview(window, cx);
            return;
        }
        view.update(cx, |view, cx| view.set_connected(connected, cx));
    }
}

#[cfg(test)]
impl Workspace {
    pub(in crate::ui) fn external_secrets_view(&self) -> Option<Entity<ExternalSecretsView>> {
        self.external_secrets.clone()
    }
}
