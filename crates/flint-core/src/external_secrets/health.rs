//! Judging an [`Inventory`] (ADR-0023): which resources are failing, and the problems to raise,
//! with failures behind a broken store or a failing `ClusterExternalSecret` grouped under it.
//!
//! A resource is failing when:
//!
//! - its sync failed (an `ExternalSecret` or `ClusterExternalSecret` whose `Ready` is `False`,
//!   except when the operator deleted the target on purpose);
//! - it is a store whose `Ready` is `False`;
//! - it is a `ClusterExternalSecret` with failing namespaces;
//! - it is an `ExternalSecret` whose target Secret should exist and does not, or the operator
//!   says so (see [`Failure::TargetMissing`]);
//! - it is a periodically refreshed `ExternalSecret` that is stale ([`stale`]).
//!
//! Each resource shows one cause where one explains the other: a failed sync is not also
//! stale, and a missing target is not also a failed sync (see [`Failure`]).
//!
//! Pure and synchronous: the caller supplies the clock.

// module-tests: health_tests.rs

use std::collections::BTreeMap;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use super::EsKind;
use super::model::{
    CreationPolicy, ExternalSecret, Readiness, RefreshInterval, RefreshPolicy, SecretStore,
    StoreKey,
};
use super::read::{Inventory, KindRead, ReadGap};

/// How late a periodic refresh must be, at least, before the resource is stale. Keeps short
/// intervals and small clock differences from raising alarms.
pub const STALE_MIN_LATE: SignedDuration = SignedDuration::from_secs(5 * 60);

/// How long after its last sync a resource's target Secret may be absent without being
/// reported, for lists taken in an order that misses a Secret the sync just wrote.
pub const TARGET_MISSING_GRACE: SignedDuration = SignedDuration::from_secs(60);

/// Which object a finding or problem is about.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Subject {
    pub kind: EsKind,
    /// `None` for the cluster-scoped kinds.
    pub namespace: Option<String>,
    pub name: String,
    /// Tells a recreated object from the one before, where the server gave one.
    pub uid: Option<String>,
}

/// Why a resource is failing. One resource shows one cause where one explains the other:
///
/// - a missing target of a `Merge` resource (or one the operator reports missing) is the
///   cause, so a failed sync is not shown with it;
/// - for any other policy a failed sync is the cause of a missing target, so only the failed
///   sync is shown;
/// - a resource that fails any other way is not also stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Its `Ready` condition is `False`. `reason` only when a plain identifier.
    SyncFailed {
        reason: Option<String>,
    },
    /// A store whose `Ready` condition is `False`.
    StoreNotReady {
        reason: Option<String>,
    },
    /// A `ClusterExternalSecret` could not make its `ExternalSecret` in these namespaces.
    NamespacesFailing {
        namespaces: Vec<String>,
    },
    /// The target Secret, by name, should exist and does not.
    TargetMissing {
        secret: String,
    },
    Stale(Stale),
}

/// A periodic refresh that is overdue: see [`stale`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stale {
    /// When it last synced (`status.refreshTime`).
    pub last_synced: Timestamp,
    pub interval: SignedDuration,
    /// How long past the refresh that was due first.
    pub late: SignedDuration,
}

/// One failing resource. The screen lists every one, including those grouped under another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub subject: Subject,
    pub failures: Vec<Failure>,
    /// When it started to fail, where the operator says: when its `Ready` condition turned
    /// `False`, or for a stale resource its last sync. Never after the time it was judged at.
    pub since: Option<Timestamp>,
    /// What its failures are grouped under: a broken store it reads from, or else the failing
    /// `ClusterExternalSecret` that made it. Its failures are then part of that problem, not a
    /// problem of their own.
    pub behind: Option<Subject>,
}

/// One problem to show and alert on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsProblem {
    pub subject: Subject,
    pub failures: Vec<Failure>,
    /// As [`Finding::since`].
    pub since: Option<Timestamp>,
    /// How many failing resources are grouped under it ([`Finding::behind`]), each counted
    /// once. Zero for most.
    pub affected: usize,
}

/// What is known of one kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KindCount {
    NotServed,
    /// Resources of the kind, and how many of them are failing: each resource counts once,
    /// however many ways it fails.
    Counted {
        total: usize,
        failing: usize,
    },
    /// It could not be listed: neither healthy nor missing.
    Unreadable(ReadGap),
}

/// A target Secret whose presence could not be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncheckedTarget {
    pub namespace: String,
    pub secret: String,
    pub gap: ReadGap,
}

