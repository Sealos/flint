//! A pod's or node's current use against its requests, limits or allocatable, from the cluster
//! feed's metrics poll, as the rings of the Usage section ([`super::ring`]). The pane makes no
//! request of its own.

use std::borrow::Cow;
use std::collections::BTreeMap;

use flint_core::metrics::{Amounts, Cpu, Memory, PodBudget, PodBudgetCheck, Share, Usage, share};
use flint_core::thresholds::{ThresholdMetric, Thresholds};
use k8s_openapi::api::core::v1::PodSpec;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use serde_json::Value;

use super::super::list_usage::{
    FINISHED, NOT_REPORTED, NOT_RUNNING_YET, UNKNOWN_TEXT, UsageSource, UsageSubject, cpu_amount,
    memory_amount,
};
use super::super::list_usage_workloads::{Reporting, Totals};
use super::ring::RingSpec;

/// What the section says when the cluster has no metrics-server.
const NOT_INSTALLED: &str = "CPU and memory need metrics-server, which this cluster does not \
                             have. The cluster overview shows how to install it.";
/// And when nothing polls the cluster's metrics.
const NO_FEED: &str = "CPU and memory appear while the cluster overview is open or the cluster is \
                       watched in the background.";
/// Why a pod whose containers all wait or ended has no reading.
const NOT_RUNNING: &str = "Pod is not running: its containers are waiting or have ended.";
/// Why a deleted object has no reading.
const DELETED: &str = "The object was deleted.";
/// Why a workload's use is not known though pods' use is.
const PODS_UNREAD: &str = "Which pods belong to it has not been read.";

/// What the object's own definition gives to compare use with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Budget {
    Pod(PodBudgetCheck),
    Node(Amounts),
}

/// What the Usage section shows.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum UsagePanel {
    /// Why there is nothing to show.
    Hint(Cow<'static, str>),
    Rings {
        cpu: UsageRing,
        memory: UsageRing,
        /// Which part of a workload's pods the amounts cover, when it is not all of them.
        partial: Option<String>,
    },
}

/// One metric of the Usage section: a ring, or only text when there is nothing to compare with.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UsageRing {
    pub label: &'static str,
    pub spec: Option<RingSpec>,
    /// The number and caption of the ring: the share of the limit, request or allocatable. Without
    /// a ring, the amount in use, which the first line says too: only a ring draws it.
    pub center: String,
    /// The exact amounts and shares, one per line. Never empty.
    pub lines: Vec<String>,
}

/// The usage of the object a detail pane shows.
#[derive(Debug, Default)]
pub(super) struct DetailUsage {
    source: UsageSource,
    budget: Option<Budget>,
    /// The warning thresholds of the object's cluster, from Settings.
    thresholds: Thresholds,
    /// The object's `creationTimestamp`, Unix seconds: a sample from before it is another's.
    created: Option<i64>,
    /// Why the fetched pod may have no reading.
    missing: &'static str,
    /// The object was deleted, so a reading under its name is now another object's.
    deleted: bool,
    /// A workload's uid, which names its pods' owner.
    uid: Option<Box<str>>,
    /// A workload's totals over its pods, worked out when the poll or the object changes rather
    /// than on every frame.
    workload: WorkloadReading,
}

/// What the pods of the workload the pane shows add up to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum WorkloadReading {
    /// Not worked out: the pane shows no workload, or has no uid for it yet.
    #[default]
    Unread,
    /// No pod is running and reporting, of this many that have not finished.
    Idle(usize),
    Totals(Totals),
}

impl DetailUsage {
    /// Takes the poll's newest state. `true` if it changes what the pane shows.
    pub(super) fn set_source(&mut self, source: UsageSource) -> bool {
        if self.deleted {
            return false;
        }
        let changed = self.source != source;
        self.source = source;
        // Only when the readings changed: adding up a workload's pods is not free.
        if changed {
            self.read_workload();
        }
        changed
    }

    /// Adds up the workload's pods, if the pane shows one.
    fn read_workload(&mut self) {
        self.workload = match (&self.source, &self.uid) {
            (UsageSource::Workloads(..), Some(uid)) => match self.source.workload_totals(uid) {
                Some(totals) => WorkloadReading::Totals(totals),
                None => WorkloadReading::Idle(self.source.silent_pods(uid)),
            },
            _ => WorkloadReading::Unread,
        };
    }

    /// Takes the thresholds in force for the object's cluster. `true` if they change the pane.
    pub(super) fn set_thresholds(&mut self, thresholds: Thresholds) -> bool {
        let changed = self.thresholds != thresholds;
        self.thresholds = thresholds;
        changed
    }

