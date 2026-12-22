//! What a fleet action on a cluster set says (#705, #450, UP-100, UP-101): the per-member plan
//! its one confirmation shows, and the per-member results as the run goes.
//!
//! Only wording and bookkeeping: what runs, and where, is decided by the core's fleet engine
//! ([`flint_core::fleet`]) and the write gate it asks for every member. A member this module
//! calls refused is never sent, and one it calls acting is still refused at its turn if the gate
//! says so.

use flint_core::display::single_line;
use flint_core::fleet::{
    FleetAction, FleetObject, FleetPreview, FleetResult, FleetSkip, FleetStatus, RolloutFailure,
};
use flint_core::write::{ResourceChange, ReviewedEdit, WriteTarget};
use gpui_kit::Action;

use super::blast_text;
use super::confirm::{self, DialogText};
use super::registry::{ApplyAcrossSet, DeleteAcrossSet, RestartAcrossSet, ScaleAcrossSet};
use super::resource_actions::{ResourceAction, RunningWrite, error_text};
use super::write_confirm::{change_lines, secret_data_lines, stop_lines, warning_text};
use super::yaml_diff;

/// Which fleet action was asked for, before a replica count or a manifest is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum FleetChoice {
    RolloutRestart,
    Scale,
    ApplyYaml,
    Delete,
}

impl FleetChoice {
    /// The single-cluster action it matches, which says which kinds offer it. Apply YAML has
    /// none: it is an edit.
    pub(in crate::ui) fn resource_action(self) -> Option<ResourceAction> {
        match self {
            FleetChoice::RolloutRestart => Some(ResourceAction::RolloutRestart),
            FleetChoice::Scale => Some(ResourceAction::Scale),
            FleetChoice::Delete => Some(ResourceAction::Delete),
            FleetChoice::ApplyYaml => None,
        }
    }

    /// How a refusal starts.
    pub(in crate::ui) fn cant(self) -> &'static str {
        match self.resource_action() {
            Some(action) => action.cant(),
            None => "Can't apply YAML across the set",
        }
    }

    /// Its verb in a sentence: "restart", "scale", "apply", "delete".
    pub(in crate::ui) fn verb(self) -> &'static str {
        match self {
            FleetChoice::RolloutRestart => "restart",
            FleetChoice::Scale => "scale",
            FleetChoice::ApplyYaml => "apply",
            FleetChoice::Delete => "delete",
        }
    }

    /// The row menu's entry. Each opens a dialog first.
    pub(in crate::ui) fn label(self) -> &'static str {
        match self {
            FleetChoice::RolloutRestart => "Rollout Restart Across Set…",
            FleetChoice::Scale => "Scale Across Set…",
            FleetChoice::ApplyYaml => "Apply YAML Across Set…",
            FleetChoice::Delete => "Delete Across Set…",
        }
    }

    /// The registered action.
    pub(in crate::ui) fn boxed(self) -> Box<dyn Action> {
        match self {
            FleetChoice::RolloutRestart => Box::new(RestartAcrossSet),
            FleetChoice::Scale => Box::new(ScaleAcrossSet),
            FleetChoice::ApplyYaml => Box::new(ApplyAcrossSet),
            FleetChoice::Delete => Box::new(DeleteAcrossSet),
        }
    }
}

impl From<&FleetAction> for FleetChoice {
    fn from(action: &FleetAction) -> Self {
        match action {
            FleetAction::Scale { .. } => FleetChoice::Scale,
            FleetAction::ApplyYaml { .. } => FleetChoice::ApplyYaml,
            FleetAction::Delete => FleetChoice::Delete,
            _ => FleetChoice::RolloutRestart,
        }
    }
}

/// What claims each member's object while `action` runs there.
pub(in crate::ui) fn running_write(action: &FleetAction) -> RunningWrite {
    match FleetChoice::from(action).resource_action() {
        Some(resource) => RunningWrite::Action(resource),
        None => RunningWrite::YamlEdit,
    }
}

