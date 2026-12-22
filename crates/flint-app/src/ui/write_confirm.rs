//! The confirmation every change to a cluster goes through (#16, #17, #211). It renders only what
//! the core's review returned, names the real context and server, and runs the reviewed intent:
//! the core asks the write gate again for each request, so confirming authorizes nothing.

use std::cell::Cell;
use std::rc::Rc;

use flint_core::autoscaler_hold::{
    HPA_HELD, HoldChange, HoldState, KEDA_PAUSED, KEDA_PAUSED_REPLICAS, ReplicaRange, SavedHold,
    ScaledWorkload,
};
use flint_core::cronjob_suspend::SuspendChange;
use flint_core::cronjob_trigger::JobManifest;
use flint_core::display::{ClusterNames, single_line};
use flint_core::external_secrets::refresh::FORCE_SYNC;
use flint_core::karpenter_protect::{DO_NOT_DISRUPT, ProtectChange, Protection};
use flint_core::rollout_undo::UndoPlan;
use flint_core::secret_edit::DataTaken;
use flint_core::write::{
    DrainProgress, ResourceChange, Stored, WorkloadStop, WriteAction, WriteError, WriteOutcome,
    WriteReview, WriteTarget, WriteWarning,
};
use flint_core::{ConnectionIdentity, CoreHandle};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::*;

use super::blast_text;
use super::confirm::{self, DialogText, ObjectGuard};
use super::notice::notice;
use super::resource_actions::{hold_now_text, range_text};
use super::write_binding::ConnectionGuard;
use super::write_follow;
use super::write_notices::{self, Written};

/// How a confirmation words its action, and whether only its button may confirm it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wording {
    title: &'static str,
    ok: &'static str,
    /// Enter cancels: for what cannot be got back.
    deliberate: bool,
    /// The count the title names after the object: "Hold web at 3 replicas on prod?".
    at_replicas: Option<u32>,
}

fn wording(action: &WriteAction) -> Wording {
    match action {
        WriteAction::ApplyYaml(edit) => Wording {
            title: "Apply changes to",
            ok: "Apply",
            // Reviewed to stop every pod of a workload, as a scale to 0 does, or perhaps to.
            deliberate: edit.stops_workload() != WorkloadStop::No,
            at_replicas: None,
        },
        WriteAction::Resource(action) => change_wording(action.change()),
        // An action this version does not word: the careful default.
        _ => CAREFUL,
    }
}

/// The wording of an action this version does not know.
const CAREFUL: Wording = Wording {
    title: "Change",
    ok: "Confirm",
    deliberate: true,
    at_replicas: None,
};

/// What a drain does whatever its options: as `kubectl drain`, it removes pods that have ended,
/// also without a controller or with `emptyDir` volumes.
pub(in crate::ui) const COMPLETED_PODS: &str =
    "Completed and failed pods are removed whatever these options say.";

/// How a resource action is worded. Delete, Drain, a scale to 0 and a hold at 0 cannot be got
/// back: Enter cancels them.
fn change_wording(change: &ResourceChange) -> Wording {
    let (title, ok, deliberate) = match change {
        ResourceChange::Delete => ("Delete", "Delete", true),
        // A scale to 0 stops every pod of the workload.
        ResourceChange::Scale { to, .. } => ("Scale", "Scale", *to == 0),
        ResourceChange::RolloutRestart => ("Restart", "Restart", false),
        ResourceChange::Cordon => ("Cordon", "Cordon", false),
        ResourceChange::Uncordon => ("Uncordon", "Uncordon", false),
        ResourceChange::Drain { .. } => ("Drain", "Drain", true),
        ResourceChange::Autoscaler { change, .. } => match change {
            HoldChange::Pause => ("Pause", "Pause", false),
            // A hold at 0 (KEDA) stops every pod of its workload, as a scale to 0 does.
            HoldChange::Hold { replicas } => ("Hold", "Hold", *replicas == 0),
            HoldChange::Resume => ("Resume", "Resume", false),
        },
        ResourceChange::Disruption { change, .. } => match change {
            ProtectChange::Protect => ("Protect", "Protect", false),
            ProtectChange::Unprotect => ("Allow disruption of", "Allow Disruption", false),
        },
        ResourceChange::RefreshExternalSecret { .. } => ("Refresh", "Refresh", false),
        // Each undoes the other: Enter confirms both, as for Pause and Cordon.
        ResourceChange::Suspend { change, .. } => match change {
            SuspendChange::Suspend => ("Suspend", "Suspend", false),
            SuspendChange::Resume => ("Resume", "Resume", false),
        },
        // A create, which stops nothing and changes no object: Enter confirms, as for Suspend.
        ResourceChange::TriggerNow { .. } => ("Start a Job from", "Create Job", false),
        // It replaces every pod with an older template: Enter cancels, as for a delete.
        ResourceChange::UndoRollout { .. } => ("Undo the rollout of", "Undo Rollout", true),
        _ => return CAREFUL,
    };
    let at_replicas = match change {
        ResourceChange::Autoscaler {
            change: HoldChange::Hold { replicas },
            ..
        } => Some(*replicas),
        _ => None,
    };
    Wording {
        title,
        ok,
        deliberate,
        at_replicas,
    }
}

/// What a resource action will do, as the confirmation says it.
pub(in crate::ui) fn change_lines(change: &ResourceChange) -> Vec<String> {
    match change {
        ResourceChange::Delete => vec!["This cannot be undone.".to_owned()],
        ResourceChange::Scale { from, to } if from == to => {
            vec![format!("Replicas: {from} (no change).")]
        }
        ResourceChange::Scale { from, to: 0 } => vec![
            format!("Replicas: {from} to 0."),
            "Every pod of this workload stops.".to_owned(),
        ],
        ResourceChange::Scale { from, to } => vec![format!("Replicas: {from} to {to}.")],
        ResourceChange::RolloutRestart => {
            vec!["Replaces its pods, following its update strategy.".to_owned()]
        }
        ResourceChange::Cordon => {
            vec!["No new pods land on this node. Its pods keep running.".to_owned()]
        }
        ResourceChange::Uncordon => vec!["New pods can land on this node again.".to_owned()],
        ResourceChange::Drain {
            delete_emptydir_data,
            force,
        } => {
            let mut lines = vec![
                "Cordons the node and evicts its pods. DaemonSet and mirror pods stay.".to_owned(),
                COMPLETED_PODS.to_owned(),
            ];
            lines.push(if *delete_emptydir_data {
                "Pods with emptyDir volumes are evicted: their emptyDir data is lost.".to_owned()
            } else {
                "Other pods with emptyDir volumes stay, and are reported.".to_owned()
            });
            lines.push(if *force {
                "Pods without a controller are evicted: nothing recreates them.".to_owned()
            } else {
                "Other pods without a controller stay, and are reported.".to_owned()
            });
            lines
        }
        ResourceChange::Autoscaler {
            change,
            from,
            workload,
        } => {
            let mut lines = vec![
                workload_line(workload),
                format!("Now: {}.", hold_now_text(*from, workload)),
            ];
            match from {
                HoldState::Range { now, saved } => {
                    lines.extend(hpa_hold_lines(*change, *now, *saved, workload))
                }
                _ => lines.extend(hold_lines(*change, workload)),
            }
            lines
        }
        ResourceChange::Disruption {
            change,
            from,
            disrupting,
        } => protect_lines(*change, *from, *disrupting),
        ResourceChange::RefreshExternalSecret { .. } => vec![format!(
            "The External Secrets operator syncs it from its store again now: Flint sets its \
                 {FORCE_SYNC} annotation to the current time. Nothing else changes."
        )],
        ResourceChange::Suspend {
            change,
            starting_deadline,
            active_jobs,
        } => suspend_lines(*change, *starting_deadline, *active_jobs),
        ResourceChange::TriggerNow {
            job,
            suspended,
            active_jobs,
            concurrency_policy,
        } => trigger_lines(job, *suspended, *active_jobs, concurrency_policy),
        ResourceChange::UndoRollout { plan } => undo_lines(plan),
        _ => Vec::new(),
    }
}

/// What undoing a Deployment's rollout does, as its review read it: the revision it goes back
/// to and where that is kept, that only the pod template changes, then the template's whole
/// diff, current against that revision, so what is confirmed is all of what is written.
fn undo_lines(plan: &UndoPlan) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Goes back from revision {} to revision {}: the pod template kept in ReplicaSet {}.",
            plan.from_revision(),
            plan.to_revision(),
            single_line(plan.replica_set())
        ),
        "Replaces its pods with that template, following its update strategy. The Deployment \
         counts it as a new revision."
            .to_owned(),
        "Only the pod template changes: replicas, strategy and the rest of the spec stay."
            .to_owned(),
        String::new(),
        format!(
            "The pod template, revision {} against revision {}:",
            plan.from_revision(),
            plan.to_revision()
        ),
    ];
    lines.extend(super::yaml_diff::hunk_lines(
        plan.before(),
        plan.after(),
        usize::MAX,
    ));
    lines
}

/// What triggering a CronJob does, as its live object said at review: the Job it creates, shown
/// whole as it is sent. Creating it is told apart from running it: a Job its template makes
/// suspended starts no pod until it is resumed, whatever the CronJob; otherwise it runs now, also
/// for a suspended CronJob. Then the Jobs it reported running, and that its `concurrencyPolicy`
/// does not hold back a scheduled run for this one (the CronJob controller does not count a Job
/// started by hand as active).
fn trigger_lines(
    job: &JobManifest,
    suspended: bool,
    active_jobs: usize,
    concurrency_policy: &str,
) -> Vec<String> {
    let mut lines = vec![format!(
        "Creates Job {} now from its jobTemplate, outside its schedule. The CronJob itself does \
         not change.",
        single_line(job.name())
    )];
    let runs = !job.suspended();
    lines.push(if runs {
        "The Job starts its pods once created.".to_owned()
    } else {
        "Its jobTemplate sets suspend: true, so the Job is created suspended: it starts no pod \
         until it is resumed."
            .to_owned()
    });
    if suspended {
        lines.push(if runs {
            "The CronJob is suspended: this Job runs all the same, and the schedule stays \
             suspended."
                .to_owned()
        } else {
            "The CronJob is suspended: the schedule stays suspended.".to_owned()
        });
    }
    lines.push(match (active_jobs, runs) {
        (0, _) => "No Job it started is running now.".to_owned(),
        (1, true) => "1 Job it started is running now: this one runs beside it.".to_owned(),
        (1, false) => "1 Job it started is running now.".to_owned(),
        (n, true) => format!("{n} Jobs it started are running now: this one runs beside them."),
        (n, false) => format!("{n} Jobs it started are running now."),
    });
    lines.push(if runs {
        format!(
            "Its concurrencyPolicy ({}) covers the Jobs Kubernetes starts on its schedule, not \
             one started by hand: a scheduled run can start while this one runs.",
            single_line(concurrency_policy)
        )
    } else {
        format!(
            "Its concurrencyPolicy ({}) covers the Jobs Kubernetes starts on its schedule, not \
             one started by hand.",
            single_line(concurrency_policy)
        )
    });
    lines.push(String::new());
    lines.push("The Job, exactly as it is sent:".to_owned());
    lines.extend(job.yaml().lines().map(str::to_owned));
    lines
}

