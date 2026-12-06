//! Whether a Helm read may go on on a cluster, and the client it reads with.

// module-tests: ../../../flint-e2e/tests/helm_releases.rs

use super::ClusterManager;
use crate::cluster;
use crate::handle::AdmittedMember;
use crate::helm::{HelmError, HelmPin};
use crate::recheck::Pinned;

impl ClusterManager {
    /// The pin of a Helm view opening on `id` now.
    pub(super) fn helm_pin(&self, id: &str) -> HelmPin {
        HelmPin {
            pin: self.session_pin(id),
            revision: self.contexts.definition_revision(id),
        }
    }

    /// The cluster's read client for a Helm read on `id` at `pin`, in one step with every check:
    /// the set member it is bound to, a settled and unpaused context, and a live connection built
    /// from exactly the pinned definition. The client is the connection's own, so a read takes
    /// no credential or program of its own. Protection is not asked: these reads never write.
    pub(super) fn helm_client(
        &self,
        id: &str,
        HelmPin { pin, revision }: HelmPin,
        member: Option<&AdmittedMember>,
    ) -> Result<kube::Client, HelmError> {
        if member.is_some_and(|m| m.context() != id || self.member_changed(m).is_some()) {
            return Err(HelmError::Changed);
        }
        if self.held(id) || self.contexts.provisional(id) || self.paused(id) {
            return Err(HelmError::Unsettled);
        }
        // Before the connection: a changed context often has none, and this is why it is refused.
        let definition = pin.definition();
        let holds = definition.is_some()
            && self.contexts.definition_revision(id) == revision
            && self.contexts.check(Pinned::Shell, id, &pin).is_none()
            && !self.contexts.gate_moved(id, &pin)
            && self.contexts.definition_holds(id, &pin)
            && cluster::context_fingerprint(&self.kubeconfig.merged, id) == definition
            && member.is_none_or(|m| m.holds(id, &pin));
        if !holds {
            return Err(HelmError::Changed);
        }
        let slot = self.cluster(id).ok_or(HelmError::NotConnected)?;
        if slot.fingerprint != definition {
            return Err(HelmError::Changed);
        }
        self.client(id).ok_or(HelmError::NotConnected)
    }
}
