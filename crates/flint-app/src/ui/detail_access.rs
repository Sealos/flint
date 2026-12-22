//! What RBAC says about the selected object's actions, for showing them (#267): an action the
//! cluster clearly forbids is disabled, saying which permission it lacks.
//!
//! Display only. No answer permits anything: the write gate and the API server still decide every
//! request. An answer that is not clear ([`Access::Unknown`]) leaves the action enabled, so the
//! server answers it. The reason is Flint's own words, never the server's.
//!
//! The core caches the checks per connection ([`flint_core::access`]), so asking it again is free
//! until an answer expires or the connection's credential changes. The pane drops its answers as
//! soon as the context's identity changes, waits for a selection to settle before its first
//! question, and then keeps asking the core while it stays open.

use std::collections::HashMap;
use std::time::Duration;

use flint_core::access::{Access, AccessCheck};
use flint_core::action_kinds;
use flint_core::cronjob_suspend;
use flint_core::{KindId, SlotBinding};
use gpui_kit::*;

use super::super::resource_actions::{self, ResourceAction};
use super::{DetailView, Pods, Subject};

/// An action RBAC can forbid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum Gated {
    Edit,
    Logs,
    Shell,
    /// A pod's port-forward. A Service's pod is picked per connection, so the server answers.
    PortForward,
    Write(ResourceAction),
}

/// The most pods of a workload whose logs are asked about one by one. Past it Logs stays enabled:
/// a refusal of some pods would not show that all of them are refused.
const MAX_LOG_TARGETS: usize = 16;

/// How long a selection must stay before its checks go out: moving through a long list asks
/// nothing for the rows passed over.
const SETTLE: Duration = Duration::from_millis(150);

/// How often an open pane reads the core's cache, which notices a reconnect on the same context.
const RECHECK: Duration = Duration::from_secs(2);

/// Which of a context's slots and definitions answers came from (`ClusterSummary::generation`
/// and `definition`).
pub(in crate::ui) type ConnectionIdentity = (u64, u64);

/// What the pane of an object of `kind` may need to show. `scalable`: its cluster's discovery
/// gives the kind Scale (`Workspace::kind_scale_paths`).
fn gated_for(kind: &KindId, subject: Subject, scalable: bool) -> Vec<Gated> {
    let mut gated = vec![Gated::Edit];
    if subject != Subject::Other {
        gated.extend([Gated::Logs, Gated::Shell]);
    }
    if subject == Subject::Pod {
        gated.push(Gated::PortForward);
    }
    gated.extend(
        resource_actions::offered_for(kind, scalable, true, None, None, None)
            .into_iter()
            .map(Gated::Write),
    );
    // Every node's pane asks the access of Protect and Unprotect, as this list only says which
    // checks to run, not which actions are offered: whether a node offers either is decided
    // apart, in `resource_actions::offered`, which passes `offered_for` a protection only on a
    // cluster serving Karpenter for a loaded node Karpenter manages, and none (neither offered)
    // otherwise. `a_nodes_protection_is_checked_here_and_offered_only_by_karpenter` pins this.
    if kind.as_str() == "nodes" {
        gated.extend([
            Gated::Write(ResourceAction::Protect),
            Gated::Write(ResourceAction::Unprotect),
        ]);
    }
    // Likewise a CronJob's Suspend, Resume Schedule and Trigger Now: which it offers follows its
    // loaded `spec.suspend` (`resource_actions::offered`).
    if cronjob_suspend::is_cron_jobs(kind) {
        gated.extend([
            Gated::Write(ResourceAction::SuspendCronJob),
            Gated::Write(ResourceAction::ResumeCronJob),
            Gated::Write(ResourceAction::TriggerCronJob),
        ]);
    }
    gated
}

/// Why `check` is refused, in Flint's words: the resource as `plural.group`, and the object's
/// name when the answer is about that object alone, so access can be asked for exactly.
fn reason(check: &AccessCheck, named: bool) -> String {
    let mut resource = check.resource.clone();
    if !check.group.is_empty() {
        resource = format!("{resource}.{}", check.group);
    }
    if let Some(sub) = &check.subresource {
        resource = format!("{resource}/{sub}");
    }
    if named && let Some(name) = &check.name {
        resource = format!("{resource} named {name}");
    }
    let place = match &check.namespace {
        Some(namespace) => format!("in {namespace}"),
        None => "on this cluster".to_owned(),
    };
    format!(
        "your access does not allow {} on {resource} {place}",
        check.verb
    )
}