/// What an apply does on one member, from its server dry run: creates the object, changes it
/// (how many lines), or leaves it as it is.
pub(in crate::ui) fn edit_lines(edit: &ReviewedEdit) -> Vec<String> {
    let mut lines = if edit.creates() {
        vec!["Creates it.".to_owned()]
    } else {
        diff_lines(edit.before(), edit.after())
    };
    lines.extend(stop_lines(edit.stops_workload()));
    lines.extend(secret_data_lines(edit.secret_data()));
    lines
}

/// The member's whole dry-run diff, as the review shows it (Secret values hidden): what is
/// confirmed is all of what each member gets, so none of it is cut.
pub(in crate::ui) fn edit_diff(edit: &ReviewedEdit) -> Vec<String> {
    yaml_diff::hunk_lines(edit.before(), edit.after(), usize::MAX)
}

/// How `after` differs from `before`, in lines added and removed.
fn diff_lines(before: &str, after: &str) -> Vec<String> {
    let (added, removed) = yaml_diff::counts(before, after);
    if added == 0 && removed == 0 {
        return vec!["No change.".to_owned()];
    }
    vec![format!(
        "Changes it: {} added, {} removed.",
        line_count(added),
        line_count(removed)
    )]
}

/// "1 line", "3 lines".
fn line_count(n: usize) -> String {
    match n {
        1 => "1 line".to_owned(),
        n => format!("{n} lines"),
    }
}

/// What a resource action does on one member.
fn action_lines(change: &ResourceChange) -> Vec<String> {
    match change {
        ResourceChange::Delete => vec!["Deletes it. This cannot be undone.".to_owned()],
        change => change_lines(change),
    }
}

/// What the plan says about one member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum Verdict {
    /// It will be asked for, in its turn: what changes there, and the warnings from its live
    /// object.
    Acts {
        change: Vec<String>,
        warnings: Vec<String>,
        /// What a delete takes with it on this member, or the autoscalers that may override a
        /// scale there, read live by its review, as for one object: what could not be read says
        /// so.
        blast: Vec<String>,
        /// A scale of a workload no autoscaler targets on this member, in the words for one
        /// object: the plan says it once for all such members.
        unscaled: Option<&'static str>,
        /// An apply's dry-run diff on this member.
        diff: Vec<String>,
    },
    /// It is left out and gets no request, and why.
    Refused(String),
}

/// One member's line of the plan, in run order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct PlanLine {
    pub cluster: String,
    /// As the cluster is called on screen.
    pub shown: String,
    pub verdict: Verdict,
}

impl PlanLine {
    pub(in crate::ui) fn acts(&self) -> bool {
        matches!(self.verdict, Verdict::Acts { .. })
    }
}

/// The plan for every member of the set, in the set's order. `refused` are the members left
/// out before the preview, with why; every other member is read from `preview`, whose own
/// refusals are dropped from its run already. A member in neither is refused: nothing is sent
/// for what was not reviewed.
pub(in crate::ui) fn plan_lines(
    order: &[String],
    refused: &[(String, String)],
    preview: Option<&FleetPreview>,
    shown: impl Fn(&str) -> String,
) -> Vec<PlanLine> {
    order
        .iter()
        .map(|cluster| {
            let entry = preview.and_then(|p| p.entries().iter().find(|e| e.cluster() == cluster));
            let verdict = match (refused.iter().find(|(c, _)| c == cluster), entry) {
                (Some((_, why)), _) => Verdict::Refused(why.clone()),
                (None, None) => Verdict::Refused("it was not reviewed".to_owned()),
                (None, Some(entry)) => match entry.refusal() {
                    Some(error) => Verdict::Refused(error_text(error)),
                    None if !entry.will_run() => Verdict::Refused("you left it out".to_owned()),
                    None => {
                        let target = member_target(preview, cluster, entry.server());
                        let change = match (entry.change(), entry.edit()) {
                            (Some(change), _) => action_lines(change),
                            (None, Some(edit)) => edit_lines(edit),
                            (None, None) => Vec::new(),
                        };
                        Verdict::Acts {
                            change,
                            blast: blast_text::member_lines(entry.blast()),
                            unscaled: blast_text::no_autoscaler(entry.blast()),
                            diff: entry.edit().map(edit_diff).unwrap_or_default(),
                            warnings: entry
                                .warnings()
                                .iter()
                                .map(|w| warning_text(&target, w))
                                .collect(),
                        }
                    }
                },
            };
            PlanLine {
                cluster: cluster.clone(),
                shown: shown(cluster),
                verdict,
            }
        })
        .collect()
}