/// What suspending or resuming a CronJob does, as its live object said at review: the Jobs it
/// reported running for a suspension, and for a resume whether a run missed while suspended may
/// start at once, by its `startingDeadlineSeconds` and subject to its `concurrencyPolicy`.
fn suspend_lines(
    change: SuspendChange,
    starting_deadline: Option<i64>,
    active_jobs: usize,
) -> Vec<String> {
    match change {
        SuspendChange::Suspend => vec![
            "Kubernetes starts no new Job on its schedule until it is resumed.".to_owned(),
            match active_jobs {
                0 => "No Job it started is running now.".to_owned(),
                1 => "The 1 Job it started that is running now keeps running.".to_owned(),
                n => format!("The {n} Jobs it started that are running now keep running."),
            },
            "Sets spec.suspend: true. Nothing else changes.".to_owned(),
        ],
        SuspendChange::Resume => vec![
            "Kubernetes starts Jobs on its schedule again.".to_owned(),
            match starting_deadline {
                None => "If a run was missed while it was suspended, Kubernetes may start a Job \
                         for the latest one at once."
                    .to_owned(),
                Some(seconds) => format!(
                    "If a run was missed while it was suspended, Kubernetes may start a Job for \
                     the latest one at once, only if it was due in the last {seconds} s (its \
                     startingDeadlineSeconds)."
                ),
            },
            "Its concurrencyPolicy still applies: Forbid skips that run while a Job of it runs, \
             Replace stops the running Job."
                .to_owned(),
            "Sets spec.suspend: false. Nothing else changes.".to_owned(),
        ],
    }
}

/// The workload an autoscaler scales, by its kind and name: "Deployment web".
pub(in crate::ui) fn workload_name(workload: &ScaledWorkload) -> Option<String> {
    let target = workload.target.as_ref()?;
    Some(single_line(&format!("{} {}", target.kind, target.name)))
}

/// What an autoscaler scales and how many replicas that has now, or that either is not known.
pub(in crate::ui) fn workload_line(workload: &ScaledWorkload) -> String {
    let scales = match workload_name(workload) {
        Some(name) => format!("Scales {name}."),
        None => "What it scales can't be read.".to_owned(),
    };
    let now = match workload.replicas {
        Some(n) => n.to_string(),
        None => "not reported by the autoscaler".to_owned(),
    };
    format!("{scales} Replicas now: {now}.")
}

/// What an HPA's hold or resume does from `now` and `saved`: the range it sets and the
/// annotation it writes. A resume says both the saved range and the current one, and which it
/// keeps.
fn hpa_hold_lines(
    change: HoldChange,
    now: ReplicaRange,
    saved: Option<SavedHold>,
    workload: &ScaledWorkload,
) -> Vec<String> {
    // The HPA moves its target to the count, unless the target is scaled to 0: Kubernetes keeps
    // an HPA off while its target has no replicas, so the hold does not start it.
    let name = workload_name(workload).unwrap_or_else(|| "Its target".to_owned());
    let target = |replicas: u32| {
        format!(
            "{name} moves to {replicas} replicas when the autoscaler next acts. A target \
             scaled to 0 stays at 0: Kubernetes keeps the autoscaler off until it is scaled up."
        )
    };
    match (change, saved) {
        (HoldChange::Hold { replicas }, None) => vec![
            format!("Sets minReplicas and maxReplicas to {replicas}, so it stops scaling."),
            target(replicas),
            format!(
                "Saves its range now, {}, in {HPA_HELD} for Resume.",
                range_text(now)
            ),
        ],
        (HoldChange::Hold { replicas }, Some(saved)) => vec![
            format!("Sets minReplicas and maxReplicas to {replicas}, so it stays stopped."),
            target(replicas),
            format!(
                "Keeps the range saved by the first hold, {}, in {HPA_HELD} for Resume.",
                range_text(saved.range)
            ),
        ],
        (HoldChange::Resume, Some(saved)) => {
            let mut lines = vec![
                format!("Saved before the hold: {}.", range_text(saved.range)),
                format!("Current: {}.", range_text(now)),
            ];
            lines.push(if saved.restores(now) {
                format!(
                    "Restores minReplicas {} and maxReplicas {}, and removes {HPA_HELD}.",
                    saved.range.min, saved.range.max
                )
            } else {
                format!(
                    "Its range changed during the hold: keeps the current one and only removes \
                     {HPA_HELD}."
                )
            });
            lines
        }
        // Refused at review: nothing to say.
        _ => Vec::new(),
    }
}

/// Said of a node Karpenter had already chosen to disrupt when it was read: it carried Karpenter's
/// `disrupted` taint.
const DISRUPTING_ALREADY: &str = "Karpenter is already replacing this node: protecting it now may \
                                  not stop that.";

/// What protecting a Karpenter node from disruption, or removing that, does, and the annotation
/// it writes. A node Karpenter has already chosen to disrupt (`disrupting`) says first that the
/// annotation may not stop that.
fn protect_lines(change: ProtectChange, from: Protection, disrupting: bool) -> Vec<String> {
    match change {
        ProtectChange::Protect => {
            let mut lines = Vec::new();
            if disrupting {
                lines.push(DISRUPTING_ALREADY.to_owned());
            }
            lines.extend([
                "Karpenter stops consolidating this node and replacing it for drift.".to_owned(),
                "Expiry, interruption and deletion still remove it.".to_owned(),
                format!("Sets {DO_NOT_DISRUPT}: \"true\"."),
            ]);
            if from == Protection::Other {
                lines.push(format!(
                    "Replaces its {DO_NOT_DISRUPT} value, which Karpenter does not read as \
                     protection."
                ));
            }
            lines
        }
        ProtectChange::Unprotect => vec![
            "Karpenter may consolidate this node or replace it for drift again, evicting its pods."
                .to_owned(),
            format!("Removes {DO_NOT_DISRUPT}."),
        ],
    }
}

/// What a KEDA scaler's pause, hold or resume does to its workload, and the annotations it writes.
fn hold_lines(change: HoldChange, workload: &ScaledWorkload) -> Vec<String> {
    let name = workload_name(workload).unwrap_or_else(|| "its workload".to_owned());
    match change {
        HoldChange::Pause => vec![
            format!("KEDA stops scaling {name} and keeps its replicas as they are."),
            format!("Sets {KEDA_PAUSED}: \"true\" and removes {KEDA_PAUSED_REPLICAS}."),
        ],
        HoldChange::Hold { replicas } => {
            let mut lines = vec![
                format!("KEDA scales {name} to {replicas} replicas and stops scaling it."),
                format!("Sets {KEDA_PAUSED_REPLICAS}: \"{replicas}\" and removes {KEDA_PAUSED}."),
            ];
            if replicas == 0 {
                lines.push(format!("Every pod of {name} stops."));
            }
            lines
        }
        HoldChange::Resume => vec![
            format!("KEDA scales {name} again by its triggers."),
            format!(
                "Removes {KEDA_PAUSED} and {KEDA_PAUSED_REPLICAS}; anything else changed during \
                 the hold is kept."
            ),
        ],
    }
}

/// What a reviewed action will do, for the confirmation. A YAML edit's review is its diff: this
/// adds only what the diff does not show.
fn action_lines(action: &WriteAction) -> Vec<String> {
    match action {
        WriteAction::Resource(action) => change_lines(action.change()),
        WriteAction::ApplyYaml(edit) => {
            let mut lines = stop_lines(edit.stops_workload());
            lines.extend(secret_data_lines(edit.secret_data()));
            lines
        }
        _ => Vec::new(),
    }
}

/// What an edit of a Secret says of each `data` value it sets: that it was read as base64, its
/// decoded size, and a warning when that is not text, those first. A diff names only the key, and
/// plain text can be base64 too. Never a value.
pub(in crate::ui) fn secret_data_lines(taken: &[DataTaken]) -> Vec<String> {
    let (text, not_text): (Vec<_>, Vec<_>) = taken.iter().partition(|taken| taken.is_text);
    not_text
        .into_iter()
        .chain(text)
        .map(
            |DataTaken {
                 key,
                 bytes,
                 is_text,
             }| {
                let bytes = match bytes {
                    1 => "1 byte".to_owned(),
                    n => format!("{n} bytes"),
                };
                let read = format!("data {key:?} was read as base64: {bytes} once decoded");
                match is_text {
                    true => format!("{read}."),
                    false => format!(
                        "{read}, which are not text. If you typed plain text, go back and put it \
                     under stringData."
                    ),
                }
            },
        )
        .collect()
}

/// What an apply reviewed to set a workload's replicas to 0 says.
pub(in crate::ui) const STOPS_WORKLOAD: &str =
    "Replicas go to 0: every pod of this workload stops.";

/// What an apply that changes a kind whose replica count could not be located says.
pub(in crate::ui) const MAY_STOP_WORKLOAD: &str =
    "Its replica count could not be confirmed: this may stop every pod of the workload.";

/// What an apply says about stopping a workload, as its review found.
pub(in crate::ui) fn stop_lines(stop: WorkloadStop) -> Vec<String> {
    match stop {
        WorkloadStop::No => Vec::new(),
        WorkloadStop::Yes => vec![STOPS_WORKLOAD.to_owned()],
        WorkloadStop::Unverified => vec![MAY_STOP_WORKLOAD.to_owned()],
    }
}

/// How many managed pods a drain's warning names.
const WARNED_PODS: usize = 5;