/// The pods a workload's Logs and Shell would reach, once they are listed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Targets {
    logs: Vec<String>,
    shell: Option<String>,
}

/// The connection the answers are for, and the targets asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Followed {
    server: Option<String>,
    connection: Option<ConnectionIdentity>,
    targets: Targets,
}

impl Followed {
    fn same_connection(this: Option<&Self>, other: Option<&Self>) -> bool {
        this.map(|f| (&f.server, f.connection)) == other.map(|f| (&f.server, f.connection))
    }
}

/// The object's checks and their answers.
pub(in crate::ui) struct ObjectAccess {
    kind: KindId,
    namespace: Option<String>,
    name: String,
    subject: Subject,
    /// Whether the kind has Scale on the object's cluster, as discovery says.
    scalable: bool,
    targets: Targets,
    connection: Option<ConnectionIdentity>,
    /// The context's definition is in doubt: the core refuses checks, so none is shown.
    unsettled: bool,
    answers: HashMap<AccessCheck, Access>,
    followed: Option<Followed>,
    _task: Option<Task<()>>,
}

impl ObjectAccess {
    pub(super) fn new(
        kind: &KindId,
        namespace: Option<&str>,
        name: &str,
        subject: Subject,
    ) -> Self {
        ObjectAccess {
            kind: kind.clone(),
            namespace: namespace.map(str::to_owned),
            name: name.to_owned(),
            subject,
            scalable: action_kinds::scales_built_in(kind),
            targets: Targets::default(),
            connection: None,
            unsettled: false,
            answers: HashMap::new(),
            followed: None,
            _task: None,
        }
    }

    /// What `what` needs, asked by the name of its target (a Role can limit a verb with
    /// `resourceNames`). A workload's Logs and Shell ask nothing until its pods are listed.
    ///
    /// A shell always sends a GET WebSocket upgrade, so `get` on `pods/exec` is required. `create`
    /// is required too only on servers enforcing `AuthorizePodWebsocketUpgradeCreatePermission`,
    /// so its refusal alone proves nothing. A drain patches the node and lists pods cluster-wide.
    fn checks(&self, what: Gated) -> Vec<AccessCheck> {
        let on =
            |group: &str, resource: &str, sub: Option<&str>, name: Option<&str>, verb: &str| {
                AccessCheck {
                    namespace: self.namespace.clone(),
                    group: group.to_owned(),
                    resource: resource.to_owned(),
                    subresource: sub.map(str::to_owned),
                    name: name.map(str::to_owned),
                    verb: verb.to_owned(),
                }
            };
        let (group, plural) = (self.kind.group(), self.kind.plural());
        let object = |verb: &str| on(group, plural, None, Some(&self.name), verb);
        let pod = |sub: &str, name: &str| on("", "pods", Some(sub), Some(name), "get");
        match what {
            // A Secret's edit is a merge patch of what changed; any other kind's is a replace.
            Gated::Edit if group.is_empty() && plural == "secrets" => vec![object("patch")],
            Gated::Edit => vec![object("update")],
            Gated::Logs => match self.subject {
                Subject::Pod => vec![pod("log", &self.name)],
                Subject::Workload(_) => self.targets.logs.iter().map(|p| pod("log", p)).collect(),
                Subject::Other => Vec::new(),
            },
            Gated::Shell => match self.subject {
                Subject::Pod => vec![pod("exec", &self.name)],
                Subject::Workload(_) => self.targets.shell.iter().map(|p| pod("exec", p)).collect(),
                Subject::Other => Vec::new(),
            },
            // A GET WebSocket upgrade, like a shell: `get` is what it always needs.
            Gated::PortForward => match self.subject {
                Subject::Pod => vec![pod("portforward", &self.name)],
                _ => Vec::new(),
            },
            Gated::Write(ResourceAction::Delete) => vec![object("delete")],
            // A built-in kind is scaled through its `scale` subresource, a custom resource by a
            // patch of the object itself.
            Gated::Write(ResourceAction::Scale) if action_kinds::scales_built_in(&self.kind) => {
                vec![on(group, plural, Some("scale"), Some(&self.name), "patch")]
            }
            Gated::Write(ResourceAction::Scale) => vec![object("patch")],
            Gated::Write(ResourceAction::Drain) => vec![
                object("patch"),
                AccessCheck {
                    namespace: None,
                    ..on("", "pods", None, None, "list")
                },
            ],
            // An autoscaler's pause and a node's protection are merge patches of annotations, a
            // CronJob's suspension one of its `spec.suspend`.
            Gated::Write(
                ResourceAction::RolloutRestart
                | ResourceAction::Cordon
                | ResourceAction::Uncordon
                | ResourceAction::Pause
                | ResourceAction::HoldReplicas
                | ResourceAction::Resume
                | ResourceAction::Protect
                | ResourceAction::Unprotect
                | ResourceAction::SuspendCronJob
                | ResourceAction::ResumeCronJob,
            ) => vec![object("patch")],
            // A Deployment's undo patches it, from its ReplicaSets listed in its namespace.
            Gated::Write(ResourceAction::UndoRollout) => vec![
                object("patch"),
                on("apps", "replicasets", None, None, "list"),
            ],
            // A CronJob's trigger creates a Job in its namespace; the CronJob is only read.
            Gated::Write(ResourceAction::TriggerCronJob) => {
                vec![on("batch", "jobs", None, None, "create")]
            }
        }
    }