    /// The object was deleted: its usage is unknown from now on.
    pub(super) fn mark_deleted(&mut self) {
        self.deleted = true;
        self.source = UsageSource::Unknown;
        self.read_workload();
    }

    /// Reads the budget from the fetched object. One that cannot be read stays unknown.
    pub(super) fn set_object(&mut self, subject: Option<UsageSubject>, object: &Value) {
        self.created = object
            .pointer("/metadata/creationTimestamp")
            .and_then(Value::as_str)
            .and_then(|text| text.parse::<jiff::Timestamp>().ok())
            .map(jiff::Timestamp::as_second);
        self.uid = object
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .map(Into::into);
        self.read_workload();
        self.missing = match subject {
            Some(UsageSubject::Pods) => missing_pod_reading(object),
            _ => NOT_REPORTED,
        };
        self.budget = match subject {
            Some(UsageSubject::Pods) => object
                .get("spec")
                .cloned()
                .and_then(|spec| serde_json::from_value::<PodSpec>(spec).ok())
                .map(|spec| Budget::Pod(PodBudgetCheck::of(&spec))),
            Some(UsageSubject::Nodes) => object
                .pointer("/status/allocatable")
                .cloned()
                .and_then(|list| serde_json::from_value::<BTreeMap<String, Quantity>>(list).ok())
                .map(|list| Budget::Node(Amounts::from_quantities(&list))),
            Some(UsageSubject::Workloads(_)) | None => None,
        };
    }

    /// What to show for the object, or `None` while there is nothing to say.
    pub(super) fn panel(&self, namespace: Option<&str>, name: &str) -> Option<UsagePanel> {
        match &self.source {
            UsageSource::Hidden => None,
            UsageSource::NoFeed => Some(UsagePanel::Hint(NO_FEED.into())),
            UsageSource::NotInstalled => Some(UsagePanel::Hint(NOT_INSTALLED.into())),
            UsageSource::Unread(gap) => Some(UsagePanel::Hint(gap.text())),
            UsageSource::Unknown if self.deleted => Some(unknown(DELETED)),
            UsageSource::Unknown => Some(unknown(PODS_UNREAD)),
            UsageSource::Workloads(..) => Some(match self.workload {
                WorkloadReading::Totals(totals) => workload_rings(totals, &self.thresholds),
                WorkloadReading::Idle(unfinished) => idle(unfinished),
                WorkloadReading::Unread => unknown(PODS_UNREAD),
            }),
            UsageSource::Nodes(usage, capacity) => Some(match usage.get(name) {
                Some(&used) => {
                    let allocatable = match self.budget {
                        Some(Budget::Node(amounts)) => Some(amounts),
                        _ => None,
                    };
                    // What the node's pods request, once the feed has read the pods.
                    let requests = capacity
                        .as_ref()
                        .and_then(|capacity| capacity.node(name))
                        .map(|node| node.requests)
                        .unwrap_or_default();
                    node_rings(
                        used,
                        allocatable,
                        Amounts {
                            cpu: requests.cpu,
                            memory: requests.memory,
                        },
                        &self.thresholds,
                    )
                }
                None => unknown(NOT_REPORTED),
            }),
            UsageSource::Pods(usage, _) => {
                let key = (namespace?.to_owned(), name.to_owned());
                let sample = usage
                    .get(&key)
                    .filter(|sample| sample.follows_creation(self.created));
                Some(match sample {
                    Some(sample) => {
                        let budget = match &self.budget {
                            Some(Budget::Pod(check)) => check.for_sample(sample),
                            _ => None,
                        };
                        pod_rings(sample.usage, budget, &self.thresholds)
                    }
                    None => unknown(self.missing),
                })
            }
        }
    }
}

/// A workload with no pod running and reporting, though `unfinished` of its pods have not finished.
fn idle(unfinished: usize) -> UsagePanel {
    let reporting = Reporting {
        pods: 0,
        of: unfinished,
    };
    UsagePanel::Hint(match reporting.text() {
        Some(text) => format!("No pod is running and reporting metrics: {text}.").into(),
        None => "No pod is running and reporting metrics.".into(),
    })
}

fn unknown(why: &str) -> UsagePanel {
    UsagePanel::Hint(format!("CPU and memory are unknown. {why}").into())
}