/// The object on one member, as a warning about it names it.
fn member_target(preview: Option<&FleetPreview>, cluster: &str, server: &str) -> WriteTarget {
    let object = preview.map(FleetPreview::object);
    WriteTarget {
        cluster: cluster.to_owned(),
        server: Some(server.to_owned()),
        kind: object.map(|o| o.kind.clone()).unwrap_or_default(),
        namespace: object.and_then(|o| o.namespace.clone()),
        name: object.map(|o| o.name.clone()).unwrap_or_default(),
        uid: None,
        resource_version: None,
    }
}

/// "1 cluster", "3 clusters".
fn clusters(n: usize) -> String {
    match n {
        1 => "1 cluster".to_owned(),
        n => format!("{n} clusters"),
    }
}

/// What a title says it does ("Restart web", "Scale web to 5").
fn doing(action: &FleetAction, name: &str) -> String {
    match action {
        FleetAction::Scale { to } => format!("Scale {name} to {to}"),
        FleetAction::ApplyYaml { .. } => format!("Apply YAML to {name}"),
        FleetAction::Delete => format!("Delete {name}"),
        _ => format!("Restart {name}"),
    }
}

/// The verb of the button that starts the run.
fn verb(action: &FleetAction) -> &'static str {
    match action {
        FleetAction::Scale { .. } => "Scale",
        FleetAction::ApplyYaml { .. } => "Apply",
        FleetAction::Delete => "Delete",
        _ => "Restart",
    }
}

/// The lines a fleet confirmation always keeps on show: which members act, and the object.
fn pinned_lines(object: &FleetObject, acting: &[&PlanLine]) -> Vec<String> {
    let names: Vec<&str> = acting.iter().map(|l| l.shown.as_str()).collect();
    let mut lines = vec![format!("Runs on: {}", single_line(&names.join(", ")))];
    if let Some(namespace) = &object.namespace {
        lines.push(format!("Namespace: {}", single_line(namespace)));
    }
    lines.push(format!(
        "Object: {}",
        single_line(&format!("{} {}", object.kind, object.name))
    ));
    lines
}

/// How many lines of each member's dry-run diff the plan lays out. The rest stays reachable:
/// the plan offers each cut member's whole diff on its own.
pub(in crate::ui) const DIFF_SHOWN: usize = 40;

/// How many lines of `diff` the plan leaves out, if it cuts it.
pub(in crate::ui) fn diff_cut(diff: &[String]) -> Option<usize> {
    diff.len().checked_sub(DIFF_SHOWN).filter(|more| *more > 0)
}

