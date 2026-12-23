//! The resource actions of a selected row (UP-53, UP-54, UP-134, UP-135, UP-140, UP-160): delete,
//! scale, rollout restart, cordon, uncordon, drain, an autoscaler's pause, hold and resume, a
//! Karpenter node's protection from disruption, a CronJob's suspension, and a CronJob's Trigger
//! Now (UP-161), which creates a Job from its template, and a Deployment's Undo Rollout (#1073),
//! which puts back its previous revision's pod template.
//!
//! Each is a registered action. It asks what it needs first (a replica count, a drain's options),
//! has the core review it ([`CoreHandle::review_write`](flint_core::CoreHandle::review_write)),
//! and goes through the shared confirmation ([`write_confirm`]), which runs what was reviewed. A
//! target carries the object's uid and no `resourceVersion`, so a status update is no conflict.
//!
//! A write is never run again by itself: when the object changed, a new review opens, saying so,
//! and it takes a new confirmation.
//!
//! One write runs per object, across windows ([`RunningWrites`]). Two confirmations can be open
//! for one object, so the object is claimed as a confirmation runs, right before the write, and
//! released when the write ends, whatever became of the window it started in.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use flint_core::KindId;
use flint_core::action_kinds;
use flint_core::autoscaler_hold::{
    self, HPA_HELD, HoldAction, HoldChange, HoldState, ReplicaRange, ScaledWorkload,
};
use flint_core::cronjob_suspend::{self, SuspendChange};
use flint_core::display::{ClusterNames, cluster_name_key, single_line};
use flint_core::karpenter_protect::{self, ProtectChange};
use flint_core::redact::first_line;
use flint_core::rollout_undo;
use flint_core::write::{
    BlockedReason, DrainProgress, DrainReport, PodName, ResourceChange, WriteAction, WriteError,
    WriteOutcome, WriteProposal, WriteReview, WriteTarget,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, v_flex};
use gpui_kit::*;

use super::confirm::{self, DialogText, ObjectGuard};
use super::detail::access::Gated;
use super::detail::{DetailView, Opening, Subject, protected_reason, refused};
use super::notice::{notice, notice_with};
use super::registry::{
    self, Bind, CordonNode, DeleteObject, DrainNode, DrainOption, HoldReplicas, OnView, OpenObject,
    PauseAutoscaler, ProtectNode, RestartObject, ResumeAutoscaler, ResumeCronJob, ScaleObject,
    ShowDrainReport, SuspendCronJob, ToggleDrainOption, TriggerCronJob, UncordonNode, UndoRollout,
    UnprotectNode,
};
use super::row_menu::Availability;
use super::validated_field::ValidatedField;
use super::workspace::Workspace;
use super::write_binding::{ConnectionGuard, connection_changed_text};
use super::write_confirm;

/// The most replicas a workload can have: the API's `int32`.
const MAX_REPLICAS: u32 = i32::MAX as u32;

/// How many pods a line of a drain's report names; the rest are counted.
const REPORT_NAMES: usize = 5;

/// How many named PodDisruptionBudgets a drain's report lists for blocked pods; the pods of the
/// rest are counted.
const REPORT_BUDGETS: usize = 3;

/// How many eviction failures, each with the server's reason, a drain's report lists; the pods of
/// the rest are counted.
const REPORT_FAILURES: usize = 3;

/// The longest reason from the server a drain's report quotes.
const REPORT_REASON_LEN: usize = 120;

/// How many running drains the strip names; the rest are counted.
const STRIP_NAMES: usize = 3;

/// A resource action, as the row menu and the guards know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum ResourceAction {
    Delete,
    Scale,
    RolloutRestart,
    Cordon,
    Uncordon,
    Drain,
    /// An autoscaler's ([`autoscaler_hold`]).
    Pause,
    HoldReplicas,
    Resume,
    /// A Karpenter node's ([`karpenter_protect`]).
    Protect,
    Unprotect,
    /// A CronJob's ([`cronjob_suspend`]).
    SuspendCronJob,
    ResumeCronJob,
    /// A CronJob's ([`flint_core::cronjob_trigger`]): creates a Job from its template now.
    TriggerCronJob,
    /// A Deployment's ([`flint_core::rollout_undo`]): puts back its previous revision's pod
    /// template.
    UndoRollout,
}

impl ResourceAction {
    /// The entry of an autoscaler's `action`.
    fn of_hold(action: HoldAction) -> Self {
        match action {
            HoldAction::Pause => ResourceAction::Pause,
            HoldAction::Hold => ResourceAction::HoldReplicas,
            HoldAction::Resume => ResourceAction::Resume,
        }
    }

    /// The menu's entry. Each opens a dialog first.
    pub(in crate::ui) fn label(self) -> &'static str {
        match self {
            ResourceAction::Delete => "Delete…",
            ResourceAction::Scale => "Scale…",
            ResourceAction::RolloutRestart => "Rollout Restart…",
            ResourceAction::Cordon => "Cordon…",
            ResourceAction::Uncordon => "Uncordon…",
            ResourceAction::Drain => "Drain…",
            ResourceAction::Pause => "Pause…",
            ResourceAction::HoldReplicas => "Hold Replicas…",
            ResourceAction::Resume => "Resume…",
            ResourceAction::Protect => "Protect from Disruption…",
            ResourceAction::Unprotect => "Allow Disruption…",
            ResourceAction::SuspendCronJob => "Suspend…",
            ResourceAction::ResumeCronJob => "Resume Schedule…",
            ResourceAction::TriggerCronJob => "Trigger Now…",
            ResourceAction::UndoRollout => "Undo Rollout…",
        }
    }

    /// The registered action.
    pub(in crate::ui) fn boxed(self) -> Box<dyn Action> {
        match self {
            ResourceAction::Delete => Box::new(DeleteObject),
            ResourceAction::Scale => Box::new(ScaleObject),
            ResourceAction::RolloutRestart => Box::new(RestartObject),
            ResourceAction::Cordon => Box::new(CordonNode),
            ResourceAction::Uncordon => Box::new(UncordonNode),
            ResourceAction::Drain => Box::new(DrainNode),
            ResourceAction::Pause => Box::new(PauseAutoscaler),
            ResourceAction::HoldReplicas => Box::new(HoldReplicas),
            ResourceAction::Resume => Box::new(ResumeAutoscaler),
            ResourceAction::Protect => Box::new(ProtectNode),
            ResourceAction::Unprotect => Box::new(UnprotectNode),
            ResourceAction::SuspendCronJob => Box::new(SuspendCronJob),
            ResourceAction::ResumeCronJob => Box::new(ResumeCronJob),
            ResourceAction::TriggerCronJob => Box::new(TriggerCronJob),
            ResourceAction::UndoRollout => Box::new(UndoRollout),
        }
    }

    /// Which resource action `action` is, if it is one.
    pub(in crate::ui) fn of(action: &dyn Action) -> Option<Self> {
        let any = action.as_any();
        [
            (any.is::<DeleteObject>(), ResourceAction::Delete),
            (any.is::<ScaleObject>(), ResourceAction::Scale),
            (any.is::<RestartObject>(), ResourceAction::RolloutRestart),
            (any.is::<CordonNode>(), ResourceAction::Cordon),
            (any.is::<UncordonNode>(), ResourceAction::Uncordon),
            (any.is::<DrainNode>(), ResourceAction::Drain),
            (any.is::<PauseAutoscaler>(), ResourceAction::Pause),
            (any.is::<HoldReplicas>(), ResourceAction::HoldReplicas),
            (any.is::<ResumeAutoscaler>(), ResourceAction::Resume),
            (any.is::<ProtectNode>(), ResourceAction::Protect),
            (any.is::<UnprotectNode>(), ResourceAction::Unprotect),
            (any.is::<SuspendCronJob>(), ResourceAction::SuspendCronJob),
            (any.is::<ResumeCronJob>(), ResourceAction::ResumeCronJob),
            (any.is::<TriggerCronJob>(), ResourceAction::TriggerCronJob),
            (any.is::<UndoRollout>(), ResourceAction::UndoRollout),
        ]
        .into_iter()
        .find_map(|(is, resource)| is.then_some(resource))
    }

    /// What is done to an object while this runs ("web is being scaled").
    fn doing(self) -> &'static str {
        match self {
            ResourceAction::Delete => "deleted",
            ResourceAction::Scale => "scaled",
            ResourceAction::RolloutRestart => "restarted",
            ResourceAction::Cordon => "cordoned",
            ResourceAction::Uncordon => "uncordoned",
            ResourceAction::Drain => "drained",
            ResourceAction::Pause => "paused",
            ResourceAction::HoldReplicas => "held",
            ResourceAction::Resume => "resumed",
            ResourceAction::Protect => "protected",
            ResourceAction::Unprotect => "unprotected",
            ResourceAction::SuspendCronJob => "suspended",
            ResourceAction::ResumeCronJob => "resumed",
            ResourceAction::TriggerCronJob => "triggered",
            ResourceAction::UndoRollout => "rolled back",
        }
    }

    /// What could not be done, as a refusal's sentence starts.
    pub(in crate::ui) fn cant(self) -> &'static str {
        match self {
            ResourceAction::Delete => "Can't delete it",
            ResourceAction::Scale => "Can't scale it",
            ResourceAction::RolloutRestart => "Can't restart it",
            ResourceAction::Cordon => "Can't cordon the node",
            ResourceAction::Uncordon => "Can't uncordon the node",
            ResourceAction::Drain => "Can't drain the node",
            ResourceAction::Pause => "Can't pause it",
            ResourceAction::HoldReplicas => "Can't hold it",
            ResourceAction::Resume => "Can't resume it",
            ResourceAction::Protect => "Can't protect the node",
            ResourceAction::Unprotect => "Can't unprotect the node",
            ResourceAction::SuspendCronJob => "Can't suspend it",
            ResourceAction::ResumeCronJob => "Can't resume it",
            ResourceAction::TriggerCronJob => "Can't trigger it",
            ResourceAction::UndoRollout => "Can't undo its rollout",
        }
    }
}

/// What runs on an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum RunningWrite {
    Action(ResourceAction),
    YamlEdit,
}

impl From<ResourceAction> for RunningWrite {
    fn from(action: ResourceAction) -> Self {
        RunningWrite::Action(action)
    }
}

impl RunningWrite {
    fn doing(self) -> &'static str {
        match self {
            RunningWrite::Action(action) => action.doing(),
            RunningWrite::YamlEdit => "edited",
        }
    }
}

/// The object a write runs on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::ui) struct WriteKey {
    cluster: String,
    kind: KindId,
    namespace: Option<String>,
    name: String,
}

impl WriteKey {
    pub(in crate::ui) fn new(
        cluster: &str,
        kind: &KindId,
        namespace: Option<&str>,
        name: &str,
    ) -> Self {
        WriteKey {
            cluster: cluster.to_owned(),
            kind: kind.clone(),
            namespace: namespace.map(str::to_owned),
            name: name.to_owned(),
        }
    }

    pub(in crate::ui) fn of(target: &WriteTarget) -> Self {
        Self::new(
            &target.cluster,
            &target.kind,
            target.namespace.as_deref(),
            &target.name,
        )
    }

    pub(in crate::ui) fn kind(&self) -> &KindId {
        &self.kind
    }

    pub(in crate::ui) fn cluster(&self) -> &str {
        &self.cluster
    }

    /// "demo/web on prod", as a done notice names it.
    pub(in crate::ui) fn named(&self) -> String {
        let name = match &self.namespace {
            Some(ns) => format!("{ns}/{}", self.name),
            None => self.name.clone(),
        };
        single_line(&format!("{name} on {}", self.cluster))
    }

