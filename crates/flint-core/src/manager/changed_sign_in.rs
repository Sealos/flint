//! The selected cluster's definition was edited, and signing in on the new one runs a program: it
//! asks before it connects again. A program the kubeconfig names runs because a person chose the
//! cluster on that definition, never because a file changed.
//!
//! Only the selected cluster can run a program without consent bound to its definition, so only
//! it asks here. In the background a changed definition ends the consent or the Sign in click it
//! was given for, and the cluster waits for a new one ([`super::member_sign_in`], ADR-0012).
//!
//! Selecting the cluster answers, as selecting any cluster connects it. Where the front end shows it
//! selected already, its Connect, Retry and a pick of its row name the slot and definition on
//! show ([`ClusterManager::activate_shown`]), so none of them agrees to another one.
//!
//! What may connect is asked where a connection starts ([`ClusterManager::ensure_connected`]), so
//! no retry, reload or pause that ends has to know about it.

// module-tests: changed_sign_in_tests.rs

use std::time::Instant;

use super::ClusterManager;
use crate::ClusterId;
use crate::cluster::SafeErrorText;
use crate::connection::member::MemberEvent;
use crate::handle::{ConnectionState, Event};
use crate::keep_watching::sign_in_command;

/// The definition the selected cluster connects on without asking.
struct InUse {
    cluster: ClusterId,
    definition: Option<u64>,
    /// Its connection was up when an edit replaced it, so its program ran and signed in.
    ran: bool,
}

#[derive(Default)]
pub(super) struct ChangedSignIn {
    in_use: Option<InUse>,
    /// The selected cluster's question, while it asks.
    asking: Option<Question>,
}

struct Question {
    cluster: ClusterId,
    /// The state of a cluster that waited to be selected already, an edit having ended its
    /// automatic retries. It goes on waiting once the question ends without an answer.
    waited: Option<ConnectionState>,
}

impl ChangedSignIn {
    fn asks(&self, id: &str) -> bool {
        self.asking.as_ref().is_some_and(|q| q.cluster == id)
    }

    /// `id` may connect on `definition` from here on.
    fn agree(&mut self, id: &str, definition: Option<u64>) {
        if !self.covers(id, definition) {
            self.in_use = Some(InUse {
                cluster: id.to_owned(),
                definition,
                ran: false,
            });
        }
    }

    fn covers(&self, id: &str, definition: Option<u64>) -> bool {
        definition.is_some()
            && self
                .in_use
                .as_ref()
                .is_some_and(|used| used.cluster == id && used.definition == definition)
    }

    /// A load replaced selected `id`'s slot, which was on `before` and connected if `up`.
    pub(super) fn replaced(&mut self, id: &str, before: Option<u64>, now: Option<u64>, up: bool) {
        if self.in_use.as_ref().is_none_or(|used| used.cluster != id) {
            self.agree(id, before);
        }
        if before != now
            && let Some(used) = &mut self.in_use
            && used.definition == before
        {
            used.ran = up;
        }
    }
}

impl ClusterManager {
    /// Whether `id` may not connect until the person agrees to the program its new definition
    /// runs. A paused, moved or disconnected cluster connects on its own terms first.
    fn sign_in_changed_under(&self, id: &str) -> bool {
        self.active.as_deref() == Some(id)
            && self
                .changed_sign_in
                .in_use
                .as_ref()
                .is_some_and(|used| used.cluster == id)
            && self
                .cluster(id)
                .is_some_and(|slot| !self.changed_sign_in.covers(id, slot.fingerprint))
            && !self.paused(id)
            && !self.moved.holds(id)
            && !self.disconnects.holds(id)
            && self.definition_runs_a_command(id)
    }

    /// Makes `id` ask, and says so, if it has to before it connects. Nothing may start then.
    pub(super) fn asks_before_sign_in(&mut self, id: &str) -> bool {
        if !self.sign_in_changed_under(id) {
            return false;
        }
        self.ask_before_sign_in(id);
        self.tell_state(id);
        true
    }