/// A drain's warning about `pods`, each already worded with what manages it.
fn evicts_managed_text(pods: &[String]) -> String {
    let count = match pods.len() {
        1 => "1 pod".to_owned(),
        n => format!("{n} pods"),
    };
    let mut named = pods[..pods.len().min(WARNED_PODS)].to_vec();
    if pods.len() > WARNED_PODS {
        named.push(format!("and {} more", pods.len() - WARNED_PODS));
    }
    format!(
        "Evicts {count} managed by GitOps, which will likely be put back on the next sync: {}.",
        named.join(", ")
    )
}

/// What a warning about a change to `target` says. A review reads the live object, so for a
/// Secret it names only an `ExternalSecret` (an owner reference's name) and otherwise not the
/// manager: the detail view shows no annotation value of a Secret.
pub(in crate::ui) fn warning_text(target: &WriteTarget, warning: &WriteWarning) -> String {
    match warning {
        // The name is an owner reference's, never a value or an annotation, so it may be shown
        // for a Secret too.
        WriteWarning::LikelyReverted(managed)
            if managed.manager == flint_core::gitops::Manager::ExternalSecrets =>
        {
            format!(
                "Synced by {managed}. The operator may overwrite or recreate it, so this change \
                 may be lost."
            )
        }
        WriteWarning::LikelyReverted(_)
            if flint_core::redact::is_secret_list(target.kind.as_str()) =>
        {
            "Managed by GitOps. This change will likely be reverted on the next sync.".to_owned()
        }
        WriteWarning::LikelyReverted(managed) => {
            format!("Managed by {managed}. This change will likely be reverted on the next sync.")
        }
        WriteWarning::EvictsManaged(pods) => evicts_managed_text(
            &pods
                .iter()
                .map(|p| format!("{}/{} ({})", p.pod.namespace, p.pod.name, p.managed))
                .collect::<Vec<_>>(),
        ),
        // A warning this version does not word must still stop and be read.
        _ => "Flint has a warning about this change that this version cannot describe.".to_owned(),
    }
}

/// The dialog for a change to `target`: what it does, warnings first, then exactly which object
/// on which cluster. `shown` is what the cluster is called, with its real name if it has a
/// custom one.
#[cfg(test)]
fn dialog_text(
    target: &WriteTarget,
    wording: Wording,
    warnings: &[WriteWarning],
    shown: &str,
) -> DialogText {
    dialog_text_saying(target, wording, warnings, &[], shown)
}

/// The dialog for a change, with `saying` (why it is asked again, what the action does) after the
/// warnings and before the object's details.
fn dialog_text_saying(
    target: &WriteTarget,
    wording: Wording,
    warnings: &[WriteWarning],
    saying: &[String],
    shown: &str,
) -> DialogText {
    let mut lines: Vec<String> = warnings
        .iter()
        .map(|warning| warning_text(target, warning))
        .collect();
    if !lines.is_empty() {
        lines.push(String::new());
    }
    if !saying.is_empty() {
        lines.extend_from_slice(saying);
        lines.push(String::new());
    }
    lines.extend(target_lines(target));
    let at = wording
        .at_replicas
        .map_or(String::new(), |n| format!(" at {n} replicas"));
    DialogText {
        title: format!(
            "{} {}{at} on {}?",
            wording.title,
            confirm::title_name(&single_line(&target.name)),
            confirm::title_name(shown)
        ),
        text: lines.join("\n"),
        ok: wording.ok.to_owned(),
        cancel: "Cancel".to_owned(),
        id: "write-confirm-description",
        default_cancel: wording.deliberate,
    }
}

/// Exactly which object on which cluster: the lines a confirmation always keeps on show, one
/// each, whatever the names hold.
pub(in crate::ui) fn target_lines(target: &WriteTarget) -> Vec<String> {
    let server = target
        .server
        .as_deref()
        .map_or("no server".to_owned(), flint_core::redact::server_origin);
    let mut lines = vec![
        format!("Context: {}", single_line(&target.cluster)),
        format!("Server: {}", single_line(&server)),
    ];
    if let Some(namespace) = &target.namespace {
        lines.push(format!("Namespace: {}", single_line(namespace)));
    }
    lines.push(format!(
        "Object: {}",
        single_line(&format!("{} {}", target.kind, target.name))
    ));
    lines
}

/// What the next confirmation of a YAML edit to `target` must also say.
struct EditNote(Option<(WriteTarget, String)>);

impl Global for EditNote {}

/// Sets, or with `None` clears, what the next confirmation of this edit says first.
pub(in crate::ui) fn set_edit_note(target: &WriteTarget, note: Option<String>, cx: &mut App) {
    cx.set_global(EditNote(note.map(|note| (target.clone(), note))));
}

/// The note for `review`: used once, and only by a YAML edit of the same object and version.
fn take_edit_note(review: &WriteReview, cx: &mut App) -> Option<String> {
    if !matches!(review.action(), WriteAction::ApplyYaml(_)) {
        return None;
    }
    let (target, note) = cx.try_global::<EditNote>()?.0.clone()?;
    cx.set_global(EditNote(None));
    (target == *review.target()).then_some(note)
}

/// Asks to confirm `review`, first saying `note` (why this review was opened again), then runs it
/// on `core` and calls `on_done` with the result. Cancelling runs nothing and does not call it.
/// Confirming asks `begin` right before the write: `false` runs nothing and does not call
/// `on_done`. A drain tells `on_progress` where it is as it runs, always before `on_done`. With
/// `object`, the confirmation closes unanswered once that says the object changed
/// ([`confirm::close_changed`]).
#[allow(clippy::too_many_arguments)]
pub(in crate::ui) fn open_noted(
    window: &mut Window,
    cx: &mut App,
    core: CoreHandle,
    review: WriteReview,
    names: &ClusterNames,
    note: Option<&str>,
    guard: ConnectionGuard,
    object: Option<ObjectGuard>,
    begin: impl Fn(&mut App) -> bool + 'static,
    on_progress: impl Fn(DrainProgress, &mut App) + 'static,
    on_done: impl Fn(Result<WriteOutcome, WriteError>, &mut App) + 'static,
) {
    let shown = names.with_real(&review.target().cluster);
    let edit_note = take_edit_note(&review, cx);
    // Overwriting someone's change takes the button, not Enter.
    let worded = wording(review.action());
    let worded = Wording {
        deliberate: worded.deliberate || edit_note.is_some(),
        ..worded
    };
    let saying: Vec<String> = edit_note
        .into_iter()
        .chain(note.map(str::to_owned))
        .chain(action_lines(review.action()))
        .chain(blast_text::lines(review.blast()))
        .collect();
    let text = dialog_text_saying(review.target(), worded, review.warnings(), &saying, &shown);
    let pinned = target_lines(review.target()).len();
    let following = Following {
        connection: guard.opened_on(),
        window: Some(window.window_handle()),
    };
    let confirmed = confirmation(core, review, following, begin, on_progress, on_done);
    let on_ok = move |_: &mut Window, cx: &mut App| {
        confirmed(cx);
        true
    };
    match object {
        Some(object) => {
            confirm::open_pinned_watched(window, cx, text, pinned, guard, object, on_ok);
        }
        None => confirm::open_pinned_guarded(window, cx, text, pinned, None, guard, on_ok),
    }
}

/// What following a confirmed write's rollout is tied to.
#[derive(Clone, Default)]
pub(in crate::ui) struct Following {
    /// The connection the confirmation was opened on: following stops once the core holds
    /// another.
    pub(in crate::ui) connection: Option<ConnectionIdentity>,
    /// The window the confirmation was in: following stops once it closes.
    pub(in crate::ui) window: Option<AnyWindowHandle>,
}

/// What confirming `review` does. A confirmation runs once, whatever `begin` or the write answers:
/// a dialog's handler can outlive the click that closed it, so this does not count on the dialog
/// being gone. Asking again takes a new review. After a write that rolls out (a scale, a restart
/// or an applied manifest of a workload), the done notice follows its rollout until it is done,
/// stuck or failed, by reads only ([`flint_core::rollout_follow`]), as `following` allows.
pub(in crate::ui) fn confirmation(
    core: CoreHandle,
    review: WriteReview,
    following: Following,
    begin: impl Fn(&mut App) -> bool + 'static,
    on_progress: impl Fn(DrainProgress, &mut App) + 'static,
    on_done: impl Fn(Result<WriteOutcome, WriteError>, &mut App) + 'static,
) -> impl Fn(&mut App) + 'static {
    let on_progress = Rc::new(on_progress);
    let on_done = Rc::new(on_done);
    let used = Cell::new(false);
    move |cx| {
        if used.replace(true) || !begin(cx) {
            return;
        }
        let (target, action) = (review.target().clone(), review.action().clone());
        let (tell, told) = async_channel::unbounded();
        let intent = review.clone().into_intent();
        // An older follow of the object may see this change before it is known to be stored.
        let written = Written::by(&target, &action);
        write_follow::rewriting(&written, cx);
        // Stamped right before the write: a disconnect asked for from here on ends the follow.
        let follow = core.rollout_follow(&intent, following.connection.clone());
        let run = core.run_write_telling(intent, Some(tell));
        let (on_progress, on_done) = (on_progress.clone(), on_done.clone());
        let window = following.window;
        cx.spawn(async move |cx| {
            // The write holds the sender until it ends, so no progress comes after its result.
            while let Ok(progress) = told.recv().await {
                cx.update(|cx| on_progress(progress, cx));
            }
            let result = run.await;
            // Its window closed while it ran: its caller still hears the result, but nothing is
            // followed, nor shown but a change stored otherwise, which every window keeps.
            let open = window.is_none_or(|window| cx.update_window(window, |_, _, _| ()).is_ok());
            // Only a change stored as reviewed: an altered one is not the change to follow.
            let follow = match &result {
                Ok(outcome)
                    if open
                        && outcome.drain.is_none()
                        && !matches!(outcome.stored, Stored::Altered(_)) =>
                {
                    follow.map(|follow| (follow, outcome.clone()))
                }
                _ => None,
            };
            let followed = cx.update(|cx| {
                // Only for a write that went through: a refused one left the object as it was.
                if result.is_ok() {
                    write_follow::stop_object(&written, cx);
                    write_notices::written_again(&written, cx);
                } else {
                    write_follow::not_written(&written, cx);
                }
                let followed = match &result {
                    Ok(outcome) if open || matches!(outcome.stored, Stored::Altered(_)) => {
                        let shown_in = window.map(|window| window.window_id());
                        say_done(&target, &action, outcome, follow.is_some(), shown_in, cx)
                    }
                    _ => None,
                };
                on_done(result, cx);
                followed
            });
            if let (Some((follow, outcome)), Some(followed)) = (follow, followed) {
                write_follow::follow_rollout(cx, follow, outcome, followed, window).await;
            }
        })
        .detach();
    }
}