    /// Opens it on its cluster, while that is at `server`.
    pub(in crate::ui) fn open_object(&self, server: Option<String>) -> OpenObject {
        OpenObject {
            kind: self.kind.as_str().to_owned(),
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            cluster: Some(self.cluster.clone()),
            server,
        }
    }

    /// Why no other action can run on this object while `running` does.
    fn busy(&self, running: RunningWrite) -> String {
        format!("{} is being {}", self.name, running.doing())
    }
}

/// A drain that ended, until its report is viewed or a newer one replaces it.
struct FinishedDrain {
    /// The cluster's context: two clusters can have a node of one name. Its label is made when
    /// the result is shown, by [`cluster_shown`].
    cluster: String,
    node: String,
    report: DrainReport,
}

/// The writes running now, in every window, where each running drain is, and the latest drain's
/// result.
#[derive(Default)]
pub(in crate::ui) struct RunningWrites {
    running: BTreeMap<WriteKey, RunningWrite>,
    progress: BTreeMap<WriteKey, DrainProgress>,
    finished: Option<FinishedDrain>,
}

impl Global for RunningWrites {}

/// What runs on `key` now, if anything.
pub(in crate::ui) fn running_on(key: &WriteKey, cx: &App) -> Option<RunningWrite> {
    cx.try_global::<RunningWrites>()?.running.get(key).copied()
}

/// Claims `key` for `action`. `Err` says what runs on it already.
pub(in crate::ui) fn claim(
    key: &WriteKey,
    write: impl Into<RunningWrite>,
    cx: &mut App,
) -> Result<(), String> {
    if let Some(running) = running_on(key, cx) {
        return Err(key.busy(running));
    }
    cx.update_default_global::<RunningWrites, _>(|writes, _| {
        writes.running.insert(key.clone(), write.into());
    });
    Ok(())
}

/// Ends the claim on `key`, and with it any progress told for it.
pub(in crate::ui) fn release(key: &WriteKey, cx: &mut App) {
    cx.update_default_global::<RunningWrites, _>(|writes, _| {
        writes.running.remove(key);
        writes.progress.remove(key);
    });
}

/// Keeps where the drain of `key` is, for its strip, while that drain runs.
pub(in crate::ui) fn record_progress(key: &WriteKey, progress: DrainProgress, cx: &mut App) {
    if running_on(key, cx) != Some(RunningWrite::Action(ResourceAction::Drain)) {
        return;
    }
    cx.update_default_global::<RunningWrites, _>(|writes, _| {
        writes.progress.insert(key.clone(), progress);
    });
}

/// Whether rows of `kind` have a resource action, whatever state the object is in. A kind that
/// can be deleted has one (`deletable`, from discovery's verbs), and so does one with Scale
/// (`scalable`: [`Workspace::kind_scale_paths`]).
pub(in crate::ui) fn kind_has_actions(kind: &KindId, scalable: bool, deletable: bool) -> bool {
    deletable
        || scalable
        || action_kinds::restarts(kind)
        || kind.as_str() == "nodes"
        || cronjob_suspend::is_cron_jobs(kind)
        || !autoscaler_hold::offered(kind).is_empty()
}

/// The actions a row of `kind` offers, in menu order, the destructive one last. A node offers
/// Uncordon when `cordoned`, else Cordon (also while that is not known yet, disabled); and on a
/// cluster serving Karpenter, a node it manages offers Allow Disruption when `protected`, else
/// Protect from Disruption (`None`: neither, as for a node not loaded yet). A CronJob offers
/// Trigger Now, then Resume Schedule when `suspended`, else Suspend (`None`: none of them, as for
/// one not loaded yet).
pub(in crate::ui) fn offered_for(
    kind: &KindId,
    scalable: bool,
    deletable: bool,
    cordoned: Option<bool>,
    protected: Option<bool>,
    suspended: Option<bool>,
) -> Vec<ResourceAction> {
    let mut actions = Vec::new();
    if scalable {
        actions.push(ResourceAction::Scale);
    }
    if action_kinds::restarts(kind) {
        actions.push(ResourceAction::RolloutRestart);
    }
    if rollout_undo::is_deployments(kind) {
        actions.push(ResourceAction::UndoRollout);
    }
    let holds = autoscaler_hold::offered(kind);
    actions.extend(holds.iter().copied().map(ResourceAction::of_hold));
    if kind.as_str() == "nodes" {
        actions.push(if cordoned == Some(true) {
            ResourceAction::Uncordon
        } else {
            ResourceAction::Cordon
        });
        actions.push(ResourceAction::Drain);
        actions.extend(protected.map(|protected| {
            if protected {
                ResourceAction::Unprotect
            } else {
                ResourceAction::Protect
            }
        }));
    }
    if cronjob_suspend::is_cron_jobs(kind) {
        // A suspended CronJob can be triggered too: the Job runs, the schedule stays suspended.
        if suspended.is_some() {
            actions.push(ResourceAction::TriggerCronJob);
        }
        actions.extend(suspended.map(|suspended| {
            if suspended {
                ResourceAction::ResumeCronJob
            } else {
                ResourceAction::SuspendCronJob
            }
        }));
    }
    if deletable {
        actions.push(ResourceAction::Delete);
    }
    actions
}

/// The actions the selected row offers now.
pub(in crate::ui) fn offered(ws: &Workspace, detail: &DetailView, cx: &App) -> Vec<ResourceAction> {
    let object = detail.object();
    let deletable = ws.kind_deletable(&object.cluster, &object.kind, cx);
    let scalable = ws
        .kind_scale_paths(&object.cluster, &object.kind, cx)
        .is_some();
    let is_node = object.kind.as_str() == "nodes";
    let cordoned = is_node.then(|| detail.node_cordoned().ok()).flatten();
    // Only on a cluster serving Karpenter, and a node it manages, once loaded.
    let protected = (is_node && ws.karpenter_served(&object.cluster, cx))
        .then(|| detail.node_protection().ok())
        .flatten()
        .and_then(karpenter_protect::Protection::is_protected);
    // Once loaded, and only while its suspend field reads as a boolean.
    let suspended = cronjob_suspend::is_cron_jobs(&object.kind)
        .then(|| detail.cron_job_suspended().ok().flatten())
        .flatten();
    offered_for(
        &object.kind,
        scalable,
        deletable,
        cordoned,
        protected,
        suspended,
    )
}

/// Whether `action` can run on the selected row now, and why not: what the menu shows, the
/// guards check, and the handler checks again.
pub(in crate::ui) fn available(ws: &Workspace, action: ResourceAction, cx: &App) -> Availability {
    check(ws, action, cx).map_err(|refusal| refusal.why)
}

/// Why a resource action cannot run now.
pub(in crate::ui) struct Refusal {
    pub why: String,
    /// The cluster's protection is what refused it: the menu shortens this one, by this
    /// decision and never by comparing the text.
    pub protected: bool,
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Refusal {
            why,
            protected: false,
        }
    }
}

/// [`available`], saying whether protection is the reason.
fn check(ws: &Workspace, action: ResourceAction, cx: &App) -> Result<(), Refusal> {
    let detail = ws.shown_detail(cx).map_err(str::to_owned)?;
    check_on(ws, detail.read(cx), action, cx)
}

/// [`check`] for the row whose menu is open: the menu shows the row, so it is on screen, and is
/// built while its list is being updated, which cannot be asked then. What the menu's entry runs
/// goes through [`check`] again.
pub(in crate::ui) fn check_on(
    ws: &Workspace,
    detail: &DetailView,
    action: ResourceAction,
    cx: &App,
) -> Result<(), Refusal> {
    let object = detail.object();
    let key = WriteKey::new(
        &object.cluster,
        &object.kind,
        object.namespace.as_deref(),
        &object.name,
    );
    if let Some(running) = running_on(&key, cx) {
        return Err(key.busy(running).into());
    }
    if !offered(ws, detail, cx).contains(&action) {
        return Err(not_offered(action, detail).into());
    }
    if let Some(why) = ws.sessions_blocked(&object.cluster, cx) {
        return Err(why.into());
    }
    // Checked before protection, as the access mode is: no unlock would allow this write.
    if let Some(why) = ws.writes_paused_why(&object.cluster, cx) {
        return Err(why.into());
    }
    if ws.is_protected(&object.cluster, cx) {
        return Err(Refusal {
            why: protected_reason(&ws.cluster_names(cx).exact(&object.cluster)),
            protected: true,
        });
    }
    if detail.is_gone() {
        return Err(format!("{} was deleted", object.name).into());
    }
    if action == ResourceAction::Cordon {
        // Offered while the node is not known: it says what it waits for.
        detail.node_cordoned()?;
    }
    if let Some(why) = pause_refusal(action, detail) {
        return Err(why.into());
    }
    match detail.forbidden(Gated::Write(action)) {
        Some(why) => Err(why.into()),
        None => Ok(()),
    }
}

/// Why an autoscaler's Pause, Hold or Resume is not offered: its state is not known yet, or
/// ([`autoscaler_hold::refused`]) the action would change nothing or pause over an annotation
/// whose effect is not known. Hold asks for its count first, and its review says whether that
/// is the count held already.
fn pause_refusal(action: ResourceAction, detail: &DetailView) -> Option<String> {
    let hold = match action {
        ResourceAction::Pause => HoldAction::Pause,
        ResourceAction::HoldReplicas => HoldAction::Hold,
        ResourceAction::Resume => HoldAction::Resume,
        _ => return None,
    };
    match detail.hold_state() {
        Err(why) => Some(why),
        Ok(Some(state)) => {
            let workload = detail.scaled_workload();
            let why = autoscaler_hold::paused_by_status(hold, state, &workload)
                .or_else(|| autoscaler_hold::refused(hold, state))?;
            Some(format!("{} {why}", detail.object().name))
        }
        Ok(None) => None,
    }
}

/// Why a node does not offer Protect from Disruption or Allow Disruption: it is not a node, it is
/// not loaded yet, Karpenter does not manage it or its cluster does not serve Karpenter, or
/// ([`karpenter_protect::refused`]) the change would do nothing.
fn protect_not_offered(action: ResourceAction, detail: &DetailView) -> String {
    let name = &detail.object().name;
    let change = match action {
        ResourceAction::Unprotect => ProtectChange::Unprotect,
        _ => ProtectChange::Protect,
    };
    match detail.node_protection() {
        Err(why) => why,
        Ok(state) => match karpenter_protect::refused(change, state) {
            Some(why) => format!("{name} {why}"),
            None => format!("{name}'s cluster does not serve Karpenter"),
        },
    }
}

/// Why a CronJob does not offer Suspend or Resume Schedule: it is not a CronJob, it is not loaded
/// yet, or ([`cronjob_suspend::refused`]) the change would do nothing.
fn suspend_not_offered(action: ResourceAction, detail: &DetailView) -> String {
    let name = &detail.object().name;
    let change = match action {
        ResourceAction::ResumeCronJob => SuspendChange::Resume,
        _ => SuspendChange::Suspend,
    };
    match detail.cron_job_suspended() {
        Err(why) => why,
        Ok(state) => match cronjob_suspend::refused(change, state) {
            Some(why) => format!("{name} {why}"),
            None => format!("{} does not apply to this kind", action.label()),
        },
    }
}

/// Why the row does not offer `action`.
fn not_offered(action: ResourceAction, detail: &DetailView) -> String {
    let name = &detail.object().name;
    match (action, detail.node_cordoned()) {
        (ResourceAction::Cordon, Ok(true)) => format!("{name} is cordoned already"),
        (ResourceAction::Uncordon, Ok(false)) => format!("{name} is not cordoned"),
        (ResourceAction::Uncordon, Err(why)) => why,
        (ResourceAction::Protect | ResourceAction::Unprotect, _) => {
            protect_not_offered(action, detail)
        }
        (ResourceAction::SuspendCronJob | ResourceAction::ResumeCronJob, _) => {
            suspend_not_offered(action, detail)
        }
        (ResourceAction::TriggerCronJob, _) => match detail.cron_job_suspended() {
            Err(why) => why,
            Ok(None) => format!("{name} has a suspend field Flint can't read"),
            Ok(Some(_)) => format!("{} does not apply to this kind", action.label()),
        },
        _ => format!("{} does not apply to this kind", action.label()),
    }
}