/// The judgement of one cluster's inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    /// Every failing resource, sorted by kind, namespace and name.
    pub findings: Vec<Finding>,
    /// One per failing resource not grouped under another, with how many are grouped under
    /// it. Sorted by subject.
    pub problems: Vec<EsProblem>,
    pub counts: BTreeMap<EsKind, KindCount>,
    /// Target Secrets that could not be checked, so are neither present nor missing.
    pub targets_unchecked: Vec<UncheckedTarget>,
}

/// Whether a periodically refreshed `ExternalSecret` is stale at `now`: two refresh intervals
/// have passed since it last synced (the refreshes due after one and two intervals both
/// missed), and the first missed refresh is at least [`STALE_MIN_LATE`] late.
///
/// Never stale: `CreatedOnce` and `OnChange` resources, an interval of zero, a missing or
/// unreadable interval or policy, sync windows (refreshes wait for a window), a resource that
/// never synced, and a last sync in the future (the clocks disagree).
pub fn stale(es: &ExternalSecret, now: Timestamp) -> Option<Stale> {
    if es.refresh_policy != RefreshPolicy::Periodic || es.sync_windows {
        return None;
    }
    let RefreshInterval::Every(interval) = es.refresh_interval else {
        return None;
    };
    let last_synced = es.refresh_time?;
    let elapsed = now.duration_since(last_synced);
    let two_intervals = interval.checked_mul(2)?;
    let late = elapsed.checked_sub(interval)?;
    (elapsed > two_intervals && late >= STALE_MIN_LATE).then_some(Stale {
        last_synced,
        interval,
        late,
    })
}

/// Whether checking for this target can change the resource's finding. A non-Merge sync
/// failure takes precedence over a missing target unless the operator says it is missing.
pub(crate) fn needs_target_check(es: &ExternalSecret, now: Timestamp) -> bool {
    es.checks_target()
        && !es.target_deleted_on_purpose()
        && (es.operator_reports_target_missing()
            || ((es.creation == CreationPolicy::Merge
                || !matches!(es.ready, Readiness::NotReady { .. }))
                && target_grace_passed(es, now)))
}

fn target_grace_passed(es: &ExternalSecret, now: Timestamp) -> bool {
    es.refresh_time
        .is_some_and(|synced| now.duration_since(synced) >= TARGET_MISSING_GRACE)
}

impl Inventory {
    /// Judges every resource at `now`.
    pub fn assess(&self, now: Timestamp) -> Assessment {
        let mut findings = Vec::new();
        let mut failing: BTreeMap<EsKind, usize> = BTreeMap::new();
        let mut found = |mut finding: Finding| {
            // The cluster's clock can be ahead: such a time would rank first until it passed.
            finding.since = finding.since.map(|since| since.min(now));
            *failing.entry(finding.subject.kind).or_default() += 1;
            findings.push(finding);
        };

        let mut broken_stores: BTreeMap<&StoreKey, Subject> = BTreeMap::new();
        for store in self
            .secret_stores
            .items()
            .iter()
            .chain(self.cluster_secret_stores.items())
        {
            if let Readiness::NotReady { reason, since } = &store.ready {
                let subject = store_subject(store);
                broken_stores.insert(&store.key, subject.clone());
                found(Finding {
                    subject,
                    failures: vec![Failure::StoreNotReady {
                        reason: reason.clone(),
                    }],
                    since: *since,
                    behind: None,
                });
            }
        }

        let mut failing_parents: BTreeMap<&str, Subject> = BTreeMap::new();
        for ces in self.cluster_external_secrets.items() {
            let mut failures = Vec::new();
            if !ces.failed_namespaces.is_empty() {
                failures.push(Failure::NamespacesFailing {
                    namespaces: ces.failed_namespaces.clone(),
                });
            } else if let Readiness::NotReady { reason, .. } = &ces.ready {
                failures.push(Failure::SyncFailed {
                    reason: reason.clone(),
                });
            }
            if !failures.is_empty() {
                let subject = Subject {
                    kind: EsKind::ClusterExternalSecret,
                    namespace: None,
                    name: ces.name.clone(),
                    uid: ces.uid.clone(),
                };
                failing_parents.insert(&ces.name, subject.clone());
                found(Finding {
                    subject,
                    failures,
                    since: ces.ready.not_ready_since(),
                    behind: None,
                });
            }
        }

        for es in self.external_secrets.items() {
            let failures = self.external_secret_failures(es, now);
            if failures.is_empty() {
                continue;
            }
            let since = failures.iter().find_map(|failure| match failure {
                Failure::Stale(stale) => Some(stale.last_synced),
                _ => es.ready.not_ready_since(),
            });
            // A broken store is the likelier cause, so it comes first; the first broken store
            // in key order takes a resource that reads from several.
            let behind = es
                .stores
                .iter()
                .find_map(|key| broken_stores.get(key))
                .or_else(|| {
                    es.made_by
                        .as_deref()
                        .and_then(|parent| failing_parents.get(parent))
                })
                .cloned();
            found(Finding {
                subject: Subject {
                    kind: EsKind::ExternalSecret,
                    namespace: Some(es.namespace.clone()),
                    name: es.name.clone(),
                    uid: es.uid.clone(),
                },
                failures,
                since,
                behind,
            });
        }
        findings.sort_by(|a, b| a.subject.cmp(&b.subject));

        let mut grouped: BTreeMap<&Subject, usize> = BTreeMap::new();
        for finding in &findings {
            if let Some(behind) = &finding.behind {
                *grouped.entry(behind).or_default() += 1;
            }
        }
        let problems: Vec<EsProblem> = findings
            .iter()
            .filter(|f| f.behind.is_none())
            .map(|f| EsProblem {
                subject: f.subject.clone(),
                failures: f.failures.clone(),
                since: f.since,
                affected: grouped.get(&f.subject).copied().unwrap_or(0),
            })
            .collect();

        let counts = EsKind::ALL
            .into_iter()
            .map(|kind| {
                let total = match kind {
                    EsKind::ExternalSecret => count(&self.external_secrets),
                    EsKind::ClusterExternalSecret => count(&self.cluster_external_secrets),
                    EsKind::SecretStore => count(&self.secret_stores),
                    EsKind::ClusterSecretStore => count(&self.cluster_secret_stores),
                };
                let count = match total {
                    Ok(Some(total)) => KindCount::Counted {
                        total,
                        failing: failing.get(&kind).copied().unwrap_or(0),
                    },
                    Ok(None) => KindCount::NotServed,
                    Err(gap) => KindCount::Unreadable(gap),
                };
                (kind, count)
            })
            .collect();

        Assessment {
            findings,
            problems,
            counts,
            targets_unchecked: self
                .secrets
                .unknown()
                .map(|(namespace, secret, gap)| UncheckedTarget {
                    namespace: namespace.to_owned(),
                    secret: secret.to_owned(),
                    gap: gap.clone(),
                })
                .collect(),
        }
    }

