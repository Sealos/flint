//! Judging an [`Inventory`] (ADR-0023): which resources are failing, and the problems to raise,
//! with failures behind a broken store grouped under that store.
//!
//! A resource is failing when:
//!
//! - its sync failed (an `ExternalSecret` or `ClusterExternalSecret` whose `Ready` is `False`);
//! - it is a store whose `Ready` is `False`;
//! - it is a `ClusterExternalSecret` with failing namespaces;
//! - it is an `ExternalSecret` whose target Secret should exist and does not (see
//!   [`Finding`]);
//! - it is a periodically refreshed `ExternalSecret` that is stale ([`stale`]).
//!
//! Pure and synchronous: the caller supplies the clock.

// module-tests: health_tests.rs

use std::collections::BTreeMap;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use super::EsKind;
use super::model::{ExternalSecret, RefreshInterval, RefreshPolicy, SecretStore, StoreKey};
use super::read::{Inventory, KindRead, ReadGap};

/// How late a periodic refresh must be, at least, before the resource is stale. Keeps short
/// intervals and small clock differences from raising alarms.
pub const STALE_MIN_LATE: SignedDuration = SignedDuration::from_secs(5 * 60);

/// How long after its last sync a resource's target Secret may be absent without being
/// reported, for lists taken in an order that misses a Secret the sync just wrote.
pub const TARGET_MISSING_GRACE: SignedDuration = SignedDuration::from_secs(60);

/// Which object a finding or problem is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Subject {
    pub kind: EsKind,
    /// `None` for the cluster-scoped kinds.
    pub namespace: Option<String>,
    pub name: String,
    /// Tells a recreated object from the one before, where the server gave one.
    pub uid: Option<String>,
}

/// Why a resource is failing.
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
    pub last_refresh: Timestamp,
    pub interval: SignedDuration,
    /// How long past the refresh that was due first.
    pub late: SignedDuration,
}

/// One failing resource. The screen lists every one, including those behind a broken store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub subject: Subject,
    pub failures: Vec<Failure>,
    /// The broken store it reads from. Its failures are then part of that store's problem, not
    /// a problem of their own.
    pub behind_store: Option<StoreKey>,
}

/// One problem to show and alert on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsProblem {
    pub subject: Subject,
    pub failures: Vec<Failure>,
    /// For a broken store, how many failing resources are behind it. Zero otherwise.
    pub affected: usize,
}

/// What is known of one kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KindCount {
    NotServed,
    Counted {
        total: usize,
        failing: usize,
    },
    /// It could not be listed: neither healthy nor missing.
    Unreadable(ReadGap),
}

/// The judgement of one cluster's inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    /// Every failing resource, sorted by kind, namespace and name.
    pub findings: Vec<Finding>,
    /// One per broken store, with what is behind it, and one per failing resource not behind a
    /// broken store. Sorted by subject.
    pub problems: Vec<EsProblem>,
    pub counts: BTreeMap<EsKind, KindCount>,
    /// Namespaces whose Secrets could not be listed, so whose targets were not checked.
    pub targets_unchecked: Vec<(String, ReadGap)>,
}

/// Whether a periodically refreshed `ExternalSecret` is stale at `now`: two refresh intervals
/// have passed since its last refresh (the refreshes due after one and two intervals both
/// missed), and the first missed refresh is at least [`STALE_MIN_LATE`] late.
///
/// Never stale: `CreatedOnce` and `OnChange` resources, an interval of zero, a missing or
/// unreadable interval or policy, a resource that never synced, and a last refresh in the
/// future (the clocks disagree).
pub fn stale(es: &ExternalSecret, now: Timestamp) -> Option<Stale> {
    if es.refresh_policy != RefreshPolicy::Periodic {
        return None;
    }
    let RefreshInterval::Every(interval) = es.refresh_interval else {
        return None;
    };
    let last_refresh = es.refresh_time?;
    let elapsed = now.duration_since(last_refresh);
    let two_intervals = interval.checked_mul(2)?;
    let late = elapsed.checked_sub(interval)?;
    (elapsed > two_intervals && late >= STALE_MIN_LATE).then_some(Stale {
        last_refresh,
        interval,
        late,
    })
}

