//! Maps the shared External Secrets health assessment into dashboard problems.

// module-tests: ../external_secrets/health_tests.rs

use crate::external_secrets::{EsProblem, Failure, Inventory, Subject};

use super::{
    Classifier, ExternalSecretsIssue, Problem, ProblemKind, ProblemReason, ProblemSubject,
};

impl ExternalSecretsIssue {
    pub(super) const fn summary(self) -> &'static str {
        match self {
            Self::SyncFailed => "External Secrets sync failed",
            Self::StoreNotReady => "Secret store is not ready",
            Self::NamespacesFailing => "External Secrets failed in one or more namespaces",
            Self::TargetMissing => "Target Secret is missing",
            Self::Stale => "External Secret sync is overdue",
        }
    }
}

impl Classifier {
    /// Classifies the already grouped failures. Per-resource findings remain available for list
    /// badges, including failures grouped under a store or ClusterExternalSecret.
    pub(crate) fn external_secrets(
        &self,
        inventory: &Inventory,
    ) -> (Vec<Problem>, Vec<(Subject, Subject)>) {
        let assessment = inventory.assess(self.now);
        let problems = assessment
            .problems
            .into_iter()
            .filter_map(|problem| self.external_secrets_problem(problem))
            .collect();
        let grouped = assessment
            .findings
            .into_iter()
            .filter_map(|finding| Some((finding.subject, finding.behind?)))
            .collect();
        (problems, grouped)
    }

    fn external_secrets_problem(&self, problem: EsProblem) -> Option<Problem> {
        let (issue, reason, since) = match problem.failures.first()? {
            Failure::SyncFailed { reason } => {
                (ExternalSecretsIssue::SyncFailed, reason.as_deref(), None)
            }
            Failure::StoreNotReady { reason } => {
                (ExternalSecretsIssue::StoreNotReady, reason.as_deref(), None)
            }
            Failure::NamespacesFailing { .. } => {
                (ExternalSecretsIssue::NamespacesFailing, None, None)
            }
            Failure::TargetMissing { .. } => (ExternalSecretsIssue::TargetMissing, None, None),
            Failure::Stale(stale) => (ExternalSecretsIssue::Stale, None, Some(stale.last_synced)),
        };
        let mut classified = self.problem(
            ProblemKind::ExternalSecrets(problem.subject.kind, issue),
            ProblemSubject::ExternalSecrets(problem.subject),
            None,
            ProblemReason::of_external_secrets(reason),
            since,
        );
        classified.affected = problem.affected;
        Some(classified)
    }
}