/// The change to review for the selected row: its uid (a row of an API that sends none is keyed
/// by its name, which is no uid), and no `resourceVersion`. A cluster set's row names the server
/// it was admitted on, so the gate refuses the change if its context points elsewhere now.
pub(in crate::ui) fn target_of(ws: &Workspace, cx: &App) -> Option<WriteTarget> {
    let detail = ws.detail_view()?.read(cx);
    let object = detail.object().clone();
    let server = match detail.row_server() {
        Some(pinned) => Some(pinned.to_owned()),
        None => ws
            .cluster_summary(&object.cluster, cx)
            .and_then(|c| c.info.server.clone()),
    };
    let uid = Some(object.uid.to_string()).filter(|u| !u.contains('/') && *u != object.name);
    Some(WriteTarget {
        cluster: object.cluster,
        server,
        kind: object.kind,
        namespace: object.namespace,
        name: object.name,
        uid,
        resource_version: None,
    })
}

/// A change on its way through review and confirmation.
#[derive(Clone)]
struct Request {
    /// The handle of the view the action was offered from: a set's row is bound to its member,
    /// so a dialog left open cannot review on a definition that came later.
    core: flint_core::CoreHandle,
    action: ResourceAction,
    target: WriteTarget,
    proposal: WriteProposal,
    /// The connection the action was asked for on: every step after it needs this one.
    guard: ConnectionGuard,
}

/// Runs `action` on the selected row: its dialog if it has one, then the review.
pub(in crate::ui) fn request(
    ws: &mut Workspace,
    action: ResourceAction,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let target = match available(ws, action, cx).map(|()| target_of(ws, cx)) {
        Ok(Some(target)) => target,
        Ok(None) => return,
        Err(why) => {
            ws.refuse(refused(Opening::Write(action), &why), cx);
            return;
        }
    };
    let core = ws.detail_view().map_or_else(
        || ws.core(cx).clone(),
        |detail| detail.read(cx).write_core().clone(),
    );
    let Some(guard) = ws.connection_guard(&target.cluster, cx) else {
        ws.refuse(
            refused(Opening::Write(action), &connection_changed_text()),
            cx,
        );
        return;
    };
    let proposal = match action {
        ResourceAction::Scale => return open_scale(ws, core, target, guard, window, cx),
        ResourceAction::Drain => return open_drain(core, target, guard, window, cx),
        ResourceAction::HoldReplicas => return open_hold(ws, core, target, guard, window, cx),
        ResourceAction::Pause => WriteProposal::Autoscaler(HoldChange::Pause),
        ResourceAction::Resume => WriteProposal::Autoscaler(HoldChange::Resume),
        ResourceAction::Protect => WriteProposal::Disruption(ProtectChange::Protect),
        ResourceAction::Unprotect => WriteProposal::Disruption(ProtectChange::Unprotect),
        ResourceAction::SuspendCronJob => WriteProposal::Suspend(SuspendChange::Suspend),
        ResourceAction::ResumeCronJob => WriteProposal::Suspend(SuspendChange::Resume),
        ResourceAction::TriggerCronJob => WriteProposal::TriggerNow,
        ResourceAction::UndoRollout => WriteProposal::UndoRollout,
        ResourceAction::Delete => WriteProposal::Delete,
        ResourceAction::RolloutRestart => WriteProposal::RolloutRestart,
        ResourceAction::Cordon => WriteProposal::Cordon,
        ResourceAction::Uncordon => WriteProposal::Uncordon,
    };
    let request = Request {
        core,
        action,
        target,
        proposal,
        guard,
    };
    start_review(ws, request, None, window, cx);
}

/// Has the core review `request`; the confirmation opens with the result, first saying `note`.
fn start_review(
    ws: &mut Workspace,
    request: Request,
    note: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let review = request
        .core
        .review_write_with_blast(request.target.clone(), request.proposal.clone());
    // A copy fetched after this may already show a change the review's read missed.
    let asked = jiff::Timestamp::now();
    let handle = window.window_handle();
    let task = cx.spawn(async move |this, cx| {
        let result = review.await;
        let _ = cx.update_window(handle, |_, window, cx| {
            let _ = this.update(cx, |ws, cx| {
                reviewed(ws, request, note, asked, result, window, cx)
            });
        });
    });
    ws.set_write_review(task);
}

fn reviewed(
    ws: &mut Workspace,
    request: Request,
    note: Option<String>,
    asked: jiff::Timestamp,
    result: Result<WriteReview, WriteError>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // A review that comes back from another connection is not offered, whatever it says.
    if !request.guard.holds(cx) {
        ws.refuse_held(connection_changed_text(), cx);
        return;
    }
    // Nor one of a row no longer selected: nothing would watch its object while it is open.
    if !still_shown(ws, &request.target, cx) {
        let why = format!(
            "{} is no longer selected, so its review was not opened. Nothing was applied.",
            request.target.name
        );
        ws.refuse(why, cx);
        return;
    }
    // Nor over a view that covers it: the question would be about something out of sight.
    if ws.shown_detail(cx).is_err() {
        ws.refuse(review_dropped(&request.target.name), cx);
        return;
    }
    match result {
        Ok(review) => confirm_review(ws, request, review, note, asked, window, cx),
        // Another object has the name now: this review is of that one, and says so.
        Err(WriteError::Replaced) if request.target.uid.is_some() => {
            let note = replaced_note(&request.target.name);
            let mut request = request;
            request.target.uid = None;
            start_review(ws, request, Some(note), window, cx);
        }
        Err(error) => ws.refuse(
            refused(Opening::Write(request.action), &error_text(&error)),
            cx,
        ),
    }
}

/// What is said of a review that came back after its object left the screen.
pub(in crate::ui) fn review_dropped(name: &str) -> String {
    format!("{name} is no longer on screen, so its review was not opened. Nothing was applied.")
}

/// A refused action as it is said here: the core's wording for a context that moved is about a
/// shell tab. Only the wording differs: the refusal stands.
pub(in crate::ui) fn error_text(error: &WriteError) -> String {
    match error {
        WriteError::Refused(flint_core::protection::WriteRefusal::Moved { cluster }) => format!(
            "\"{cluster}\" points at another server than this object was opened from, so the \
             change was refused; open the object again"
        ),
        other => other.to_string(),
    }
}

/// Whether the detail pane still shows `target`, by key and, when it names one, uid.
fn still_shown(ws: &Workspace, target: &WriteTarget, cx: &App) -> bool {
    ws.detail_view().is_some_and(|detail| {
        let detail = detail.read(cx);
        shown_key(detail) == WriteKey::of(target)
            && target
                .uid
                .as_deref()
                .is_none_or(|uid| uid == &*detail.object().uid)
    })
}

fn confirm_review(
    ws: &mut Workspace,
    request: Request,
    review: WriteReview,
    note: Option<String>,
    asked: jiff::Timestamp,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // The handle it was reviewed through: a set's row runs bound to its member too.
    let core = request.core.clone();
    let names = ws.cluster_names(cx);
    let this = cx.weak_entity();
    let handle = window.window_handle();
    let key = WriteKey::of(&request.target);
    let object = ReviewedObject::of(ws, &review, asked, cx).guard(this.clone());
    // A fetch running now began before the review and cannot speak for it: fetch once more.
    if let Some(detail) = ws.detail_view() {
        detail.update(cx, |detail, _| detail.fetch_again_after_running());
    }
    let begin = {
        let (key, this, action, object) =
            (key.clone(), this.clone(), request.action, object.clone());
        move |cx: &mut App| {
            // Changed since its review, as this window last fetched it: nothing runs.
            if let Some(why) = object.changed(cx) {
                let _ = this.update(cx, |ws, cx| ws.refuse(why, cx));
                return false;
            }
            match claim(&key, action, cx) {
                Ok(()) => true,
                Err(why) => {
                    let _ = this.update(cx, |ws, cx| {
                        ws.refuse(refused(Opening::Write(action), &why), cx)
                    });
                    false
                }
            }
        }
    };
    write_confirm::open_noted(
        window,
        cx,
        core,
        review,
        &names,
        note.as_deref(),
        request.guard.clone(),
        Some(object),
        begin,
        {
            let key = key.clone();
            move |progress, cx| record_progress(&key, progress, cx)
        },
        move |result, cx| {
            // First, and outside the window: a closed one must not keep the object claimed.
            release(&key, cx);
            if let Ok(WriteOutcome {
                drain: Some(report),
                ..
            }) = &result
            {
                let finished = FinishedDrain {
                    cluster: request.target.cluster.clone(),
                    node: request.target.name.clone(),
                    report: report.clone(),
                };
                cx.update_default_global::<RunningWrites, _>(|writes, _| {
                    writes.finished = Some(finished);
                });
            }
            let request = request.clone();
            let this = this.clone();
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| written(ws, request, result, window, cx));
            });
        },
    );
    // A copy fetched while the review ran may show a change already: nothing else would ask.
    ws.close_changed_confirmations(window, cx);
}

/// What a confirmation saw of its object when its review was asked for. A copy this window
/// fetches after that and shows another object, or for a scale another count, closes the confirmation:
/// a second one left open does not run after the first changed the object. The write checks the
/// uid and the count again on the server whatever this says.
#[derive(Clone)]
struct ReviewedObject {
    key: WriteKey,
    name: String,
    uid: Option<String>,
    /// For a scale: the count reviewed, and where its review read it.
    count: Option<(u32, Option<action_kinds::ScalePaths>)>,
    at: jiff::Timestamp,
    /// For a restart: the pod template's `restartedAt` as reviewed. Another one shows a restart
    /// ran since, which this one would repeat.
    restarted_at: Option<Option<String>>,
    /// Whether the pane showed this very object when the review came back. One that did not (a
    /// review of an object created again under the name) cannot say it changed: the server's
    /// checks of the uid and the count still hold.
    watched: bool,
}

impl ReviewedObject {
    /// `asked`: when the review was asked for. A copy fetched since may be newer than its read.
    fn of(ws: &Workspace, review: &WriteReview, asked: jiff::Timestamp, cx: &App) -> Self {
        let target = review.target();
        let (count, restarted_at) = match review.action() {
            WriteAction::Resource(action) => {
                let count = match action.change() {
                    // Read where the review read it, not where discovery said.
                    ResourceChange::Scale { from, .. } => {
                        Some((*from, action.scale_paths().cloned()))
                    }
                    _ => None,
                };
                let restarted = action.restarted_at().map(|at| at.map(str::to_owned));
                (count, restarted)
            }
            _ => (None, None),
        };
        let key = WriteKey::of(target);
        let watched = ws.detail_view().is_some_and(|detail| {
            let detail = detail.read(cx);
            let shown = detail.object();
            shown_key(detail) == key
                && !detail.is_gone()
                && target.uid.as_deref() == Some(&*shown.uid)
        });
        ReviewedObject {
            key,
            name: target.name.clone(),
            uid: target.uid.clone(),
            count,
            at: asked,
            restarted_at,
            watched,
        }
    }