impl Inventory {
    /// Judges every resource at `now`.
    pub fn assess(&self, now: Timestamp) -> Assessment {
        let stores: BTreeMap<&StoreKey, &SecretStore> = self
            .secret_stores
            .items()
            .iter()
            .chain(self.cluster_secret_stores.items())
            .map(|s| (&s.key, s))
            .collect();
        let broken = |key: &StoreKey| stores.get(key).is_some_and(|s| s.ready.is_not_ready());

        let mut findings = Vec::new();
        let mut failing: BTreeMap<EsKind, usize> = BTreeMap::new();
        let mut found = |finding: Finding| {
            *failing.entry(finding.subject.kind).or_default() += 1;
            findings.push(finding);
        };

        for store in self
            .secret_stores
            .items()
            .iter()
            .chain(self.cluster_secret_stores.items())
        {
            if let super::model::Readiness::NotReady { reason } = &store.ready {
                found(Finding {
                    subject: Subject {
                        kind: store.key.kind(),
                        namespace: store.key.namespace().map(str::to_owned),
                        name: store.key.name.clone(),
                        uid: store.uid.clone(),
                    },
                    failures: vec![Failure::StoreNotReady {
                        reason: reason.clone(),
                    }],
                    behind_store: None,
                });
            }
        }

        for ces in self.cluster_external_secrets.items() {
            let mut failures = Vec::new();
            if !ces.failed_namespaces.is_empty() {
                failures.push(Failure::NamespacesFailing {
                    namespaces: ces.failed_namespaces.clone(),
                });
            } else if let super::model::Readiness::NotReady { reason } = &ces.ready {
                failures.push(Failure::SyncFailed {
                    reason: reason.clone(),
                });
            }
            if !failures.is_empty() {
                found(Finding {
                    subject: Subject {
                        kind: EsKind::ClusterExternalSecret,
                        namespace: None,
                        name: ces.name.clone(),
                        uid: ces.uid.clone(),
                    },
                    failures,
                    behind_store: None,
                });
            }
        }

        for es in self.external_secrets.items() {
            let failures = self.external_secret_failures(es, now);
            if !failures.is_empty() {
                found(Finding {
                    subject: Subject {
                        kind: EsKind::ExternalSecret,
                        namespace: Some(es.namespace.clone()),
                        name: es.name.clone(),
                        uid: es.uid.clone(),
                    },
                    failures,
                    behind_store: es.store.clone().filter(|key| broken(key)),
                });
            }
        }
        findings.sort_by(|a, b| a.subject.cmp(&b.subject));

        let mut behind: BTreeMap<&StoreKey, usize> = BTreeMap::new();
        for finding in &findings {
            if let Some(key) = &finding.behind_store {
                *behind.entry(key).or_default() += 1;
            }
        }
        let mut problems: Vec<EsProblem> = findings
            .iter()
            .filter(|f| f.behind_store.is_none())
            .map(|f| EsProblem {
                subject: f.subject.clone(),
                failures: f.failures.clone(),
                affected: store_key_of(&f.subject)
                    .and_then(|key| behind.get(&key).copied())
                    .unwrap_or(0),
            })
            .collect();
        problems.sort_by(|a, b| a.subject.cmp(&b.subject));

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
                .map(|(ns, gap)| (ns.to_owned(), gap.clone()))
                .collect(),
        }
    }

    fn external_secret_failures(&self, es: &ExternalSecret, now: Timestamp) -> Vec<Failure> {
        let mut failures = Vec::new();
        if let super::model::Readiness::NotReady { reason } = &es.ready {
            failures.push(Failure::SyncFailed {
                reason: reason.clone(),
            });
        }
        if self.target_missing(es, now) {
            failures.push(Failure::TargetMissing {
                secret: es.target.clone(),
            });
        }
        if let Some(stale) = stale(es, now) {
            failures.push(Failure::Stale(stale));
        }
        failures
    }

    /// The target should exist (the creation policy makes one and the resource synced at least
    /// [`TARGET_MISSING_GRACE`] ago), its namespace's Secrets were listed, and it is not there.
    /// A target the operator deleted on purpose is not missing.
    fn target_missing(&self, es: &ExternalSecret, now: Timestamp) -> bool {
        es.creation.expects_target()
            && !es.target_deleted_on_purpose()
            && es
                .refresh_time
                .is_some_and(|synced| now.duration_since(synced) >= TARGET_MISSING_GRACE)
            && self.secrets.exists(&es.namespace, &es.target) == Some(false)
    }
}

/// The store a subject is, if it is one.
fn store_key_of(subject: &Subject) -> Option<StoreKey> {
    let scope = match subject.kind {
        EsKind::SecretStore => super::model::StoreScope::Namespaced(subject.namespace.clone()?),
        EsKind::ClusterSecretStore => super::model::StoreScope::Cluster,
        _ => return None,
    };
    Some(StoreKey {
        scope,
        name: subject.name.clone(),
    })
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
