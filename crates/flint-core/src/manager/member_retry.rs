//! Retry of a running-set member whose connection failed, asked for from the set view.
//!
//! A Retry does what the backoff's own retry does, only sooner, and never more: it is no consent
//! and no selection. A sign-in that runs a program is left to the member's Sign In click, unless
//! the person already lets it run in the background, and a connection ended until its cluster is
//! selected waits for that ([`FailedNext`]).

// module-tests: keep_watching_tests.rs (and flint-e2e's running_set.rs, on the fake API)

use std::time::Instant;

use super::ClusterManager;
use crate::connection::member::{
    Member, MemberAction, MemberEvent, MemberState, Pause, ServerIdentity,
};
use crate::handle::{AdmittedMember, FailedNext};

impl ClusterManager {
    /// What brings member `id` back, its connection having failed.
    pub(super) fn failed_next(&self, id: &str) -> FailedNext {
        if self.held_by_change(id) || self.cluster(id).is_none_or(|slot| slot.awaits_selection) {
            return FailedNext::Select;
        }
        let canceled = self.members.get(id).is_some_and(Member::retries_stopped);
        if self.runs_a_command(id) || self.definition_runs_a_command(id) {
            // The selected cluster's program may prompt, so no retry starts it.
            let selected = self.active.as_deref() == Some(id);
            return if canceled || selected || self.member_consent(id).is_none() {
                FailedNext::SignIn
            } else {
                FailedNext::Retry
            };
        }
        if canceled {
            FailedNext::Select
        } else {
            FailedNext::Retry
        }
    }

    /// Connects `member` again now if its connection failed, a retry may bring it back, and it is
    /// still exactly the member admitted to the open set, on `definition`. One that connects
    /// already is left to it. It goes by the kubeconfig as last loaded, as the backoff does.
    pub(super) fn retry_member(
        &mut self,
        member: &AdmittedMember,
        definition: Option<u64>,
    ) -> Result<(), String> {
        let id = member.context();
        let changed = || format!("\"{id}\" changed. Check it and try again.");
        if let Some(why) = self.member_changed(member) {
            return Err(why);
        }
        let (Some(running), Some(slot)) = (self.members.get(id), self.cluster(id)) else {
            return Err(format!("\"{id}\" is not in the open set."));
        };
        if *running.server() != ServerIdentity::new(member.server())
            || !self.member_on_its_server(id)
            || slot.fingerprint.is_none()
            || slot.fingerprint != definition
        {
            return Err(changed());
        }
        if slot.proxy_generation != crate::connection::proxy::generation() {
            return Err(format!(
                "\"{id}\" is reconnecting under the new proxy setting. Try again once it has."
            ));
        }
        let paused: Option<Pause> = running.paused();
        if paused.is_some() || self.paused(id) || self.unsettled(id) {
            return Err(format!(
                "\"{id}\" is paused: a kubeconfig file defining it can't be read."
            ));
        }
        if self.disconnects.holds(id) {
            return Err(format!(
                "\"{id}\" is disconnected. Select it to connect first."
            ));
        }
        if !matches!(running.state(), MemberState::Failed { .. }) {
            return Ok(());
        }
        match self.failed_next(id) {
            FailedNext::Retry => {}
            FailedNext::SignIn => {
                return Err(format!("\"{id}\" needs a sign-in: use its Sign In."));
            }
            FailedNext::Select => {
                return Err(format!("\"{id}\" connects again once you select it."));
            }
        }
        let now = Instant::now();
        self.apply_member(id, MemberEvent::ConnectionLost, now);
        // The person waits for it: not behind the other members' queued attempts.
        self.carry_out(id, MemberAction::StartNow, now);
        self.pump_members(now);
        Ok(())
    }
}