    /// Why `detail` says the object changed since the review, if it does. A pane that no longer
    /// shows the object says so too.
    fn changed(&self, detail: Option<&DetailView>) -> Option<String> {
        let changed = || Some(object_changed_text(&self.name));
        // A pane still on another copy cannot say what changed, but it still says whether the
        // row is selected.
        if !self.watched {
            return match detail {
                Some(detail) if shown_key(detail) == self.key => None,
                _ => changed(),
            };
        }
        let Some(detail) = detail else {
            return changed();
        };
        if shown_key(detail) != self.key || detail.is_gone() {
            return changed();
        }
        // A copy from before the review was asked for says nothing about what changed since.
        let object = detail.fetched_since(self.at)?;
        let uid = object
            .pointer("/metadata/uid")
            .and_then(serde_json::Value::as_str);
        if self.uid.is_some() && uid != self.uid.as_deref() {
            return changed();
        }
        let restarted = object
            .pointer("/spec/template/metadata/annotations")
            .and_then(|a| a.get("kubectl.kubernetes.io/restartedAt"))
            .and_then(serde_json::Value::as_str);
        if self
            .restarted_at
            .as_ref()
            .is_some_and(|at| at.as_deref() != restarted)
        {
            return changed();
        }
        // An autoscaler's pause is not checked here: the write rechecks its live state and binds
        // its patch to the version it read, so a pause changed since is a conflict there.
        match &self.count {
            Some((from, Some(paths))) if paths.replicas(object) == Some(*from) => None,
            Some(_) => changed(),
            None => None,
        }
    }

    /// The guard of a confirmation in the window of `ws`.
    fn guard(self, ws: WeakEntity<Workspace>) -> ObjectGuard {
        ObjectGuard::new(move |cx| {
            let ws = ws.upgrade()?;
            let detail = ws.read(cx).detail_view().map(|d| d.read(cx));
            self.changed(detail)
        })
    }
}

/// The object `detail` shows, as a write names it.
fn shown_key(detail: &DetailView) -> WriteKey {
    let shown = detail.object();
    WriteKey::new(
        &shown.cluster,
        &shown.kind,
        shown.namespace.as_deref(),
        &shown.name,
    )
}

/// Why a confirmation closed by itself, or did not run.
fn object_changed_text(name: &str) -> String {
    format!(
        "{name} changed since it was reviewed, so its confirmation was closed. Nothing was applied."
    )
}

/// What follows a write that ran, in the window it started in. A drain's result is in the strip.
fn written(
    ws: &mut Workspace,
    request: Request,
    result: Result<WriteOutcome, WriteError>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    match result {
        Ok(_) => {}
        // Never run again by itself: a new review, and a new confirmation.
        Err(WriteError::Conflict | WriteError::Replaced) => {
            let note = changed_note(&request.target.name);
            start_review(ws, request, Some(note), window, cx);
        }
        // A trigger's Job name taken by then: nothing was created, and the new review names
        // another Job.
        Err(WriteError::NameTaken(job)) => {
            let note = name_taken_note(&job);
            start_review(ws, request, Some(note), window, cx);
        }
        Err(error) => ws.refuse(
            refused(Opening::Write(request.action), &error_text(&error)),
            cx,
        ),
    }
}

/// Whether a drain's report is waiting to be viewed.
pub(in crate::ui) fn has_drain_result(cx: &App) -> bool {
    cx.try_global::<RunningWrites>()
        .is_some_and(|w| w.finished.is_some())
}

/// Opens the latest drain's report, its cluster called as `names` do now; viewing it takes it off
/// the strip.
pub(in crate::ui) fn show_drain_report(names: &ClusterNames, window: &mut Window, cx: &mut App) {
    let finished = cx.update_default_global::<RunningWrites, _>(|writes, _| writes.finished.take());
    if let Some(finished) = finished {
        let cluster = cluster_shown(&finished.cluster, names);
        let text = drain_report(&cluster, &finished.node, &finished.report);
        confirm::open(window, cx, text, |_, _| {});
    }
}

/// The strip's line for the drains running: each is named, up to [`STRIP_NAMES`], then counted,
/// with where it is once it has told (`progress`). Across clusters a name says which, by
/// [`strip_cluster_labels`]. `names` is called only then: building the labels costs too much for
/// a strip that does not show them.
fn draining_text<'a>(
    keys: &[&WriteKey],
    progress: impl Fn(&WriteKey) -> Option<&'a DrainProgress>,
    names: impl FnOnce() -> ClusterNames,
) -> Option<String> {
    let across = keys.windows(2).any(|w| w[0].cluster != w[1].cluster);
    let labels = across.then(|| strip_cluster_labels(keys, &names()));
    let name = |key: &&WriteKey| match &labels {
        Some(labels) => format!("{}/{}", labels[key.cluster.as_str()], key.name),
        None => key.name.clone(),
    };
    match keys {
        [] => None,
        [one] => Some(match progress(one) {
            Some(told) => format!("Draining {}: {}…", name(one), progress_text(told)),
            None => format!("Draining {}…", name(one)),
        }),
        many => {
            let name = |key: &&WriteKey| match progress(key) {
                Some(told) => format!("{} ({})", name(key), progress_count(told)),
                None => name(key),
            };
            let names: Vec<String> = many.iter().take(STRIP_NAMES).map(name).collect();
            let more = match many.len().saturating_sub(STRIP_NAMES) {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            Some(format!(
                "Draining {} nodes: {}{more}…",
                many.len(),
                names.join(", ")
            ))
        }
    }
}

/// Where one running drain is, in words.
fn progress_text(told: &DrainProgress) -> String {
    let so_far = format!("{} evicted, {} blocked", told.evicted, told.blocked);
    match (told.terminating, &told.current) {
        (Some(left), _) => format!("waiting for {} to terminate ({so_far})", pods(left)),
        (None, Some(pod)) => format!(
            "evicting {}/{}, {} of {} ({so_far})",
            pod.namespace,
            pod.name,
            told.tried + 1,
            told.to_evict
        ),
        (None, None) => format!("{} to evict ({so_far})", pods(told.to_evict)),
    }
}

/// Where one of several running drains is, in short: the pod it is at, counted as
/// [`progress_text`] counts it.
fn progress_count(told: &DrainProgress) -> String {
    match (told.terminating, &told.current) {
        (Some(left), _) => format!("{left} terminating"),
        (None, Some(pod)) => format!(
            "{}/{}, {}/{}",
            pod.namespace,
            pod.name,
            told.tried + 1,
            told.to_evict
        ),
        (None, None) => format!("{}/{}", told.tried, told.to_evict),
    }
}

/// `label` for `cluster`, marked removed for a context that left kubeconfig: it cannot pass for
/// the label of a cluster still there.
fn marked(cluster: &str, label: String, names: &ClusterNames) -> String {
    match names.is_known(cluster) {
        true => label,
        false => format!("{label} (removed)"),
    }
}

/// What a drain's result calls its cluster now: its exact label, or its whole context marked
/// removed once it left kubeconfig.
fn cluster_shown(cluster: &str, names: &ClusterNames) -> String {
    marked(cluster, names.exact(cluster), names)
}

/// What the strip calls each cluster of `keys`: its exact label, or its whole context on one line
/// for all of them when two labels read the same. A context that left kubeconfig is named whole
/// and marked removed, so it cannot pass for the label of a cluster still there, draining or not.
fn strip_cluster_labels<'a>(
    keys: &[&'a WriteKey],
    names: &ClusterNames,
) -> HashMap<&'a str, String> {
    let clusters: BTreeSet<&str> = keys.iter().map(|key| key.cluster.as_str()).collect();
    let read: BTreeSet<String> = clusters
        .iter()
        .map(|cluster| cluster_name_key(&cluster_shown(cluster, names)))
        .collect();
    let distinct = read.len() == clusters.len();
    clusters
        .into_iter()
        .map(|cluster| {
            let label = match distinct {
                true => names.exact(cluster),
                false => single_line(cluster),
            };
            (cluster, marked(cluster, label, names))
        })
        .collect()
}

/// What the strip says of a drain that ended, its cluster called as `names` do now.
fn finished_text(finished: &FinishedDrain, names: &ClusterNames) -> String {
    let how = match finished.report.stopped {
        Some(_) => "stopped",
        None => "finished",
    };
    let cluster = cluster_shown(&finished.cluster, names);
    format!("Drain of {} on {cluster} {how}", finished.node)
}

/// The workspace's strips for drains: those running, and the latest result with its button.
/// First come the writes that did not end well and the rollouts `window` follows, in a stack
/// whose controls are inside `stack_focus`.
pub(in crate::ui) fn drain_strips(
    names: impl FnOnce() -> ClusterNames,
    window: WindowId,
    stack_focus: &FocusHandle,
    theme: &Theme,
    cx: &App,
) -> Vec<AnyElement> {
    let mut strips: Vec<AnyElement> =
        super::write_follow::follow_strips(window, stack_focus, theme, cx)
            .into_iter()
            .chain(write_confirm::done_strip(theme, cx))
            .collect();
    let Some(writes) = cx.try_global::<RunningWrites>() else {
        return strips;
    };
    // Built once, and only for a strip that names a cluster.
    let mut make = Some(names);
    let mut built: Option<ClusterNames> = None;
    let mut names = || {
        built
            .get_or_insert_with(|| make.take().map(|make| make()).unwrap_or_default())
            .clone()
    };
    let draining: Vec<&WriteKey> = writes
        .running
        .iter()
        .filter(|(_, write)| **write == RunningWrite::Action(ResourceAction::Drain))
        .map(|(key, _)| key)
        .collect();
    if let Some(text) = draining_text(&draining, |key| writes.progress.get(key), &mut names) {
        strips.push(
            notice("drain-status", text.clone(), theme.info)
                .aria_label(text)
                .test_support()
                .into_any_element(),
        );
    }
    if let Some(finished) = &writes.finished {
        let text = finished_text(finished, &names());
        let color = match finished.report.stopped {
            Some(_) => theme.warning,
            None => theme.info,
        };
        let view = Button::new("drain-view-result")
            .label("View Result")
            .xsmall()
            .on_click(registry::on_click(ShowDrainReport));
        strips.push(
            notice_with("drain-result", text.clone(), color, view)
                .aria_label(text)
                .test_support()
                .into_any_element(),
        );
    }
    strips
}

/// What a review opened again says first.
fn changed_note(name: &str) -> String {
    format!("{name} changed since the last review. Nothing was applied: check it again.")
}

/// What a trigger's review opened again after its Job's name was taken says first.
fn name_taken_note(job: &str) -> String {
    format!(
        "A Job named {} exists already, so nothing was created. This review names a new one.",
        single_line(job)
    )
}

/// What a review of another object of the same name says first.
fn replaced_note(name: &str) -> String {
    format!("{name} was deleted and created again. This is a review of the new object.")
}

/// The replica count `typed`, or why it is not one.
pub(in crate::ui) fn parse_replicas(typed: &str) -> Result<u32, String> {
    let typed = typed.trim();
    let wrong = || "Enter a whole number of replicas, 0 or more.".to_owned();
    if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(wrong());
    }
    let too_many = || format!("A workload has at most {MAX_REPLICAS} replicas.");
    match typed.parse::<u32>() {
        Ok(count) if count <= MAX_REPLICAS => Ok(count),
        // All digits: it can only be too large.
        _ => Err(too_many()),
    }
}

/// The count to hold an autoscaler of `kind` at, or why `typed` is not one: the counts its kind
/// takes, as its review checks them.
fn parse_held(kind: &KindId, typed: &str) -> Result<u32, String> {
    let typed = typed.trim();
    if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(match autoscaler_hold::held_counts(kind) {
            Some(counts) => format!(
                "Enter a whole number of replicas, {} to {}.",
                counts.start(),
                counts.end()
            ),
            None => "Enter a whole number of replicas.".to_owned(),
        });
    }
    // All digits: one that does not fit is only too large.
    let count = typed.parse().unwrap_or(u32::MAX);
    autoscaler_hold::count_refused(kind, count).map_or(Ok(count), Err)
}

/// Which object a dialog before the review is about.
fn object_lines(target: &WriteTarget) -> String {
    write_confirm::target_lines(target).join("\n")
}

