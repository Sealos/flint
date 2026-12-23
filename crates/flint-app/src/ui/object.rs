//! What the generic detail view shows of an object, read from its JSON. GPUI-free so it can be
//! unit tested.

use flint_core::gitops::{self, HelmRelease, ManagedBy, Manager};
use flint_core::redact::{self, is_safe_secret_annotation};
use serde_json::Value;

use super::object_links::{self, ObjectLink, Related};

/// The parts of an object the Overview tab shows.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Overview {
    pub name: String,
    pub namespace: Option<String>,
    pub kind: String,
    pub api_version: String,
    pub uid: String,
    pub created: Option<String>,
    pub resource_version: String,
    pub generation: Option<i64>,
    pub labels: Vec<(String, String)>,
    pub annotations: Vec<(String, String)>,
    pub finalizers: Vec<String>,
    /// When its deletion was asked for: it stays until its finalizers are gone.
    pub deleting: Option<String>,
    pub owners: Vec<Owner>,
    /// The other objects it names: a pod's node, what an autoscaler scales, an
    /// `ExternalSecret`'s stores and target.
    pub related: Vec<Related>,
    /// For Pods: its addresses.
    pub pod_ips: Option<String>,
    pub conditions: Vec<Condition>,
    /// Set for Secrets: the keys of `data` (and `stringData`), with decoded values to reveal.
    pub secret: Option<SecretData>,
    /// For Pods: the containers whose logs can be read, init containers first.
    pub containers: Vec<PodContainer>,
    /// For Pods: each container's image and state, for the Containers section.
    pub container_facts: Vec<ContainerFacts>,
    /// For workloads: the containers of the pod template, init containers first, for the Logs
    /// picker. None of them is the default: Logs without one reads every container.
    pub template_containers: Vec<PodContainer>,
    /// The Argo CD or Flux object that manages this one, from its labels and shown annotations,
    /// else the plain Helm release that installed it.
    pub managed_by: Option<ManagedBy>,
    /// The `ExternalSecret` that syncs this Secret, when `managed_by` names it.
    pub synced_by: Option<ObjectLink>,
    /// The Helm release its shown annotations name: set when plain Helm or a Flux HelmRelease
    /// manages the object, whose managed-by line then opens it, and for a Secret an
    /// `ExternalSecret` syncs, which shows it on a line of its own.
    pub helm_release: Option<HelmRelease>,
}

/// One container of a Pod, for the Logs action and its container picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodContainer {
    pub name: String,
    /// An init container that runs to completion before the app starts. A native sidecar (an
    /// init container with `restartPolicy: Always`) runs beside the app, so it is not one.
    pub init: bool,
    /// Its status says it is waiting (crash-looping, pulling, creating) or terminated, so a
    /// shell cannot start in it. Without a status saying so it is taken to run.
    pub not_running: bool,
    /// It ran before (it restarted or terminated), so its previous instance has logs.
    pub has_previous: bool,
    /// The container `kubectl logs` picks without `-c`: the
    /// `kubectl.kubernetes.io/default-container` annotation, or the first app container.
    pub default: bool,
}

/// What the Containers section shows of one container of a Pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerFacts {
    pub name: String,
    /// An init container that runs to completion first (not a native sidecar).
    pub init: bool,
    /// The image the spec asks for.
    pub image: String,
    /// The image the status says the running or terminated container has, when it is
    /// another image than `image`: the spec was changed in place and the container has not
    /// been restarted on it yet.
    pub status_image: Option<String>,
    pub state: ContainerState,
    pub ready: bool,
    pub restarts: i64,
    /// How its previous instance ended, when it ran before.
    pub last_ended: Option<Ended>,
}

/// A container's current state, from the Pod's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    Waiting {
        reason: String,
        message: String,
    },
    Terminated(Ended),
    /// The status says nothing of it yet.
    Unknown,
}

impl ContainerFacts {
    /// What its state says, for its dot: running and ready, starting or done, or failing.
    pub fn health(&self) -> ContainerHealth {
        match &self.state {
            ContainerState::Running if self.ready || self.init => ContainerHealth::Good,
            ContainerState::Running => ContainerHealth::Warning,
            ContainerState::Waiting { reason, .. } => match reason.as_str() {
                "" | "ContainerCreating" | "PodInitializing" => ContainerHealth::Warning,
                _ => ContainerHealth::Bad,
            },
            ContainerState::Terminated(ended) if ended.exit_code == Some(0) => {
                ContainerHealth::Neutral
            }
            ContainerState::Terminated(_) => ContainerHealth::Bad,
            ContainerState::Unknown => ContainerHealth::Neutral,
        }
    }

    /// The state in a few words: "Running", "Waiting: CrashLoopBackOff", "Terminated: Error,
    /// exit 1".
    pub fn state_text(&self) -> String {
        match &self.state {
            ContainerState::Running if self.ready || self.init => "Running".to_owned(),
            ContainerState::Running => "Running, not ready".to_owned(),
            ContainerState::Waiting { reason, .. } if reason.is_empty() => "Waiting".to_owned(),
            ContainerState::Waiting { reason, .. } => format!("Waiting: {reason}"),
            ContainerState::Terminated(ended) => format!("Terminated: {}", ended.summary()),
            ContainerState::Unknown => "Unknown".to_owned(),
        }
    }