    /// An `ExternalSecret`'s failures, one cause where one explains the other (see
    /// [`Failure`]).
    fn external_secret_failures(&self, es: &ExternalSecret, now: Timestamp) -> Vec<Failure> {
        let sync_failed = match &es.ready {
            Readiness::NotReady { reason, .. } if !es.target_deleted_on_purpose() => {
                Some(Failure::SyncFailed {
                    reason: reason.clone(),
                })
            }
            _ => None,
        };
        let missing = self
            .target_missing(es, now)
            .then(|| Failure::TargetMissing {
                secret: es.target.clone(),
            });
        let missing_is_the_cause =
            es.creation == CreationPolicy::Merge || es.operator_reports_target_missing();
        let cause = match (sync_failed, missing) {
            (_, Some(missing)) if missing_is_the_cause => Some(missing),
            (Some(sync_failed), _) => Some(sync_failed),
            (None, missing) => missing,
        };
        match cause {
            Some(cause) => vec![cause],
            None => stale(es, now).map(Failure::Stale).into_iter().collect(),
        }
    }

    /// The target should exist and is not there: the operator says so (`SecretMissing`), or
    /// the creation policy makes one, the resource synced at least [`TARGET_MISSING_GRACE`]
    /// ago, and its check found none. A target the operator deleted on purpose is not
    /// missing, nor one that is not a Secret.
    fn target_missing(&self, es: &ExternalSecret, now: Timestamp) -> bool {
        if !es.checks_target() || es.target_deleted_on_purpose() {
            return false;
        }
        let exists = self.secrets.exists(&es.namespace, &es.target);
        if es.operator_reports_target_missing() {
            return exists != Some(true);
        }
        exists == Some(false) && target_grace_passed(es, now)
    }
}

fn store_subject(store: &SecretStore) -> Subject {
    Subject {
        kind: store.key.kind(),
        namespace: store.key.namespace().map(str::to_owned),
        name: store.key.name.clone(),
        uid: store.uid.clone(),
    }
}

/// The number listed, `None` when not served, or why it could not be listed.
fn count<T>(read: &KindRead<T>) -> Result<Option<usize>, ReadGap> {
    match read {
        KindRead::NotServed => Ok(None),
        KindRead::Listed(items) => Ok(Some(items.len())),
        KindRead::Unreadable(gap) => Err(gap.clone()),
    }
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
