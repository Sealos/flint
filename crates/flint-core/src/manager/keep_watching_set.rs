//! Keeping a cluster set's members watched as one unit (#1067): each member is bound to the exact
//! definition and route the set admitted it on, and those that still hold are saved in one
//! settings write, checked as a Settings save is, or none of them is.
//!
//! It is the saved Keep Watching of each member, with no consent: a member whose sign-in runs a
//! command waits for its own background sign-in toggle, as after the cluster's own button.

use std::collections::HashMap;

use super::ClusterManager;
use crate::ClusterId;
use crate::handle::AdmittedMember;
use crate::keep_watching::{KeepWatchingOn, SetWatchOutcome};
use crate::recheck::Pinned;
use crate::settings::SettingsWrite;

/// Why a member is refused once its whole definition changed since the set opened.
fn changed_since_opened(id: &str) -> String {
    format!("\"{id}\" changed since this set opened. Open the set again.")
}

/// Why a member is refused once it connects through another route than when the set opened.
fn rerouted_since_opened(id: &str) -> String {
    format!("\"{id}\" now connects through another route. Open the set again.")
}

impl ClusterManager {
    /// Saves Keep Watching on for each of `members` that is still exactly what the set admitted
    /// and was not turned off since the request (`revoked`, as
    /// [`crate::CoreHandle::watch_set`] counted the grants' ends), in one settings write. The
    /// cap and every other check of a Settings save apply to that write as a whole: if it is
    /// refused, or fails, none is saved.
    pub(super) async fn watch_set(
        &mut self,
        members: &[AdmittedMember],
        revoked: &HashMap<ClusterId, u64>,
    ) -> SetWatchOutcome {
        let mut outcome = SetWatchOutcome::default();
        let mut writes = Vec::new();
        for member in members {
            let id = member.context();
            let asked = revoked.get(id).copied();
            let on = if asked != Some(self.kept_grants().revocations(id)) {
                Err(format!(
                    "\"{id}\" was turned off or disconnected since. Try again."
                ))
            } else {
                self.set_member_on(member)
            };
            match on {
                Ok(on) => writes.push(SettingsWrite::KeepWatching {
                    context: id.to_owned(),
                    on: Some(on),
                }),
                Err(why) => outcome.refused.push((id.to_owned(), why)),
            }
        }
        if writes.is_empty() {
            return outcome;
        }
        // Checked as a Settings save: each entry's definition and route again, then the cap over
        // every saved entry and the session's choices. No consent rides on it.
        if let Err(why) = self
            .check_keep_watching_writes(&writes, &HashMap::new())
            .await
        {
            outcome.not_written = Some(why);
            return outcome;
        }
        self.writing_keep_watching(&writes);
        let all = writes.clone();
        let result = self
            .try_write_settings("keep watching", move |dir| {
                SettingsWrite::write_all(dir, &all)
            })
            .await;
        self.wrote_keep_watching(&writes, Vec::new(), result.is_ok());
        if let Err(why) = result {
            outcome.not_written = Some(why);
            return outcome;
        }
        for write in writes {
            let SettingsWrite::KeepWatching {
                context,
                on: Some(on),
            } = write
            else {
                continue;
            };
            let saved = self
                .settings
                .watched_cluster(&context)
                .is_some_and(|entry| entry.server == on.server);
            if saved {
                outcome.saved.push(context);
            } else {
                outcome
                    .refused
                    .push((context, "it was not saved. Try again.".to_owned()));
            }
        }
        outcome
    }

    /// The entry for keeping `member` watched, if its context is still exactly what the set
    /// admitted: the same route (server and proxy, compared exactly), the same whole definition
    /// (context, cluster and user entries) with no unreadable file able to change it, and no
    /// change the set's own checks see. Anything else, or anything unknown, refuses it.
    fn set_member_on(&self, member: &AdmittedMember) -> Result<KeepWatchingOn, String> {
        let id = member.context();
        let Some(slot) = self.cluster(id) else {
            return Err(changed_since_opened(id));
        };
        let at = &member.at;
        if slot.info.server.as_deref() != Some(member.server())
            || slot.info.server.as_deref() != at.server()
        {
            return Err(changed_since_opened(id));
        }
        if slot.info.proxy_url.as_deref() != at.proxy() {
            return Err(rerouted_since_opened(id));
        }
        if let Some(why) = self.member_changed(member) {
            return Err(why);
        }
        let Some(definition) = at.definition() else {
            return Err(changed_since_opened(id));
        };
        if slot.fingerprint != Some(definition)
            || !self.contexts.definition_holds(id, at)
            || self.contexts.check(Pinned::Shell, id, at).is_some()
            || self.contexts.gate_moved(id, at)
        {
            return Err(changed_since_opened(id));
        }
        let Some(server) = slot.info.grant_server() else {
            return Err(format!("\"{id}\" names no server."));
        };
        Ok(KeepWatchingOn {
            server,
            definition,
            sign_in: None,
        })
    }
}

#[cfg(test)]
#[path = "keep_watching_set_tests.rs"]
mod tests;
