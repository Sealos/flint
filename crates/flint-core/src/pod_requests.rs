//! Effective CPU and memory requests of an unfinished pod.

use k8s_openapi::api::core::v1::{Pod, ResourceRequirements};

use crate::metrics::{Amounts, Usage};

/// The scheduler's request, including init peaks, pod-level overrides and overhead.
pub(crate) fn effective(pod: &Pod) -> Usage {
    if pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        .is_some_and(|phase| matches!(phase, "Succeeded" | "Failed"))
    {
        return Usage::default();
    }
    let Some(spec) = &pod.spec else {
        return Usage::default();
    };
    let mut steady = spec
        .containers
        .iter()
        .fold(Usage::default(), |sum, container| {
            sum.saturating_add(amounts(requests(container.resources.as_ref())))
        });
    let mut sidecars = Usage::default();
    let mut peak = Usage::default();
    for init in spec.init_containers.iter().flatten() {
        let request = amounts(requests(init.resources.as_ref()));
        let during_init = sidecars.saturating_add(request);
        if init.restart_policy.as_deref() == Some("Always") {
            sidecars = during_init;
        }
        peak = Usage {
            cpu: peak.cpu.max(during_init.cpu),
            memory: peak.memory.max(during_init.memory),
        };
    }
    steady = steady.saturating_add(sidecars);
    let pod_level = requests(spec.resources.as_ref());
    let request = Usage {
        cpu: pod_level.cpu.unwrap_or_else(|| steady.cpu.max(peak.cpu)),
        memory: pod_level
            .memory
            .unwrap_or_else(|| steady.memory.max(peak.memory)),
    };
    request.saturating_add(
        spec.overhead
            .as_ref()
            .map(Amounts::from_quantities)
            .map_or_else(Usage::default, amounts),
    )
}

fn requests(resources: Option<&ResourceRequirements>) -> Amounts {
    resources
        .and_then(|resources| resources.requests.as_ref())
        .map(Amounts::from_quantities)
        .unwrap_or_default()
}

fn amounts(amounts: Amounts) -> Usage {
    Usage {
        cpu: amounts.cpu.unwrap_or_default(),
        memory: amounts.memory.unwrap_or_default(),
    }
}

#[cfg(test)]
#[path = "pod_requests_tests.rs"]
mod tests;