    /// Why RBAC forbids `what`, only on a clear refusal: of anything it requires, or for a
    /// workload's logs, which merge its pods, of every pod.
    pub(in crate::ui) fn forbidden(&self, what: Gated) -> Option<String> {
        let checks = self.checks(what);
        let refused = |check: &&AccessCheck| self.answers.get(*check) == Some(&Access::Forbidden);
        let merged = what == Gated::Logs && matches!(self.subject, Subject::Workload(_));
        let blocker = if merged {
            checks
                .iter()
                .all(|check| refused(&check))
                .then(|| checks.first())
                .flatten()
        } else {
            checks.iter().find(refused)
        };
        // Logs refused for several pods are about no one of them.
        blocker.map(|check| reason(check, !merged || checks.len() == 1))
    }

    /// Takes the answers to what `asked` followed; whether what is shown changed. Answers for
    /// anything but what is followed now are dropped.
    fn set(&mut self, asked: &Followed, answers: HashMap<AccessCheck, Access>) -> bool {
        if self.followed.as_ref() != Some(asked) {
            return false;
        }
        let changed = self.answers != answers;
        self.answers = answers;
        changed
    }

    /// Follows `next`; whether the checks must run again. Answers from another connection go.
    fn follow(&mut self, next: Option<Followed>) -> bool {
        if self.followed == next {
            return false;
        }
        // New pods of the same connection keep the answers: they are per name.
        if !Followed::same_connection(self.followed.as_ref(), next.as_ref()) {
            self.answers.clear();
        }
        self.followed = next;
        true
    }
}

impl DetailView {
    /// Says which slot and definition the object's cluster is on now, and whether that definition
    /// is in doubt, so the gate refuses it. Answers and checks of another connection end here,
    /// not at the next draw. A pane kept for its edit stays bound to the connection it was
    /// opened on: once that is replaced, it asks nothing more, of either server.
    pub(in crate::ui) fn set_access_connection(
        &mut self,
        mut connection: Option<ConnectionIdentity>,
        mut unsettled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.has_open_edit()
            && self
                .access
                .connection
                .is_some_and(|opened| Some(opened) != connection)
        {
            connection = self.access.connection;
            unsettled = true;
        }
        if self.access.connection != connection || self.access.unsettled != unsettled {
            self.access.connection = connection;
            self.access.unsettled = unsettled;
            cx.notify();
        }
        self.follow_access(cx);
    }