/// The object's name as the title of a dialog before the review quotes it.
fn pre_review_title_name(target: &WriteTarget) -> String {
    confirm::title_name(&flint_core::display::single_line(&target.name))
}

fn scale_dialog(target: &WriteTarget, current: Option<u32>) -> DialogText {
    let now = current.map_or("not known yet".to_owned(), |n| n.to_string());
    DialogText {
        title: format!("Scale {}", pre_review_title_name(target)),
        text: format!(
            "Replicas now: {now}. The next step shows the change to confirm.\n\n{}",
            object_lines(target)
        ),
        ok: "Continue".into(),
        cancel: "Cancel".into(),
        id: "scale-description",
        default_cancel: false,
    }
}

/// The replica count field under a scale dialog's text.
pub(in crate::ui) fn scale_field(
    input: Entity<InputState>,
    cx: &mut App,
) -> Entity<ValidatedField> {
    ValidatedField::new(input, "scale-input", "scale-error", cx)
}

fn open_scale(
    ws: &mut Workspace,
    core: flint_core::CoreHandle,
    target: WriteTarget,
    guard: ConnectionGuard,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let current = ws
        .kind_scale_paths(&target.cluster, &target.kind, cx)
        .and_then(|paths| ws.detail_view()?.read(cx).replicas(&paths));
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Replicas")
            .default_value(current.map_or(String::new(), |n| n.to_string()))
    });
    let field = scale_field(input, cx);
    let text = scale_dialog(&target, current);
    let this = cx.weak_entity();
    let focused = field.clone();
    let content = field.clone().into();
    let pinned = write_confirm::target_lines(&target).len();
    let held = guard.clone();
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let guard = held.clone();
        let Some(to) = ValidatedField::checked(&field, cx, |typed, _| parse_replicas(typed)) else {
            return false;
        };
        let request = Request {
            core: core.clone(),
            action: ResourceAction::Scale,
            target: target.clone(),
            proposal: WriteProposal::Scale { to },
            guard,
        };
        let _ = this.update(cx, |ws, cx| start_review(ws, request, None, window, cx));
        true
    };
    confirm::open_pinned_guarded(window, cx, text, pinned, Some(content), guard, on_ok);
    ValidatedField::focus(&focused, window, cx);
}

/// How an autoscaler's state reads in a dialog: "Now: held at 3 replicas."
pub(in crate::ui) fn hold_state_text(state: HoldState) -> String {
    match state {
        HoldState::Scaling => "scaling by its triggers".to_owned(),
        HoldState::Paused => "paused at its current replicas".to_owned(),
        HoldState::Held(n) => format!("held at {n} replicas"),
        HoldState::Unreadable => {
            "marked by a pause annotation that does not say for certain whether KEDA pauses it"
                .to_owned()
        }
        HoldState::Range { now, saved: None } => range_now(now),
        HoldState::Range {
            now,
            saved: Some(saved),
        } if saved.restores(now) => format!(
            "held at {} replicas; Resume restores {}",
            saved.held,
            range_text(saved.range)
        ),
        // The hold is no longer in force: the range now comes first.
        HoldState::Range {
            now,
            saved: Some(saved),
        } => format!(
            "{}; its hold at {} was overridden. Resume only removes the saved hold",
            range_now(now),
            saved.held
        ),
        HoldState::UnreadableRange => format!(
            "marked by a saved hold or a replica range that can't be read for certain \
             ({HPA_HELD})"
        ),
        HoldState::ScaledByKeda => "run by a KEDA ScaledObject".to_owned(),
    }
}

/// What an HPA's range is, without saying that it scales in it: Kubernetes keeps it off while its
/// target has no replicas.
fn range_now(range: ReplicaRange) -> String {
    match range.fixed() {
        Some(count) => format!("fixed at {count} replicas"),
        None => format!("its range is {}", range_text(range)),
    }
}

/// [`hold_state_text`] of an autoscaler now, beside what KEDA itself reports: one it calls paused
/// is not said to scale.
pub(in crate::ui) fn hold_now_text(state: HoldState, workload: &ScaledWorkload) -> String {
    match state {
        HoldState::Scaling if workload.reports_paused => {
            "KEDA reports it paused, but it has no paused or paused-replicas annotation".to_owned()
        }
        HoldState::Unreadable if workload.reports_paused => {
            format!("{}; KEDA reports it paused", hold_state_text(state))
        }
        _ => hold_state_text(state),
    }
}

/// An HPA's range in a dialog: "2 to 10 replicas", "3 to 3 replicas".
pub(in crate::ui) fn range_text(range: ReplicaRange) -> String {
    format!("{} to {} replicas", range.min, range.max)
}

/// What a Hold does, for its count dialog, from the state it starts from.
fn hold_does(state: Option<HoldState>, workload: &ScaledWorkload) -> String {
    let does = match state {
        Some(HoldState::Range {
            now,
            saved: Some(saved),
        }) if !saved.restores(now) => {
            "Holding again sets its minimum and maximum replicas to this count, and Resume then \
             restores the range saved by the first hold."
        }
        Some(HoldState::Range { saved: Some(_), .. }) => {
            "Sets its minimum and maximum replicas to this count; Resume still restores the \
             range saved by the first hold."
        }
        Some(HoldState::Range { saved: None, .. }) => {
            "Sets its minimum and maximum replicas to this count and saves the range it has \
             now, which Resume restores."
        }
        Some(
            HoldState::Scaling | HoldState::Paused | HoldState::Held(_) | HoldState::Unreadable,
        ) => {
            let name =
                write_confirm::workload_name(workload).unwrap_or_else(|| "its workload".to_owned());
            return format!(
                "KEDA scales {name} to this many replicas and stops scaling it until Resume."
            );
        }
        // Refused before the dialog opens; said plainly if it opens anyway.
        Some(HoldState::UnreadableRange | HoldState::ScaledByKeda) | None => {
            "The next step reviews whether it can be held."
        }
    };
    does.to_owned()
}

/// The count a Hold's field starts from: the replicas now, or else the count it holds now. Only
/// an HPA reports its replicas, and it can't hold at 0.
fn hold_starts_at(state: Option<HoldState>, workload: &ScaledWorkload) -> Option<u32> {
    let held = match state {
        Some(HoldState::Held(n)) => Some(n),
        Some(HoldState::Range { now, .. }) => now.fixed(),
        _ => None,
    };
    workload.replicas.filter(|n| *n > 0).or(held)
}

fn hold_dialog(
    target: &WriteTarget,
    state: Option<HoldState>,
    workload: &ScaledWorkload,
) -> DialogText {
    let now = state.map_or("not known yet".to_owned(), |state| {
        hold_now_text(state, workload)
    });
    let does = hold_does(state, workload);
    // Not fetched yet, nothing is known of it either: the review reads both.
    let scales = match state {
        Some(_) => write_confirm::workload_line(workload),
        None => "Replicas now: not known yet.".to_owned(),
    };
    DialogText {
        title: format!("Hold {}", pre_review_title_name(target)),
        text: format!(
            "{scales} Now: {now}. {does} The next step shows the change to confirm.\n\n{}",
            object_lines(target)
        ),
        ok: "Continue".into(),
        cancel: "Cancel".into(),
        id: "hold-description",
        default_cancel: false,
    }
}

/// Asks for the count to hold an autoscaler's workload at, starting from the replicas it has now
/// or the count it is held at, where one is known.
fn open_hold(
    ws: &mut Workspace,
    core: flint_core::CoreHandle,
    target: WriteTarget,
    guard: ConnectionGuard,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let detail = ws.detail_view().map(|detail| detail.read(cx));
    let state = detail.and_then(|detail| detail.hold_state().ok().flatten());
    let workload = detail.map_or_else(ScaledWorkload::default, |d| d.scaled_workload());
    let start = hold_starts_at(state, &workload);
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Replicas")
            .default_value(start.map_or(String::new(), |n| n.to_string()))
    });
    let field = ValidatedField::new(input, "hold-input", "hold-error", cx);
    let text = hold_dialog(&target, state, &workload);
    let this = cx.weak_entity();
    let focused = field.clone();
    let content = field.clone().into();
    let pinned = write_confirm::target_lines(&target).len();
    let held = guard.clone();
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let guard = held.clone();
        let Some(replicas) =
            ValidatedField::checked(&field, cx, |typed, _| parse_held(&target.kind, typed))
        else {
            return false;
        };
        let request = Request {
            core: core.clone(),
            action: ResourceAction::HoldReplicas,
            target: target.clone(),
            proposal: WriteProposal::Autoscaler(HoldChange::Hold { replicas }),
            guard,
        };
        let _ = this.update(cx, |ws, cx| start_review(ws, request, None, window, cx));
        true
    };
    confirm::open_pinned_guarded(window, cx, text, pinned, Some(content), guard, on_ok);
    ValidatedField::focus(&focused, window, cx);
}

fn drain_dialog(target: &WriteTarget) -> DialogText {
    DialogText {
        title: format!("Drain {}", pre_review_title_name(target)),
        text: format!(
            "Cordons the node and evicts its pods. {}\nOther pods the options below do not \
             cover stay on the node and are reported. The next step shows the change to \
             confirm.\n\n{}",
            write_confirm::COMPLETED_PODS,
            object_lines(target)
        ),
        ok: "Continue".into(),
        cancel: "Cancel".into(),
        id: "drain-description",
        default_cancel: false,
    }
}

/// The two options of the drain dialog, both off until chosen. Each checkbox performs a
/// registered action from this view's focus.
pub(in crate::ui) struct DrainChoices {
    focus: FocusHandle,
    delete_emptydir_data: bool,
    force: bool,
}

impl DrainChoices {
    fn new(cx: &mut Context<Self>) -> Self {
        DrainChoices {
            focus: cx.focus_handle(),
            delete_emptydir_data: false,
            force: false,
        }
    }

    /// Every action of the dialog and its handler, for [`Bind`].
    pub(in crate::ui) fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ToggleDrainOption>(|this, action, _, cx| {
            match action.option {
                DrainOption::DeleteEmptydirData => {
                    this.delete_emptydir_data = !this.delete_emptydir_data
                }
                DrainOption::Force => this.force = !this.force,
            }
            cx.notify();
        })
    }
}

impl Render for DrainChoices {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let says = |id: &'static str, text: &'static str| {
            div()
                .id(id)
                .aria_label(text)
                .pl_6()
                .text_xs()
                .text_color(muted)
                .child(text)
                .test_support()
        };
        let option = |id: &'static str, label: &'static str, checked, option| {
            Checkbox::new(id)
                .label(label)
                .checked(checked)
                .on_click(registry::on_click_in(
                    self.focus.clone(),
                    ToggleDrainOption { option },
                ))
        };
        let element = v_flex()
            .id("drain-options")
            .track_focus(&self.focus)
            .mt_2()
            .gap_1()
            .child(option(
                "drain-emptydir",
                "Delete emptyDir data",
                self.delete_emptydir_data,
                DrainOption::DeleteEmptydirData,
            ))
            .child(says(
                "drain-emptydir-note",
                "Also evicts pods with emptyDir volumes. That data is lost.",
            ))
            .child(option(
                "drain-force",
                "Force pods without a controller",
                self.force,
                DrainOption::Force,
            ))
            .child(says(
                "drain-force-note",
                "Also evicts pods no controller manages. Nothing recreates them.",
            ));
        Self::bind_actions(OnView::new(element, cx)).into_element()
    }
}

