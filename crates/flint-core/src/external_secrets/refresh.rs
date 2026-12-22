//! Refresh `ExternalSecret`s now (#944, ADR-0023, UP-131).
//!
//! The operator syncs an `ExternalSecret` again whenever its metadata changes. Its documentation
//! ("Manual Refresh" on the `ExternalSecret` API page, and the FAQ) has a refresh asked for by
//! setting the `force-sync` annotation to a new value, the current Unix time:
//! `kubectl annotate es my-es force-sync=$(date +%s) --overwrite`. A refresh here is that and
//! nothing else: a JSON Merge Patch of `force-sync` alone, run through the write gate as any
//! resource action is (`write_actions`), with a server dry run at review.
//!
//! - One `ExternalSecret`: [`CoreHandle::review_write_on`] with
//!   [`WriteProposal::RefreshExternalSecret`], bound to the read the screen drew it from.
//! - Everything failing or stale behind one store in one cluster ([`behind_store`]):
//!   [`CoreHandle::review_refresh`] reviews each target on the same read and returns one
//!   [`RefreshReview`] listing them all; [`CoreHandle::run_refresh`] runs them one at a time and
//!   says what became of each ([`RefreshResult`]). Nothing is retried. A refusal of the gate
//!   itself (the cluster locked, the connection changed, the credential changed) stops the run:
//!   the targets after it are not tried.
//!
//! A `CreatedOnce` resource is refreshed only in the cases the operator lists, so a refresh
//! may do nothing there; that is the operator's call, not refused here.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use serde_json::{Value, json};

use super::health::Assessment;
use super::model::StoreKey;
use super::read::Inventory;
use super::{EsKind, GROUP};
use crate::ClusterId;
use crate::handle::CoreHandle;
use crate::write::{
    ReadBinding, WriteError, WriteOutcome, WriteProposal, WriteReview, WriteTarget,
};

/// The annotation the operator's documentation sets to have an `ExternalSecret` synced now.
pub const FORCE_SYNC: &str = "force-sync";

/// The most `ExternalSecret`s one refresh reviews: a store with more is refreshed in parts.
pub const MAX_TARGETS: usize = 100;

/// Whether `resource` is the operator's `ExternalSecret`, at any version.
pub(crate) fn is_external_secret(resource: &kube::api::ApiResource) -> bool {
    resource.group == GROUP && resource.plural == EsKind::ExternalSecret.plural()
}

fn raw(object: &Value) -> Option<&Value> {
    object.pointer("/metadata/annotations")?.get(FORCE_SYNC)
}

/// The `force-sync` annotation of `object`, if it has one.
pub fn current(object: &Value) -> Option<String> {
    raw(object).and_then(Value::as_str).map(str::to_owned)
}

/// What a review of a refresh of `live` binds it to, exactly as read: the raw annotation, so a
/// refresh someone else asked for since is a conflict.
pub(crate) fn binding(live: &Value) -> Value {
    json!({"annotations": {FORCE_SYNC: raw(live).cloned().unwrap_or(Value::Null)}})
}

/// The value a refresh of `live` at `now` sets: the Unix time in seconds, as the operator's
/// documentation has it, or one past the value there if that is not older. A value equal to the
/// one there would change nothing, and the operator would not sync.
pub(crate) fn stamp(live: &Value, now: jiff::Timestamp) -> String {
    let now = now.as_second();
    let after = current(live)
        .and_then(|value| value.trim().parse::<i64>().ok())
        .and_then(|there| there.checked_add(1))
        .filter(|next| *next > now);
    after.unwrap_or(now).to_string()
}

/// The JSON Merge Patch of a refresh to `value`, bound to the object's `uid`: the annotation
/// alone.
pub(crate) fn patch(uid: &str, value: &str) -> Value {
    json!({"metadata": {"uid": uid, "annotations": {FORCE_SYNC: value}}})
}

/// Whether the cluster kept the refresh: `written` has the annotation as sent.
pub(crate) fn kept(written: &Value, sent: &str) -> bool {
    raw(written).and_then(Value::as_str) == Some(sent)
}

/// When `object` last synced, as its status says.
pub(crate) fn last_sync(object: &Value) -> Option<jiff::Timestamp> {
    super::model::ExternalSecret::from_object(object)?.refresh_time
}

/// One `ExternalSecret` to refresh.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefreshTarget {
    pub namespace: String,
    pub name: String,
    /// Its uid as read, where the server gave one: another object of the same name is refused.
    pub uid: Option<String>,
}

