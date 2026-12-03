//! What a destructive change reaches beyond its object (#1072), read live for its review: what a
//! Namespace holds, the custom resources a definition takes with it, whether a claim's volume is
//! kept, the autoscalers that will override a scale, and the pods a drain evicts or leaves to a
//! PodDisruptionBudget.
//!
//! These reads are only reads, and only for the confirmation to say: nothing here decides or
//! allows anything, and the write's own re-read and the gate are unchanged. Every request still
//! asks the review's gate for its client, so a review whose connection moved stops here as it
//! would anywhere else. A read that fails, is refused or takes too long is kept as a [`Gap`]: it
//! never reads as "nothing affected". All of them together take at most [`BUDGET`].

use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, StatefulSet};
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{
    ConfigMap, PersistentVolume, PersistentVolumeClaim, Pod, Secret, Service,
};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use kube::api::{ApiResource, DynamicObject, ListParams};
use kube::core::{Selector, SelectorExt as _};
use kube::{Resource, ResourceExt as _};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::Instant;

use crate::SafeErrorText;
use crate::api_error::{ApiError, ApiErrorKind};
use crate::api_path;
use crate::autoscaler_hold::{self, HoldState};
use crate::cluster::ClusterError;
use crate::read::{KindId, KindInfo};
use crate::write::{ResourceChange, WriteError, WriteTarget};
use crate::write_actions::{self, ActionGate, BlockedReason, DrainOptions, PodName, PodPlan};

/// How long all the reads of one review may take together: past it, what is left unread is a
/// [`Gap::TimedOut`], and the confirmation opens.
pub const BUDGET: Duration = Duration::from_secs(10);
/// Objects per page of a list.
const PAGE: u32 = 500;
/// Pages read of one list; past them, a count says "at least".
const MAX_PAGES: usize = 4;
/// How many objects a count names.
pub const NAMED: usize = 5;

/// Why something was not read: said as it is, never as nothing found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Gap {
    /// RBAC does not allow it.
    Forbidden,
    /// The API server says there is no such object or kind.
    NotFound,
    /// No answer within the time left of [`BUDGET`].
    TimedOut,
    /// Anything else, worded safely.
    Failed(SafeErrorText),
}

impl Gap {
    fn of(error: &kube::Error) -> Gap {
        match error {
            // In fixed words: a parse error can quote the answer.
            kube::Error::FromUtf8(_) | kube::Error::SerdeError(_) => unreadable(),
            _ => match ApiError::from_kube(error) {
                Some(api) if api.kind() == ApiErrorKind::Forbidden => Gap::Forbidden,
                Some(api) if api.code == 404 => Gap::NotFound,
                _ => Gap::Failed(ClusterError::kube_ref(error).summary()),
            },
        }
    }

    fn failed(text: &str) -> Gap {
        Gap::Failed(SafeErrorText::reduced(text))
    }
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gap::Forbidden => f.write_str("not allowed to read it"),
            Gap::NotFound => f.write_str("the API server does not have it"),
            Gap::TimedOut => f.write_str("no answer in time"),
            Gap::Failed(text) => f.write_str(text.as_str()),
        }
    }
}

fn unreadable() -> Gap {
    Gap::failed("the API server's answer could not be read")
}

/// What was read, or why it was not.
pub type Reading<T> = Result<T, Gap>;

/// How many objects a list held: `at_least` when it was longer than Flint reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count {
    pub n: usize,
    pub at_least: bool,
}

/// Objects found, by `namespace/name` (or name), the first [`NAMED`] of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub count: Count,
    pub named: Vec<String>,
}

/// What happens to a claim's volume when the claim is deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Volume {
    /// No volume is bound to the claim.
    Unbound,
    /// The claim names a volume that does not exist.
    Missing { name: String },
    /// Bound to `name`, whose reclaim policy is `policy` (`Delete`, `Retain`, `Recycle`, or
    /// whatever the volume says).
    Bound { name: String, policy: String },
}

/// Which kind of autoscaler sets a workload's replicas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoscalerKind {
    HorizontalPodAutoscaler,
    ScaledObject,
}

/// An autoscaler whose target is the object being scaled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Autoscaler {
    pub kind: AutoscalerKind,
    pub namespace: String,
    pub name: String,
    pub state: HoldState,
}

/// What a drain does with the node's pods, as listed for the review.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainPods {
    pub evicted: usize,
    /// Left on the node: no controller, and Force is off.
    pub unmanaged: usize,
    /// Left on the node: `emptyDir` data, and Delete emptyDir data is off.
    pub local_storage: usize,
    /// DaemonSet and mirror pods, which a drain leaves.
    pub skipped: usize,
}