fn open_drain(
    core: flint_core::CoreHandle,
    target: WriteTarget,
    guard: ConnectionGuard,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let choices = cx.new(DrainChoices::new);
    let text = drain_dialog(&target);
    let this = cx.weak_entity();
    let content = choices.clone().into();
    let pinned = write_confirm::target_lines(&target).len();
    let held = guard.clone();
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let guard = held.clone();
        let chosen = choices.read(cx);
        let request = Request {
            core: core.clone(),
            action: ResourceAction::Drain,
            target: target.clone(),
            proposal: WriteProposal::Drain {
                delete_emptydir_data: chosen.delete_emptydir_data,
                force: chosen.force,
            },
            guard,
        };
        let _ = this.update(cx, |ws, cx| start_review(ws, request, None, window, cx));
        true
    };
    confirm::open_pinned_guarded(window, cx, text, pinned, Some(content), guard, on_ok);
}

/// Pods as a report names them: the first few, and how many more.
fn pod_names<'a>(pods: impl ExactSizeIterator<Item = &'a PodName>) -> String {
    let total = pods.len();
    let names: Vec<String> = pods
        .take(REPORT_NAMES)
        .map(|p| format!("{}/{}", p.namespace, p.name))
        .collect();
    match total.saturating_sub(REPORT_NAMES) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names.join(", ")),
    }
}

/// `count` pods, in words.
fn pods(count: usize) -> String {
    match count {
        1 => "1 pod".to_owned(),
        n => format!("{n} pods"),
    }
}

/// Why a drain left a pod, in words.
fn blocked_reason(reason: &BlockedReason) -> String {
    match reason {
        BlockedReason::DisruptionBudget(Some(budget)) => format!(
            "the PodDisruptionBudget {} does not allow evicting them now",
            single_line(budget)
        ),
        BlockedReason::DisruptionBudget(None) => {
            "a PodDisruptionBudget does not allow evicting them now".to_owned()
        }
        BlockedReason::Unmanaged => "no controller would recreate them".to_owned(),
        BlockedReason::LocalStorage => "their emptyDir data would be lost".to_owned(),
        BlockedReason::Changed => "they were replaced since they were listed".to_owned(),
        BlockedReason::Throttled => "the API server is limiting requests".to_owned(),
        BlockedReason::ManagedSinceReview => {
            "their GitOps manager is not the one reviewed".to_owned()
        }
        BlockedReason::Failed(why) => {
            format!(
                "the eviction failed: {}",
                first_line(why, REPORT_REASON_LEN)
            )
        }
        _ => "Flint cannot say why".to_owned(),
    }
}

/// The kinds of reason a report bounds apart, so many of one kind cannot hide another.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasonKind {
    /// A budget the server named: one line per budget, up to [`REPORT_BUDGETS`].
    NamedBudget,
    /// The server's reason for a failure: one line per reason, up to [`REPORT_FAILURES`].
    Failure,
    /// A reason in Flint's own words, of which there are few: always shown.
    Fixed,
}

fn reason_kind(reason: &BlockedReason) -> ReasonKind {
    match reason {
        BlockedReason::DisruptionBudget(Some(_)) => ReasonKind::NamedBudget,
        BlockedReason::Failed(_) => ReasonKind::Failure,
        _ => ReasonKind::Fixed,
    }
}

/// The blocked pods, a line per reason, in the order first met. Named budgets and failures are
/// each bounded, and the pods of the rest of each are counted on a line of their own.
fn blocked_lines(blocked: &[(PodName, BlockedReason)]) -> Vec<String> {
    let mut groups: Vec<(ReasonKind, String, Vec<&PodName>)> = Vec::new();
    for (pod, reason) in blocked {
        let (kind, reason) = (reason_kind(reason), blocked_reason(reason));
        match groups.iter_mut().find(|(_, r, _)| *r == reason) {
            Some((_, _, pods)) => pods.push(pod),
            None => groups.push((kind, reason, vec![pod])),
        }
    }
    let mut lines = Vec::new();
    // Per bounded kind: the lines shown, and the pods counted instead.
    let mut budgets = (0, 0);
    let mut failures = (0, 0);
    for (kind, reason, group) in &groups {
        let bound = match kind {
            ReasonKind::NamedBudget => Some((&mut budgets, REPORT_BUDGETS)),
            ReasonKind::Failure => Some((&mut failures, REPORT_FAILURES)),
            ReasonKind::Fixed => None,
        };
        if let Some(((shown, hidden), limit)) = bound {
            if *shown >= limit {
                *hidden += group.len();
                continue;
            }
            *shown += 1;
        }
        lines.push(format!(
            "Blocked, {} ({reason}): {}",
            pods(group.len()),
            pod_names(group.iter().copied())
        ));
    }
    if budgets.1 > 0 {
        lines.push(format!(
            "Blocked by other PodDisruptionBudgets: {}.",
            pods(budgets.1)
        ));
    }
    if failures.1 > 0 {
        lines.push(format!(
            "Blocked by other eviction failures: {}.",
            pods(failures.1)
        ));
    }
    lines
}

/// What a drain of `node` on `cluster` did, also when it stopped early: a notice with only OK.
fn drain_report(cluster: &str, node: &str, report: &DrainReport) -> DialogText {
    let left = !report.blocked.is_empty()
        || !report.remaining.is_empty()
        || !report.terminating.is_empty();
    let title = if report.stopped.is_some() {
        format!("Drain of {node} on {cluster} stopped")
    } else if left {
        format!("Drain of {node} on {cluster} left pods")
    } else {
        format!("Drained {node} on {cluster}")
    };
    let mut lines = Vec::new();
    if let Some(why) = &report.stopped {
        lines.push(format!("Stopped early: {why}."));
    }
    lines.push(if report.cordoned {
        "Cordoned: yes.".to_owned()
    } else {
        "Cordoned: no.".to_owned()
    });
    let line = |lines: &mut Vec<String>, what: &str, list: &[PodName]| {
        if !list.is_empty() {
            lines.push(format!(
                "{what} {}: {}",
                pods(list.len()),
                pod_names(list.iter())
            ));
        }
    };
    if report.evicted.is_empty() {
        lines.push("Evicted 0 pods.".to_owned());
    } else {
        line(&mut lines, "Evicted", &report.evicted);
    }
    lines.extend(blocked_lines(&report.blocked));
    line(
        &mut lines,
        "Skipped (DaemonSet or mirror),",
        &report.skipped,
    );
    line(&mut lines, "Not tried,", &report.remaining);
    line(&mut lines, "May still be terminating,", &report.terminating);
    DialogText {
        title,
        text: lines.join("\n"),
        ok: "OK".into(),
        cancel: String::new(),
        id: "drain-report-description",
        default_cancel: false,
    }
}

/// Whether the row of `subject` shows Logs and Shell, beside its resource actions.
pub(in crate::ui) fn has_sessions(subject: Subject) -> bool {
    subject != Subject::Other
}

#[cfg(test)]
mod tests {
    use flint_core::KindId;
    use flint_core::display::ClusterNames;
    use flint_core::write::{BlockedReason, DrainProgress, DrainReport, PodName, WriteError};

    use super::{
        REPORT_NAMES, ResourceAction as A, WriteKey, changed_note, drain_report, draining_text,
        offered_for, parse_replicas,
    };

    fn pod(name: &str) -> PodName {
        PodName {
            namespace: "demo".into(),
            name: name.into(),
        }
    }

    // covers UP-53: each kind offers its actions, and Delete only where discovery lists the verb.
    #[test]
    fn each_kind_offers_its_actions() {
        let apps = |plural| KindId::new("apps", plural);
        for (kind, deletable, cordoned, wanted) in [
            (
                apps("deployments"),
                true,
                None,
                &[A::Scale, A::RolloutRestart, A::UndoRollout, A::Delete][..],
            ),
            (
                apps("statefulsets"),
                false,
                None,
                &[A::Scale, A::RolloutRestart],
            ),
            (
                apps("daemonsets"),
                true,
                None,
                &[A::RolloutRestart, A::Delete],
            ),
            (apps("replicasets"), true, None, &[A::Scale, A::Delete]),
            (
                KindId::new("", "replicationcontrollers"),
                false,
                None,
                &[A::Scale],
            ),
            (
                KindId::new("", "nodes"),
                true,
                Some(false),
                &[A::Cordon, A::Drain, A::Delete],
            ),
            (
                KindId::new("", "nodes"),
                false,
                Some(true),
                &[A::Uncordon, A::Drain],
            ),
            (
                KindId::new("", "nodes"),
                false,
                None,
                &[A::Cordon, A::Drain],
            ),
            (KindId::pods(), true, None, &[A::Delete]),
            (KindId::pods(), false, None, &[]),
            (
                KindId::new("example.com", "widgets"),
                true,
                None,
                &[A::Delete],
            ),
        ] {
            let scalable = flint_core::action_kinds::scales_built_in(&kind);
            assert_eq!(
                offered_for(&kind, scalable, deletable, cordoned, None, None),
                wanted,
                "{kind}"
            );
        }
        // A custom resource has Scale where its cluster read the paths of its definition.
        assert_eq!(
            offered_for(
                &KindId::new("example.com", "widgets"),
                true,
                true,
                None,
                None,
                None
            ),
            [A::Scale, A::Delete]
        );
    }

    // covers UP-161: a trigger whose Job name was taken by then opens a new review that says so,
    // not that the CronJob changed.
    #[test]
    fn a_taken_job_name_is_its_own_note() {
        let note = super::name_taken_note("nightly-manual-x7k2b");
        assert_eq!(
            note,
            "A Job named nightly-manual-x7k2b exists already, so nothing was created. This review \
             names a new one."
        );
        assert!(!note.contains("changed since"), "{note}");
    }

    // covers UP-160, UP-161: a CronJob offers Trigger Now, then Suspend, or Resume Schedule once
    // suspended, before Delete, and none of them until it has loaded; it has row actions even
    // where it cannot be deleted.
    #[test]
    fn a_cron_job_offers_suspend_or_resume() {
        let cron_jobs = KindId::new("batch", "cronjobs");
        assert_eq!(
            offered_for(&cron_jobs, false, true, None, None, Some(false)),
            [A::TriggerCronJob, A::SuspendCronJob, A::Delete]
        );
        assert_eq!(
            offered_for(&cron_jobs, false, false, None, None, Some(true)),
            [A::TriggerCronJob, A::ResumeCronJob]
        );
        assert_eq!(
            offered_for(&cron_jobs, false, true, None, None, None),
            [A::Delete]
        );
        assert!(super::kind_has_actions(&cron_jobs, false, false));
        let jobs = KindId::new("batch", "jobs");
        assert_eq!(
            offered_for(&jobs, false, true, None, None, Some(false)),
            [A::Delete]
        );
        assert_eq!(
            [A::SuspendCronJob, A::ResumeCronJob, A::TriggerCronJob].map(A::label),
            ["Suspend…", "Resume Schedule…", "Trigger Now…"]
        );
        for action in [A::SuspendCronJob, A::ResumeCronJob, A::TriggerCronJob] {
            assert_eq!(A::of(&*action.boxed()), Some(action));
        }
    }

    // covers UP-140: a node Karpenter manages, on a cluster serving it, offers Protect from
    // Disruption, or Allow Disruption once protected, after Drain; any other node neither.
    #[test]
    fn a_karpenter_node_offers_protect_or_allow_disruption() {
        let nodes = KindId::new("", "nodes");
        assert_eq!(
            offered_for(&nodes, false, true, Some(false), Some(false), None),
            [A::Cordon, A::Drain, A::Protect, A::Delete]
        );
        assert_eq!(
            offered_for(&nodes, false, false, Some(true), Some(true), None),
            [A::Uncordon, A::Drain, A::Unprotect]
        );
        assert_eq!(
            offered_for(&nodes, false, false, Some(false), None, None),
            [A::Cordon, A::Drain]
        );
        let pods = KindId::pods();
        assert_eq!(
            offered_for(&pods, false, true, None, Some(false), None),
            [A::Delete]
        );
        assert_eq!(
            [A::Protect, A::Unprotect].map(A::label),
            ["Protect from Disruption…", "Allow Disruption…"]
        );
        for action in [A::Protect, A::Unprotect] {
            assert_eq!(A::of(&*action.boxed()), Some(action));
        }
    }