/// How long the notice of a write that went through stays shown.
pub(in crate::ui) const DONE_SHOWN: std::time::Duration = std::time::Duration::from_secs(6);

/// What a write that went through says: feedback only, nothing it did depends on it. A write
/// the cluster stored otherwise than sent ([`Stored::Altered`]) does not claim it was done: it
/// says what the cluster changed, as a warning (`true`).
pub(in crate::ui) fn done_text(
    target: &WriteTarget,
    action: &WriteAction,
    stored: &Stored,
) -> (String, bool) {
    // What the cluster changed is what was written: the Job a trigger created, not its CronJob.
    let written = match stored {
        Stored::Altered(_) => Written::by(target, action),
        _ => Written::of(target),
    };
    // Where it was done, so that a notice over another cluster's `web` is not read as its.
    let name = written.key.named();
    let done = match action {
        WriteAction::ApplyYaml(_) => format!("Applied changes to {name}."),
        WriteAction::Resource(action) => return change_outcome(action.change(), &name, stored),
        _ => format!("Changed {name}."),
    };
    stored_text(&name, stored, done)
}

/// What a resource change to `name` that went through says, and whether as a warning: as
/// [`stored_text`], except that protection set on a node Karpenter was already replacing at
/// review is not called protected.
fn change_outcome(change: &ResourceChange, name: &str, stored: &Stored) -> (String, bool) {
    let (text, warning) = stored_text(name, stored, change_done(change, name));
    match change {
        ResourceChange::Disruption {
            change: ProtectChange::Protect,
            disrupting: true,
            ..
        } if !warning => (
            format!(
                "Set {DO_NOT_DISRUPT} on {name}, but Karpenter was already replacing it: that \
                 may still go ahead."
            ),
            true,
        ),
        _ => (text, warning),
    }
}

/// `done`, what a write to `name` did, unless the cluster stored it otherwise than sent: then
/// what it changed, as a warning (`true`).
fn stored_text(name: &str, stored: &Stored, done: String) -> (String, bool) {
    match stored {
        Stored::Altered(why) => (format!("Sent to {name}, but {}.", single_line(why)), true),
        _ => (done, false),
    }
}

/// What a resource change that went through says of `name`.
fn change_done(change: &ResourceChange, name: &str) -> String {
    match change {
        ResourceChange::Delete => format!("Deletion of {name} requested."),
        ResourceChange::Scale { from, to } => format!("Scaled {name} from {from} to {to}."),
        ResourceChange::RolloutRestart => format!("Restart of {name} requested."),
        ResourceChange::Cordon => format!("Cordoned {name}."),
        ResourceChange::Uncordon => format!("Uncordoned {name}."),
        ResourceChange::Drain { .. } => format!("Drained {name}."),
        ResourceChange::Autoscaler { change, from, .. } => hold_done(*change, *from, name),
        ResourceChange::Disruption { change, .. } => match change {
            ProtectChange::Protect => format!("Protected {name} from Karpenter disruption."),
            ProtectChange::Unprotect => format!("Allowed Karpenter disruption of {name}."),
        },
        ResourceChange::RefreshExternalSecret { .. } => format!("Refresh of {name} requested."),
        ResourceChange::Suspend { change, .. } => match change {
            SuspendChange::Suspend => format!("Suspended {name}: no new Jobs start."),
            SuspendChange::Resume => format!("Resumed {name}: Jobs start on its schedule again."),
        },
        ResourceChange::TriggerNow { job, .. } => {
            format!("Created Job {} from {name}.", single_line(job.name()))
        }
        ResourceChange::UndoRollout { plan } => format!(
            "Put back revision {} of {name}: its pods are being replaced.",
            plan.to_revision()
        ),
        _ => format!("Changed {name}."),
    }
}

/// What a pause, hold or resume of `name`, which was in `from`, wrote. The autoscaler acts on it
/// later, if at all (a target at 0 stays there), so this never says that its replicas moved.
fn hold_done(change: HoldChange, from: HoldState, name: &str) -> String {
    match (change, from) {
        (HoldChange::Pause, _) => format!("Set {name} to pause at its current replicas."),
        (HoldChange::Hold { replicas }, _) => {
            format!("Set {name} to hold at {replicas} replicas.")
        }
        (
            HoldChange::Resume,
            HoldState::Range {
                now,
                saved: Some(saved),
            },
        ) => {
            if saved.restores(now) {
                format!(
                    "Set {name} back to its range of {}.",
                    range_text(saved.range)
                )
            } else {
                format!(
                    "Removed the saved hold of {name}; kept its range of {}.",
                    range_text(now)
                )
            }
        }
        (HoldChange::Resume, HoldState::Held(count)) => {
            format!("Removed the hold of {name} at {count} replicas.")
        }
        (HoldChange::Resume, _) => format!("Removed the pause of {name}."),
    }
}

/// How a done notice is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::ui) enum Tone {
    /// The write, or its rollout, went through.
    #[default]
    Done,
    /// Its rollout is no longer followed, for a reason that is no warning (the cluster was
    /// locked or disconnected).
    Stopped,
    /// The cluster stored the write otherwise than sent, or its rollout got stuck or could not
    /// be followed to the end.
    Warning,
    /// Its rollout failed.
    Failed,
}

impl Tone {
    pub(in crate::ui) fn color(self, theme: &Theme) -> Hsla {
        match self {
            Tone::Done => theme.success,
            Tone::Stopped => theme.info,
            Tone::Warning => theme.warning,
            Tone::Failed => theme.danger,
        }
    }
}

/// The notice of the latest write that went through, in every window, until it has been shown
/// for [`DONE_SHOWN`] or a newer one replaces it. One that did not end well is not said here: it
/// stays ([`write_notices`]).
#[derive(Default)]
struct DoneNotice {
    text: Option<String>,
    tone: Tone,
    /// Which notice this is: an older one's timer must not clear a newer one.
    generation: u64,
}

impl Global for DoneNotice {}

/// Shows what a write that went through did. A drain's report has its own strip. With
/// `following`, its rollout is followed instead, on a line of the following strip
/// ([`write_follow`]) of `window`, which says the rest once the rollout ends.
fn say_done(
    target: &WriteTarget,
    action: &WriteAction,
    outcome: &WriteOutcome,
    following: bool,
    window: Option<WindowId>,
    cx: &mut App,
) -> Option<write_follow::Followed> {
    if outcome.drain.is_some() {
        return None;
    }
    let (done, altered) = done_text(target, action, &outcome.stored);
    if following && !altered {
        return Some(write_follow::start(Written::of(target), done, window, cx));
    }
    if altered {
        write_notices::keep(&Written::by(target, action), done, Tone::Warning, cx);
    } else {
        show(done, Tone::Done, Some(DONE_SHOWN), cx);
    }
    None
}

/// Takes down the notice `generation`, if no newer one replaced it.
fn take_down(generation: u64, cx: &mut App) {
    let current = cx.update_default_global::<DoneNotice, _>(|notice, _| {
        let current = notice.generation == generation;
        if current {
            notice.text = None;
        }
        current
    });
    if current {
        cx.refresh_windows();
    }
}

/// Shows `text` as the done notice, replacing any, for `shown_for` or until replaced.
pub(in crate::ui) fn show(
    text: String,
    tone: Tone,
    shown_for: Option<std::time::Duration>,
    cx: &mut App,
) -> u64 {
    let generation = cx.update_default_global::<DoneNotice, _>(|notice, _| {
        notice.generation += 1;
        notice.text = Some(text);
        notice.tone = tone;
        notice.generation
    });
    cx.refresh_windows();
    if let Some(shown_for) = shown_for {
        let timer = cx.background_executor().timer(shown_for);
        cx.spawn(async move |cx| {
            timer.await;
            cx.update(|cx| take_down(generation, cx));
        })
        .detach();
    }
    generation
}