/// A PodDisruptionBudget that does not allow evicting every pod it covers that the drain would
/// evict: some of them stay on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budget {
    pub namespace: String,
    pub name: String,
    /// Disruptions it allows now.
    pub allowed: u32,
    /// The pods it covers that the drain would evict, by `namespace/name`.
    pub pods: Vec<String>,
}

/// One kind a Namespace holds, as counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The kind, plural (`Pods`).
    pub kind: &'static str,
    pub count: Reading<Count>,
}

/// What a reviewed change reaches beyond its object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlastRadius {
    /// Nothing is read for this change.
    #[default]
    None,
    /// Deleting a Namespace deletes all it holds: the kinds counted, and others not counted.
    Namespace(Vec<Held>),
    /// Deleting a CustomResourceDefinition deletes every custom resource of it (`kind`).
    Definition {
        kind: String,
        objects: Reading<Found>,
    },
    /// Deleting a PersistentVolumeClaim, and what that does to its volume.
    Claim(Reading<Volume>),
    /// A scale, and the autoscalers that will set the count back. `scaled_objects` is `None`
    /// where the cluster serves no KEDA ScaledObjects.
    Scale {
        autoscalers: Reading<Vec<Autoscaler>>,
        scaled_objects: Option<Reading<Vec<Autoscaler>>>,
    },
    /// A drain: its pods, and the budgets that keep some of them on the node.
    Drain {
        pods: Reading<DrainPods>,
        budgets: Reading<Vec<Budget>>,
    },
}

/// The kinds a Namespace deletion counts, in the order said.
fn namespace_kinds() -> [(&'static str, ApiResource); 10] {
    [
        ("Pods", ApiResource::erase::<Pod>(&())),
        ("Deployments", ApiResource::erase::<Deployment>(&())),
        ("StatefulSets", ApiResource::erase::<StatefulSet>(&())),
        ("DaemonSets", ApiResource::erase::<DaemonSet>(&())),
        ("Jobs", ApiResource::erase::<Job>(&())),
        ("CronJobs", ApiResource::erase::<CronJob>(&())),
        ("Services", ApiResource::erase::<Service>(&())),
        (
            "PersistentVolumeClaims",
            ApiResource::erase::<PersistentVolumeClaim>(&()),
        ),
        ("ConfigMaps", ApiResource::erase::<ConfigMap>(&())),
        ("Secrets", ApiResource::erase::<Secret>(&())),
    ]
}

/// The time left of [`BUDGET`] for one review's reads.
struct Clock {
    until: Instant,
}

impl Clock {
    fn start() -> Self {
        Clock {
            until: Instant::now() + BUDGET,
        }
    }

    fn left(&self) -> Option<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }
}

/// Reads what `change` to `live` (`target`, of `kind`) reaches. `scaled_objects` is the cluster's
/// KEDA ScaledObject kind, if it serves one. A refusal of the gate ends the review; a read that
/// fails is kept as a [`Gap`].
pub(crate) async fn read(
    gate: &mut impl ActionGate,
    kind: &KindInfo,
    target: &WriteTarget,
    live: &Value,
    change: &ResourceChange,
    scaled_objects: Option<&KindInfo>,
) -> Result<BlastRadius, WriteError> {
    let clock = Clock::start();
    let id = kind.id();
    Ok(match change {
        ResourceChange::Delete if id == KindId::namespaces() => {
            namespace(gate, &clock, &target.name).await?
        }
        ResourceChange::Delete if id == KindId::custom_resource_definitions() => {
            definition(gate, &clock, live).await?
        }
        ResourceChange::Delete if id == KindId::new("", "persistentvolumeclaims") => {
            BlastRadius::Claim(claim(gate, &clock, live).await?)
        }
        ResourceChange::Scale { .. } => scale(gate, &clock, kind, target, scaled_objects).await?,
        ResourceChange::Drain {
            delete_emptydir_data,
            force,
        } => {
            let options = DrainOptions {
                delete_emptydir_data: *delete_emptydir_data,
                force: *force,
                ..Default::default()
            };
            drain(gate, &clock, &target.name, &options).await?
        }
        _ => BlastRadius::None,
    })
}

/// A page of a list: only what is read of it is kept.
#[derive(Deserialize)]
struct Page<T> {
    #[serde(default)]
    metadata: ListMeta,
    #[serde(default = "Vec::new")]
    items: Vec<T>,
}

#[derive(Deserialize, Default)]
struct ListMeta {
    #[serde(default, rename = "continue")]
    continue_: Option<String>,
}