    // covers UP-134: a KEDA ScaledObject offers Pause, Hold Replicas and Resume, and has row
    // actions even where it cannot be deleted; a ScaledJob and an HPA offer none of them.
    #[test]
    fn a_scaled_object_offers_pause_hold_and_resume() {
        let scaled = KindId::new("keda.sh", "scaledobjects");
        assert_eq!(
            offered_for(&scaled, false, true, None, None, None),
            [A::Pause, A::HoldReplicas, A::Resume, A::Delete]
        );
        assert!(super::kind_has_actions(&scaled, false, false));
        assert_eq!(
            [A::Pause, A::HoldReplicas, A::Resume].map(A::label),
            ["Pause…", "Hold Replicas…", "Resume…"]
        );
        let jobs = KindId::new("keda.sh", "scaledjobs");
        assert_eq!(
            offered_for(&jobs, false, true, None, None, None),
            [A::Delete]
        );
        for action in [A::Pause, A::HoldReplicas, A::Resume] {
            assert_eq!(A::of(&*action.boxed()), Some(action));
        }
    }

    // covers UP-135: an HPA offers Hold Replicas and Resume, and no Pause; its state reads with
    // its range, and a resume over a range changed during the hold says both.
    #[test]
    fn an_hpa_offers_hold_and_resume() {
        use flint_core::autoscaler_hold::{HoldState, ReplicaRange, SavedHold};

        use super::hold_state_text;
        let hpas = KindId::new("autoscaling", "horizontalpodautoscalers");
        assert_eq!(
            offered_for(&hpas, false, true, None, None, None),
            [A::HoldReplicas, A::Resume, A::Delete]
        );
        assert!(super::kind_has_actions(&hpas, false, false));
        let range = |min, max| ReplicaRange { min, max };
        let saved = Some(SavedHold {
            range: range(2, 10),
            held: 3,
        });
        assert_eq!(
            hold_state_text(HoldState::Range {
                now: range(2, 10),
                saved: None
            }),
            "its range is 2 to 10 replicas"
        );
        assert_eq!(
            hold_state_text(HoldState::Range {
                now: range(3, 3),
                saved
            }),
            "held at 3 replicas; Resume restores 2 to 10 replicas"
        );
        let changed = HoldState::Range {
            now: range(1, 4),
            saved,
        };
        assert_eq!(
            hold_state_text(changed),
            "its range is 1 to 4 replicas; its hold at 3 was overridden. Resume only removes the \
             saved hold"
        );
        // A range with one count does not scale, and is not the hold's.
        assert_eq!(
            hold_state_text(HoldState::Range {
                now: range(5, 5),
                saved
            }),
            "fixed at 5 replicas; its hold at 3 was overridden. Resume only removes the saved hold"
        );
        assert_eq!(
            hold_state_text(HoldState::Range {
                now: range(5, 5),
                saved: None
            }),
            "fixed at 5 replicas"
        );
        assert_eq!(
            hold_state_text(HoldState::ScaledByKeda),
            "run by a KEDA ScaledObject"
        );
        // A Hold over a range changed during the hold says that Resume then restores the first
        // saved range.
        let does = super::hold_does(Some(changed), &Default::default());
        assert!(
            does.contains("restores the range saved by the first hold"),
            "{does}"
        );
        assert!(
            super::hold_does(Some(HoldState::Scaling), &Default::default())
                .starts_with("KEDA scales")
        );
    }

    // covers UP-53: the replica count is a non-negative whole number the API can hold.
    #[test]
    fn a_replica_count_is_validated() {
        assert_eq!(parse_replicas("0"), Ok(0));
        assert_eq!(parse_replicas(" 12 "), Ok(12));
        assert_eq!(parse_replicas("2147483647"), Ok(2_147_483_647));
        for wrong in ["", " ", "-1", "+1", "1.5", "two", "1e3", "٣"] {
            assert_eq!(
                parse_replicas(wrong),
                Err("Enter a whole number of replicas, 0 or more.".to_owned()),
                "{wrong:?}"
            );
        }
        for large in ["2147483648", "99999999999999999999"] {
            assert!(
                parse_replicas(large).unwrap_err().contains("at most"),
                "{large}"
            );
        }
    }

    // covers UP-134 and UP-135 (#1468): the hold's field takes the counts the review takes: 0 for
    // a ScaledObject and not for an HPA, and says which.
    #[test]
    fn a_held_count_is_checked_against_its_kind() {
        use super::parse_held;
        let hpas = KindId::new("autoscaling", "horizontalpodautoscalers");
        let scaled = KindId::new("keda.sh", "scaledobjects");
        assert_eq!(parse_held(&scaled, "0"), Ok(0));
        assert_eq!(parse_held(&scaled, "2147483647"), Ok(2_147_483_647));
        assert!(parse_held(&scaled, "2147483648").is_err());
        assert_eq!(parse_held(&hpas, " 1 "), Ok(1));
        assert_eq!(parse_held(&hpas, "100000"), Ok(100_000));
        for outside in ["0", "100001", "99999999999999999999"] {
            let why = parse_held(&hpas, outside).unwrap_err();
            assert!(why.contains("from 1 to 100000 replicas"), "{why}");
        }
        assert_eq!(
            parse_held(&hpas, "two"),
            Err("Enter a whole number of replicas, 1 to 100000.".to_owned())
        );
    }

    // The first drain and scale dialogs pin the same target lines above their controls, at the
    // minimum window and with very long names.
    #[gpui_kit::test]
    async fn the_dialogs_before_a_review_pin_the_target(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, VisualTestContext, px, size};

        use super::{ConnectionGuard, WriteTarget, confirm, open_drain, open_scale};
        use crate::ui::support_tests::open_workspace;
        use crate::ui::workspace::MIN_WINDOW_SIZE;