impl RefreshTarget {
    /// The write target of this `ExternalSecret` on `cluster`, as read at `read`.
    pub fn write_target(&self, cluster: &str, read: &ReadBinding) -> WriteTarget {
        WriteTarget {
            cluster: cluster.into(),
            server: read.pin.server.clone(),
            kind: EsKind::ExternalSecret.id(),
            namespace: Some(self.namespace.clone()),
            name: self.name.clone(),
            uid: self.uid.clone(),
            resource_version: None,
        }
    }
}

/// Whether the `ExternalSecret` `object` reads from `store` ([`ExternalSecret::stores`]).
///
/// [`ExternalSecret::stores`]: super::model::ExternalSecret::stores
pub(crate) fn reads_from(object: &Value, store: &StoreKey) -> bool {
    super::model::ExternalSecret::from_object(object).is_some_and(|es| es.stores.contains(store))
}

/// The `ExternalSecret`s a refresh behind each store covers: each that reads from it and is
/// failing (its sync failed, its target Secret is missing) or stale, as `assessment` judged
/// `inventory`. Each list is sorted by namespace and name; a store with none is left out. One
/// pass over both.
pub fn by_store(
    inventory: &Inventory,
    assessment: &Assessment,
) -> BTreeMap<StoreKey, Vec<RefreshTarget>> {
    let failing: BTreeSet<(&str, &str, Option<&str>)> = assessment
        .findings
        .iter()
        .filter(|finding| finding.subject.kind == EsKind::ExternalSecret)
        .filter(|finding| !finding.failures.is_empty())
        .filter_map(|finding| {
            let subject = &finding.subject;
            Some((
                subject.namespace.as_deref()?,
                subject.name.as_str(),
                subject.uid.as_deref(),
            ))
        })
        .collect();
    let mut stores: BTreeMap<StoreKey, Vec<RefreshTarget>> = BTreeMap::new();
    for es in inventory.external_secrets.items() {
        if !failing.contains(&(es.namespace.as_str(), es.name.as_str(), es.uid.as_deref())) {
            continue;
        }
        for store in &es.stores {
            stores
                .entry(store.clone())
                .or_default()
                .push(RefreshTarget {
                    namespace: es.namespace.clone(),
                    name: es.name.clone(),
                    uid: es.uid.clone(),
                });
        }
    }
    for targets in stores.values_mut() {
        targets.sort();
        targets.dedup();
    }
    stores
}

/// [`by_store`] for one store.
pub fn behind_store(
    inventory: &Inventory,
    assessment: &Assessment,
    store: &StoreKey,
) -> Vec<RefreshTarget> {
    by_store(inventory, assessment)
        .remove(store)
        .unwrap_or_default()
}

/// Whether `error` is the write gate's, not the object's: the cluster locked or gone, the
/// connection or credential changed. Nothing more is reviewed or written once one comes back.
pub fn stops_all(error: &WriteError) -> bool {
    matches!(
        error,
        WriteError::Refused(_)
            | WriteError::ConnectionChanged
            | WriteError::KubeconfigUnreadable
            | WriteError::CredentialChanged
            | WriteError::CredentialUnreadable
            | WriteError::IdentityUnverified
            | WriteError::IdentityUnavailable
            | WriteError::NotServed(_)
    )
}

/// One target of a [`RefreshReview`] and its own review.
#[derive(Debug, Clone)]
pub struct RefreshEntry {
    target: RefreshTarget,
    review: Result<WriteReview, WriteError>,
}

impl RefreshEntry {
    pub fn target(&self) -> &RefreshTarget {
        &self.target
    }

    /// Its review: an object that changed, went away or was refused by the server's dry run
    /// is not refreshed, and says why.
    pub fn review(&self) -> Result<&WriteReview, &WriteError> {
        self.review.as_ref()
    }
}

/// The review of a refresh of several `ExternalSecret`s on one cluster: every target, each with
/// its own review, on one read. Only [`CoreHandle::review_refresh`] makes one.
#[derive(Debug, Clone)]
pub struct RefreshReview {
    cluster: ClusterId,
    read: ReadBinding,
    store: StoreKey,
    entries: Vec<RefreshEntry>,
}

impl RefreshReview {
    pub fn cluster(&self) -> &ClusterId {
        &self.cluster
    }

    /// The API server every target was reviewed on.
    pub fn server(&self) -> Option<&str> {
        self.read.pin.server.as_deref()
    }

    /// The store every target was reviewed as reading from.
    pub fn store(&self) -> &StoreKey {
        &self.store
    }

