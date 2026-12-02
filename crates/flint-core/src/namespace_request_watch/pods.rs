//! Decoding and summing the Object Table's pod requests.

use std::collections::HashMap;
use std::sync::Arc;

use k8s_openapi::api::core::v1::{Pod, PodSpec, PodStatus};
use serde::Deserialize;

use crate::metrics::{Cpu, Memory, Usage};
use crate::pod_requests;
use crate::table::{EventType, FetchError};

pub(super) fn invalid() -> FetchError {
    FetchError::Invalid(
        "pod requests response did not contain full pods or a resource version".into(),
    )
}

#[derive(Deserialize)]
pub(super) struct Event {
    #[serde(rename = "type")]
    pub(super) kind: EventType,
    pub(super) object: Wire,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    resource_version: Option<String>,
    namespace: Option<String>,
    uid: Option<String>,
    #[serde(rename = "continue")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct TableRow {
    object: Option<Pod>,
}

#[derive(Deserialize)]
pub(super) struct Wire {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    metadata: Metadata,
    rows: Option<Vec<TableRow>>,
    items: Option<Vec<Pod>>,
    code: Option<u16>,
    message: Option<String>,
    // The Table Accept header can fall back to a plain object.
    spec: Option<PodSpec>,
    status: Option<PodStatusOrText>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PodStatusOrText {
    Pod(Box<PodStatus>),
    Text(serde::de::IgnoredAny),
}

impl Wire {
    pub(super) fn continue_token(&mut self) -> Option<String> {
        self.metadata.next.take().filter(|token| !token.is_empty())
    }

    pub(super) fn check(&self) -> Result<(), FetchError> {
        if self.kind == "Status" {
            return Err(self.status_error());
        }
        Ok(())
    }

    pub(super) fn has_error_code(&self) -> bool {
        self.code.is_some_and(|code| code >= 400)
    }

    pub(super) fn status_error(&self) -> FetchError {
        let Some(code) = self.code else {
            return invalid();
        };
        FetchError::from_code(code, self.message.clone().unwrap_or_default())
    }

    pub(super) fn version(&self) -> Option<&str> {
        self.metadata
            .resource_version
            .as_deref()
            .or_else(|| {
                self.rows
                    .as_ref()?
                    .last()?
                    .object
                    .as_ref()?
                    .metadata
                    .resource_version
                    .as_deref()
            })
            .filter(|version| !version.is_empty())
    }

    pub(super) fn pods(self) -> Result<Vec<Pod>, FetchError> {
        match self.kind.as_str() {
            "Table" => self
                .rows
                .unwrap_or_default()
                .into_iter()
                .map(|row| row.object.ok_or_else(invalid))
                .collect(),
            "PodList" => self.items.ok_or_else(invalid),
            "Pod" => Ok(vec![Pod {
                metadata: kube::api::ObjectMeta {
                    namespace: self.metadata.namespace,
                    uid: self.metadata.uid,
                    ..Default::default()
                },
                spec: self.spec,
                status: match self.status {
                    Some(PodStatusOrText::Pod(status)) => Some(*status),
                    _ => None,
                },
            }]),
            _ => Err(invalid()),
        }
    }
}

/// Totals are public to the view. The private ledger holds just the contribution needed to
/// subtract a modified or deleted pod's old request.
#[derive(Default)]
pub(super) struct Tally {
    totals: HashMap<Arc<str>, (u128, u128)>,
    previous: HashMap<String, (Arc<str>, Usage)>,
}

impl Tally {
    pub(super) fn apply(&mut self, pod: Pod, deleted: bool) -> Result<bool, FetchError> {
        let (Some(uid), Some(namespace)) = (&pod.metadata.uid, &pod.metadata.namespace) else {
            return Err(invalid());
        };
        let usage = if deleted {
            Usage::default()
        } else {
            if pod.spec.is_none() {
                return Err(invalid());
            }
            pod_requests::effective(&pod)
        };
        if self.previous.get(uid).is_some_and(|(_, old)| *old == usage) {
            return Ok(false);
        }
        let previous = self.previous.remove(uid);
        if let Some((namespace, old)) = &previous {
            let total = self.totals.get_mut(namespace).expect("known contribution");
            total.0 -= u128::from(old.cpu.nanos());
            total.1 -= u128::from(old.memory.bytes());
            if *total == (0, 0) {
                self.totals.remove(namespace);
            }
        }
        if usage == Usage::default() {
            return Ok(previous.is_some());
        }
        let namespace = self
            .totals
            .get_key_value(namespace.as_str())
            .map_or_else(|| Arc::from(namespace.as_str()), |(key, _)| key.clone());
        let total = self.totals.entry(namespace.clone()).or_default();
        total.0 += u128::from(usage.cpu.nanos());
        total.1 += u128::from(usage.memory.bytes());
        self.previous.insert(uid.clone(), (namespace, usage));
        Ok(true)
    }

    pub(super) fn total(&self, namespace: &str) -> Usage {
        usage(self.totals.get(namespace).copied().unwrap_or_default())
    }

    pub(super) fn totals(&self) -> HashMap<Arc<str>, Usage> {
        self.totals
            .iter()
            .map(|(ns, &total)| (ns.clone(), usage(total)))
            .collect()
    }
}

fn usage((cpu, memory): (u128, u128)) -> Usage {
    Usage {
        cpu: Cpu::from_nanos(u64::try_from(cpu).unwrap_or(u64::MAX)),
        memory: Memory::from_bytes(u64::try_from(memory).unwrap_or(u64::MAX)),
    }
}

#[cfg(test)]
#[path = "pods_tests.rs"]
mod tests;