/// An item of a metadata list: its name and namespace, and nothing else.
#[derive(Deserialize)]
struct Named {
    metadata: NamedMeta,
}

#[derive(Deserialize)]
struct NamedMeta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    namespace: Option<String>,
}

impl Named {
    fn shown(&self) -> String {
        match &self.metadata.namespace {
            Some(ns) => format!("{ns}/{}", self.metadata.name),
            None => self.metadata.name.clone(),
        }
    }
}

/// Sends `request` through a client the gate gives now, and parses the answer within the time
/// left. The answer is fetched as text and dropped once parsed, and a parse error is not kept:
/// it can quote the answer.
async fn fetch<T: DeserializeOwned>(
    gate: &mut impl ActionGate,
    clock: &Clock,
    request: http::Request<Vec<u8>>,
) -> Result<Reading<T>, WriteError> {
    let Some(left) = clock.left() else {
        return Ok(Err(Gap::TimedOut));
    };
    let client = gate.client().await?;
    let text = match tokio::time::timeout(left, client.request_text(request)).await {
        Err(_) => return Ok(Err(Gap::TimedOut)),
        Ok(Err(error)) => return Ok(Err(Gap::of(&error))),
        Ok(Ok(text)) => text,
    };
    let parsed = serde_json::from_str(&text);
    drop(text);
    Ok(parsed.map_err(|_| unreadable()))
}

/// Every item of a list at `url`, up to [`MAX_PAGES`] pages: `true` when that was all of it.
/// `metadata` asks for metadata only.
async fn list<T: DeserializeOwned>(
    gate: &mut impl ActionGate,
    clock: &Clock,
    url: &str,
    params: ListParams,
    metadata: bool,
) -> Result<Reading<(Vec<T>, bool)>, WriteError> {
    let mut items = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut params = params.clone().limit(PAGE);
        if let Some(token) = &token {
            params = params.continue_token(token);
        }
        let request = kube::core::Request::new(url);
        let request = if metadata {
            request.list_metadata(&params)
        } else {
            request.list(&params)
        };
        let request = match request {
            Ok(request) => request,
            Err(error) => return Ok(Err(Gap::failed(&error.to_string()))),
        };
        let page: Page<T> = match fetch(gate, clock, request).await? {
            Ok(page) => page,
            Err(gap) => return Ok(Err(gap)),
        };
        items.extend(page.items);
        token = page.metadata.continue_.filter(|t| !t.is_empty());
        if token.is_none() {
            return Ok(Ok((items, true)));
        }
    }
    Ok(Ok((items, false)))
}

/// The objects of `resource` (in `namespace`, or all), counted and the first named.
async fn found(
    gate: &mut impl ActionGate,
    clock: &Clock,
    resource: &ApiResource,
    namespace: Option<&str>,
) -> Result<Reading<Found>, WriteError> {
    if let Err(error) = api_path::validate_resource_path(resource, namespace, None) {
        return Ok(Err(Gap::failed(&error.to_string())));
    }
    let url = DynamicObject::url_path(resource, namespace);
    let listed = list::<Named>(gate, clock, &url, ListParams::default(), true).await?;
    Ok(listed.map(|(items, all)| Found {
        count: Count {
            n: items.len(),
            at_least: !all,
        },
        named: items.iter().take(NAMED).map(Named::shown).collect(),
    }))
}

async fn namespace(
    gate: &mut impl ActionGate,
    clock: &Clock,
    name: &str,
) -> Result<BlastRadius, WriteError> {
    let mut held = Vec::new();
    for (label, resource) in namespace_kinds() {
        let count = found(gate, clock, &resource, Some(name))
            .await?
            .map(|found| found.count);
        held.push(Held { kind: label, count });
    }
    Ok(BlastRadius::Namespace(held))
}

/// The resource a CustomResourceDefinition serves, at its storage version (else its first
/// served one), and its kind.
fn defined_resource(live: &Value) -> Option<(ApiResource, String)> {
    let spec = live.get("spec")?;
    let group = spec.get("group")?.as_str()?;
    let names = spec.get("names")?;
    let plural = names.get("plural")?.as_str()?;
    let kind = names.get("kind")?.as_str()?;
    let versions = spec.get("versions")?.as_array()?;
    let flag = |v: &Value, key: &str| v.get(key).and_then(Value::as_bool) == Some(true);
    let version = versions
        .iter()
        .find(|v| flag(v, "storage") && flag(v, "served"))
        .or_else(|| versions.iter().find(|v| flag(v, "served")))?
        .get("name")?
        .as_str()?;
    Some((
        ApiResource {
            group: group.to_owned(),
            version: version.to_owned(),
            api_version: format!("{group}/{version}"),
            kind: kind.to_owned(),
            plural: plural.to_owned(),
        },
        kind.to_owned(),
    ))
}