    /// Judges the selected cluster on the load just applied, before it is published. Whether a
    /// question ended, so that the cluster connects by itself: the new definition runs nothing, or
    /// it is back on the one that was connected.
    pub(super) fn judge_changed_sign_in(&mut self) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        if self.sign_in_changed_under(&id) {
            if !self.changed_sign_in.asks(&id) {
                // The end of a pause can raise it on a slot shown before: a click made on that
                // slot is none on the question.
                let generation = self.next_generation();
                if let Some(slot) = self.cluster_mut(&id) {
                    slot.generation = generation;
                }
            }
            self.ask_before_sign_in(&id);
            return false;
        }
        if !self.changed_sign_in.asks(&id) || self.paused(&id) {
            return false;
        }
        let question = self.changed_sign_in.asking.take();
        if self.moved.holds(&id) {
            return false;
        }
        let Some(slot) = self.cluster_mut(&id) else {
            return false;
        };
        if let Some(state) = question.and_then(|q| q.waited) {
            slot.state = state;
            return false;
        }
        slot.awaits_selection = false;
        slot.reconnect = true;
        slot.state = ConnectionState::Disconnected;
        true
    }

    fn ask_before_sign_in(&mut self, id: &str) {
        // One that never signed in is asked about like any other, should an edit bring it back.
        if self.changed_sign_in.in_use.as_ref().is_some_and(|u| !u.ran)
            && let Some(used) = &mut self.changed_sign_in.in_use
        {
            used.definition = None;
        }
        let reason = SafeErrorText::sign_in_changed(sign_in_command(&self.kubeconfig.merged, id));
        let asked = self.changed_sign_in.asks(id);
        let Some(slot) = self.cluster_mut(id) else {
            return;
        };
        let waited = slot.awaits_selection.then(|| slot.state.clone());
        slot.awaits_selection = true;
        slot.reconnect = false;
        slot.state = ConnectionState::Failed(reason.clone());
        if !asked {
            self.changed_sign_in.asking = Some(Question {
                cluster: id.to_owned(),
                waited,
            });
        }
        self.end_selected_retry();
        self.apply_member(id, MemberEvent::Moved { reason }, Instant::now());
    }

    fn tell_state(&self, id: &str) {
        if let Some(slot) = self.cluster(id) {
            self.emit(Event::ConnectionChanged {
                cluster: id.to_owned(),
                state: slot.state.clone(),
            });
        }
    }

    /// Whether `id` is selected and asks, saying so once more if it does.
    pub(super) fn shows_question(&self, id: &str) -> bool {
        let asks = self.changed_sign_in.asks(id) && self.active.as_deref() == Some(id);
        if asks {
            self.tell_state(id);
        }
        asks
    }

    /// The person selected `id`, which answers its question if it asks: it may connect on the
    /// definition it shows, or, while an unreadable file hides that, on the one last confirmed.
    pub(super) fn select_changed(&mut self, id: &str) {
        let Some(shown) = self.cluster(id).map(|slot| slot.fingerprint) else {
            return;
        };
        if self.changed_sign_in.asks(id) {
            self.changed_sign_in.asking = None;
        }
        let definition = if self.settled.paused(&self.contexts, id, shown) {
            self.settled.confirmed(id)
        } else {
            shown
        };
        self.changed_sign_in.agree(id, definition);
    }

    /// An attempt of `id` starts on `definition`: for the selected cluster, the one in use now.
    pub(super) fn connects_on(&mut self, id: &str, definition: Option<u64>) {
        if self.active.as_deref() == Some(id) {
            self.changed_sign_in.agree(id, definition);
        }
    }

    /// Another cluster was selected instead of answering `id`'s question, if it asked: it is an
    /// unselected cluster like any other, and a member signs in by the background's rules.
    pub(super) fn leave_question(&mut self, id: &str) {
        if !self.changed_sign_in.asks(id) {
            return;
        }
        let waited = self.changed_sign_in.asking.take().and_then(|q| q.waited);
        let connects = waited.is_none();
        if let Some(slot) = self.cluster_mut(id) {
            slot.awaits_selection = !connects;
            slot.state = waited.unwrap_or(ConnectionState::Disconnected);
        }
        self.tell_state(id);
        if connects {
            self.apply_member(id, MemberEvent::ConnectionLost, Instant::now());
        }
    }

    /// The person selected `id` as shown to them: on the slot `generation` and the definition
    /// `fingerprint`. If it is on others by now this changes nothing, and what it shows, a
    /// question perhaps, is about the newest definition.
    pub(super) fn activate_shown(
        &mut self,
        id: ClusterId,
        generation: u64,
        fingerprint: Option<u64>,
    ) {
        let stands = self
            .cluster(&id)
            .is_none_or(|slot| slot.generation == generation && slot.fingerprint == fingerprint);
        // A question an unreadable file hides is not on screen.
        if !stands || (self.changed_sign_in.asks(&id) && self.paused(&id)) {
            self.tell_state(&id);
            return;
        }
        self.activate(id);
    }
}
