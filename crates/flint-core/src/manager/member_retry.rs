//! Retry of a running-set member whose connection failed, asked for from the set view.
//!
//! The member goes on in the set, by the rules of a background attempt: this only skips what is
//! left of its backoff. A credential that runs a program runs it here no more than the backoff's
//! own retry would, so a member without background sign-in consent waits for its Sign In instead.

// module-tests: keep_watching_tests.rs (and flint-e2e's running_set.rs, on the fake API)

use std::time::Instant;

use super::ClusterManager;
use crate::connection::member::{MemberAction, MemberEvent, MemberState, ServerIdentity};
use crate::handle::AdmittedMember;

impl ClusterManager {
    /// Connects `member` again now if its connection failed and it is still exactly the member
    /// admitted to the open set. One that connects already is left to it.
    pub(super) fn retry_member(&mut self, member: &AdmittedMember) -> Result<(), String> {
        let id = member.context();
        if let Some(why) = self.member_changed(member) {
            return Err(why);
        }
        let Some(running) = self.members.get(id) else {
            return Err(format!("\"{id}\" is not in the open set."));
        };
        if *running.server() != ServerIdentity::new(member.server())
            || !self.member_on_its_server(id)
        {
            return Err(format!(
                "\"{id}\" changed since this set opened. Open the set again."
            ));
        }
        if running.paused().is_some() || self.paused(id) || self.unsettled(id) {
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
        let now = Instant::now();
        if self.active.as_deref() == Some(id) {
            self.apply_member(id, MemberEvent::Activated, now);
        } else {
            self.apply_member(id, MemberEvent::ConnectionLost, now);
            // The person waits for it: not behind the other members' queued attempts.
            self.carry_out(id, MemberAction::StartNow, now);
        }
        self.pump_members(now);
        Ok(())
    }
}
