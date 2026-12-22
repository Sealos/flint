//! Disconnect: the row menu's and the palette's way to leave a cluster. The core stops what it
//! runs for the cluster and ends its log streams; the shells are ended here, after asking. A
//! cluster whose saved Keep Watching is on stays watched in the background, and both the
//! confirmation and the note say so.

use flint_core::ConnectionState;
use flint_core::keep_watching::{KeepWatchView, KeepWatching};
use gpui_kit::*;

use super::super::confirm::{self, DialogText};
use super::super::dock_model::LiveSessions;
use super::super::port_forward_view;
use super::super::registry::{ActionError, DisconnectCluster};
use super::Workspace;
use super::forwards::{ANOTHER_QUESTION_OPEN, Confirmed};

/// What a shell's tab says once its cluster was disconnected.
const SHELL_ENDED: &str = "Disconnected from this cluster. Select it to connect again.";

/// Whether a disconnect leaves the cluster `view` describes watched in the background: its saved
/// Keep Watching is on and the session does not keep it off. A choice for the session to keep
/// it on ends with the disconnect, and the saved one goes on.
pub(super) fn stays_watched(view: Option<&KeepWatchView>) -> bool {
    view.is_some_and(|view| view.saved && view.session != Some(false))
}

/// What a disconnect leaves of `name`: watched in the background (`watched`), or nothing.
fn what_stays(name: &str, watched: bool) -> String {
    if watched {
        format!(
            "Keep Watching stays on for {name} in the background. \
             Choose Stop Watching to stop that."
        )
    } else {
        format!("{name} stays disconnected until you select it again.")
    }
}

/// The confirmation for ending `live` sessions (when any) and the port forwards `forwards`
/// lists (when any) by disconnecting `name`, which stays watched in the background if
/// `watched`.
fn confirm_dialog(name: &str, live: LiveSessions, forwards: &str, watched: bool) -> DialogText {
    let (verb, output, back) = match live.total() {
        1 => ("ends", "Its", "it does not come back by itself"),
        _ => ("end", "Their", "they do not come back by themselves"),
    };
    let mut text = String::new();
    if !live.is_empty() {
        text.push_str(&format!(
            "{} on this cluster {verb} now. {output} output stays in the dock, and {back}.{} ",
            live.described(),
            live.shells_leave(),
        ));
    }
    if !forwards.is_empty() {
        text.push_str(&format!("These port forwards stop now, {forwards}. "));
    }
    text.push_str(&what_stays(name, watched));
    DialogText {
        title: format!("Disconnect {name}?"),
        text,
        ok: "Disconnect".into(),
        cancel: "Cancel".into(),
        id: "disconnect-cluster-description",
        // Ending a shell takes the button: Enter cancels.
        default_cancel: true,
    }
}

/// What the workspace says once `name` is disconnected, which stays watched in the background if
/// `watched`.
fn done_note(name: &str, live: LiveSessions, watched: bool) -> String {
    let done = if live.is_empty() {
        format!("Disconnected {name}.")
    } else {
        format!(
            "Disconnected {name} and closed {}. The output stays in the dock.{}",
            live.described(),
            live.shells_leave()
        )
    };
    if watched {
        format!(
            "{done} {} Select it to connect again.",
            what_stays(name, true)
        )
    } else {
        format!("{done} Select it to connect again.")
    }
}

impl Workspace {
    /// Whether Flint runs anything for `cluster` that a disconnect would stop.
    pub(in crate::ui) fn can_disconnect(&self, cluster: &str, cx: &App) -> bool {
        let model = self.model.read(cx);
        let Some(summary) = self.cluster_summary(cluster, cx) else {
            return false;
        };
        !matches!(summary.state, ConnectionState::Disconnected)
            || model.active.as_deref() == Some(cluster)
            || (self.sets.has_member(Some(cluster)) && !self.sets.member_disconnected(cluster))
            // A cluster watched by its saved choice alone stays watched: nothing of it to stop.
            || model.keep_watching(cluster).is_some_and(|view| {
                view.status != KeepWatching::Off && !stays_watched(Some(view))
            })
            || !self.dock.read(cx).live_sessions_on(cluster, cx).is_empty()
    }