    /// Says whether the object's kind has Scale on its cluster now, as discovery says: a custom
    /// resource's Scale is asked about only then. Another answer asks again.
    pub(in crate::ui) fn set_access_scalable(&mut self, scalable: bool, cx: &mut Context<Self>) {
        let scalable = scalable || action_kinds::scales_built_in(&self.object.kind);
        if self.access.scalable == scalable {
            return;
        }
        self.access.scalable = scalable;
        // What is asked changed: the next follow asks it all again.
        self.access.followed = None;
        cx.notify();
        self.follow_access(cx);
    }

    /// Keeps the answers to the connection shown: none while no check can run (protected, not
    /// connected, definition in doubt), and new ones when it changes. Cheap when nothing did.
    pub(super) fn follow_access(&mut self, cx: &mut Context<Self>) {
        let targets = self.access_targets();
        self.access.targets = targets.clone();
        let followed = (!self.protected
            && !self.access.unsettled
            && self.sessions_blocked.is_none()
            && self.server.is_some())
        .then(|| Followed {
            server: self.server.clone(),
            connection: self.access.connection,
            targets,
        });
        if self.access.follow(followed.clone()) {
            self.access._task = followed.map(|followed| self.ask_access(followed, cx));
        }
    }

    /// The pods of a workload that Logs and Shell would reach, from a list still current.
    fn access_targets(&self) -> Targets {
        match &self.pods {
            Pods::Listed(pods)
                if matches!(self.subject, Subject::Workload(_)) && !self.pods_stale =>
            {
                Targets {
                    logs: if pods.len() <= MAX_LOG_TARGETS {
                        pods.iter().map(|p| p.name.clone()).collect()
                    } else {
                        Vec::new()
                    },
                    shell: self.shell_pod().map(|p| p.pod),
                }
            }
            _ => Targets::default(),
        }
    }