/// Why the poll may have no reading of the fetched `pod`: the list's reasons, and that every
/// container waits or ended, which a list does not know.
fn missing_pod_reading(pod: &Value) -> &'static str {
    match pod.pointer("/status/phase").and_then(Value::as_str) {
        Some("Succeeded" | "Failed") => return FINISHED,
        Some("Pending") => return NOT_RUNNING_YET,
        _ => {}
    }
    // A sidecar runs among the init containers; one that finished its part has ended.
    let statuses: Vec<&Value> = ["containerStatuses", "initContainerStatuses"]
        .iter()
        .filter_map(|list| pod.get("status")?.get(list)?.as_array())
        .flatten()
        .collect();
    let stopped = |status: &&Value| {
        let state = status.get("state");
        ["waiting", "terminated"]
            .iter()
            .any(|key| state.is_some_and(|state| state.get(key).is_some()))
    };
    if !statuses.is_empty() && statuses.iter().all(stopped) {
        NOT_RUNNING
    } else {
        NOT_REPORTED
    }
}

/// Two rings over all of what the object uses.
fn whole(cpu: UsageRing, memory: UsageRing) -> UsagePanel {
    UsagePanel::Rings {
        cpu,
        memory,
        partial: None,
    }
}

/// Keep small, nonzero readings distinct from zero in both the ring and its lines.
fn percent_text(used: u64, percent: u32) -> String {
    if used > 0 && percent == 0 {
        "<1%".to_owned()
    } else {
        format!("{percent}%")
    }
}

/// `50% of 250m request`, or what stands in for it.
fn against(used: u64, amount: Option<u64>, text: &dyn Fn(u64) -> String, what: &str) -> String {
    match (share(used, amount), amount) {
        (Share::Percent(percent), Some(amount)) => {
            format!("{} of {} {what}", percent_text(used, percent), text(amount))
        }
        (Share::ZeroBudget, _) => format!("{what} is zero"),
        _ => format!("no {what}"),
    }
}

/// One metric's use, and how to read and write its amounts.
struct Measure<'a> {
    label: &'static str,
    metric: ThresholdMetric,
    thresholds: &'a Thresholds,
    used: u64,
    text: &'a dyn Fn(u64) -> String,
}

impl Measure<'_> {
    /// Use that has nothing to be compared with: the amount only, saying why there is no ring.
    fn text_only(&self, against: &str) -> UsageRing {
        let used = (self.text)(self.used);
        UsageRing {
            label: self.label,
            spec: None,
            center: used.clone(),
            lines: vec![format!("{used} used, against {against} {UNKNOWN_TEXT}")],
        }
    }

    /// The ring of use against `request` and `end`, the limit of a pod or allocatable of a node
    /// (`end_word` names it).
    fn ring(&self, request: Option<u64>, end: Option<u64>, end_word: &str) -> UsageRing {
        let spec = RingSpec::of(self.used, request, end, self.metric, self.thresholds);
        let end = end.filter(|&value| value > 0);
        let (circle, caption) = match end {
            Some(end) => (Some(end), end_word),
            _ => (request, "request (no limit)"),
        };
        let (spec, center) = match share(self.used, circle) {
            // With no limit and no use, show the amount instead of a zero ring.
            Share::Percent(0) if self.used == 0 && end.is_none() => (None, (self.text)(self.used)),
            Share::Percent(percent) => (
                spec,
                format!("{} of {caption}", percent_text(self.used, percent)),
            ),
            _ => (None, (self.text)(self.used)),
        };
        let mut lines = vec![format!("{} used", (self.text)(self.used))];
        match request {
            // A node's tick is what its pods ask for, which it does not itself.
            Some(request) if end_word == "allocatable" => {
                lines.push(format!("{} requested by pods", (self.text)(request)));
            }
            _ if request.is_some() || end_word == "limit" => {
                lines.push(against(self.used, request, self.text, "request"));
            }
            _ => {}
        }
        lines.push(against(self.used, end, self.text, end_word));
        UsageRing {
            label: self.label,
            spec,
            center,
            lines,
        }
    }
}

fn cpu_text_of(nanos: u64) -> String {
    cpu_amount(nanos)
}

fn memory_text_of(bytes: u64) -> String {
    memory_amount(bytes)
}

fn measures<'a>(used: Usage, thresholds: &'a Thresholds) -> (Measure<'a>, Measure<'a>) {
    (
        Measure {
            label: "CPU",
            metric: ThresholdMetric::CpuPercent,
            thresholds,
            used: used.cpu.nanos(),
            text: &cpu_text_of,
        },
        Measure {
            label: "Memory",
            metric: ThresholdMetric::MemoryPercent,
            thresholds,
            used: used.memory.bytes(),
            text: &memory_text_of,
        },
    )
}

