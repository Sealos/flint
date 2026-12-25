//! A cluster whose definition changed on disk, and what may connect it on the new one. A program
//! the kubeconfig names runs because a person chose the cluster on that definition, never because
//! a file changed.
//!
//! A load that gives a cluster another definition, or takes it away, leaves one record of that
//! ([`Unanswered`]). It goes only when
//! - the person answers ([`ClusterManager::answer`]): by selecting the cluster from another one, or
//!   by Connect on exactly the slot and definition on show ([`ClusterManager::activate_shown`]),
//!   either only while the files say what the definition is;
//! - the cluster is back on the definition before the change, if that was connected then;
//! - the new definition runs no program, unless it came from another file of a folder
//!   ([`super::moved_definition`]);
//! - the cluster connected on it, which in the background takes consent or a Sign in click bound to
//!   that very definition ([`super::member_sign_in`], ADR-0012).
//!
//! Nothing else touches it: not a pinned activation ([`ClusterManager::activate_pinned`]), which
//! opens something of a cluster or puts back a selection, nor a disconnect, nor an unreadable file.
//!
//! Until it is gone the cluster is in the background, selected or not
//! ([`ClusterManager::connection_role`]), so an attempt under way when it is selected gets no leave
//! to run its program from that. One under consent or a Sign in click for the new definition goes by
//! its own rules, as in the background. Every connection start asks the record
//! ([`ClusterManager::waits_for_answer`]), so no retry, reload or pause that ends has to know about
//! it. What the cluster shows meanwhile is worked out from the record and the slot each time
//! ([`ClusterManager::question`]).

// module-tests: changed_sign_in_tests.rs (and changed_sign_in_sequence_tests.rs)

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use super::ClusterManager;
use crate::ClusterId;
use crate::cluster::SafeErrorText;
use crate::connection::member::{MemberEvent, MemberState};
use crate::handle::{ConnectionState, Event};
use crate::keep_watching::sign_in_command;

/// A change of a cluster's definition that nobody agreed to.
#[derive(Default)]
pub(super) struct Unanswered {
    /// The definition before it. Back on that, nothing changed.
    before: Option<u64>,
    /// Whether that was connected, so its program ran and signed in. One that was not is asked
    /// about like any other once a load confirmed something else.
    ran: bool,
    /// The file of a kubeconfig folder the definition moved to, if it did.
    pub(super) moved_to: Option<PathBuf>,
}

/// Whether `state` says that the cluster waits for the person.
fn asks(state: &ConnectionState) -> bool {
    matches!(state, ConnectionState::Failed(why) if why.waits_for_connect())
}

impl ClusterManager {
    /// Notes that a load replaced `id`'s definition `before`, connected if `ran`, or took it away.
    pub(super) fn note_change(&mut self, id: &str, before: Option<u64>, ran: bool) {
        self.unanswered.entry(id.to_owned()).or_insert(Unanswered {
            before,
            ran,
            moved_to: None,
        });
    }

    /// The person chose `id` as it is now. No answer while its definition isn't known.
    pub(super) fn answer(&mut self, id: &str) {
        if self.cluster(id).is_some() && !self.paused(id) {
            self.agreed(id);
            self.moved.lift_watch(id);
        }
    }

    /// Nothing about `id`'s definition is unanswered any more: selected, it is in the foreground.
    pub(super) fn agreed(&mut self, id: &str) {
        let was_held = self.unanswered.remove(id).is_some();
        if was_held
            && self.active.as_deref() == Some(id)
            && let Some(slot) = self.cluster(id)
        {
            // Its own role alone: others may be held while the files are read.
            slot.access.set_role(self.connection_role(id));
        }
    }

    /// Whether an unanswered change holds `id`'s connection back. An unselected cluster signs in
    /// by the background's rules alone, unless its definition moved to another file.
    pub(super) fn held_by_change(&self, id: &str) -> bool {
        self.unanswered
            .get(id)
            .is_some_and(|change| change.moved_to.is_some() || self.active.as_deref() == Some(id))
    }

