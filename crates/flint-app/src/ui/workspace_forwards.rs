//! The workspace's port-forward actions: Forward Port on the selected pod or service, the panel,
//! and its Start, Stop and Open in Browser. Each refuses, saying why, under the same checks as a
//! shell; the core's gate decides again ([`flint_core::port_forward`]).

use flint_core::ClusterId;
use flint_core::handle::{AdmittedMember, SlotBinding};
use flint_core::keep_watching::KeepWatching;
use gpui_kit::*;

use super::super::confirm;
use super::super::dock::{DockTab, TabKey};
use super::super::dock_model;
use super::super::port_forward_view::{self, FormBinding, FormTarget, PortForwardsView};
use super::super::registry::{
    ForwardPort, OpenForwardedPort, RestartPortForward, ShowPortForwards, StartPortForward,
    StopAllPortForwards, StopPortForward,
};
use super::Workspace;

/// A move that may end running port forwards, described as the core decides it
/// (`sync_forwards` in flint-core): a forward ends when its cluster is disconnected or stops
/// being kept watching, and one on a cluster not kept watching ends when the selected cluster
/// changes or the running set it was in leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ForwardMove {
    /// What the question and an ended row call it, lowercase: `switching to "prod"`.
    pub doing: String,
    /// The cluster selected after it.
    pub active: Option<String>,
    /// The running set's members after it, when it changes them: none when it closes the set.
    pub members: Option<Vec<String>>,
    /// A cluster whose forwards all end, kept watching or not.
    pub ends: Option<String>,
}

/// The question before a [`ForwardMove`] ends forwards: its title, OK button and description id.
pub(in crate::ui) struct ForwardQuestion {
    pub title: &'static str,
    pub ok: &'static str,
    pub id: &'static str,
}

/// The question before a switch of cluster.
pub(in crate::ui) const SWITCH_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Switch cluster?",
    ok: "Switch",
    id: "switch-cluster-description",
};

/// The question before no longer keeping a cluster watched.
pub(in crate::ui) const STOP_WATCHING_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Stop watching?",
    ok: "Stop Watching",
    id: "stop-watching-description",
};

/// The question before leaving a cluster set.
pub(in crate::ui) const LEAVE_SET_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Leave the cluster set?",
    ok: "Leave Set",
    id: "leave-set-forwards-description",
};