fn pod_rings(used: Usage, budget: Option<PodBudget>, thresholds: &Thresholds) -> UsagePanel {
    let (cpu, memory) = measures(used, thresholds);
    match budget {
        Some(budget) => whole(
            cpu.ring(
                budget.requests.cpu.map(Cpu::nanos),
                budget.limits.cpu.map(Cpu::nanos),
                "limit",
            ),
            memory.ring(
                budget.requests.memory.map(Memory::bytes),
                budget.limits.memory.map(Memory::bytes),
                "limit",
            ),
        ),
        // The sample covers other containers than the spec's: no percentage would be true.
        None => whole(
            cpu.text_only("requests and limits"),
            memory.text_only("requests and limits"),
        ),
    }
}

/// A workload's rings, over the totals of its pods: the same rules as a pod's, with its use,
/// requests and limits summed (a limit total exists only if every pod sets one).
fn workload_rings(totals: Totals, thresholds: &Thresholds) -> UsagePanel {
    let (cpu, memory) = measures(totals.usage(), thresholds);
    let (cpu, memory) = if totals.budgeted {
        (
            cpu.ring(totals.cpu.request, totals.cpu.limit, "limit"),
            memory.ring(totals.memory.request, totals.memory.limit, "limit"),
        )
    } else {
        (
            cpu.text_only("requests and limits"),
            memory.text_only("requests and limits"),
        )
    };
    UsagePanel::Rings {
        cpu,
        memory,
        partial: totals
            .reporting()
            .text()
            .map(|text| format!("{text}. The others are not in these amounts.")),
    }
}