    /// Every target, in the order asked for.
    pub fn entries(&self) -> &[RefreshEntry] {
        &self.entries
    }

    /// How many targets a run would write to: those whose review went through.
    pub fn runnable(&self) -> usize {
        self.entries.iter().filter(|e| e.review.is_ok()).count()
    }
}

/// What became of one target of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefreshResult {
    /// The annotation was written.
    Refreshed(Box<WriteOutcome>),
    /// Its write failed or was refused; it was sent at most once.
    Failed(WriteError),
    /// Its review did not go through, so it was not tried.
    NotReviewed(WriteError),
    /// The run stopped before it (the gate refused an earlier target), so it was not tried.
    NotTried,
}

impl CoreHandle {
    /// Reviews a refresh of each of `targets` on `cluster`, all on `read`, the read the screen
    /// drew them from ([`Self::review_write_on`]): each is read live and dry-run by the server.
    /// One that changed, went away or was refused is listed with why. A refusal of the gate
    /// itself refuses the whole review, as does an empty list or one longer than
    /// [`MAX_TARGETS`]. Changes nothing. Works on any executor.
    pub fn review_refresh(
        &self,
        cluster: &str,
        read: &ReadBinding,
        store: &StoreKey,
        targets: Vec<RefreshTarget>,
    ) -> impl Future<Output = Result<RefreshReview, WriteError>> + Send + use<> {
        let core = self.clone();
        let cluster: ClusterId = cluster.into();
        let read = read.clone();
        let store = store.clone();
        async move {
            if targets.is_empty() {
                return Err(WriteError::Rejected("nothing to refresh".to_owned()));
            }
            if targets.len() > MAX_TARGETS {
                return Err(WriteError::Rejected(format!(
                    "one refresh covers at most {MAX_TARGETS} ExternalSecrets"
                )));
            }
            let mut entries = Vec::with_capacity(targets.len());
            for target in targets {
                let review = core
                    .review_write_on(
                        target.write_target(&cluster, &read),
                        WriteProposal::RefreshExternalSecret {
                            store: Some(store.clone()),
                        },
                        &read,
                    )
                    .await;
                if let Err(error) = &review
                    && stops_all(error)
                {
                    return Err(error.clone());
                }
                entries.push(RefreshEntry { target, review });
            }
            Ok(RefreshReview {
                cluster,
                read,
                store,
                entries,
            })
        }
    }

    /// Runs a reviewed refresh, one target at a time in its order, and says what became of each.
    /// The gate is asked again before every request, on the review's read, pin and credential;
    /// nothing is retried. Once the gate refuses ([`stops_all`]), the targets after it are not
    /// tried. Works on any executor.
    pub fn run_refresh(
        &self,
        review: RefreshReview,
    ) -> impl Future<Output = Vec<(RefreshTarget, RefreshResult)>> + Send + 'static {
        self.run_refresh_reporting(review, |_| {})
    }

    /// [`Self::run_refresh`], telling `progress` after each target how many had their turn, which
    /// changes nothing it does.
    pub fn run_refresh_reporting(
        &self,
        review: RefreshReview,
        progress: impl Fn(usize) + Send + 'static,
    ) -> impl Future<Output = Vec<(RefreshTarget, RefreshResult)>> + Send + 'static {
        let core = self.clone();
        async move {
            let mut results = Vec::with_capacity(review.entries.len());
            let mut stopped = false;
            for entry in review.entries {
                let result = match entry.review {
                    Err(error) => RefreshResult::NotReviewed(error),
                    Ok(_) if stopped => RefreshResult::NotTried,
                    Ok(reviewed) => match core.run_write(reviewed.into_intent()).await {
                        Ok(outcome) => RefreshResult::Refreshed(Box::new(outcome)),
                        Err(error) => {
                            stopped = stops_all(&error);
                            RefreshResult::Failed(error)
                        }
                    },
                };
                results.push((entry.target, result));
                progress(results.len());
            }
            results
        }
    }
}

#[cfg(test)]
mod tests {
    use k8s_openapi::jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::external_secrets::model::{ExternalSecret, StoreScope};
    use crate::external_secrets::read::KindRead;
    use crate::protection::WriteRefusal;

    fn es(annotations: Value) -> Value {
        json!({"metadata": {"name": "api", "namespace": "shop", "uid": "u",
                            "annotations": annotations}})
    }