/// The members whose diff the plan cuts, each with its whole diff, in run order.
pub(in crate::ui) fn cut_diffs(lines: &[PlanLine]) -> Vec<(String, String, Vec<String>)> {
    lines
        .iter()
        .filter_map(|line| match &line.verdict {
            Verdict::Acts { diff, .. } if diff_cut(diff).is_some() => {
                Some((line.cluster.clone(), line.shown.clone(), diff.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The members no autoscaler targets, said once for all of them: "No HorizontalPodAutoscaler
/// targets it on a, b."
fn unscaled_lines(acting: &[&PlanLine]) -> Vec<String> {
    let mut said: Vec<(&'static str, Vec<&str>)> = Vec::new();
    for line in acting {
        let Verdict::Acts {
            unscaled: Some(none),
            ..
        } = line.verdict
        else {
            continue;
        };
        match said.iter_mut().find(|(words, _)| *words == none) {
            Some((_, members)) => members.push(&line.shown),
            None => said.push((none, vec![&line.shown])),
        }
    }
    said.into_iter()
        .map(|(none, members)| {
            format!(
                "{} on {}.",
                none.trim_end_matches('.'),
                single_line(&members.join(", "))
            )
        })
        .collect()
}

/// The one confirmation of a fleet action: a line per member, acting or refused and why, then
/// the members it runs on and the object, pinned. With no member to act on it only says why,
/// and has nothing to confirm. Returns the text and how many of its last lines are pinned.
pub(in crate::ui) fn plan_dialog(
    action: &FleetAction,
    object: &FleetObject,
    lines: &[PlanLine],
) -> (DialogText, usize) {
    let acting: Vec<&PlanLine> = lines.iter().filter(|l| l.acts()).collect();
    let name = confirm::title_name(&single_line(&object.name));
    let mut text = vec![
        "Runs on one cluster at a time, in this order, and stops at the first failure.".to_owned(),
        String::new(),
    ];
    for line in lines {
        match &line.verdict {
            Verdict::Acts {
                change,
                warnings,
                blast,
                diff,
                ..
            } => {
                text.push(
                    format!("{}: {}", line.shown, change.join(" "))
                        .trim_end()
                        .to_owned(),
                );
                text.extend(blast.iter().map(|b| format!("  {b}")));
                text.extend(warnings.iter().map(|w| format!("  {w}")));
                text.extend(diff.iter().take(DIFF_SHOWN).map(|d| format!("    {d}")));
                if let Some(more) = diff_cut(diff) {
                    text.push(format!(
                        "    … {} not shown here. View Full Diff below shows them all.",
                        line_count(more)
                    ));
                }
            }
            Verdict::Refused(why) => text.push(format!("{}: left out: {why}", line.shown)),
        }
    }
    text.extend(unscaled_lines(&acting));
    if acting.is_empty() {
        return (nothing_to_run(FleetChoice::from(action), object, lines), 0);
    }
    text.push(String::new());
    let pinned = pinned_lines(object, &acting);
    let count = pinned.len();
    text.extend(pinned);
    let verb = verb(action);
    let dialog = DialogText {
        title: format!(
            "{} on {} of {}?",
            doing(action, &name),
            acting.len(),
            clusters(lines.len())
        ),
        text: text.join("\n"),
        ok: format!("{verb} on {}", title_clusters(acting.len())),
        cancel: "Cancel".to_owned(),
        id: "fleet-plan-description",
        // It opens by itself once every member was reviewed, and runs on several clusters: an
        // Enter meant for something else must not start it.
        default_cancel: true,
    };
    (dialog, count)
}

/// What a fleet action says when none of `lines` can act: only why, in the words of the action
/// asked for (a Scale says scale), and Close. Nothing to confirm.
pub(in crate::ui) fn nothing_to_run(
    choice: FleetChoice,
    object: &FleetObject,
    lines: &[PlanLine],
) -> DialogText {
    let name = confirm::title_name(&single_line(&object.name));
    let why: Vec<String> = lines
        .iter()
        .map(|line| match &line.verdict {
            Verdict::Refused(why) => format!("{}: left out: {why}", line.shown),
            Verdict::Acts { .. } => format!("{}: left out", line.shown),
        })
        .collect();
    DialogText {
        title: format!("Nothing to {} for {name}", choice.verb()),
        text: format!(
            "None of these clusters can be changed now.\n\n{}",
            why.join("\n")
        ),
        ok: "Close".to_owned(),
        cancel: String::new(),
        id: "fleet-plan-description",
        default_cancel: false,
    }
}

/// The step before a fleet action's plan: each member with what its dry run said, to keep in
/// the run or leave out. A member whose review or dry run failed, or that was left out
/// before it, cannot be chosen: nothing runs on it.
pub(in crate::ui) fn targets_dialog(action: &FleetAction, object: &FleetObject) -> DialogText {
    let name = confirm::title_name(&single_line(&object.name));
    DialogText {
        title: format!("{}: choose the clusters", doing(action, &name)),
        text: "Each cluster's dry run is below. A cluster whose review or dry run failed is left out \
               already. Clear a cluster to leave it out too: it is sent nothing. The next step shows the plan for the clusters chosen, to confirm."
            .to_owned(),
        ok: "Continue".to_owned(),
        cancel: "Cancel".to_owned(),
        id: "fleet-targets-description",
        default_cancel: false,
    }
}

/// One member of the target list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct TargetRow {
    pub cluster: String,
    pub shown: String,
    /// What its dry run said, or why it cannot run.
    pub says: String,
    /// Whether it can be in the run: its review and dry run passed.
    pub choosable: bool,
    pub chosen: bool,
}

/// The target list, from the plan: every member that can run starts chosen.
pub(in crate::ui) fn target_rows(lines: &[PlanLine]) -> Vec<TargetRow> {
    lines
        .iter()
        .map(|line| {
            let (says, choosable) = match &line.verdict {
                Verdict::Acts { change, blast, .. } => {
                    let says = change.iter().chain(blast).cloned();
                    (says.collect::<Vec<_>>().join(" "), true)
                }
                Verdict::Refused(why) => (format!("left out: {why}"), false),
            };
            TargetRow {
                cluster: line.cluster.clone(),
                shown: line.shown.clone(),
                says,
                choosable,
                chosen: choosable,
            }
        })
        .collect()
}

/// Leaves `row` out for good: its connection is no longer the one its dry run was made on, so
/// that dry run says nothing about it now.
pub(in crate::ui) fn leave_out_changed(row: &mut TargetRow) {
    row.says = "left out: its connection changed since its dry run".to_owned();
    row.choosable = false;
    row.chosen = false;
}

/// What the target list says beside its buttons, and whether it can go on.
pub(in crate::ui) fn targets_state(rows: &[TargetRow]) -> (String, bool) {
    let chosen = rows.iter().filter(|r| r.chosen).count();
    if chosen == 0 {
        return ("Choose a cluster to run on.".to_owned(), true);
    }
    (
        format!("Runs on {chosen} of {}.", clusters(rows.len())),
        false,
    )
}

/// "1 Cluster", "3 Clusters", for a button.
fn title_clusters(n: usize) -> String {
    match n {
        1 => "1 Cluster".to_owned(),
        n => format!("{n} Clusters"),
    }
}

/// What the results dialog says above its lines.
pub(in crate::ui) fn run_dialog(
    action: &FleetAction,
    object: &FleetObject,
    acting: usize,
) -> DialogText {
    let name = confirm::title_name(&single_line(&object.name));
    let on = clusters(acting);
    let title = match action {
        FleetAction::Scale { to } => format!("Scaling {name} to {to} on {on}"),
        FleetAction::ApplyYaml { .. } => format!("Applying YAML to {name} on {on}"),
        FleetAction::Delete => format!("Deleting {name} on {on}"),
        _ => format!("Restarting {name} on {on}"),
    };
    // As the core decides: a delete, and a kind with no rollout, wait for none.
    let waits = *action != FleetAction::Delete && flint_core::action_kinds::restarts(&object.kind);
    let order = if waits {
        "One cluster at a time, each waiting for its rollout to finish; the first failure \
         stops the rest."
    } else {
        "One cluster at a time; the first failure stops the rest."
    };
    let text = format!(
        "{order} Closing this only hides it: the run goes on in this window, and Show Fleet \
         Run Report opens it again. It stops before the next cluster once you stop it, a \
         cluster's connection changes or this window closes."
    );
    DialogText {
        title,
        text,
        ok: "Close".to_owned(),
        cancel: String::new(),
        id: "fleet-run-description",
        default_cancel: false,
    }
}

/// How one member's part of a run stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum Outcome {
    /// Its turn has not come.
    Waiting,
    /// Changed, and the run waits for its rollout.
    RollingOut,
    Done,
    /// Changed, and its rollout finished.
    RolledOut,
    /// Changed, but the run stopped before its rollout finished.
    NotAwaited,
    Failed(String),
    /// Left out by the plan, and why.
    Refused(String),
    /// Its turn never came, and why.
    NotTried(&'static str),
    /// The run ended without saying how this member did, and what is known.
    Unknown(&'static str),
}

/// One member's line of the results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ResultLine {
    pub cluster: String,
    pub shown: String,
    pub outcome: Outcome,
}

/// The results before the run has heard from any member.
pub(in crate::ui) fn result_lines(plan: &[PlanLine]) -> Vec<ResultLine> {
    plan.iter()
        .map(|line| ResultLine {
            cluster: line.cluster.clone(),
            shown: line.shown.clone(),
            outcome: match &line.verdict {
                Verdict::Acts { .. } => Outcome::Waiting,
                Verdict::Refused(why) => Outcome::Refused(why.clone()),
            },
        })
        .collect()
}

/// Records how `result`'s member ended. A member the plan left out keeps why.
pub(in crate::ui) fn record(lines: &mut [ResultLine], result: &FleetResult) {
    let Some(line) = lines.iter_mut().find(|l| l.cluster == result.cluster) else {
        return;
    };
    line.outcome = match &result.status {
        FleetStatus::Done => Outcome::Done,
        FleetStatus::WaitingForRollout => Outcome::RollingOut,
        FleetStatus::RolledOut => Outcome::RolledOut,
        FleetStatus::RolloutNotAwaited => Outcome::NotAwaited,
        FleetStatus::Failed(error) => Outcome::Failed(error_text(error)),
        FleetStatus::RolloutFailed(failure) => Outcome::Failed(rollout_failure_text(failure)),
        // The cluster's key names: on one line, escaped like the controller's words.
        FleetStatus::Altered(why) => Outcome::Failed(single_line(why)),
        FleetStatus::Skipped(FleetSkip::AfterFailure) => {
            Outcome::NotTried("not tried: an earlier cluster failed")
        }
        FleetStatus::Skipped(
            FleetSkip::Cancelled | FleetSkip::ConnectionChanged(_) | FleetSkip::ConnectionEnded(_),
        ) => Outcome::NotTried(STOPPED),
        FleetStatus::Skipped(FleetSkip::NotStarted) => {
            Outcome::NotTried("not tried: a failed cluster was not left out")
        }
        FleetStatus::Skipped(FleetSkip::Dropped) => match &line.outcome {
            Outcome::Refused(_) => return,
            _ => Outcome::Refused("left out".to_owned()),
        },
        // A status this version does not know: never reported as done.
        _ => Outcome::Failed("Flint can't tell how this cluster ended".to_owned()),
    };
}

/// Why a member's rollout failed. The controller's words come from the cluster, so they are
/// shown on one line, with anything that draws misleadingly escaped.
fn rollout_failure_text(failure: &RolloutFailure) -> String {
    match failure {
        // Not the write's wording: the change was made, only the check of it failed.
        RolloutFailure::Unread(error) => format!(
            "the change was made, but its rollout could not be checked: {}",
            single_line(&error.to_string())
        ),
        other => single_line(&other.to_string()),
    }
}

/// What a result line says after the member's name. `current` is the member whose turn it is.
pub(in crate::ui) fn outcome_text(outcome: &Outcome, current: bool) -> String {
    match outcome {
        Outcome::Waiting if current => "running…".to_owned(),
        Outcome::Waiting => "waiting".to_owned(),
        Outcome::RollingOut => "waiting for rollout…".to_owned(),
        Outcome::Done => "done".to_owned(),
        Outcome::RolledOut => "rolled out".to_owned(),
        Outcome::NotAwaited => {
            "changed; the run was stopped before its rollout finished".to_owned()
        }
        Outcome::Failed(why) => format!("failed: {why}"),
        Outcome::Refused(why) => format!("left out: {why}"),
        Outcome::NotTried(why) | Outcome::Unknown(why) => (*why).to_owned(),
    }
}

/// The lines once the run has ended. A member it never told the end of is not reported as done
/// or as not tried: what is known of it is said, no more.
pub(in crate::ui) fn ended(lines: &mut [ResultLine]) {
    for line in lines {
        line.outcome = match line.outcome {
            Outcome::Waiting => {
                Outcome::Unknown("Flint can't tell whether this cluster was changed")
            }
            Outcome::RollingOut => {
                Outcome::Unknown("changed; Flint can't tell whether its rollout finished")
            }
            _ => continue,
        };
    }
}

/// What a member the run was stopped before says.
const STOPPED: &str = "not tried: the run was stopped";

/// Whether a stop changed how the run ended: it kept a member from its turn, or ended a rollout
/// wait. A stop asked for while the last member ran, and that ended anyway, did neither.
pub(in crate::ui) fn stop_took_effect(lines: &[ResultLine]) -> bool {
    lines
        .iter()
        .any(|l| matches!(l.outcome, Outcome::NotAwaited | Outcome::NotTried(STOPPED)))
}

/// The members a run never tried, in run order: what Continue reviews again.
pub(in crate::ui) fn remaining(lines: &[ResultLine]) -> Vec<String> {
    lines
        .iter()
        .filter(|l| matches!(l.outcome, Outcome::NotTried(_)))
        .map(|l| l.cluster.clone())
        .collect()
}

/// The member whose turn it is while the run goes: the first still waiting.
pub(in crate::ui) fn current(lines: &[ResultLine], finished: bool) -> Option<usize> {
    if finished {
        return None;
    }
    lines
        .iter()
        .position(|l| matches!(l.outcome, Outcome::RollingOut | Outcome::Waiting))
}

/// The count under the results once the run has ended ("Finished: 2 done, 1 failed, 1 not
/// tried."), or, for a run stopped before its end, why first.
pub(in crate::ui) fn summary(lines: &[ResultLine], stopped: Option<&str>) -> String {
    let said = counts(lines);
    match stopped {
        Some(why) => format!("Stopped: {why}. {said}."),
        None => format!("Finished: {said}."),
    }
}

/// How the members stand, counted ("2 done, 1 failed").
fn counts(lines: &[ResultLine]) -> String {
    let count = |f: fn(&Outcome) -> bool| lines.iter().filter(|l| f(&l.outcome)).count();
    let parts = [
        (
            count(|o| matches!(o, Outcome::Done | Outcome::RolledOut)),
            "done",
        ),
        (count(|o| *o == Outcome::NotAwaited), "not awaited"),
        (count(|o| matches!(o, Outcome::Failed(_))), "failed"),
        (count(|o| matches!(o, Outcome::Unknown(_))), "unknown"),
        (
            count(|o| matches!(o, Outcome::NotTried(_) | Outcome::Waiting)),
            "not tried",
        ),
        (count(|o| matches!(o, Outcome::Refused(_))), "left out"),
    ];
    let said: Vec<String> = parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    said.join(", ")
}

/// Whether a run's end needs a look: a member failed or is unknown, or the run was stopped.
pub(in crate::ui) fn ended_badly(lines: &[ResultLine], stopped: bool) -> bool {
    stopped
        || lines
            .iter()
            .any(|l| matches!(l.outcome, Outcome::Failed(_) | Outcome::Unknown(_)))
}

/// What the window's strip says of a fleet run. `title` is its results' title ("Restarting web
/// on 3 clusters").
pub(in crate::ui) fn strip_text(
    title: &str,
    lines: &[ResultLine],
    finished: bool,
    stopped: Option<&str>,
) -> String {
    if finished {
        return format!("{title}: {}", summary(lines, stopped));
    }
    if let Some(why) = stopped {
        return format!("{title}: stopping after the current cluster ({why})…");
    }
    let acting = lines
        .iter()
        .filter(|l| !matches!(l.outcome, Outcome::Refused(_)))
        .count();
    let ended = lines
        .iter()
        .filter(|l| {
            !matches!(
                l.outcome,
                Outcome::Refused(_) | Outcome::Waiting | Outcome::RollingOut
            )
        })
        .count();
    match current(lines, false) {
        Some(i) => format!(
            "{title}: {ended} of {acting} ended, now on {}…",
            lines[i].shown
        ),
        None => format!("{title}: {ended} of {acting} ended…"),
    }
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