    /// The message of the current state, if it has one.
    pub fn message(&self) -> Option<&str> {
        let message = match &self.state {
            ContainerState::Waiting { message, .. } => message,
            ContainerState::Terminated(ended) => &ended.message,
            ContainerState::Running | ContainerState::Unknown => return None,
        };
        (!message.is_empty()).then_some(message.as_str())
    }
}

/// The colour a container's state is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerHealth {
    Good,
    Warning,
    Bad,
    Neutral,
}

/// How a container instance ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub reason: String,
    pub exit_code: Option<i64>,
    pub message: String,
}

impl Ended {
    fn read(terminated: &Value) -> Self {
        Self {
            reason: text(terminated, "reason"),
            exit_code: terminated.get("exitCode").and_then(Value::as_i64),
            message: text(terminated, "message"),
        }
    }

    /// "Error, exit 1", "Completed, exit 0", "exit 137".
    pub fn summary(&self) -> String {
        match (self.reason.is_empty(), self.exit_code) {
            (false, Some(code)) => format!("{}, exit {code}", self.reason),
            (false, None) => self.reason.clone(),
            (true, Some(code)) => format!("exit {code}"),
            (true, None) => "ended".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub kind: String,
    pub name: String,
    pub controller: bool,
    /// The object to open; `None` when the reference does not say which it is.
    pub link: Option<ObjectLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub type_: String,
    pub status: String,
    pub reason: String,
    pub message: String,
    pub last_transition: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretData {
    pub type_: String,
    pub entries: Vec<SecretEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretEntry {
    pub key: String,
    pub value: SecretValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretValue {
    Text(String),
    /// Not UTF-8: only the size is shown.
    Binary(usize),
    /// `data` held something that is not base64.
    Invalid,
}

impl SecretValue {
    /// The decoded size in bytes, when known.
    pub fn len(&self) -> Option<usize> {
        match self {
            SecretValue::Text(s) => Some(s.len()),
            SecretValue::Binary(n) => Some(*n),
            SecretValue::Invalid => None,
        }
    }
}

/// What a hidden Secret value is replaced with, in the Overview and the YAML.
pub const MASK: &str = flint_core::redact::SECRET_MASK;

fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |v, key| v.get(key))
        .and_then(Value::as_str)
}

fn string_map(value: Option<&Value>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = value
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                    (k.clone(), v)
                })
                .collect()
        })
        .unwrap_or_default();
    pairs.sort();
    pairs
}

fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Reads an object's overview. `is_secret` decodes `data` for the per-key reveal.
pub fn overview(object: &Value, is_secret: bool) -> Overview {
    let meta = object.get("metadata").unwrap_or(&Value::Null);
    let namespace = str_at(meta, &["namespace"]);
    let owners: Vec<Owner> = meta
        .get("ownerReferences")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .map(|r| Owner {
                    kind: text(r, "kind"),
                    name: text(r, "name"),
                    controller: r.get("controller").and_then(Value::as_bool) == Some(true),
                    link: object_links::owner(r, namespace),
                })
                .collect()
        })
        .unwrap_or_default();
    let conditions = object
        .get("status")
        .and_then(|s| s.get("conditions"))
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .map(|c| Condition {
                    type_: text(c, "type"),
                    status: text(c, "status"),
                    reason: text(c, "reason"),
                    message: text(c, "message"),
                    last_transition: {
                        let t = text(c, "lastTransitionTime");
                        if t.is_empty() {
                            text(c, "lastUpdateTime")
                        } else {
                            t
                        }
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    let labels = string_map(meta.get("labels"));
    let mut annotations = string_map(meta.get("annotations"));
    if is_secret {
        mask_secret_annotations(&mut annotations);
    }
    let annotation = |key: &str| {
        annotations
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let managed_by = if is_secret {
        gitops::managed_by_secret(object)
    } else {
        gitops::managed_by(
            &gitops::Identity::of(object),
            |key| {
                labels
                    .iter()
                    .chain(&annotations)
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            },
            annotation,
        )
    };
    let synced = managed_by
        .as_ref()
        .filter(|m| m.manager == Manager::ExternalSecrets && !m.name.is_empty());
    let synced_by = synced.and_then(|synced| {
        owners
            .iter()
            .filter(|owner| owner.controller)
            .filter_map(|owner| owner.link.as_ref())
            .find(|link| {
                link.group == flint_core::external_secrets::GROUP && link.name == synced.name
            })
            .cloned()
    });
    let helm_release = managed_by
        .as_ref()
        .is_some_and(|m| {
            matches!(
                m.manager,
                Manager::Helm | Manager::FluxHelmRelease | Manager::ExternalSecrets
            )
        })
        .then(|| gitops::helm_release(annotation))
        .flatten();
    Overview {
        name: str_at(meta, &["name"]).unwrap_or_default().to_owned(),
        namespace: namespace.map(str::to_owned),
        kind: text(object, "kind"),
        api_version: text(object, "apiVersion"),
        uid: text(meta, "uid"),
        created: str_at(meta, &["creationTimestamp"]).map(str::to_owned),
        resource_version: text(meta, "resourceVersion"),
        generation: meta.get("generation").and_then(Value::as_i64),
        labels,
        annotations,
        finalizers: meta
            .get("finalizers")
            .and_then(Value::as_array)
            .map(|f| {
                f.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        deleting: str_at(meta, &["deletionTimestamp"]).map(str::to_owned),
        related: object_links::related(object),
        pod_ips: if text(object, "kind") == "Pod" {
            object_links::pod_ips(object)
        } else {
            None
        },
        owners,
        conditions,
        secret: is_secret.then(|| secret_data(object)),
        containers: if text(object, "kind") == "Pod" {
            pod_containers(object)
        } else {
            Vec::new()
        },
        container_facts: if text(object, "kind") == "Pod" {
            container_facts(object)
        } else {
            Vec::new()
        },
        template_containers: template_containers(object),
        synced_by,
        helm_release,
        managed_by,
    }
}

/// A Pod's init and app containers, in spec order, with which one is the default and which
/// ran before. Ephemeral (debug) containers are left out.
pub fn pod_containers(pod: &Value) -> Vec<PodContainer> {
    let specs = |path: &str| -> Vec<Value> {
        pod.get("spec")
            .and_then(|s| s.get(path))
            .and_then(Value::as_array)
            .map(|cs| {
                cs.iter()
                    .filter(|c| c.get("name").and_then(Value::as_str).is_some())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let name_of = |c: &Value| c["name"].as_str().unwrap_or_default().to_owned();
    let status = |status_path: &str, name: &str| -> Option<Value> {
        pod.get("status")
            .and_then(|s| s.get(status_path))
            .and_then(Value::as_array)
            .and_then(|ss| {
                ss.iter()
                    .find(|s| s.get("name").and_then(Value::as_str) == Some(name))
            })
            .cloned()
    };
    let ran_before = |status_path: &str, name: &str| -> bool {
        status(status_path, name).is_some_and(|s| {
            s.get("restartCount").and_then(Value::as_i64).unwrap_or(0) > 0
                || s.get("lastState")
                    .and_then(|l| l.get("terminated"))
                    .is_some()
        })
    };
    let not_running = |status_path: &str, name: &str| -> bool {
        status(status_path, name).is_some_and(|s| {
            s.get("state")
                .is_some_and(|st| st.get("waiting").is_some() || st.get("terminated").is_some())
        })
    };
    let apps: Vec<String> = specs("containers").iter().map(name_of).collect();
    // Native sidecars run beside the app: the annotation may name one, as kubectl allows.
    let sidecars: Vec<String> = specs("initContainers")
        .iter()
        .filter(|c| c["restartPolicy"].as_str() == Some("Always"))
        .map(name_of)
        .collect();
    let annotated = str_at(
        pod,
        &[
            "metadata",
            "annotations",
            "kubectl.kubernetes.io/default-container",
        ],
    )
    .filter(|name| apps.iter().chain(&sidecars).any(|a| a == name));
    let default = annotated
        .or(apps.first().map(String::as_str))
        .map(str::to_owned);
    let mut out: Vec<PodContainer> = specs("initContainers")
        .iter()
        .map(|c| {
            let name = name_of(c);
            PodContainer {
                has_previous: ran_before("initContainerStatuses", &name),
                not_running: not_running("initContainerStatuses", &name),
                init: c["restartPolicy"].as_str() != Some("Always"),
                default: default.as_deref() == Some(name.as_str()),
                name,
            }
        })
        .collect();
    out.extend(apps.into_iter().map(|name| PodContainer {
        has_previous: ran_before("containerStatuses", &name),
        not_running: not_running("containerStatuses", &name),
        default: default.as_deref() == Some(name.as_str()),
        name,
        init: false,
    }));
    out
}

/// Each init and app container of a Pod, in spec order, with its image and its state from the
/// status. Ephemeral (debug) containers are left out.
pub fn container_facts(pod: &Value) -> Vec<ContainerFacts> {
    let statuses = |path: &str| -> &[Value] {
        pod.get("status")
            .and_then(|s| s.get(path))
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    };
    let read = |spec_path: &str, status_path: &str, init_list: bool| -> Vec<ContainerFacts> {
        let statuses = statuses(status_path);
        pod.get("spec")
            .and_then(|s| s.get(spec_path))
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(|c| {
                let name = c.get("name").and_then(Value::as_str)?;
                let status = statuses
                    .iter()
                    .find(|s| s.get("name").and_then(Value::as_str) == Some(name));
                let state = status.and_then(|s| s.get("state"));
                let state = if let Some(waiting) = state.and_then(|s| s.get("waiting")) {
                    ContainerState::Waiting {
                        reason: text(waiting, "reason"),
                        message: text(waiting, "message"),
                    }
                } else if let Some(terminated) = state.and_then(|s| s.get("terminated")) {
                    ContainerState::Terminated(Ended::read(terminated))
                } else if state.and_then(|s| s.get("running")).is_some() {
                    ContainerState::Running
                } else {
                    ContainerState::Unknown
                };
                let image = text(c, "image");
                // A waiting container's status may still name the image it is about to pull.
                let status_image = match state {
                    ContainerState::Running | ContainerState::Terminated(_) => {
                        status.map(|s| text(s, "image")).filter(|shown| {
                            // Some runtimes report only the image id.
                            !shown.is_empty()
                                && !shown.starts_with("sha256:")
                                && !same_image(&image, shown)
                        })
                    }
                    ContainerState::Waiting { .. } | ContainerState::Unknown => None,
                };
                Some(ContainerFacts {
                    name: name.to_owned(),
                    init: init_list && c["restartPolicy"].as_str() != Some("Always"),
                    image,
                    status_image,
                    state,
                    ready: status
                        .and_then(|s| s.get("ready"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    restarts: status
                        .and_then(|s| s.get("restartCount"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    last_ended: status
                        .and_then(|s| s.pointer("/lastState/terminated"))
                        .map(Ended::read),
                })
            })
            .collect()
    };
    let mut out = read("initContainers", "initContainerStatuses", true);
    out.extend(read("containers", "containerStatuses", false));
    out
}

/// Whether two image references name the same image, as a container runtime reports one the
/// spec gave in short form: `nginx` is `docker.io/library/nginx:latest`.
fn same_image(spec: &str, status: &str) -> bool {
    fn full(image: &str) -> String {
        let (name, at) = match image.split_once('@') {
            Some((name, digest)) => (name, format!("@{digest}")),
            None => (image, String::new()),
        };
        let last = name.rsplit('/').next().unwrap_or(name);
        let name = if at.is_empty() && !last.contains(':') {
            format!("{name}:latest")
        } else {
            name.to_owned()
        };
        let first = name.split('/').next().unwrap_or_default();
        let has_registry = name.contains('/')
            && (first.contains('.') || first.contains(':') || first == "localhost");
        let name = match (has_registry, name.contains('/')) {
            (true, _) => name,
            (false, true) => format!("docker.io/{name}"),
            (false, false) => format!("docker.io/library/{name}"),
        };
        format!("{name}{at}")
    }
    spec == status || full(spec) == full(status)
}

/// The pod template of a workload: `spec.template` (Deployment, StatefulSet, DaemonSet,
/// ReplicaSet, Job) or `spec.jobTemplate.spec.template` (CronJob).
fn pod_template(object: &Value) -> Option<&Value> {
    match text(object, "kind").as_str() {
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            object.pointer("/spec/template")
        }
        "CronJob" => object.pointer("/spec/jobTemplate/spec/template"),
        _ => None,
    }
}

/// A workload's template containers, as [`pod_containers`] reads a pod's, with no default and
/// nothing known of their instances.
pub fn template_containers(object: &Value) -> Vec<PodContainer> {
    let Some(template) = pod_template(object) else {
        return Vec::new();
    };
    let pod = serde_json::json!({ "spec": template.get("spec").cloned().unwrap_or(Value::Null) });
    pod_containers(&pod)
        .into_iter()
        .map(|c| PodContainer {
            default: false,
            ..c
        })
        .collect()
}

fn secret_data(object: &Value) -> SecretData {
    let mut entries: Vec<SecretEntry> = Vec::new();
    if let Some(data) = object.get("data").and_then(Value::as_object) {
        for (key, value) in data {
            let decoded = value.as_str().and_then(decode_base64);
            let value = match decoded {
                None => SecretValue::Invalid,
                Some(bytes) => match String::from_utf8(bytes) {
                    Ok(s) => SecretValue::Text(s),
                    Err(e) => SecretValue::Binary(e.into_bytes().len()),
                },
            };
            entries.push(SecretEntry {
                key: key.clone(),
                value,
            });
        }
    }
    // `stringData` is write-only and never comes back from the server, but a value read from
    // elsewhere could carry it.
    if let Some(data) = object.get("stringData").and_then(Value::as_object) {
        for (key, value) in data {
            entries.push(SecretEntry {
                key: key.clone(),
                value: SecretValue::Text(value.as_str().unwrap_or_default().to_owned()),
            });
        }
    }
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    SecretData {
        type_: text(object, "type"),
        entries,
    }
}

/// Hides Secret annotation values that may hold copies of the data (`kubectl apply`'s
/// last-applied configuration, kapp, Rancher), with the core's allowlist.
fn mask_secret_annotations(annotations: &mut [(String, String)]) {
    for (key, value) in annotations {
        if !is_safe_secret_annotation(key) {
            *value = MASK.to_owned();
        }
    }
}

/// The YAML tab's text: the object as fetched (managedFields removed), and with managedFields
/// put back when `managed_fields` is set. For a Secret, every `data` and `stringData` value,
/// and every annotation value that may copy them, is replaced by [`MASK`], keys kept
/// ([`redact::mask_secret`]), so values never appear unless revealed
/// one by one in the Overview.
pub fn render_yaml(
    detail: &flint_core::ObjectDetail,
    is_secret: bool,
    managed_fields: bool,
) -> String {
    if !is_secret && !managed_fields {
        return detail.yaml.clone();
    }
    let mut value = if managed_fields {
        flint_core::read::with_managed_fields(&detail.object, detail.managed_fields.as_ref())
    } else {
        detail.object.clone()
    };
    if is_secret {
        redact::mask_secret(&mut value, MASK);
    }
    serde_saphyr::to_string(&value).unwrap_or_else(|e| format!("# cannot render YAML: {e}"))
}

/// Decodes standard base64 (with or without padding), as Kubernetes encodes Secret `data`.
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    fn sextet(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let bytes = text.trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 || text.len() - bytes.len() > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= sextet(c)? << (18 - 6 * i);
        }
        let n = chunk.len() * 6 / 8;
        out.extend_from_slice(&acc.to_be_bytes()[1..1 + n]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // covers UP-40
    #[test]
    fn pod_containers_name_the_default_and_those_with_previous_logs() {
        let pod = json!({
            "kind": "Pod",
            "metadata": {"name": "web-1", "annotations": {
                "kubectl.kubernetes.io/default-container": "app"
            }},
            "spec": {
                "initContainers": [{"name": "migrate"}],
                "containers": [{"name": "sidecar"}, {"name": "app"}],
                "ephemeralContainers": [{"name": "debugger"}]
            },
            "status": {
                "initContainerStatuses": [{"name": "migrate", "restartCount": 0,
                    "lastState": {}}],
                "containerStatuses": [
                    {"name": "sidecar", "restartCount": 0},
                    {"name": "app", "restartCount": 2}
                ]
            }
        });
        let containers = overview(&pod, false).containers;
        let summary: Vec<(&str, bool, bool, bool)> = containers
            .iter()
            .map(|c| (c.name.as_str(), c.init, c.has_previous, c.default))
            .collect();
        assert_eq!(
            summary,
            [
                ("migrate", true, false, false),
                ("sidecar", false, false, false),
                ("app", false, true, true),
            ]
        );

        // Without the annotation (or naming no app container), the first app container.
        let mut plain = pod.clone();
        plain["metadata"]["annotations"] =
            json!({"kubectl.kubernetes.io/default-container": "nope"});
        let first = pod_containers(&plain);
        assert!(first.iter().find(|c| c.name == "sidecar").unwrap().default);
        // A terminated last state also means previous logs.
        plain["status"]["containerStatuses"][0]["lastState"] = json!({"terminated": {}});
        assert!(pod_containers(&plain)[1].has_previous);
        // Only Pods have containers here.
        assert!(overview(&deployment(), false).containers.is_empty());
    }

    // covers UP-40, UP-41: a native sidecar (an init container that keeps running) is an app
    // container for logs and a shell; a container waiting or terminated is not running.
    #[test]
    fn native_sidecars_are_app_containers_and_waiting_ones_do_not_run() {
        let pod = json!({
            "kind": "Pod",
            "metadata": {"name": "web-1"},
            "spec": {
                "initContainers": [
                    {"name": "migrate"},
                    {"name": "mesh", "restartPolicy": "Always"}
                ],
                "containers": [{"name": "app"}, {"name": "worker"}]
            },
            "status": {
                "initContainerStatuses": [
                    {"name": "migrate", "state": {"terminated": {"exitCode": 0}}},
                    {"name": "mesh", "state": {"running": {}}}
                ],
                "containerStatuses": [
                    {"name": "app", "state": {"running": {}}},
                    {"name": "worker", "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
                ]
            }
        });
        let summary: Vec<(String, bool, bool, bool)> = pod_containers(&pod)
            .into_iter()
            .map(|c| (c.name, c.init, c.not_running, c.default))
            .collect();
        let row =
            |name: &str, init, not_running, default| (name.to_owned(), init, not_running, default);
        assert_eq!(
            summary,
            [
                row("migrate", true, true, false),
                row("mesh", false, false, false),
                row("app", false, false, true),
                row("worker", false, true, false),
            ]
        );
        // The annotation may name a native sidecar, but not a plain init container.
        let mut annotated = pod.clone();
        annotated["metadata"]["annotations"] =
            json!({"kubectl.kubernetes.io/default-container": "mesh"});
        let defaults: Vec<String> = pod_containers(&annotated)
            .into_iter()
            .filter(|c| c.default)
            .map(|c| c.name)
            .collect();
        assert_eq!(defaults, ["mesh"]);
        annotated["metadata"]["annotations"] =
            json!({"kubectl.kubernetes.io/default-container": "migrate"});
        assert!(
            pod_containers(&annotated)
                .iter()
                .any(|c| c.name == "app" && c.default)
        );
    }

    // covers UP-23
    #[test]
    fn managed_fields_are_hidden_until_asked_for_and_secrets_stay_masked() {
        let managed = json!([{"manager": "kubectl", "operation": "Update"}]);
        let detail = flint_core::ObjectDetail {
            object: secret(),
            yaml: "kind: Secret\n".into(),
            managed_fields: Some(managed),
            events: Vec::new(),
            events_truncated: false,
            events_error: None,
        };
        let hidden = render_yaml(&detail, true, false);
        assert!(!hidden.contains("managedFields"));
        assert!(!hidden.contains("hunter2") && hidden.contains(MASK));
        let shown = render_yaml(&detail, true, true);
        assert!(shown.contains("managedFields") && shown.contains("manager: kubectl"));
        assert!(!shown.contains("aHVudGVyMg"), "values stay masked: {shown}");
        // Not a Secret, nothing toggled: the core's YAML as is.
        assert_eq!(render_yaml(&detail, false, false), "kind: Secret\n");
    }

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "web",
                "namespace": "demo",
                "uid": "u-1",
                "resourceVersion": "42",
                "generation": 3,
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "labels": {"app": "web", "tier": "frontend"},
                "annotations": {"deployment.kubernetes.io/revision": "2"},
                "ownerReferences": [{"kind": "Thing", "name": "parent", "controller": true}]
            },
            "status": {
                "conditions": [
                    {"type": "Available", "status": "True", "reason": "MinimumReplicasAvailable",
                     "message": "ok", "lastTransitionTime": "2026-01-01T00:01:00Z"},
                    {"type": "Progressing", "status": "True", "lastUpdateTime": "2026-01-01T00:02:00Z"}
                ]
            }
        })
    }

    // covers UP-23
    #[test]
    fn overview_reads_metadata_owners_and_conditions() {
        let o = overview(&deployment(), false);
        assert_eq!(o.name, "web");
        assert_eq!(o.namespace.as_deref(), Some("demo"));
        assert_eq!(
            (o.kind.as_str(), o.api_version.as_str()),
            ("Deployment", "apps/v1")
        );
        assert_eq!(o.generation, Some(3));
        assert_eq!(
            o.labels,
            [
                ("app".into(), "web".into()),
                ("tier".into(), "frontend".into())
            ]
        );
        assert_eq!(o.annotations.len(), 1);
        assert_eq!(
            o.owners,
            [Owner {
                kind: "Thing".into(),
                name: "parent".into(),
                controller: true,
                // It names no API version, so which kind it means is not known.
                link: None,
            }]
        );
        assert_eq!(o.conditions.len(), 2);
        assert_eq!(o.conditions[0].reason, "MinimumReplicasAvailable");
        assert_eq!(o.conditions[1].last_transition, "2026-01-01T00:02:00Z");
        assert!(o.secret.is_none());
    }

    #[test]
    fn overview_of_an_almost_empty_object_does_not_panic() {
        let o = overview(&json!({"kind": "X"}), true);
        assert_eq!(o.kind, "X");
        assert!(o.name.is_empty() && o.labels.is_empty() && o.conditions.is_empty());
        assert_eq!(o.secret.unwrap().entries, []);
    }

    fn secret() -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "type": "Opaque",
            "metadata": {"name": "creds", "namespace": "demo", "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration":
                    "{\"data\":{\"password\":\"aHVudGVyMg==\"}}",
                "meta.helm.sh/release-name": "app"
            }},
            // "hunter2", 3 non-UTF-8 bytes, and garbage.
            "data": {"password": "aHVudGVyMg==", "blob": "/wD+", "bad": "%%%"}
        })
    }

    // covers UP-23
    #[test]
    fn secret_values_decode_for_reveal_and_never_reach_the_yaml() {
        let o = overview(&secret(), true);
        let data = o.secret.unwrap();
        assert_eq!(data.type_, "Opaque");
        let by_key: Vec<(&str, &SecretValue)> = data
            .entries
            .iter()
            .map(|e| (e.key.as_str(), &e.value))
            .collect();
        assert_eq!(
            by_key,
            [
                ("bad", &SecretValue::Invalid),
                ("blob", &SecretValue::Binary(3)),
                ("password", &SecretValue::Text("hunter2".into())),
            ]
        );

        let detail = flint_core::ObjectDetail {
            object: secret(),
            yaml: String::new(),
            managed_fields: None,
            events: Vec::new(),
            events_truncated: false,
            events_error: None,
        };
        let yaml = render_yaml(&detail, true, false);
        assert!(!yaml.contains("aHVudGVyMg"), "{yaml}");
        assert!(!yaml.contains("hunter2"), "{yaml}");
        assert!(yaml.contains(&format!("password: {MASK}")), "{yaml}");
        assert!(yaml.contains("name: creds"), "the rest is kept: {yaml}");
        assert!(
            yaml.contains("meta.helm.sh/release-name: app"),
            "allowlisted annotations stay: {yaml}"
        );

        // The last-applied copy is hidden in the Overview too.
        let annotations = overview(&secret(), true).annotations;
        assert!(
            annotations.iter().all(|(_, v)| !v.contains("aHVudGVyMg")),
            "{annotations:?}"
        );
        assert!(annotations.contains(&("meta.helm.sh/release-name".into(), "app".into())));
    }

    // covers UP-23: the header of a tracked Secret shows the tool and nothing from its annotation.
    #[test]
    fn a_tracked_secret_header_shows_only_the_tool() {
        let mut tracked = secret();
        tracked["metadata"]["namespace"] = json!("demo");
        tracked["metadata"]["annotations"]["argocd.argoproj.io/tracking-id"] =
            json!("plain-value:/Secret:demo/creds");
        let shown = overview(&tracked, true).managed_by.unwrap().to_string();
        assert_eq!(shown, "Argo CD");
    }

    // covers #1445: a synced Secret names its ExternalSecret, with the uid of its owner
    // reference, and a Helm release beside it when it carries one's annotations.
    #[test]
    fn a_synced_secret_names_its_external_secret_and_a_helm_release_apart() {
        let mut synced = secret();
        synced["metadata"]["namespace"] = json!("demo");
        synced["metadata"]["ownerReferences"] = json!([
            {"apiVersion": "external-secrets.io/v1", "kind": "ExternalSecret", "name": "db",
             "uid": "es-1", "controller": true}
        ]);
        let shown = overview(&synced, true);
        let link = shown.synced_by.expect("the ExternalSecret");
        assert_eq!(
            (link.kind.as_str(), link.name.as_str()),
            ("ExternalSecret", "db")
        );
        assert_eq!(link.uid.as_deref(), Some("es-1"));
        assert_eq!(link.namespace.as_deref(), Some("demo"));
        assert!(shown.helm_release.is_none());
        synced["metadata"]["annotations"] = json!({"meta.helm.sh/release-name": "web",
                                                   "meta.helm.sh/release-namespace": "shop"});
        let both = overview(&synced, true);
        assert!(both.synced_by.is_some() && both.helm_release.is_some());
        synced["metadata"]["ownerReferences"] = json!([]);
        assert!(overview(&synced, true).synced_by.is_none());
    }

    // covers UP-164: the header links to the Helm release plain Helm or a Flux HelmRelease
    // installed, a Secret's included; an Argo CD application's object links nowhere.
    #[test]
    fn the_helm_release_is_linked_for_helm_and_flux_helm_releases() {
        let object = |labels: Value, annotations: Value| {
            json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {
                "name": "web", "namespace": "shop", "labels": labels, "annotations": annotations,
            }})
        };
        let helm = json!({"meta.helm.sh/release-name": "web",
                          "meta.helm.sh/release-namespace": "shop"});
        let linked = |object: &Value, is_secret| {
            overview(object, is_secret)
                .helm_release
                .map(|r| format!("{}/{}", r.namespace, r.name))
        };
        let plain = object(json!({}), helm.clone());
        assert_eq!(
            overview(&plain, false).managed_by.unwrap().to_string(),
            "Helm release: shop/web"
        );
        assert_eq!(linked(&plain, false).as_deref(), Some("shop/web"));
        let flux = object(json!({"helm.toolkit.fluxcd.io/name": "web"}), helm.clone());
        assert_eq!(linked(&flux, false).as_deref(), Some("shop/web"));
        let mut argo_annotations = helm.clone();
        argo_annotations["argocd.argoproj.io/tracking-id"] = json!("shop:apps/Deployment:shop/web");
        assert_eq!(linked(&object(json!({}), argo_annotations), false), None);
        let mut secret = secret();
        secret["metadata"]["annotations"]["meta.helm.sh/release-namespace"] = json!("shop");
        assert_eq!(linked(&secret, true).as_deref(), Some("shop/app"));
    }

    #[test]
    fn base64_decodes_standard_padding_variants() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("YQ==").unwrap(), b"a");
        assert_eq!(decode_base64("YWI=").unwrap(), b"ab");
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
        assert_eq!(decode_base64("YWJjZA").unwrap(), b"abcd");
        assert_eq!(decode_base64("YQ").unwrap(), b"a");
        assert!(decode_base64("Y").is_none());
        assert!(decode_base64("YQ===").is_none());
        assert!(decode_base64("a b").is_none());
    }

    #[test]
    fn a_crash_looping_pod_shows_each_container_state_exit_code_and_image() {
        let pod = json!({
            "kind": "Pod",
            "metadata": {"name": "api"},
            "spec": {
                "initContainers": [
                    {"name": "migrate", "image": "migrate:1"},
                    {"name": "mesh", "image": "mesh:2", "restartPolicy": "Always"}
                ],
                "containers": [
                    {"name": "app", "image": "app:3"},
                    {"name": "sidecar", "image": "side:4"},
                    {"name": "new", "image": "new:5"}
                ]
            },
            "status": {
                "initContainerStatuses": [
                    {"name": "migrate", "ready": false, "restartCount": 0,
                     "state": {"terminated": {"reason": "Completed", "exitCode": 0}}},
                    {"name": "mesh", "ready": true, "restartCount": 0,
                     "state": {"running": {}}}
                ],
                "containerStatuses": [
                    {"name": "app", "ready": false, "restartCount": 7,
                     "state": {"waiting": {"reason": "CrashLoopBackOff",
                                           "message": "back-off 5m0s restarting"}},
                     "lastState": {"terminated": {"reason": "Error", "exitCode": 1}}},
                    {"name": "sidecar", "ready": true, "restartCount": 0,
                     "state": {"running": {}}}
                ]
            }
        });
        let facts = overview(&pod, false).container_facts;
        let names: Vec<_> = facts.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["migrate", "mesh", "app", "sidecar", "new"]);
        let [migrate, mesh, app, sidecar, new] = &facts[..] else {
            unreachable!()
        };
        assert!(
            migrate.init && !mesh.init,
            "a native sidecar is not an init container"
        );
        assert_eq!(migrate.state_text(), "Terminated: Completed, exit 0");
        assert_eq!(migrate.health(), ContainerHealth::Neutral);
        assert_eq!(mesh.health(), ContainerHealth::Good);

        assert_eq!(app.image, "app:3");
        assert_eq!(app.restarts, 7);
        assert_eq!(app.state_text(), "Waiting: CrashLoopBackOff");
        assert_eq!(app.message(), Some("back-off 5m0s restarting"));
        assert_eq!(app.health(), ContainerHealth::Bad);
        assert_eq!(
            app.last_ended.as_ref().map(Ended::summary).as_deref(),
            Some("Error, exit 1")
        );

        assert_eq!(sidecar.state_text(), "Running");
        assert_eq!(sidecar.health(), ContainerHealth::Good);
        assert!(sidecar.last_ended.is_none());
        assert_eq!(new.state, ContainerState::Unknown);

        let deployment = json!({"kind": "Deployment", "spec": {"template": {"spec": {
            "containers": [{"name": "app"}]}}}});
        assert!(overview(&deployment, false).container_facts.is_empty());
    }

    #[test]
    fn a_container_still_on_its_old_image_says_so() {
        let pod = |state: Value, status_image: &str| {
            json!({
                "kind": "Pod",
                "spec": {"containers": [{"name": "app", "image": "nginx:1.27"}]},
                "status": {"containerStatuses": [{
                    "name": "app", "ready": true, "image": status_image, "state": state
                }]}
            })
        };
        let running = json!({"running": {}});
        let facts = |object: Value| overview(&object, false).container_facts.remove(0);

        // Changed in place: the running container keeps the old image.
        let changed = facts(pod(running.clone(), "docker.io/library/nginx:1.25"));
        assert_eq!(changed.image, "nginx:1.27");
        assert_eq!(
            changed.status_image.as_deref(),
            Some("docker.io/library/nginx:1.25")
        );
        let ended = json!({"terminated": {"reason": "Error", "exitCode": 1}});
        assert!(facts(pod(ended, "nginx:1.25")).status_image.is_some());

        // The same image in the runtime's long form, or only its id: nothing to say.
        for same in [
            "docker.io/library/nginx:1.27",
            "nginx:1.27",
            "sha256:0123abcd",
        ] {
            assert_eq!(
                facts(pod(running.clone(), same)).status_image,
                None,
                "{same}"
            );
        }
        // A waiting container's status may name the image it is about to pull.
        let waiting = json!({"waiting": {"reason": "ContainerCreating"}});
        assert_eq!(facts(pod(waiting, "nginx:1.25")).status_image, None);
    }

    #[test]
    fn short_image_names_match_their_long_forms() {
        let same = [
            ("nginx", "docker.io/library/nginx:latest"),
            ("nginx:1.27", "docker.io/library/nginx:1.27"),
            ("bitnami/redis:7", "docker.io/bitnami/redis:7"),
            ("ghcr.io/org/app:1", "ghcr.io/org/app:1"),
            ("localhost:5000/app", "localhost:5000/app:latest"),
            ("app@sha256:abc", "docker.io/library/app@sha256:abc"),
        ];
        for (spec, status) in same {
            assert!(same_image(spec, status), "{spec} {status}");
        }
        let other = [
            ("nginx:1.27", "docker.io/library/nginx:1.25"),
            ("ghcr.io/org/app:1", "docker.io/org/app:1"),
            ("redis", "docker.io/bitnami/redis:latest"),
        ];
        for (spec, status) in other {
            assert!(!same_image(spec, status), "{spec} {status}");
        }
    }

    #[test]
    fn a_workload_lists_its_template_containers_for_logs() {
        let names = |object: &Value| -> Vec<(String, bool)> {
            overview(object, false)
                .template_containers
                .into_iter()
                .inspect(|c| assert!(!c.default && !c.has_previous && !c.not_running))
                .map(|c| (c.name, c.init))
                .collect()
        };
        let spec = json!({
            "initContainers": [{"name": "migrate"}, {"name": "mesh", "restartPolicy": "Always"}],
            "containers": [{"name": "app"}, {"name": "proxy"}]
        });
        let expected = [
            ("migrate".to_owned(), true),
            ("mesh".to_owned(), false),
            ("app".to_owned(), false),
            ("proxy".to_owned(), false),
        ];
        for kind in [
            "Deployment",
            "StatefulSet",
            "DaemonSet",
            "ReplicaSet",
            "Job",
        ] {
            let object = json!({"kind": kind, "spec": {"template": {"spec": spec}}});
            assert_eq!(names(&object), expected, "{kind}");
        }
        let cron = json!({"kind": "CronJob", "spec": {"jobTemplate": {"spec": {"template": {
            "spec": spec}}}}});
        assert_eq!(names(&cron), expected);
        let pod = json!({"kind": "Pod", "spec": spec});
        assert!(names(&pod).is_empty(), "a pod's containers are its own");
    }
}