    /// What `id` asks before it connects, if it does. Nothing while a file can't be read: the
    /// cluster is paused then, and says so.
    pub(super) fn question(&self, id: &str) -> Option<SafeErrorText> {
        let up = matches!(
            self.cluster(id)?.state,
            ConnectionState::Connecting | ConnectionState::Connected(_)
        );
        if up || self.paused(id) || !self.held_by_change(id) {
            return None;
        }
        // Exact, where `definition_runs_a_command` counts anything unclear as a command.
        let command = sign_in_command(&self.kubeconfig.merged, id);
        match &self.unanswered.get(id)?.moved_to {
            Some(file) => {
                let moved = SafeErrorText::moved_to(&crate::display::file_name(file));
                Some(moved.running(command.as_ref()))
            }
            None => command.map(|command| SafeErrorText::sign_in_changed(&command)),
        }
    }

    /// Whether `id` waits for the person before it connects, which it then shows. Nothing may
    /// start then.
    pub(super) fn waits_for_answer(&mut self, id: &str) -> bool {
        let waits = self.ask(id);
        if waits && self.active.as_deref() == Some(id) {
            self.tell_state(id);
        }
        waits
    }

    /// Makes `id`'s slot and member show its question. A cluster nobody had connected stays as it
    /// is: selecting it connects it.
    fn ask(&mut self, id: &str) -> bool {
        let Some(reason) = self.question(id) else {
            return false;
        };
        let leads = self.leads(id);
        if let Some(slot) = self.cluster_mut(id) {
            let used = slot.reconnect || slot.state != ConnectionState::Disconnected;
            slot.reconnect = false;
            if leads || used {
                slot.state = ConnectionState::Failed(reason.clone());
            }
        }
        if self.active.as_deref() == Some(id) {
            self.end_selected_retry();
        }
        self.apply_member(id, MemberEvent::Moved { reason }, Instant::now());
        true
    }

    /// Judges every unanswered change on the load just applied, before it is published. One that
    /// is over leaves its cluster as the load did, to connect by the usual paths. `paused` names
    /// the clusters whose definition wasn't known before this load.
    pub(super) fn judge_changes(&mut self, paused: &HashSet<ClusterId>) {
        let changed: Vec<ClusterId> = self.unanswered.keys().cloned().collect();
        for id in changed {
            let Some(slot) = self.cluster(&id).filter(|_| !self.paused(&id)) else {
                continue;
            };
            let (now, asked) = (slot.fingerprint, asks(&slot.state));
            let runs = sign_in_command(&self.kubeconfig.merged, &id).is_some();
            let Some(change) = self.unanswered.get_mut(&id) else {
                continue;
            };
            let undone = now.is_some() && now == change.before;
            if undone || (!runs && change.moved_to.is_none()) {
                self.unanswered.remove(&id);
            } else {
                if !change.ran {
                    change.before = None;
                }
                let waits = self.ask(&id);
                // The end of a pause leaves the slot shown before: a click made on that is none on
                // the definition known now. A kept feed is bound to its slot, so there only a
                // question that comes up changes it.
                let known = paused.contains(&id) && self.kept_attempt(&id).is_none();
                let generation = self.next_generation();
                if let Some(slot) = self.cluster_mut(&id)
                    && (known || (!asked && asks(&slot.state)))
                {
                    slot.generation = generation;
                }
                if waits {
                    continue;
                }
            }
            self.show_awaited_selection(&id);
        }
    }

    /// Whether `id` is a member of the open set that shows a question.
    pub(super) fn member_asks(&self, id: &str) -> bool {
        self.members.get(id).is_some_and(|member| {
            matches!(member.state(), MemberState::Failed { error, .. } if error.waits_for_connect())
        })
    }

    /// Another cluster was selected instead of answering `id`'s question: it is an unselected
    /// cluster like any other, and a member signs in by the background's rules.
    pub(super) fn leave_question(&mut self, id: &str) {
        if self.held_by_change(id) || !self.unanswered.contains_key(id) {
            return;
        }
        let member_asks = self.member_asks(id);
        let Some(slot) = self.cluster_mut(id) else {
            return;
        };
        let connects = member_asks && !slot.awaits_selection;
        if asks(&slot.state) {
            slot.state = ConnectionState::Disconnected;
            self.show_awaited_selection(id);
            self.tell_state(id);
        }
        if connects {
            self.apply_member(id, MemberEvent::ConnectionLost, Instant::now());
        }
    }

    pub(super) fn tell_state(&self, id: &str) {
        if let Some(slot) = self.cluster(id) {
            self.emit(Event::ConnectionChanged {
                cluster: id.to_owned(),
                state: slot.state.clone(),
            });
        }
    }

    /// The person chose `id` as shown to them: on the slot `generation` and the definition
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
        if stands {
            self.activate(id);
        } else {
            self.tell_state(&id);
        }
    }
}