    pub(super) fn check_disconnect(&self, cluster: &str, cx: &App) -> Result<(), ActionError> {
        if self.sets.is_opening() {
            return Err(ActionError::rejected::<DisconnectCluster>(
                "a cluster set is opening",
            ));
        }
        if !self.can_disconnect(cluster, cx) {
            return Err(ActionError::rejected::<DisconnectCluster>(format!(
                "{cluster} is not connected"
            )));
        }
        Ok(())
    }

    /// Disconnects at once, unless that would end a live shell or a port forward (those of a
    /// cluster that stays watched survive): then it asks first.
    pub(super) fn ask_disconnect(
        &mut self,
        action: &DisconnectCluster,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_disconnect_confirmed(&action.cluster, None, window, cx);
    }

    /// [`Self::ask_disconnect`], again after its question was confirmed with `confirmed`: it
    /// disconnects unless more forwards would end by then, which asks again.
    fn ask_disconnect_confirmed(
        &mut self,
        cluster: &str,
        confirmed: Option<&Confirmed>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_disconnect(cluster, cx) {
            tracing::warn!("{e}");
            return;
        }
        self.navigated(cx);
        let cluster = cluster.to_owned();
        let live = self.dock.read(cx).live_sessions_on(&cluster, cx);
        let watched = stays_watched(self.model.read(cx).keep_watching(&cluster));
        // A watched cluster's forwards end too: only its background watch stays. Disconnecting
        // the selected cluster also ends those of every other cluster not kept watching, an
        // open set's other members' among them.
        let mv = self.disconnect_move(&cluster);
        let none = Confirmed::none();
        let ends = self.unconfirmed_ends(&mv, confirmed.unwrap_or(&none), cx);
        // Asked once already: its shells were named then, and only more forwards ask again.
        let asks = ends.is_some() || (confirmed.is_none() && live.shells > 0);
        if !asks {
            self.expect_forward_ends(&mv, cx);
            self.disconnect(&cluster, cx);
            return;
        }
        if confirm::any_open(window, cx) {
            self.refuse(ANOTHER_QUESTION_OPEN.to_owned(), cx);
            return;
        }
        let (groups, named) = ends.unwrap_or_else(|| (Vec::new(), Confirmed::none()));
        let name = self.cluster_names(cx).exact(&cluster);
        let view = cx.weak_entity();
        let dialog = confirm_dialog(
            &name,
            live,
            &port_forward_view::describe_forwards(&groups),
            watched,
        );
        let mut contexts: Vec<String> = groups.iter().map(|(named, _)| named.clone()).collect();
        contexts.push(cluster.clone());
        let marks = self.running_marks(contexts);
        confirm::open_marked(window, cx, dialog, marks, move |window, cx| {
            let (cluster, named) = (cluster.clone(), named.clone());
            let _ = view.update(cx, |_, cx| {
                cx.defer_in(window, move |ws, window, cx| {
                    ws.ask_disconnect_confirmed(&cluster, Some(&named), window, cx);
                });
            });
        });
    }

    fn disconnect(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let name = self.cluster_names(cx).exact(cluster);
        // Read before the core answers: what the disconnect leaves watched.
        let watched = stays_watched(self.model.read(cx).keep_watching(cluster));
        // Counted before the shells end. Log tabs are ended by the core.
        let live = self.dock.read(cx).live_sessions_on(cluster, cx);
        self.dock
            .update(cx, |dock, cx| dock.end_shells_on(cluster, SHELL_ENDED, cx));
        // Before the core answers, so losing the selection does not close an open set.
        self.sets.mark_disconnected(cluster);
        self.model
            .update(cx, |model, _| model.disconnect(cluster.to_owned()));
        let note = done_note(&name, live, watched);
        if self.sets.member_disconnected(cluster) {
            self.discard_member(cluster, note, cx);
        } else {
            self.refuse_held(note, cx);
        }
    }
}

#[cfg(test)]
#[path = "workspace_disconnect_tests.rs"]
mod tests;