        let (width, height) = MIN_WINDOW_SIZE;
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(width), px(height)));
        let target = WriteTarget {
            cluster: "c".repeat(5_000).as_str().into(),
            server: Some(format!("https://{}.example.invalid:6443", "s".repeat(600))),
            kind: KindId::new("apps", "deployments"),
            namespace: Some("n".repeat(600)),
            name: "o".repeat(600),
            uid: None,
            resource_version: None,
        };
        for (control, drain) in [("scale-input", false), ("drain-force", true)] {
            let on = target.clone();
            cx.update_window(t.window, |_, window, cx| {
                t.workspace.update(cx, |ws, cx| {
                    let core = ws.core(cx).clone();
                    let guard = ConnectionGuard::always();
                    if drain {
                        open_drain(core, on, guard, window, cx)
                    } else {
                        open_scale(ws, core, on, guard, window, cx)
                    }
                })
            })
            .unwrap();
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
                    .unwrap();
            }
            cx.update_window(t.window, |_, window, cx| {
                let lines = confirm::assert_pinned_lines_fit(window, 4, px(height));
                assert!(lines[0].starts_with("Context: c"), "{}", lines[0]);
                let controls = window.find(control).bounds();
                let ok = window.find("ok").bounds();
                assert!(
                    controls.bottom() <= ok.origin.y,
                    "{controls:?} above {ok:?}"
                );
                confirm::assert_full_text_reachable(window, cx);
                confirm::assert_pinned_lines_fit(window, 4, px(height));
                window.close_dialog(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
    }

    // covers #1427: a hold's dialog names a scaler's workload and that KEDA reports no count, and
    // its field starts from the replicas now, or else from the count held.
    #[test]
    fn a_hold_names_its_workload_and_starts_from_what_is_known() {
        use flint_core::autoscaler_hold::{HoldState, ScaleTarget, ScaledWorkload};
        let workload = |replicas| ScaledWorkload {
            target: Some(ScaleTarget {
                kind: "Deployment".to_owned(),
                name: "checkout".to_owned(),
            }),
            replicas,
            ..ScaledWorkload::default()
        };
        let web = flint_core::write::WriteTarget {
            cluster: "prod".into(),
            server: None,
            kind: flint_core::KindId::new("keda.sh", "scaledobjects"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
            uid: None,
            resource_version: None,
        };
        let text = super::hold_dialog(&web, Some(HoldState::Scaling), &workload(None)).text;
        for says in [
            "Scales Deployment checkout. Replicas now: not reported by the autoscaler.",
            "KEDA scales Deployment checkout to this many replicas",
        ] {
            assert!(text.contains(says), "{text}");
        }
        // KEDA reports it paused: the dialog does not say it scales.
        let reported = ScaledWorkload {
            reports_paused: true,
            ..workload(None)
        };
        let text = super::hold_dialog(&web, Some(HoldState::Scaling), &reported).text;
        assert!(text.contains("Now: KEDA reports it paused, but"), "{text}");
        assert!(!text.contains("scaling by its triggers"), "{text}");
        // Not fetched yet: nothing is said to be missing from it.
        let text = super::hold_dialog(&web, None, &ScaledWorkload::default()).text;
        assert!(text.starts_with("Replicas now: not known yet."), "{text}");

        let starts = |state, replicas| super::hold_starts_at(state, &workload(replicas));
        let held = Some(HoldState::Held(3));
        assert_eq!(starts(held, None), Some(3));
        assert_eq!(starts(held, Some(4)), Some(4));
        assert_eq!(starts(Some(HoldState::Scaling), Some(4)), Some(4));
        assert_eq!(starts(Some(HoldState::Scaling), None), None);
        assert_eq!(starts(None, None), None);
    }

    // covers UP-53: a report says everything a drain did and left, and names a budget as the
    // reason a pod stayed.
    #[test]
    fn a_drain_report_says_what_it_did() {
        let mut report = DrainReport::default();
        report.cordoned = true;
        report.evicted = vec![pod("a"), pod("b")];
        report.blocked = vec![
            (pod("c"), BlockedReason::DisruptionBudget(None)),
            (pod("d"), BlockedReason::Unmanaged),
            (pod("e"), BlockedReason::LocalStorage),
            (pod("f"), BlockedReason::DisruptionBudget(None)),
            (
                pod("g"),
                BlockedReason::DisruptionBudget(Some("web-pdb".into())),
            ),
        ];
        report.skipped = vec![pod("ds")];
        report.terminating = vec![pod("a")];
        let shown = drain_report("alpha", "node-1", &report);
        assert_eq!(shown.title, "Drain of node-1 on alpha left pods");
        assert_eq!(shown.cancel, "", "a notice, with only OK");
        for line in [
            "Cordoned: yes.",
            "Evicted 2 pods: demo/a, demo/b",
            "Blocked, 2 pods (a PodDisruptionBudget does not allow evicting them now): demo/c, \
             demo/f",
            "Blocked, 1 pod (no controller would recreate them): demo/d",
            "Blocked, 1 pod (their emptyDir data would be lost): demo/e",
            "Blocked, 1 pod (the PodDisruptionBudget web-pdb does not allow evicting them now): \
             demo/g",
            "Skipped (DaemonSet or mirror), 1 pod: demo/ds",
            "May still be terminating, 1 pod: demo/a",
        ] {
            assert!(
                shown.text.lines().any(|l| l == line),
                "{line} in {}",
                shown.text
            );
        }
    }

    // covers UP-53: the options dialog says, before any choice, that ended pods are removed.
    #[test]
    fn the_drain_dialog_says_completed_pods_are_removed() {
        let target = flint_core::write::WriteTarget {
            cluster: "alpha".into(),
            server: None,
            kind: KindId::new("", "nodes"),
            namespace: None,
            name: "node-1".into(),
            uid: None,
            resource_version: None,
        };
        let text = super::drain_dialog(&target).text;
        assert!(
            text.contains("Completed and failed pods are removed whatever these options say."),
            "{text}"
        );
    }

    // covers UP-53: a drain that stopped says why first, and what it did not get to.
    #[test]
    fn a_stopped_drain_says_why_and_what_is_left() {
        let mut report = DrainReport::default();
        report.cordoned = true;
        report.evicted = vec![pod("a")];
        report.remaining = vec![pod("b"), pod("c")];
        report.stopped = Some(WriteError::Failed("the API server went away".into()));
        let shown = drain_report("alpha", "node-1", &report);
        assert_eq!(shown.title, "Drain of node-1 on alpha stopped");
        assert!(
            shown
                .text
                .starts_with("Stopped early: the API server went away."),
            "{}",
            shown.text
        );
        assert!(
            shown.text.contains("Evicted 1 pod: demo/a"),
            "{}",
            shown.text
        );
        assert!(
            shown.text.contains("Not tried, 2 pods: demo/b, demo/c"),
            "{}",
            shown.text
        );
    }

    // covers UP-53: a clean drain says so, and a long list stays short.
    #[test]
    fn a_clean_drain_and_a_long_list() {
        let mut report = DrainReport::default();
        report.cordoned = true;
        report.evicted = (0..REPORT_NAMES + 3)
            .map(|i| pod(&format!("p{i}")))
            .collect();
        let shown = drain_report("alpha", "node-1", &report);
        assert_eq!(shown.title, "Drained node-1 on alpha");
        assert!(shown.text.contains("and 3 more"), "{}", shown.text);
        assert!(!shown.text.contains("p7"), "{}", shown.text);
    }

    fn untold(_: &WriteKey) -> Option<&'static DrainProgress> {
        None
    }

    // covers UP-53: many named budgets or failures cannot hide another reason: each kind is
    // bounded on its own, and its other pods are counted.
    #[test]
    fn a_report_bounds_budgets_and_failures_apart() {
        let mut blocked: Vec<(PodName, BlockedReason)> = (0..super::REPORT_BUDGETS + 2)
            .map(|i| {
                let budget = BlockedReason::DisruptionBudget(Some(format!("pdb-{i}")));
                (pod(&format!("b{i}")), budget)
            })
            .collect();
        blocked.extend((0..super::REPORT_FAILURES + 1).map(|i| {
            let failed = BlockedReason::Failed(format!("reason {i}"));
            (pod(&format!("f{i}")), failed)
        }));
        blocked.push((pod("limited"), BlockedReason::Throttled));
        blocked.push((pod("bare"), BlockedReason::Unmanaged));
        let lines = super::blocked_lines(&blocked);
        for line in [
            "Blocked, 1 pod (the API server is limiting requests): demo/limited",
            "Blocked, 1 pod (no controller would recreate them): demo/bare",
            "Blocked by other PodDisruptionBudgets: 2 pods.",
            "Blocked by other eviction failures: 1 pod.",
        ] {
            assert!(lines.iter().any(|l| l == line), "{line} in {lines:#?}");
        }
        let budget_lines = lines.iter().filter(|l| l.contains("pdb-")).count();
        assert_eq!(budget_lines, super::REPORT_BUDGETS, "{lines:#?}");
        let failure_lines = lines.iter().filter(|l| l.contains("reason ")).count();
        assert_eq!(failure_lines, super::REPORT_FAILURES, "{lines:#?}");
    }

    // covers UP-53: a drain's result names its cluster as the names are when it is shown, and a
    // cluster that left kubeconfig whole and marked removed.
    #[test]
    fn a_drain_result_names_its_cluster_when_shown() {
        let eks = "arn:aws:eks:eu-west-1:123456789012:cluster/prod";
        let finished = super::FinishedDrain {
            cluster: "prod".into(),
            node: "node-1".into(),
            report: DrainReport::default(),
        };
        let kept = ClusterNames::new(["prod"], &Default::default());
        assert_eq!(
            super::finished_text(&finished, &kept),
            "Drain of node-1 on prod finished"
        );
        // The context is gone, and another cluster's label reads "prod".
        let gone = ClusterNames::new([eks], &Default::default());
        assert_eq!(gone.exact(eks), "prod");
        assert_eq!(
            super::finished_text(&finished, &gone),
            "Drain of node-1 on prod (removed) finished"
        );
        assert_eq!(
            drain_report(
                &super::cluster_shown("prod", &gone),
                "node-1",
                &finished.report
            )
            .title,
            "Drained node-1 on prod (removed)"
        );
    }

    // covers UP-53: a running drain's strip says where it is, pod by pod, once it has told.
    #[test]
    fn the_strip_shows_a_drains_progress() {
        let nodes = KindId::new("", "nodes");
        let (a, b) = (
            WriteKey::new("x", &nodes, None, "a"),
            WriteKey::new("x", &nodes, None, "b"),
        );
        let mut listed = DrainProgress::default();
        listed.to_evict = 3;
        listed.blocked = 1;
        let mut evicting = listed.clone();
        evicting.tried = 1;
        evicting.evicted = 1;
        evicting.current = Some(pod("web"));
        let mut waiting = evicting.clone();
        waiting.tried = 3;
        waiting.evicted = 2;
        waiting.current = None;
        waiting.terminating = Some(2);
        let unused = || -> ClusterNames { panic!("one cluster") };
        for (told, says) in [
            (
                &listed,
                "Draining a: 3 pods to evict (0 evicted, 1 blocked)…",
            ),
            (
                &evicting,
                "Draining a: evicting demo/web, 2 of 3 (1 evicted, 1 blocked)…",
            ),
            (
                &waiting,
                "Draining a: waiting for 2 pods to terminate (2 evicted, 1 blocked)…",
            ),
        ] {
            assert_eq!(draining_text(&[&a], |_| Some(told), unused).unwrap(), says);
        }
        let only_a = |key: &WriteKey| (key == &a).then_some(&evicting);
        assert_eq!(
            draining_text(&[&a, &b], only_a, unused).unwrap(),
            "Draining 2 nodes: a (demo/web, 2/3), b…"
        );
        let waits = |key: &WriteKey| (key == &b).then_some(&waiting);
        assert_eq!(
            draining_text(&[&a, &b], waits, unused).unwrap(),
            "Draining 2 nodes: a, b (2 terminating)…"
        );
    }

    // covers UP-53: every running drain is named or counted, and clusters are told apart.
    #[test]
    fn the_strip_names_or_counts_running_drains() {
        let nodes = KindId::new("", "nodes");
        let key = |cluster, name| WriteKey::new(cluster, &nodes, None, name);
        let (a, b, c, d) = (key("x", "a"), key("x", "b"), key("x", "c"), key("x", "d"));
        let names = ClusterNames::new(["x", "y"], &Default::default());
        assert_eq!(draining_text(&[], untold, || names.clone()), None);
        assert_eq!(
            draining_text(&[&a], untold, || names.clone()).unwrap(),
            "Draining a…"
        );
        assert_eq!(
            draining_text(&[&a, &b], untold, || names.clone()).unwrap(),
            "Draining 2 nodes: a, b…"
        );
        assert_eq!(
            draining_text(&[&a, &b, &c, &d], untold, || names.clone()).unwrap(),
            "Draining 4 nodes: a, b, c and 1 more…"
        );
        let other = key("y", "a");
        assert_eq!(
            draining_text(&[&a, &other], untold, || names.clone()).unwrap(),
            "Draining 2 nodes: x/a, y/a…"
        );
    }

    // covers UP-53: near-identical EKS names read differently on the strip, by the shared label.
    #[test]
    fn the_strip_tells_near_identical_eks_clusters_apart() {
        let one = "arn:aws:eks:eu-west-1:123456789012:cluster/payments-production-main";
        let two = "arn:aws:eks:eu-west-2:123456789012:cluster/payments-production-main";
        let nodes = KindId::new("", "nodes");
        let (a, b) = (
            WriteKey::new(one, &nodes, None, "node-1"),
            WriteKey::new(two, &nodes, None, "node-1"),
        );
        let names = ClusterNames::new([one, two], &Default::default());
        let text = draining_text(&[&a, &b], untold, || names.clone()).unwrap();
        assert!(
            text.contains(&format!("{}/node-1", names.with_real(one))),
            "{text}"
        );
        assert!(
            text.contains(&format!("{}/node-1", names.with_real(two))),
            "{text}"
        );
        assert!(
            text.contains("eu-west-1") && text.contains("eu-west-2"),
            "{text}"
        );
    }

    // covers UP-53: clusters alike at both ends read differently on the strip.
    #[test]
    fn the_strip_tells_similar_clusters_apart() {
        let nodes = KindId::new("", "nodes");
        let blue = WriteKey::new(
            "team-platform-production-blue-cluster-main",
            &nodes,
            None,
            "a",
        );
        let green = WriteKey::new(
            "team-platform-production-green-cluster-main",
            &nodes,
            None,
            "a",
        );
        let names = ClusterNames::new(
            [blue.cluster.as_str(), green.cluster.as_str()],
            &Default::default(),
        );
        let text = draining_text(&[&blue, &green], untold, || names.clone()).unwrap();
        let (one, two) = (names.exact(&blue.cluster), names.exact(&green.cluster));
        assert_ne!(one, two);
        assert!(text.contains(&format!("{one}/a")), "{text}");
        assert!(text.contains(&format!("{two}/a")), "{text}");

        // A cluster that left kubeconfig mid-drain is named whole and marked.
        let names = ClusterNames::new([blue.cluster.as_str()], &Default::default());
        let text = draining_text(&[&blue, &green], untold, || names.clone()).unwrap();
        assert!(
            text.contains("team-platform-production-green-cluster-main (removed)/a"),
            "{text}"
        );
    }

    // covers UP-53: a context that left kubeconfig cannot read like one still there.
    #[test]
    fn the_strip_names_clusters_whole_when_a_removed_one_reads_like_another() {
        let eks = "arn:aws:eks:eu-west-1:123456789012:cluster/prod";
        let nodes = KindId::new("", "nodes");
        let (kept, gone) = (
            WriteKey::new(eks, &nodes, None, "node-1"),
            WriteKey::new("prod", &nodes, None, "node-1"),
        );
        let names = ClusterNames::new([eks], &Default::default());
        assert_eq!(names.exact(eks), names.exact("prod"));
        assert_eq!(
            draining_text(&[&kept, &gone], untold, || names.clone()).unwrap(),
            "Draining 2 nodes: prod/node-1, prod (removed)/node-1…"
        );

        // The removed context matches the label of a cluster that is not draining.
        let other = WriteKey::new("staging", &nodes, None, "node-2");
        let names = ClusterNames::new([eks, "staging"], &Default::default());
        assert_eq!(names.exact(eks), "prod");
        assert_eq!(
            draining_text(&[&gone, &other], untold, || names.clone()).unwrap(),
            "Draining 2 nodes: prod (removed)/node-1, staging/node-2…"
        );
    }

    // covers UP-53: the labels are built only for a strip that names clusters.
    #[test]
    fn the_strip_builds_labels_only_across_clusters() {
        let nodes = KindId::new("", "nodes");
        let key = |cluster, name| WriteKey::new(cluster, &nodes, None, name);
        let (a, b) = (key("x", "a"), key("x", "b"));
        let unused = || -> ClusterNames { panic!("labels built for one cluster") };
        assert_eq!(draining_text(&[], untold, unused), None);
        assert_eq!(draining_text(&[&a], untold, unused).unwrap(), "Draining a…");
        assert_eq!(
            draining_text(&[&a, &b], untold, unused).unwrap(),
            "Draining 2 nodes: a, b…"
        );
    }

    // covers UP-52: a review opened again says the object changed and that nothing ran.
    #[test]
    fn a_new_review_says_the_object_changed() {
        let note = changed_note("web");
        assert!(note.contains("web changed"), "{note}");
        assert!(note.contains("Nothing was applied"), "{note}");
    }
}