async fn definition(
    gate: &mut impl ActionGate,
    clock: &Clock,
    live: &Value,
) -> Result<BlastRadius, WriteError> {
    let Some((resource, kind)) = defined_resource(live) else {
        let kind = live
            .pointer("/spec/names/kind")
            .and_then(Value::as_str)
            .unwrap_or("custom resource")
            .to_owned();
        return Ok(BlastRadius::Definition {
            kind,
            objects: Err(Gap::failed("the definition serves no version to read")),
        });
    };
    let objects = found(gate, clock, &resource, None).await?;
    Ok(BlastRadius::Definition { kind, objects })
}

async fn claim(
    gate: &mut impl ActionGate,
    clock: &Clock,
    live: &Value,
) -> Result<Reading<Volume>, WriteError> {
    let Some(name) = live
        .pointer("/spec/volumeName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Ok(Ok(Volume::Unbound));
    };
    let resource = ApiResource::erase::<PersistentVolume>(&());
    if let Err(error) = api_path::validate_resource_path(&resource, None, Some(name)) {
        return Ok(Err(Gap::failed(&error.to_string())));
    }
    let url = PersistentVolume::url_path(&(), None);
    let request = match kube::core::Request::new(&url).get(name, &Default::default()) {
        Ok(request) => request,
        Err(error) => return Ok(Err(Gap::failed(&error.to_string()))),
    };
    Ok(
        match fetch::<PersistentVolume>(gate, clock, request).await? {
            Ok(volume) => Ok(Volume::Bound {
                name: name.to_owned(),
                // Kubernetes defaults it to Retain for a volume made by hand.
                policy: volume
                    .spec
                    .and_then(|spec| spec.persistent_volume_reclaim_policy)
                    .unwrap_or_else(|| "Retain".to_owned()),
            }),
            Err(Gap::NotFound) => Ok(Volume::Missing {
                name: name.to_owned(),
            }),
            Err(gap) => Err(gap),
        },
    )
}

/// The group of an `apiVersion` (`apps/v1` is `apps`, `v1` the core group).
fn group_of(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(group, _)| group)
}

/// Whether `reference` (a `scaleTargetRef`) names `kind`'s object `name`. A KEDA reference
/// without a kind or `apiVersion` means a Deployment, as KEDA reads it.
fn targets(reference: &Value, kind: &KindInfo, name: &str, keda: bool) -> bool {
    let text = |key: &str| reference.get(key).and_then(Value::as_str);
    let default = |value: Option<&'static str>| if keda { value } else { None };
    let (Some(ref_name), Some(ref_kind), Some(api_version)) = (
        text("name"),
        text("kind").or(default(Some("Deployment"))),
        text("apiVersion").or(default(Some("apps/v1"))),
    ) else {
        return false;
    };
    ref_name == name && ref_kind == kind.kind() && group_of(api_version) == kind.resource.group
}

/// The autoscalers of `resource` in `namespace` whose target is `target`.
async fn autoscalers(
    gate: &mut impl ActionGate,
    clock: &Clock,
    resource: &ApiResource,
    of: AutoscalerKind,
    kind: &KindInfo,
    target: &WriteTarget,
) -> Result<Reading<Vec<Autoscaler>>, WriteError> {
    let namespace = target.namespace.as_deref();
    if let Err(error) = api_path::validate_resource_path(resource, namespace, None) {
        return Ok(Err(Gap::failed(&error.to_string())));
    }
    let url = DynamicObject::url_path(resource, namespace);
    let listed = list::<Value>(gate, clock, &url, ListParams::default(), false).await?;
    let keda = of == AutoscalerKind::ScaledObject;
    let id = KindId::new(&resource.group, &resource.plural);
    Ok(listed.and_then(|(items, all)| {
        if !all {
            return Err(Gap::failed("too many autoscalers to read"));
        }
        Ok(items
            .iter()
            .filter(|item| {
                item.pointer("/spec/scaleTargetRef")
                    .is_some_and(|r| targets(r, kind, &target.name, keda))
            })
            .filter_map(|item| {
                Some(Autoscaler {
                    kind: of,
                    namespace: item.pointer("/metadata/namespace")?.as_str()?.to_owned(),
                    name: item.pointer("/metadata/name")?.as_str()?.to_owned(),
                    state: autoscaler_hold::state(&id, item)?,
                })
            })
            .collect())
    }))
}