    // covers UP-131: the value set is the Unix time in seconds, as the operator's documentation
    // has it, and always another value than the one there, or nothing would change.
    #[test]
    fn a_refresh_always_sets_a_new_value() {
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        assert_eq!(stamp(&es(json!({})), now), "1800000000");
        assert_eq!(
            stamp(&es(json!({FORCE_SYNC: "1700000000"})), now),
            "1800000000"
        );
        assert_eq!(
            stamp(&es(json!({FORCE_SYNC: "1800000000"})), now),
            "1800000001"
        );
        assert_eq!(
            stamp(&es(json!({FORCE_SYNC: "1900000000"})), now),
            "1900000001"
        );
        assert_eq!(stamp(&es(json!({FORCE_SYNC: "soon"})), now), "1800000000");
        assert_eq!(
            stamp(&es(json!({FORCE_SYNC: i64::MAX.to_string()})), now),
            "1800000000",
            "no overflow: the value there is not a time"
        );
    }

    // covers UP-131: the patch is the annotation alone, bound to the uid, and the binding is the
    // raw annotation read.
    #[test]
    fn the_patch_is_the_annotation_alone() {
        assert_eq!(
            patch("u", "17"),
            json!({"metadata": {"uid": "u", "annotations": {FORCE_SYNC: "17"}}})
        );
        assert_eq!(
            binding(&es(json!({"team": "a"}))),
            json!({"annotations": {FORCE_SYNC: null}})
        );
        assert_eq!(
            binding(&es(json!({FORCE_SYNC: "5"}))),
            json!({"annotations": {FORCE_SYNC: "5"}})
        );
        assert!(kept(&es(json!({FORCE_SYNC: "17"})), "17"));
        assert!(!kept(&es(json!({FORCE_SYNC: "16"})), "17"));
        assert!(!kept(&es(json!({})), "17"));
    }

    fn external_secret(name: &str, store: &str, ok: bool, refreshed: &str) -> ExternalSecret {
        ExternalSecret::from_object(&json!({
            "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
            "spec": {"secretStoreRef": {"name": store}, "refreshInterval": "1h",
                     "target": {"name": format!("{name}-creds")}},
            "status": {"refreshTime": refreshed, "conditions": [{"type": "Ready",
                "status": if ok { "True" } else { "False" }, "reason": "SecretSynced"}]},
        }))
        .unwrap()
    }

    // covers UP-131: a store's refresh covers what reads from it and fails or is stale, and
    // nothing healthy or behind another store.
    #[test]
    fn behind_a_store_are_its_failing_and_stale_readers() {
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let recent = now.checked_sub(SignedDuration::from_mins(5)).unwrap();
        let old = now.checked_sub(SignedDuration::from_hours(5)).unwrap();
        let inventory = Inventory {
            external_secrets: KindRead::Listed(vec![
                external_secret("failing", "vault", false, &recent.to_string()),
                external_secret("stale", "vault", true, &old.to_string()),
                external_secret("healthy", "vault", true, &recent.to_string()),
                external_secret("elsewhere", "other", false, &recent.to_string()),
            ]),
            ..Inventory::default()
        };
        let mut assessment = inventory.assess(now);
        let store = StoreKey {
            scope: StoreScope::Namespaced("shop".into()),
            name: "vault".into(),
        };
        let names = |targets: Vec<RefreshTarget>| -> Vec<String> {
            targets.into_iter().map(|t| t.name).collect()
        };
        assert_eq!(
            names(behind_store(&inventory, &assessment, &store)),
            ["failing", "stale"]
        );
        // A finding whose object was replaced since (another uid) is not the one listed.
        for finding in &mut assessment.findings {
            finding.subject.uid = Some("uid-replaced".into());
        }
        assert!(behind_store(&inventory, &assessment, &store).is_empty());
        let other_scope = StoreKey {
            scope: StoreScope::Cluster,
            name: "vault".into(),
        };
        assert!(behind_store(&inventory, &inventory.assess(now), &other_scope).is_empty());
    }

    // covers UP-131: the gate's own refusals stop everything; an object's do not.
    #[test]
    fn only_the_gates_refusals_stop_a_run() {
        let protected = WriteError::Refused(WriteRefusal::Protected {
            cluster: "prod".into(),
        });
        assert!(stops_all(&protected));
        assert!(stops_all(&WriteError::ConnectionChanged));
        assert!(stops_all(&WriteError::CredentialChanged));
        for per_object in [
            WriteError::Conflict,
            WriteError::Gone,
            WriteError::Replaced,
            WriteError::Rejected("denied by a webhook".into()),
            WriteError::Failed("timed out".into()),
        ] {
            assert!(!stops_all(&per_object), "{per_object:?}");
        }
    }
}