    fn ask_access(&self, followed: Followed, cx: &mut Context<Self>) -> Task<()> {
        let scalable = self.access.scalable;
        let mut wanted: Vec<AccessCheck> = gated_for(&self.object.kind, self.subject, scalable)
            .into_iter()
            .flat_map(|what| self.access.checks(what))
            .collect();
        wanted.sort_by(|a, b| {
            (
                &a.namespace,
                &a.group,
                &a.resource,
                &a.subresource,
                &a.name,
                &a.verb,
            )
                .cmp(&(
                    &b.namespace,
                    &b.group,
                    &b.resource,
                    &b.subresource,
                    &b.name,
                    &b.verb,
                ))
        });
        wanted.dedup();
        let core = self.core.clone();
        let cluster = self.object.cluster.clone();
        // Bound to the connection shown: a tick before the pane hears of a change sends nothing.
        let on = followed
            .connection
            .map(|(generation, definition)| SlotBinding {
                generation,
                definition,
            });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            loop {
                let answers = core
                    .check_access_all(&cluster, followed.server.clone(), on, wanted.clone())
                    .await
                    .into_iter()
                    .collect();
                let kept = this.update(cx, |view, cx| {
                    if view.access.set(&followed, answers) {
                        cx.notify();
                    }
                });
                if kept.is_err() {
                    return;
                }
                cx.background_executor().timer(RECHECK).await;
            }
        })
    }

    /// Whether checks are running or waiting to, in tests.
    #[cfg(test)]
    pub(in crate::ui) fn access_checks_running(&self) -> bool {
        self.access._task.is_some()
    }

    /// Sets the answers as a check would, in tests.
    #[cfg(test)]
    pub(in crate::ui) fn set_access_for_tests(
        &mut self,
        what: Gated,
        access: Access,
        cx: &mut Context<Self>,
    ) {
        // Settled on the connection shown, and no running check overwrites what is set here.
        self.follow_access(cx);
        self.access._task = None;
        for check in self.access.checks(what) {
            self.access.answers.insert(check, access);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use flint_core::KindId;
    use flint_core::access::{Access, AccessCheck};

    use super::{Followed, Gated, ObjectAccess, ResourceAction, Subject, Targets, gated_for};

    fn object(group: &str, plural: &str, namespace: Option<&str>, name: &str) -> ObjectAccess {
        let kind = KindId::new(group, plural);
        let subject = Subject::of(&kind);
        ObjectAccess::new(&kind, namespace, name, subject)
    }

    fn deployment() -> ObjectAccess {
        object("apps", "deployments", Some("demo"), "web")
    }

    fn wanted(access: &ObjectAccess, what: Gated) -> Vec<AccessCheck> {
        access.checks(what)
    }

    fn answer(access: &mut ObjectAccess, what: Gated, answer: Access) {
        for check in wanted(access, what) {
            access.answers.insert(check, answer);
        }
    }

    fn on_pods(subresource: &str, verb: &str, name: Option<&str>) -> AccessCheck {
        AccessCheck {
            namespace: Some("demo".into()),
            group: String::new(),
            resource: "pods".into(),
            subresource: Some(subresource.into()),
            name: name.map(str::to_owned),
            verb: verb.into(),
        }
    }

    #[test]
    fn only_a_clear_refusal_disables_an_action() {
        let mut access = deployment();
        let delete = Gated::Write(ResourceAction::Delete);
        assert_eq!(access.forbidden(delete), None, "not asked yet");
        answer(&mut access, delete, Access::Unknown);
        assert_eq!(access.forbidden(delete), None, "the check failed");
        answer(&mut access, delete, Access::Allowed);
        assert_eq!(access.forbidden(delete), None);
        answer(&mut access, delete, Access::Forbidden);
        assert_eq!(
            access.forbidden(delete).as_deref(),
            Some("your access does not allow delete on deployments.apps named web in demo")
        );
    }

    // covers UP-140: every node's pane checks the access of Protect and Unprotect (a patch of the
    // node), but that does not offer them: a node off Karpenter, for which `offered` passes no
    // protection, offers neither, and no other kind checks them.
    #[test]
    fn a_nodes_protection_is_checked_here_and_offered_only_by_karpenter() {
        use crate::ui::resource_actions::offered_for;
        let nodes = KindId::new("", "nodes");
        let protect = [
            Gated::Write(ResourceAction::Protect),
            Gated::Write(ResourceAction::Unprotect),
        ];
        let gated = gated_for(&nodes, Subject::of(&nodes), false);
        assert!(protect.iter().all(|what| gated.contains(what)), "{gated:?}");
        for cordoned in [None, Some(false), Some(true)] {
            let offered = offered_for(&nodes, false, true, cordoned, None, None);
            assert!(
                !offered.contains(&ResourceAction::Protect)
                    && !offered.contains(&ResourceAction::Unprotect),
                "{offered:?}"
            );
        }
        let deployments = KindId::new("apps", "deployments");
        let gated = gated_for(&deployments, Subject::of(&deployments), true);
        assert!(
            !protect.iter().any(|what| gated.contains(what)),
            "{gated:?}"
        );
        let access = object("", "nodes", None, "ip-10-0-1-7");
        for what in protect {
            let asked = wanted(&access, what);
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].verb.as_str(), "patch");
        }
    }

    // covers UP-161: every CronJob's pane checks Trigger Now as a create of Jobs in its namespace
    // (not as a write of the CronJob), and no other kind checks it.
    #[test]
    fn a_cron_jobs_trigger_is_checked_as_a_create_of_jobs() {
        let trigger = Gated::Write(ResourceAction::TriggerCronJob);
        let cron_jobs = KindId::new("batch", "cronjobs");
        assert!(gated_for(&cron_jobs, Subject::of(&cron_jobs), false).contains(&trigger));
        let jobs = KindId::new("batch", "jobs");
        assert!(!gated_for(&jobs, Subject::of(&jobs), false).contains(&trigger));
        let access = object("batch", "cronjobs", Some("demo"), "nightly");
        let asked = wanted(&access, trigger);
        assert_eq!(asked.len(), 1);
        let check = &asked[0];
        assert_eq!(
            (
                check.verb.as_str(),
                check.group.as_str(),
                check.resource.as_str(),
                check.namespace.as_deref(),
                check.name.as_deref(),
            ),
            ("create", "batch", "jobs", Some("demo"), None)
        );
    }

    // covers UP-160: every CronJob's pane checks the access of Suspend and Resume Schedule (a
    // patch of the CronJob), and no other kind checks them.
    #[test]
    fn a_cron_jobs_suspension_is_checked_as_a_patch_of_it() {
        let suspension = [
            Gated::Write(ResourceAction::SuspendCronJob),
            Gated::Write(ResourceAction::ResumeCronJob),
        ];
        let cron_jobs = KindId::new("batch", "cronjobs");
        let gated = gated_for(&cron_jobs, Subject::of(&cron_jobs), false);
        assert!(
            suspension.iter().all(|what| gated.contains(what)),
            "{gated:?}"
        );
        let jobs = KindId::new("batch", "jobs");
        let gated = gated_for(&jobs, Subject::of(&jobs), false);
        assert!(
            !suspension.iter().any(|what| gated.contains(what)),
            "{gated:?}"
        );
        let access = object("batch", "cronjobs", Some("demo"), "nightly");
        for what in suspension {
            let asked = wanted(&access, what);
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].verb.as_str(), "patch");
            assert_eq!(asked[0].resource.as_str(), "cronjobs");
        }
    }

    // covers UP-121: a custom resource's Scale patches the object itself, so that is what it asks,
    // and only once discovery gave its kind Scale; a clear refusal disables it.
    #[test]
    fn a_custom_resource_scale_asks_for_a_patch_of_the_object() {
        let kind = KindId::new("example.dev", "widgets");
        let subject = Subject::of(&kind);
        let scale = Gated::Write(ResourceAction::Scale);
        assert!(!gated_for(&kind, subject, false).contains(&scale));
        assert!(gated_for(&kind, subject, true).contains(&scale));
        let mut access = object("example.dev", "widgets", Some("demo"), "web");
        let asked = wanted(&access, scale);
        assert_eq!(asked.len(), 1);
        assert_eq!(
            (
                asked[0].verb.as_str(),
                asked[0].subresource.as_deref(),
                asked[0].name.as_deref()
            ),
            ("patch", None, Some("web"))
        );
        answer(&mut access, scale, Access::Forbidden);
        assert_eq!(
            access.forbidden(scale).as_deref(),
            Some("your access does not allow patch on widgets.example.dev named web in demo")
        );
    }

    // A Role with `resourceNames` refuses the unnamed question and allows the object.
    #[test]
    fn an_action_on_an_object_asks_by_its_name() {
        let access = deployment();
        for what in [
            Gated::Edit,
            Gated::Write(ResourceAction::Delete),
            Gated::Write(ResourceAction::Scale),
            Gated::Write(ResourceAction::RolloutRestart),
        ] {
            let asked = wanted(&access, what);
            assert!(
                asked.iter().all(|c| c.name.as_deref() == Some("web")),
                "{what:?}: {asked:?}"
            );
        }
        let pod = object("", "pods", Some("demo"), "web-1");
        for what in [Gated::Logs, Gated::Shell] {
            let asked = wanted(&pod, what);
            assert!(
                !asked.is_empty() && asked.iter().all(|c| c.name.as_deref() == Some("web-1")),
                "{what:?}: {asked:?}"
            );
        }
    }

    #[test]
    fn a_workload_with_unknown_pods_is_not_refused_by_an_unnamed_denial() {
        let mut access = deployment();
        access
            .answers
            .insert(on_pods("log", "get", None), Access::Forbidden);
        access
            .answers
            .insert(on_pods("exec", "get", None), Access::Forbidden);
        access
            .answers
            .insert(on_pods("exec", "create", None), Access::Forbidden);
        assert_eq!(access.forbidden(Gated::Logs), None);
        assert_eq!(access.forbidden(Gated::Shell), None);
    }

    #[test]
    fn a_workloads_logs_are_refused_only_when_every_pod_is() {
        let mut access = deployment();
        access.targets = Targets {
            logs: vec!["web-1".into(), "web-2".into()],
            shell: Some("web-1".into()),
        };
        let refused = on_pods("log", "get", Some("web-1"));
        access.answers.insert(refused, Access::Forbidden);
        assert_eq!(access.forbidden(Gated::Logs), None, "web-2 is not known");
        let other = on_pods("log", "get", Some("web-2"));
        access.answers.insert(other.clone(), Access::Allowed);
        assert_eq!(access.forbidden(Gated::Logs), None, "web-2 is allowed");
        access.answers.insert(other, Access::Forbidden);
        assert_eq!(
            access.forbidden(Gated::Logs).as_deref(),
            Some("your access does not allow get on pods/log in demo")
        );
    }

    #[test]
    fn a_workloads_shell_follows_the_pod_it_opens_in() {
        let mut access = deployment();
        access.targets = Targets {
            logs: vec!["web-1".into(), "web-2".into()],
            shell: Some("web-2".into()),
        };
        access
            .answers
            .insert(on_pods("exec", "get", Some("web-1")), Access::Forbidden);
        assert_eq!(access.forbidden(Gated::Shell), None, "not its target");
        access
            .answers
            .insert(on_pods("exec", "get", Some("web-2")), Access::Forbidden);
        assert!(access.forbidden(Gated::Shell).is_some());
    }

    // Shell always sends a GET upgrade; `create` is required only on some servers.
    #[test]
    fn a_shell_is_refused_by_get_alone() {
        let mut pod = object("", "pods", Some("demo"), "web-1");
        let get = on_pods("exec", "get", Some("web-1"));
        let create = on_pods("exec", "create", Some("web-1"));
        pod.answers.insert(create, Access::Forbidden);
        assert_eq!(pod.forbidden(Gated::Shell), None, "create alone");
        pod.answers.insert(get.clone(), Access::Unknown);
        assert_eq!(pod.forbidden(Gated::Shell), None, "get is not known");
        pod.answers.insert(get, Access::Forbidden);
        assert_eq!(
            pod.forbidden(Gated::Shell).as_deref(),
            Some("your access does not allow get on pods/exec named web-1 in demo")
        );
    }

    // A forward sends a GET upgrade; a Service's pod is not known until a connection picks it.
    #[test]
    fn a_pods_port_forward_is_refused_by_get_on_portforward() {
        let mut pod = object("", "pods", Some("demo"), "web-1");
        let get = on_pods("portforward", "get", Some("web-1"));
        assert_eq!(wanted(&pod, Gated::PortForward), std::slice::from_ref(&get));
        assert_eq!(pod.forbidden(Gated::PortForward), None, "not asked yet");
        pod.answers.insert(get.clone(), Access::Unknown);
        assert_eq!(pod.forbidden(Gated::PortForward), None, "not known");
        pod.answers.insert(get, Access::Forbidden);
        assert_eq!(
            pod.forbidden(Gated::PortForward).as_deref(),
            Some("your access does not allow get on pods/portforward named web-1 in demo")
        );
        let service = object("", "services", Some("demo"), "web");
        assert!(wanted(&service, Gated::PortForward).is_empty());
    }

    #[test]
    fn a_drain_needs_the_node_patch_and_a_cluster_wide_pod_list() {
        let drain = Gated::Write(ResourceAction::Drain);
        let list = AccessCheck {
            namespace: None,
            group: String::new(),
            resource: "pods".into(),
            subresource: None,
            name: None,
            verb: "list".into(),
        };
        let patch = AccessCheck {
            namespace: None,
            group: String::new(),
            resource: "nodes".into(),
            subresource: None,
            name: Some("node-1".into()),
            verb: "patch".into(),
        };

        let mut access = object("", "nodes", None, "node-1");
        access.answers.insert(patch.clone(), Access::Allowed);
        access.answers.insert(list.clone(), Access::Forbidden);
        assert_eq!(
            access.forbidden(drain).as_deref(),
            Some("your access does not allow list on pods on this cluster")
        );

        access.answers.insert(list.clone(), Access::Unknown);
        assert_eq!(access.forbidden(drain), None, "the list is not known");

        access.answers.insert(list, Access::Allowed);
        access.answers.insert(patch, Access::Forbidden);
        assert_eq!(
            access.forbidden(drain).as_deref(),
            Some("your access does not allow patch on nodes named node-1 on this cluster")
        );
    }

    #[test]
    fn each_action_asks_for_the_verb_it_sends() {
        let access = deployment();
        let one = |what| wanted(&access, what).remove(0);
        assert_eq!(one(Gated::Edit).verb, "update");
        // A Secret's edit is a merge patch.
        let secret = object("", "secrets", Some("demo"), "db");
        assert_eq!(wanted(&secret, Gated::Edit).remove(0).verb, "patch");
        let scale = one(Gated::Write(ResourceAction::Scale));
        assert_eq!(
            (scale.verb.as_str(), scale.subresource.as_deref()),
            ("patch", Some("scale"))
        );
        assert_eq!(
            one(Gated::Write(ResourceAction::RolloutRestart)).verb,
            "patch"
        );
    }

    fn followed(server: &str, connection: (u64, u64), pods: &[&str]) -> Option<Followed> {
        Some(Followed {
            server: Some(server.into()),
            connection: Some(connection),
            targets: Targets {
                logs: pods.iter().map(|p| (*p).to_owned()).collect(),
                shell: None,
            },
        })
    }

    #[test]
    fn answers_do_not_outlive_their_connection() {
        let delete = Gated::Write(ResourceAction::Delete);
        let refused = |server, connection| {
            let mut access = deployment();
            assert!(access.follow(followed("https://a", (1, 1), &[])));
            answer(&mut access, delete, Access::Forbidden);
            assert!(access.follow(followed(server, connection, &[])));
            access.forbidden(delete)
        };
        assert_eq!(refused("https://b", (1, 1)), None, "re-pointed");
        assert_eq!(refused("https://a", (2, 1)), None, "a new slot");
        assert_eq!(refused("https://a", (1, 2)), None, "a changed definition");

        let mut access = deployment();
        access.follow(followed("https://a", (1, 1), &[]));
        answer(&mut access, delete, Access::Forbidden);
        assert!(!access.follow(followed("https://a", (1, 1), &[])), "same");
        assert!(access.follow(followed("https://a", (1, 1), &["web-1"])));
        assert!(access.forbidden(delete).is_some(), "new pods keep answers");
        assert!(access.follow(None));
        assert_eq!(access.forbidden(delete), None, "no connection");
    }

    #[test]
    fn a_denial_for_a_replaced_connection_is_dropped() {
        let delete = Gated::Write(ResourceAction::Delete);
        let mut access = deployment();
        let old = followed("https://a", (1, 1), &[]).unwrap();
        access.follow(Some(old.clone()));
        access.follow(followed("https://a", (2, 1), &[]));
        let denial = wanted(&access, delete)
            .into_iter()
            .map(|check| (check, Access::Forbidden))
            .collect();
        assert!(!access.set(&old, denial));
        assert_eq!(access.forbidden(delete), None);
    }

    // A denial must say exactly what to ask access for.
    #[test]
    fn a_reason_names_the_group_and_the_object_it_checked() {
        let delete = Gated::Write(ResourceAction::Delete);
        let refused = |mut access: ObjectAccess, what| {
            answer(&mut access, what, Access::Forbidden);
            access.forbidden(what).unwrap()
        };
        assert_eq!(
            refused(object("", "services", Some("demo"), "web"), delete),
            "your access does not allow delete on services named web in demo",
            "a core resource has no group"
        );
        assert_eq!(
            refused(
                object("cert-manager.io", "certificates", Some("demo"), "tls"),
                Gated::Edit
            ),
            "your access does not allow update on certificates.cert-manager.io named tls in demo"
        );
        assert_eq!(
            refused(deployment(), Gated::Write(ResourceAction::Scale)),
            "your access does not allow patch on deployments.apps/scale named web in demo"
        );
        // A check of the resource as a whole names no object.
        assert_eq!(
            refused(
                object("batch", "cronjobs", Some("demo"), "nightly"),
                Gated::Write(ResourceAction::TriggerCronJob)
            ),
            "your access does not allow create on jobs.batch in demo"
        );
    }

    #[test]
    fn a_cluster_scoped_reason_names_no_namespace() {
        let mut access = object("", "nodes", None, "node-1");
        let cordon = Gated::Write(ResourceAction::Cordon);
        answer(&mut access, cordon, Access::Forbidden);
        assert_eq!(
            access.forbidden(cordon).as_deref(),
            Some("your access does not allow patch on nodes named node-1 on this cluster")
        );
    }
}