async fn scale(
    gate: &mut impl ActionGate,
    clock: &Clock,
    kind: &KindInfo,
    target: &WriteTarget,
    scaled_objects: Option<&KindInfo>,
) -> Result<BlastRadius, WriteError> {
    let hpa = ApiResource::erase::<HorizontalPodAutoscaler>(&());
    let mut found = autoscalers(
        gate,
        clock,
        &hpa,
        AutoscalerKind::HorizontalPodAutoscaler,
        kind,
        target,
    )
    .await?;
    let scaled_objects = match scaled_objects {
        Some(keda) => Some(
            autoscalers(
                gate,
                clock,
                &keda.resource,
                AutoscalerKind::ScaledObject,
                kind,
                target,
            )
            .await?,
        ),
        None => None,
    };
    // The HPA a ScaledObject runs is said once, as that ScaledObject.
    if let (Ok(hpas), Some(Ok(keda))) = (&mut found, &scaled_objects)
        && !keda.is_empty()
    {
        hpas.retain(|hpa| hpa.state != HoldState::ScaledByKeda);
    }
    Ok(BlastRadius::Scale {
        autoscalers: found,
        scaled_objects,
    })
}

/// The pod a budget's list names.
fn pod_shown(name: &PodName) -> String {
    format!("{}/{}", name.namespace, name.name)
}

async fn drain(
    gate: &mut impl ActionGate,
    clock: &Clock,
    node: &str,
    options: &DrainOptions,
) -> Result<BlastRadius, WriteError> {
    let params = ListParams::default().fields(&format!("spec.nodeName={node}"));
    let url = Pod::url_path(&(), None);
    let listed = list::<Pod>(gate, clock, &url, params, false).await?;
    let pods = match listed {
        Ok((pods, true)) => pods,
        Ok((_, false)) => {
            let gap = Gap::failed("too many pods on the node to read");
            return Ok(BlastRadius::Drain {
                pods: Err(gap.clone()),
                budgets: Err(gap),
            });
        }
        Err(gap) => {
            return Ok(BlastRadius::Drain {
                pods: Err(gap.clone()),
                budgets: Err(gap),
            });
        }
    };
    let mut counted = DrainPods::default();
    let mut evicted = Vec::new();
    for pod in &pods {
        match write_actions::plan(pod, options) {
            PodPlan::Evict => {
                counted.evicted += 1;
                evicted.push(pod);
            }
            PodPlan::Skip => counted.skipped += 1,
            PodPlan::Block(BlockedReason::Unmanaged) => counted.unmanaged += 1,
            PodPlan::Block(_) => counted.local_storage += 1,
        }
    }
    let budgets = if evicted.is_empty() {
        Ok(Vec::new())
    } else {
        let url = PodDisruptionBudget::url_path(&(), None);
        let listed =
            list::<PodDisruptionBudget>(gate, clock, &url, ListParams::default(), false).await?;
        match listed {
            Ok((budgets, true)) => Ok(blocking(&budgets, &evicted)),
            Ok((_, false)) => Err(Gap::failed("too many PodDisruptionBudgets to read")),
            Err(gap) => Err(gap),
        }
    };
    Ok(BlastRadius::Drain {
        pods: Ok(counted),
        budgets,
    })
}

/// The budgets that allow fewer disruptions now than the pods of `evicted` they cover.
fn blocking(budgets: &[PodDisruptionBudget], evicted: &[&Pod]) -> Vec<Budget> {
    let mut blocking = Vec::new();
    for budget in budgets {
        let namespace = budget.namespace().unwrap_or_default();
        // A budget with no selector covers no pod; an empty one covers its whole namespace.
        let Some(selector) = budget.spec.as_ref().and_then(|s| s.selector.clone()) else {
            continue;
        };
        let Ok(selector) = Selector::try_from(selector) else {
            continue;
        };
        let empty = BTreeMap::new();
        let mut covered: Vec<String> = evicted
            .iter()
            .filter(|pod| pod.namespace().as_deref() == Some(namespace.as_str()))
            .filter(|pod| selector.matches(pod.metadata.labels.as_ref().unwrap_or(&empty)))
            .map(|pod| pod_shown(&write_actions::pod_name(pod)))
            .collect();
        let allowed = budget.status.as_ref().map_or(0, |s| {
            u32::try_from(s.disruptions_allowed.unwrap_or(0)).unwrap_or(0)
        });
        if covered.len() > allowed as usize {
            covered.sort();
            blocking.push(Budget {
                namespace,
                name: budget.name_any(),
                allowed,
                pods: covered,
            });
        }
    }
    blocking.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    blocking
}

#[cfg(test)]
#[path = "blast_radius_tests.rs"]
mod tests;