/// `doing` with a capital first letter, to start the question's sentence.
fn capitalized(doing: &str) -> String {
    let mut chars = doing.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Before an alert click selects `context` (#1086): asks in the window whose port forwards that
/// would end, naming them, and runs `then` once confirmed. Enter cancels. Returns whether it
/// asked; when it did not, nothing ends and the caller goes ahead itself.
pub(in crate::ui) fn asks_before_alert_switch(
    context: &str,
    cx: &mut App,
    then: impl Fn(&mut App) + 'static,
) -> bool {
    // One main window at most ([`super::super::background::show_window`]).
    let Some(handle) = cx.windows().first().copied() else {
        return false;
    };
    let context = context.to_owned();
    handle
        .update(cx, |_, window, cx| {
            let Some(workspace) = super::super::closing::workspace(window, cx) else {
                return false;
            };
            workspace.update(cx, |ws, cx| {
                // Opening the alert then leaves an open set, as a problem's click does, so the
                // question is asked here once ([`Workspace::open_alert_object`] asks no other).
                let mv = ws.switch_move(&context, ws.sets.is_open());
                let groups = ws.forwards_ended(&mv, cx);
                if groups.is_empty() {
                    ws.expect_forward_ends(&mv, cx);
                    return false;
                }
                let then = std::rc::Rc::new(then);
                ws.ask_ending_forwards(
                    mv,
                    groups,
                    &SWITCH_QUESTION,
                    window,
                    cx,
                    move |_, _, cx| {
                        // Outside the workspace's update: the activation reads other entities.
                        let then = then.clone();
                        cx.defer(move |cx| then(cx));
                    },
                );
                true
            })
        })
        .unwrap_or(false)
}

impl Workspace {
    /// Selecting `target`, leaving the open set too if `leaves_set`.
    pub(in crate::ui) fn switch_move(&self, target: &str, leaves_set: bool) -> ForwardMove {
        ForwardMove {
            doing: format!("switching to {target:?}"),
            active: Some(target.to_owned()),
            members: leaves_set.then(Vec::new),
            ends: None,
        }
    }

    /// Leaving the open set for the selected cluster's own view.
    pub(in crate::ui) fn leave_set_move(&self) -> ForwardMove {
        ForwardMove {
            doing: "leaving the cluster set".to_owned(),
            active: self.cluster.clone(),
            members: Some(Vec::new()),
            ends: None,
        }
    }

    /// Opening a set of `contexts` in place of the one open, if any.
    pub(in crate::ui) fn open_set_move(&self, contexts: Vec<String>) -> ForwardMove {
        ForwardMove {
            doing: "opening another cluster set".to_owned(),
            active: self.cluster.clone(),
            members: Some(contexts),
            ends: None,
        }
    }

    /// Disconnecting `cluster`, which also deselects it when selected.
    pub(in crate::ui) fn disconnect_move(&self, cluster: &str) -> ForwardMove {
        ForwardMove {
            doing: format!("disconnecting {cluster:?}"),
            active: self.cluster.clone().filter(|active| active != cluster),
            members: None,
            ends: Some(cluster.to_owned()),
        }
    }

    /// No longer keeping `cluster` watched: a forward that lived while it was kept ends with it,
    /// selected or not.
    pub(in crate::ui) fn stop_watching_move(&self, cluster: &str) -> ForwardMove {
        ForwardMove {
            doing: format!("no longer keeping {cluster:?} watched"),
            active: self.cluster.clone(),
            members: None,
            ends: Some(cluster.to_owned()),
        }
    }

    /// Whether `mv` ends the forwards on `cluster`.
    fn move_ends(&self, mv: &ForwardMove, cluster: &str, cx: &App) -> bool {
        if mv.ends.as_deref() == Some(cluster) {
            return true;
        }
        let kept = self
            .model
            .read(cx)
            .keep_watching(cluster)
            .is_some_and(|view| view.status == KeepWatching::Watching);
        if kept {
            return false;
        }
        // The core ends every forward of a cluster not kept watching when the selection
        // changes, a first selection too, also those on other members of an open set.
        let switched = self.cluster != mv.active;
        let left_set = mv.members.as_ref().is_some_and(|members| {
            self.sets.has_member(Some(cluster))
                && !members.iter().any(|m| m == cluster)
                && mv.active.as_deref() != Some(cluster)
        });
        switched || left_set
    }

    /// The running forwards `mv` would end, by cluster, as the question names them.
    pub(in crate::ui) fn forwards_ended(
        &self,
        mv: &ForwardMove,
        cx: &App,
    ) -> Vec<(String, Vec<String>)> {
        self.dock
            .read(cx)
            .forward_groups(None, cx)
            .into_iter()
            .filter(|(cluster, _)| self.move_ends(mv, cluster, cx))
            .collect()
    }

    /// Tells each forwards tab whether `mv`, going ahead now, ends its running forwards, so a
    /// row the core then stops says what stopped it.
    pub(in crate::ui) fn expect_forward_ends(&self, mv: &ForwardMove, cx: &mut App) {
        for view in self.forward_views(cx) {
            let cluster = view.read(cx).tab_cluster().to_string();
            let doing = self
                .move_ends(mv, &cluster, cx)
                .then_some(mv.doing.as_str());
            view.update(cx, |view, cx| {
                view.expect_end(doing);
                cx.notify();
            });
        }
    }

    /// Asks before `mv` ends running port forwards, naming each by cluster; Enter cancels. With
    /// nothing to end it runs `then` at once, else once confirmed. Returns whether it asked (or
    /// found another question open, which this one waits behind): the caller then stops.
    pub(in crate::ui) fn asks_before_ending_forwards(
        &mut self,
        mv: ForwardMove,
        question: &ForwardQuestion,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> bool {
        let groups = self.forwards_ended(&mv, cx);
        if groups.is_empty() {
            self.expect_forward_ends(&mv, cx);
            then(self, window, cx);
            return false;
        }
        self.ask_ending_forwards(mv, groups, question, window, cx, then);
        true
    }

    /// Opens the question for `mv` ending the forwards `groups` lists, unless another question is
    /// open. Confirming runs `then`.
    fn ask_ending_forwards(
        &mut self,
        mv: ForwardMove,
        groups: Vec<(String, Vec<String>)>,
        question: &ForwardQuestion,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if confirm::any_open(window, cx) {
            return;
        }
        let dialog = port_forward_view::ending_dialog(
            question.title,
            &capitalized(&mv.doing),
            question.ok,
            question.id,
            &groups,
        );
        let view = cx.weak_entity();
        confirm::open(window, cx, dialog, move |window, cx| {
            let _ = view.update(cx, |ws, cx| {
                ws.expect_forward_ends(&mv, cx);
                then(ws, window, cx);
            });
        });
    }

    /// Every forwards tab's view.
    fn forward_views(&self, cx: &App) -> Vec<Entity<PortForwardsView>> {
        self.dock.read(cx).forward_views().cloned().collect()
    }

    /// The view holding forward `id`.
    fn forward_view(&self, id: u64, cx: &App) -> Option<Entity<PortForwardsView>> {
        self.forward_views(cx)
            .into_iter()
            .find(|view| view.read(cx).has_row(id))
    }

    /// Stops every forward in this window.
    pub(super) fn stop_forwards(&mut self, cx: &mut Context<Self>) {
        for view in self.forward_views(cx) {
            view.update(cx, |view, cx| view.stop_all(cx));
        }
    }

    /// How many forwards in this window have not ended: what closing it would stop.
    pub fn running_forwards(&self, cx: &App) -> usize {
        self.forward_views(cx)
            .iter()
            .map(|view| view.read(cx).running())
            .sum()
    }

    pub(super) fn any_forward_running(&self, cx: &App) -> bool {
        self.forward_views(cx)
            .iter()
            .any(|view| view.read(cx).has_running())
    }

    pub(super) fn has_forward(&self, id: u64, cx: &App) -> bool {
        self.forward_view(id, cx).is_some()
    }

    pub(super) fn forward_url(&self, id: u64, cx: &App) -> Option<String> {
        self.forward_view(id, cx)?.read(cx).url(id)
    }

    /// The forwards tab shown, when its form has a target.
    pub(super) fn can_start_forward(&self, cx: &App) -> bool {
        self.dock
            .read(cx)
            .active_forwards()
            .is_some_and(|view| view.read(cx).can_start())
    }

    /// Why `cluster` takes no new forward now, if so.
    fn forward_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        if let Some(reason) = self.sessions_blocked(cluster, cx) {
            return Some(reason);
        }
        if self.is_protected(cluster, cx) {
            let shown = self.cluster_names(cx).exact(cluster);
            return Some(super::protected_reason(&shown));
        }
        if let Err(why) = self.session_member(cluster, cx) {
            return Some(why);
        }
        self.writes_paused_why(cluster, cx)
    }

    /// The connection a forward on `cluster`, admitted as `member` if in a set, starts through
    /// now: what its row keeps, and what Restart compares with.
    pub(in crate::ui) fn forward_binding(
        &self,
        cluster: &str,
        member: Option<AdmittedMember>,
        cx: &App,
    ) -> FormBinding {
        FormBinding {
            core: self.session_core(member.as_ref(), cx),
            server: match &member {
                Some(member) => Some(member.server().to_owned()),
                None => self.shown_server(cluster, cx),
            },
            on: self.slot_on(cluster, cx),
            member,
        }
    }

    /// Why a forward started on `binding` does not start again on `cluster`: the context was
    /// re-pointed or otherwise changed since (another user, say), so the same name may reach
    /// another cluster or identity. `None` while it is still on the server, slot and definition
    /// the forward started on.
    fn forward_restart_moved(
        &self,
        cluster: &str,
        binding: &FormBinding,
        member: Option<&AdmittedMember>,
        cx: &App,
    ) -> Option<String> {
        let now = match member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(cluster, cx),
        };
        let normal = |s: &Option<String>| s.as_deref().map(dock_model::normalize_server);
        if normal(&binding.server) != normal(&now) {
            return Some(dock_model::forward_restart_server_changed(
                cluster,
                binding.server.as_deref(),
                now.as_deref(),
            ));
        }
        let on = self.slot_on(cluster, cx);
        (on.is_none() || on != binding.on)
            .then(|| dock_model::forward_restart_context_changed(cluster, now.as_deref()))
    }

    /// The slot and definition `cluster` is on now, as the cluster list shows it.
    fn slot_on(&self, cluster: &str, cx: &App) -> Option<SlotBinding> {
        self.cluster_summary(cluster, cx).map(|c| SlotBinding {
            generation: c.generation,
            definition: c.definition,
        })
    }

    /// Opens (or shows) `cluster`'s forwards tab.
    fn open_forwards(
        &mut self,
        cluster: ClusterId,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PortForwardsView>> {
        let member = self.session_member(&cluster, cx).ok()?;
        let key = TabKey::Forwards(cluster.clone());
        let tab_cluster = self.tab_cluster(&key, cx);
        let id = self.open_tab(
            key,
            tab_cluster,
            move |window, cx| {
                DockTab::Forwards(cx.new(|cx| PortForwardsView::new(cluster, window, cx)))
            },
            focus,
            window,
            cx,
        );
        self.sets.keep_tab_pin(id, member);
        match self.dock.read(cx).tab(id) {
            Some(DockTab::Forwards(view)) => Some(view.clone()),
            _ => None,
        }
    }

    /// Forward Port: the panel, its form on the selected pod or service.
    pub(super) fn forward_port(
        &mut self,
        _: &ForwardPort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.detail_view() else {
            return;
        };
        let (cluster, target, uid, checked) = {
            let detail = detail.read(cx);
            (
                detail.object().cluster.clone(),
                detail.forward_target(),
                detail.forward_uid(),
                detail.forward_check::<ForwardPort>(),
            )
        };
        if let Err(e) = checked {
            let why = super::super::detail::reason(&e);
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let Some((namespace, target, ports)) = target else {
            return;
        };
        let member = match self.session_member(&cluster, cx) {
            Ok(member) => member,
            Err(why) => {
                self.refuse(port_forward_view::refused(&why), cx);
                return;
            }
        };
        let binding = self.forward_binding(&cluster, member, cx);
        if let Some(view) = self.open_forwards(cluster, true, window, cx) {
            let form = FormTarget {
                namespace,
                target,
                uid,
                ports,
            };
            view.update(cx, |view, cx| view.set_target(form, binding, window, cx));
        }
    }

    /// Show Port Forwards: the active cluster's panel.
    pub(super) fn show_port_forwards(
        &mut self,
        _: &ShowPortForwards,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(cluster) = self.cluster.clone() {
            self.open_forwards(cluster, true, window, cx);
        }
    }

    pub(super) fn start_port_forward(
        &mut self,
        _: &StartPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.dock.read(cx).active_forwards().cloned() else {
            return;
        };
        let cluster = view.read(cx).tab_cluster().clone();
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        // The set around this cluster changed since its target was selected.
        let member = self.session_member(&cluster, cx).ok().flatten();
        if !view.read(cx).form_bound_to(member.as_ref()) {
            view.update(cx, |view, cx| view.clear_form(cx));
            let why = "its cluster's connection changed; select the target again";
            self.refuse(port_forward_view::refused(why), cx);
            return;
        }
        view.update(cx, |view, cx| view.start(window, cx));
    }

    pub(super) fn stop_port_forward(
        &mut self,
        action: &StopPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.forward_view(action.id, cx) {
            view.update(cx, |view, cx| view.stop(action.id, window, cx));
        }
    }

    /// Stop All Port Forwards: names the running forwards by cluster and asks first. Enter
    /// cancels.
    pub(super) fn stop_all_port_forwards(
        &mut self,
        _: &StopAllPortForwards,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.dock.read(cx).forward_groups(None, cx);
        if groups.is_empty() {
            return;
        }
        if confirm::any_open(window, cx) {
            return;
        }
        let dialog = port_forward_view::ending_dialog(
            "Stop all port forwards?",
            "Stop All Port Forwards",
            "Stop Forwards",
            "stop-all-forwards-description",
            &groups,
        );
        let view = cx.weak_entity();
        confirm::open(window, cx, dialog, move |_, cx| {
            let _ = view.update(cx, |ws, cx| ws.stop_forwards(cx));
        });
    }

    /// Whether forward `id` ended and can start again.
    pub(super) fn can_restart_forward(&self, id: u64, cx: &App) -> bool {
        self.forward_view(id, cx)
            .is_some_and(|view| view.read(cx).can_restart_row(id))
    }

    /// Restart: starts an ended forward again under the checks a new one takes.
    pub(super) fn restart_port_forward(
        &mut self,
        action: &RestartPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.forward_view(action.id, cx) else {
            return;
        };
        let cluster = view.read(cx).tab_cluster().clone();
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let member = self.session_member(&cluster, cx).ok().flatten();
        let id = action.id;
        // A forward starts again only on the cluster it started on: a context re-pointed since
        // (another server, or moved and back) may reach another cluster under the same name.
        // Refused here, before anything reaches either server.
        let Some(binding) = view.read(cx).row_binding(id).cloned() else {
            return;
        };
        if let Some(why) = self.forward_restart_moved(&cluster, &binding, member.as_ref(), cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let restarted = view.update(cx, |view, cx| view.restart(id, member.as_ref(), window, cx));
        if let Err(why) = restarted {
            self.refuse(port_forward_view::refused(&why), cx);
        }
    }

    pub(super) fn open_forwarded_port(
        &mut self,
        action: &OpenForwardedPort,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(url) = self.forward_url(action.id, cx) {
            cx.open_url(&url);
        }
    }
}

#[cfg(test)]
#[path = "workspace_forwards_tests.rs"]
mod tests;