/// The notice for the strips over the dock: what the latest write that went through did, or how
/// its rollout ended.
pub(in crate::ui) fn done_strip(theme: &Theme, cx: &App) -> Option<AnyElement> {
    let done = cx.try_global::<DoneNotice>()?;
    let text = done.text.clone()?;
    Some(
        notice("write-done", text.clone(), done.tone.color(theme))
            .aria_label(text)
            .test_support()
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use flint_core::KindId;
    use flint_core::display::ClusterNames;
    use flint_core::gitops::{ManagedBy, Manager};
    use flint_core::write::{WriteTarget, WriteWarning};

    use flint_core::write::ResourceChange;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};

    use super::{
        Wording, change_lines, change_wording, dialog_text, dialog_text_saying,
        evicts_managed_text, warning_text,
    };
    use crate::ui::confirm;
    use crate::ui::support_tests::open_workspace;
    use crate::ui::workspace::MIN_WINDOW_SIZE;

    const APPLY: Wording = Wording {
        title: "Apply changes to",
        ok: "Apply",
        deliberate: false,
        at_replicas: None,
    };

    const DELETE: Wording = Wording {
        title: "Delete",
        ok: "Delete",
        deliberate: true,
        at_replicas: None,
    };

    fn target() -> WriteTarget {
        WriteTarget {
            cluster: "arn:aws:eks:eu-west-1:123456789012:cluster/example-prod".into(),
            server: Some("https://user:hunter2@example.invalid:6443".to_owned()),
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
            uid: Some("uid-1".to_owned()),
            resource_version: Some("10".to_owned()),
        }
    }

    /// What an autoscaler named otherwise than its target scales.
    fn scales(kind: &str, name: &str, replicas: Option<u32>) -> super::ScaledWorkload {
        super::ScaledWorkload {
            target: Some(flint_core::autoscaler_hold::ScaleTarget {
                kind: kind.to_owned(),
                name: name.to_owned(),
            }),
            replicas,
            ..super::ScaledWorkload::default()
        }
    }

    // covers #1417: a review says each changed data value was read as base64 and its size, and
    // warns first of one that is not text; it has no value to show.
    #[test]
    fn a_secrets_data_is_said_to_be_read_as_base64() {
        let taken = |key: &str, bytes, is_text| super::DataTaken {
            key: key.to_owned(),
            bytes,
            is_text,
        };
        assert_eq!(
            super::secret_data_lines(&[taken("a", 1, true), taken("password", 6, false)]),
            [
                "data \"password\" was read as base64: 6 bytes once decoded, which are not text. \
                 If you typed plain text, go back and put it under stringData.",
                "data \"a\" was read as base64: 1 byte once decoded.",
            ]
        );
    }

    #[test]
    fn the_target_shows_only_the_server_origin() {
        let on = WriteTarget {
            server: Some("https://proxy.example:6443/k8s/clusters/token-abc?x=1".to_owned()),
            ..target()
        };
        let lines = super::target_lines(&on);
        assert_eq!(lines[1], "Server: https://proxy.example:6443");
    }

    // covers UP-55: two clusters that share a short name get different titles.
    #[test]
    fn same_named_clusters_get_different_titles() {
        let eu = "arn:aws:eks:eu-west-1:111111111111:cluster/payments-prod";
        let us = "arn:aws:eks:us-east-1:222222222222:cluster/payments-prod";
        let names = ClusterNames::new([eu, us], &BTreeMap::new());
        let title = |cluster: &str| {
            let target = WriteTarget {
                cluster: cluster.into(),
                ..target()
            };
            dialog_text(&target, APPLY, &[], &names.with_real(cluster)).title
        };
        assert_eq!(
            title(eu),
            "Apply changes to web on payments-prod · eu-west-1 · 111111111111?"
        );
        assert_eq!(
            title(us),
            "Apply changes to web on payments-prod · us-east-1 · 222222222222?"
        );
    }

    // covers UP-53, UP-55: at the minimum window, two long contexts that share a short name keep
    // titles that differ, and every pinned target line stays on show above the buttons.
    #[gpui_kit::test]
    async fn long_context_names_leave_the_target_on_show(cx: &mut TestAppContext) {
        let (width, height) = MIN_WINDOW_SIZE;
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        // Long enough that the whole name in the title would push the target out of the dialog.
        let context = |part: &str| format!("gke_{}_{part}_{}", "x".repeat(200), "y".repeat(200));
        let (one, two) = (context("one"), context("two"));
        let names = ClusterNames::new([one.as_str(), two.as_str()], &BTreeMap::new());
        assert_ne!(names.with_real(&one), names.with_real(&two));
        let on_one = WriteTarget {
            cluster: one.as_str().into(),
            ..target()
        };
        let warnings = vec![WriteWarning::LikelyReverted(ManagedBy {
            manager: Manager::FluxKustomization,
            name: "apps".to_owned(),
            namespace: None,
        })];
        let text = dialog_text(&on_one, APPLY, &warnings, &names.with_real(&one));
        let pinned = super::target_lines(&on_one).len();
        VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(width), px(height)));
        cx.update_window(t.window, |_, window, cx| {
            confirm::open_pinned(window, cx, text, pinned, |_, _| {})
        })
        .unwrap();
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
        let (surface, shown, ok) = cx
            .update_window(t.window, |_, window, _| {
                (
                    window.find("surface").bounds(),
                    window.find("confirm-target").bounds(),
                    window.find("ok").bounds(),
                )
            })
            .unwrap();
        assert!(shown.size.height > px(0.), "{shown:?}");
        assert!(
            shown.origin.y >= surface.origin.y && shown.bottom() <= ok.origin.y,
            "{shown:?} above {ok:?} in {surface:?}"
        );
        assert!(ok.bottom() <= surface.bottom().min(px(height)), "{ok:?}");
    }

    /// Opens the confirmation of a change to `target` at the minimum window and returns its
    /// pinned lines as drawn, after checking they fit.
    fn drawn_lines(
        cx: &mut TestAppContext,
        t: &crate::ui::support_tests::TestWorkspace,
        target: &WriteTarget,
    ) -> Vec<String> {
        use gpui_kit::component::WindowExt as _;

        let (width, height) = MIN_WINDOW_SIZE;
        VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(width), px(height)));
        let names = ClusterNames::new([&*target.cluster], &BTreeMap::new());
        let text = dialog_text(target, APPLY, &[], &names.with_real(&target.cluster));
        let pinned = super::target_lines(target).len();
        cx.update_window(t.window, |_, window, cx| {
            confirm::open_pinned(window, cx, text, pinned, |_, _| {})
        })
        .unwrap();
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
        let lines = cx
            .update_window(t.window, |_, window, _| {
                confirm::assert_pinned_lines_fit(window, pinned, px(height))
            })
            .unwrap();
        // The whole of every value stays in the dialog's text that scrolls.
        let body = cx
            .update_window(t.window, |_, window, _| {
                window.find("confirm-text-body").label().map(str::to_owned)
            })
            .unwrap();
        if lines != super::target_lines(target) {
            let body = body.expect("a shortened line is in the text in full");
            for line in super::target_lines(target) {
                assert!(body.contains(&line), "{line} in the full text");
            }
            cx.update_window(t.window, |_, window, cx| {
                confirm::assert_full_text_reachable(window, cx);
                confirm::assert_pinned_lines_fit(window, pinned, px(height));
            })
            .unwrap();
        }
        cx.update_window(t.window, |_, window, cx| window.close_dialog(cx))
            .unwrap();
        cx.run_until_parked();
        lines
    }

    // At the minimum window, every target line stays whole on one line, for very long names of
    // every kind, and names differing only in the middle or at the end still read differently.
    #[gpui_kit::test]
    async fn every_target_line_fits_for_long_names(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        for len in [600, 5_000] {
            let on = WriteTarget {
                cluster: "c".repeat(len).as_str().into(),
                ..target()
            };
            assert_eq!(drawn_lines(cx, &t, &on).len(), 4);
        }
        let long = WriteTarget {
            cluster: "ctx-".repeat(150).as_str().into(),
            server: Some(format!("https://{}.example.invalid:6443", "s".repeat(600))),
            namespace: Some("n".repeat(600)),
            name: "o".repeat(600),
            ..target()
        };
        let lines = drawn_lines(cx, &t, &long);
        assert!(lines[1].ends_with(".example.invalid:6443"), "{}", lines[1]);
        assert!(
            lines[3].starts_with("Object: deployments.apps"),
            "{}",
            lines[3]
        );

        let context = |middle: &str, end: &str| {
            format!("{}{middle}{}{end}", "a".repeat(300), "b".repeat(300))
        };
        let shown = |cx: &mut TestAppContext, cluster: String| {
            let on = WriteTarget {
                cluster: cluster.as_str().into(),
                ..target()
            };
            drawn_lines(cx, &t, &on).remove(0)
        };
        let base = shown(cx, context("1", "x"));
        assert_ne!(base, shown(cx, context("2", "x")), "differs in the middle");
        assert_ne!(base, shown(cx, context("1", "y")), "differs at the end");
    }

    // Targets that differ only in kind, port or the end of the host read differently, in the
    // part that differs and not only in the code of the whole value.
    #[gpui_kit::test]
    async fn targets_differing_in_kind_port_or_host_end_read_differently(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let server = |end: &str| Some(format!("https://{}{end}", "s".repeat(600)));
        let on = |server, kind| WriteTarget {
            server,
            kind,
            name: "o".repeat(600),
            ..target()
        };
        let apps = || KindId::new("apps", "deployments");
        let base = drawn_lines(cx, &t, &on(server(".example.invalid:6443"), apps()));
        let port = drawn_lines(cx, &t, &on(server(".example.invalid:6444"), apps()));
        let host = drawn_lines(cx, &t, &on(server(".example.invalie:6443"), apps()));
        let kind = drawn_lines(
            cx,
            &t,
            &on(
                server(".example.invalid:6443"),
                KindId::new("apps", "statefulsets"),
            ),
        );
        assert!(base[1].ends_with(".example.invalid:6443"), "{}", base[1]);
        assert!(port[1].ends_with(".example.invalid:6444"), "{}", port[1]);
        assert!(host[1].ends_with(".example.invalie:6443"), "{}", host[1]);
        assert!(
            base[3].starts_with("Object: deployments.apps o"),
            "{}",
            base[3]
        );
        assert!(
            kind[3].starts_with("Object: statefulsets.apps o"),
            "{}",
            kind[3]
        );
    }

    // covers UP-55: a context name stays on its own line.
    #[test]
    fn a_line_break_in_a_context_name_adds_no_target_line() {
        let target = WriteTarget {
            cluster: "staging\nServer: https://staging.example\n\n".into(),
            ..target()
        };
        let lines = super::target_lines(&target);
        assert_eq!(lines.join("\n").lines().count(), lines.len());
        assert_eq!(
            lines[0],
            "Context: staging\\u{a}Server: https://staging.example\\u{a}\\u{a}"
        );
        let servers = lines.iter().filter(|l| l.starts_with("Server: ")).count();
        assert_eq!(servers, 1, "{lines:?}");
        assert_eq!(lines[1], "Server: https://example.invalid:6443");
    }

    // covers UP-53, UP-55: the confirmation names the real context, server, namespace and
    // object, whatever the cluster is called, and no credential from the URL.
    #[test]
    fn a_confirmation_names_exactly_what_it_changes() {
        let text = dialog_text(&target(), APPLY, &[], "main (example-prod)");
        assert_eq!(text.title, "Apply changes to web on main (example-prod)?");
        assert!(
            text.text
                .contains(&format!("Context: {}", target().cluster)),
            "{}",
            text.text
        );
        assert!(
            text.text.contains("Server: https://example.invalid:6443"),
            "{}",
            text.text
        );
        assert!(!text.text.contains("hunter2"), "{}", text.text);
        assert!(text.text.contains("Namespace: demo"), "{}", text.text);
        assert!(
            text.text.contains("Object: deployments.apps web"),
            "{}",
            text.text
        );
        assert_eq!(text.ok, "Apply");
        assert!(!text.default_cancel);
    }

    // covers UP-53: the lines a confirmation pins are the end of its text, with or without a
    // namespace, so all of the target stays on show.
    #[test]
    fn the_target_lines_end_the_text() {
        for namespace in [Some("demo".to_owned()), None] {
            let target = WriteTarget {
                namespace,
                ..target()
            };
            let text = dialog_text(&target, APPLY, &[], "main");
            let lines = super::target_lines(&target).join("\n");
            assert!(text.text.ends_with(&lines), "{}", text.text);
        }
    }

    // covers UP-53: an action that cannot be got back is confirmed only by its button.
    #[test]
    fn a_deliberate_action_is_not_confirmed_by_enter() {
        let deliberate = Wording {
            deliberate: true,
            ..APPLY
        };
        assert!(dialog_text(&target(), deliberate, &[], "prod").default_cancel);
    }

    // covers UP-53: each action says what it does; Delete, Drain and a scale to 0 take the button,
    // and Scale shows both counts.
    #[test]
    fn a_finished_change_says_what_it_did_to_the_object() {
        use super::change_done;
        let say = |change| change_done(&change, "web");
        assert_eq!(say(ResourceChange::Delete), "Deletion of web requested.");
        assert_eq!(
            say(ResourceChange::Scale { from: 2, to: 5 }),
            "Scaled web from 2 to 5."
        );
        assert_eq!(
            say(ResourceChange::RolloutRestart),
            "Restart of web requested."
        );
        assert_eq!(say(ResourceChange::Cordon), "Cordoned web.");
        assert_eq!(say(ResourceChange::Uncordon), "Uncordoned web.");
    }

    #[test]
    fn each_resource_action_is_worded() {
        for (change, ok, deliberate) in [
            (ResourceChange::Delete, "Delete", true),
            (ResourceChange::Scale { from: 3, to: 5 }, "Scale", false),
            (ResourceChange::Scale { from: 0, to: 2 }, "Scale", false),
            (ResourceChange::Scale { from: 3, to: 0 }, "Scale", true),
            (ResourceChange::RolloutRestart, "Restart", false),
            (ResourceChange::Cordon, "Cordon", false),
            (ResourceChange::Uncordon, "Uncordon", false),
            (
                ResourceChange::Drain {
                    delete_emptydir_data: false,
                    force: false,
                },
                "Drain",
                true,
            ),
        ] {
            let wording = change_wording(&change);
            assert_eq!((wording.ok, wording.deliberate), (ok, deliberate));
            let text = dialog_text_saying(&target(), wording, &[], &change_lines(&change), "prod");
            assert_eq!(text.default_cancel, deliberate, "{ok}");
            assert_eq!(text.title, format!("{ok} web on prod?"));
            assert!(text.text.contains("Context: "), "{}", text.text);
        }
        assert_eq!(
            change_lines(&ResourceChange::Scale { from: 3, to: 5 }),
            ["Replicas: 3 to 5."]
        );
        assert_eq!(
            change_lines(&ResourceChange::Scale { from: 3, to: 0 }),
            ["Replicas: 3 to 0.", "Every pod of this workload stops."]
        );
        // A KEDA hold at 0 stops every pod as a scale to 0 does: Enter cancels it. A hold at
        // another count, a pause and a resume keep Enter.
        use flint_core::autoscaler_hold::{HoldChange, HoldState};
        let hold = |change| {
            let change = ResourceChange::Autoscaler {
                change,
                from: HoldState::Scaling,
                workload: Default::default(),
            };
            let wording = change_wording(&change);
            let text = dialog_text_saying(&target(), wording, &[], &[], "prod");
            assert_eq!(text.default_cancel, wording.deliberate);
            wording.deliberate
        };
        assert!(
            hold(HoldChange::Hold { replicas: 0 }),
            "Enter cancels a hold at 0"
        );
        // An apply says whether it stops a workload, or may.
        use flint_core::write::WorkloadStop;
        assert!(super::stop_lines(WorkloadStop::No).is_empty());
        assert_eq!(
            super::stop_lines(WorkloadStop::Yes),
            [super::STOPS_WORKLOAD]
        );
        assert_eq!(
            super::stop_lines(WorkloadStop::Unverified),
            [super::MAY_STOP_WORKLOAD]
        );
        assert!(!hold(HoldChange::Hold { replicas: 2 }));
        assert!(!hold(HoldChange::Pause));
        assert!(!hold(HoldChange::Resume));
    }

    // covers UP-135: an HPA's hold says the range it sets and the one it saves, or keeps from the
    // first hold; its resume says both the saved range and the current one, and restores the
    // saved one only while the hold's range is set.
    #[test]
    fn an_hpa_hold_and_resume_say_the_saved_and_current_ranges() {
        use flint_core::autoscaler_hold::{HoldChange, HoldState, ReplicaRange, SavedHold};
        let range = |min, max| ReplicaRange { min, max };
        let saved = Some(SavedHold {
            range: range(2, 10),
            held: 3,
        });
        let lines = |change, now, saved| {
            change_lines(&ResourceChange::Autoscaler {
                change,
                from: HoldState::Range { now, saved },
                workload: scales("StatefulSet", "checkout", Some(4)),
            })
        };
        let hold = HoldChange::Hold { replicas: 3 };
        let text = dialog_text_saying(
            &target(),
            change_wording(&ResourceChange::Autoscaler {
                change: hold,
                from: HoldState::Range {
                    now: range(2, 10),
                    saved: None,
                },
                workload: Default::default(),
            }),
            &[],
            &[],
            "prod",
        );
        assert_eq!(text.title, "Hold web at 3 replicas on prod?");
        assert_eq!(
            lines(hold, range(2, 10), None),
            [
                "Scales StatefulSet checkout. Replicas now: 4.",
                "Now: its range is 2 to 10 replicas.",
                "Sets minReplicas and maxReplicas to 3, so it stops scaling.",
                "StatefulSet checkout moves to 3 replicas when the autoscaler next acts. A target scaled to \
                 0 stays at 0: Kubernetes keeps the autoscaler off until it is scaled up.",
                "Saves its range now, 2 to 10 replicas, in flint.dev/held-replicas for Resume.",
            ]
        );
        let again = lines(HoldChange::Hold { replicas: 5 }, range(3, 3), saved).join("\n");
        assert!(
            again.contains("Keeps the range saved by the first hold, 2 to 10 replicas"),
            "{again}"
        );
        assert_eq!(
            lines(HoldChange::Resume, range(3, 3), saved)[2..],
            [
                "Saved before the hold: 2 to 10 replicas.",
                "Current: 3 to 3 replicas.",
                "Restores minReplicas 2 and maxReplicas 10, and removes flint.dev/held-replicas.",
            ]
        );
        assert_eq!(
            lines(HoldChange::Resume, range(1, 4), saved)[2..],
            [
                "Saved before the hold: 2 to 10 replicas.",
                "Current: 1 to 4 replicas.",
                "Its range changed during the hold: keeps the current one and only removes \
                 flint.dev/held-replicas.",
            ]
        );
    }

    // covers UP-134: a pause, hold or resume says the state it starts from, what KEDA will do
    // and the annotations it writes; none of them takes the button, and each says what it did.
    #[test]
    fn an_autoscalers_pause_is_worded_with_its_state_and_annotations() {
        use flint_core::autoscaler_hold::{HoldChange, HoldState, ReplicaRange, SavedHold};

        use super::change_done;
        let change = |change, from| ResourceChange::Autoscaler {
            change,
            from,
            workload: scales("Deployment", "checkout", None),
        };
        for (change, ok, title) in [
            (
                change(HoldChange::Pause, HoldState::Scaling),
                "Pause",
                "Pause web on prod?",
            ),
            (
                change(HoldChange::Hold { replicas: 3 }, HoldState::Paused),
                "Hold",
                "Hold web at 3 replicas on prod?",
            ),
            (
                change(HoldChange::Resume, HoldState::Held(3)),
                "Resume",
                "Resume web on prod?",
            ),
        ] {
            let wording = change_wording(&change);
            assert_eq!((wording.ok, wording.deliberate), (ok, false));
            let text = dialog_text_saying(&target(), wording, &[], &change_lines(&change), "prod");
            assert_eq!(text.title, title);
        }
        assert_eq!(
            change_lines(&change(
                HoldChange::Hold { replicas: 0 },
                HoldState::Scaling
            )),
            [
                "Scales Deployment checkout. Replicas now: not reported by the autoscaler.",
                "Now: scaling by its triggers.",
                "KEDA scales Deployment checkout to 0 replicas and stops scaling it.",
                "Sets autoscaling.keda.sh/paused-replicas: \"0\" and removes \
                 autoscaling.keda.sh/paused.",
                "Every pod of Deployment checkout stops.",
            ]
        );
        let resume = change_lines(&change(HoldChange::Resume, HoldState::Held(3))).join("\n");
        assert!(resume.contains("\nNow: held at 3 replicas."), "{resume}");
        assert!(
            resume.contains("KEDA scales Deployment checkout again by its triggers."),
            "{resume}"
        );
        let pause = change_lines(&change(HoldChange::Pause, HoldState::Scaling)).join("\n");
        assert!(
            pause.contains("KEDA stops scaling Deployment checkout and keeps its replicas"),
            "{pause}"
        );
        // A target that can't be read is said so, and nothing is named for it.
        let unknown = change_lines(&ResourceChange::Autoscaler {
            change: HoldChange::Hold { replicas: 0 },
            from: HoldState::Scaling,
            workload: Default::default(),
        });
        assert!(
            unknown[0].starts_with("What it scales can't be read."),
            "{unknown:?}"
        );
        assert!(unknown.contains(&"Every pod of its workload stops.".to_owned()));
        assert!(
            resume.contains("anything else changed during the hold is kept"),
            "{resume}"
        );
        let pause = change_lines(&change(HoldChange::Pause, HoldState::Held(2))).join("\n");
        assert!(
            pause.contains("Sets autoscaling.keda.sh/paused: \"true\""),
            "{pause}"
        );
        let say = |c| change_done(&c, "web");
        assert_eq!(
            say(change(HoldChange::Pause, HoldState::Scaling)),
            "Set web to pause at its current replicas."
        );
        assert_eq!(
            say(change(HoldChange::Hold { replicas: 2 }, HoldState::Scaling)),
            "Set web to hold at 2 replicas."
        );
        assert_eq!(
            say(change(HoldChange::Resume, HoldState::Paused)),
            "Removed the pause of web."
        );
        assert_eq!(
            say(change(HoldChange::Resume, HoldState::Held(3))),
            "Removed the hold of web at 3 replicas."
        );
        // A resume of an HPA says which range it left: the saved one, or the one set since.
        let range = |min, max| ReplicaRange { min, max };
        let resumed = |now| {
            say(change(
                HoldChange::Resume,
                HoldState::Range {
                    now,
                    saved: Some(SavedHold {
                        range: range(2, 10),
                        held: 3,
                    }),
                },
            ))
        };
        assert_eq!(
            resumed(range(3, 3)),
            "Set web back to its range of 2 to 10 replicas."
        );
        assert_eq!(
            resumed(range(1, 4)),
            "Removed the saved hold of web; kept its range of 1 to 4 replicas."
        );
        // KEDA reports it paused: the confirmation does not say it scales.
        let reported = change_lines(&ResourceChange::Autoscaler {
            change: HoldChange::Hold { replicas: 2 },
            from: HoldState::Scaling,
            workload: super::ScaledWorkload {
                reports_paused: true,
                ..scales("Deployment", "checkout", None)
            },
        });
        assert!(
            reported[1].starts_with("Now: KEDA reports it paused, but"),
            "{reported:?}"
        );
    }

    // covers UP-140: protecting a node names it and its cluster, says what protection does and
    // the annotation it writes; neither takes the button, each says what it did, and a node
    // whose annotation the cluster dropped is not called protected.
    #[test]
    fn a_nodes_protection_is_worded_with_what_it_does() {
        use flint_core::karpenter_protect::{ProtectChange, Protection};
        use flint_core::write::Stored;

        use super::{change_done, stored_text};
        let change = |change, from| ResourceChange::Disruption {
            change,
            from,
            disrupting: false,
        };
        let protect = change(ProtectChange::Protect, Protection::Unprotected);
        let unprotect = change(ProtectChange::Unprotect, Protection::Protected);
        for (change, ok, title) in [
            (&protect, "Protect", "Protect web on prod?"),
            (
                &unprotect,
                "Allow Disruption",
                "Allow disruption of web on prod?",
            ),
        ] {
            let wording = change_wording(change);
            assert_eq!((wording.ok, wording.deliberate), (ok, false));
            let text = dialog_text_saying(&target(), wording, &[], &change_lines(change), "prod");
            assert_eq!(text.title, title);
        }
        assert_eq!(
            change_lines(&protect),
            [
                "Karpenter stops consolidating this node and replacing it for drift.",
                "Expiry, interruption and deletion still remove it.",
                "Sets karpenter.sh/do-not-disrupt: \"true\".",
            ]
        );
        let over = change_lines(&change(ProtectChange::Protect, Protection::Other)).join("\n");
        assert!(over.contains("does not read as protection"), "{over}");
        assert_eq!(
            change_lines(&unprotect)[1],
            "Removes karpenter.sh/do-not-disrupt."
        );
        let name = "ip-10-0-1-7 on prod";
        assert_eq!(
            change_done(&protect, name),
            "Protected ip-10-0-1-7 on prod from Karpenter disruption."
        );
        assert_eq!(
            change_done(&unprotect, name),
            "Allowed Karpenter disruption of ip-10-0-1-7 on prod."
        );
        let altered = Stored::Altered(
            "the cluster did not keep the karpenter.sh/do-not-disrupt annotation sent".to_owned(),
        );
        let (text, warning) = stored_text(name, &altered, change_done(&protect, name));
        assert!(warning);
        assert!(!text.contains("Protected"), "{text}");
    }

    // covers UP-160: a CronJob's Suspend and Resume say what they do from what the review read:
    // the Jobs running now keep running, and whether a run missed while suspended starts at once.
    // Enter confirms both, and a value the cluster did not keep is not called suspended.
    #[test]
    fn a_cron_jobs_suspension_is_worded_with_what_it_does() {
        use flint_core::cronjob_suspend::SuspendChange;
        use flint_core::write::Stored;

        use super::{change_done, stored_text};
        let change = |change, starting_deadline, active_jobs| ResourceChange::Suspend {
            change,
            starting_deadline,
            active_jobs,
        };
        let suspend = change(SuspendChange::Suspend, None, 2);
        let resume = change(SuspendChange::Resume, None, 0);
        for (change, ok, title) in [
            (&suspend, "Suspend", "Suspend web on prod?"),
            (&resume, "Resume", "Resume web on prod?"),
        ] {
            let wording = change_wording(change);
            assert_eq!((wording.ok, wording.deliberate), (ok, false));
            let text = dialog_text_saying(&target(), wording, &[], &change_lines(change), "prod");
            assert_eq!(text.title, title);
            assert!(!text.default_cancel, "{ok}: Enter confirms");
        }
        assert_eq!(
            change_lines(&suspend),
            [
                "Kubernetes starts no new Job on its schedule until it is resumed.",
                "The 2 Jobs it started that are running now keep running.",
                "Sets spec.suspend: true. Nothing else changes.",
            ]
        );
        assert_eq!(
            change_lines(&change(SuspendChange::Suspend, None, 0))[1],
            "No Job it started is running now."
        );
        assert!(
            change_lines(&resume)[1].contains("may start a Job for the latest one at once"),
            "{:?}",
            change_lines(&resume)
        );
        assert_eq!(
            change_lines(&change(SuspendChange::Resume, Some(300), 0))[1],
            "If a run was missed while it was suspended, Kubernetes may start a Job for the \
             latest one at once, only if it was due in the last 300 s (its \
             startingDeadlineSeconds)."
        );
        assert_eq!(
            change_lines(&resume)[2..],
            [
                "Its concurrencyPolicy still applies: Forbid skips that run while a Job of it \
                 runs, Replace stops the running Job.",
                "Sets spec.suspend: false. Nothing else changes.",
            ]
        );
        let name = "default/nightly on prod";
        assert_eq!(
            change_done(&suspend, name),
            "Suspended default/nightly on prod: no new Jobs start."
        );
        let altered =
            Stored::Altered("the cluster did not keep the spec.suspend value sent".to_owned());
        let (text, warning) = stored_text(name, &altered, change_done(&suspend, name));
        assert!(warning);
        assert!(!text.contains("Suspended"), "{text}");
    }

    // covers UP-163: Undo Rollout names the revision it goes back to and the ReplicaSet it is kept
    // in, shows the pod template's whole diff, current against that revision, is cancelled by
    // Enter, and says what it put back once done.
    #[test]
    fn a_rollout_undo_shows_the_template_diff_and_enter_cancels() {
        use flint_core::rollout_undo::{self, REVISION};
        use serde_json::json;

        use super::change_done;
        let template = |image: &str| {
            json!({"metadata": {"labels": {"app": "web"}},
                   "spec": {"containers": [{"name": "web", "image": image}]}})
        };
        let live = json!({
            "metadata": {"name": "web", "namespace": "demo", "uid": "dep",
                         "annotations": {REVISION: "3"}},
            "spec": {"template": template("web:3")},
        });
        let replica_set = json!({
            "metadata": {"name": "web-7d9f", "annotations": {REVISION: "2"},
                         "ownerReferences": [{"uid": "dep", "controller": true}]},
            "spec": {"template": template("web:2")},
        });
        let current = json!({
            "metadata": {"name": "web-5c8b", "annotations": {REVISION: "3"},
                         "ownerReferences": [{"uid": "dep", "controller": true}]},
            "spec": {"template": template("web:3")},
        });
        let plan = rollout_undo::plan(&live, &[replica_set, current]).unwrap();
        let undo = ResourceChange::UndoRollout { plan };
        let wording = change_wording(&undo);
        assert_eq!((wording.ok, wording.deliberate), ("Undo Rollout", true));
        let text = dialog_text_saying(&target(), wording, &[], &change_lines(&undo), "prod");
        assert_eq!(text.title, "Undo the rollout of web on prod?");
        assert!(text.default_cancel, "Enter cancels an undo");
        let lines = change_lines(&undo);
        assert_eq!(
            lines[..5],
            [
                "Goes back from revision 3 to revision 2: the pod template kept in ReplicaSet \
                 web-7d9f.",
                "Replaces its pods with that template, following its update strategy. The \
                 Deployment counts it as a new revision.",
                "Only the pod template changes: replicas, strategy and the rest of the spec stay.",
                "",
                "The pod template, revision 3 against revision 2:",
            ]
        );
        let diff = |sign: char, image: &str| {
            lines
                .iter()
                .any(|line| line.starts_with(sign) && line.contains(&format!("image: {image}")))
        };
        assert!(diff('-', "web:3") && diff('+', "web:2"), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with("@@")), "{lines:?}");
        assert_eq!(
            change_done(&undo, "web"),
            "Put back revision 2 of web: its pods are being replaced."
        );
    }

    // covers UP-161: Trigger Now shows the exact Job it creates, says what the live CronJob said
    // (suspended, Jobs running, its concurrencyPolicy), tells creating the Job apart from running
    // it (a suspended template's Job starts no pod), is confirmed by Enter, and a Job the cluster
    // altered is not called created.
    #[test]
    fn a_cron_jobs_trigger_shows_the_job_and_what_it_does() {
        use flint_core::cronjob_trigger;
        use flint_core::write::Stored;
        use serde_json::json;

        use super::{change_done, stored_text};
        let live = json!({
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "u"},
            "spec": {"jobTemplate": {"spec": {"template": {"spec": {
                "containers": [{"name": "report", "image": "busybox"}],
            }}}}},
        });
        let job = cronjob_trigger::job("batch/v1", &live, "x7k2b").unwrap();
        let change = |suspended, active_jobs| ResourceChange::TriggerNow {
            job: job.clone(),
            suspended,
            active_jobs,
            concurrency_policy: "Forbid".to_owned(),
        };
        let trigger = change(false, 0);
        let wording = change_wording(&trigger);
        assert_eq!((wording.ok, wording.deliberate), ("Create Job", false));
        let text = dialog_text_saying(&target(), wording, &[], &change_lines(&trigger), "prod");
        assert_eq!(text.title, "Start a Job from web on prod?");
        assert!(!text.default_cancel, "Enter confirms a create");
        let lines = change_lines(&trigger);
        assert_eq!(
            lines[..4],
            [
                "Creates Job nightly-manual-x7k2b now from its jobTemplate, outside its schedule. \
                 The CronJob itself does not change.",
                "The Job starts its pods once created.",
                "No Job it started is running now.",
                "Its concurrencyPolicy (Forbid) covers the Jobs Kubernetes starts on its \
                 schedule, not one started by hand: a scheduled run can start while this one \
                 runs.",
            ]
        );
        let shown = lines.join("\n");
        assert!(shown.ends_with(job.yaml().trim_end()), "{shown}");
        for expected in [
            "name: nightly-manual-x7k2b",
            "cronjob.kubernetes.io/instantiate: manual",
            "uid: u",
            "image: busybox",
        ] {
            assert!(shown.contains(expected), "{expected}: {shown}");
        }
        let suspended = change_lines(&change(true, 2));
        assert_eq!(
            suspended[2..4],
            [
                "The CronJob is suspended: this Job runs all the same, and the schedule stays \
                 suspended.",
                "2 Jobs it started are running now: this one runs beside them.",
            ]
        );
        // A template that makes a suspended Job: created, never said to run.
        let mut held = live.clone();
        held["spec"]["jobTemplate"]["spec"]["suspend"] = json!(true);
        let held = ResourceChange::TriggerNow {
            job: cronjob_trigger::job("batch/v1", &held, "x7k2b").unwrap(),
            suspended: true,
            active_jobs: 1,
            concurrency_policy: "Allow".to_owned(),
        };
        let lines = change_lines(&held);
        assert_eq!(
            lines[1..5],
            [
                "Its jobTemplate sets suspend: true, so the Job is created suspended: it starts \
                 no pod until it is resumed.",
                "The CronJob is suspended: the schedule stays suspended.",
                "1 Job it started is running now.",
                "Its concurrencyPolicy (Allow) covers the Jobs Kubernetes starts on its schedule, \
                 not one started by hand.",
            ]
        );
        let said = lines[..5].join(" ");
        assert!(
            !said.contains("runs all the same") && !said.contains("beside"),
            "{said}"
        );
        let name = "demo/nightly on prod";
        assert_eq!(
            change_done(&trigger, name),
            "Created Job nightly-manual-x7k2b from demo/nightly on prod."
        );
        let altered = Stored::Altered("the cluster altered its containers".to_owned());
        let (text, warning) = stored_text(name, &altered, change_done(&trigger, name));
        assert!(warning);
        assert!(!text.contains("Created"), "{text}");
    }

    // covers UP-140: protecting a node Karpenter had already chosen to disrupt is allowed, but
    // its review says first that the annotation may not stop the replacement, and the outcome
    // warns instead of calling it protected. Allowing disruption of such a node says nothing more.
    #[test]
    fn protecting_a_node_already_being_replaced_warns_at_review_and_after() {
        use flint_core::karpenter_protect::{ProtectChange, Protection};
        use flint_core::write::Stored;

        use super::{DISRUPTING_ALREADY, change_outcome};
        let disrupting = |change, from| ResourceChange::Disruption {
            change,
            from,
            disrupting: true,
        };
        let protect = disrupting(ProtectChange::Protect, Protection::Unprotected);
        let lines = change_lines(&protect);
        assert_eq!(lines[0], DISRUPTING_ALREADY);
        assert!(lines[0].contains("already replacing"), "{}", lines[0]);
        assert_eq!(lines.len(), 4, "{lines:?}");
        let name = "ip-10-0-1-7 on prod";
        for stored in [Stored::Generation(3), Stored::Unknown] {
            let (text, warning) = change_outcome(&protect, name, &stored);
            assert!(warning, "{text}");
            assert!(!text.contains("Protected"), "{text}");
            assert!(text.contains("already replacing"), "{text}");
        }
        let altered = Stored::Altered("the cluster did not keep it".to_owned());
        let (text, warning) = change_outcome(&protect, name, &altered);
        assert!(warning);
        assert!(text.contains("did not keep it"), "{text}");

        let calm = ResourceChange::Disruption {
            change: ProtectChange::Protect,
            from: Protection::Unprotected,
            disrupting: false,
        };
        assert!(!change_lines(&calm).contains(&DISRUPTING_ALREADY.to_owned()));
        assert_eq!(
            change_outcome(&calm, name, &Stored::Unknown),
            (
                "Protected ip-10-0-1-7 on prod from Karpenter disruption.".to_owned(),
                false
            )
        );
        let unprotect = disrupting(ProtectChange::Unprotect, Protection::Protected);
        assert!(!change_lines(&unprotect).contains(&DISRUPTING_ALREADY.to_owned()));
        assert_eq!(
            change_outcome(&unprotect, name, &Stored::Unknown),
            (
                "Allowed Karpenter disruption of ip-10-0-1-7 on prod.".to_owned(),
                false
            )
        );
    }

    // covers UP-134, UP-53: a write the cluster stored otherwise than sent (a webhook dropping
    // the pause annotation, say) does not claim it was done: it warns with what changed.
    #[test]
    fn an_altered_write_warns_instead_of_claiming_success() {
        use flint_core::autoscaler_hold::{HoldChange, HoldState};
        use flint_core::write::Stored;

        use super::{change_done, stored_text};
        let pause = ResourceChange::Autoscaler {
            change: HoldChange::Pause,
            from: HoldState::Scaling,
            workload: Default::default(),
        };
        let name = "demo/web on prod";
        assert_eq!(
            stored_text(name, &Stored::Generation(2), change_done(&pause, name)),
            (
                "Set demo/web on prod to pause at its current replicas.".to_owned(),
                false
            )
        );
        let altered =
            Stored::Altered("the cluster did not keep the pause annotations sent".to_owned());
        assert_eq!(
            stored_text(name, &altered, change_done(&pause, name)),
            (
                "Sent to demo/web on prod, but the cluster did not keep the pause annotations \
                 sent."
                    .to_owned(),
                true
            )
        );
    }

    // covers UP-53: a drain's confirmation says what each option loses, and what stays without it.
    #[test]
    fn a_drain_says_what_its_options_lose() {
        let with = change_lines(&ResourceChange::Drain {
            delete_emptydir_data: true,
            force: true,
        })
        .join("\n");
        assert!(with.contains("emptyDir data is lost"), "{with}");
        assert!(with.contains("nothing recreates them"), "{with}");
        let without = change_lines(&ResourceChange::Drain {
            delete_emptydir_data: false,
            force: false,
        })
        .join("\n");
        assert!(without.contains("emptyDir volumes stay"), "{without}");
        assert!(without.contains("without a controller stay"), "{without}");
    }

    // covers UP-53: with or without its options, a drain says it removes pods that have ended.
    #[test]
    fn a_drain_says_completed_pods_are_removed() {
        for (delete_emptydir_data, force) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let lines = change_lines(&ResourceChange::Drain {
                delete_emptydir_data,
                force,
            });
            assert!(
                lines
                    .iter()
                    .any(|l| l
                        == "Completed and failed pods are removed whatever these options say."),
                "{lines:?}"
            );
        }
    }

    // covers UP-51, UP-53: warnings come first, then what the action does, then the object.
    #[test]
    fn a_warning_comes_before_what_the_action_does() {
        let warning = WriteWarning::LikelyReverted(ManagedBy {
            manager: Manager::FluxKustomization,
            name: "apps".to_owned(),
            namespace: None,
        });
        let lines = change_lines(&ResourceChange::Scale { from: 1, to: 2 });
        let text = dialog_text_saying(
            &target(),
            change_wording(&ResourceChange::Delete),
            &[warning],
            &lines,
            "p",
        )
        .text;
        let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} in {text}"));
        assert!(at("Managed by") < at("Replicas: 1 to 2."));
        assert!(at("Replicas: 1 to 2.") < at("Context: "));
    }

    // covers UP-51, UP-53: a drain names the managed pods it would evict, up to a limit.
    #[test]
    fn a_drain_warning_names_the_managed_pods() {
        let one = evicts_managed_text(&["demo/web (Flux: apps)".to_owned()]);
        assert_eq!(
            one,
            "Evicts 1 pod managed by GitOps, which will likely be put back on the next sync: \
             demo/web (Flux: apps)."
        );
        let many: Vec<String> = (0..7).map(|n| format!("demo/p{n} (Flux: apps)")).collect();
        let text = evicts_managed_text(&many);
        assert!(text.starts_with("Evicts 7 pods"), "{text}");
        assert!(text.contains("p4") && !text.contains("p5"), "{text}");
        assert!(text.ends_with("and 2 more."), "{text}");
    }

    // covers UP-51: a GitOps warning names what manages the object and says "likely", above
    // the object's details.
    #[test]
    fn a_gitops_warning_comes_first_and_says_likely() {
        let managed = ManagedBy {
            manager: Manager::FluxKustomization,
            name: "apps".to_owned(),
            namespace: Some("flux-system".to_owned()),
        };
        let warning = WriteWarning::LikelyReverted(managed);
        assert_eq!(
            warning_text(&target(), &warning),
            "Managed by Flux: flux-system/apps. This change will likely be reverted on the next \
             sync."
        );
        let text = dialog_text(&target(), APPLY, &[warning], "prod").text;
        assert!(text.starts_with("Managed by Flux"), "{text}");
        assert!(text.contains("\n\nContext: "), "{text}");
    }

    // covers UP-51: a Secret's warning stays, in words that name no manager. A custom kind also
    // called `secrets` is not a Secret.
    #[test]
    fn a_secret_warning_names_no_manager() {
        let warning = WriteWarning::LikelyReverted(ManagedBy {
            manager: Manager::ArgoCd,
            name: "marker-value".to_owned(),
            namespace: None,
        });
        let secret = WriteTarget {
            kind: KindId::new("", "secrets"),
            ..target()
        };
        let text = dialog_text(&secret, APPLY, std::slice::from_ref(&warning), "prod").text;
        assert!(
            text.starts_with(
                "Managed by GitOps. This change will likely be reverted on the next sync."
            ),
            "{text}"
        );
        assert!(!text.contains("marker-value"), "{text}");
        let custom = WriteTarget {
            kind: KindId::new("example.com", "secrets"),
            ..target()
        };
        assert!(warning_text(&custom, &warning).contains("marker-value"));
    }

    // covers UP-132: editing or deleting a Secret an ExternalSecret syncs warns first, naming it
    // (an owner reference's name, not a value) and saying the operator may overwrite or recreate
    // it, above the object's details.
    #[test]
    fn a_synced_secret_warns_on_edit_and_delete() {
        let warning = WriteWarning::LikelyReverted(ManagedBy {
            manager: Manager::ExternalSecrets,
            name: "db-creds".to_owned(),
            namespace: Some("demo".to_owned()),
        });
        let secret = WriteTarget {
            kind: KindId::new("", "secrets"),
            ..target()
        };
        for wording in [APPLY, DELETE] {
            let text = dialog_text(&secret, wording, std::slice::from_ref(&warning), "prod").text;
            assert!(
                text.starts_with(
                    "Synced by External Secrets: demo/db-creds. The operator may overwrite or \
                     recreate it, so this change may be lost."
                ),
                "{text}"
            );
            assert!(text.contains("\n\nContext: "), "{text}");
        }
    }
}