/// A node's rings run to allocatable, with a tick at what its pods request.
fn node_rings(
    used: Usage,
    allocatable: Option<Amounts>,
    requests: Amounts,
    thresholds: &Thresholds,
) -> UsagePanel {
    let (cpu, memory) = measures(used, thresholds);
    // A ring needs positive allocatable to be the circle: without it, what pods request would
    // stand in for the capacity, and a node would look full that has no known size.
    let ring =
        |measure: &Measure, requests: Option<u64>, allocatable: Option<u64>| match allocatable
            .filter(|&amount| amount > 0)
        {
            Some(_) => measure.ring(requests, allocatable, "allocatable"),
            None => measure.text_only("allocatable"),
        };
    let allocatable = allocatable.unwrap_or_default();
    whole(
        ring(
            &cpu,
            requests.cpu.map(Cpu::nanos),
            allocatable.cpu.map(Cpu::nanos),
        ),
        ring(
            &memory,
            requests.memory.map(Memory::bytes),
            allocatable.memory.map(Memory::bytes),
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use flint_core::metrics::{ContainerMetrics, PodMetrics};
    use serde_json::json;

    use super::super::super::list_usage::MetricsGap;
    use super::super::ring::Tone;
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn usage(millis: u64, mib: u64) -> Usage {
        Usage {
            cpu: Cpu::from_nanos(millis * 1_000_000),
            memory: Memory::from_bytes(mib * MIB),
        }
    }

    fn pod_source(containers: &[&str], used: Usage) -> UsageSource {
        let sample = PodMetrics {
            namespace: "ns".into(),
            name: "web".into(),
            timestamp: Some(jiff::Timestamp::from_second(1_000).unwrap()),
            window: Some(jiff::SignedDuration::from_secs(15)),
            containers: containers
                .iter()
                .enumerate()
                .map(|(i, name)| ContainerMetrics {
                    name: (*name).to_owned(),
                    usage: if i == 0 { used } else { Usage::default() },
                })
                .collect(),
        }
        .sample();
        let key = ("ns".to_owned(), "web".to_owned());
        UsageSource::Pods(Arc::new([(key, sample)].into_iter().collect()), None)
    }

    fn pod_object() -> Value {
        json!({
            "metadata": {"creationTimestamp": "1970-01-01T00:01:40Z"},
            "spec": {"containers": [{
                "name": "app",
                "resources": {
                    "requests": {"cpu": "200m", "memory": "100Mi"},
                    "limits": {"memory": "400Mi"}
                }
            }]}
        })
    }

    fn pod_detail(source: UsageSource) -> DetailUsage {
        let mut detail = DetailUsage::default();
        detail.set_object(Some(UsageSubject::Pods), &pod_object());
        detail.set_source(source);
        detail
    }

    fn rings(panel: Option<UsagePanel>) -> (UsageRing, UsageRing) {
        match panel {
            Some(UsagePanel::Rings { cpu, memory, .. }) => (cpu, memory),
            other => panic!("expected rings, got {other:?}"),
        }
    }

    /// What the section says in place of amounts.
    fn hint(panel: Option<UsagePanel>) -> String {
        match panel {
            Some(UsagePanel::Hint(hint)) => hint.into_owned(),
            other => panic!("expected a hint, got {other:?}"),
        }
    }

    fn unknown_text(why: &str) -> String {
        format!("CPU and memory are unknown. {why}")
    }

    #[test]
    fn a_pod_shows_use_against_its_requests_and_limits() {
        let detail = pod_detail(pod_source(&["app"], usage(100, 200)));
        let (cpu, memory) = rings(detail.panel(Some("ns"), "web"));
        // No CPU limit: the request ends the circle.
        assert_eq!(cpu.center, "50% of request (no limit)");
        assert_eq!(cpu.lines, ["100m used", "50% of 200m request", "no limit"]);
        let spec = cpu.spec.unwrap();
        assert_eq!((spec.fill, spec.tick, spec.tone), (0.5, None, Tone::Normal));
        // Memory limit 400Mi, request 100Mi: the circle is the limit, the tick the request.
        assert_eq!(memory.center, "50% of limit");
        assert_eq!(
            memory.lines,
            [
                "200 MiB used",
                "200% of 100 MiB request",
                "50% of 400 MiB limit"
            ]
        );
        let spec = memory.spec.unwrap();
        assert_eq!(
            (spec.fill, spec.tick, spec.tone),
            (0.5, Some(0.25), Tone::Normal)
        );
    }

    #[gpui_kit::test]
    fn ring_names_include_the_metric_and_the_visible_comparison(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::accesskit::{Node, Role};
        use gpui_kit::component::ActiveTheme as _;
        use gpui_kit::{Element as _, IntoElement as _};

        use super::super::ring::usage_ring;

        cx.update(|cx| {
            gpui_kit::init(cx);
            let thresholds = Thresholds::default();
            let (cpu, memory) = measures(usage(100, 200), &thresholds);
            for (ring, name) in [
                (
                    memory.ring(Some(250 * MIB), Some(400 * MIB), "limit"),
                    "Memory 50% of limit",
                ),
                (
                    cpu.ring(Some(200_000_000), None, "limit"),
                    "CPU 50% of request (no limit)",
                ),
                (
                    cpu.ring(Some(200_000_000), Some(400_000_000), "allocatable"),
                    "CPU 25% of allocatable",
                ),
            ] {
                let element = usage_ring(ring.label, ring.spec.unwrap(), ring.center, cx.theme())
                    .into_element();
                let mut node = Node::new(element.a11y_role().unwrap());
                element.write_a11y_info(&mut node);
                assert_eq!(node.role(), Role::Image);
                assert_eq!(node.label(), Some(name));
            }
        });
    }

    #[test]
    fn a_missing_or_zero_limit_never_produces_a_zero_percent_ring() {
        let thresholds = Thresholds::default();
        let (_, memory) = measures(usage(0, 1), &thresholds);
        let tiny = memory.ring(Some(512 * MIB), Some(0), "limit");
        assert_eq!(tiny.center, "<1% of request (no limit)");
        assert!(tiny.spec.is_some());
        assert_eq!(tiny.lines[1], "<1% of 512 MiB request");

        let (_, memory) = measures(usage(0, 0), &thresholds);
        let idle = memory.ring(Some(512 * MIB), None, "limit");
        assert!(idle.spec.is_none());
        assert_eq!(idle.center, memory_text_of(0));
        assert_eq!(idle.lines.last().unwrap(), "no limit");
    }

    #[test]
    fn use_past_the_request_with_no_limit_is_red() {
        let detail = pod_detail(pod_source(&["app"], usage(300, 200)));
        let (cpu, _) = rings(detail.panel(Some("ns"), "web"));
        assert_eq!(cpu.spec.unwrap().tone, Tone::Over);
        assert_eq!(cpu.center, "150% of request (no limit)");
    }

    #[test]
    fn the_warning_colour_follows_the_settings_thresholds() {
        let mut detail = pod_detail(pod_source(&["app"], usage(100, 200)));
        let mut overrides = flint_core::thresholds::ThresholdOverrides::default();
        overrides
            .set(ThresholdMetric::CpuPercent, Some(40))
            .unwrap();
        assert!(detail.set_thresholds(Thresholds::default().merged(&overrides)));
        assert!(!detail.set_thresholds(Thresholds::default().merged(&overrides)));
        let (cpu, memory) = rings(detail.panel(Some("ns"), "web"));
        assert_eq!(cpu.spec.unwrap().tone, Tone::Warning);
        assert_eq!(memory.spec.unwrap().tone, Tone::Normal);
    }

    #[test]
    fn a_pod_with_neither_request_nor_limit_has_a_value_and_no_ring() {
        let mut detail = DetailUsage::default();
        detail.set_object(
            Some(UsageSubject::Pods),
            &json!({
                "metadata": {"creationTimestamp": "1970-01-01T00:01:40Z"},
                "spec": {"containers": [{"name": "app"}]}
            }),
        );
        detail.set_source(pod_source(&["app"], usage(100, 200)));
        let (cpu, memory) = rings(detail.panel(Some("ns"), "web"));
        assert_eq!(cpu.spec, None);
        assert_eq!(cpu.center, "100m");
        assert_eq!(cpu.lines, ["100m used", "no request", "no limit"]);
        assert_eq!(memory.spec, None);
    }

    #[test]
    fn a_sample_of_other_containers_gets_no_ring() {
        let detail = pod_detail(pod_source(&["migrate"], usage(100, 200)));
        let (cpu, memory) = rings(detail.panel(Some("ns"), "web"));
        assert_eq!(cpu.spec, None);
        assert_eq!(
            cpu.lines,
            ["100m used, against requests and limits unknown"]
        );
        assert_eq!(
            memory.lines,
            ["200 MiB used, against requests and limits unknown"]
        );
    }

    #[test]
    fn a_pod_the_poll_did_not_report_is_unknown_not_zero() {
        let detail = pod_detail(pod_source(&["app"], usage(1, 1)));
        assert_eq!(
            hint(detail.panel(Some("ns"), "other")),
            unknown_text(NOT_REPORTED)
        );
    }

    fn node_detail(source: UsageSource, object: &Value) -> DetailUsage {
        let mut detail = DetailUsage::default();
        detail.set_object(Some(UsageSubject::Nodes), object);
        detail.set_source(source);
        detail
    }

    #[test]
    fn a_node_shows_use_against_allocatable() {
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(1000, 512))].into_iter().collect()),
            None,
        );
        let detail = node_detail(
            source,
            &json!({"status": {"allocatable": {"cpu": "4", "memory": "1Gi"}}}),
        );
        let (cpu, memory) = rings(detail.panel(None, "n1"));
        assert_eq!(cpu.center, "25% of allocatable");
        assert_eq!(
            cpu.lines,
            ["1.00 cores used", "25% of 4.00 cores allocatable"]
        );
        assert_eq!(memory.center, "50% of allocatable");
        assert_eq!(memory.lines, ["512 MiB used", "50% of 1.0 GiB allocatable"]);
        assert_eq!(hint(detail.panel(None, "n2")), unknown_text(NOT_REPORTED));
    }

    #[test]
    fn a_node_with_no_readable_allocatable_says_so() {
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(10, 20))].into_iter().collect()),
            None,
        );
        let detail = node_detail(source, &json!({"status": {}}));
        let (cpu, memory) = rings(detail.panel(None, "n1"));
        assert_eq!(cpu.spec, None);
        assert_eq!(cpu.lines, ["10m used, against allocatable unknown"]);
        assert_eq!(memory.lines, ["20 MiB used, against allocatable unknown"]);
    }

    #[test]
    fn with_no_metrics_server_the_pane_shows_the_hint() {
        let mut detail = DetailUsage::default();
        assert_eq!(detail.panel(Some("ns"), "web"), None);
        assert!(detail.set_source(UsageSource::NotInstalled));
        assert!(!detail.set_source(UsageSource::NotInstalled));
        assert_eq!(
            detail.panel(Some("ns"), "web"),
            Some(UsagePanel::Hint(NOT_INSTALLED.into()))
        );
    }

    #[test]
    fn with_no_feed_the_pane_says_when_usage_appears() {
        let mut detail = DetailUsage::default();
        detail.set_source(UsageSource::NoFeed);
        assert_eq!(
            detail.panel(Some("ns"), "web"),
            Some(UsagePanel::Hint(NO_FEED.into()))
        );
    }

    #[test]
    fn a_sample_from_before_the_pod_was_created_is_unknown() {
        let mut detail = pod_detail(pod_source(&["app"], usage(100, 200)));
        detail.set_object(
            Some(UsageSubject::Pods),
            &json!({"metadata": {"creationTimestamp": "1970-01-01T00:16:40Z"}}),
        );
        assert_eq!(
            hint(detail.panel(Some("ns"), "web")),
            unknown_text(NOT_REPORTED)
        );
    }

    #[test]
    fn a_deleted_pod_takes_no_later_readings() {
        let mut detail = pod_detail(UsageSource::Unknown);
        detail.mark_deleted();
        assert!(!detail.set_source(pod_source(&["app"], usage(100, 200))));
        assert_eq!(hint(detail.panel(Some("ns"), "web")), unknown_text(DELETED));
    }

    #[test]
    fn a_failed_poll_is_unknown() {
        let detail = pod_detail(UsageSource::Unknown);
        assert_eq!(
            hint(detail.panel(Some("ns"), "web")),
            unknown_text(PODS_UNREAD)
        );
    }

    #[test]
    fn a_node_ring_has_a_tick_at_what_its_pods_request() {
        use flint_core::telemetry::{Allocatable, ClusterCapacity, NodeCapacity, Reserved};
        let capacity = ClusterCapacity {
            nodes: Arc::new([NodeCapacity {
                name: "n1".into(),
                allocatable: Allocatable::default(),
                requests: Reserved {
                    cpu: Some(Cpu::from_nanos(2_000_000_000)),
                    memory: None,
                },
                limits: Reserved::default(),
                pods: None,
            }]),
        };
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(1000, 512))].into_iter().collect()),
            Some(capacity),
        );
        let detail = node_detail(
            source,
            &json!({"status": {"allocatable": {"cpu": "4", "memory": "1Gi"}}}),
        );
        let (cpu, memory) = rings(detail.panel(None, "n1"));
        let spec = cpu.spec.unwrap();
        assert_eq!((spec.fill, spec.tick), (0.25, Some(0.5)));
        assert_eq!(
            cpu.lines,
            [
                "1.00 cores used",
                "2.00 cores requested by pods",
                "25% of 4.00 cores allocatable"
            ]
        );
        // No memory request is known: no tick.
        assert_eq!(memory.spec.unwrap().tick, None);
    }

    fn workload_detail(pods: &[(&'static str, &str)], object_uid: &str) -> DetailUsage {
        use flint_core::telemetry::{Controllers, PodIndex, PodOwner, PodRecord};

        use super::super::super::list_usage_workloads::OwnerChain;
        let owner = PodOwner {
            group: "apps".into(),
            kind: "StatefulSet".into(),
            name: "db".into(),
            uid: "sts".into(),
        };
        let spec: PodSpec = serde_json::from_value(json!({"containers": [{
            "name": "app",
            "resources": {
                "requests": {"cpu": "100m", "memory": "50Mi"},
                "limits": {"cpu": "200m", "memory": "100Mi"}
            }
        }]}))
        .unwrap();
        let records: Vec<_> = pods
            .iter()
            .map(|&(uid, name)| {
                let record = PodRecord {
                    namespace: "ns".into(),
                    name: name.into(),
                    created: Some(985),
                    budget: PodBudgetCheck::of(&spec),
                    node: None,
                    owner: Some(owner.clone()),
                    finished: false,
                };
                (uid, record)
            })
            .collect();
        let samples = pods
            .iter()
            .map(|&(_, name)| {
                let sample = PodMetrics {
                    namespace: "ns".into(),
                    name: name.into(),
                    timestamp: Some(jiff::Timestamp::from_second(1_000).unwrap()),
                    window: Some(jiff::SignedDuration::from_secs(15)),
                    containers: vec![ContainerMetrics {
                        name: "app".into(),
                        usage: usage(10, 20),
                    }],
                }
                .sample();
                (("ns".to_owned(), name.to_owned()), sample)
            })
            .collect();
        let source = UsageSource::workloads(
            Arc::new(samples),
            PodIndex::for_tests(records, Controllers::new()),
            OwnerChain::Direct,
        );
        let mut detail = DetailUsage::default();
        detail.set_object(
            Some(UsageSubject::Workloads(OwnerChain::Direct)),
            &json!({"metadata": {"uid": object_uid}}),
        );
        detail.set_source(source);
        detail
    }

    #[test]
    fn a_node_with_no_allocatable_for_a_metric_gets_no_ring_for_it() {
        use flint_core::telemetry::{Allocatable, ClusterCapacity, NodeCapacity, Reserved};
        let capacity = ClusterCapacity {
            nodes: Arc::new([NodeCapacity {
                name: "n1".into(),
                allocatable: Allocatable::default(),
                requests: Reserved {
                    cpu: Some(Cpu::from_nanos(500_000_000)),
                    memory: None,
                },
                limits: Reserved::default(),
                pods: None,
            }]),
        };
        let source = UsageSource::Nodes(
            Arc::new([("n1".to_owned(), usage(1000, 512))].into_iter().collect()),
            Some(capacity),
        );
        // Memory is allocatable; CPU is missing, and the node's requests must not stand in.
        let detail = node_detail(
            source,
            &json!({"status": {"allocatable": {"memory": "1Gi"}}}),
        );
        let (cpu, memory) = rings(detail.panel(None, "n1"));
        assert_eq!(cpu.spec, None);
        assert_eq!(cpu.center, "1.00 cores");
        assert!(memory.spec.is_some());
    }

    #[test]
    fn a_workload_shows_rings_over_the_totals_of_its_pods() {
        let detail = workload_detail(&[("u1", "a"), ("u2", "b")], "sts");
        let (cpu, memory) = rings(detail.panel(Some("ns"), "db"));
        // 20m used of a 400m limit, with 200m requested.
        assert_eq!(cpu.center, "5% of limit");
        let spec = cpu.spec.unwrap();
        assert_eq!(
            (spec.fill, spec.tick, spec.tone),
            (0.05, Some(0.5), Tone::Normal)
        );
        assert_eq!(
            cpu.lines,
            ["20m used", "10% of 200m request", "5% of 400m limit"]
        );
        // 40Mi used of a 200Mi limit.
        assert_eq!(memory.center, "20% of limit");
    }

    #[test]
    fn a_workload_with_no_pod_reporting_says_so_and_is_not_unknown() {
        let detail = workload_detail(&[("u1", "a")], "another");
        let text = hint(detail.panel(Some("ns"), "other"));
        assert_eq!(text, "No pod is running and reporting metrics.");
        assert_eq!(
            idle(3),
            UsagePanel::Hint(
                "No pod is running and reporting metrics: 0 of 3 pods reporting.".into()
            )
        );
    }

    // covers #1455: a workload's rings say which part of its pods they cover.
    #[test]
    fn a_workload_says_when_some_of_its_pods_are_not_counted() {
        let partial = |unfinished| {
            let total = super::super::super::list_usage_workloads::Total::default();
            let totals = Totals {
                cpu: total,
                memory: total,
                pods: 2,
                unfinished,
                budgeted: true,
            };
            match workload_rings(totals, &Thresholds::default()) {
                UsagePanel::Rings { partial, .. } => partial,
                other => panic!("expected rings, got {other:?}"),
            }
        };
        let text = partial(5).expect("three pods are missing");
        assert!(text.starts_with("2 of 5 pods reporting"), "{text}");
        assert_eq!(partial(2), None);
    }

    // covers #1455: a pod without a reading says why, as far as its own status tells.
    #[test]
    fn a_pod_without_a_reading_says_why() {
        let why = |status: Value| {
            let mut detail = DetailUsage::default();
            detail.set_object(Some(UsageSubject::Pods), &json!({"status": status}));
            detail.set_source(pod_source(&["app"], usage(1, 1)));
            hint(detail.panel(Some("ns"), "other"))
        };
        let states = |states: &[&str]| {
            let statuses: Vec<_> = states.iter().map(|s| json!({"state": {*s: {}}})).collect();
            why(json!({"phase": "Running", "containerStatuses": statuses}))
        };
        assert_eq!(states(&["waiting"]), unknown_text(NOT_RUNNING));
        assert_eq!(
            states(&["waiting", "terminated"]),
            unknown_text(NOT_RUNNING)
        );
        assert_eq!(states(&["waiting", "running"]), unknown_text(NOT_REPORTED));
        assert_eq!(states(&["running"]), unknown_text(NOT_REPORTED));
        let sidecar = |state: &str| {
            why(json!({"phase": "Running",
                       "containerStatuses": [{"state": {"waiting": {}}}],
                       "initContainerStatuses": [{"state": {state: {}}}]}))
        };
        assert_eq!(sidecar("running"), unknown_text(NOT_REPORTED));
        assert_eq!(sidecar("terminated"), unknown_text(NOT_RUNNING));
        assert_eq!(
            why(json!({"phase": "Pending"})),
            unknown_text(NOT_RUNNING_YET)
        );
        assert_eq!(why(json!({"phase": "Succeeded"})), unknown_text(FINISHED));
    }

    // covers #1455: the pane has no columns, so it never speaks of them, and a read that failed
    // gives its reason.
    #[test]
    fn the_pane_never_mentions_columns() {
        for source in [
            UsageSource::NoFeed,
            UsageSource::NotInstalled,
            UsageSource::Unknown,
            UsageSource::Unread(MetricsGap::Forbidden),
            UsageSource::Unread(MetricsGap::Stopped),
        ] {
            let text = hint(pod_detail(source.clone()).panel(Some("ns"), "web"));
            assert!(!text.contains("column"), "{source:?}: {text}");
        }
        let forbidden = pod_detail(UsageSource::Unread(MetricsGap::Forbidden));
        assert!(hint(forbidden.panel(Some("ns"), "web")).contains("does not allow"));
    }
}
