//! Helm releases as problems (#1088).
//!
//! A release is judged by its latest revision alone, read from the labels Helm puts on its
//! storage objects: `status`, and `modifiedAt` or `createdAt` for when that status was set. The
//! feed watches those objects' metadata only, so no release payload is ever fetched for this.
//!
//! The latest revision is the one Helm shows: a Secret's over a ConfigMap's, as Helm's default
//! driver, then the highest version. It is a problem when it has `failed`, or when it has stayed
//! `pending-install`, `pending-upgrade` or `pending-rollback` for longer than the Helm pending
//! threshold. An older revision never counts, so a failed upgrade that a later one fixed has no
//! problem. A release whose latest record is being deleted (an uninstall under way) has none
//! either, while a deleted older record, such as one Helm prunes from history, changes nothing.

// module-tests: helm_tests.rs

use std::collections::HashMap;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::jiff::Timestamp;

use crate::helm::{Driver, release_labels};

use super::{Classifier, HelmIssue, Problem, ProblemKind, ProblemSubject};

/// The labels Helm sets with the time, in Unix seconds, a revision was last changed and when it
/// was stored, newest first.
const TIME_LABELS: [&str; 2] = ["modifiedAt", "createdAt"];

/// The labels the feed keeps of a storage object.
pub(crate) const KEPT_LABELS: [&str; 6] = [
    "owner",
    "name",
    "version",
    "status",
    TIME_LABELS[0],
    TIME_LABELS[1],
];

/// One stored revision of a Helm release, known from its storage object's metadata alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelmRecord {
    pub driver: Driver,
    pub namespace: String,
    pub release: String,
    pub version: u64,
    /// Helm's status of this revision, such as `deployed` or `failed`.
    pub status: String,
    /// When its status was last set, as far as its labels or its object say.
    pub changed: Option<Timestamp>,
    /// Whether its storage object is being deleted.
    pub deleting: bool,
}

impl HelmRecord {
    /// The revision a storage object of `driver` holds, if its metadata is a Helm record's.
    pub fn of(driver: Driver, meta: &ObjectMeta) -> Option<Self> {
        let labels = meta.labels.as_ref()?;
        let namespace = meta.namespace.as_deref()?;
        let found = release_labels(labels, meta.name.as_deref()?, namespace)?;
        let changed = TIME_LABELS
            .iter()
            .find_map(|label| {
                let seconds: i64 = labels.get(*label)?.parse().ok()?;
                Timestamp::from_second(seconds).ok()
            })
            .or_else(|| meta.creation_timestamp.as_ref().map(|time| time.0));
        Some(Self {
            driver,
            namespace: namespace.to_owned(),
            release: found.release.to_owned(),
            version: found.version,
            status: found.status.to_owned(),
            changed,
            deleting: meta.deletion_timestamp.is_some(),
        })
    }

    /// Whether this is kept over `other` as its release's latest revision.
    fn newer_than(&self, other: &Self) -> bool {
        let rank = |record: &Self| (record.driver == Driver::Secrets, record.version);
        rank(self) > rank(other)
    }
}

impl HelmIssue {
    pub(super) const fn summary(self) -> &'static str {
        match self {
            Self::Failed => "Helm release's latest revision failed",
            Self::StuckPending => "Helm release has been pending longer than its threshold",
        }
    }
}

impl Classifier {
    /// The problems of the Helm releases `records` hold, one at most per release, sorted by
    /// namespace and name.
    pub fn helm_releases<'a>(
        &self,
        records: impl IntoIterator<Item = &'a HelmRecord>,
    ) -> Vec<Problem> {
        let mut latest: HashMap<(&str, &str), &HelmRecord> = HashMap::new();
        for record in records {
            let key = (record.namespace.as_str(), record.release.as_str());
            match latest.get(&key) {
                Some(kept) if !record.newer_than(kept) => {}
                _ => {
                    latest.insert(key, record);
                }
            }
        }
        let mut found: Vec<Problem> = latest
            .into_values()
            .filter_map(|record| self.helm_release(record))
            .collect();
        found.sort_by(|a, b| subject_key(a).cmp(&subject_key(b)));
        found
    }

    /// The problem of a release whose latest revision is `record`, if it has one.
    fn helm_release(&self, record: &HelmRecord) -> Option<Problem> {
        if record.deleting {
            return None;
        }
        let issue = match record.status.as_str() {
            "failed" => HelmIssue::Failed,
            "pending-install" | "pending-upgrade" | "pending-rollback" => {
                let since = record.changed?;
                if self.within(since, self.helm_pending_after) {
                    return None;
                }
                HelmIssue::StuckPending
            }
            _ => return None,
        };
        let subject = ProblemSubject::HelmRelease {
            namespace: record.namespace.clone(),
            name: record.release.clone(),
        };
        Some(self.problem(
            ProblemKind::HelmRelease(issue),
            subject,
            None,
            None,
            record.changed,
        ))
    }
}

fn subject_key(problem: &Problem) -> (&str, &str) {
    match &problem.id.subject {
        ProblemSubject::HelmRelease { namespace, name } => (namespace, name),
        _ => ("", ""),
    }
}

#[cfg(test)]
#[path = "helm_tests.rs"]
mod tests;
