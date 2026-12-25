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
//! A question left for another cluster stays unanswered. A pinned activation
//! ([`ClusterManager::activate_pinned`]) opens something of a cluster or puts back a selection, for
//! which the front end needs no choice of the person: of a cluster that waits for one, it selects
//! the cluster with its question and connects nothing.
//!
//! What may connect is asked where a connection starts ([`ClusterManager::ensure_connected`]), so
//! no retry, reload or pause that ends has to know about it.

// module-tests: changed_sign_in_tests.rs

use std::collections::HashMap;
use std::time::Instant;

use super::ClusterManager;
use crate::ClusterId;
use crate::cluster::SafeErrorText;
use crate::connection::member::MemberEvent;
use crate::handle::{ConnectionState, Event};
use crate::keep_watching::{SignInCommand, sign_in_command};

/// The definition the selected cluster connects on without asking.
#[derive(Clone)]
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
    /// What each cluster whose question was left unanswered connects on without asking.
    left: HashMap<ClusterId, InUse>,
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

    /// `id` connected on the definition it has now, which only something the person agreed to does.
    pub(super) fn connected(&mut self, id: &str) {
        self.left.remove(id);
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
            && self.cluster(id).is_some_and(|slot| {
                !matches!(
                    slot.state,
                    ConnectionState::Connecting | ConnectionState::Connected(_)
                ) && !self.changed_sign_in.covers(id, slot.fingerprint)
            })
            && !self.paused(id)
            && !self.moved.holds(id)
            && !self.disconnects.holds(id)
            && self.sign_in_command_of(id).is_some()
    }

    /// The command that connecting `id` runs, if it runs one: what a question is about. Exact, where
    /// [`ClusterManager::definition_runs_a_command`] counts anything unclear as one.
    fn sign_in_command_of(&self, id: &str) -> Option<SignInCommand> {
        sign_in_command(&self.kubeconfig.merged, id)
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
        let Some(command) = self.sign_in_command_of(id) else {
            return;
        };
        // One that never signed in is asked about like any other, should an edit bring it back.
        if self.changed_sign_in.in_use.as_ref().is_some_and(|u| !u.ran)
            && let Some(used) = &mut self.changed_sign_in.in_use
        {
            used.definition = None;
        }
        let reason = SafeErrorText::sign_in_changed(&command);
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

    /// Whether only the person may connect `id`, because its definition changed.
    pub(super) fn waits_for_answer(&self, id: &str) -> bool {
        self.changed_sign_in.asks(id)
            || self.changed_sign_in.left.contains_key(id)
            || self.moved.holds(id)
    }

    /// Selects `id`, which [waits for the person](Self::waits_for_answer), without connecting it.
    pub(super) fn select_unanswered(&mut self, id: ClusterId) {
        if self.active.as_deref() == Some(&id) {
            self.tell_state(&id);
            return;
        }
        // Before what it connects on is replaced, the question of the cluster left for it.
        self.keep_left_question(&id);
        if let Some(used) = self.changed_sign_in.left.remove(&id) {
            self.changed_sign_in.in_use = Some(used);
        }
        self.disconnects.lift(&id);
        self.make_selected(id.clone());
        if self.moved.holds(&id) {
            self.show_moved(&id);
            self.tell_state(&id);
        }
    }

    /// Remembers that the selected cluster's question, if it asks, is left for `id` unanswered.
    fn keep_left_question(&mut self, id: &str) {
        let changed = &mut self.changed_sign_in;
        if let Some(asked) = changed.asking.as_ref().filter(|q| q.cluster != id)
            && let Some(used) = &changed.in_use
        {
            changed.left.insert(asked.cluster.clone(), used.clone());
        }
    }

    /// The person selected `id`, which answers its question if it shows one: it may connect on the
    /// definition it shows, or, while an unreadable file hides that, on the one last confirmed.
    pub(super) fn select_changed(&mut self, id: &str) {
        let Some(shown) = self.cluster(id).map(|slot| slot.fingerprint) else {
            return;
        };
        self.keep_left_question(id);
        let left = self.changed_sign_in.left.remove(id);
        // Its question is hidden while a file can't be read, so this is no answer to it.
        if self.paused(id) && (left.is_some() || self.changed_sign_in.asks(id)) {
            if left.is_some() {
                self.changed_sign_in.in_use = left;
            }
            return;
        }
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
        self.show_pause_state(id);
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
        // While a file can't be read, the cluster shows that instead of what it asks.
        if !stands || (self.waits_for_answer(&id) && self.paused(&id)) {
            self.tell_state(&id);
            return;
        }
        self.activate(id);
    }
}
